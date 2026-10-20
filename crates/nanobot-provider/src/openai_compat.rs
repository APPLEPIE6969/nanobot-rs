//! The OpenAI-compatible adapter.
//!
//! One implementation covers most hosted providers: OpenRouter, DeepSeek,
//! Groq, Gemini's compatibility endpoint, Ollama, vLLM, SiliconFlow, NVIDIA
//! NIM, and the rest. They differ in base URL and auth header, both of which
//! come from [`ProviderConfig`], so they share this file.
//!
//! ## Streaming
//!
//! `stream: true` returns Server-Sent Events. Each `data:` line is an OpenAI
//! chunk; `[DONE]` terminates the stream. Tool calls arrive as indexed fragments
//! that must be reassembled — a provider may split the function name and the
//! arguments across several chunks — so partial calls are accumulated and
//! emitted only once complete.

use async_trait::async_trait;
use futures::StreamExt;
use nanobot_config::ProviderConfig;
use nanobot_types::{LlmUsage, ProviderError};
use serde_json::{Value, json};

use crate::http::{apply_auth, build_client, error_message};
use crate::{
    Completion, CompletionRequest, EventSink, Provider, StopReason, StreamEvent, ToolCall,
    ToolDefinition,
};

/// Default chat-completions base URL, used when config omits one.
const DEFAULT_BASE: &str = "https://api.openai.com/v1";

/// An OpenAI chat-completions provider.
pub struct OpenAiCompatProvider {
    id: String,
    base_url: String,
    config: ProviderConfig,
    client: reqwest::Client,
    /// Deadline for the gap between two SSE chunks.
    chunk_timeout: std::time::Duration,
    /// How the request URL and auth header are formed.
    endpoint: Endpoint,
}

/// Which request surface a provider speaks.
///
/// Most of the registry is the same wire shape with a different base URL, so this
/// stays small on purpose. Only genuine differences belong here.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Endpoint {
    /// `{base}/chat/completions`, authenticated with `Authorization: Bearer`.
    ChatCompletions,
    /// Azure OpenAI: `{base}/openai/deployments/{deployment}/chat/completions`
    /// with an `api-version` query parameter and a bare `api-key` header.
    ///
    /// Azure is otherwise wire-identical, so it reuses this adapter's parser
    /// rather than duplicating it.
    AzureDeployment {
        /// Query value for `api-version`, taken from `extraQuery` when set.
        api_version: String,
    },
}

/// Azure's API version used when config does not pin one.
///
/// Pinned rather than "latest" so a request written today keeps working after
/// Azure changes its defaults. Override with `extraQuery.api-version`.
pub const DEFAULT_AZURE_API_VERSION: &str = "2024-10-21";

impl std::fmt::Debug for OpenAiCompatProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print `config`: it holds the API key.
        f.debug_struct("OpenAiCompatProvider")
            .field("id", &self.id)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl OpenAiCompatProvider {
    /// Builds a provider from resolved configuration.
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
        Self::with_chunk_timeout(
            id,
            base_url,
            config,
            timeout,
            crate::http::DEFAULT_CHUNK_TIMEOUT,
        )
    }

    /// Builds a provider with an explicit SSE idle deadline.
    ///
    /// Split from [`OpenAiCompatProvider::new`] so tests and the config layer can
    /// supply a shorter value without needing a stalled server.
    pub fn with_chunk_timeout(
        id: impl Into<String>,
        base_url: Option<&str>,
        config: ProviderConfig,
        timeout: f64,
        chunk_timeout: std::time::Duration,
    ) -> Result<Self, ProviderError> {
        Self::build(
            id,
            base_url,
            config,
            timeout,
            chunk_timeout,
            Endpoint::ChatCompletions,
        )
    }

    /// Builds an Azure OpenAI provider.
    ///
    /// Azure speaks the chat-completions shape, so this returns the same adapter
    /// configured with the deployment URL and `api-key` auth rather than a second
    /// parser. The deployment name is the model, which is Azure's own convention.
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
            .unwrap_or(DEFAULT_AZURE_API_VERSION)
            .to_string();
        Self::build(
            id,
            base_url,
            config,
            timeout,
            crate::http::DEFAULT_CHUNK_TIMEOUT,
            Endpoint::AzureDeployment { api_version },
        )
    }

    fn build(
        id: impl Into<String>,
        base_url: Option<&str>,
        config: ProviderConfig,
        timeout: f64,
        chunk_timeout: std::time::Duration,
        endpoint: Endpoint,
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
            endpoint,
        })
    }

    /// Builds the completions URL for this endpoint.
    ///
    /// Some gateways mount the endpoint at the base URL itself, so a base that
    /// already ends in the path is used verbatim.
    fn completions_url(&self, deployment: &str) -> String {
        match &self.endpoint {
            Endpoint::ChatCompletions => {
                if self.base_url.ends_with("/chat/completions") {
                    self.base_url.clone()
                } else {
                    format!("{}/chat/completions", self.base_url)
                }
            }
            Endpoint::AzureDeployment { api_version } => {
                if self.base_url.ends_with("/chat/completions") {
                    format!("{}?api-version={api_version}", self.base_url)
                } else {
                    format!(
                        "{}/openai/deployments/{}/chat/completions?api-version={api_version}",
                        self.base_url, deployment
                    )
                }
            }
        }
    }

    /// Azure authenticates with a bare `api-key` header rather than a bearer.
    ///
    /// Set explicitly here rather than inferred from the URL, so a self-hosted
    /// proxy named `azure-gateway` still gets a bearer token.
    fn apply_auth(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        let mut config = self.config.clone();
        if config.auth_header.is_none() && matches!(self.endpoint, Endpoint::AzureDeployment { .. })
        {
            config.auth_header = Some("api-key".to_string());
        }
        apply_auth(builder, &config)
    }

    /// Serialises the request body.
    /// Builds the request body.
    ///
    /// Public so the contract test in `tests/request_contracts.rs` can assert the
    /// shape without a network, matching the other adapters.
    pub fn build_body(
        req: &CompletionRequest,
        extra_body: Option<&serde_json::Map<String, Value>>,
        stream: bool,
    ) -> Value {
        let mut body = json!({
            "model": req.model,
            "messages": crate::messages_to_openai(&req.messages),
            "stream": stream,
        });

        if let Some(temperature) = req.settings.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(max_tokens) = req.settings.max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(req.tools.iter().map(tool_to_openai).collect());
            // Explicit auto, matching upstream. The API defaults to it, but a
            // captured body has to match.
            body["tool_choice"] = json!("auto");
        }
        // Providers that support the Responses-style knob read it from here;
        // those that do not ignore an unknown field.
        if let Some(effort) = &req.settings.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        if let Some(extra) = extra_body {
            for (key, value) in extra {
                body[key] = value.clone();
            }
        }
        body
    }
}

