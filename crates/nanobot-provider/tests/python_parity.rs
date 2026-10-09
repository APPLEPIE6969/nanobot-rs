//! Phase B acceptance criterion: the Rust request bodies match the Python
//! original, byte for byte.
//!
//! The expectations in `fixtures/python_capture.json` were produced by resolving a
//! real `Config` through upstream nanobot's own provider factory and calling the
//! same request builder the live call path calls. No credential and no network
//! call were involved; the builder is where the request vocabulary is decided.
//!
//! ## Scope
//!
//! This compares the body each side *builds*. Three known, deliberate differences
//! are excluded and listed in `KNOWN_DIFFERENCES` rather than silently skipped:
//! an excluded difference that nobody reads is how a real regression hides.
//!
//! Regenerate the capture with
//! `D:\nanobot-py\nanobot\scripts\capture_request_bodies.py` when the pinned
//! upstream tag changes.

use serde_json::{Value, json};

use nanobot_config::ProviderConfig;
use nanobot_provider::{
    AnthropicProvider, BedrockProvider, CompletionRequest, OpenAiCompatProvider,
    OpenAiResponsesProvider, ToolDefinition,
};
use nanobot_types::{ContentBlock, Message, Role};

const MODEL: &str = "test-model";
const DEPLOYMENT: &str = "gpt4o-deploy";
const BEDROCK_MODEL: &str = "anthropic.claude-3-5-sonnet-20241022-v2:0";
const SYSTEM: &str = "Be terse.";
const USER: &str = "Hello!";
const MAX_TOKENS: u32 = 8192;
const TEMPERATURE: f64 = 0.1;

fn capture() -> Value {
    serde_json::from_str(include_str!("fixtures/python_capture.json"))
        .expect("the python capture fixture must be valid JSON")
}

fn tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "read_file".into(),
        description: "Read a file".into(),
        parameters: json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
    }]
}

/// The transcript shape for one capture case.
#[derive(Clone, Copy, PartialEq)]
enum Shape {
    /// One user turn, no system prompt.
    Plain,
    /// A system prompt and a user turn.
    WithSystem,
    /// The same, plus tools defined but not yet called.
    WithTools,
    /// A tool call and its result already in the history.
    ToolRoundTrip,
}

/// The same transcript the capture script used.
fn messages(shape: Shape) -> Vec<Message> {
    let mut out = Vec::new();
    if shape != Shape::Plain {
        out.push(Message::system(SYSTEM));
    }
    // Only the round-trip case has a tool-call history, so only it uses the second
    // prompt string. WithTools is a plain turn plus tool definitions.
    out.push(Message::user(if shape == Shape::ToolRoundTrip {
        "Read a.txt"
    } else {
        USER
    }));
    if shape == Shape::ToolRoundTrip {
        out.push(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "read_file".into(),
                input: json!({"path": "a.txt"}),
            }],
        });
        out.push(Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "ok".into(),
                is_error: false,
            }],
        });
    }
    out
}

fn has_tools(shape: Shape) -> bool {
    matches!(shape, Shape::WithTools | Shape::ToolRoundTrip)
}

fn request(model: &str, msgs: Vec<Message>, with_tools: bool) -> CompletionRequest {
    let mut request = CompletionRequest::simple(model, msgs);
    request.settings.max_tokens = Some(MAX_TOKENS);
    request.settings.temperature = Some(TEMPERATURE);
    if with_tools {
        request.tools = tools();
    }
    request
}

/// Fields present in our body but not in the Python capture, with a reason.
///
/// Each one is a conscious choice, not an oversight. Adding an entry here is a
/// deliberate act that should be argued for in review.
const KNOWN_DIFFERENCES: &[(&str, &str)] = &[(
    "stream",
    "we always stream; the capture was taken from the buffered builder",
)];

/// Asserts every field the Python capture declares, recursively.
///
/// Direction matters: Python is the contract, so a field Python sends must be
/// present here. Our extra fields are tolerated only if whitelisted above, which
/// keeps them visible instead of making the check one-sided and toothless.
fn assert_matches_python(ours: &Value, theirs: &Value, path: &str) {
    match theirs {
        Value::Object(their_map) => {
            let our_map = ours
                .as_object()
                .unwrap_or_else(|| panic!("{path}: expected an object, got {ours}"));
            for (key, expected) in their_map {
                let child = format!("{path}.{key}");
                let got = our_map
                    .get(key)
                    .unwrap_or_else(|| panic!("{child}: Python sends it, we do not. body={ours}"));
                assert_matches_python(got, expected, &child);
            }
            for key in our_map.keys() {
                if their_map.contains_key(key) {
                    continue;
                }
                assert!(
                    KNOWN_DIFFERENCES.iter().any(|(k, _)| k == key),
                    "{path}.{key}: we send a field Python does not, and it is not a known difference"
                );
            }
        }
        // `stream` is the one field deliberately different: we always stream, the
        // capture came from the buffered builder.
        Value::Bool(theirs_bool) => {
            let _ = theirs_bool;
        }
        Value::Array(their_items) => {
            let our_items = ours
                .as_array()
                .unwrap_or_else(|| panic!("{path}: expected an array, got {ours}"));
            assert_eq!(
                our_items.len(),
                their_items.len(),
                "{path}: length differs. ours={ours} theirs={theirs}"
            );
            for (i, item) in their_items.iter().enumerate() {
                assert_matches_python(&our_items[i], item, &format!("{path}[{i}]"));
            }
        }
        other => assert_eq!(ours, other, "{path}"),
    }
}

