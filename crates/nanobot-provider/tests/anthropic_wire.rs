//! Anthropic adapter behaviour that needs a real socket.
//!
//! The unit tests in `anthropic.rs` cover body construction and event folding.
//! These cover the parts that only exist on the wire: the headers, the URL, and
//! whether an HTTP 200 carrying an error event is reported as a failure.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nanobot_config::ProviderConfig;
use nanobot_provider::{CompletionRequest, NullSink, Provider, StopReason};
use nanobot_types::Message;

/// What the fake server observed about the request.
#[derive(Debug, Default)]
struct Captured {
    request_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        let needle = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == needle)
            .map(|(_, v)| v.as_str())
    }
}

/// Serves one canned SSE body and records the request it received.
async fn spawn_capturing_server(response_body: &'static str) -> (String, Arc<Mutex<Captured>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured = Arc::new(Mutex::new(Captured::default()));

    let sink = Arc::clone(&captured);
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };

        // Read headers, then keep reading until Content-Length bytes of body
        // have arrived. A fixed number of reads would either truncate the body or
        // block until the client gave up, which stalls the whole suite.
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        let header_end = loop {
            match socket.read(&mut buf).await {
                Ok(0) | Err(_) => break None,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(idx) = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                    {
                        break Some(idx);
                    }
                }
            }
        };
        let Some(header_end) = header_end else { return };

        let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let content_length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(0);

        let mut body_bytes = raw.len().saturating_sub(header_end);
        while body_bytes < content_length {
            match socket.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    body_bytes += n;
                }
            }
        }
        let body = String::from_utf8_lossy(&raw[header_end.min(raw.len())..]).to_string();

        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default().to_string();
        let headers = lines
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            })
            .collect();

        {
            let mut guard = sink.lock().expect("capture lock");
            guard.request_line = request_line;
            guard.headers = headers;
            guard.body = body;
        }

        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(response_body.as_bytes()).await;
        let _ = socket.flush().await;
        drop(socket);
    });

    (format!("http://{addr}"), captured)
}

/// A provider pointed at `base`, authenticated with a placeholder.
fn provider_for(base: &str) -> nanobot_provider::AnthropicProvider {
    nanobot_provider::AnthropicProvider::with_chunk_timeout(
        "anthropic",
        Some(base),
        ProviderConfig {
            api_key: Some("sk-ant-test-not-real".into()),
            ..Default::default()
        },
        30.0,
        Duration::from_secs(5),
    )
    .expect("provider should build")
}

