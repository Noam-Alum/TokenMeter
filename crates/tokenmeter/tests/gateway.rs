//! The gateway over a real TCP connection.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use tokenmeter::{ClientRegistry, gateway};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// Sends one HTTP/1.1 request and returns the raw response.
async fn send(addr: SocketAddr, method: &str, path: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let body = r#"{"model":"m","prompt":"hi"}"#;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: tokenmeter\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).await.expect("read");
    response
}

#[tokio::test]
async fn records_source_ip_once_and_answers_503() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let clients = Arc::new(ClientRegistry::new());
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(gateway::serve(listener, Arc::clone(&clients), async {
        let _ = stopped.await;
    }));

    for (method, path) in [
        ("POST", "/v1/chat/completions"),
        ("POST", "/v1/completions"),
        ("GET", "/v1/models"),
    ] {
        let response = send(addr, method, path).await;
        assert!(
            response.starts_with("HTTP/1.1 503"),
            "{method} {path}: {response}"
        );
        assert!(
            response.contains("application/json"),
            "{method} {path}: {response}"
        );
        assert!(
            response.contains("The model is temporarily unavailable"),
            "{response}"
        );
        // Users see this text; the gateway must stay invisible.
        let lower = response.to_lowercase();
        for internal in ["tokenmeter", "vllm"] {
            assert!(!lower.contains(internal), "leaks {internal:?}: {response}");
        }
    }

    assert_eq!(clients.ips(), [IpAddr::V4(Ipv4Addr::LOCALHOST)]);

    stop.send(()).expect("server still running");
    server
        .await
        .expect("server task")
        .expect("server exits cleanly");
}
