//! OpenAI Responses API.
//!
//! A separate adapter because the Responses API is not a reshaping of
//! chat-completions. The differences are structural, so sharing the
//! OpenAI-compatible parser would mean producing requests this endpoint rejects:
//!
//! | | chat-completions | Responses |
//! |---|---|---|
//! | Path | `/chat/completions` | `/responses` |
//! | Conversation | `messages` | `input` items |
//! | System prompt | a `system` message | top-level `instructions` |
//! | Text part | `{type:"text"}` | `input_text` inbound, `output_text` outbound |
//! | Tool call | `tool_calls[]` on a message | a standalone `function_call` item |
//! | Tool result | a `tool` role message | a standalone `function_call_output` item |
//! | Tool schema | `function:{parameters}` | flat `{parameters}` |
//! | Token cap | `max_tokens` | `max_output_tokens` |
//! | Stream end | `data: [DONE]` | a `response.completed` event |
//!
//! The flat item list is the part worth internalising: a tool call is not
//! attached to an assistant turn, it is its own entry in `input`.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use nanobot_config::ProviderConfig;
use nanobot_types::{ContentBlock, LlmUsage, Message, ProviderError, Role};
use serde_json::{Value, json};

use crate::http::{DEFAULT_CHUNK_TIMEOUT, apply_auth, build_client, error_message};
use crate::{
    Completion, CompletionRequest, EventSink, Provider, StopReason, StreamEvent, ToolCall,
    ToolDefinition,
};

/// Default base URL. The registry supplies this for `openai`.
pub const DEFAULT_BASE: &str = "https://api.openai.com/v1";

/// Token cap used when config does not set one.
///
/// This endpoint requires the field; chat-completions treats it as optional.
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 8192;

/// An OpenAI Responses provider.
#[derive(Debug)]
pub struct OpenAiResponsesProvider {
    id: String,
    base_url: String,
    config: ProviderConfig,
    client: reqwest::Client,
    chunk_timeout: Duration,
    /// Azure routes by deployment name and needs an `api-version` parameter.
    ///
    /// Kept as an option rather than a separate adapter: the request and event
    /// vocabulary is identical to OpenAI's, and only the URL and auth header
    /// differ. Chat-completions remains the default for Azure because it is the
    /// more widely supported surface; this exists for models that require
    /// Responses.
    azure: Option<AzureDeployment>,
}

/// Azure endpoint parameters for the Responses route.
#[derive(Debug, Clone)]
struct AzureDeployment {
    /// Value for the `api-version` query parameter.
    api_version: String,
}

impl OpenAiResponsesProvider {
    /// Builds a provider with the default SSE idle deadline.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Transport`] when the HTTP client cannot be built.
    pub fn new(
        id: impl Into<String>,
        base_url: Option<&str>,
        config: ProviderConfig,
        timeout: f64,
    ) -> Result<Self, ProviderError> {
        Self::build(id, base_url, config, timeout, None)
    }