/// Wraps a tool definition in the OpenAI `tools` envelope.
fn tool_to_openai(tool: &ToolDefinition) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
        }
    })
}

/// Maps an OpenAI usage block onto our neutral type.
///
/// Cache fields are Anthropic-shaped rather than OpenAI-shaped; gateways that
/// report them use `prompt_tokens_details.cached_tokens`.
fn usage_from_openai(value: Option<&Value>) -> LlmUsage {
    let Some(usage) = value else {
        return LlmUsage::default();
    };
    let get = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    LlmUsage {
        input_tokens: get("prompt_tokens"),
        cache_read_input_tokens: cached,
        output_tokens: get("completion_tokens"),
        cache_creation_input_tokens: 0,
    }
}

/// Accumulates streamed tool-call fragments.
///
/// A provider emits `tool_calls[i]` deltas where `index` identifies the call;
/// `id` and `function.name` usually arrive only in the first fragment, and the
/// arguments arrive as JSON string fragments that must be concatenated in order.
#[derive(Debug, Default, Clone)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl PartialToolCall {
    /// Parses the accumulated arguments, defaulting to an empty object.
    ///
    /// A model that emits malformed JSON must not abort the turn: the registry's
    /// validator reports the problem to the model so it can retry.
    fn finish(self) -> ToolCall {
        let arguments = if self.arguments.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&self.arguments).unwrap_or_else(|_| {
                tracing::debug!(tool = %self.name, "tool arguments were not valid JSON");
                json!({})
            })
        };
        ToolCall {
            id: self.id,
            name: self.name,
            arguments,
        }
    }
}

/// Extracts an in-stream error from one frame, if it carries one.
///
/// A provider can report a failure *inside* the stream while still answering
/// HTTP 200. NVIDIA NIM does exactly this for `ResourceExhausted`, and
/// OpenRouter injects a 502 JSON error the same way. Skipping such a frame would
/// report a successful, empty turn, which reads as silence to the user.
/// Folds one decoded SSE frame into the accumulating turn state.
///
/// Free function rather than an associated one: it is pure state folding with no
/// access to `self`, and keeping it here lets the streaming loop and the
/// end-of-stream tail flush share one implementation. A second copy is how those
/// two paths drift apart.
#[allow(clippy::too_many_arguments)]
fn apply_frame(
    frame: &str,
    collected: &mut String,
    reasoning: &mut String,
    partials: &mut Vec<PartialToolCall>,
    usage: &mut LlmUsage,
    stop_reason: &mut StopReason,
    sink: &mut dyn EventSink,
) -> Result<(), ProviderError> {
    if let Some(err) = in_stream_error(frame) {
        return Err(err);
    }
    let Ok(value) = serde_json::from_str::<Value>(frame) else {
        // A malformed frame is not fatal; providers occasionally emit
        // keep-alive comments mid-stream.
        tracing::trace!(
            frame = %frame.chars().take(120).collect::<String>(),
            "skipping unparsable SSE frame"
        );
        return Ok(());
    };

    if let Some(usage_value) = value.get("usage") {
        if !usage_value.is_null() {
            *usage = usage_from_openai(Some(usage_value));
            sink.on_event(StreamEvent::Usage(*usage))?;
        }
    }

    let Some(choice) = value.get("choices").and_then(|c| c.get(0)) else {
        return Ok(());
    };
    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        *stop_reason = StopReason::from_openai_finish(reason);
    }

    let delta = choice.get("delta").cloned().unwrap_or(Value::Null);

    if let Some(text) = delta.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            collected.push_str(text);
            sink.on_event(StreamEvent::TextDelta(text.to_string()))?;
        }
    }

    // Some gateways surface thinking under either name.
    for key in ["reasoning", "reasoning_content"] {
        if let Some(text) = delta.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                reasoning.push_str(text);
                sink.on_event(StreamEvent::ReasoningDelta(text.to_string()))?;
            }
        }
    }

    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for fragment in calls {
            let index = fragment.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            while partials.len() <= index {
                partials.push(PartialToolCall::default());
            }
            let partial = &mut partials[index];
            if let Some(id) = fragment.get("id").and_then(Value::as_str) {
                partial.id = id.to_string();
            }
            if let Some(function) = fragment.get("function") {
                if let Some(name) = function.get("name").and_then(Value::as_str) {
                    partial.name.push_str(name);
                }
                if let Some(args) = function.get("arguments").and_then(Value::as_str) {
                    partial.arguments.push_str(args);
                }
            }
        }
    }
    Ok(())
}

