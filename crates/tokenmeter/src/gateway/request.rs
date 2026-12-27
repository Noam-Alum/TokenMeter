//! What the gateway has to know about a request before forwarding it.

use axum::http::Method;
use serde_json::Value;
use tokenmeter_config::NonEmptyString;

/// What is done with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    /// Occupies the engine: needs a position.
    Generate,
    /// Answered by the endpoint without the engine.
    Relay,
    /// As `Relay`, for anyone. Load balancers ask without being a user.
    Health,
}

impl Route {
    /// The route of a request, or `None` if agents have no business there:
    /// the endpoint's administration and metrics.
    pub(super) fn of(method: &Method, path: &str) -> Option<Self> {
        match path {
            "/health" | "/ping" => return Some(Self::Health),
            "/version" | "/tokenize" | "/detokenize" => return Some(Self::Relay),
            "/v1/load_lora_adapter" | "/v1/unload_lora_adapter" => return None,
            _ if !path.starts_with("/v1/") => return None,
            _ => {}
        }
        if method != Method::POST {
            return Some(Self::Relay);
        }
        // The endpoint decodes escapes before it chooses a handler, so an
        // escaped path could be one of the above in disguise.
        if path.contains('%') {
            return None;
        }
        let engine_is_idle = ["/count_tokens", "/cancel", "/render"]
            .iter()
            .any(|end| path.ends_with(end));
        Some(if engine_is_idle {
            Self::Relay
        } else {
            Self::Generate
        })
    }
}

/// What the body of a generating request says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Demand {
    /// Answers it asks for, each a sequence of its own in the engine.
    pub(super) sequences: u32,
    /// Whether it asks for the conversation to be shortened.
    pub(super) compact: bool,
    /// Whether generation goes on after the HTTP answer has ended.
    pub(super) background: bool,
}

impl Demand {
    /// Reads the parsed `body`. One that is not a JSON object counts as an
    /// ordinary request; the endpoint gives the error.
    pub(super) fn of(body: &Value, compact_stems: &[NonEmptyString]) -> Self {
        let answers = body["n"].as_u64().unwrap_or(1).max(1);
        let prompts = batch(&body["prompt"]).max(batch(&body["input"]));
        Self {
            sequences: u32::try_from(answers.saturating_mul(prompts)).unwrap_or(u32::MAX),
            compact: is_compact(body, compact_stems),
            background: body["background"] == true,
        }
    }
}

/// Prompts in a `prompt` or `input` field. A list of numbers is one
/// tokenized prompt, and a list of objects one conversation.
fn batch(prompt: &Value) -> u64 {
    match prompt.as_array().map(Vec::as_slice) {
        Some(prompts @ [Value::String(_) | Value::Array(_), ..]) => {
            u64::try_from(prompts.len()).unwrap_or(u64::MAX)
        }
        _ => 1,
    }
}

/// Recognizes a compact request by what the agents' prompts have in common:
/// the last message is the user's and contains every stem. There is no field
/// or header that marks one. A wrong match is harmless, because the output of
/// a compact request is limited.
fn is_compact(body: &Value, stems: &[NonEmptyString]) -> bool {
    if stems.is_empty() {
        return false;
    }
    let text = match (&body["messages"], &body["input"]) {
        // The Responses API takes the user's message as plain text, too.
        (Value::Null, Value::String(text)) => text.to_lowercase(),
        (Value::Array(messages), _) | (Value::Null, Value::Array(messages)) => {
            match messages.last() {
                Some(last) if last["role"] == "user" => text_of(&last["content"]).to_lowercase(),
                _ => return false,
            }
        }
        _ => return false,
    };
    stems.iter().all(|stem| text.contains(&stem.to_lowercase()))
}

/// The text of a message, given as a string or as typed parts.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let texts: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
            texts.join("\n")
        }
        _ => String::new(),
    }
}

