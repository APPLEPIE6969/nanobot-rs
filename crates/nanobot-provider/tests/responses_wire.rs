//! Wire-level tests for the OpenAI Responses and Azure endpoints.
//!
//! Both exist because the request shape is the thing that goes wrong: a body that
//! parses as valid JSON but names the wrong fields still gets rejected by the
//! server, and only a real request/response exchange shows that.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nanobot_config::ProviderConfig;
use nanobot_provider::{
    CompletionRequest, NullSink, OpenAiCompatProvider, OpenAiResponsesProvider, Provider,
    StopReason,
};
use nanobot_types::Message;

#[derive(Debug, Default)]
struct Captured {
    request_line: String,
    path_and_query: String,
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

/// Serves one canned SSE body and records the request line, headers, and body.
async fn spawn_recording_server(response_body: &'static str) -> (String, Arc<Mutex<Captured>>) {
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

        // Read headers, then exactly Content-Length bytes of body. A fixed number
        // of reads would either truncate the body or block.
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
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut have = raw.len() - header_end;
        while have < content_length {
            match socket.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    have += n;
                }
            }
        }

        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default().to_string();
        let path_and_query = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let headers = lines
            .filter_map(|l| {
                l.split_once(':')
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            })
            .collect();
        {
            let mut guard = sink.lock().expect("capture lock");
            guard.request_line = request_line;
            guard.path_and_query = path_and_query;
            guard.headers = headers;
            guard.body = String::from_utf8_lossy(&raw[header_end..]).to_string();
        }

        let resp =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(resp.as_bytes()).await;
        let _ = socket.write_all(response_body.as_bytes()).await;
        let _ = socket.flush().await;
        drop(socket);
    });

    (format!("http://{addr}"), captured)
}

fn responses(base: &str) -> OpenAiResponsesProvider {
    OpenAiResponsesProvider::new(
        "openai",
        Some(base),
        ProviderConfig {
            api_key: Some("sk-test-not-real".into()),
            ..Default::default()
        },
        30.0,
    )
    .expect("provider")
}

/// An Azure provider. The deployment name is passed as the request model, which
/// is Azure's own convention: the endpoint routes by deployment, not by model.
fn azure(base: &str) -> OpenAiCompatProvider {
    OpenAiCompatProvider::azure(
        "azure_openai",
        Some(base),
        ProviderConfig {
            api_key: Some("azure-test-not-real".into()),
            ..Default::default()
        },
        30.0,
    )
    .expect("provider")
}

#[tokio::test]
async fn the_responses_endpoint_is_asked_for_by_path() {
    let (base, captured) = spawn_recording_server(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n\
         data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
    )
    .await;

    let provider = responses(&base);
    let request = CompletionRequest::simple("gpt-5", vec![Message::user("hi")]);
    let mut sink = NullSink;
    provider
        .complete(&request, &mut sink)
        .await
        .expect("should succeed");

    let guard = captured.lock().expect("lock");
    assert_eq!(guard.path_and_query, "/responses");
    assert_eq!(
        guard.header("authorization"),
        Some("Bearer sk-test-not-real")
    );
}

#[tokio::test]
async fn the_responses_body_uses_input_and_instructions_not_messages() {
    let (base, captured) =
        spawn_recording_server("data: {\"type\":\"response.completed\",\"response\":{}}\n\n").await;

    let provider = responses(&base);
    let request = CompletionRequest::simple(
        "gpt-5",
        vec![Message::system("be terse"), Message::user("hi")],
    );
    let mut sink = NullSink;
    provider
        .complete(&request, &mut sink)
        .await
        .expect("should succeed");

    let guard = captured.lock().expect("lock");
    let body: serde_json::Value = serde_json::from_str(guard.body.trim()).expect("JSON body");
    assert_eq!(body["instructions"], serde_json::json!("be terse"));
    assert!(
        body.get("messages").is_none(),
        "this endpoint rejects `messages`"
    );
    assert!(body["input"].is_array());
    assert!(
        body.get("max_tokens").is_none(),
        "the field is `max_output_tokens` here"
    );
    assert!(body["max_output_tokens"].is_number());
}

#[tokio::test]
async fn a_responses_function_call_survives_argument_fragmentation() {
    // The endpoint streams arguments as deltas keyed by item_id, and a frame can
    // straddle reads. Truncated JSON here is the classic tool-execution failure.
    let body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\
         \"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\
         \"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\
         \"delta\":\"{\\\"pa\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\
         \"delta\":\"th\\\":\\\"notes\\\",\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\
         \"delta\":\"\\\"line\\\":7}\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\
         \"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\
         \"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"notes\\\",\\\"line\\\":7}\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\
         \"usage\":{\"input_tokens\":9,\"output_tokens\":3}}}\n\n"
    );
    let (base, _) = spawn_recording_server(body).await;

    let provider = responses(&base);
    let request = CompletionRequest::simple("gpt-5", vec![Message::user("read it")]);
    let mut sink = NullSink;

    let completion = provider
        .complete(&request, &mut sink)
        .await
        .expect("succeed");
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].name, "read_file");
    assert_eq!(
        completion.tool_calls[0].arguments,
        serde_json::json!({"path": "notes", "line": 7})
    );
    assert_eq!(completion.usage.input_tokens, 9);
}

