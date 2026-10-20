//! AWS event-stream binary framing, as used by `ConverseStream`.
//!
//! This is *not* Server-Sent Events. Where SSE is newline-delimited text, the
//! event stream is a sequence of binary frames:
//!
//! ```text
//! +---------------+---------------+---------------+
//! | total_length  | headers_length| prelude CRC32 |
//! +---------------+---------------+---------------+
//! | headers (repeated)                             |
//! | payload                                        |
//! +---------------+
//! | message CRC32 |
//! +---------------+
//! ```
//!
//! A frame's `:event-type` header names the event, and the payload is the JSON
//! body. Reading it with an SSE parser yields nothing at all, which is why the
//! Bedrock adapter reported `supports_streaming() == false` until this existed.
//!
//! Framing is validated rather than assumed. A truncated or corrupt frame is
//! dropped with a reason instead of being decoded into nonsense, because a
//! mis-parsed tool-call argument is far worse than a reported stream error.

use serde_json::Value;

/// One decoded frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// The `:event-type` header, e.g. `contentBlockDelta`.
    pub event_type: String,
    /// The payload, parsed as JSON. `Null` for an empty payload.
    pub payload: Value,
}

/// Why a frame could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// Fewer bytes than the prelude needs to describe the frame.
    Truncated { have: usize, need: usize },
    /// The prelude CRC or the message CRC did not match.
    ChecksumMismatch { frame: usize },
    /// `headers_length` or `total_length` is implausible.
    Malformed { frame: usize, reason: &'static str },
    /// The payload was not valid JSON.
    PayloadNotJson { frame: usize },
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { have, need } => {
                write!(f, "event stream truncated: {have} bytes, need {need}")
            }
            Self::ChecksumMismatch { frame } => {
                write!(f, "event stream frame {frame} failed its CRC check")
            }
            Self::Malformed { frame, reason } => {
                write!(f, "event stream frame {frame} is malformed: {reason}")
            }
            Self::PayloadNotJson { frame } => {
                write!(f, "event stream frame {frame} payload is not JSON")
            }
        }
    }
}

/// Accumulates bytes and yields complete frames.
///
/// One decoder per response, for the same reason the SSE decoder is per
/// response: a frame can straddle any read boundary, and a stateless per-chunk
/// parse drops everything before the last complete frame.
#[derive(Debug, Default)]
pub struct EventStreamDecoder {
    buffer: Vec<u8>,
    /// Frames decoded so far, so an error can name which frame was bad.
    index: usize,
    /// Upper bound on the buffer, so a peer that never completes a frame cannot
    /// grow it without limit in a process held to an idle-RSS budget.
    max_buffer: usize,
}

impl EventStreamDecoder {
    /// Prelude: total length, headers length, prelude CRC.
    const PRELUDE: usize = 12;
    /// Trailing message CRC.
    const TRAILER: usize = 4;

