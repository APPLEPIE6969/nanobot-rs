//! Anthropic Messages API.
//!
//! Hand-rolled on `reqwest` because no mature Rust client exists: `anthropic-async`
//! has no streaming, `async-anthropic` is an unmaintained fork of an unmaintained
//! crate, and `adk-anthropic` has negligible adoption. See `CLAUDE.md` trap 6.
//!
//! ## Why this is a real adapter and not an OpenAI-compat one
//!
//! The Messages API differs from `POST /chat/completions` in ways that are not
//! cosmetic, so routing Anthropic through [`crate::OpenAiCompatProvider`] produces
//! a request the API rejects:
//!
//! | | OpenAI-compat | Anthropic Messages |
//! |---|---|---|
//! | Auth | `Authorization: Bearer` | `x-api-key` |
//! | Version | none | `anthropic-version` header required |
//! | System prompt | a `system` message | a top-level `system` field |
//! | Tool schema | `parameters` | `input_schema` |
//! | Max tokens | optional | **required** |
//! | Tool results | a `tool` role message | a `user` turn with a `tool_result` block |
//! | Stream end | `data: [DONE]` | a `message_stop` event |
//!
//! This matters out of the box: the default model is
//! `anthropic/claude-opus-4-5`.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use nanobot_config::ProviderConfig;
use nanobot_types::{ContentBlock, LlmUsage, Message, ProviderError, Role};
use serde_json::{Value, json};

use crate::http::{DEFAULT_CHUNK_TIMEOUT, build_client};
use crate::{
    Completion, CompletionRequest, EventSink, Provider, StopReason, StreamEvent, ToolCall,
    ToolDefinition,
};

/// Default Anthropic API root. The registry stores this per provider; this is the
/// fallback when `apiBase` is unset.
pub const DEFAULT_BASE: &str = "https://api.anthropic.com";

/// Pinned API version.
///
/// Anthropic requires the header on every request and rejects unknown values, so
/// it is a constant rather than configuration. Bump it deliberately.
const API_VERSION: &str = "2023-06-01";

/// `max_tokens` is mandatory for this API, so a caller who left it unset still
/// needs a value. Matches the Python default rather than inventing one.
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// An Anthropic Messages provider.
///
/// [`Provider::complete`] is streaming-only: this API's non-streaming mode is the
/// same wire format assembled into one body, so streaming covers both and avoids
/// maintaining two parsers that drift.
#[derive(Debug)]
pub struct AnthropicProvider {
    id: String,
    base_url: String,
    config: ProviderConfig,
    client: reqwest::Client,
    chunk_timeout: Duration,
}

impl AnthropicProvider {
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
        Self::with_chunk_timeout(id, base_url, config, timeout, DEFAULT_CHUNK_TIMEOUT)
    }

    /// Builds a provider with an explicit SSE idle deadline.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Transport`] when the HTTP client cannot be built.
    pub fn with_chunk_timeout(
        id: impl Into<String>,
        base_url: Option<&str>,
        config: ProviderConfig,
        timeout: f64,
        chunk_timeout: Duration,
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
            chunk_timeout,
        })
    }

    fn messages_url(&self) -> String {
        if self.config.api_type == "chat_completions" {
            // Opt-in escape hatch for gateways that expose Anthropic models behind
            // an OpenAI-shaped surface.
            format!("{}/chat/completions", self.base_url)
        } else {
            format!("{}/v1/messages", self.base_url)
        }
    }

    /// Builds the request body.
    ///
    /// `system` is lifted out of the message list because this API has no system
    /// role. Every `System` message is concatenated, which matches Python.
    pub fn build_body(&self, req: &CompletionRequest) -> Value {
        let system = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n\n");

        let mut body = json!({
            "model": req.model,
            "messages": messages_to_anthropic(&req.messages),
            "max_tokens": req.settings.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            "stream": true,
        });

        if !system.is_empty() {
            // A block array, not a bare string. The string form is accepted by
            // the API but cannot carry `cache_control`, and upstream sends the
            // cached form; matching it is what makes prompt caching work.
            body["system"] = json!([{
                "type": "text",
                "text": system,
                "cache_control": { "type": "ephemeral" }
            }]);
        }
        if let Some(temperature) = req.settings.temperature {
            // Temperature and extended thinking are mutually exclusive on this API:
            // enabling thinking forces temperature to 1. Omitting it is better than
            // sending a value the API rejects.
            if req.settings.reasoning_effort.is_none() {
                body["temperature"] = json!(temperature);
            }
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(req.tools.iter().map(tool_to_anthropic).collect());
            // Explicit auto, matching upstream. Without it the API defaults to
            // `auto` anyway, but a captured body must match byte for byte.
            body["tool_choice"] = json!({ "type": "auto" });
        }
        if let Some(extra) = self.config.extra_body.as_ref() {
            for (key, value) in extra {
                body[key.as_str()] = value.clone();
            }
        }
        body
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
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
        let url = self.messages_url();
        let body = self.build_body(req);

        let mut request = self
            .client
            .post(&url)
            .header(
                "x-api-key",
                self.config.api_key.as_deref().unwrap_or_default(),
            )
            .header("anthropic-version", API_VERSION)
            .header("content-type", "application/json")
            .json(&body);
        if let Some(extra) = self.config.extra_headers.as_ref() {
            for (key, value) in extra {
                if let Some(text) = value.as_str() {
                    request = request.header(key.as_str(), text);
                }
            }
        }

        let response = request.send().await.map_err(map_send_error)?;
        let status = response.status();
        if !status.is_success() {
            // Before the body: `text()` consumes the response, headers included.
            let retry_after = crate::http::retry_after_secs(response.headers());
            let text = response.text().await.unwrap_or_default();
            let (message, parsed) = crate::http::error_message(status.as_u16(), &text);
            return Err(ProviderError::Http {
                status: status.as_u16(),
                message,
                body: parsed,
                retry_after_secs: retry_after,
            });
        }

        self.consume(response, sink).await
    }
}

