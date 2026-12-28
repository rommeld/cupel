//! Server Sent Events (SSE) decoder shared by the Anthropic and `OpenAI`
//! providers.
//!
//! SSE is a line oriented text protocol, fields like an `event` field with a value and
//! a `data` field containing JSON accumulate until a blank line "flushes" one event.
//!
//! Design notes for the Rust version,
//! * The decoder is *push based*, the caller feeds raw network chunks into
//!   `push` and receives zero or more complete events. This
//!   fits `reqwest`'s `bytes_stream()` which yields chunks at arbitrary
//!   boundaries. An event may be split across chunks, or one chunk may
//!   contain many events.
//! * We buffer bytes (not `String`) because a chunk may end in the middle of
//!   a multi byte UTF 8 character. Lines are only converted to text once a
//!   line break proves they are complete.

/// One decoded SSE event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerSentEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental SSE decoder. Feed it chunks, it emits complete events.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    scan_from: usize,
    event: Option<String>,
    data: Vec<String>,
}

impl SseDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one network chunk, complete events are appended to `out`.
    ///
    /// Taking an output `Vec` instead of returning one lets the caller reuse
    /// a single allocation across the whole stream.
    pub fn push(&mut self, chunk: &[u8], out: &mut Vec<ServerSentEvent>) {
        self.buffer.extend_from_slice(chunk);

        // Repeatedly carve complete lines off the front of the buffer.
        // A "line" ends at \n, \r, or \r\n (the SSE spec allows all three).
        // The loop ends when no complete line remains, wait for more bytes.
        loop {
            let found = self.buffer[self.scan_from..]
                .iter()
                .position(|b| matches!(*b, b'\n' | b'\r'));
            let Some(break_at) = found.map(|offset| self.scan_from + offset) else {
                self.scan_from = self.buffer.len();
                break;
            };
            // If the buffer ends exactly at a '\r' we cannot yet know whether
            // a '\n' follows (a CRLF pair split across chunks). Wait.
            if self.buffer[break_at] == b'\r' && break_at + 1 == self.buffer.len() {
                self.scan_from = break_at;
                break;
            }

            let mut next = break_at + 1;
            if self.buffer[break_at] == b'\r' && self.buffer.get(next) == Some(&b'\n') {
                next += 1;
            }

            // `drain` removes the line *and* its terminator from the buffer.
            let line_bytes: Vec<u8> = self.buffer.drain(..next).collect();
            self.scan_from = 0;
            let line = String::from_utf8_lossy(&line_bytes[..break_at]).into_owned();

            if let Some(event) = self.consume_line(&line) {
                out.push(event);
            }
        }
    }

    /// Signal end of stream, flush whatever is still buffered.
    /// Some servers omit the final blank line, so a trailing event may only
    /// become visible here.
    pub fn finish(&mut self, out: &mut Vec<ServerSentEvent>) {
        self.scan_from = 0;
        if !self.buffer.is_empty() {
            let rest: Vec<u8> = core::mem::take(&mut self.buffer);
            let line = String::from_utf8_lossy(rest.strip_suffix(b"\r").unwrap_or(&rest));
            if let Some(event) = self.consume_line(&line) {
                out.push(event);
            }
        }
        if let Some(event) = self.flush() {
            out.push(event);
        }
    }

    /// Process one decoded line, returning a finished event if the line was
    /// the blank separator.
    fn consume_line(&mut self, line: &str) -> Option<ServerSentEvent> {
        if line.is_empty() {
            return self.flush();
        }
        // Lines starting with '' are comments (used by proxies as keepalive).
        if line.starts_with(':') {
            return None;
        }

        // Split into "field, value". A missing colon means the whole line is
        // the field name with an empty value.
        let (field, value) = match line.find(':') {
            Some(i) => {
                let value = &line[i + 1..];
                // The spec strips one leading space from the value.
                (&line[..i], value.strip_prefix(' ').unwrap_or(value))
            }
            None => (line, ""),
        };

        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            // `id` and `retry` fields exist in the spec but no provider we
            // support uses them, so they are ignored.
            _ => {}
        }
        None
    }

    /// Emit the event currently being assembled, if it has any content.
    fn flush(&mut self) -> Option<ServerSentEvent> {
        if self.event.is_none() && self.data.is_empty() {
            return None;
        }
        Some(ServerSentEvent {
            event: self.event.take(),
            data: core::mem::take(&mut self.data).join("\n"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(chunks: &[&str]) -> Vec<ServerSentEvent> {
        let mut decoder = SseDecoder::new();
        let mut out = Vec::new();
        for chunk in chunks {
            decoder.push(chunk.as_bytes(), &mut out);
        }
        decoder.finish(&mut out);
        out
    }

    proptest::proptest! {
        #[test]
        fn prop_sse_is_independent_of_framing_and_byte_boundaries(
            lines in proptest::collection::vec("[^\\r\\n]{0,20}", 1..8),
            size in 1_usize..48,
        ) {
            for newline in ["\n", "\r\n", "\r"] {
                let mut wire = format!(":keepalive{newline}event: delta{newline}");
                for line in &lines {
                    wire.push_str(&format!("data: {line}{newline}"));
                }
                let mut decoder = SseDecoder::new();
                let mut out = Vec::new();
                for chunk in wire.as_bytes().chunks(size) {
                    decoder.push(chunk, &mut out);
                    assert!(out.is_empty());
                }
                decoder.finish(&mut out);
                decoder.finish(&mut out);
                assert_eq!(out, [ServerSentEvent { event: Some("delta".into()), data: lines.join("\n") }]);
            }
        }
    }

    #[test]
    fn handles_events_split_across_chunks() {
        // The event boundary lands mid line to prove buffering works.
        let events = decode_all(&["event: mess", "age_start\ndata: 1\n", "\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message_start"));
    }

    #[test]
    fn joins_multiple_data_lines_with_newline() {
        let events = decode_all(&["data: line1\ndata: line2\n\n"]);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn skips_comment_lines() {
        let events = decode_all(&[": keepalive\n\ndata: x\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn handles_crlf_split_across_chunks() {
        let events = decode_all(&["data: x\r", "\n\r\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn flushes_trailing_event_without_blank_line() {
        let events = decode_all(&["data: tail\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "tail");
    }
}
