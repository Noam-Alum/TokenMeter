//! The policy currently in force, replaced at runtime without a restart.
//!
//! The `groups/` directory is watched. When files change, the whole tree is
//! loaded and validated again after a short quiet period; a valid result
//! replaces the active policy at once, an invalid one is logged and the
//! previous policy stays active (spec section 2: never activate a partially
//! valid policy). `SIGHUP` (`systemctl reload tokenmeter`) triggers the same
//! reload.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokenmeter_config::{Policy, PolicyError};
use tokio::sync::mpsc;
use tokio::sync::watch::{Receiver, Sender};

/// The active policy and the directory it is loaded from.
///
/// Thread safe: readers get a cheap [`Arc`] snapshot that stays valid even
/// if a reload replaces the policy while they use it.
#[derive(Debug)]
pub struct ActivePolicy {
    dir: PathBuf,
    current: Sender<Arc<Policy>>,
}

/// What a reload did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reloaded {
    /// The new policy differs and is now active.
    Changed,
    /// The files are valid but describe the same policy.
    Unchanged,
}

impl ActivePolicy {
    /// Loads the initial policy from `dir`.
    ///
    /// # Errors
    ///
    /// Returns the [`PolicyError`] if the policy is invalid.
    pub fn load(dir: impl Into<PathBuf>) -> Result<Self, PolicyError> {
        let dir = dir.into();
        let policy = Policy::load(&dir)?;
        Ok(Self {
            dir,
            current: Sender::new(Arc::new(policy)),
        })
    }

    /// The directory the policy is loaded from.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A snapshot of the policy in force now.
    pub fn current(&self) -> Arc<Policy> {
        Arc::clone(&self.current.borrow())
    }

    /// Follows the policy: the receiver notices every change.
    pub fn subscribe(&self) -> Receiver<Arc<Policy>> {
        self.current.subscribe()
    }

    /// Loads and validates the directory again and activates the result.
    ///
    /// # Errors
    ///
    /// Returns the [`PolicyError`] if the files are invalid; the previous
    /// policy then stays active.
    pub fn reload(&self) -> Result<Reloaded, PolicyError> {
        let policy = Policy::load(&self.dir)?;
        if self.current().groups() == policy.groups() {
            return Ok(Reloaded::Unchanged);
        }
        self.current.send_replace(Arc::new(policy));
        Ok(Reloaded::Changed)
    }

    /// Reloads and logs the outcome. Used by the watcher and by `SIGHUP`.
    pub async fn reload_and_log(self: &Arc<Self>, trigger: &str) {
        let policy = Arc::clone(self);
        // Reading many files takes a while, and requests are served meanwhile.
        let reload = tokio::task::spawn_blocking(move || policy.reload());
        let reloaded = match reload.await {
            Ok(reloaded) => reloaded,
            Err(err) => {
                tracing::error!(error = %err, trigger, "policy not reloaded: {err}");
                return;
            }
        };
        let dir = self.dir.display();
        match reloaded {
            Ok(Reloaded::Changed) => {
                let groups = self.current().groups().len();
                tracing::info!(
                    %dir, groups, trigger,
                    "policy reloaded from {dir} ({groups} groups) after {trigger}"
                );
            }
            Ok(Reloaded::Unchanged) => {
                tracing::debug!(%dir, trigger, "policy in {dir} unchanged after {trigger}");
            }
            Err(err) => {
                tracing::error!(
                    error = %err, trigger,
                    "policy change rejected, keeping the previous policy: {err}"
                );
            }
        }
    }
}

/// Watches the policy directory and reloads after changes settle.
///
/// Changes are batched: the reload runs once no further change arrives for
/// `quiet` (editors often write a temporary file and rename it). Runs until
/// the returned task is aborted or the runtime shuts down.
///
/// # Errors
///
/// Returns the watcher error if the directory cannot be watched, for
/// example when the inotify watch limit is reached. Reload by `SIGHUP`
/// still works then.
pub fn watch(
    policy: Arc<ActivePolicy>,
    quiet: Duration,
) -> notify::Result<tokio::task::JoinHandle<()>> {
    let (changes, mut changed) = mpsc::unbounded_channel();
    let mut watcher = RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            // Reading the files during a reload produces access events;
            // only real changes count, or every reload would trigger another.
            let is_change = event.as_ref().map_or(true, |event| {
                matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                )
            });
            if is_change {
                // The receiver only goes away at shutdown.
                let _ = changes.send(());
            }
        },
        notify::Config::default(),
    )?;
    watcher.watch(policy.dir(), RecursiveMode::Recursive)?;

    Ok(tokio::spawn(async move {
        // Keep the watcher alive as long as the task runs.
        let _watcher = watcher;
        while changed.recv().await.is_some() {
            // Wait until changes stop arriving for `quiet`.
            loop {
                match tokio::time::timeout(quiet, changed.recv()).await {
                    Ok(Some(())) => continue,
                    Ok(None) => return,
                    Err(_elapsed) => break,
                }
            }
            policy.reload_and_log("file change").await;
        }
    }))
}