    /// Creates a decoder bounded at 16 MB, far above any real frame.
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            index: 0,
            max_buffer: 16 * 1024 * 1024,
        }
    }

    /// Bytes buffered but not yet forming a complete frame.
    pub fn buffered(&self) -> usize {
        self.buffer.len()
    }

    /// Feeds bytes and returns every frame now complete.
    ///
    /// A frame that fails validation is skipped and the decoder resynchronises on
    /// the next one, so one corrupt frame does not end the stream.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Result<Frame, FrameError>> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();

        loop {
            if self.buffer.len() < Self::PRELUDE {
                break;
            }
            let total_length = u32::from_be_bytes([
                self.buffer[0],
                self.buffer[1],
                self.buffer[2],
                self.buffer[3],
            ]) as usize;
            let headers_length = u32::from_be_bytes([
                self.buffer[4],
                self.buffer[5],
                self.buffer[6],
                self.buffer[7],
            ]) as usize;
            let prelude_crc = u32::from_be_bytes([
                self.buffer[8],
                self.buffer[9],
                self.buffer[10],
                self.buffer[11],
            ]);

            if crc32(&self.buffer[0..8]) != prelude_crc {
                frames.push(Err(FrameError::ChecksumMismatch { frame: self.index }));
                self.index += 1;
                // Resynchronise by discarding everything; a bad prelude means the
                // framing is lost, so there is no safe offset to resume from.
                self.buffer.clear();
                break;
            }

            // A length that cannot fit is either corruption or a peer we should
            // not keep buffering for.
            let sane = total_length > Self::PRELUDE
                && total_length > headers_length + Self::PRELUDE
                && total_length <= self.max_buffer;
            if !sane {
                frames.push(Err(FrameError::Malformed {
                    frame: self.index,
                    reason: "frame length is out of range",
                }));
                self.index += 1;
                self.buffer.clear();
                break;
            }

            if self.buffer.len() < total_length {
                break;
            }

            let frame_bytes = self.buffer[..total_length].to_vec();
            let body = &frame_bytes[..total_length - Self::TRAILER];
            let message_crc = u32::from_be_bytes([
                frame_bytes[total_length - 4],
                frame_bytes[total_length - 3],
                frame_bytes[total_length - 2],
                frame_bytes[total_length - 1],
            ]);

            self.buffer.drain(..total_length);

            if crc32(body) != message_crc {
                frames.push(Err(FrameError::ChecksumMismatch { frame: self.index }));
                self.index += 1;
                continue;
            }

            let headers = &body[Self::PRELUDE..Self::PRELUDE + headers_length];
            let payload = &body[Self::PRELUDE + headers_length..];

            match decode_headers(headers) {
                Some(event_type) => {
                    let value = if payload.is_empty() {
                        Value::Null
                    } else {
                        match serde_json::from_slice::<Value>(payload) {
                            Ok(value) => value,
                            Err(_) => {
                                frames.push(Err(FrameError::PayloadNotJson { frame: self.index }));
                                self.index += 1;
                                continue;
                            }
                        }
                    };
                    frames.push(Ok(Frame {
                        event_type,
                        payload: value,
                    }));
                }
                None => {
                    frames.push(Err(FrameError::Malformed {
                        frame: self.index,
                        reason: "header block could not be parsed",
                    }));
                }
            }
            self.index += 1;
        }

        frames
    }
}

/// Extracts `:event-type` from a header block.
///
/// Every header is walked rather than assuming a position, because the wire
/// format does not require them to be in the order this function cares about.
fn decode_headers(mut bytes: &[u8]) -> Option<String> {
    while !bytes.is_empty() {
        // Layout: 1-byte name length, the name, a 1-byte value type, then the
        // value. Each step must advance past what was just read, or the next
        // field is read out of the wrong slice.
        let name_len = *bytes.first()? as usize;
        let after_length = bytes.get(1..)?;

        let name = std::str::from_utf8(after_length.get(..name_len)?).ok()?;
        let after_name = after_length.get(name_len..)?;

        let value_type = *after_name.first()?;
        let mut rest = after_name.get(1..)?;

        // 7 is the only type this format uses for headers: a UTF-8 string with a
        // 2-byte length prefix. Others are skipped rather than mis-parsed.
        if value_type != 7 {
            return None;
        }
        let value_len = u16::from_be_bytes([*rest.first()?, *rest.get(1)?]) as usize;
        rest = rest.get(2..)?;
        let value = std::str::from_utf8(rest.get(..value_len)?).ok()?;
        rest = rest.get(value_len..)?;

        if name == ":event-type" {
            return Some(value.to_string());
        }
        bytes = rest;
    }
    None
}

