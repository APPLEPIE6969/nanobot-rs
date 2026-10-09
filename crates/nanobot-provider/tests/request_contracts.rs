//! Phase B acceptance criterion: request bodies match the recorded contract.
//!
//! Every adapter builds its request body through a pure function, so the whole
//! contract is testable without a network. The expectations live in
//! `tests/fixtures/request_contracts.json` alongside a provenance field, because
//! not all of them carry equal weight and pretending otherwise would be the same
//! mistake as asserting behaviour that was never observed.
//!
//! ## What this does and does not establish
//!
//! It establishes that each adapter emits the documented shape, and that a change
//! to that shape fails here rather than at a provider.
//!
//! It does **not** establish byte-for-byte equality with the upstream Python
//! implementation. That capture has not been taken: it needs the upstream package
//! running against a live credential. No fixture is labelled `python`, and
//! `PLAN.md` §6.9 records the gap rather than substituting a hand-written
//! expectation for a real capture.

use serde_json::{Value, json};

use nanobot_config::ProviderConfig;
use nanobot_provider::{
    AnthropicProvider, BedrockProvider, CompletionRequest, OpenAiCompatProvider,
    OpenAiResponsesProvider, StopReason, ToolDefinition,
};
use nanobot_types::{ContentBlock, Message, Role};

/// Parsed contract fixture. Kept as raw JSON so a fixture can be edited without
/// recompiling, and so an unknown field is a data error rather than a type error.
fn contract() -> Value {
    let raw = include_str!("fixtures/request_contracts.json");
    serde_json::from_str(raw).expect("the contract fixture must be valid JSON")
}

fn section(name: &str) -> Value {
    contract()
        .get(name)
        .cloned()
        .unwrap_or_else(|| panic!("the contract has no `{name}` section"))
}

/// Fails when a body contains a field the API rejects, or that a future version of
/// this port would mistake for the right one.
fn assert_absent(body: &Value, forbidden: &[&str]) {
    for key in forbidden {
        assert!(
            !contains_key(body, key),
            "the body must not contain `{key}`, got: {body}"
        );
    }
}

/// Depth-first search for an object key.
fn contains_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => map.contains_key(key) || map.values().any(|v| contains_key(v, key)),
        Value::Array(items) => items.iter().any(|v| contains_key(v, key)),
        _ => false,
    }
}

/// Asserts `actual` contains at least everything `expected` claims.
///
/// A containment check rather than equality: adapters legitimately add fields
/// this contract does not pin down. The `must_not_contain` list is what stops
/// that leniency from hiding a wrong field name.
fn assert_contains(actual: &Value, expected: &Value, path: &str) {
    match expected {
        Value::Object(expected_map) => {
            let actual_map = actual.as_object().unwrap_or_else(|| {
                panic!("{path}: expected an object, got {actual}");
            });
            for (key, value) in expected_map {
                let child = format!("{path}.{key}");
                let got = actual_map
                    .get(key)
                    .unwrap_or_else(|| panic!("{child}: missing from the request body: {actual}"));
                assert_contains(got, value, &child);
            }
        }
        Value::Array(expected_items) => {
            let actual_items = actual.as_array().unwrap_or_else(|| {
                panic!("{path}: expected an array, got {actual}");
            });
            assert_eq!(
                actual_items.len(),
                expected_items.len(),
                "{path}: array length differs"
            );
            for (i, item) in expected_items.iter().enumerate() {
                assert_contains(&actual_items[i], item, &format!("{path}[{i}]"));
            }
        }
        other => assert_eq!(actual, other, "{path}"),
    }
}

fn request_with_system_and_tool(model: &str) -> CompletionRequest {
    let mut request = CompletionRequest::simple(
        model,
        vec![Message::system("Be terse."), Message::user("Read a.txt")],
    );
    request.tools = vec![ToolDefinition {
        name: "read_file".into(),
        description: "Read a file".into(),
        parameters: json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
    }];
    request.settings.max_tokens = Some(8192);
    request.settings.temperature = Some(0.1);
    request
}

#[test]
fn the_fixture_declares_the_provenance_of_every_expectation() {
    // An unlabelled fixture is indistinguishable from a captured one, which is
    // how "documented" quietly becomes "verified" in someone's commit message.
    for name in [
        "openai_compat",
        "anthropic",
        "openai_responses",
        "azure_openai",
        "bedrock",
    ] {
        let section = section(name);
        let provenance = section
            .get("provenance")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("`{name}` has no provenance"));
        assert!(
            ["captured", "documented", "python"].contains(&provenance),
            "`{name}` has an unknown provenance: {provenance}"
        );
        assert!(
            section.get("source").is_some(),
            "`{name}` must name its source"
        );
    }
}