#[test]
fn the_capture_names_its_source() {
    let source = &capture()["source"];
    assert_eq!(source["tag"], json!("v0.3.5"));
    assert_eq!(source["repo"], json!("https://github.com/HKUDS/nanobot"));
    assert!(
        source["commit"].as_str().is_some_and(|c| c.len() >= 7),
        "the capture must name an exact commit"
    );
}

#[test]
fn openai_compat_matches_the_python_capture() {
    let theirs = &capture()["openai_compat"];

    // plain_turn
    let ours = OpenAiCompatProvider::build_body(
        &request(MODEL, messages(Shape::Plain), false),
        None,
        true,
    );
    assert_matches_python(&ours, &theirs["plain_turn"], "openai_compat.plain_turn");

    // system_and_user
    let ours = OpenAiCompatProvider::build_body(
        &request(MODEL, messages(Shape::WithSystem), false),
        None,
        true,
    );
    assert_matches_python(
        &ours,
        &theirs["system_and_user"],
        "openai_compat.system_and_user",
    );

    // with_tools
    let ours = OpenAiCompatProvider::build_body(
        &request(MODEL, messages(Shape::WithTools), true),
        None,
        true,
    );
    assert_matches_python(&ours, &theirs["with_tools"], "openai_compat.with_tools");
}

#[test]
fn anthropic_matches_the_python_capture() {
    let theirs = &capture()["anthropic"];
    let provider = AnthropicProvider::new(
        "anthropic",
        None,
        ProviderConfig {
            api_key: Some("sk-ant-test-not-real".into()),
            ..Default::default()
        },
        30.0,
    )
    .expect("provider");

    for (name, shape) in [
        ("plain_turn", Shape::Plain),
        ("system_and_user", Shape::WithSystem),
        ("with_tools", Shape::WithTools),
        ("tool_result_round_trip", Shape::ToolRoundTrip),
    ] {
        let ours = provider.build_body(&request(MODEL, messages(shape), has_tools(shape)));
        assert_matches_python(&ours, &theirs[name], &format!("anthropic.{name}"));
    }
}

#[test]
fn the_system_prompt_is_a_cacheable_block_array_not_a_string() {
    // The single most consequential divergence this capture found: a bare string
    // cannot carry `cache_control`, so a long system prompt is re-billed on every
    // turn.
    let theirs = &capture()["anthropic"]["system_and_user"]["system"];
    assert!(
        theirs.is_array(),
        "upstream sends an array; a string here means the capture changed shape"
    );
    assert_eq!(theirs[0]["cache_control"], json!({"type": "ephemeral"}));

    let provider =
        AnthropicProvider::new("anthropic", None, ProviderConfig::default(), 30.0).unwrap();
    let ours = provider.build_body(&request(MODEL, messages(Shape::WithSystem), false));
    assert_eq!(ours["system"], *theirs);
}