    /// Builds an Azure OpenAI Responses provider.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Transport`] when the HTTP client cannot be built.
    pub fn azure(
        id: impl Into<String>,
        base_url: Option<&str>,
        config: ProviderConfig,
        timeout: f64,
    ) -> Result<Self, ProviderError> {
        let api_version = config
            .extra_query
            .as_ref()
            .and_then(|q| q.get("api-version"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(crate::openai_compat::DEFAULT_AZURE_API_VERSION)
            .to_string();
        Self::build(
            id,
            base_url,
            config,
            timeout,
            Some(AzureDeployment { api_version }),
        )
    }

    fn build(
        id: impl Into<String>,
        base_url: Option<&str>,
        config: ProviderConfig,
        timeout: f64,
        azure: Option<AzureDeployment>,
    ) -> Result<Self, ProviderError> {
        let base = base_url
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or(DEFAULT_BASE)
            .trim_end_matches('/')
            .to_string();
        Ok(Self {
            id: id.into(),
            base_url: base,
            config,
            client: build_client(timeout)?,
            chunk_timeout: DEFAULT_CHUNK_TIMEOUT,
            azure,
        })
    }

    /// Builds the `/responses` URL for this endpoint.
    ///
    /// `deployment` is the Azure deployment name; it is the model id for an Azure
    /// deployment, and is ignored elsewhere.
    pub fn responses_url(&self, deployment: &str) -> String {
        if let Some(azure) = &self.azure {
            return if self.base_url.ends_with("/responses") {
                format!("{}?api-version={}", self.base_url, azure.api_version)
            } else {
                format!(
                    "{}/openai/deployments/{deployment}/responses?api-version={}",
                    self.base_url, azure.api_version
                )
            };
        }
        if self.base_url.ends_with("/responses") {
            self.base_url.clone()
        } else {
            format!("{}/responses", self.base_url)
        }
    }

    /// Azure authenticates with a bare `api-key` header rather than a bearer.
    pub fn apply_auth(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        let mut config = self.config.clone();
        if self.azure.is_some() && config.auth_header.is_none() {
            config.auth_header = Some("api-key".to_string());
        }
        apply_auth(builder, &config)
    }

    /// Builds the request body.
    ///
    /// `instructions` is lifted out of the message list because this endpoint has
    /// no system role; a system message would be rejected.
    pub fn build_body(req: &CompletionRequest) -> Value {
        let instructions = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(Message::text)
            .collect::<Vec<_>>()
            .join("\n\n");

        let mut body = json!({
            "model": req.model,
            "input": messages_to_responses(&req.messages),
            // Sent explicitly, including as null. Upstream always includes the
            // field, and omitting it makes a captured body drift from theirs.
            "instructions": json!(if instructions.is_empty() { Value::Null } else { json!(instructions) }),
            "max_output_tokens": req.settings.max_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
            // We never want the service to retain a turn.
            "store": false,
            "stream": true,
        });

        if let Some(temperature) = req.settings.temperature {
            body["temperature"] = json!(temperature);
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(req.tools.iter().map(tool_to_responses).collect());
            // Explicit auto, matching upstream. The plain string form is what
            // this endpoint uses; the object form belongs to the Messages API.
            body["tool_choice"] = json!("auto");
        }
        body
    }
}

#[async_trait]
impl Provider for OpenAiResponsesProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    async fn complete(
        &self,
        req: &CompletionRequest,
        sink: &mut dyn EventSink,
    ) -> Result<Completion, ProviderError> {
        let body = Self::build_body(req);
        let request = self.client.post(self.responses_url(&req.model)).json(&body);

        let mut request = self.apply_auth(request)?;
        if let Some(extra) = self.config.extra_headers.as_ref() {
            for (key, value) in extra {
                if let Some(text) = value.as_str() {
                    request = request.header(key.as_str(), text);
                }
            }
        }

        let response = request.send().await.map_err(classify_send_error)?;
        let status = response.status();
        if !status.is_success() {
            // Before the body: `text()` consumes the response, headers included.
            let retry_after = crate::http::retry_after_secs(response.headers());
            let text = response.text().await.unwrap_or_default();
            let (message, body) = error_message(status.as_u16(), &text);
            return Err(ProviderError::Http {
                status: status.as_u16(),
                message,
                body,
                retry_after_secs: retry_after,
            });
        }

        self.consume(response, sink).await
    }
}

impl OpenAiResponsesProvider {
    async fn consume(
        &self,
        response: reqwest::Response,
        sink: &mut dyn EventSink,
    ) -> Result<Completion, ProviderError> {
        let mut state = TurnState::default();

        let mut decoder =
            crate::sse::SseDecoder::with_max_buffer(crate::sse::DEFAULT_MAX_BUFFER_BYTES);
        let mut stream = response.bytes_stream();
        loop {
            let next = tokio::time::timeout(self.chunk_timeout, stream.next()).await;
            let chunk = match next {
                Err(_elapsed) => {
                    return Err(ProviderError::Timeout(self.chunk_timeout.as_secs_f64()));
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(ProviderError::Transport(e.to_string())),
                Ok(Some(Ok(bytes))) => bytes,
            };

            let text = String::from_utf8_lossy(&chunk);
            for event in decoder.push(&text)? {
                // The endpoint emits `event:` and `data:` lines; the decoder keeps
                // only `data:`, which carries the same `type` field.
                let Ok(value) = serde_json::from_str::<Value>(&event) else {
                    continue;
                };
                apply_event(&value, &mut state, sink)?;
                if state.finished {
                    break;
                }
            }
            if state.finished {
                break;
            }
        }

        for event in decoder.flush() {
            if let Ok(value) = serde_json::from_str::<Value>(&event) {
                apply_event(&value, &mut state, sink)?;
            }
        }

        state.finish(sink)
    }
}

/// Everything a turn accumulates.
#[derive(Debug, Default)]
struct TurnState {
    text: String,
    reasoning: String,
    /// Function calls in flight, keyed by `item_id` while arguments stream.
    partials: BTreeMap<String, PartialCall>,
    tool_calls: Vec<ToolCall>,
    usage: LlmUsage,
    stop_reason: StopReason,
    /// Set once the terminal event arrives; there is no `[DONE]` on this endpoint.
    finished: bool,
}

impl TurnState {
    fn drain_partials(&mut self, sink: &mut dyn EventSink) -> Result<(), ProviderError> {
        for (_, partial) in std::mem::take(&mut self.partials) {
            let Some(call) = partial.finish() else {
                continue;
            };
            sink.on_event(StreamEvent::ToolCall(call.clone()))?;
            self.tool_calls.push(call);
        }
        Ok(())
    }

