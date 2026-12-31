use std::io::Write;
use std::sync::Mutex;

use axum::body::{self, Body};
use axum::http::Request;
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;

use super::*;

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("logs").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn policy() -> (tempfile::TempDir, Arc<ActivePolicy>) {
    let dir = tempfile::tempdir().unwrap();
    let group = dir.path().join("cp");
    std::fs::create_dir(&group).unwrap();
    std::fs::write(
        group.join("config.yaml"),
        "priority: 1\nslot_quota: '30%'\n",
    )
    .unwrap();
    for name in ["alice", "bob"] {
        std::fs::write(
            group.join(format!("{name}.yaml")),
            format!("name: {name}@EXAMPLE.TEST\npriority: 1\n"),
        )
        .unwrap();
    }
    let policy = ActivePolicy::load(dir.path()).unwrap();
    (dir, Arc::new(policy))
}

impl Logs {
    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        let writer = self.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish()
    }

    fn contents(&self) -> String {
        String::from_utf8(self.0.lock().expect("logs").clone()).expect("UTF-8")
    }
}

#[tokio::test]
async fn both_providers_use_the_same_policy_and_keep_credentials_out_of_logs() {
    let logs = Logs::default();
    let (_dir, policy) = policy();
    let (providers, _) = auth::tests::two_providers();
    let app = router(providers.connection(), policy);

    for (credential, status) in [
        ("Demo start", StatusCode::UNAUTHORIZED),
        ("Demo finish", StatusCode::SERVICE_UNAVAILABLE),
        ("Bearer invalid-secret", StatusCode::UNAUTHORIZED),
        ("Bearer fixture-alice", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let request = Request::get("/v1/models?key=hidden")
            .header(header::AUTHORIZATION, credential)
            .header("x-remote-user", "spoofed")
            .body(Body::empty())
            .unwrap();
        let response = app
            .clone()
            .oneshot(request)
            .with_subscriber(logs.subscriber())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        if status == StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let body = body::to_bytes(response.into_body(), 4096).await.unwrap();
            assert_eq!(body, UNAVAILABLE_BODY);
        }
    }

    let logs = logs.contents();
    let accepted: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("authenticated "))
        .collect();
    assert_eq!(accepted.len(), 2);
    for line in accepted {
        assert!(line.contains("authenticated alice@EXAMPLE.TEST: GET /v1/models"));
        assert!(line.contains("group=\"cp\""));
    }
    for secret in ["invalid-secret", "fixture-alice", "spoofed", "hidden"] {
        assert!(!logs.contains(secret));
    }
}

#[tokio::test]
#[ignore = "requires a test realm, service keytab, Alice's ticket cache and python3-gssapi"]
async fn mixed_providers_over_https() {
    let settings: AuthSettings = toml::from_str(
        r#"[[providers]]
type = "kerberos"
service_principal = "HTTP/gateway.tokenmeter.test@EXAMPLE.TEST"
require_channel_binding = true

[[providers]]
type = "test_bearer"
"#,
    )
    .unwrap();
    let files: TlsSettings = toml::from_str(
        r#"certificate = "tests/fixtures/kerberos/server.crt"
private_key = "tests/fixtures/kerberos/test-private-key.pem"
"#,
    )
    .unwrap();
    let (tls, cert) = load_tls_config(&files).await.unwrap();
    let providers = Providers::load(&settings, &cert).unwrap();
    let (_dir, policy) = policy();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    // The current-thread runtime also polls the accepted HTTP connections.
    let logs = Logs::default();
    let _guard = tracing::subscriber::set_default(logs.subscriber());
    let (stop, done) = tokio::sync::oneshot::channel();
    let shutdown = async move {
        let _ = done.await;
    };
    let server = tokio::spawn(serve_listener(listener, tls, providers, policy, shutdown));
    let client = tokio::task::spawn_blocking(move || {
        std::process::Command::new("python3")
            .arg("tests/mixed_auth.py")
            .arg(port.to_string())
            .status()
    })
    .await;
    let _ = stop.send(());
    server.await.unwrap().unwrap();
    assert!(client.unwrap().unwrap().success());

    let logs = logs.contents();
    let accepted: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("authenticated "))
        .collect();
    // Kerberos, Bob via Bearer, Alice via Bearer, then two-round Kerberos.
    assert_eq!(accepted.len(), 4);
    for (line, name) in accepted.iter().zip(["alice", "bob", "alice", "alice"]) {
        assert!(line.contains(&format!(
            "authenticated {name}@EXAMPLE.TEST: GET /v1/models"
        )));
        assert!(line.contains("group=\"cp\""));
    }
    for secret in ["fixture-alice", "fixture-bob", "spoofed", "Negotiate "] {
        assert!(!logs.contains(secret));
    }
}