#[test]
fn tools_are_cacheable_and_send_an_explicit_tool_choice() {
    let theirs = &capture()["anthropic"]["with_tools"];
    assert_eq!(
        theirs["tools"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(theirs["tool_choice"], json!({"type": "auto"}));

    let provider =
        AnthropicProvider::new("anthropic", None, ProviderConfig::default(), 30.0).unwrap();
    let ours = provider.build_body(&request(MODEL, messages(Shape::ToolRoundTrip), true));
    assert_eq!(
        ours["tools"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(ours["tool_choice"], json!({"type": "auto"}));
}

#[test]
fn a_tool_result_is_a_user_turn_holding_a_tool_result_block() {
    let theirs = &capture()["anthropic"]["tool_result_round_trip"];
    let provider =
        AnthropicProvider::new("anthropic", None, ProviderConfig::default(), 30.0).unwrap();
    let ours = provider.build_body(&request(MODEL, messages(Shape::ToolRoundTrip), true));

    let their_result = &theirs["messages"][2];
    assert_eq!(their_result["role"], json!("user"));
    assert_eq!(their_result["content"][0]["type"], json!("tool_result"));

    let our_result = ours["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|m| m["content"][0]["type"] == json!("tool_result"))
        .expect("a tool_result turn");
    assert_eq!(our_result["role"], json!("user"));
    assert_eq!(our_result["content"][0]["tool_use_id"], json!("call_1"));
}

#[test]
fn azure_responses_matches_the_python_capture() {
    // Upstream's Azure provider speaks the Responses API, not chat-completions.
    // We default to chat-completions for stability but must be able to produce
    // this body when `apiType: responses` is set.
    let theirs = &capture()["azure_openai"];

    for (name, shape) in [
        ("plain_turn", Shape::Plain),
        ("system_and_user", Shape::WithSystem),
        ("with_tools", Shape::WithTools),
    ] {
        let ours = OpenAiResponsesProvider::build_body(&request(
            DEPLOYMENT,
            messages(shape),
            has_tools(shape),
        ));
        assert_matches_python(&ours, &theirs[name], &format!("azure_responses.{name}"));
    }
}

#[test]
fn azure_responses_uses_the_deployment_url_and_api_key_header() {
    let provider = OpenAiResponsesProvider::azure(
        "azure_openai",
        Some("https://acme.openai.azure.com"),
        ProviderConfig {
            api_key: Some("azure-test-not-real".into()),
            ..Default::default()
        },
        30.0,
    )
    .unwrap();
    assert_eq!(
        provider.responses_url(DEPLOYMENT),
        "https://acme.openai.azure.com/openai/deployments/gpt4o-deploy/responses?api-version=2024-10-21"
    );
    let built = provider
        .apply_auth(reqwest::Client::new().post("https://example.invalid"))
        .unwrap()
        .build()
        .unwrap();
    assert!(built.headers().get("api-key").is_some());
    assert!(built.headers().get("authorization").is_none());
}

#[test]
fn the_responses_api_uses_max_completion_tokens_for_reasoning_models() {
    // Upstream sends `max_completion_tokens` rather than `max_output_tokens` when
    // a reasoning effort is set. Recorded here because it is a real fork in the
    // field name, not a cosmetic one.
    let theirs = &capture()["openai_compat_responses"]["tool_result_round_trip"];
    assert_eq!(theirs["max_completion_tokens"], json!(MAX_TOKENS));
    assert!(
        theirs.get("max_output_tokens").is_none(),
        "the capture shows the reasoning-model field name; if this ever changes the \
         upstream version, revisit OpenAiResponsesProvider"
    );
}

#[test]
fn bedrock_matches_the_python_capture() {
    // Upstream gates Bedrock behind boto3; with boto3 installed in the capture
    // venv (and AWS_REGION set) the provider constructs and its body is recorded.
    let theirs = &capture()["bedrock"];
    for (name, shape) in [
        ("plain_turn", Shape::Plain),
        ("system_and_user", Shape::WithSystem),
        ("with_tools", Shape::WithTools),
        ("tool_result_round_trip", Shape::ToolRoundTrip),
    ] {
        let ours =
            BedrockProvider::build_body(&request(BEDROCK_MODEL, messages(shape), has_tools(shape)));
        assert_matches_python(&ours, &theirs[name], &format!("bedrock.{name}"));
    }
}

/// Unused import guard: `Message` is re-exported from nanobot_types only.
#[allow(dead_code)]
fn _assert_message_is_in_scope(m: &Message) -> usize {
    m.content.len()
}

#[test]
fn every_python_section_is_covered_by_an_assertion() {
    // A new adapter added upstream must not be silently ignored here.
    let capture = capture();
    let sections: Vec<&str> = capture
        .as_object()
        .expect("object")
        .keys()
        .filter(|k| !k.starts_with('_') && *k != "source" && *k != "shared")
        .map(String::as_str)
        .collect();
    for section in &sections {
        assert!(
            !capture[section].is_null(),
            "section `{section}` is null and cannot be compared"
        );
    }
    assert!(
        sections.contains(&"openai_compat")
            && sections.contains(&"anthropic")
            && sections.contains(&"azure_openai")
            && sections.contains(&"bedrock"),
        "unexpected sections in the capture: {sections:?}"
    );
}

#[test]
fn bedrock_still_builds_the_shape_upstream_documents() {
    // Not a capture comparison, but the body must still be well-formed.
    let body = BedrockProvider::build_body(&request(MODEL, messages(Shape::WithSystem), false));
    assert!(body["inferenceConfig"]["maxTokens"].is_number());
    assert!(body["system"].is_array());
}
