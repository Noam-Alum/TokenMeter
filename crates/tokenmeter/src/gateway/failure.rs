//! Answers the gateway gives itself.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::scheduler::Refusal;

/// Why a request is not answered by the endpoint.
///
/// Users see these texts in their agent, and TokenMeter is meant to be
/// invisible, so they name no internal component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    /// The endpoint has no such path for agents.
    NotFound,
    /// Nobody is known at the source IP.
    Unidentified,
    /// The request's body did not arrive.
    Unreadable,
    /// The request's body is larger than the gateway accepts.
    BodyTooLarge,
    /// The context is larger than what is served now.
    ContextTooLong(Refusal),
    /// The endpoint or the identity lookup does not answer.
    Unavailable,
    /// No token was generated before the deadline (spec section 1.2).
    TimedOut,
}

/// Whose error format a client understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    OpenAi,
    Anthropic,
}

impl Dialect {
    pub(super) fn of(path: &str) -> Self {
        if path == "/v1/messages" || path.starts_with("/v1/messages/") {
            Self::Anthropic
        } else {
            Self::OpenAi
        }
    }
}

impl Failure {
    pub(super) fn answer(self, dialect: Dialect) -> Response {
        // Status, then the error types of OpenAI-like and Anthropic-like
        // endpoints.
        let (status, openai, anthropic) = match self {
            Self::NotFound => (StatusCode::NOT_FOUND, "NotFoundError", "not_found_error"),
            Self::Unidentified => (
                StatusCode::FORBIDDEN,
                "permission_denied",
                "permission_error",
            ),
            Self::Unreadable | Self::ContextTooLong(_) => (
                StatusCode::BAD_REQUEST,
                "BadRequestError",
                "invalid_request_error",
            ),
            Self::BodyTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "BadRequestError",
                "request_too_large",
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "overloaded_error",
            ),
            Self::TimedOut => (StatusCode::GATEWAY_TIMEOUT, "timeout", "api_error"),
        };
        let message = self.message();
        let body = match dialect {
            Dialect::OpenAi => json!({"error": {
                "message": message,
                "type": openai,
                "param": self.parameter(),
                "code": status.as_u16(),
            }}),
            Dialect::Anthropic => json!({"type": "error", "error": {
                "type": anthropic,
                "message": message,
            }}),
        };
        (status, Json(body)).into_response()
    }

    fn message(self) -> String {
        match self {
            Self::NotFound => "Not Found".to_owned(),
            Self::Unidentified => "You do not have access to this model.".to_owned(),
            Self::Unreadable => "The request body could not be read.".to_owned(),
            Self::BodyTooLarge => "The request body is too large.".to_owned(),
            // The endpoint's own words, because agents recognize them and
            // then shorten the conversation.
            Self::ContextTooLong(Refusal { tokens, limit }) => format!(
                "This model's maximum context length is {limit} tokens. However, your \
                 prompt contains {tokens} input tokens, which exceeds this limit even \
                 without any output tokens. Please reduce the length of the input prompt."
            ),
            Self::Unavailable => {
                "The model is temporarily unavailable. Please try again later.".to_owned()
            }
            Self::TimedOut => "The request timed out. Please try again later.".to_owned(),
        }
    }

    fn parameter(self) -> Value {
        match self {
            Self::ContextTooLong(_) => "input_tokens".into(),
            _ => Value::Null,
        }
    }
}