    fn finish(mut self, sink: &mut dyn EventSink) -> Result<Completion, ProviderError> {
        sink.on_event(StreamEvent::ReasoningEnd)?;
        self.drain_partials(sink)?;
        if !self.tool_calls.is_empty() {
            self.stop_reason = StopReason::ToolUse;
        }
        Ok(Completion {
            text: self.text,
            reasoning: self.reasoning,
            tool_calls: self.tool_calls,
            stop_reason: self.stop_reason,
            usage: self.usage,
        })
    }
}

/// A function call whose arguments are still streaming.
#[derive(Debug, Default)]
struct PartialCall {
    call_id: String,
    name: String,
    arguments: String,
}

impl PartialCall {
    fn finish(self) -> Option<ToolCall> {
        if self.name.is_empty() {
            return None;
        }
        let arguments = if self.arguments.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(&self.arguments) {
                Ok(value) => value,
                Err(err) => {
                    tracing::warn!(
                        tool = %self.name,
                        %err,
                        "discarding a tool call whose streamed arguments were not valid JSON"
                    );
                    return None;
                }
            }
        };
        Some(ToolCall {
            id: self.call_id,
            name: self.name,
            arguments,
        })
    }
}

/// Folds one Responses event into the turn state.
fn apply_event(
    event: &Value,
    state: &mut TurnState,
    sink: &mut dyn EventSink,
) -> Result<(), ProviderError> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match kind {
        "response.output_text.delta" => {
            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                if !delta.is_empty() {
                    state.text.push_str(delta);
                    sink.on_event(StreamEvent::TextDelta(delta.to_string()))?;
                }
            }
        }
        "response.reasoning_summary_text.delta" => {
            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                if !delta.is_empty() {
                    state.reasoning.push_str(delta);
                    sink.on_event(StreamEvent::ReasoningDelta(delta.to_string()))?;
                }
            }
        }
        // Opens a function call. The name and id arrive here; arguments follow as
        // deltas keyed by the same item_id.
        "response.output_item.added" => {
            let item = event.get("item").cloned().unwrap_or(Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let partial = state.partials.entry(id.clone()).or_default();
                partial.call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_string();
                partial.name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(initial) = item.get("arguments").and_then(Value::as_str) {
                    partial.arguments.push_str(initial);
                }
            }
        }
        "response.function_call_arguments.delta" => {
            let key = event
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let delta = event
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(partial) = state.partials.get_mut(key) {
                partial.arguments.push_str(delta);
            }
        }
        // Closes the item. Completed here rather than at end of stream so the
        // call is available even if the connection then stalls.
        "response.output_item.done" => {
            let item = event.get("item").cloned().unwrap_or(Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                let key = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(mut partial) = state.partials.remove(&key) {
                    // The done item carries the complete arguments; prefer them
                    // over anything assembled from deltas.
                    if let Some(full) = item.get("arguments").and_then(Value::as_str) {
                        if !full.is_empty() {
                            partial.arguments = full.to_string();
                        }
                    }
                    if partial.name.is_empty() {
                        partial.name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                    }
                    if let Some(call) = partial.finish() {
                        sink.on_event(StreamEvent::ToolCall(call.clone()))?;
                        state.tool_calls.push(call);
                    }
                }
            }
        }
        "response.completed" => {
            let response = event.get("response").cloned().unwrap_or(Value::Null);
            apply_usage(&mut state.usage, &response);
            if let Some(status) = response.get("status").and_then(Value::as_str) {
                if status == "incomplete" || state.usage.output_tokens > 0 {
                    // Left to the tool-call check in `finish`, which has the
                    // authoritative answer.
                }
            }
            state.finished = true;
        }
        "response.incomplete" => {
            // Truncation must stay distinguishable from a clean end of turn.
            let reason = event
                .pointer("/response/incomplete_details/reason")
                .and_then(Value::as_str)
                .unwrap_or_default();
            state.stop_reason = if reason == "max_output_tokens" {
                StopReason::MaxTokens
            } else {
                StopReason::Other
            };
            apply_usage(
                &mut state.usage,
                &event.get("response").cloned().unwrap_or(Value::Null),
            );
            state.finished = true;
        }
        "response.failed" => {
            let message = event
                .pointer("/response/error/message")
                .and_then(Value::as_str)
                .unwrap_or("the Responses request failed");
            return Err(ProviderError::Http {
                status: 500,
                message: message.to_string(),
                body: Some(event.clone()),
                // An error event on a 200 response carries no headers.
                retry_after_secs: None,
            });
        }
        // An error can also arrive as a top-level event on a 200 response.
        "error" => {
            let message = event
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the Responses stream reported an error");
            return Err(ProviderError::Http {
                status: 500,
                message: message.to_string(),
                body: Some(event.clone()),
                // An error event on a 200 response carries no headers.
                retry_after_secs: None,
            });
        }
        _ => {}
    }
    Ok(())
}

