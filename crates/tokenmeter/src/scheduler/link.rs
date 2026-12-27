//! The Unix socket the scheduler plugin connects to.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::Broker;
use super::protocol::{FromPlugin, PROTOCOL};

/// How long a new connection may take to introduce itself.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a plugin connection ended.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LinkError {
    /// Reading or writing failed.
    #[error("connection failed: {0}")]
    Io(#[from] io::Error),
    /// A line is not a message of this protocol.
    #[error("message not understood: {0}")]
    Malformed(#[from] serde_json::Error),
    /// The first message was not `hello`, or none came in time.
    #[error("the plugin did not introduce itself")]
    NoHello,
    /// The plugin belongs to another TokenMeter version.
    #[error("the plugin speaks protocol {0}, this TokenMeter speaks {PROTOCOL}")]
    WrongProtocol(u32),
}

/// Binds the socket at `path`, replacing one a previous run left behind.
///
/// The file is usable by the owner and group only: whoever can connect can
/// steer the scheduler.
///
/// # Errors
///
/// Returns the error if another process listens there, the path holds
/// something other than a socket, or the socket cannot be created.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another TokenMeter is using the socket",
                ));
            }
            std::fs::remove_file(path)?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the path exists and is not a socket",
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    Ok(listener)
}

/// Accepts plugin connections. Each vLLM engine (one per data-parallel rank)
/// has its own. Dropping the future closes all of them.
pub async fn serve(listener: UnixListener, broker: Arc<Broker>) {
    let mut sessions = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            Some(_) = sessions.join_next() => continue,
        };
        match accepted {
            Ok((stream, _)) => {
                let broker = Arc::clone(&broker);
                sessions.spawn(async move {
                    if let Err(err) = session(stream, broker).await {
                        tracing::error!(error = %err, "scheduler plugin connection: {err}");
                    }
                });
            }
            Err(err) => {
                tracing::error!(error = %err, "cannot accept a scheduler plugin: {err}");
                // Out of file descriptors, for example: retrying at once
                // would only spin.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Tells the broker when a connection is over, however it ends.
struct Connected {
    broker: Arc<Broker>,
    replica: u32,
    connection: u64,
}

impl Drop for Connected {
    fn drop(&mut self) {
        self.broker.disconnect(self.replica, self.connection);
    }
}

/// Runs one plugin connection until the plugin closes it.
///
/// # Errors
///
/// Returns why the connection had to be given up.
pub async fn session(
    stream: impl AsyncRead + AsyncWrite + Send + 'static,
    broker: Arc<Broker>,
) -> Result<(), LinkError> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();

    let first = tokio::time::timeout(HELLO_TIMEOUT, lines.next_line())
        .await
        .map_err(|_elapsed| LinkError::NoHello)??
        .ok_or(LinkError::NoHello)?;
    let FromPlugin::Hello(hello) = serde_json::from_str(&first)? else {
        return Err(LinkError::NoHello);
    };
    if hello.protocol != PROTOCOL {
        return Err(LinkError::WrongProtocol(hello.protocol));
    }

    let replica = hello.replica;
    let (sender, mut outgoing) = mpsc::unbounded_channel();
    let connection = broker.connect(hello, sender);
    let _connected = Connected {
        broker: Arc::clone(&broker),
        replica,
        connection,
    };
    loop {
        tokio::select! {
            // `next_line` is cancel safe.
            line = lines.next_line() => match line? {
                Some(line) => {
                    broker.receive(replica, connection, serde_json::from_str(&line)?);
                }
                None => return Ok(()),
            },
            message = outgoing.recv() => {
                // The broker lets go of a connection when a newer one of
                // the same replica takes over.
                let Some(message) = message else { return Ok(()) };
                let mut line = serde_json::to_vec(&message)?;
                line.push(b'\n');
                writer.write_all(&line).await?;
            }
        }
    }
}
