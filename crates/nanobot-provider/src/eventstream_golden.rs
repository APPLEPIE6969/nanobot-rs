//! The event-stream parser against frames produced by botocore.
//!
//! `fixtures_eventstream.json` was encoded by `botocore.eventstream.crc32`, the
//! implementation every AWS SDK uses. Parsing frames this port built itself
//! would only prove it agrees with its own reading of the specification; these
//! prove it agrees with AWS's.
//!
//! Regenerate with
//! `D:\nanobot-py\nanobot\scripts\golden_eventstream_frames.py`.

use crate::eventstream::{EventStreamDecoder, FrameError};
use serde_json::Value;

fn golden() -> Value {
    serde_json::from_str(include_str!("fixtures_eventstream.json")).expect("fixture is valid JSON")
}

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex digit"))
        .collect()
}

#[test]
fn the_fixture_names_the_reference_implementation() {
    assert_eq!(
        golden()["source"]["impl"],
        serde_json::json!("botocore.eventstream.crc32")
    );
}

/// Decodes every case and reports the ones that did not produce a frame.
///
/// Split out so the failure path can be tested. The interesting behaviour of a
/// golden checker is what it does when the fixture *does not* match -- and that
/// is exactly the path a passing run never takes.
fn decode_cases(cases: &[serde_json::Value]) -> (usize, Vec<String>) {
    let mut decoder = EventStreamDecoder::new();
    let mut decoded = 0usize;
    let mut failures: Vec<String> = Vec::new();

    for case in cases {
        let bytes = decode_hex(case["frame_hex"].as_str().expect("frame hex"));
        let frames = decoder.push(&bytes);
        let name = case["name"].as_str().unwrap();

        match frames.as_slice() {
            [Ok(frame)] => {
                assert_eq!(
                    frame.event_type,
                    case["event_type"].as_str().unwrap(),
                    "event type for `{name}`"
                );
                // The payload must round-trip to the event the encoder was given.
                if let Some(expected) = case["event"].as_object() {
                    for (key, value) in expected {
                        assert_eq!(
                            &frame.payload[key.as_str()],
                            value,
                            "payload field `{key}` for `{name}`"
                        );
                    }
                }
                decoded += 1;
            }
            other => failures.push(format!("`{name}` produced {other:?}")),
        }
    }

    (decoded, failures)
}

#[test]
fn every_botocore_frame_is_decoded_with_its_event_type() {
    let fixture = golden();
    let cases = fixture["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 11, "fixture is trimmed deliberately");

    let (decoded, failures) = decode_cases(cases);

    let summary = format!(
        "{} of {} botocore frames failed to decode:\n  {}",
        failures.len(),
        cases.len(),
        failures.join("\n  ")
    );
    assert!(failures.is_empty(), "{summary}");
    assert_eq!(decoded, cases.len());
    println!(
        "event stream: {decoded}/{} botocore frames decoded",
        cases.len()
    );
}

#[test]
fn a_frame_that_does_not_decode_is_reported() {
    // The failure path, tested directly. A checker that only ever sees good
    // input has not been shown that it notices bad input.
    let bad = serde_json::json!({
        "name": "a frame that is not one",
        "frame_hex": "00000000",
        "event_type": "messageStart"
    });

    let (decoded, failures) = decode_cases(std::slice::from_ref(&bad));

    assert_eq!(decoded, 0);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains("a frame that is not one"),
        "{failures:?}"
    );
}

#[test]
fn a_botocore_frame_split_byte_by_byte_still_decodes() {
    // The framing bug this decoder exists to prevent: a stateless per-chunk parse
    // drops the frame and hands the tool executor half an argument object.
    let fixture = golden();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "content_block_delta_tool_input")
        .expect("tool-input frame exists");
    let bytes = decode_hex(case["frame_hex"].as_str().unwrap());

    let mut decoder = EventStreamDecoder::new();
    let mut collected = Vec::new();
    for byte in &bytes {
        for frame in decoder.push(&[*byte]).into_iter().flatten() {
            collected.push(frame);
        }
    }
    assert_eq!(collected.len(), 1, "one byte at a time must still yield 1");
    // The streamed tool arguments are a JSON *string* fragment, not an object,
    // and reassembling them wrongly is what corrupts a tool call.
    assert_eq!(
        collected[0].payload["delta"]["toolUse"]["input"],
        serde_json::json!(r#"{"path":"a"#)
    );
}

#[test]
fn a_concatenated_botocore_stream_yields_every_frame_in_order() {
    let fixture = golden();
    let cases = fixture["cases"].as_array().unwrap();
    let names: Vec<String> = ["message_start", "content_block_delta_text", "message_stop"]
        .iter()
        .map(|wanted| {
            cases
                .iter()
                .find(|c| c["name"] == *wanted)
                .expect("frame exists")["frame_hex"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();

    let mut all = String::new();
    for hex in &names {
        all.push_str(hex);
    }
    let bytes = decode_hex(&all);

    let mut decoder = EventStreamDecoder::new();
    let frames: Vec<_> = decoder
        .push(&bytes)
        .into_iter()
        .filter_map(Result::ok)
        .collect();

    assert_eq!(frames.len(), 3, "three frames must survive one read");
    assert_eq!(frames[0].event_type, "messageStart");
    assert_eq!(frames[1].event_type, "contentBlockDelta");
    assert_eq!(frames[2].event_type, "messageStop");
}

#[test]
fn a_corrupt_botocore_frame_is_reported_and_the_stream_continues() {
    // One bad frame must not end the turn: dropping the rest would look like the
    // model finishing early.
    let fixture = golden();
    let cases = fixture["cases"].as_array().unwrap();
    let first = decode_hex(
        cases.iter().find(|c| c["name"] == "message_start").unwrap()["frame_hex"]
            .as_str()
            .unwrap(),
    );
    let second = decode_hex(
        cases.iter().find(|c| c["name"] == "message_stop").unwrap()["frame_hex"]
            .as_str()
            .unwrap(),
    );

    let mut corrupt = first.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xFF;
    corrupt.extend(second);

    let mut decoder = EventStreamDecoder::new();
    let frames = decoder.push(&corrupt);
    assert!(
        frames
            .iter()
            .any(|f| matches!(f, Err(FrameError::ChecksumMismatch { .. }))),
        "a flipped byte must be caught: {frames:?}"
    );
    assert_eq!(
        frames.len(),
        2,
        "the good frame after the bad one must still arrive"
    );
}