/// Adds `"request_id": "<id>"` to `body`, whose parsed form is `content`;
/// `None` if that is not a JSON object. The Responses API takes the engine's
/// request id from the body only. Everything else keeps its bytes.
pub(super) fn with_request_id(body: &[u8], content: &Value, id: &str) -> Option<Vec<u8>> {
    let object = content.as_object()?;
    let id = match object.get("request_id").and_then(Value::as_str) {
        Some(theirs) => format!("{theirs}-{id}"),
        None => format!("resp_{id}"),
    };
    let end = body.iter().rposition(|byte| *byte == b'}')?;
    let comma = if object.is_empty() { "" } else { "," };
    // Of a repeated key the last one counts.
    let field = format!("{comma}\"request_id\":{}", Value::from(id));
    Some([&body[..end], field.as_bytes(), &body[end..]].concat())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn stems() -> Vec<NonEmptyString> {
        ["summar", "continu"]
            .map(|stem| NonEmptyString::try_from(stem.to_owned()).expect("not empty"))
            .to_vec()
    }

    fn demand(body: &Value) -> Demand {
        Demand::of(body, &stems())
    }

    #[test]
    fn only_generation_needs_a_position() {
        let route = |method: Method, path| Route::of(&method, path);
        for path in [
            "/v1/chat/completions",
            "/v1/completions",
            "/v1/responses",
            "/v1/messages",
            "/v1/embeddings",
        ] {
            assert_eq!(route(Method::POST, path), Some(Route::Generate), "{path}");
        }
        for (method, path) in [
            (Method::GET, "/v1/models"),
            (Method::GET, "/v1/responses/resp_1"),
            (Method::POST, "/v1/responses/resp_1/cancel"),
            (Method::POST, "/v1/messages/count_tokens"),
            (Method::POST, "/tokenize"),
        ] {
            assert_eq!(route(method, path), Some(Route::Relay), "{path}");
        }
        assert_eq!(route(Method::GET, "/health"), Some(Route::Health));
    }

    #[test]
    fn administration_is_out_of_reach() {
        for path in [
            "/",
            "/metrics",
            "/sleep",
            "/v1",
            "/v1/load_lora_adapter",
            "/v1/load%5Flora_adapter",
            "/v1/unload_lora_adapter",
        ] {
            assert_eq!(Route::of(&Method::POST, path), None, "{path}");
        }
    }

    #[test]
    fn counts_the_sequences_a_request_occupies() {
        for (body, expected) in [
            (json!({"messages": []}), 1),
            (json!({"messages": [], "n": 3}), 3),
            (json!({"messages": [], "n": 0}), 1),
            (json!({"prompt": "a"}), 1),
            (json!({"prompt": ["a", "b"], "n": 2}), 4),
            (json!({"prompt": [1, 2, 3]}), 1),
            (json!({"prompt": [[1, 2], [3]]}), 2),
            (json!({"input": ["a", "b", "c"]}), 3),
            (json!({"input": [{"role": "user", "content": "a"}]}), 1),
        ] {
            assert_eq!(demand(&body).sequences, expected, "{body}");
        }
        assert_eq!(demand(&Value::Null).sequences, 1, "not JSON");
    }

    #[test]
    fn recognizes_compact_requests_in_every_api() {
        let ask = "Summarize the conversation so another agent can continue the work.";
        for body in [
            json!({"messages": [{"role": "user", "content": ask}]}),
            json!({"messages": [{"role": "user", "content": [{"type": "text", "text": ask}]}]}),
            json!({"input": ask}),
            json!({"input": [
                {"role": "user", "content": [{"type": "input_text", "text": ask}]},
            ]}),
        ] {
            assert!(demand(&body).compact, "{body}");
        }
    }

    #[test]
    fn other_requests_are_not_compact() {
        let ask = "Write a SUMMARY and continue.";
        for body in [
            json!({"messages": [{"role": "user", "content": "Write a summary."}]}),
            json!({"messages": [{"role": "user", "content": "Continue."}]}),
            // Not the last message, or not the user's.
            json!({"messages": [
                {"role": "user", "content": ask},
                {"role": "assistant", "content": "Done."},
            ]}),
            json!({"messages": [{"role": "system", "content": ask}]}),
            json!({"messages": []}),
            json!({"prompt": ask}),
        ] {
            assert!(!demand(&body).compact, "{body}");
        }
        let body = json!({"messages": [{"role": "user", "content": ask}]});
        assert!(!Demand::of(&body, &[]).compact, "switched off");
    }

    #[test]
    fn adds_the_request_id_and_keeps_the_rest() {
        let add = |body: &str| {
            let content = serde_json::from_str(body).unwrap_or_default();
            with_request_id(body.as_bytes(), &content, "id")
                .map(|b| String::from_utf8(b).expect("UTF-8"))
        };
        assert_eq!(
            add("{ \"input\" : 1.0 }\n").as_deref(),
            Some("{ \"input\" : 1.0 ,\"request_id\":\"resp_id\"}\n")
        );
        assert_eq!(add("{}").as_deref(), Some("{\"request_id\":\"resp_id\"}"));
        let theirs = add(r#"{"request_id":"mine"}"#).expect("an object");
        let parsed: Value = serde_json::from_str(&theirs).expect("JSON");
        assert_eq!(parsed["request_id"], "mine-id");
        assert_eq!(add("[1]"), None);
        assert_eq!(add("nonsense}"), None);
    }
}
