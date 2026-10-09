//! Streaming behaviour that needs a real socket.
//!
//! Kept out of the unit tests because they must bind a port and hold a
//! connection open, which is slower and flakier than the rest.

use std::time::Duration;

use nanobot_config::ProviderConfig;
use nanobot_provider::{
    CompletionRequest, NullSink, OpenAiCompatProvider, Provider, StopReason, StreamEvent,
};
use nanobot_types::Message;

/// A server that answers 200 with an SSE header, sends some frames, then stops.
///
/// Models the failure that motivated the per-chunk deadline: NVIDIA NIM accepts
/// the request and then goes silent while its worker pool is saturated.
async fn spawn_stalling_server(chunks: &'static [&'static str], stall: Duration) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };

        // Drain the request head without parsing it; the provider sends the
        // body in the same write, but reading to "\r\n\r\n" is enough.
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf).await;

        let head = "HTTP/1.1 200 OK\r\n\
                    Content-Type: text/event-stream\r\n\
                    Cache-Control: no-cache\r\n\
                    Connection: close\r\n\r\n";
        if socket.write_all(head.as_bytes()).await.is_err() {
            return;
        }

        for frame in chunks {
            if socket.write_all(frame.as_bytes()).await.is_err() {
                return;
            }
        }
        let _ = socket.flush().await;

        // Go quiet. The provider must notice rather than wait out its total
        // request timeout.
        tokio::time::sleep(stall).await;
        drop(socket);
    });

    format!("http://{addr}")
}

/// Returns a provider pointed at `base` with a short chunk deadline.
fn provider_with_chunk_timeout(base: &str, chunk_timeout: Duration) -> OpenAiCompatProvider {
    OpenAiCompatProvider::with_chunk_timeout(
        "stall-test",
        Some(base),
        ProviderConfig {
            api_key: Some("sk-test-not-real".into()),
            ..Default::default()
        },
        30.0,
        chunk_timeout,
    )
    .expect("provider should build")
}

/// A sink that records whether anything arrived before the stall.
#[derive(Default)]
struct Recorder {
    text: String,
}

impl nanobot_provider::EventSink for Recorder {
    fn on_event(&mut self, event: StreamEvent) -> Result<(), nanobot_types::ProviderError> {
        if let StreamEvent::TextDelta(d) = event {
            self.text.push_str(&d);
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_stalled_stream_fails_at_the_chunk_deadline_not_the_total() {
    // One chunk arrives, then silence. The chunk deadline is 300 ms; the total
    // request timeout is 30 s. If this returns in well under a second, the
    // per-chunk layer is doing the work.
    let base = spawn_stalling_server(
        &["data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n"],
        Duration::from_secs(10),
    )
    .await;

    let provider = provider_with_chunk_timeout(&base, Duration::from_millis(300));
    let request = CompletionRequest::simple("m", vec![Message::user("hi")]);
    let mut recorder = Recorder::default();

    let started = std::time::Instant::now();
    let result = provider.complete(&request, &mut recorder).await;
    let elapsed = started.elapsed();

    match result {
        Err(nanobot_types::ProviderError::Timeout(secs)) => {
            assert!(
                (secs - 0.3).abs() < 0.05,
                "should report the chunk deadline, got {secs}"
            );
        }
        Err(other) => panic!("expected a timeout, got {other:?}"),
        Ok(_) => panic!("a stalled stream must not be reported as success"),
    }

    assert!(
        elapsed < Duration::from_secs(5),
        "should fail fast on the chunk deadline, took {elapsed:?}"
    );
    assert_eq!(
        recorder.text, "partial",
        "text received before the stall is still delivered"
    );
}

#[tokio::test]
async fn a_stream_that_ends_cleanly_is_not_a_timeout() {
    let base = spawn_stalling_server(
        &[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"world\"}}],\"finish_reason\":\"stop\"}\n\n",
            "data: [DONE]\n\n",
        ],
        Duration::from_millis(50),
    )
    .await;

    let provider = provider_with_chunk_timeout(&base, Duration::from_secs(5));
    let request = CompletionRequest::simple("m", vec![Message::user("hi")]);
    let mut recorder = Recorder::default();

    let completion = provider
        .complete(&request, &mut recorder)
        .await
        .expect("should succeed");
    assert_eq!(completion.text, "hello world");
    assert_eq!(recorder.text, "hello world");
}

#[tokio::test]
async fn slow_but_progressing_chunks_are_not_treated_as_stalled() {
    // Gaps must be shorter than the deadline. A model that thinks for a second
    // between tokens is normal and must not be cut off.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        if socket.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for word in ["slow", "but", "arriving"] {
            let frame =
                format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{word}\"}}}}]}}\n\n");
            if socket.write_all(frame.as_bytes()).await.is_err() {
                return;
            }
            let _ = socket.flush().await;
            // Well under the 1 s deadline, but long enough that a naive
            // implementation could trip.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let _ = socket.write_all(b"data: [DONE]\n\n").await;
        let _ = socket.flush().await;
        drop(socket);
    });