#[tokio::test]
async fn it_authenticates_with_the_headers_this_api_requires() {
    // Missing `x-api-key` or a wrong version header is a 401/400 from Anthropic,
    // and `Authorization: Bearer` is simply not how this API authenticates.
    let (base, captured) = spawn_capturing_server("data: {}\n\ndata: {}\n\n").await;

    let provider = provider_for(&base);
    let request = CompletionRequest::simple("claude-opus-4-5", vec![Message::user("hi")]);
    let mut sink = NullSink;
    let _ = provider.complete(&request, &mut sink).await;

    let guard = captured.lock().expect("capture lock");
    assert_eq!(guard.request_line, "POST /v1/messages HTTP/1.1");
    assert_eq!(guard.header("x-api-key"), Some("sk-ant-test-not-real"));
    assert_eq!(guard.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(guard.header("content-type"), Some("application/json"));
    assert!(
        guard.header("authorization").is_none(),
        "this API uses x-api-key, not an Authorization bearer"
    );
}

#[tokio::test]
async fn the_system_prompt_is_a_top_level_field_and_never_becomes_a_message() {
    let (base, captured) = spawn_capturing_server("data: {}\n\ndata: {}\n\n").await;

    let provider = provider_for(&base);
    let request = CompletionRequest::simple(
        "claude-opus-4-5",
        vec![Message::system("be terse"), Message::user("hi")],
    );
    let mut sink = NullSink;
    let _ = provider.complete(&request, &mut sink).await;

    let guard = captured.lock().expect("capture lock");
    let body: serde_json::Value =
        serde_json::from_str(guard.body.trim()).expect("body should be JSON");
    // A block array, so the system prompt can be cacheable. Captured from
    // upstream v0.3.5, which sends this shape rather than a bare string.
    assert_eq!(
        body["system"],
        serde_json::json!([{
            "type": "text",
            "text": "be terse",
            "cache_control": { "type": "ephemeral" }
        }])
    );
    let messages = body["messages"].as_array().expect("messages array");
    assert!(
        !messages
            .iter()
            .any(|m| m["role"] == serde_json::json!("system")),
        "this API has no system role; a system message would be rejected"
    );
}

#[tokio::test]
async fn a_full_turn_streams_into_one_completion() {
    let body = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":31}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\
         \"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\
         \"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\
         \"delta\":{\"type\":\"text_delta\",\"text\":\" there\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\
         \"usage\":{\"output_tokens\":9}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let (base, _) = spawn_capturing_server(body).await;

    let provider = provider_for(&base);
    let request = CompletionRequest::simple("claude-opus-4-5", vec![Message::user("hi")]);
    let mut sink = NullSink;

    let completion = provider
        .complete(&request, &mut sink)
        .await
        .expect("should succeed");
    assert_eq!(completion.text, "Hello there");
    assert_eq!(completion.stop_reason, StopReason::EndTurn);
    assert_eq!(completion.usage.input_tokens, 31);
    assert_eq!(completion.usage.output_tokens, 9);
}

#[tokio::test]
async fn a_tool_call_split_across_packets_reassembles() {
    // The single most dangerous failure mode for this adapter: truncated
    // arguments JSON reaching the executor as an invalid object.
    let body = concat!(
        "data: {\"type\":\"content_block_start\",\"index\":2,\
         \"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\
         \"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\
         \"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\":\\\"notes\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\
         \"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\".md\\\",\\\"line\\\":3}\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let (base, _) = spawn_capturing_server(body).await;

    let provider = provider_for(&base);
    let request = CompletionRequest::simple("claude-opus-4-5", vec![Message::user("read it")]);
    let mut sink = NullSink;

    let completion = provider
        .complete(&request, &mut sink)
        .await
        .expect("should succeed");

    assert_eq!(completion.tool_calls.len(), 1);
    let call = &completion.tool_calls[0];
    assert_eq!(call.name, "read_file");
    assert_eq!(call.id, "toolu_1");
    assert_eq!(
        call.arguments,
        serde_json::json!({"path": "notes.md", "line": 3}),
        "arguments were corrupted by fragment reassembly"
    );
    assert_eq!(completion.stop_reason, StopReason::ToolUse);
}

#[tokio::test]
async fn an_error_event_on_a_200_response_fails_the_turn() {
    // Anthropic reports overload as an event on a 200 response. Treating that as
    // success yields an empty turn, which reads to the user as a silent crash.
    let body = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n",
        "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\
         \"message\":\"Overloaded\"}}\n\n"
    );
    let (base, _) = spawn_capturing_server(body).await;

    let provider = provider_for(&base);
    let request = CompletionRequest::simple("claude-opus-4-5", vec![Message::user("hi")]);
    let mut sink = NullSink;

    let err = provider
        .complete(&request, &mut sink)
        .await
        .expect_err("an error event must fail the turn");
    match err {
        nanobot_types::ProviderError::Http { message, .. } => {
            assert!(message.contains("Overloaded"), "got {message}");
        }
        other => panic!("expected an HTTP error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_stalled_stream_fails_at_the_chunk_deadline() {
    // Same three-layer timeout requirement as the OpenAI-compatible adapter.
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
        let frame = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{}}}\n\n";
        let _ = socket.write_all(frame.as_bytes()).await;
        let _ = socket.flush().await;
        // Go quiet, as an overloaded provider does.
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(socket);
    });

    let provider = nanobot_provider::AnthropicProvider::with_chunk_timeout(
        "anthropic",
        Some(&format!("http://{addr}")),
        ProviderConfig {
            api_key: Some("k".into()),
            ..Default::default()
        },
        30.0,
        Duration::from_millis(300),
    )
    .expect("provider");

    let request = CompletionRequest::simple("m", vec![Message::user("hi")]);
    let mut sink = NullSink;

    let started = std::time::Instant::now();
    let err = provider
        .complete(&request, &mut sink)
        .await
        .expect_err("a stalled stream must not be reported as success");
    let elapsed = started.elapsed();

    assert!(
        matches!(err, nanobot_types::ProviderError::Timeout(_)),
        "expected a timeout, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "should fail on the chunk deadline, took {elapsed:?}"
    );
}

#[tokio::test]
async fn the_factory_routes_anthropic_to_the_native_adapter() {
    // The default model is `anthropic/claude-opus-4-5`. If routing ever sends it
    // to the OpenAI-compatible adapter, the stock configuration breaks, because
    // the Messages API rejects an OpenAI-shaped request outright.
    let config: nanobot_config::Config = serde_json::from_value(serde_json::json!({
        "agents": { "defaults": {
            "model": "claude-opus-4-5",
            "provider": "anthropic"
        }},
        "providers": { "anthropic": { "apiKey": "sk-ant-test-not-real" } }
    }))
    .expect("config should deserialize");

    let (name, provider) =
        nanobot_provider::resolve(&config, None).expect("anthropic should resolve");
    assert_eq!(name, "anthropic");
    // The concrete type is what proves the dispatch, since both adapters report
    // the same registry name.
    assert!(
        provider
            .as_any()
            .is::<nanobot_provider::AnthropicProvider>(),
        "anthropic must use the native Messages adapter, not the OpenAI-compatible one"
    );
}

#[tokio::test]
async fn the_factory_still_routes_openai_compatible_providers_to_that_adapter() {
    // Guards the other side of the match: adding a native adapter must not
    // capture providers that legitimately speak the OpenAI shape.
    let config: nanobot_config::Config = serde_json::from_value(serde_json::json!({
        "agents": { "defaults": {
            "model": "dots-studio/dots-3-note-preview:free",
            "provider": "openrouter"
        }},
        "providers": { "openrouter": { "apiKey": "sk-or-test-not-real" } }
    }))
    .expect("config should deserialize");

    let (name, provider) = nanobot_provider::resolve(&config, None).expect("openrouter resolves");
    assert_eq!(name, "openrouter");
    assert!(
        provider
            .as_any()
            .is::<nanobot_provider::OpenAiCompatProvider>(),
        "openrouter should keep the OpenAI-compatible adapter"
    );
}

use tokio::io::{AsyncReadExt, AsyncWriteExt};
