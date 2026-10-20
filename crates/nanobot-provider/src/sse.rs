//! Server-Sent Events framing.
//!
//! Providers stream `text/event-stream` bodies where each event is one or more
//! `field: value` lines. Chunk boundaries from the network fall wherever they
//! fall, so framing is stateful: a partial event at the end of one chunk must be
//! buffered until the next arrives.

use nanobot_types::ProviderError;

/// Accumulates SSE bytes across chunk boundaries and yields complete events.
///
/// Only `data:` lines are surfaced, because that is all the LLM streaming APIs
/// use. Comment lines (`:`) are keep-alives and are dropped.
#[derive(Debug)]
pub struct SseDecoder {
    buffer: String,
    max_buffer: usize,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::with_max_buffer(DEFAULT_MAX_BUFFER_BYTES)
    }
}

impl SseDecoder {
    /// Creates an empty decoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a decoder that refuses to buffer more than `max_buffer` bytes.
    ///
    /// The buffer only holds the tail of an in-flight event, so in normal
    /// operation it stays small. It is bounded anyway because a server that
    /// sends an endless run without a blank line would otherwise grow it
    /// without limit in a process whose whole design goal is a small idle RSS.
    pub fn with_max_buffer(max_buffer: usize) -> Self {
        Self {
            buffer: String::new(),
            max_buffer,
        }
    }

    /// Feeds a chunk and returns every complete event it produced.
    ///
    /// A trailing fragment is retained until the rest arrives, so no partial
    /// JSON is ever handed to the caller.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Transport`] when the retained fragment exceeds
    /// the configured bound, which means the peer is not speaking SSE.
    pub fn push(&mut self, chunk: &str) -> Result<Vec<String>, ProviderError> {
        self.buffer.push_str(chunk);

        // Normalise line endings first so the separator below is reliable
        // regardless of what the server sends.
        let normalised = self.buffer.replace("\r\n", "\n");

        // Only text after the last blank line can still be growing.
        let (complete, tail) = match normalised.rfind("\n\n") {
            Some(idx) => normalised.split_at(idx),
            // No separator yet: the entire buffer is an in-flight event.
            None => {
                if normalised.len() > self.max_buffer {
                    return Err(ProviderError::Transport(format!(
                        "SSE event exceeded {} bytes without a terminator; \
                         the response is probably not an event stream",
                        self.max_buffer
                    )));
                }
                self.buffer = normalised;
                return Ok(Vec::new());
            }
        };

        self.buffer = tail.trim_start_matches('\n').to_string();

        Ok(complete
            .split("\n\n")
            .filter_map(collect_data)
            .filter(|d| !d.is_empty())
            .collect())
    }

    /// Returns any buffered fragment, for callers that want the raw tail.
    pub fn take_buffered(&mut self) -> Option<String> {
        if self.buffer.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.buffer))
        }
    }

    /// Ends the stream, treating EOF as the event terminator.
    ///
    /// A provider that closes the connection immediately after its last frame,
    /// without the closing blank line, leaves a complete-looking event sitting in
    /// the buffer. Treating EOF as a terminator surfaces it. Without this the
    /// final frame of a turn is silently lost, which reads to the user as the
    /// model returning nothing.
    ///
    /// Returns an empty vector when nothing is pending, and runs the tail through
    /// the same `data:` extraction as a framed event.
    pub fn flush(&mut self) -> Vec<String> {
        let Some(tail) = self.take_buffered() else {
            return Vec::new();
        };
        let normalised = tail.replace("\r\n", "\n");
        collect_data(&normalised)
            .filter(|payload| !payload.is_empty())
            .into_iter()
            .collect()
    }
}

/// Default bound on an in-flight SSE event, in bytes.
///
/// Generous relative to a single event (the largest realistic one is a tool-call
/// fragment or a large base64-free image block) while small enough that a
/// runaway stream cannot matter against the gateway's RSS budget.
pub const DEFAULT_MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Extracts the `data:` payload from one event block, if it is complete.
///
/// Returns `None` for a block with no `data:` line yet, which means the event is
/// still arriving.
fn collect_data(block: &str) -> Option<String> {
    let mut payload = String::new();
    let mut saw_data = false;
    for line in block.lines() {
        if line.starts_with(':') {
            continue; // keep-alive comment
        }
        if let Some(rest) = line.strip_prefix("data:") {
            saw_data = true;
            // The space after `data:` is optional per the spec.
            payload.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            payload.push('\n');
        }
    }
    if !saw_data {
        return None;
    }
    Some(payload.trim_end().to_string())
}