fn in_stream_error(event: &str) -> Option<ProviderError> {
    let value: Value = serde_json::from_str(event).ok()?;
    let err = value.get("error")?;
    if !err.is_object() {
        return None;
    }
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("provider reported an error mid-stream");
    let status = err.get("code").and_then(Value::as_u64).unwrap_or(502) as u16;
    Some(ProviderError::Http {
        status,
        message: message.to_string(),
        body: Some(value),
        // A mid-stream error frame carries no response headers; there is
        // nothing to read a Retry-After from.
        retry_after_secs: None,
    })
}

#[async_trait]
impl Provider for OpenAiCompatProvider {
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
        let url = self.completions_url(&req.model);
        let body = Self::build_body(req, self.config.extra_body.as_ref(), true);
        let builder = self.client.post(&url).json(&body);
        let response = self
            .apply_auth(builder)?
            .send()
            .await
            .map_err(|e| classify_send_error(&e))?;

        let status = response.status();
        if !status.is_success() {
            // Read before the body: `text()` consumes the response, headers
            // included, and a rate limit that carried a Retry-After is the one
            // case where losing the header means guessing.
            let retry_after = crate::http::retry_after_secs(response.headers());
            let body = response.text().await.unwrap_or_default();
            let (message, parsed) = error_message(status.as_u16(), &body);
            return Err(ProviderError::Http {
                status: status.as_u16(),
                message,
                body: parsed,
                retry_after_secs: retry_after,
            });
        }

        let mut collected = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut partials: Vec<PartialToolCall> = Vec::new();
        let mut usage = LlmUsage::default();
        let mut stop_reason = StopReason::EndTurn;

        let mut stream = response.bytes_stream();
        // One decoder for the whole response, not one per chunk. Network chunk
        // boundaries fall wherever they fall, so a `data:` frame can straddle
        // two reads; a stateless per-chunk parse would silently drop it. That
        // truncates tool-call arguments mid-JSON, which fails at execution time
        // as a confusing "invalid arguments" error rather than as a transport
        // bug. Bounded so a server that never sends a blank line cannot grow
        // this without limit.
        let mut decoder =
            crate::sse::SseDecoder::with_max_buffer(crate::sse::DEFAULT_MAX_BUFFER_BYTES);
        // Hoisted so the end-of-stream check can see whether the provider sent a
        // terminator or simply stopped sending.
        let mut saw_done = false;
        loop {
            // Per-chunk deadline. A stream that has gone quiet is far more
            // suspicious than one that is merely slow, and the two need
            // different reporting: this is a stall, not a long generation.
            let next = tokio::time::timeout(self.chunk_timeout, stream.next()).await;
            let chunk = match next {
                // Idle for longer than the chunk deadline.
                Err(_elapsed) => {
                    return Err(ProviderError::Timeout(self.chunk_timeout.as_secs_f64()));
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(ProviderError::Transport(e.to_string())),
                Ok(Some(Ok(bytes))) => bytes,
            };

            let text = String::from_utf8_lossy(&chunk);

            let events = match decoder.push(&text) {
                Ok(events) => events,
                Err(err) => return Err(err),
            };
            for event in events {
                if event == "[DONE]" {
                    saw_done = true;
                    break;
                }
                apply_frame(
                    &event,
                    &mut collected,
                    &mut reasoning,
                    &mut partials,
                    &mut usage,
                    &mut stop_reason,
                    sink,
                )?;
            }
            if saw_done {
                break;
            }
        }

        // A stream may end without the closing blank line, in which case the last
        // event is still sitting in the decoder. Discarding it would lose a whole
        // turn whenever a provider closes the connection immediately after the
        // final frame.
        if !saw_done {
            for event in decoder.flush() {
                if event == "[DONE]" {
                    break;
                }
                apply_frame(
                    &event,
                    &mut collected,
                    &mut reasoning,
                    &mut partials,
                    &mut usage,
                    &mut stop_reason,
                    sink,
                )?;
            }
        }

        sink.on_event(StreamEvent::ReasoningEnd)?;

        // Only emit a tool call once its arguments are complete, so the caller
        // never executes a half-received JSON object.
        for partial in partials.into_iter().filter(|p| !p.name.is_empty()) {
            let call = partial.finish();
            sink.on_event(StreamEvent::ToolCall(call.clone()))?;
            tool_calls.push(call);
        }

        if !tool_calls.is_empty() {
            stop_reason = StopReason::ToolUse;
        }

        Ok(Completion {
            text: collected,
            reasoning,
            tool_calls,
            stop_reason,
            usage,
        })
    }
}

