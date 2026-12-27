//! Server-sent events, the form of the endpoint's streamed answers.

/// Collects the `data` of events from an answer that arrives in pieces.
#[derive(Debug, Default)]
pub(crate) struct EventData {
    /// The end of the last chunk, if it was not a complete line.
    line: Vec<u8>,
}

impl EventData {
    /// The data lines completed by `chunk`, which follows the earlier ones.
    pub(crate) fn read(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        let mut found = Vec::new();
        for piece in chunk.split_inclusive(|byte| *byte == b'\n') {
            self.line.extend_from_slice(piece);
            if !piece.ends_with(b"\n") {
                break;
            }
            if let Some(data) = self.line.strip_prefix(b"data:") {
                found.push(data.trim_ascii().to_vec());
            }
            self.line.clear();
        }
        found
    }
}