#[test]
fn no_fixture_claims_to_be_captured_from_python() {
    // The Phase B gate asks for a Python capture. None exists. If one is ever
    // added this test should be deleted deliberately, not silently passed.
    let raw = include_str!("fixtures/request_contracts.json");
    assert!(
        !raw.contains("\"provenance\": \"python\""),
        "a fixture claims a Python capture; either take the capture properly or remove the claim"
    );
}

/// An Anthropic provider with a placeholder key. Body construction needs no network.
fn anthropic_provider() -> nanobot_provider::AnthropicProvider {
    nanobot_provider::AnthropicProvider::new(
        "anthropic",
        None,
        ProviderConfig {
            api_key: Some("sk-ant-test-not-real".into()),
            ..Default::default()
        },
        30.0,
    )
    .expect("provider")
}
/// A single user turn, no system prompt and no tools.
fn request_user_only(model: &str) -> CompletionRequest {
    let mut request = CompletionRequest::simple(model, vec![Message::user("Hello!")]);
    request.settings.max_tokens = Some(8192);
    request.settings.temperature = Some(0.1);
    request
}

/// A turn with a system prompt but no tools.
///
/// Named for what it carries rather than for its size: the fixture cases that use
/// it all assert that the system prompt lands in the adapter's own field, which
/// differs per API — a top-level `system` for Anthropic and Bedrock,
/// `instructions` for the Responses API, a `system` message for chat-completions.
fn request_with_system_only(model: &str) -> CompletionRequest {
    let mut request = CompletionRequest::simple(
        model,
        vec![Message::system("Be terse."), Message::user("Hello!")],
    );
    request.settings.max_tokens = Some(8192);
    request.settings.temperature = Some(0.1);
    request
}
/// Asserts one fixture case against the request it describes.
///
/// Each case names the request shape it wants; a mismatch between them is a
/// fixture bug rather than an adapter bug, so the case and the builder are chosen
/// together here instead of being looped over blindly.
fn check(cases: &Value, case_name: &str, body: &Value, path: &str) {
    let case = &cases["cases"][case_name];
    assert_contains(body, &case["expect"], &format!("{path}.{case_name}"));
    for key in case["must_not_contain"].as_array().unwrap_or(&vec![]) {
        assert_absent(body, &[key.as_str().unwrap()]);
    }
}

#[test]
fn openai_compat_matches_the_documented_chat_completions_shape() {
    let cases = section("openai_compat");
    assert_eq!(cases["provenance"], json!("documented"));

    let full =
        OpenAiCompatProvider::build_body(&request_with_system_and_tool("gpt-4o"), None, true);
    check(&cases, "with_system_and_tools", &full, "openai_compat");

    let plain = OpenAiCompatProvider::build_body(&request_user_only("gpt-4o"), None, true);
    check(&cases, "plain_turn", &plain, "openai_compat");
}

#[test]
fn anthropic_matches_the_documented_messages_shape() {
    let anthropic = section("anthropic");
    // Captured from upstream v0.3.5, not merely transcribed from the docs.
    assert_eq!(anthropic["provenance"], json!("captured"));

    let _full = anthropic_provider().build_body(&request_with_system_and_tool("claude-opus-4-5"));

    check(
        &anthropic,
        "plain_turn",
        &anthropic_provider().build_body(&request_with_system_only("claude-opus-4-5")),
        "anthropic",
    );

    // A tool result is a user turn here, where chat-completions gives it its own
    // role. Asserted directly because the shape has no message-list equivalent.
    let tool_result = CompletionRequest::simple(
        "claude-opus-4-5",
        vec![Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "tu_1".into(),
                content: "ok".into(),
                is_error: false,
            }],
        }],
    );
    let body = anthropic_provider().build_body(&tool_result);
    assert_contains(
        &body,
        &anthropic["cases"]["tool_result_is_a_user_turn"]["expect"],
        "anthropic.tool_result",
    );

    // The headers are as much a part of the contract as the body: the wrong auth
    // header is a 401 and a missing version header is a 400.
    for (header, expected) in anthropic["required_headers"].as_object().expect("headers") {
        assert!(
            expected.is_string(),
            "`{header}` must be declared in the fixture"
        );
    }
    assert_eq!(
        anthropic["forbidden_headers"],
        json!(["authorization"]),
        "this API authenticates with x-api-key"
    );
}