impl AnthropicProvider {
    /// Reads the event stream and folds it into a [`Completion`].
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
            // Per-chunk deadline: a stream that has gone quiet is a stall, not a
            // slow generation. Matches the OpenAI-compatible adapter.
            let next = tokio::time::timeout(self.chunk_timeout, stream.next()).await;
            let chunk = match next {
                Err(_elapsed) => {
                    return Err(ProviderError::Timeout(self.chunk_timeout.as_secs_f64()));
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(ProviderError::Transport(e.to_string())),
                Ok(Some(Ok(bytes))) => bytes,
            };

            let text_chunk = String::from_utf8_lossy(&chunk);
            for event in decoder.push(&text_chunk)? {
                let value: Value = match serde_json::from_str(&event) {
                    Ok(value) => value,
                    // Keep-alive comments and non-JSON frames are not fatal.
                    Err(_) => continue,
                };
                apply_event(&value, &mut state, sink)?;
            }
        }

        // A stream may end without `message_stop`, leaving a frame buffered.
        for event in decoder.flush() {
            if let Ok(value) = serde_json::from_str::<Value>(&event) {
                apply_event(&value, &mut state, sink)?;
            }
        }

        state.finish(sink)
    }
}

/// Accumulates one streaming `tool_use` content block.
#[derive(Debug, Default)]
struct PartialBlock {
    id: String,
    name: String,
    /// Raw JSON text, assembled from `input_json_delta` fragments.
    json: String,
}

impl PartialBlock {
    /// Emits the call once its arguments parse.
    ///
    /// `None` for a block with no name, or with arguments that never formed
    /// valid JSON. Both mean the stream ended mid-tool, and emitting half an
    /// object would fail at execution time with a misleading error.
    fn finish(self) -> Option<ToolCall> {
        if self.name.is_empty() {
            return None;
        }
        let arguments = if self.json.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(&self.json) {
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
            id: self.id,
            name: self.name,
            arguments,
        })
    }
}

/// Everything a turn accumulates while events stream in.
///
/// Grouped into one value so [`apply_event`] takes a state and an event rather
/// than seven separate out-parameters, which is how the accumulator and the
/// caller's bookkeeping drift out of sync.
#[derive(Debug, Default)]
struct TurnState {
    text: String,
    reasoning: String,
    /// Streaming `tool_use` blocks, keyed by the API's content-block index.
    partials: BTreeMap<u64, PartialBlock>,
    tool_calls: Vec<ToolCall>,
    usage: LlmUsage,
    stop_reason: StopReason,
}

impl TurnState {
    /// Emits any tool call still buffered from an unterminated block.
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

    /// Builds the final [`Completion`], emitting anything still buffered.
    fn finish(mut self, sink: &mut dyn EventSink) -> Result<Completion, ProviderError> {
        sink.on_event(StreamEvent::ReasoningEnd)?;

        // Only emit a call once its arguments JSON is complete, so the caller
        // never executes half-received JSON.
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

/// Folds one Anthropic SSE event into the turn state.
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
        // Carries the opening usage report for the whole turn.
        "message_start" => {
            if let Some(u) = event.pointer("/message/usage") {
                merge_usage(&mut state.usage, u);
            }
        }
        "content_block_start" => {
            let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
            let block = event.get("content_block").cloned().unwrap_or(Value::Null);
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                let partial = state.partials.entry(index).or_default();
                partial.id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                partial.name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
            } else if block.get("type").and_then(Value::as_str) == Some("thinking") {
                if let Some(first) = block.get("thinking").and_then(Value::as_str) {
                    if !first.is_empty() {
                        state.reasoning.push_str(first);
                        sink.on_event(StreamEvent::ReasoningDelta(first.to_string()))?;
                    }
                }
            }
        }
        "content_block_delta" => {
            let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
            let delta = event.get("delta").cloned().unwrap_or(Value::Null);
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(chunk) = delta.get("text").and_then(Value::as_str) {
                        if !chunk.is_empty() {
                            state.text.push_str(chunk);
                            sink.on_event(StreamEvent::TextDelta(chunk.to_string()))?;
                        }
                    }
                }
                Some("thinking_delta") => {
                    if let Some(chunk) = delta.get("thinking").and_then(Value::as_str) {
                        if !chunk.is_empty() {
                            state.reasoning.push_str(chunk);
                            sink.on_event(StreamEvent::ReasoningDelta(chunk.to_string()))?;
                        }
                    }
                }
                // The streamed remainder of a tool call's arguments.
                Some("input_json_delta") => {
                    if let Some(fragment) = delta.get("partial_json").and_then(Value::as_str) {
                        if let Some(partial) = state.partials.get_mut(&index) {
                            partial.json.push_str(fragment);
                        }
                    }
                }
                _ => {}
            }
        }
        // Closes a block. A tool call is completed here rather than at end of
        // stream so `tool_calls` is populated even if the stream then stalls.
        "content_block_stop" => {
            let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
            if let Some(partial) = state.partials.remove(&index) {
                if let Some(call) = partial.finish() {
                    sink.on_event(StreamEvent::ToolCall(call.clone()))?;
                    state.tool_calls.push(call);
                }
            }
        }
        "message_delta" => {
            if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                state.stop_reason = match reason {
                    "tool_use" => StopReason::ToolUse,
                    "max_tokens" => StopReason::MaxTokens,
                    // `stop_sequence` is a real stop, not a truncation.
                    "stop_sequence" | "end_turn" => StopReason::EndTurn,
                    _ => StopReason::EndTurn,
                };
            }
            if let Some(u) = event.get("usage") {
                if !u.is_null() {
                    merge_usage(&mut state.usage, u);
                }
            }
        }
        // An error can arrive as an event on a 200 response.
        "error" => {
            let message = event
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("provider reported an error mid-stream");
            return Err(ProviderError::Http {
                // A mid-stream error frame carries no response headers.
                retry_after_secs: None,
                status: 500,
                message: message.to_string(),
                body: Some(event.clone()),
            });
        }
        _ => {}
    }
    Ok(())
}

