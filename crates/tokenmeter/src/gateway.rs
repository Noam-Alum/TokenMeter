//! Inference routes used after the gateway authenticates the request.

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

// Keep the error body in the OpenAI format expected by clients.
const UNAVAILABLE_BODY: &str = r#"{"error":{"message":"The model is temporarily unavailable. Please try again later.","type":"service_unavailable","code":503}}"#;

pub(crate) fn router() -> Router {
    Router::new().fallback(model_unavailable)
}

async fn model_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/json")],
        UNAVAILABLE_BODY,
    )
        .into_response()
}