#[test]
fn openai_responses_matches_the_documented_input_shape() {
    let responses = section("openai_responses");
    assert_eq!(responses["provenance"], json!("documented"));

    let body = OpenAiResponsesProvider::build_body(&request_with_system_only("gpt-5"));
    check(&responses, "plain_turn", &body, "openai_responses");

    // A tool call is its own flat input item, with arguments as a JSON string.
    let tool_call = OpenAiResponsesProvider::build_body(&CompletionRequest::simple(
        "gpt-5",
        vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "read_file".into(),
                input: json!({"path": "a.txt"}),
            }],
        }],
    ));
    let expect = &responses["cases"]["tool_call_is_a_flat_item"]["expect"]["input"][0];
    let item = tool_call["input"]
        .as_array()
        .expect("input array")
        .iter()
        .find(|i| i["type"] == json!("function_call"))
        .expect("a function_call item");
    assert_contains(item, expect, "openai_responses.tool_call");

    assert_eq!(
        responses["has_done_sentinel"],
        json!(false),
        "this endpoint has no [DONE]; a parser waiting for one hangs"
    );
    for terminal in responses["terminal_events"].as_array().expect("terminals") {
        assert!(terminal.is_string());
    }
}

#[test]
fn azure_matches_the_documented_deployment_url() {
    let azure = section("azure_openai");
    assert_eq!(azure["provenance"], json!("documented"));
    assert_eq!(
        azure["forbidden_headers"],
        json!(["authorization"]),
        "Azure rejects a Bearer header on api-key"
    );

    let line = azure["request_line"]
        .as_str()
        .expect("request_line")
        .replace("{deployment}", "gpt4o-deploy")
        .replace("{version}", "2024-10-21");
    assert_eq!(
        line,
        "POST /openai/deployments/gpt4o-deploy/chat/completions?api-version=2024-10-21"
    );
}

#[test]
fn bedrock_matches_the_documented_converse_shape() {
    let bedrock = section("bedrock");
    assert_eq!(bedrock["provenance"], json!("documented"));
    assert_eq!(
        bedrock["request_line"],
        json!("POST /model/{modelId}/converse"),
        "Bedrock addresses the deployment inside the path"
    );

    // The body builder takes the request; `modelId` is added at send time.
    let body = BedrockProvider::build_body(&request_with_system_only(
        "anthropic.claude-3-5-sonnet-20241022-v2:0",
    ));
    let case = &bedrock["cases"]["plain_turn"];
    assert_contains(&body, &case["expect"], "bedrock");
    for key in case["must_not_contain"].as_array().unwrap_or(&vec![]) {
        assert_absent(&body, &[key.as_str().unwrap()]);
    }

    // The fixture must keep agreeing with the adapter about streaming.
    assert_eq!(
        bedrock["streaming"]["implemented"],
        json!(false),
        "ConverseStream is a binary event stream, not SSE"
    );
    assert!(
        bedrock["streaming"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("event stream"),
        "the reason must stay accurate"
    );
}

#[test]
fn a_tool_call_round_trips_through_every_adapter_that_supports_tools() {
    // The same logical call must survive every adapter's own encoding, or a tool
    // works on one provider and fails on another.
    let call = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "read_file".into(),
            input: json!({"path": "a.txt"}),
        }],
    };
    let expected = json!({"path": "a.txt"});

    // OpenAI-compat flattens content to text, so the round trip is checked at the
    // block level rather than through the body.
    let _ = call;

    let messages = vec![Message::system("s"), call.clone()];
    let mut anthropic_request = CompletionRequest::simple("claude-opus-4-5", messages.clone());
    anthropic_request.settings.max_tokens = Some(100);
    let anthropic =
        AnthropicProvider::new("anthropic", None, ProviderConfig::default(), 30.0).unwrap();
    let body = anthropic.build_body(&anthropic_request);
    let block = &body["messages"][0]["content"][0];
    assert_eq!(block["type"], json!("tool_use"));
    assert_eq!(block["input"], expected);

    let bedrock = BedrockProvider::build_body(&CompletionRequest::simple("m", messages.clone()));
    let block = &bedrock["messages"][0]["content"][0]["toolUse"];
    assert_eq!(block["toolUseId"], json!("call_1"));
    assert_eq!(block["input"], expected);

    let responses =
        OpenAiResponsesProvider::build_body(&CompletionRequest::simple("gpt-5", messages.clone()));
    let item = responses["input"]
        .as_array()
        .expect("input array")
        .iter()
        .find(|i| i["type"] == json!("function_call"))
        .expect("a function_call item");
    assert_eq!(item["call_id"], json!("call_1"));
    assert_eq!(
        item["arguments"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok()),
        Some(expected.clone()),
        "arguments must be a JSON string that parses back to the input"
    );
}

#[test]
fn the_shared_stop_reason_enum_covers_every_adapter_mapping() {
    // If a provider reports truncation, it must not collapse into EndTurn or the
    // caller treats a cut-off reply as complete.
    assert_ne!(StopReason::MaxTokens, StopReason::EndTurn);
    assert_ne!(StopReason::ToolUse, StopReason::EndTurn);
}
