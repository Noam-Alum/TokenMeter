//! Finds the first generated token in a streamed answer.

use serde_json::Value;

use crate::events::EventData;

/// Reads a stream of server-sent events until one carries generated output.
///
/// Before that, the endpoint sends keep-alive comments and events that only
/// announce the answer. They do not stop the time-to-first-token deadline.
#[derive(Debug, Default)]
pub(super) struct FirstToken {
    events: EventData,
}

impl FirstToken {
    /// Whether output appears in `chunk`, which follows the earlier ones.
    pub(super) fn is_in(&mut self, chunk: &[u8]) -> bool {
        let data = self.events.read(chunk);
        data.iter().any(|data| !is_announcement(data))
    }
}

/// Whether an event says nothing but that an answer will come. Unknown
/// events count as output: holding them back could hide an error.
fn is_announcement(data: &[u8]) -> bool {
    let Ok(event) = serde_json::from_slice::<Value>(data) else {
        return data.is_empty();
    };
    if let Some(kind) = event["type"].as_str() {
        return matches!(
            kind,
            "message_start"
                | "ping"
                | "response.created"
                | "response.in_progress"
                | "response.queued"
        );
    }
    let Some(choices) = event["choices"].as_array() else {
        return false;
    };
    choices.iter().all(|choice| {
        let says_nothing = match choice["delta"].as_object() {
            Some(delta) => delta
                .iter()
                .all(|(field, value)| field == "role" || is_empty(value)),
            None => is_empty(&choice["text"]),
        };
        says_nothing && choice["finish_reason"].is_null()
    })
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLE: &str =
        r#"data: {"choices":[{"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#;

    fn found(stream: &str) -> bool {
        FirstToken::default().is_in(stream.as_bytes())
    }

    #[test]
    fn announcements_are_not_output() {
        for event in [
            ": keep-alive",
            ROLE,
            r#"data: {"choices":[{"text":"","finish_reason":null}]}"#,
            r#"data: {"choices":[],"usage":{"prompt_tokens":5}}"#,
            r#"data: {"type":"message_start","message":{}}"#,
            r#"data: {"type":"response.created","response":{}}"#,
            "event: ping",
            "data:",
        ] {
            assert!(!found(&format!("{event}\n\n")), "{event}");
        }
    }

    #[test]
    fn every_kind_of_output_counts() {
        for event in [
            r#"data: {"choices":[{"delta":{"content":"Hi"}}]}"#,
            r#"data: {"choices":[{"delta":{"reasoning":"Hm"}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0}]}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"data: {"choices":[{"text":"Hi"}]}"#,
            r#"data:{"type":"content_block_start"}"#,
            r#"data: {"type":"response.output_text.delta","delta":"Hi"}"#,
            r#"data: {"error":{"message":"broken"}}"#,
            "data: [DONE]",
        ] {
            assert!(found(&format!("{event}\r\n\r\n")), "{event}");
        }
    }

    #[test]
    fn events_may_be_split_anywhere() {
        let stream = format!("{ROLE}\n\ndata: {{\"choices\":[{{\"text\":\"Hi\"}}]}}\n");
        let mut search = FirstToken::default();
        let (last, start) = stream.as_bytes().split_last().expect("not empty");
        for byte in start {
            assert!(!search.is_in(&[*byte]));
        }
        assert!(search.is_in(&[*last]));
    }
}