/// CRC-32 as used by the event stream: the IEEE polynomial, same value as
/// zlib's and Python's `binascii.crc32`.
///
/// Implemented with a table because it runs per byte of every frame.
/// Computes the CRC-32 used by the AWS event-stream framing.
///
/// Standard CRC-32 (the same polynomial botocore uses), not CRC-32C. The
/// decoder checks it, so a frame built with the wrong variant is rejected --
/// which is why this is public: the test encoder has to agree with it.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_vectors() {
        // Standard CRC-32/ISO-HDLC check values.
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"a"), 0xE8B7_BE43);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            crc32(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
    }

    /// Builds a frame the way the encoder does, so the unit tests do not depend
    /// on the golden file being present.
    fn encode(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let mut header_bytes = Vec::new();
        for (name, value) in headers {
            header_bytes.push(name.len() as u8);
            header_bytes.extend_from_slice(name.as_bytes());
            header_bytes.push(7);
            header_bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
            header_bytes.extend_from_slice(value.as_bytes());
        }
        let total = 12 + header_bytes.len() + payload.len() + 4;
        let mut prelude = Vec::new();
        prelude.extend_from_slice(&(total as u32).to_be_bytes());
        prelude.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
        let prelude_crc = crc32(&prelude);

        let mut body = prelude.to_vec();
        body.extend_from_slice(&prelude_crc.to_be_bytes());
        body.extend_from_slice(&header_bytes);
        body.extend_from_slice(payload);
        let message_crc = crc32(&body);
        body.extend_from_slice(&message_crc.to_be_bytes());
        body
    }

    fn standard_headers(event_type: &'static str) -> Vec<(&'static str, &'static str)> {
        vec![
            (":message-type", "event"),
            (":event-type", event_type),
            (":content-type", "application/json"),
        ]
    }

    #[test]
    fn a_single_frame_is_decoded() {
        let bytes = encode(
            &standard_headers("contentBlockDelta"),
            br#"{"contentBlockIndex":0,"delta":{"text":"hi"}}"#,
        );
        let mut decoder = EventStreamDecoder::new();
        let frames = decoder.push(&bytes);
        assert_eq!(frames.len(), 1);
        let frame = frames[0].as_ref().expect("frame decodes");
        assert_eq!(frame.event_type, "contentBlockDelta");
        assert_eq!(frame.payload["delta"]["text"], serde_json::json!("hi"));
    }

    #[test]
    fn several_frames_in_one_read_are_all_decoded() {
        let mut bytes = encode(&standard_headers("messageStart"), br#"{"a":1}"#);
        bytes.extend(encode(&standard_headers("messageStop"), br#"{"b":2}"#));
        let mut decoder = EventStreamDecoder::new();
        let frames = decoder.push(&bytes);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].as_ref().unwrap().event_type, "messageStart");
        assert_eq!(frames[1].as_ref().unwrap().event_type, "messageStop");
    }

    #[test]
    fn a_frame_split_across_reads_is_reassembled() {
        // The bug this whole decoder exists to prevent: a stateless per-chunk
        // parse drops the first frame and mangles the second.
        let mut bytes = Vec::new();
        bytes.extend(encode(&standard_headers("messageStart"), br#"{"n":1}"#));
        bytes.extend(encode(
            &standard_headers("contentBlockDelta"),
            br#"{"t":"x"}"#,
        ));

        let mut decoder = EventStreamDecoder::new();
        let mut collected = Vec::new();
        for byte in bytes {
            for frame in decoder.push(&[byte]).into_iter().flatten() {
                collected.push(frame);
            }
        }
        assert_eq!(collected.len(), 2, "one byte at a time must still yield 2");
        assert_eq!(collected[1].payload["t"], serde_json::json!("x"));
    }

    #[test]
    fn a_partial_frame_is_kept_until_complete() {
        let bytes = encode(
            &standard_headers("messageStop"),
            br#"{"stopReason":"end_turn"}"#,
        );
        let mut decoder = EventStreamDecoder::new();
        assert!(decoder.push(&bytes[..10]).is_empty());
        assert!(decoder.push(&bytes[10..20]).is_empty());
        assert_eq!(decoder.buffered(), 20);
        let frames = decoder.push(&bytes[20..]);
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn a_corrupt_checksum_is_reported_rather_than_decoded() {
        let mut bytes = encode(&standard_headers("messageStop"), br#"{"a":1}"#);
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let mut decoder = EventStreamDecoder::new();
        let frames = decoder.push(&bytes);
        assert_eq!(frames.len(), 1);
        assert!(matches!(
            frames[0],
            Err(FrameError::ChecksumMismatch { frame: 0 })
        ));
    }

    #[test]
    fn a_corrupt_prelude_is_reported_and_resynchronises() {
        let mut bytes = encode(&standard_headers("messageStop"), br#"{"a":1}"#);
        bytes[0] ^= 0xFF; // total_length, which invalidates the prelude CRC
        let mut decoder = EventStreamDecoder::new();
        let frames = decoder.push(&bytes);
        assert!(matches!(
            frames[0],
            Err(FrameError::ChecksumMismatch { frame: 0 })
        ));
        assert_eq!(decoder.buffered(), 0, "the decoder must not wedge");
    }

    #[test]
    fn an_implausible_length_does_not_buffer_without_limit() {
        let mut bytes = vec![0u8; 12];
        bytes[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
        bytes[4..8].copy_from_slice(&0u32.to_be_bytes());
        let prelude_crc = crc32(&bytes[0..8]);
        bytes[8..12].copy_from_slice(&prelude_crc.to_be_bytes());
        let mut decoder = EventStreamDecoder::new();
        let frames = decoder.push(&bytes);
        assert!(matches!(frames[0], Err(FrameError::Malformed { .. })));
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn an_empty_payload_decodes_to_null() {
        let bytes = encode(&standard_headers("ping"), b"");
        let mut decoder = EventStreamDecoder::new();
        let frames = decoder.push(&bytes);
        assert_eq!(frames[0].as_ref().unwrap().payload, Value::Null);
    }

    #[test]
    fn a_payload_that_is_not_json_is_reported() {
        let bytes = encode(&standard_headers("contentBlockDelta"), b"not json");
        let mut decoder = EventStreamDecoder::new();
        let frames = decoder.push(&bytes);
        assert!(matches!(frames[0], Err(FrameError::PayloadNotJson { .. })));
    }

    #[test]
    fn a_bad_frame_does_not_end_the_stream() {
        let mut bytes = encode(&standard_headers("messageStart"), b"{broken");
        bytes.extend(encode(&standard_headers("messageStop"), br#"{"ok":1}"#));
        let mut decoder = EventStreamDecoder::new();
        let frames = decoder.push(&bytes);
        assert_eq!(frames.len(), 2);
        assert!(frames[0].is_err());
        assert_eq!(frames[1].as_ref().unwrap().event_type, "messageStop");
    }
    #[test]
    fn every_frame_error_says_what_went_wrong() {
        // These messages end up in a log the operator reads when a provider
        // misbehaves. "an error occurred" tells them nothing.
        let truncated = FrameError::Truncated { have: 10, need: 40 };
        let text = truncated.to_string();
        assert!(text.contains("truncated"), "{text}");
        assert!(text.contains("10"), "{text}");
        assert!(text.contains("40"), "{text}");

        let checksum = FrameError::ChecksumMismatch { frame: 3 };
        let text = checksum.to_string();
        assert!(text.contains("CRC"), "{text}");
        assert!(text.contains('3'), "{text}");

        let malformed = FrameError::Malformed {
            frame: 2,
            reason: "header block could not be parsed",
        };
        let text = malformed.to_string();
        assert!(text.contains("malformed"), "{text}");
        assert!(text.contains("header block"), "{text}");

        let not_json = FrameError::PayloadNotJson { frame: 7 };
        let text = not_json.to_string();
        assert!(text.contains("not JSON"), "{text}");
        assert!(text.contains('7'), "{text}");
    }

    #[test]
    fn a_header_block_with_an_unknown_value_type_is_rejected() {
        // Type 7 is the only one this format uses. Others are skipped rather
        // than mis-parsed, which means the frame cannot be trusted.
        let mut bytes = Vec::new();
        bytes.push(11); // name length
        bytes.extend_from_slice(b":event-type");
        bytes.push(9); // not 7
        bytes.extend_from_slice(&[0, 1]);
        bytes.push(b'x');
        assert!(decode_headers(&bytes).is_none());
    }

    #[test]
    fn a_header_block_with_no_event_type_is_rejected() {
        let mut bytes = Vec::new();
        bytes.push(9); // name length
        bytes.extend_from_slice(b":other");
        bytes.push(7);
        bytes.extend_from_slice(&[0, 1]);
        bytes.push(b'x');
        assert!(decode_headers(&bytes).is_none());
    }

    #[test]
    fn a_header_block_that_runs_out_is_rejected() {
        // A truncated name must not read out of bounds.
        assert!(decode_headers(&[5, b':']).is_none());
        assert!(decode_headers(&[]).is_none());
    }

    #[test]
    fn a_frame_with_a_corrupt_header_block_is_reported_as_malformed() {
        // The decoder must not silently skip it: dropping the remainder looks
        // exactly like the model finishing early.
        let mut decoder = EventStreamDecoder::new();
        // A valid prelude and length, but the header block is nonsense.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&20u32.to_be_bytes());
        bytes.extend_from_slice(&4u32.to_be_bytes());
        let prelude_crc = crc32(&bytes[..8]);
        bytes.extend_from_slice(&prelude_crc.to_be_bytes());
        bytes.extend_from_slice(&[0xff, 0xff, 0xff, 0xff]);
        let body_crc = crc32(&bytes);
        bytes.extend_from_slice(&body_crc.to_be_bytes());

        let frames = decoder.push(&bytes);

        assert!(
            frames
                .iter()
                .any(|f| matches!(f, Err(FrameError::Malformed { .. }))),
            "{frames:?}"
        );
    }
}