#[tokio::test]
async fn a_failed_responses_event_fails_the_turn() {
    // HTTP 200 with a failure event. Reporting success here yields an empty reply.
    let body = concat!(
        "data: {\"type\":\"response.created\"}\n\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\
         \"message\":\"The model produced an invalid response.\"}}}\n\n"
    );
    let (base, _) = spawn_recording_server(body).await;

    let provider = responses(&base);
    let request = CompletionRequest::simple("gpt-5", vec![Message::user("hi")]);
    let mut sink = NullSink;

    let err = provider
        .complete(&request, &mut sink)
        .await
        .expect_err("a failed response must not be reported as success");
    match err {
        nanobot_types::ProviderError::Http { message, .. } => assert!(message.contains("invalid")),
        other => panic!("expected an HTTP error, got {other:?}"),
    }
}

#[tokio::test]
async fn azure_posts_to_the_deployment_path_with_the_api_version() {
    let wire = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (base, captured) = spawn_recording_server(wire).await;

    let provider = azure(&base);
    let request = CompletionRequest::simple("gpt4o-deploy", vec![Message::user("hi")]);
    let mut sink = NullSink;
    let completion = provider
        .complete(&request, &mut sink)
        .await
        .expect("succeed");

    assert_eq!(completion.text, "ok");
    assert_eq!(completion.stop_reason, StopReason::EndTurn);

    let guard = captured.lock().expect("lock");
    assert_eq!(
        guard.path_and_query,
        "/openai/deployments/gpt4o-deploy/chat/completions?api-version=2024-10-21",
        "Azure routes by deployment and requires api-version"
    );
    assert_eq!(guard.header("api-key"), Some("azure-test-not-real"));
    assert!(
        guard.header("authorization").is_none(),
        "Azure must not receive a Bearer header"
    );
}

#[tokio::test]
async fn the_factory_routes_api_type_responses_and_azure_to_their_adapters() {
    let openai: nanobot_config::Config = serde_json::from_value(serde_json::json!({
        "agents": { "defaults": { "model": "gpt-5", "provider": "openai" } },
        "providers": { "openai": { "apiKey": "sk-test-not-real", "apiType": "responses" } }
    }))
    .expect("config");
    let (_, provider) = nanobot_provider::resolve(&openai, None).expect("resolves");
    assert!(
        provider
            .as_any()
            .is::<nanobot_provider::OpenAiResponsesProvider>(),
        "apiType=responses must select the Responses adapter"
    );

    let az: nanobot_config::Config = serde_json::from_value(serde_json::json!({
        "agents": { "defaults": { "model": "my-deploy", "provider": "azure_openai" } },
        "providers": { "azureOpenAI": {
            "apiKey": "azure-test-not-real",
            "apiBase": "https://acme.openai.azure.com"
        } }
    }))
    .expect("config");
    let (name, provider) = nanobot_provider::resolve(&az, None).expect("resolves");
    assert_eq!(name, "azure_openai");
    assert!(
        provider.as_any().is::<OpenAiCompatProvider>(),
        "azure reuses the chat-completions parser"
    );
}

#[tokio::test]
async fn a_stalled_responses_stream_fails_at_the_chunk_deadline() {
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
        let _ = socket
            .write_all(b"data: {\"type\":\"response.created\"}\n\n")
            .await;
        let _ = socket.flush().await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(socket);
    });

    // The provider has no per-instance chunk timeout setter, so build with a
    // deliberately short client timeout and assert the failure is reported.
    let provider = OpenAiResponsesProvider::new(
        "openai",
        Some(&format!("http://{addr}")),
        ProviderConfig {
            api_key: Some("k".into()),
            ..Default::default()
        },
        1.0,
    )
    .unwrap();
    let request = CompletionRequest::simple("gpt-5", vec![Message::user("hi")]);
    let mut sink = NullSink;

    let started = std::time::Instant::now();
    let result = provider.complete(&request, &mut sink).await;
    let elapsed = started.elapsed();

    assert!(result.is_err(), "a stalled stream must not succeed");
    assert!(
        elapsed < Duration::from_secs(30),
        "should not wait indefinitely, took {elapsed:?}"
    );
}

use tokio::io::{AsyncReadExt, AsyncWriteExt};
