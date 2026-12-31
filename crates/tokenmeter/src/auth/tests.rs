//! Provider-independent tests run without a KDC. The optional real-realm
//! test exercises both providers on the same TLS connection.

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{self, Body};
use axum::http::Request;
use axum::{Router, middleware};
use futures_util::{StreamExt, stream};
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::*;

pub(super) struct TestBearer;

impl AuthProvider for TestBearer {
    fn begin(&self) -> Box<dyn Exchange> {
        Box::new(Self)
    }
}

impl Exchange for TestBearer {
    fn step(&mut self, credential: &str) -> Result<Step, AuthError> {
        // Only fixed test fixtures, never a client-provided subject.
        match credential {
            "fixture-alice" => verified("alice@EXAMPLE.TEST", None),
            "fixture-bob" => verified("bob@EXAMPLE.TEST", None),
            _ => Err(AuthError::Rejected),
        }
    }
}

fn verified(subject: &str, reply: Option<HeaderValue>) -> Result<Step, AuthError> {
    let subject = subject.to_owned().try_into().unwrap();
    Ok(Step::Verified(Identity { subject }, reply))
}

fn bearer() -> Providers {
    let settings = toml::from_str("[[providers]]\ntype = \"test_bearer\"").unwrap();
    Providers::load(&settings, &[]).unwrap()
}

// A deterministic two-step protocol for exercising continuation and error
// paths independently of any system credentials or GSSAPI implementation.
struct TwoStep(Arc<AtomicUsize>);

impl AuthProvider for TwoStep {
    fn begin(&self) -> Box<dyn Exchange> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::new(Handshake { started: false })
    }
}

struct Handshake {
    started: bool,
}

impl Exchange for Handshake {
    fn step(&mut self, credential: &str) -> Result<Step, AuthError> {
        match (self.started, credential) {
            (false, "start") => {
                self.started = true;
                Ok(Step::Continue(Some(HeaderValue::from_static("Demo next"))))
            }
            (true, "finish") => verified(
                "alice@EXAMPLE.TEST",
                Some(HeaderValue::from_static("Demo final")),
            ),
            (_, "error") => Err(AuthError::Internal),
            _ => Err(AuthError::Rejected),
        }
    }
}

pub(crate) fn two_providers() -> (Providers, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let registrations = vec![
        Registration {
            scheme: "Demo",
            provider: Box::new(TwoStep(Arc::clone(&calls))),
        },
        Registration {
            scheme: "Bearer",
            provider: Box::new(TestBearer),
        },
    ];
    (Providers(registrations.into()), calls)
}

fn app(providers: &Providers) -> Router {
    Router::new()
        .fallback(|verified: AuthenticatedRequest| async move {
            verified.into_parts().0.subject.to_string()
        })
        .layer(middleware::from_fn_with_state(
            providers.connection(),
            authenticate,
        ))
}