/// Splits a raw text chunk into event payloads using a throwaway decoder.
///
/// Convenient for tests and for the non-streaming path, where the whole body is
/// available at once.
pub fn parse_events(chunk: &str) -> Vec<String> {
    // The whole body is available, so a trailing event without its closing blank
    // line is complete, not a fragment. Splitting on the separator and treating
    // the last piece as an event avoids buffering it back as pending.
    let normalised = chunk.replace("\r\n", "\n");
    normalised
        .split("\n\n")
        .filter_map(collect_data)
        .filter(|data| !data.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_a_single_event() {
        let events = parse_events("data: {\"a\":1}\n\n");
        assert_eq!(events, vec![r#"{"a":1}"#]);
    }

    #[test]
    fn extracts_several_events() {
        let events = parse_events("data: one\n\ndata: two\n\n");
        assert_eq!(events, vec!["one", "two"]);
    }

    #[test]
    fn handles_crlf_line_endings() {
        let events = parse_events("data: one\r\n\r\ndata: two\r\n\r\n");
        assert_eq!(events, vec!["one", "two"]);
    }

    #[test]
    fn tolerates_a_missing_space_after_the_field_name() {
        let events = parse_events("data:{\"a\":1}\n\n");
        assert_eq!(events, vec![r#"{"a":1}"#]);
    }

    #[test]
    fn ignores_keep_alive_comments() {
        let events = parse_events(": ping\n\ndata: real\n\n");
        assert_eq!(events, vec!["real"]);
    }

    #[test]
    fn retains_a_partial_event_until_it_completes() {
        let mut decoder = SseDecoder::new();
        // First chunk stops mid-payload.
        assert!(decoder.push("data: {\"partia").unwrap().is_empty());
        // Second completes it.
        assert_eq!(
            decoder.push("l\":1}\n\n").unwrap(),
            vec![r#"{"partial":1}"#]
        );
    }

    #[test]
    fn emits_completed_events_while_retaining_the_tail() {
        let mut decoder = SseDecoder::new();
        let events = decoder.push("data: a\n\ndata: b").unwrap();
        assert_eq!(events, vec!["a"]);
        assert!(
            decoder.take_buffered().is_some(),
            "the partial second event must be retained"
        );
    }

    #[test]
    fn a_frame_split_across_many_reads_is_reassembled() {
        // The regression this decoder exists for: a stateless per-chunk parse
        // loses everything before the last newline, silently truncating a
        // tool-call's JSON arguments.
        let mut decoder = SseDecoder::new();
        let frame = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":\"a.txt\"}"}}]}}]}"#;
        let wire = format!("data: {frame}\n\n");

        // A real chunk boundary can fall anywhere, including mid-line. Only the
        // first fragment carries the field name; the rest are continuation
        // bytes, exactly what a transport does when a frame spans reads. Feeding
        // the wire one character at a time is the worst case.
        let mut events = Vec::new();
        let mut iter = wire.chars();
        if let Some(first) = iter.next() {
            events.extend(decoder.push(&first.to_string()).unwrap());
        }
        for ch in iter {
            events.extend(decoder.push(&ch.to_string()).unwrap());
        }

        assert_eq!(
            events,
            vec![frame],
            "one character at a time is still one event"
        );
    }

    #[test]
    fn crlf_split_across_a_chunk_boundary_still_frames() {
        // The line-ending split is the classic case: `\r` ends one read and `\n`
        // starts the next, so a naive per-chunk parser sees no blank line.
        let mut decoder = SseDecoder::new();
        assert!(decoder.push("data: one\r").unwrap().is_empty());
        assert_eq!(decoder.push("\n\r\n").unwrap(), vec!["one"]);
    }

    #[test]
    fn an_unterminated_stream_is_rejected_rather_than_growing_forever() {
        let mut decoder = SseDecoder::with_max_buffer(64);
        let err = decoder.push(&"data: x".repeat(100)).unwrap_err();
        assert!(
            matches!(err, ProviderError::Transport(_)),
            "expected a transport error, got {err:?}"
        );
    }

    #[test]
    fn a_within_bounds_unterminated_event_is_still_buffered() {
        let mut decoder = SseDecoder::with_max_buffer(1024);
        assert!(
            decoder
                .push("data: short but unterminated")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            decoder.push("\n\n").unwrap(),
            vec!["short but unterminated"]
        );
    }

    #[test]
    fn ignores_events_with_no_data_line() {
        assert!(parse_events("event: ping\nid: 1\n\n").is_empty());
    }

    #[test]
    fn handles_an_empty_body() {
        assert!(parse_events("").is_empty());
    }

    #[test]
    fn handles_a_stream_that_ends_without_a_trailing_blank_line() {
        let events = parse_events("data: last");
        assert_eq!(events, vec!["last"]);
    }
    #[test]
    fn the_decoder_surfaces_a_trailing_event_that_never_got_its_blank_line() {
        // The real decoder, not the string-splitting helper. A provider that
        // closes the connection immediately after its last frame leaves a
        // complete-looking event in the buffer; treating EOF as the terminator
        // is what stops the final frame being silently lost.
        let mut decoder = SseDecoder::new();
        assert!(decoder.push("data: last").expect("push").is_empty());

        let flushed = decoder.flush();

        assert_eq!(flushed, vec!["last"]);
    }

    #[test]
    fn flushing_nothing_pending_yields_nothing() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.flush().is_empty());
    }

    #[test]
    fn a_complete_event_is_not_flushed_twice() {
        let mut decoder = SseDecoder::new();
        let events = decoder.push("data: one\n\n").expect("push");
        assert_eq!(events, vec!["one"]);
        // The event was already delivered; the buffer is empty.
        assert!(decoder.flush().is_empty());
    }

    #[test]
    fn a_trailing_event_with_several_data_lines_is_joined() {
        let mut decoder = SseDecoder::new();
        decoder.push("data: a\ndata: b").expect("push");
        let flushed = decoder.flush();
        assert_eq!(flushed, vec!["a\nb"]);
    }
}