/// Applies a Responses usage object, updating only fields it actually carries.
///
/// `input_tokens`/`output_tokens`/`total_tokens` is a different shape from the
/// chat-completions usage block, and reasoning tokens are reported as a nested
/// `details` entry.
fn apply_usage(usage: &mut LlmUsage, response: &Value) {
    let Some(block) = response.get("usage") else {
        return;
    };
    let get = |key: &str| block.get(key).and_then(Value::as_u64);
    if let Some(v) = get("input_tokens") {
        usage.input_tokens = v;
    }
    if let Some(v) = get("output_tokens") {
        usage.output_tokens = v;
    }
    if let Some(v) = block
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
    {
        usage.cache_read_input_tokens = v;
    }
}

/// Converts messages into the flat `input` item list.
///
/// A tool call and its result become standalone items rather than message
/// content, which is the single most important structural difference from
/// chat-completions.
pub(crate) fn messages_to_responses(messages: &[Message]) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();

    for message in messages {
        if message.role == Role::System {
            // Carried in the top-level `instructions` field instead.
            continue;
        }

        for block in &message.content {
            match block {
                ContentBlock::Text { text } => {
                    let kind = if message.role == Role::Assistant {
                        "output_text"
                    } else {
                        "input_text"
                    };
                    push_item(
                        &mut items,
                        "user",
                        if message.role == Role::Assistant {
                            "assistant"
                        } else {
                            "user"
                        },
                        json!({"type": kind, "text": text}),
                    );
                }
                ContentBlock::ToolUse { id, name, input } => {
                    items.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": name,
                        // A string, not an object: this endpoint takes arguments
                        // as a JSON-encoded string.
                        "arguments": input.to_string(),
                    }));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    items.push(json!({
                        "type": "function_call_output",
                        "call_id": tool_use_id,
                        "output": content,
                    }));
                }
                // Images and replayed thinking have no representation in the flat
                // item list yet; dropping them is better than sending a shape the
                // endpoint rejects outright.
                ContentBlock::Image { .. } | ContentBlock::Thinking { .. } => {}
            }
        }
    }
    items
}

/// Appends a content item, merging into the previous turn when roles match.
///
/// The endpoint rejects two adjacent items with the same role in some cases, and
/// merging keeps the transcript close to what the model saw last turn.
fn push_item(items: &mut Vec<Value>, _kind: &str, role: &str, part: Value) {
    if let Some(last) = items.last_mut() {
        let same_role = last.get("role").and_then(Value::as_str) == Some(role);
        let is_message = last.get("type").and_then(Value::as_str) != Some("function_call")
            && last.get("type").and_then(Value::as_str) != Some("function_call_output");
        if same_role && is_message {
            if let Some(Value::Array(parts)) = last.get_mut("content") {
                parts.push(part);
                return;
            }
        }
    }
    // No `type` field: upstream omits it for message items, and the endpoint
    // infers "message" from the presence of `role`.
    items.push(json!({
        "role": role,
        "content": [part],
    }));
}

fn tool_to_responses(tool: &ToolDefinition) -> Value {
    json!({
        "type": "function",
        // Flat here, unlike chat-completions which nests under `function`.
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
        // `strict` is omitted rather than sent as false, matching upstream.
    })
}