async fn send(app: &Router, credentials: &[&str]) -> Response {
    let mut request = Request::builder().uri("/v1/models");
    for value in credentials {
        request = request.header(header::AUTHORIZATION, *value);
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn subject(response: Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = body::to_bytes(response.into_body(), 256).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn dispatches_once_and_never_inherits_a_previous_identity() {
    let (providers, calls) = two_providers();
    let app = app(&providers);
    let invalid: &[&[&str]] = &[
        &[],
        &["Basic abc"],
        &["Demo start", "Bearer fixture-alice"],
        &["Demo start", "Demo start"],
        &["Demo start, Bearer fixture-alice"],
        &["Demo start,Bearer"],
        &["Demo "],
    ];
    for credentials in invalid {
        let response = send(&app, credentials).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let challenges: Vec<_> = response
            .headers()
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(challenges, ["Demo", "Bearer"]);
    }
    for name in headers::ALTERNATE_CREDENTIALS {
        let request = Request::builder()
            .header(header::AUTHORIZATION, "Demo start")
            .header(*name, "other")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let first = send(&app, &["dEmO start"]).await;
    assert_eq!(first.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(first.headers()[header::WWW_AUTHENTICATE], "Demo next");
    let final_response = send(&app, &["Demo finish"]).await;
    assert_eq!(
        final_response.headers()[header::WWW_AUTHENTICATE],
        "Demo final"
    );
    assert_eq!(subject(final_response).await, "alice@EXAMPLE.TEST");
    assert_eq!(send(&app, &[]).await.status(), StatusCode::UNAUTHORIZED);
    let bob = send(&app, &["bEaReR fixture-bob"]).await;
    assert!(!bob.headers().contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(subject(bob).await, "bob@EXAMPLE.TEST");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // An otherwise valid bearer credential must not get a second chance.
    let rejected = send(&app, &["Demo fixture-alice"]).await;
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(rejected.headers()[header::WWW_AUTHENTICATE], "Demo");
    let claimed_name = send(&app, &["Bearer alice@EXAMPLE.TEST"]).await;
    assert_eq!(claimed_name.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(claimed_name.headers()[header::WWW_AUTHENTICATE], "Bearer");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let failure = send(&app, &["Demo error"]).await;
    assert_eq!(failure.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body::to_bytes(failure.into_body(), 0).await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn pending_exchange_is_scoped_to_one_connection_and_reset_on_interruption() {
    let (providers, _) = two_providers();
    let first = app(&providers);
    let other = app(&providers);
    let _ = send(&first, &["Demo start"]).await;
    let resumed = send(&other, &["Demo finish"]).await;
    assert_eq!(resumed.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        subject(send(&first, &["Demo finish"]).await).await,
        "alice@EXAMPLE.TEST"
    );

    let interruptions: &[&[&str]] = &[
        &[],
        &["Basic foo"],
        &["Demo bad"],
        &["Demo x", "Bearer y"],
        &["Demo error"],
        &["Bearer fixture-bob"],
    ];
    for interruption in interruptions {
        let _ = send(&first, &["Demo start"]).await;
        let _ = send(&first, interruption).await;
        let response = send(&first, &["Demo finish"]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn passes_an_unread_stream_and_only_application_headers_to_the_handler() {
    let polls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&polls);
    let chunks = stream::iter([Ok::<_, Infallible>("first"), Ok("second")]).inspect(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
    });
    let body = Body::from_stream(chunks).with_trailers(async {
        let mut trailers = HeaderMap::new();
        trailers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        trailers.insert("x-api-key", HeaderValue::from_static("key"));
        trailers.insert("x-remote-user", HeaderValue::from_static("mallory"));
        trailers.insert("x-checksum", HeaderValue::from_static("123"));
        Some(Ok(trailers))
    });
    let request = Request::post("/v1/chat/completions?stream=true")
        .header(header::AUTHORIZATION, "Bearer fixture-alice")
        .header(header::COOKIE, "session=secret")
        .header("X-Remote-User", "mallory")
        .header("X-Forwarded-User", "mallory")
        .header("X-Auth-Request-User", "mallory")
        .header("X-TokenMeter-Subject", "mallory")
        .header("content-type", "application/json")
        .header("x-request-id", "abc")
        .body(Body::new(body))
        .unwrap();
    let app = Router::new()
        .fallback(|verified: AuthenticatedRequest| async move {
            let (identity, request) = verified.into_parts();
            assert_eq!(identity.subject.as_str(), "alice@EXAMPLE.TEST");
            assert_eq!(request.method(), axum::http::Method::POST);
            assert_eq!(request.uri(), "/v1/chat/completions?stream=true");
            assert_eq!(request.headers().len(), 2);
            assert_eq!(request.headers()["x-request-id"], "abc");
            assert_eq!(request.headers()["content-type"], "application/json");
            Response::new(request.into_body())
        })
        .layer(middleware::from_fn_with_state(
            bearer().connection(),
            authenticate,
        ));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    let mut stream = response.into_body();
    for expected in ["first", "second"] {
        let frame = stream.frame().await.unwrap().unwrap();
        assert_eq!(frame.into_data().unwrap(), expected);
    }
    let frame = stream.frame().await.unwrap().unwrap();
    let trailers = frame.into_trailers().unwrap();
    assert_eq!(trailers.len(), 1);
    assert_eq!(trailers["x-checksum"], "123");
    assert!(stream.frame().await.is_none());
}

#[tokio::test]
async fn missing_middleware_cannot_create_a_verified_request() {
    let request = Request::builder()
        .header("x-remote-user", "alice@EXAMPLE.TEST")
        .body(Body::empty())
        .unwrap();
    let result = AuthenticatedRequest::from_request(request, &()).await;
    assert!(matches!(result, Err(StatusCode::INTERNAL_SERVER_ERROR)));
}