/// Applies an Anthropic usage object, updating only the fields it actually
/// contains.
///
/// This API reports usage twice and the two reports are not the same shape:
/// `message_start` carries `input_tokens`, and `message_delta` carries
/// `output_tokens` with the input side absent. Replacing wholesale on the second
/// report resets the input count to zero, which shows up as a prompt that appears
/// free to read.
fn merge_usage(usage: &mut LlmUsage, value: &Value) {
    let get = |key: &str| value.get(key).and_then(Value::as_u64);
    if let Some(v) = get("input_tokens") {
        usage.input_tokens = v;
    }
    if let Some(v) = get("output_tokens") {
        usage.output_tokens = v;
    }
    if let Some(v) = get("cache_creation_input_tokens") {
        usage.cache_creation_input_tokens = v;
    }
    if let Some(v) = get("cache_read_input_tokens") {
        usage.cache_read_input_tokens = v;
    }
}

/// Maps a usage object, for a report that stands alone.
///
/// Anthropic reports `input_tokens`/`output_tokens` plus separate prompt-cache
/// counters, which [`LlmUsage`] models directly.
#[cfg(test)]
fn usage_from_anthropic(value: &Value) -> LlmUsage {
    let mut usage = LlmUsage::default();
    merge_usage(&mut usage, value);
    usage
}

/// Converts our messages into the Messages API shape.
/// Converts one message into the Messages API shape, or `None` to skip it.
///
/// A turn whose content is text only is sent as a bare string, matching upstream.
/// The block array is only needed once something structured is present, and both
/// forms are accepted by the API.
fn turn_to_anthropic(message: &Message) -> Option<Value> {
    // A tool result belongs to the user turn, not its own role.
    let is_tool_result = message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
    let role = if is_tool_result {
        "user"
    } else {
        assistant_or_user(message.role)
    };

    let text_only = !message.content.is_empty()
        && message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Text { .. }));

    let content = if text_only {
        Value::String(message.text())
    } else {
        let blocks: Vec<Value> = message
            .content
            .iter()
            .filter_map(block_to_anthropic)
            .collect();
        if blocks.is_empty() {
            return None;
        }
        Value::Array(blocks)
    };

    Some(json!({ "role": role, "content": content }))
}

/// Converts our messages into the Messages API shape.
///
/// `system` turns are dropped: they are lifted into the top-level field by
/// [`AnthropicProvider::build_body`]. Tool results become `user` turns holding
/// `tool_result` blocks, because this API has no tool role.
///
/// Consecutive same-role turns are merged, because the API rejects two adjacent
/// `user` messages.
pub(crate) fn messages_to_anthropic(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();

    for message in messages {
        if message.role == Role::System {
            continue;
        }
        let Some(turn) = turn_to_anthropic(message) else {
            continue;
        };

        let merges = out
            .last()
            .is_some_and(|last| last.get("role") == turn.get("role"));
        if merges {
            let incoming = turn.get("content").cloned();
            let existing = out.last_mut().and_then(|t| t.get_mut("content"));
            match (existing, incoming) {
                (Some(Value::String(existing)), Some(Value::String(more))) => {
                    existing.push_str(&more);
                    continue;
                }
                (Some(Value::Array(existing)), Some(Value::Array(more))) => {
                    existing.extend(more);
                    continue;
                }
                // Mixed forms cannot merge without reshaping the turn, so it is
                // kept separate rather than silently rewritten.
                _ => {}
            }
        }
        out.push(turn);
    }
    out
}

fn assistant_or_user(role: Role) -> &'static str {
    match role {
        Role::Assistant => "assistant",
        _ => "user",
    }
}

/// Maps one content block, or `None` when it carries no content for this API.
fn block_to_anthropic(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::Text { text } => Some(json!({ "type": "text", "text": text })),
        ContentBlock::Image {
            media_type,
            data,
            url,
        } => {
            // Inline base64 is the portable form; a remote URL is only accepted by
            // this API for models that support it. An image block carrying neither
            // is dropped rather than sent as an invalid source.
            data.as_ref()
                .map(|b64| {
                    json!({
                        "type": "image",
                        "source": { "type": "base64", "media_type": media_type, "data": b64 }
                    })
                })
                .or_else(|| {
                    url.as_ref().map(|url| {
                        json!({
                            "type": "image",
                            "source": { "type": "url", "url": url }
                        })
                    })
                })
        }
        ContentBlock::ToolUse { id, name, input } => Some(json!({
            "type": "tool_use", "id": id, "name": name, "input": input,
            // Marks the call as cacheable, matching upstream.
            "cache_control": { "type": "ephemeral" }
        })),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            let mut block = json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content
            });
            // Only sent when true: the API defaults to false, and upstream omits it.
            if *is_error {
                block["is_error"] = json!(true);
            }
            Some(block)
        }
        // Thinking blocks are replayed so multi-turn reasoning stays coherent.
        // The signature is required for the API to accept the block.
        ContentBlock::Thinking {
            thinking,
            signature,
        } => Some(json!({
            "type": "thinking",
            "thinking": thinking,
            "signature": signature.clone().unwrap_or_default()
        })),
    }
}

fn tool_to_anthropic(tool: &ToolDefinition) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        // The API names the schema `input_schema`, not `parameters`.
        "input_schema": tool.parameters,
        // Marks the tool definition as cacheable, matching upstream so a long
        // system prompt is not re-billed on every turn.
        "cache_control": { "type": "ephemeral" },
    })
}