fn classify_send_error(err: reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        return ProviderError::Timeout(0.0);
    }
    ProviderError::Transport(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(messages: Vec<Message>) -> Value {
        OpenAiResponsesProvider::build_body(&CompletionRequest::simple("gpt-5", messages))
    }

    fn fold(events: &[Value]) -> TurnState {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        for event in events {
            apply_event(event, &mut state, &mut sink).expect("event should apply");
        }
        state
    }

    #[test]
    fn the_system_prompt_is_instructions_and_not_an_item() {
        let value = body(vec![Message::system("be terse"), Message::user("hi")]);
        assert_eq!(value["instructions"], json!("be terse"));
        let input = value["input"].as_array().unwrap();
        assert_eq!(input.len(), 1, "the system turn must not become an item");
        assert_eq!(input[0]["role"], json!("user"));
    }

    #[test]
    fn the_token_cap_is_always_sent() {
        // This endpoint requires the field.
        let mut req = CompletionRequest::simple("gpt-5", vec![Message::user("hi")]);
        req.settings.max_tokens = None;
        let value = OpenAiResponsesProvider::build_body(&req);
        assert!(value["max_output_tokens"].is_number());
        assert_eq!(value["max_output_tokens"], json!(DEFAULT_MAX_OUTPUT_TOKENS));
        assert!(
            value.get("max_tokens").is_none(),
            "max_tokens is the chat-completions name and is ignored here"
        );
    }

    #[test]
    fn a_tool_call_is_a_flat_item_with_arguments_as_a_string() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "read_file".into(),
                input: json!({"path": "a.txt"}),
            }],
        }];
        let items = messages_to_responses(&messages);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["type"], json!("function_call"));
        assert_eq!(items[0]["call_id"], json!("call_1"));
        assert_eq!(items[0]["name"], json!("read_file"));
        assert!(
            items[0]["arguments"].is_string(),
            "arguments must be a JSON-encoded string, not an object"
        );
        assert_eq!(items[0]["arguments"], json!(r#"{"path":"a.txt"}"#));
    }

    #[test]
    fn a_tool_result_is_its_own_item() {
        let messages = vec![Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "done".into(),
                is_error: false,
            }],
        }];
        let items = messages_to_responses(&messages);
        assert_eq!(items[0]["type"], json!("function_call_output"));
        assert_eq!(items[0]["call_id"], json!("call_1"));
        assert_eq!(items[0]["output"], json!("done"));
    }

    #[test]
    fn assistant_text_uses_output_text_and_user_text_uses_input_text() {
        // The part type is role-dependent, which is easy to get wrong and fails
        // with a validation error rather than a missing field.
        let items = messages_to_responses(&[
            Message::user("question"),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "answer".into(),
                }],
            },
        ]);
        assert_eq!(items[0]["content"][0]["type"], json!("input_text"));
        assert_eq!(items[1]["role"], json!("assistant"));
        assert_eq!(items[1]["content"][0]["type"], json!("output_text"));
    }

    #[test]
    fn adjacent_text_items_merge_into_one_message() {
        let items = messages_to_responses(&[Message::user("a"), Message::user("b")]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn tools_are_flat() {
        let mut req = CompletionRequest::simple("gpt-5", vec![Message::user("hi")]);
        req.tools = vec![ToolDefinition {
            name: "read_file".into(),
            description: "read".into(),
            parameters: json!({"type": "object"}),
        }];
        let value = OpenAiResponsesProvider::build_body(&req);
        let tool = &value["tools"][0];
        assert_eq!(tool["type"], json!("function"));
        assert_eq!(tool["name"], json!("read_file"));
        assert!(tool["parameters"].is_object());
        assert!(
            tool.get("strict").is_none(),
            "`strict` is omitted rather than sent as false, matching upstream"
        );
        // `tool_choice` is a sibling of `tools`, not a field of a tool.
        assert_eq!(value["tool_choice"], json!("auto"));
        assert!(
            tool.get("function").is_none(),
            "the nested chat-completions shape is rejected here"
        );
    }

    #[test]
    fn output_text_deltas_accumulate() {
        let state = fold(&[
            json!({"type":"response.output_text.delta","delta":"Hel"}),
            json!({"type":"response.output_text.delta","delta":"lo"}),
        ]);
        assert_eq!(state.text, "Hello");
    }

    #[test]
    fn reasoning_summaries_stay_out_of_the_reply() {
        let state = fold(&[
            json!({"type":"response.reasoning_summary_text.delta","delta":"thinking"}),
            json!({"type":"response.output_text.delta","delta":"answer"}),
        ]);
        assert_eq!(state.reasoning, "thinking");
        assert_eq!(state.text, "answer");
    }

    #[test]
    fn a_function_call_reassembles_from_argument_deltas() {
        let state = fold(&[
            json!({"type":"response.output_item.added","output_index":0,
                   "item":{"type":"function_call","id":"fc_1","call_id":"call_1",
                           "name":"read_file","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1",
                   "delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1",
                   "delta":"\"a.txt\"}"}),
            json!({"type":"response.output_item.done","output_index":0,
                   "item":{"type":"function_call","id":"fc_1","call_id":"call_1",
                           "name":"read_file","arguments":"{\"path\":\"a.txt\"}"}}),
        ]);
        assert_eq!(state.tool_calls.len(), 1);
        assert_eq!(state.tool_calls[0].name, "read_file");
        assert_eq!(state.tool_calls[0].id, "call_1");
        assert_eq!(state.tool_calls[0].arguments, json!({"path": "a.txt"}));
        assert!(state.partials.is_empty(), "a closed item must be removed");
    }

    #[test]
    fn an_unterminated_function_call_is_still_emitted() {
        let mut state = fold(
            &[json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc_9","call_id":"call_9",
                    "name":"t","arguments":"{}"}})],
        );
        assert!(state.tool_calls.is_empty());
        let mut sink = crate::NullSink;
        state.drain_partials(&mut sink).unwrap();
        assert_eq!(state.tool_calls[0].name, "t");
    }

    #[test]
    fn incomplete_arguments_json_is_discarded() {
        let partial = PartialCall {
            call_id: "c".into(),
            name: "read_file".into(),
            arguments: "{\"path\":".into(),
        };
        assert!(partial.finish().is_none());
    }

    #[test]
    fn completion_carries_usage_and_cached_input() {
        let state = fold(&[json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "total_tokens": 120,
                    "input_tokens_details": { "cached_tokens": 64 }
                }
            }
        })]);
        assert_eq!(state.usage.input_tokens, 100);
        assert_eq!(state.usage.output_tokens, 20);
        assert_eq!(state.usage.cache_read_input_tokens, 64);
        assert!(state.finished, "the terminal event must stop the stream");
    }

    #[test]
    fn hitting_the_token_cap_is_distinguishable_from_a_clean_stop() {
        let state = fold(&[json!({
            "type": "response.incomplete",
            "response": {
                "status": "incomplete",
                "incomplete_details": { "reason": "max_output_tokens" },
                "usage": { "input_tokens": 10, "output_tokens": 8192 }
            }
        })]);
        assert_eq!(state.stop_reason, StopReason::MaxTokens);
    }

    #[test]
    fn a_failed_response_is_an_error_not_a_silent_empty_turn() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        let err = apply_event(
            &json!({"type":"response.failed","response":{
                "error":{"message":"The model produced an invalid response."}}}),
            &mut state,
            &mut sink,
        )
        .unwrap_err();
        match err {
            ProviderError::Http { message, .. } => assert!(message.contains("invalid")),
            other => panic!("expected an HTTP error, got {other:?}"),
        }
    }

    #[test]
    fn a_top_level_error_event_is_an_error() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        let err = apply_event(
            &json!({"type":"error","code":"rate_limit_exceeded","message":"slow down"}),
            &mut state,
            &mut sink,
        )
        .unwrap_err();
        assert!(matches!(err, ProviderError::Http { .. }), "got {err:?}");
    }

    #[test]
    fn unknown_event_types_are_ignored() {
        let state = fold(&[
            json!({"type":"response.in_progress"}),
            json!({"type":"response.some_future_event","x":1}),
        ]);
        assert!(state.text.is_empty());
    }

    #[test]
    fn the_endpoint_path_is_the_responses_route() {
        let p =
            OpenAiResponsesProvider::new("openai", None, ProviderConfig::default(), 30.0).unwrap();
        assert_eq!(p.responses_url("d"), "https://api.openai.com/v1/responses");
    }

    #[test]
    fn a_base_already_pointing_at_the_route_is_used_verbatim() {
        let p = OpenAiResponsesProvider::new(
            "openai",
            Some("https://gw.internal/v1/responses"),
            ProviderConfig::default(),
            30.0,
        )
        .unwrap();
        assert_eq!(p.responses_url("d"), "https://gw.internal/v1/responses");
    }
}