    let provider = provider_with_chunk_timeout(&format!("http://{addr}"), Duration::from_secs(1));
    let request = CompletionRequest::simple("m", vec![Message::user("hi")]);
    let mut sink = NullSink;

    let completion = provider
        .complete(&request, &mut sink)
        .await
        .expect("should succeed");
    assert_eq!(completion.text, "slowbutarriving");
}

use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn a_stream_ending_mid_frame_still_delivers_that_frame() {
    // A provider that closes the connection immediately after the last frame,
    // without the closing blank line, would otherwise lose a whole turn: the
    // final event is still sitting in the decoder when the stream ends.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        if socket.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        // One complete event, then EOF with no trailing blank line and no
        // `[DONE]` terminator at all.
        let body = concat!(
            r#"data: {"choices":[{"delta":{"content":"no terminator"},"#,
            r#""finish_reason":"stop"}]}"#
        );
        let _ = socket.write_all(body.as_bytes()).await;
        let _ = socket.flush().await;
        drop(socket);
    });

    let provider = provider_with_chunk_timeout(&format!("http://{addr}"), Duration::from_secs(5));
    let request = CompletionRequest::simple("m", vec![Message::user("hi")]);
    let mut sink = NullSink;

    let completion = provider
        .complete(&request, &mut sink)
        .await
        .expect("should succeed");

    assert_eq!(
        completion.text, "no terminator",
        "the final frame was discarded at EOF"
    );
    assert_eq!(completion.stop_reason, StopReason::EndTurn);
}

#[tokio::test]
async fn a_tool_call_split_across_packets_survives() {
    // A provider may flush a single SSE frame across several TCP segments. A
    // stateless per-chunk parse drops everything before the last newline, which
    // truncates the tool arguments into invalid JSON and surfaces to the user
    // as a tool failure rather than a transport bug.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");

    // One complete frame, delivered in fragments that split mid-JSON.
    let frame = concat!(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","#,
        r#""function":{"name":"read_file","arguments":"{\"path\":\"notes\","#,
        r#"\"line\":5}"}}]}}]}"#,
        "\n\ndata: [DONE]\n\n"
    );

    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        if socket.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        let _ = socket.flush().await;
        // Cut the frame at deliberately awkward points: inside the tool name
        // and inside the arguments object.
        let mut rest = frame;
        for size in [40usize, 25, 30, 60, 20, 999] {
            let take = size.min(rest.len());
            let _ = socket.write_all(&rest.as_bytes()[..take]).await;
            let _ = socket.flush().await;
            rest = &rest[take..];
            // Long enough that each fragment lands as its own TCP segment, so the
            // decoder is genuinely exercised rather than handed one blob.
            tokio::time::sleep(Duration::from_millis(20)).await;
            if rest.is_empty() {
                break;
            }
        }
        drop(socket);
    });

    let provider = provider_with_chunk_timeout(&format!("http://{addr}"), Duration::from_secs(5));
    let request = CompletionRequest::simple("m", vec![Message::user("hi")]);
    let mut sink = NullSink;

    let completion = provider
        .complete(&request, &mut sink)
        .await
        .expect("should succeed");

    assert_eq!(
        completion.tool_calls.len(),
        1,
        "the tool call must survive fragmentation"
    );
    let call = &completion.tool_calls[0];
    assert_eq!(
        call.name, "read_file",
        "tool name split across packets was corrupted"
    );
    assert_eq!(
        call.arguments,
        serde_json::json!({"path": "notes", "line": 5}),
        "tool arguments split across packets were corrupted"
    );
    assert_eq!(completion.stop_reason, StopReason::ToolUse);
}