fn map_send_error(err: reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        return ProviderError::Timeout(0.0);
    }
    if err.is_connect() {
        return ProviderError::Transport(format!("could not connect: {err}"));
    }
    ProviderError::Transport(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanobot_config::ProviderConfig;

    /// A provider with a placeholder key. Body construction needs no network.
    fn provider() -> AnthropicProvider {
        AnthropicProvider::new(
            "anthropic",
            None,
            ProviderConfig {
                api_key: Some("sk-ant-test-not-real".into()),
                ..Default::default()
            },
            30.0,
        )
        .expect("provider should build")
    }

    fn body(json_messages: Vec<Message>) -> Value {
        let mut req = CompletionRequest::simple("claude-opus-4-5", json_messages);
        req.settings.max_tokens = Some(1000);
        provider().build_body(&req)
    }

    /// A provider pointed at `base`, for the paths that need a real HTTP peer.
    fn provider_at(base: &str) -> AnthropicProvider {
        AnthropicProvider::new(
            "anthropic",
            Some(base),
            ProviderConfig {
                api_key: Some("sk-ant-test-not-real".into()),
                ..Default::default()
            },
            30.0,
        )
        .expect("provider should build")
    }

    fn request(messages: Vec<Message>) -> CompletionRequest {
        let mut req = CompletionRequest::simple("claude-opus-4-5", messages);
        req.settings.max_tokens = Some(1000);
        req
    }

    /// A server that answers with SSE frames, for the streaming paths.
    async fn spawn_sse_server(frames: Vec<&'static str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf).await;
            let mut body = String::new();
            for frame in frames {
                body.push_str("data: ");
                body.push_str(frame);
                body.push_str("\n\n");
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body.as_bytes()).await;
            let _ = socket.flush().await;
        });
        format!("http://{addr}")
    }

    #[test]
    fn the_url_carries_the_api_version() {
        // The Messages API is versioned in the path, not in a header.
        let provider = provider_at("https://api.anthropic.com");
        let url = provider.messages_url();
        assert!(url.ends_with("/v1/messages"), "{url}");
    }

    #[test]
    fn a_base_that_already_names_the_version_is_not_doubled() {
        let provider = provider_at("https://api.anthropic.com/v1");
        let url = provider.messages_url();
        assert!(url.ends_with("/v1/messages"), "{url}");
    }

    #[test]
    fn the_system_prompt_is_a_block_with_cache_control() {
        // A bare string is accepted by the API but cannot carry `cache_control`,
        // and without it a long system prompt is re-billed on every turn.
        let provider = provider_at("https://api.anthropic.com");
        let built = provider.build_body(&request(vec![
            Message::system("be terse"),
            Message::user("hi"),
        ]));
        assert_eq!(built["system"][0]["type"], "text");
        assert_eq!(built["system"][0]["text"], "be terse");
        assert_eq!(built["system"][0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn no_system_prompt_means_no_system_key() {
        let provider = provider_at("https://api.anthropic.com");
        let built = provider.build_body(&request(vec![Message::user("hi")]));
        assert!(built.get("system").is_none());
    }

    #[test]
    fn temperature_is_included_without_thinking() {
        let provider = provider_at("https://api.anthropic.com");
        let mut req = request(vec![Message::user("hi")]);
        req.settings.temperature = Some(0.3);
        let built = provider.build_body(&req);
        assert_eq!(built["temperature"], 0.3);
    }

    #[test]
    fn extra_body_keys_are_merged_into_the_request() {
        let mut config = ProviderConfig {
            api_key: Some("sk-ant-test-not-real".into()),
            ..Default::default()
        };
        config.extra_body = Some(
            [("thinking".to_string(), json!({ "type": "enabled" }))]
                .into_iter()
                .collect(),
        );
        let provider =
            AnthropicProvider::new("anthropic", Some("https://api.anthropic.com"), config, 30.0)
                .expect("provider should build");
        let built = provider.build_body(&request(vec![Message::user("hi")]));
        assert_eq!(built["thinking"]["type"], "enabled");
    }

    #[tokio::test]
    async fn a_streamed_response_is_folded_into_a_completion() {
        let base = spawn_sse_server(vec![
            r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":0}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello "}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"world"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
        ])
        .await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let completion = provider
            .complete(&request(vec![Message::user("hi")]), &mut sink)
            .await
            .expect("complete");

        assert_eq!(completion.text, "hello world");
        // The second usage report must not reset the input count.
        assert_eq!(completion.usage.input_tokens, 12);
        assert_eq!(completion.usage.output_tokens, 5);
    }

    #[tokio::test]
    async fn a_tool_use_is_reassembled_from_its_argument_deltas() {
        let base = spawn_sse_server(vec![
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"read_file"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
        ])
        .await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let completion = provider
            .complete(&request(vec![Message::user("read it")]), &mut sink)
            .await
            .expect("complete");

        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].name, "read_file");
        assert_eq!(completion.tool_calls[0].arguments["path"], "a.txt");
        assert_eq!(completion.stop_reason, StopReason::ToolUse);
    }

    #[tokio::test]
    async fn thinking_is_kept_out_of_the_reply() {
        let base = spawn_sse_server(vec![
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"pondering"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":" more"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"the answer"}}"#,
        ])
        .await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let completion = provider
            .complete(&request(vec![Message::user("hi")]), &mut sink)
            .await
            .expect("complete");

        assert_eq!(completion.text, "the answer");
        assert!(completion.reasoning.contains("pondering"));
    }

    #[tokio::test]
    async fn a_non_2xx_response_is_reported_with_its_status() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf).await;
            let payload = r#"{"error":{"message":"bad request"}}"#;
            let head = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(payload.as_bytes()).await;
            let _ = socket.flush().await;
        });
        let provider = provider_at(&format!("http://{addr}"));
        let mut sink = crate::TextCollector::default();

        let err = provider
            .complete(&request(vec![Message::user("hi")]), &mut sink)
            .await
            .expect_err("must fail");

        assert!(
            matches!(err, ProviderError::Http { status: 400, .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_stalled_stream_times_out_rather_than_hanging() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf).await;
            // Chunked with no chunk sent: the body never ends, so the client
            // waits on a stream that will never produce a frame.
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n";
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.flush().await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let mut provider = provider_at(&format!("http://{addr}"));
        provider.chunk_timeout = std::time::Duration::from_millis(200);
        let mut sink = crate::TextCollector::default();

        let err = provider
            .complete(&request(vec![Message::user("hi")]), &mut sink)
            .await
            .expect_err("must fail");

        assert!(matches!(err, ProviderError::Timeout(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn a_transport_failure_is_reported() {
        let provider = provider_at("http://127.0.0.1:1");
        let mut sink = crate::TextCollector::default();

        let err = provider
            .complete(&request(vec![Message::user("hi")]), &mut sink)
            .await
            .expect_err("must fail");

        assert!(matches!(err, ProviderError::Transport(_)), "got {err:?}");
    }

    #[test]
    fn the_provider_reports_its_own_id() {
        let provider = provider_at("https://api.anthropic.com");
        assert_eq!(Provider::id(&provider), "anthropic");
    }

    #[test]
    fn a_tool_result_only_sends_is_error_when_it_is_true() {
        // The API defaults to false and upstream omits it.
        let ok = block_to_anthropic(&ContentBlock::ToolResult {
            tool_use_id: "tu_1".into(),
            content: "fine".into(),
            is_error: false,
        })
        .expect("block");
        assert!(ok.get("is_error").is_none());

        let bad = block_to_anthropic(&ContentBlock::ToolResult {
            tool_use_id: "tu_1".into(),
            content: "broken".into(),
            is_error: true,
        })
        .expect("block");
        assert_eq!(bad["is_error"], true);
    }

    #[test]
    fn an_image_with_inline_data_becomes_a_base64_source() {
        let block = block_to_anthropic(&ContentBlock::Image {
            media_type: "image/png".into(),
            data: Some("aGVsbG8=".into()),
            url: None,
        })
        .expect("block");
        assert_eq!(block["source"]["type"], "base64");
        assert_eq!(block["source"]["media_type"], "image/png");
        assert_eq!(block["source"]["data"], "aGVsbG8=");
    }

    #[test]
    fn an_image_with_only_a_url_becomes_a_url_source() {
        let block = block_to_anthropic(&ContentBlock::Image {
            media_type: "image/png".into(),
            data: None,
            url: Some("https://example.invalid/a.png".into()),
        })
        .expect("block");
        assert_eq!(block["source"]["type"], "url");
        assert_eq!(block["source"]["url"], "https://example.invalid/a.png");
    }

    #[test]
    fn an_image_with_neither_data_nor_url_is_dropped() {
        // Sending an invalid source is worse than sending nothing.
        let block = block_to_anthropic(&ContentBlock::Image {
            media_type: "image/png".into(),
            data: None,
            url: None,
        });
        assert!(block.is_none());
    }

    #[test]
    fn a_thinking_block_is_replayed_with_its_signature() {
        // The signature is required for the API to accept the block.
        let block = block_to_anthropic(&ContentBlock::Thinking {
            thinking: "pondering".into(),
            signature: Some("sig".into()),
        })
        .expect("block");
        assert_eq!(block["type"], "thinking");
        assert_eq!(block["thinking"], "pondering");
        assert_eq!(block["signature"], "sig");
    }

    #[test]
    fn a_thinking_block_without_a_signature_still_converts() {
        let block = block_to_anthropic(&ContentBlock::Thinking {
            thinking: "pondering".into(),
            signature: None,
        })
        .expect("block");
        assert_eq!(block["signature"], "");
    }

    #[test]
    fn a_tool_use_block_is_marked_cacheable() {
        let block = block_to_anthropic(&ContentBlock::ToolUse {
            id: "tu_1".into(),
            name: "read_file".into(),
            input: json!({ "path": "a.txt" }),
        })
        .expect("block");
        assert_eq!(block["type"], "tool_use");
        assert_eq!(block["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn a_text_only_turn_is_sent_as_a_bare_string() {
        // The API accepts both forms; the string form is what upstream sends.
        let turns = messages_to_anthropic(&[Message::user("hello")]);
        assert_eq!(turns[0]["content"], "hello");
    }

    #[test]
    fn adjacent_turns_of_different_roles_are_kept_apart() {
        let turns = messages_to_anthropic(&[Message::user("a"), Message::assistant("b")]);
        assert_eq!(turns.len(), 2);
    }

    #[test]
    fn a_turn_with_no_convertible_blocks_is_dropped() {
        let mut message = Message::user("");
        message.content = vec![ContentBlock::Image {
            media_type: "image/png".into(),
            data: None,
            url: None,
        }];
        let turns = messages_to_anthropic(&[message]);
        assert!(turns.is_empty());
    }

    #[test]
    fn usage_from_anthropic_reads_both_sides() {
        let usage = usage_from_anthropic(&json!({
            "input_tokens": 9,
            "output_tokens": 4,
            "cache_read_input_tokens": 2
        }));
        assert_eq!(usage.input_tokens, 9);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.cache_read_input_tokens, 2);
    }

    #[test]
    fn merging_usage_leaves_absent_fields_alone() {
        // The second report carries only the output side. Replacing wholesale
        // would make the prompt look free.
        let mut usage = LlmUsage {
            input_tokens: 12,
            ..Default::default()
        };
        merge_usage(&mut usage, &json!({ "output_tokens": 5 }));
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 5);
    }

    #[test]
    fn a_stop_sequence_is_a_clean_stop_not_a_truncation() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        apply_event(
            &json!({ "type": "message_delta", "delta": { "stop_reason": "stop_sequence" } }),
            &mut state,
            &mut sink,
        )
        .expect("event");
        assert_eq!(state.stop_reason, StopReason::EndTurn);
    }

    #[test]
    fn hitting_the_token_cap_is_distinguishable_from_a_clean_stop() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        apply_event(
            &json!({ "type": "message_delta", "delta": { "stop_reason": "max_tokens" } }),
            &mut state,
            &mut sink,
        )
        .expect("event");
        assert_eq!(state.stop_reason, StopReason::MaxTokens);
    }

    #[test]
    fn an_unknown_stop_reason_is_treated_as_a_clean_stop() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        apply_event(
            &json!({ "type": "message_delta", "delta": { "stop_reason": "something_new" } }),
            &mut state,
            &mut sink,
        )
        .expect("event");
        assert_eq!(state.stop_reason, StopReason::EndTurn);
    }

    #[test]
    fn an_unrecognised_event_is_ignored() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        apply_event(&json!({ "type": "ping" }), &mut state, &mut sink).expect("event");
        assert!(state.text.is_empty());
    }

    #[test]
    fn an_empty_delta_adds_nothing() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        apply_event(
            &json!({ "type": "content_block_delta", "delta": { "type": "text_delta", "text": "" } }),
            &mut state,
            &mut sink,
        )
        .expect("event");
        assert!(state.text.is_empty());
    }

    #[test]
    fn a_partial_block_with_no_name_is_discarded() {
        let partial = PartialBlock {
            id: "tu_1".into(),
            name: String::new(),
            json: "{}".into(),
        };
        assert!(partial.finish().is_none());
    }

    #[test]
    fn a_partial_block_with_no_arguments_becomes_an_empty_object() {
        let partial = PartialBlock {
            id: "tu_1".into(),
            name: "read_file".into(),
            json: String::new(),
        };
        let call = partial.finish().expect("a named call is emitted");
        assert_eq!(call.arguments, json!({}));
    }

    #[test]
    fn a_partial_block_with_unparsable_arguments_is_discarded() {
        let partial = PartialBlock {
            id: "tu_1".into(),
            name: "read_file".into(),
            json: "{not json".into(),
        };
        assert!(partial.finish().is_none());
    }

    #[test]
    fn a_partial_block_with_valid_arguments_keeps_them() {
        let partial = PartialBlock {
            id: "tu_1".into(),
            name: "read_file".into(),
            json: r#"{"path":"a.txt"}"#.into(),
        };
        let call = partial.finish().expect("a named call is emitted");
        assert_eq!(call.arguments["path"], "a.txt");
    }

    #[test]
    fn a_turn_with_a_tool_call_reports_tool_use_as_its_stop_reason() {
        let mut state = TurnState::default();
        state.tool_calls.push(ToolCall {
            id: "tu_1".into(),
            name: "read_file".into(),
            arguments: json!({}),
        });
        let mut sink = crate::NullSink;
        let completion = state.finish(&mut sink).expect("finish");
        assert_eq!(completion.stop_reason, StopReason::ToolUse);
    }

    #[test]
    fn system_prompts_leave_the_message_list() {
        let value = body(vec![Message::system("be terse"), Message::user("hi")]);
        // A block array, not a bare string, so the prompt can be cacheable.
        // Captured from upstream v0.3.5, which sends exactly this shape.
        assert_eq!(
            value["system"],
            json!([{ "type": "text", "text": "be terse", "cache_control": { "type": "ephemeral" } }])
        );
        let messages = value["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "the system turn must not be a message");
        assert_eq!(messages[0]["role"], json!("user"));
    }

    #[test]
    fn tools_carry_cache_control_and_an_explicit_auto_choice() {
        // Matches the upstream capture: without `cache_control` a long system
        // prompt is re-billed every turn, and the byte comparison in the
        // contract fixture would drift.
        let mut req = CompletionRequest::simple("m", vec![Message::user("hi")]);
        req.tools = vec![ToolDefinition {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
        }];
        let value = provider().build_body(&req);
        assert_eq!(
            value["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(value["tool_choice"], json!({"type": "auto"}));
    }

    #[test]
    fn no_tool_choice_is_sent_when_there_are_no_tools() {
        let value = body(vec![Message::user("hi")]);
        assert!(
            value.get("tool_choice").is_none(),
            "tool_choice without tools is rejected by the API"
        );
    }

    #[test]
    fn max_tokens_is_always_present() {
        // The API rejects a request without it, unlike OpenAI where it is optional.
        let mut req = CompletionRequest::simple("m", vec![Message::user("hi")]);
        req.settings.max_tokens = None;
        let value = provider().build_body(&req);
        assert!(value["max_tokens"].is_number());
        assert_eq!(value["max_tokens"], json!(DEFAULT_MAX_TOKENS));
    }

    #[test]
    fn tools_use_input_schema_not_parameters() {
        let mut req = CompletionRequest::simple("m", vec![Message::user("hi")]);
        req.tools = vec![ToolDefinition {
            name: "read_file".into(),
            description: "read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];
        let value = provider().build_body(&req);
        let tool = &value["tools"][0];
        assert!(tool.get("input_schema").is_some(), "expected input_schema");
        assert!(
            tool.get("parameters").is_none(),
            "parameters is the OpenAI name and is rejected here"
        );
    }

    #[test]
    fn a_tool_result_becomes_a_user_turn() {
        let messages = vec![Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
            }],
        }];
        let value = messages_to_anthropic(&messages);
        assert_eq!(value[0]["role"], json!("user"));
        assert_eq!(value[0]["content"][0]["type"], json!("tool_result"));
        assert_eq!(value[0]["content"][0]["tool_use_id"], json!("t1"));
    }

    #[test]
    fn adjacent_same_role_turns_are_merged() {
        // The API rejects two adjacent user turns.
        let messages = vec![Message::user("first"), Message::user("second")];
        let value = messages_to_anthropic(&messages);
        assert_eq!(value.len(), 1, "adjacent user turns must merge");
        // Text-only turns use the bare-string form, so merging concatenates.
        assert_eq!(
            value[0]["content"],
            json!("firstsecond"),
            "two text-only turns must merge into one string"
        );
    }
    /// Folds events into a fresh turn state with a null sink.
    fn fold(events: &[Value]) -> TurnState {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        for event in events {
            apply_event(event, &mut state, &mut sink).expect("event should apply");
        }
        state
    }

    #[test]
    fn text_deltas_accumulate_into_the_reply() {
        let state = fold(&[
            json!({"type":"content_block_delta","index":0,
                   "delta":{"type":"text_delta","text":"Hel"}}),
            json!({"type":"content_block_delta","index":0,
                   "delta":{"type":"text_delta","text":"lo "}}),
            json!({"type":"content_block_delta","index":0,
                   "delta":{"type":"text_delta","text":"world"}}),
        ]);
        assert_eq!(state.text, "Hello world");
    }

    #[test]
    fn thinking_deltas_are_kept_separate_from_text() {
        // The channel renders reasoning as a subordinate trace, so mixing it into
        // the reply would put model scratch work in front of the user.
        let state = fold(&[
            json!({"type":"content_block_start","index":0,
                   "content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,
                   "delta":{"type":"thinking_delta","thinking":"let me think"}}),
            json!({"type":"content_block_delta","index":1,
                   "delta":{"type":"text_delta","text":"answer"}}),
        ]);
        assert_eq!(state.reasoning, "let me think");
        assert_eq!(state.text, "answer");
    }

    #[test]
    fn a_tool_call_reassembles_from_input_json_delta_fragments() {
        let state = fold(&[
            json!({"type":"content_block_start","index":1,"content_block":
                   {"type":"tool_use","id":"tu_1","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":1,
                   "delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            json!({"type":"content_block_delta","index":1,
                   "delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}),
            json!({"type":"content_block_stop","index":1}),
        ]);

        assert_eq!(
            state.tool_calls.len(),
            1,
            "the tool call must survive fragmentation"
        );
        assert_eq!(state.tool_calls[0].name, "read_file");
        assert_eq!(state.tool_calls[0].id, "tu_1");
        assert_eq!(state.tool_calls[0].arguments, json!({"path": "a.txt"}));
        assert!(state.partials.is_empty(), "a closed block must be removed");
    }

    #[test]
    fn a_tool_call_still_emits_if_the_stream_stops_before_content_block_stop() {
        let mut state = fold(&[
            json!({"type":"content_block_start","index":0,"content_block":
            {"type":"tool_use","id":"tu_9","name":"t","input":{}}}),
        ]);

        // No content_block_stop, as happens when the connection drops mid-call.
        assert!(state.tool_calls.is_empty());
        let mut sink = crate::NullSink;
        state.drain_partials(&mut sink).unwrap();
        assert_eq!(
            state.tool_calls[0].name, "t",
            "an unterminated block is not lost"
        );
    }

    #[test]
    fn an_incomplete_arguments_json_is_discarded_not_emitted() {
        // Half an object would fail at execution time with a misleading
        // "invalid arguments" error rather than surfacing as a stream problem.
        let partial = PartialBlock {
            id: "t".into(),
            name: "read_file".into(),
            json: "{\"path\":".into(),
        };
        assert!(partial.finish().is_none());
    }

    #[test]
    fn a_tool_call_with_no_arguments_defaults_to_an_empty_object() {
        // A parameterless tool streams `{}`, but a provider that sends nothing
        // must not produce a call the executor cannot parse.
        let partial = PartialBlock {
            id: "t".into(),
            name: "list_dir".into(),
            json: String::new(),
        };
        assert_eq!(partial.finish().unwrap().arguments, json!({}));
    }

    #[test]
    fn stop_reason_tool_use_maps_to_the_shared_enum() {
        let state = fold(&[json!({"type":"message_delta",
            "delta":{"stop_reason":"tool_use"},
            "usage":{"output_tokens":42}})]);
        assert_eq!(state.stop_reason, StopReason::ToolUse);
        assert_eq!(state.usage.output_tokens, 42);
    }

    #[test]
    fn max_tokens_maps_to_max_tokens_not_a_generic_stop() {
        // Truncation must be distinguishable from a clean end of turn, or a
        // truncated reply is silently treated as complete.
        let state = fold(&[json!({"type":"message_delta",
            "delta":{"stop_reason":"max_tokens"}})]);
        assert_eq!(state.stop_reason, StopReason::MaxTokens);
    }

    #[test]
    fn a_stop_sequence_is_a_clean_end_of_turn() {
        let state = fold(&[json!({"type":"message_delta",
            "delta":{"stop_reason":"stop_sequence"}})]);
        assert_eq!(state.stop_reason, StopReason::EndTurn);
    }

    #[test]
    fn message_start_carries_the_input_side_of_usage() {
        let state = fold(&[json!({"type":"message_start","message":{"usage":{
            "input_tokens":120,"output_tokens":0}}})]);
        assert_eq!(state.usage.input_tokens, 120);
    }

    #[test]
    fn an_error_event_on_a_200_response_is_an_error() {
        // Same trap as NIM: the status code says success, the body does not.
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        let err = apply_event(
            &json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
            &mut state,
            &mut sink,
        )
        .unwrap_err();
        assert!(matches!(err, ProviderError::Http { .. }), "got {err:?}");
    }

    #[test]
    fn unknown_event_types_are_ignored() {
        // Providers add events over time. An unrecognised one must not fail a
        // turn that is otherwise fine.
        let state = fold(&[
            json!({"type":"ping"}),
            json!({"type":"some_future_event","data":{"x":1}}),
        ]);
        assert!(state.text.is_empty());
    }

    #[test]
    fn the_second_usage_report_does_not_erase_the_input_count() {
        // `message_start` reports input_tokens and `message_delta` reports only
        // output_tokens. Replacing wholesale made a non-trivial prompt bill as
        // free.
        let state = fold(&[
            json!({"type":"message_start","message":{"usage":{"input_tokens":4200}}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                   "usage":{"output_tokens":57}}),
        ]);
        assert_eq!(state.usage.input_tokens, 4200, "input count was lost");
        assert_eq!(state.usage.output_tokens, 57);
        assert_eq!(
            state.usage.effective_input_tokens(),
            4200,
            "the prompt should not look free"
        );
    }

    #[test]
    fn cache_counters_are_carried_through() {
        let usage = usage_from_anthropic(&json!({
            "input_tokens": 10,
            "output_tokens": 4,
            "cache_read_input_tokens": 90,
            "cache_creation_input_tokens": 7,
        }));
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.cache_read_input_tokens, 90);
        assert_eq!(usage.cache_creation_input_tokens, 7);
    }

    #[test]
    fn temperature_is_omitted_when_thinking_is_enabled() {
        // This API rejects temperature together with extended thinking.
        let mut req = CompletionRequest::simple("m", vec![Message::user("hi")]);
        req.settings.temperature = Some(0.1);
        req.settings.reasoning_effort = Some("high".into());
        let value = provider().build_body(&req);
        assert!(
            value.get("temperature").is_none(),
            "sending temperature with thinking is rejected by the API"
        );
    }

    #[test]
    fn the_default_endpoint_is_the_messages_api() {
        assert_eq!(
            provider().messages_url(),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn a_gateway_base_url_does_not_double_up_the_version_segment() {
        let p = AnthropicProvider::new(
            "anthropic",
            Some("https://proxy.internal/anthropic"),
            ProviderConfig {
                api_key: Some("k".into()),
                ..Default::default()
            },
            30.0,
        )
        .unwrap();
        assert_eq!(
            p.messages_url(),
            "https://proxy.internal/anthropic/v1/messages"
        );
    }

    #[test]
    fn trailing_slashes_in_a_base_url_do_not_double_up() {
        let p = AnthropicProvider::new(
            "anthropic",
            Some("https://proxy.internal/"),
            ProviderConfig {
                api_key: Some("k".into()),
                ..Default::default()
            },
            30.0,
        )
        .unwrap();
        assert_eq!(p.messages_url(), "https://proxy.internal/v1/messages");
    }

    #[test]
    fn the_api_version_header_is_pinned() {
        // Anthropic rejects a request without it, and rejects unknown values.
        assert_eq!(API_VERSION, "2023-06-01");
    }
    #[test]
    fn a_chat_completions_api_type_uses_the_openai_shape() {
        // Opt-in escape hatch for gateways that expose Anthropic models behind
        // an OpenAI-shaped surface.
        let provider = AnthropicProvider::new(
            "anthropic",
            None,
            ProviderConfig {
                api_key: Some("sk-ant-test-not-real".into()),
                api_type: "chat_completions".into(),
                ..Default::default()
            },
            30.0,
        )
        .expect("provider should build");
        let url = provider.messages_url();
        assert!(url.ends_with("/chat/completions"), "{url}");
    }

    #[test]
    fn the_provider_reports_its_own_id_and_type() {
        let provider = provider_at("https://api.anthropic.com");
        assert_eq!(Provider::id(&provider), "anthropic");
        // `as_any` is how a caller tells two adapters apart, since both report
        // the same registry name.
        assert!(provider.as_any().is::<AnthropicProvider>());
    }

    #[tokio::test]
    async fn a_non_json_frame_is_skipped_rather_than_fatal() {
        // Keep-alive comments are not fatal. Aborting the turn on one loses the
        // whole answer.
        let base = spawn_sse_server(vec!["not json at all", ": comment"]).await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let completion = provider
            .complete(&request(vec![Message::user("hi")]), &mut sink)
            .await
            .expect("complete");

        assert!(completion.text.is_empty());
    }

    #[tokio::test]
    async fn a_frame_left_in_the_buffer_at_end_of_stream_is_still_delivered() {
        // The provider may close the connection immediately after its last
        // frame, leaving a complete-looking event buffered. Treating EOF as the
        // terminator is what stops the final frame being lost.
        let base = spawn_sse_server(vec![
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"last"}}"#,
        ])
        .await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let completion = provider
            .complete(&request(vec![Message::user("hi")]), &mut sink)
            .await
            .expect("complete");

        assert_eq!(completion.text, "last");
    }

    #[test]
    fn a_tool_call_still_buffered_at_the_end_of_a_turn_is_emitted() {
        // The block never closed, so the call is emitted when the turn finishes.
        let mut state = TurnState::default();
        state.partials.insert(
            0,
            PartialBlock {
                id: "tu_1".into(),
                name: "read_file".into(),
                json: r#"{"path":"a.txt"}"#.into(),
            },
        );
        let mut sink = crate::NullSink;

        let completion = state.finish(&mut sink).expect("finish");

        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].name, "read_file");
    }

    #[test]
    fn a_buffered_call_with_no_name_is_dropped() {
        // A call the registry cannot run is not worth emitting.
        let mut state = TurnState::default();
        state.partials.insert(
            0,
            PartialBlock {
                id: "tu_1".into(),
                name: String::new(),
                json: "{}".into(),
            },
        );
        let mut sink = crate::NullSink;

        let completion = state.finish(&mut sink).expect("finish");

        assert!(completion.tool_calls.is_empty());
    }
}