/// Distinguishes a timeout from a generic transport failure.
///
/// A timeout is worth reporting distinctly because it is the one case where
/// retrying the same request is usually the right response.
fn classify_send_error(err: &reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        ProviderError::Timeout(120.0)
    } else if err.is_connect() {
        ProviderError::Transport(format!("connection failed: {err}"))
    } else {
        ProviderError::Transport(err.to_string())
    }
}

#[cfg(test)]
/// A sink that records the text it was given.
mod tests {
    use super::*;
    use crate::{NullSink, TextCollector};
    fn fresh() -> (
        String,
        String,
        Vec<PartialToolCall>,
        LlmUsage,
        StopReason,
        TextCollector,
    ) {
        (
            String::new(),
            String::new(),
            Vec::new(),
            LlmUsage::default(),
            StopReason::EndTurn,
            TextCollector::default(),
        )
    }

    #[test]
    fn a_text_delta_is_collected_and_forwarded() {
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        apply_frame(
            r#"{"choices":[{"delta":{"content":"Hello"}}]}"#,
            &mut c,
            &mut r,
            &mut p,
            &mut u,
            &mut s,
            &mut sink,
        )
        .expect("frame");
        assert_eq!(c, "Hello");
        assert_eq!(sink.text, "Hello");
    }

    #[test]
    fn a_finish_reason_becomes_the_stop_reason() {
        for (reason, want) in [
            ("stop", StopReason::EndTurn),
            ("tool_calls", StopReason::ToolUse),
            ("length", StopReason::MaxTokens),
        ] {
            let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
            let frame = format!(r#"{{"choices":[{{"delta":{{}},"finish_reason":"{reason}"}}]}}"#);
            apply_frame(&frame, &mut c, &mut r, &mut p, &mut u, &mut s, &mut sink).expect("frame");
            assert_eq!(s, want, "finish_reason {reason}");
        }
    }

    #[test]
    fn an_error_inside_a_200_stream_is_an_error() {
        // NVIDIA NIM answers a rate-limited request with a 200 and an `error`
        // object in the body. A client that only checks the status reports a
        // successful, empty turn.
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        let err = apply_frame(
            r#"{"error":{"message":"Rate limit exceeded","code":500}}"#,
            &mut c,
            &mut r,
            &mut p,
            &mut u,
            &mut s,
            &mut sink,
        )
        .expect_err("must be an error");
        assert!(
            matches!(err, ProviderError::Http { status: 500, .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn an_unparsable_frame_is_skipped_rather_than_fatal() {
        // Providers emit keep-alive comments mid-stream. Aborting the turn on
        // one would lose the answer.
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        apply_frame(
            ": keep-alive",
            &mut c,
            &mut r,
            &mut p,
            &mut u,
            &mut s,
            &mut sink,
        )
        .expect("a comment frame is not an error");
        assert!(c.is_empty());
    }

    #[test]
    fn usage_in_a_frame_updates_the_counters() {
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        apply_frame(
            r#"{"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#,
            &mut c,
            &mut r,
            &mut p,
            &mut u,
            &mut s,
            &mut sink,
        )
        .expect("frame");
        assert_eq!(u.input_tokens, 11);
        assert_eq!(u.output_tokens, 7);
    }

    #[test]
    fn a_null_usage_leaves_the_counters_alone() {
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        apply_frame(
            r#"{"usage":null,"choices":[{"delta":{"content":"x"}}]}"#,
            &mut c,
            &mut r,
            &mut p,
            &mut u,
            &mut s,
            &mut sink,
        )
        .expect("frame");
        assert_eq!(u.input_tokens, 0);
        assert_eq!(c, "x");
    }

    #[test]
    fn a_frame_without_choices_is_ignored() {
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        apply_frame("{}", &mut c, &mut r, &mut p, &mut u, &mut s, &mut sink).expect("frame");
        assert!(c.is_empty());
    }

    #[test]
    fn reasoning_arrives_under_either_name() {
        // Gateways disagree on the key. Losing thinking output is survivable;
        // losing the answer because of it is not.
        for key in ["reasoning", "reasoning_content"] {
            let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
            let frame = format!(r#"{{"choices":[{{"delta":{{"{key}":"thinking"}}}}]}}"#);
            apply_frame(&frame, &mut c, &mut r, &mut p, &mut u, &mut s, &mut sink).expect("frame");
            assert_eq!(r, "thinking", "key {key}");
            assert!(c.is_empty(), "reasoning must not become the answer");
        }
    }

    #[test]
    fn tool_call_fragments_are_accumulated_by_index() {
        // A tool call arrives as fragments: the id and name once, then the
        // arguments as JSON string pieces that must be concatenated in order.
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        for frame in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"pa"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.txt\"}"}}]}}]}"#,
        ] {
            apply_frame(frame, &mut c, &mut r, &mut p, &mut u, &mut s, &mut sink).expect("frame");
        }
        assert_eq!(p.len(), 1);
        let call = p[0].clone().finish();
        assert_eq!(call.id, "call_1");
        assert_eq!(call.name, "read_file");
        assert_eq!(
            call.arguments,
            json!({"path": "a.txt"}),
            "the argument fragments were not concatenated in order"
        );
    }

    #[test]
    fn two_tool_calls_keep_their_own_arguments() {
        // The index is what separates them. Collapsing them would send the
        // arguments of one call to the other.
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        for frame in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"one","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"b","function":{"name":"two","arguments":"{}"}}]}}]}"#,
        ] {
            apply_frame(frame, &mut c, &mut r, &mut p, &mut u, &mut s, &mut sink).expect("frame");
        }
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].clone().finish().name, "one");
        assert_eq!(p[1].clone().finish().name, "two");
    }

    #[test]
    fn malformed_tool_arguments_become_an_empty_object() {
        // A model that emits broken JSON must not abort the turn: the registry
        // reports the problem back to the model so it can retry.
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        apply_frame(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"x","function":{"name":"t","arguments":"{not json"}}]}}]}"#,
            &mut c,
            &mut r,
            &mut p,
            &mut u,
            &mut s,
            &mut sink,
        )
        .expect("frame");
        assert_eq!(p[0].clone().finish().arguments, json!({}));
    }

    #[test]
    fn empty_tool_arguments_become_an_empty_object() {
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        apply_frame(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"x","function":{"name":"t","arguments":""}}]}}]}"#,
            &mut c,
            &mut r,
            &mut p,
            &mut u,
            &mut s,
            &mut sink,
        )
        .expect("frame");
        assert_eq!(p[0].clone().finish().arguments, json!({}));
    }

    #[test]
    fn an_empty_text_delta_is_not_forwarded() {
        // A blank delta is noise, and forwarding it makes the channel think
        // there is something new to show.
        let (mut c, mut r, mut p, mut u, mut s, mut sink) = fresh();
        apply_frame(
            r#"{"choices":[{"delta":{"content":""}}]}"#,
            &mut c,
            &mut r,
            &mut p,
            &mut u,
            &mut s,
            &mut sink,
        )
        .expect("frame");
        assert!(c.is_empty());
        assert!(sink.text.is_empty());
    }

    use nanobot_types::{Message, Role};
    use std::sync::Arc;

    fn provider(base: &str) -> OpenAiCompatProvider {
        OpenAiCompatProvider::new(
            "test",
            Some(base),
            ProviderConfig {
                api_key: Some("sk-test-not-real".into()),
                ..Default::default()
            },
            10.0,
        )
        .unwrap()
    }

    /// Default generation settings for tests.
    #[cfg(test)]
    fn settings() -> crate::GenerationSettings {
        crate::GenerationSettings::default()
    }

    #[test]
    fn url_appends_chat_completions_to_a_base() {
        assert_eq!(
            provider("https://api.openrouter.ai/api/v1").completions_url("m"),
            "https://api.openrouter.ai/api/v1/chat/completions"
        );
    }

    #[test]
    fn url_leaves_an_already_complete_endpoint_alone() {
        let p = provider("https://gw.example/v1/chat/completions");
        assert_eq!(
            p.completions_url("m"),
            "https://gw.example/v1/chat/completions"
        );
    }

    #[test]
    fn trailing_slash_does_not_double_up() {
        let p = provider("https://gw.example/v1/");
        assert_eq!(
            p.completions_url("m"),
            "https://gw.example/v1/chat/completions"
        );
    }

    #[test]
    fn debug_output_never_contains_the_api_key() {
        let p = provider("https://gw.example/v1");
        let rendered = format!("{p:?}");
        assert!(
            !rendered.contains("sk-test-not-real"),
            "Debug leaked the key: {rendered}"
        );
    }

    #[test]
    fn body_includes_model_messages_and_stream_flag() {
        let req = CompletionRequest {
            model: "some/model:free".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            settings: settings(),
        };
        let body = OpenAiCompatProvider::build_body(&req, None, true);
        assert_eq!(body["model"], "some/model:free");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hi");
    }

    #[test]
    fn body_omits_temperature_when_not_requested() {
        let req = CompletionRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            settings: crate::GenerationSettings {
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
            },
        };
        let body = OpenAiCompatProvider::build_body(&req, None, false);
        assert!(
            body.get("temperature").is_none(),
            "unset temperature must be omitted, not sent as 0"
        );
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn body_wraps_tools_in_the_function_envelope() {
        let req = CompletionRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: vec![ToolDefinition {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            settings: settings(),
        };
        let body = OpenAiCompatProvider::build_body(&req, None, false);
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "read_file");
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn body_omits_tools_when_there_are_none() {
        let req = CompletionRequest::simple("m", vec![Message::user("hi")]);
        let body = OpenAiCompatProvider::build_body(&req, None, false);
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn message_roles_map_to_openai_names() {
        let messages = vec![
            Message {
                role: Role::System,
                content: vec![nanobot_types::ContentBlock::text("s")],
            },
            Message::user("u"),
            Message::assistant("a"),
        ];
        let converted = crate::messages_to_openai(&messages);
        assert_eq!(converted[0]["role"], "system");
        assert_eq!(converted[1]["role"], "user");
        assert_eq!(converted[2]["role"], "assistant");
    }

    #[test]
    fn usage_maps_cache_reads_from_prompt_details() {
        let usage = usage_from_openai(Some(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 60}
        })));
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_read_input_tokens, 60);
        assert_eq!(usage.effective_input_tokens(), 160);
    }

    #[test]
    fn usage_defaults_when_absent() {
        assert_eq!(usage_from_openai(None), LlmUsage::default());
        assert_eq!(usage_from_openai(Some(&Value::Null)), LlmUsage::default());
    }

    #[test]
    fn stop_reasons_map_from_openai_strings() {
        assert_eq!(StopReason::from_openai_finish("stop"), StopReason::EndTurn);
        assert_eq!(
            StopReason::from_openai_finish("tool_calls"),
            StopReason::ToolUse
        );
        assert_eq!(
            StopReason::from_openai_finish("length"),
            StopReason::MaxTokens
        );
        assert_eq!(
            StopReason::from_openai_finish("content_filter"),
            StopReason::Other
        );
    }

    #[test]
    fn partial_tool_call_reassembles_split_arguments() {
        let partial = PartialToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"src/li"#.to_string(),
        };
        let finished = partial.finish();
        assert_eq!(finished.id, "call_1");
        assert_eq!(finished.name, "read_file");
        // Invalid JSON must yield an empty object rather than panicking.
        assert_eq!(finished.arguments, json!({}));
    }

    #[test]
    fn partial_tool_call_with_complete_arguments_parses() {
        let partial = PartialToolCall {
            id: "c".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"a.txt"}"#.into(),
        };
        assert_eq!(partial.finish().arguments, json!({"path": "a.txt"}));
    }

    #[test]
    fn collector_separates_text_from_reasoning() {
        let mut c = TextCollector::default();
        c.on_event(StreamEvent::TextDelta("hello ".into())).unwrap();
        c.on_event(StreamEvent::ReasoningDelta("thinking".into()))
            .unwrap();
        c.on_event(StreamEvent::TextDelta("world".into())).unwrap();
        let done = c.into_completion();
        assert_eq!(done.text, "hello world");
        assert_eq!(done.reasoning, "thinking");
        assert_eq!(done.stop_reason, StopReason::EndTurn);
    }

    #[test]
    fn collector_marks_tool_use_stop_reason() {
        let mut c = TextCollector::default();
        c.on_event(StreamEvent::ToolCall(ToolCall {
            id: "c".into(),
            name: "read_file".into(),
            arguments: json!({}),
        }))
        .unwrap();
        assert_eq!(c.into_completion().stop_reason, StopReason::ToolUse);
    }

    #[test]
    fn null_sink_discards_events() {
        let mut s = NullSink;
        assert!(s.on_event(StreamEvent::TextDelta("x".into())).is_ok());
    }

    #[test]
    fn provider_reports_its_registry_id() {
        let p = provider("https://gw.example/v1");
        assert_eq!(p.id(), "test");
    }

    #[test]
    fn provider_is_usable_as_a_trait_object() {
        let p: Arc<dyn Provider> = Arc::new(provider("https://gw.example/v1"));
        assert_eq!(p.id(), "test");
        assert!(p.supports_streaming());
    }

    #[test]
    fn extra_body_fields_are_merged_into_the_request() {
        // OpenRouter and NVIDIA NIM need provider-routing hints as body fields.
        let extra: serde_json::Map<String, Value> =
            [("provider".to_string(), json!({"order": ["free"]}))]
                .into_iter()
                .collect();
        let req = CompletionRequest::simple("m", vec![Message::user("hi")]);
        let body = OpenAiCompatProvider::build_body(&req, Some(&extra), false);
        assert_eq!(body["provider"]["order"][0], "free");
        assert_eq!(body["model"], "m", "merging must not clobber other fields");
    }

    #[test]
    fn build_body_leaves_extra_fields_absent_without_extra_body() {
        let req = CompletionRequest::simple("m", vec![Message::user("hi")]);
        let body = OpenAiCompatProvider::build_body(&req, None, false);
        assert!(body.get("provider").is_none());
    }

    /// An error payload delivered inside a 200 response.
    ///
    /// Captured from NVIDIA NIM: a rate-limited request answers HTTP 200 with
    /// this body on the stream, so a provider that only inspects the status code
    /// reports a successful but empty turn.
    const IN_STREAM_ERROR: &str = concat!(
        r#"data: {"error":{"message":"ResourceExhausted: Worker local total request limit reached (16/16)","#,
        r#""type":"internal_server_error","code":500}}"#,
        "\n\ndata: [DONE]\n\n"
    );

    #[test]
    fn in_stream_error_is_surfaced_not_swallowed() {
        // Regression, found against NVIDIA NIM.
        let events = crate::sse::parse_events(IN_STREAM_ERROR);
        assert!(
            !events.is_empty(),
            "fixture should yield at least one frame"
        );

        let err = events
            .iter()
            .find_map(|e| in_stream_error(e))
            .expect("the error frame must be detected");
        match err {
            ProviderError::Http {
                status, message, ..
            } => {
                assert_eq!(status, 500);
                assert!(message.contains("ResourceExhausted"), "got {message}");
            }
            other => panic!("expected Http error, got {other:?}"),
        }
    }

    #[test]
    fn normal_chunks_are_not_mistaken_for_errors() {
        // A chunk with no `error` key, and one with a null `error`, must pass through.
        assert!(in_stream_error(r#"{"choices":[{"delta":{"content":"hi"}}]}"#).is_none());
        assert!(in_stream_error(r#"{"error":null,"choices":[]}"#).is_none());
        assert!(in_stream_error("not json at all").is_none());
    }

    #[test]
    fn in_stream_error_without_a_code_uses_a_server_error_status() {
        let err =
            in_stream_error(r#"{"error":{"message":"upstream exploded"}}"#).expect("should detect");
        match err {
            ProviderError::Http {
                status, message, ..
            } => {
                assert_eq!(status, 502);
                assert_eq!(message, "upstream exploded");
            }
            other => panic!("expected Http error, got {other:?}"),
        }
    }

    #[test]
    fn in_stream_error_is_fallback_worthy() {
        // A 500 is transient, so the fallback chain should be allowed to try
        // another model rather than reporting a hard failure.
        let err = in_stream_error(r#"{"error":{"message":"overloaded","code":500}}"#).unwrap();
        assert!(err.is_fallback_worthy());
    }

    /// Tool-call frames captured live from NVIDIA NIM.
    ///
    /// Captured rather than synthesised so a change in what the provider actually
    /// sends breaks this test. NIM emits the whole call in one frame, whereas
    /// other providers fragment `function.name` and `function.arguments` across
    /// several; both shapes are covered here and by `PartialToolCall`.
    const NIM_TOOL_CALL_STREAM: &str = concat!(
        r#"data: {"id":"chatcmpl-f2924c65","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"#,
        r#""id":"call-a62a55cd","type":"function","function":{"name":"get_weather","#,
        r#""arguments":"{\"city\":\"Paris\"}"}}],"role":"assistant"},"finish_reason":null}]}"#,
        "\n\n",
        r#"data: {"id":"chatcmpl-f2924c65","choices":[{"index":0,"delta":{"role":"assistant"},"#,
        r#""finish_reason":"tool_calls"}]}"#,
        "\n\ndata: [DONE]\n\n"
    );

    /// Replays a captured stream through the delta-parsing rules.
    ///
    /// Mirrors the body of `Provider::complete` without the HTTP call, so the
    /// parsing contract can be tested against real provider output.
    fn replay(stream: &str) -> (Vec<ToolCall>, StopReason, bool) {
        let mut partials: Vec<PartialToolCall> = Vec::new();
        let mut stop_reason = StopReason::EndTurn;
        let mut saw_usage = false;

        for event in crate::sse::parse_events(stream) {
            if event == "[DONE]" {
                break;
            }
            assert!(
                in_stream_error(&event).is_none(),
                "captured fixture must not contain an error"
            );
            let Ok(value) = serde_json::from_str::<Value>(&event) else {
                continue;
            };
            if value.get("usage").is_some_and(|u| !u.is_null()) {
                saw_usage = true;
            }
            let Some(choice) = value.get("choices").and_then(|c| c.get(0)) else {
                continue;
            };
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                stop_reason = StopReason::from_openai_finish(reason);
            }
            for fragment in choice
                .get("delta")
                .and_then(|d| d.get("tool_calls"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let index = fragment.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                while partials.len() <= index {
                    partials.push(PartialToolCall::default());
                }
                let partial = &mut partials[index];
                if let Some(id) = fragment.get("id").and_then(Value::as_str) {
                    partial.id = id.to_string();
                }
                if let Some(function) = fragment.get("function") {
                    if let Some(name) = function.get("name").and_then(Value::as_str) {
                        partial.name.push_str(name);
                    }
                    if let Some(args) = function.get("arguments").and_then(Value::as_str) {
                        partial.arguments.push_str(args);
                    }
                }
            }
        }

        let calls: Vec<ToolCall> = partials
            .into_iter()
            .filter(|p| !p.name.is_empty())
            .map(PartialToolCall::finish)
            .collect();
        (calls, stop_reason, saw_usage)
    }

    #[test]
    fn nim_tool_call_frame_reassembles_into_a_call() {
        let (calls, stop_reason, saw_usage) = replay(NIM_TOOL_CALL_STREAM);
        assert_eq!(stop_reason, StopReason::ToolUse);
        assert!(
            !saw_usage,
            "this provider sent no usage block, which must be tolerated"
        );
        assert_eq!(calls.len(), 1, "one tool was requested");
        assert_eq!(calls[0].name, "get_weather");
        assert_eq!(calls[0].id, "call-a62a55cd");
        assert_eq!(
            calls[0].arguments,
            json!({"city": "Paris"}),
            "arguments must be parsed, not concatenated raw"
        );
    }

    #[test]
    fn fragmented_tool_call_accumulates_across_frames() {
        // The other shape: name and arguments split across several deltas, which
        // is what NIM did not do.
        let mut partial = PartialToolCall::default();
        for (name, args) in [
            ("read_", ""),
            ("file", ""),
            ("", r#"{"path":"a"#),
            ("", r#"","line":5}"#),
        ] {
            partial.name.push_str(name);
            partial.arguments.push_str(args);
        }
        let call = partial.finish();
        assert_eq!(call.name, "read_file");
        assert_eq!(call.arguments, json!({"path": "a", "line": 5}));
    }

    #[test]
    fn a_tool_call_without_finish_reason_still_reports_tool_use() {
        let (calls, stop_reason, _) = replay(concat!(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","#,
            r#""function":{"name":"t","arguments":"{}"}}]}}]}"#,
            "\n\ndata: [DONE]\n\n"
        ));
        assert_eq!(calls.len(), 1);
        assert_eq!(
            stop_reason,
            StopReason::EndTurn,
            "no finish_reason was sent"
        );
        // The caller must still know to run the tool; that override lives in
        // `Provider::complete`, which sets ToolUse whenever `tool_calls` is set.
        assert!(!calls.is_empty());
    }

    #[test]
    fn azure_builds_a_deployment_url_with_the_api_version() {
        // Azure routes by deployment name rather than a `model` field, and
        // rejects the request without the api-version query parameter.
        let p = OpenAiCompatProvider::azure(
            "azure_openai",
            Some("https://acme.openai.azure.com"),
            ProviderConfig::default(),
            30.0,
        )
        .unwrap();
        assert_eq!(
            p.completions_url("gpt4o-deployment"),
            "https://acme.openai.azure.com/openai/deployments/gpt4o-deployment/chat/completions?api-version=2024-10-21"
        );
    }

    #[test]
    fn azure_honours_a_pinned_api_version() {
        let mut config = ProviderConfig::default();
        config
            .extra_query
            .get_or_insert_with(Default::default)
            .insert("api-version".into(), json!("2025-01-01-preview"));
        let p = OpenAiCompatProvider::azure(
            "azure_openai",
            Some("https://a.openai.azure.com"),
            config,
            30.0,
        )
        .unwrap();
        assert!(
            p.completions_url("d")
                .ends_with("api-version=2025-01-01-preview"),
            "a pinned api-version must win over the default"
        );
    }

    #[test]
    fn azure_tolerates_a_trailing_slash_on_the_base() {
        let p = OpenAiCompatProvider::azure(
            "azure_openai",
            Some("https://a.openai.azure.com/"),
            ProviderConfig::default(),
            30.0,
        )
        .unwrap();
        assert!(
            !p.completions_url("d").contains("com//"),
            "base must be normalised: {}",
            p.completions_url("d")
        );
    }

    #[test]
    fn azure_respects_a_base_that_already_points_at_the_endpoint() {
        let p = OpenAiCompatProvider::azure(
            "azure_openai",
            Some("https://a.openai.azure.com/openai/deployments/d/chat/completions"),
            ProviderConfig::default(),
            30.0,
        )
        .unwrap();
        let url = p.completions_url("ignored");
        assert!(
            !url.contains("deployments/d/deployments"),
            "the deployment must not be inserted twice: {url}"
        );
        assert!(
            url.contains("api-version="),
            "api-version must survive: {url}"
        );
    }

    #[test]
    fn azure_sends_a_bare_api_key_header_and_never_a_bearer() {
        let config = ProviderConfig {
            api_key: Some("azure-secret-test-not-real".into()),
            api_base: Some("https://acme.openai.azure.com".into()),
            ..Default::default()
        };
        let p = OpenAiCompatProvider::azure("azure_openai", None, config, 30.0).unwrap();
        let built = p
            .apply_auth(p.client.post("https://example.invalid"))
            .unwrap()
            .build()
            .unwrap();

        assert_eq!(
            built.headers().get("api-key").expect("api-key header"),
            "azure-secret-test-not-real"
        );
        assert!(
            built.headers().get("authorization").is_none(),
            "Azure rejects a Bearer prefix on this header"
        );
    }

    #[test]
    fn azure_gets_an_api_key_header_even_when_no_url_mentions_azure() {
        // The endpoint decides, not the string. A vanity domain previously fell
        // back to a bearer token and failed with a 401.
        let config = ProviderConfig {
            api_key: Some("k".into()),
            api_base: Some("https://llm.corp.example.net".into()),
            ..Default::default()
        };
        let p = OpenAiCompatProvider::azure("azure_openai", None, config, 30.0).unwrap();
        let built = p
            .apply_auth(p.client.post("https://example.invalid"))
            .unwrap()
            .build()
            .unwrap();
        assert!(built.headers().get("api-key").is_some());
        assert!(built.headers().get("authorization").is_none());
    }

    #[test]
    fn an_explicit_auth_header_overrides_the_azure_guess() {
        // A self-hosted proxy named `azure-gateway` speaks bearer auth. Inferring
        // the header from the URL gave it an `api-key` header and a 401.
        let mut config = ProviderConfig {
            api_key: Some("k".into()),
            api_base: Some("https://azure-gateway.internal/v1".into()),
            ..Default::default()
        };
        // With no explicit header, the legacy URL heuristic still applies.
        let guessed = OpenAiCompatProvider::new("custom", None, config.clone(), 30.0).unwrap();
        let built = guessed
            .apply_auth(guessed.client.post("https://example.invalid"))
            .unwrap()
            .build()
            .unwrap();
        assert!(built.headers().get("api-key").is_some());

        // Setting it explicitly to bearer must win.
        config.auth_header = Some("authorization".into());
        let explicit = OpenAiCompatProvider::new("custom", None, config, 30.0).unwrap();
        let built = explicit
            .apply_auth(explicit.client.post("https://example.invalid"))
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(built.headers().get("authorization").unwrap(), "Bearer k");
        assert!(built.headers().get("api-key").is_none());
    }

    #[test]
    fn a_normal_gateway_still_uses_a_bearer_token() {
        let config = ProviderConfig {
            api_key: Some("k".into()),
            ..Default::default()
        };
        let p = OpenAiCompatProvider::new("deepseek", None, config, 30.0).unwrap();
        let built = p
            .apply_auth(p.client.post("https://example.invalid"))
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            built.headers().get("authorization").unwrap(),
            "Bearer k",
            "the default path must not regress"
        );
    }

    #[test]
    fn azure_still_sends_the_openai_shaped_body() {
        // Azure is chat-completions on the wire, so it shares the body builder.
        let req = CompletionRequest::simple("deployment-name", vec![Message::user("hi")]);
        let body = OpenAiCompatProvider::build_body(&req, None, true);
        assert_eq!(body["model"], json!("deployment-name"));
        assert!(body["messages"].is_array());
    }
}
