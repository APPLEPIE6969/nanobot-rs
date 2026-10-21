//! AWS Bedrock, via the Converse API.
//!
//! Bedrock is the odd one out: it is not OpenAI-compatible, and it is the only
//! provider that authenticates with SigV4 rather than a bearer token.
//!
//! ## Streaming is deliberately not implemented
//!
//! `ConverseStream` does not return Server-Sent Events. It returns the AWS event
//! stream binary format: a sequence of framed messages, each with a 12-byte
//! prelude carrying the total length and header count, type headers, the payload,
//! and two CRCs. [`Provider::supports_streaming`] therefore reports `false` and
//! this adapter issues the buffered `Converse` call instead.
//!
//! That is a real limitation, not a subtlety: a chat channel will show the reply
//! all at once rather than token by token. The parsing belongs in Phase D, where
//! the first channel that needs it exists to test it against.
//!
//! ## Credentials
//!
//! Read from the environment, in the standard order: `AWS_ACCESS_KEY_ID` /
//! `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN`, with the region from
//! `AWS_REGION` or `AWS_DEFAULT_REGION`. The shared credentials *file* is not
//! parsed; a gateway on a machine with an instance profile would need that, and
//! it is noted as a gap rather than half-implemented.

use async_trait::async_trait;
use futures::StreamExt;
use nanobot_config::BedrockProviderConfig;
use std::collections::BTreeMap;

use nanobot_types::{ContentBlock, LlmUsage, Message, ProviderError, Role};
use serde_json::{Value, json};

use crate::http::{build_client, error_message};
use crate::sigv4::{self, Credentials};
use crate::{
    Completion, CompletionRequest, EventSink, Provider, StopReason, StreamEvent, ToolCall,
    ToolDefinition,
};

/// Bedrock's regional endpoint host template.
fn endpoint_host(region: &str) -> String {
    format!("bedrock-runtime.{region}.amazonaws.com")
}

/// AWS credentials and region, resolved from the environment.
#[derive(Debug, Clone)]
pub struct BedrockAuth {
    pub credentials: Credentials,
    pub region: String,
}

impl BedrockAuth {
    /// Resolves credentials from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Unconfigured`] naming the variable that is
    /// missing, rather than sending an unsigned request and reporting an opaque
    /// 403.
    pub fn from_env() -> Result<Self, ProviderError> {
        // The environment is read here and passed in, so the rules below can be
        // tested without touching the process environment -- which is `unsafe` in
        // Rust 2024 and racy under a parallel test runner.
        let read = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Self::from_values(
            read("AWS_ACCESS_KEY_ID"),
            read("AWS_SECRET_ACCESS_KEY"),
            read("AWS_REGION").or_else(|| read("AWS_DEFAULT_REGION")),
            read("AWS_SESSION_TOKEN"),
        )
    }

    /// Builds the credentials from already-read values.
    ///
    /// Split from [`BedrockAuth::from_env`] so the rules can be tested without
    /// mutating the process environment.
    fn from_values(
        access_key_id: Option<String>,
        secret_access_key: Option<String>,
        region: Option<String>,
        session_token: Option<String>,
    ) -> Result<Self, ProviderError> {
        let access_key_id = access_key_id
            .ok_or_else(|| ProviderError::Unconfigured("AWS_ACCESS_KEY_ID is not set".into()))?;
        let secret_access_key = secret_access_key.ok_or_else(|| {
            ProviderError::Unconfigured("AWS_SECRET_ACCESS_KEY is not set".into())
        })?;
        let region = region.ok_or_else(|| {
            ProviderError::Unconfigured("neither AWS_REGION nor AWS_DEFAULT_REGION is set".into())
        })?;

        Ok(Self {
            credentials: Credentials {
                access_key_id,
                secret_access_key,
                session_token,
            },
            region,
        })
    }
}

/// The content type `ConverseStream` answers with.
const STREAM_CONTENT_TYPE: &str = "application/vnd.amazon.eventstream";

/// An AWS Bedrock provider speaking the Converse API.
#[derive(Debug)]
pub struct BedrockProvider {
    id: String,
    /// Deployment or inference-profile id. This is what "model" means here.
    model_id: String,
    region: String,
    auth: Credentials,
    client: reqwest::Client,
    /// Deadline for the gap between two event-stream chunks.
    chunk_timeout: std::time::Duration,
    /// Overrides the regional endpoint.
    ///
    /// `providers.bedrock.apiBase` is a documented config key that every other
    /// provider honours, and it was silently ignored here. It is what makes a
    /// VPC endpoint or a local Bedrock-compatible mock reachable, and a config
    /// key that parses but does nothing is worse than one that is absent.
    api_base: Option<String>,
}

impl BedrockProvider {
    /// Builds a provider from resolved configuration.
    ///
    /// `model_id` overrides the id from the request, which is what a Bedrock
    /// deployment is: the endpoint is addressed by deployment, and the model
    /// field in the request carries an inference-profile id instead.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Transport`] when the HTTP client cannot be built.
    pub fn new(
        id: impl Into<String>,
        config: &BedrockProviderConfig,
        model_id: Option<&str>,
        timeout: f64,
    ) -> Result<Self, ProviderError> {
        Self::with_auth(id, config, model_id, timeout, BedrockAuth::from_env()?)
    }

    /// Builds a provider from already-resolved credentials.
    ///
    /// Split from [`BedrockProvider::new`] so the configuration rules can be
    /// tested without an AWS account or a populated environment.
    fn with_auth(
        id: impl Into<String>,
        config: &BedrockProviderConfig,
        model_id: Option<&str>,
        timeout: f64,
        auth: BedrockAuth,
    ) -> Result<Self, ProviderError> {
        Ok(Self {
            id: id.into(),
            model_id: model_id.unwrap_or_default().to_string(),
            region: config
                .region
                .clone()
                .filter(|r| !r.trim().is_empty())
                .unwrap_or(auth.region),
            auth: auth.credentials,
            client: build_client(timeout)?,
            chunk_timeout: crate::http::DEFAULT_CHUNK_TIMEOUT,
            api_base: config
                .base
                .api_base
                .clone()
                .filter(|base| !base.trim().is_empty())
                .map(|base| base.trim_end_matches('/').to_string()),
        })
    }

    fn host(&self) -> String {
        endpoint_host(&self.region)
    }

    /// The URL a Converse path is addressed at.
    ///
    /// The regional endpoint unless `apiBase` overrides it. The override is
    /// honoured for the host *and* the scheme, so a local mock over plain HTTP
    /// is reachable -- which is also the only way these paths can be tested
    /// without an AWS account.
    fn url(&self, path: &str) -> String {
        match &self.api_base {
            Some(base) => format!("{base}{path}"),
            None => format!("https://{}{path}", self.host()),
        }
    }

    /// The Converse path for a model.
    fn path(&self, model_id: &str) -> String {
        format!("/model/{model_id}/converse")
    }

    /// The ConverseStream path for a model.
    fn stream_path(&self, model_id: &str) -> String {
        format!("/model/{model_id}/converse-stream")
    }

    /// Builds the request body.
    ///
    /// The system prompt is a top-level field, as in the Anthropic API, and tool
    /// results are user turns carrying a `toolResult` block rather than their own
    /// role.
    pub fn build_body(req: &CompletionRequest) -> Value {
        let system = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(Message::text)
            .collect::<Vec<_>>()
            .join("\n\n");

        let mut body = json!({
            // Included here rather than added at send time so the contract test
            // can assert the whole body. In the normal case this is the same
            // value the endpoint uses: a Bedrock "model" is the deployment id.
            "modelId": req.model,
            "messages": messages_to_converse(&req.messages),
            // `inferenceConfig` nests the token cap under this key.
            "inferenceConfig": { "maxTokens": req.settings.max_tokens.unwrap_or(8192) },
        });

        if !system.is_empty() {
            body["system"] = json!([{ "text": system }]);
        }
        if let Some(temperature) = req.settings.temperature {
            body["inferenceConfig"]["temperature"] = json!(temperature);
        }
        if !req.tools.is_empty() {
            // `toolChoice` lives inside `toolConfig` here, not beside it, and
            // takes the Converse object form rather than a bare string.
            body["toolConfig"] = json!({
                "tools": req.tools.iter().map(tool_to_converse).collect::<Vec<_>>(),
                "toolChoice": { "auto": {} }
            });
        }
        body
    }

    /// Signs and sends one Converse request to `path`.
    ///
    /// Signing is shared between the buffered and streaming routes; the only
    /// differences are the path signed and how the body is read back.
    async fn send_signed(
        &self,
        path: &str,
        payload: Vec<u8>,
    ) -> Result<reqwest::Response, ProviderError> {
        let host = self.host();
        let signed = sigv4::sign(
            "POST",
            &host,
            path,
            &payload,
            &self.region,
            chrono::Utc::now(),
            &self.auth,
        );

        let url = self.url(path);
        let mut request = self
            .client
            .post(url.as_str())
            .header("content-type", "application/json")
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &signed.content_sha256)
            .header("authorization", &signed.authorization)
            .body(payload);
        if let Some(token) = &signed.security_token {
            request = request.header("x-amz-security-token", token);
        }
        if let Some(extra) = self.config_extra_headers() {
            request = request.headers(extra);
        }

        request.send().await.map_err(|e| {
            if e.is_timeout() {
                ProviderError::Timeout(0.0)
            } else {
                ProviderError::Transport(e.to_string())
            }
        })
    }

    /// Streams `ConverseStream` and folds the event stream into a completion.
    ///
    /// The response is the AWS event-stream binary format rather than SSE, so it
    /// goes through [`crate::eventstream::EventStreamDecoder`] rather than the
    /// shared SSE decoder. Both are persistent and bounded for the same reason:
    /// a frame may straddle any read boundary.
    async fn converse_stream(
        &self,
        model_id: &str,
        req: &CompletionRequest,
        sink: &mut dyn EventSink,
    ) -> Result<Completion, ProviderError> {
        let mut body = Self::build_body(req);
        body["modelId"] = json!(model_id);
        let payload = serde_json::to_vec(&body).map_err(|e| {
            ProviderError::Unconfigured(format!("could not serialise the request: {e}"))
        })?;

        let path = self.stream_path(model_id);
        let response = self.send_signed(&path, payload).await?;
        let status = response.status();

        // A non-success here is a normal JSON error body, not an event stream.
        if !status.is_success() || !self.is_event_stream(response.headers()) {
            let text = response.text().await.unwrap_or_default();
            Self::check_status(status, &text)?;
            return Err(ProviderError::Transport(format!(
                "expected an event stream from {path}, got: {}",
                text.chars().take(120).collect::<String>()
            )));
        }

        let mut state = TurnState::default();
        let mut decoder = crate::eventstream::EventStreamDecoder::new();
        let mut stream = response.bytes_stream();

        loop {
            // Same three-layer timeout reasoning as the SSE adapters: a stream
            // that has gone quiet is a stall, not a slow generation.
            let next = tokio::time::timeout(self.chunk_timeout, stream.next()).await;
            let chunk = match next {
                Err(_elapsed) => {
                    return Err(ProviderError::Timeout(self.chunk_timeout.as_secs_f64()));
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(ProviderError::Transport(e.to_string())),
                Ok(Some(Ok(bytes))) => bytes,
            };

            for frame in decoder.push(&chunk) {
                match frame {
                    Ok(frame) => state.apply(&frame, sink)?,
                    // One bad frame does not end the turn: dropping the remainder
                    // looks exactly like the model finishing early.
                    Err(err) => tracing::warn!(%err, "skipping an unreadable Bedrock frame"),
                }
            }
        }

        state.finish(sink)
    }

    /// True when the response announces the event-stream content type.
    fn is_event_stream(&self, headers: &reqwest::header::HeaderMap) -> bool {
        headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with(STREAM_CONTENT_TYPE))
    }

    /// Turns a non-success status into an error carrying the body.
    fn check_status(status: reqwest::StatusCode, text: &str) -> Result<(), ProviderError> {
        if status.is_success() {
            return Ok(());
        }
        let (message, body) = error_message(status.as_u16(), text);
        Err(ProviderError::Http {
            retry_after_secs: None,
            status: status.as_u16(),
            message,
            body,
        })
    }

    /// Runs the buffered `Converse` call and folds the JSON reply.
    async fn converse(
        &self,
        model_id: &str,
        req: &CompletionRequest,
        sink: &mut dyn EventSink,
    ) -> Result<Completion, ProviderError> {
        let body = Self::build_body(req);
        let mut body = body;
        body["modelId"] = json!(model_id);

        let payload = serde_json::to_vec(&body).map_err(|e| {
            ProviderError::Unconfigured(format!("could not serialise the request: {e}"))
        })?;

        let host = self.host();
        let path = self.path(model_id);
        let signed = sigv4::sign(
            "POST",
            &host,
            &path,
            &payload,
            &self.region,
            chrono::Utc::now(),
            &self.auth,
        );

        let url = self.url(&path);
        let mut request = self
            .client
            .post(url.as_str())
            .header("content-type", "application/json")
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &signed.content_sha256)
            .header("authorization", &signed.authorization)
            .body(payload);
        if let Some(token) = &signed.security_token {
            request = request.header("x-amz-security-token", token);
        }
        if let Some(extra) = self.config_extra_headers() {
            request = request.headers(extra);
        }

        let response = request.send().await.map_err(|e| {
            if e.is_timeout() {
                ProviderError::Timeout(0.0)
            } else {
                ProviderError::Transport(e.to_string())
            }
        })?;

        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        Self::check_status(status, &text)?;

        let value: Value = serde_json::from_str(&text).map_err(|e| {
            ProviderError::Transport(format!("Bedrock returned a body that is not JSON: {e}"))
        })?;

        // Buffered, so the whole reply is emitted as one delta rather than
        // pretended to be a stream.
        fold_response(&value, sink)
    }

    /// `None`; kept as a hook for a future proxy setting.
    fn config_extra_headers(&self) -> Option<reqwest::header::HeaderMap> {
        None
    }
}

#[async_trait]
impl Provider for BedrockProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    async fn complete(
        &self,
        req: &CompletionRequest,
        sink: &mut dyn EventSink,
    ) -> Result<Completion, ProviderError> {
        // A deployment configured on the provider wins; otherwise the model's own
        // id is the deployment, which is the common single-deployment setup.
        let model_id = if self.model_id.is_empty() {
            req.model.clone()
        } else {
            self.model_id.clone()
        };
        if model_id.trim().is_empty() {
            return Err(ProviderError::Unconfigured(
                "no Bedrock model id: set agents.defaults.model to a deployment id".into(),
            ));
        }
        // Streaming is the default: a channel renders a reply token by token,
        // and the buffered path would hold the whole answer back.
        //
        // A deployment that predates ConverseStream answers 404 on the stream
        // path. That one status falls back to the buffered call, because it means
        // the feature is absent rather than that the request was rejected -- a
        // 403 from a bad signature must not be retried into looking like a
        // different failure.
        match self.converse_stream(&model_id, req, sink).await {
            Err(ProviderError::Http {
                retry_after_secs: None,
                status: 404,
                ..
            }) => {
                tracing::debug!(
                    model = %model_id,
                    "deployment does not expose ConverseStream; using the buffered call"
                );
                self.converse(&model_id, req, sink).await
            }
            other => other,
        }
    }
}

/// Folds a buffered Converse response into a [`Completion`].
fn fold_response(value: &Value, sink: &mut dyn EventSink) -> Result<Completion, ProviderError> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut stop_reason = StopReason::EndTurn;

    if let Some(message) = value.get("output") {
        if let Some(message) = message.get("message") {
            if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                                text.push_str(chunk);
                                sink.on_event(StreamEvent::TextDelta(chunk.to_string()))?;
                            }
                        }
                        Some("reasoningContent") => {
                            let block_reasoning = block
                                .pointer("/reasoningContent/reasoningText/text")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !block_reasoning.is_empty() {
                                reasoning.push_str(block_reasoning);
                                sink.on_event(StreamEvent::ReasoningDelta(
                                    block_reasoning.to_string(),
                                ))?;
                            }
                        }
                        Some("toolUse") => {
                            if let Some(call) = block_to_tool_call(block) {
                                sink.on_event(StreamEvent::ToolCall(call.clone()))?;
                                tool_calls.push(call);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    if let Some(reason) = value.get("stopReason").and_then(Value::as_str) {
        stop_reason = match reason {
            "tool_use" => StopReason::ToolUse,
            "max_tokens" => StopReason::MaxTokens,
            "end_turn" | "stop_sequence" => StopReason::EndTurn,
            _ => StopReason::Other,
        };
    }
    if !tool_calls.is_empty() {
        stop_reason = StopReason::ToolUse;
    }

    let usage = value
        .get("usage")
        .map(|u| LlmUsage {
            input_tokens: u.get("inputTokens").and_then(Value::as_u64).unwrap_or(0),
            output_tokens: u.get("outputTokens").and_then(Value::as_u64).unwrap_or(0),
            cache_read_input_tokens: u
                .get("cacheReadInputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cache_creation_input_tokens: u
                .get("cacheWriteInputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        })
        .unwrap_or_default();
    sink.on_event(StreamEvent::Usage(usage))?;

    sink.on_event(StreamEvent::ReasoningEnd)?;

    Ok(Completion {
        text,
        reasoning,
        tool_calls,
        stop_reason,
        usage,
    })
}

fn block_to_tool_call(block: &Value) -> Option<ToolCall> {
    let id = block.get("toolUseId").and_then(Value::as_str)?;
    let name = block.get("name").and_then(Value::as_str)?;
    let input = block.get("input").cloned().unwrap_or(json!({}));
    Some(ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: input,
    })
}

/// Converts messages into the Converse shape.
///
/// Bedrock is strict about alternation: the first message must be a user turn,
/// and two same-role turns in a row are rejected. Adjacent blocks from the same
/// role are merged here rather than sent and refused.
pub(crate) fn messages_to_converse(messages: &[Message]) -> Vec<Value> {
    let mut turns: Vec<Value> = Vec::new();

    for message in messages {
        if message.role == Role::System {
            continue;
        }
        let role = match message.role {
            Role::Assistant => "assistant",
            _ => "user",
        };

        let mut content: Vec<Value> = Vec::new();
        for block in &message.content {
            match block {
                ContentBlock::Text { text } => {
                    content.push(json!({ "text": text }));
                }
                ContentBlock::Image {
                    media_type, data, ..
                } => {
                    if let Some(bytes) = data {
                        content.push(json!({
                            "image": {
                                "format": media_type.split('/').nth(1).unwrap_or("png"),
                                "source": { "bytes": bytes },
                            }
                        }));
                    }
                }
                ContentBlock::ToolUse { id, name, input } => {
                    content.push(
                        json!({ "toolUse": { "toolUseId": id, "name": name, "input": input } }),
                    );
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content: result,
                    is_error,
                } => {
                    // `status` is always sent here, unlike the Messages API's
                    // `is_error`, which upstream omits when false.
                    content.push(json!({
                        "toolResult": {
                            "toolUseId": tool_use_id,
                            "content": [{"text": result}],
                            "status": if *is_error { "error" } else { "success" }
                        }
                    }));
                }
                ContentBlock::Thinking { .. } => {}
            }
        }

        if content.is_empty() {
            continue;
        }
        match turns.last_mut() {
            Some(last) if last.get("role").and_then(Value::as_str) == Some(role) => {
                if let Some(Value::Array(existing)) = last.get_mut("content") {
                    existing.extend(content);
                }
            }
            _ => turns.push(json!({ "role": role, "content": content })),
        }
    }

    // Bedrock requires the transcript to open with a user turn. The agent loop
    // always sends the prompt first, so a malformed transcript should reach AWS
    // and be rejected there. Dropping turns here would silently delete
    // conversation content, which is worse than a clear error.
    turns
}

fn tool_to_converse(tool: &ToolDefinition) -> Value {
    json!({
        "toolSpec": {
            "name": tool.name,
            "description": tool.description,
            "inputSchema": { "json": tool.parameters },
        }
    })
}

/// Everything one streamed turn accumulates.
///
/// Grouped into a single value so the event handler takes a state and an event
/// rather than a long list of out-parameters, which is how an accumulator and the
/// caller's bookkeeping drift apart.
#[derive(Debug, Default)]
struct TurnState {
    text: String,
    reasoning: String,
    /// In-flight `toolUse` blocks, keyed by `contentBlockIndex`.
    ///
    /// Keyed by index rather than by id because the id is not known until the
    /// block opens, while the argument fragments carry only the index.
    partials: BTreeMap<u64, PartialToolUse>,
    tool_calls: Vec<ToolCall>,
    usage: LlmUsage,
    stop_reason: StopReason,
}

#[derive(Debug, Default)]
struct PartialToolUse {
    id: String,
    name: String,
    /// Raw JSON text assembled from the streamed fragments.
    json: String,
}

impl PartialToolUse {
    /// Emits the call once its arguments form valid JSON.
    ///
    /// `None` when the arguments never parsed, which means the stream ended
    /// mid-call. Emitting half an object fails at execution time with a
    /// misleading "invalid arguments" error rather than a stream error.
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
                        "discarding a Bedrock tool call whose streamed arguments were not valid JSON"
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

impl TurnState {
    /// Folds one event-stream frame.
    fn apply(
        &mut self,
        frame: &crate::eventstream::Frame,
        sink: &mut dyn EventSink,
    ) -> Result<(), ProviderError> {
        let payload = &frame.payload;
        match frame.event_type.as_str() {
            "messageStart" => {
                if let Some(usage) = payload.pointer("/message/usage") {
                    self.merge_usage(usage);
                }
            }
            "contentBlockStart" => {
                let index = payload
                    .get("contentBlockIndex")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(block) = payload.pointer("/start/toolUse") {
                    let partial = self.partials.entry(index).or_default();
                    partial.id = block
                        .get("toolUseId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    partial.name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                }
            }
            "contentBlockDelta" => {
                let index = payload
                    .get("contentBlockIndex")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let Some(delta) = payload.get("delta") else {
                    return Ok(());
                };
                if let Some(text) = delta.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        self.text.push_str(text);
                        sink.on_event(StreamEvent::TextDelta(text.to_string()))?;
                    }
                } else if let Some(text) = delta
                    .pointer("/reasoningContent/text")
                    .and_then(Value::as_str)
                {
                    if !text.is_empty() {
                        self.reasoning.push_str(text);
                        sink.on_event(StreamEvent::ReasoningDelta(text.to_string()))?;
                    }
                } else if let Some(fragment) =
                    delta.pointer("/toolUse/input").and_then(Value::as_str)
                {
                    if let Some(partial) = self.partials.get_mut(&index) {
                        partial.json.push_str(fragment);
                    }
                }
            }
            // Closed here rather than at end of stream, so the call is available
            // even if the connection then stalls.
            "contentBlockStop" => {
                let index = payload
                    .get("contentBlockIndex")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(partial) = self.partials.remove(&index) {
                    if let Some(call) = partial.finish() {
                        sink.on_event(StreamEvent::ToolCall(call.clone()))?;
                        self.tool_calls.push(call);
                    }
                }
            }
            "messageStop" => {
                if let Some(reason) = payload.get("stopReason").and_then(Value::as_str) {
                    self.stop_reason = match reason {
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" => StopReason::MaxTokens,
                        "end_turn" | "stop_sequence" => StopReason::EndTurn,
                        _ => StopReason::Other,
                    };
                }
            }
            "metadata" => {
                if let Some(usage) = payload.get("usage") {
                    self.merge_usage(usage);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Usage arrives across `messageStart` and `metadata`, which are not the same
    /// shape, so only the keys present are updated.
    fn merge_usage(&mut self, value: &Value) {
        let get = |key: &str| value.get(key).and_then(Value::as_u64);
        if let Some(v) = get("inputTokens") {
            self.usage.input_tokens = v;
        }
        if let Some(v) = get("outputTokens") {
            self.usage.output_tokens = v;
        }
        if let Some(v) = get("cacheReadInputTokens") {
            self.usage.cache_read_input_tokens = v;
        }
        if let Some(v) = get("cacheWriteInputTokens") {
            self.usage.cache_creation_input_tokens = v;
        }
    }

    fn finish(mut self, sink: &mut dyn EventSink) -> Result<Completion, ProviderError> {
        sink.on_event(StreamEvent::ReasoningEnd)?;
        for (_, partial) in std::mem::take(&mut self.partials) {
            let Some(call) = partial.finish() else {
                continue;
            };
            sink.on_event(StreamEvent::ToolCall(call.clone()))?;
            self.tool_calls.push(call);
        }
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
#[cfg(test)]
mod tests {
    use super::*;
    use crate::NullSink;

    fn body(messages: Vec<Message>) -> Value {
        BedrockProvider::build_body(&CompletionRequest::simple("anthropic.claude-v2", messages))
    }

    #[test]
    fn the_endpoint_is_the_regional_bedrock_runtime_host() {
        assert_eq!(
            endpoint_host("us-east-1"),
            "bedrock-runtime.us-east-1.amazonaws.com"
        );
    }

    #[test]
    fn the_system_prompt_is_a_top_level_list() {
        let value = body(vec![Message::system("be terse"), Message::user("hi")]);
        assert_eq!(value["system"][0]["text"], json!("be terse"));
        let messages = value["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "the system turn is not a message");
        assert_eq!(messages[0]["role"], json!("user"));
    }

    #[test]
    fn the_token_cap_nests_under_inference_config() {
        let value = body(vec![Message::user("hi")]);
        assert!(
            value["inferenceConfig"]["maxTokens"].is_number(),
            "expected inferenceConfig.maxTokens"
        );
        assert!(value.get("max_tokens").is_none());
        assert!(
            value["inferenceConfig"]["temperature"].is_number(),
            "temperature nests here too"
        );
    }

    #[test]
    fn tools_nest_under_tool_spec_with_a_json_input_schema() {
        let mut req = CompletionRequest::simple("m", vec![Message::user("hi")]);
        req.tools = vec![ToolDefinition {
            name: "read_file".into(),
            description: "read".into(),
            parameters: json!({"type": "object"}),
        }];
        let value = BedrockProvider::build_body(&req);
        let spec = &value["toolConfig"]["tools"][0]["toolSpec"];
        assert_eq!(spec["name"], json!("read_file"));
        assert_eq!(spec["inputSchema"]["json"]["type"], json!("object"));
    }

    #[test]
    fn a_tool_use_is_wrapped_in_a_tool_use_block() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "tu_1".into(),
                name: "read_file".into(),
                input: json!({"path": "a"}),
            }],
        }];
        let turns = messages_to_converse(&messages);
        assert_eq!(
            turns[0]["content"][0]["toolUse"]["toolUseId"],
            json!("tu_1")
        );
        assert_eq!(
            turns[0]["content"][0]["toolUse"]["input"]["path"],
            json!("a")
        );
    }

    #[test]
    fn a_tool_result_is_a_user_turn_block() {
        let messages = vec![Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "tu_1".into(),
                content: "done".into(),
                is_error: false,
            }],
        }];
        let turns = messages_to_converse(&messages);
        assert_eq!(turns[0]["role"], json!("user"));
        let result = &turns[0]["content"][0]["toolResult"];
        assert_eq!(result["toolUseId"], json!("tu_1"));
        assert_eq!(result["content"][0]["text"], json!("done"));
    }

    #[test]
    fn adjacent_same_role_turns_merge() {
        // The API rejects two consecutive user turns.
        let turns = messages_to_converse(&[Message::user("a"), Message::user("b")]);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn an_assistant_first_transcript_is_not_silently_truncated() {
        // Bedrock does reject a conversation that opens with an assistant turn.
        // Silently deleting the turn to satisfy that would lose content, so the
        // transcript is passed through and AWS reports it. The agent loop always
        // sends a user prompt first, so this only arises on hand-built input.
        let turns = messages_to_converse(&[
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "hello".into(),
                }],
            },
            Message::user("hi"),
        ]);
        assert_eq!(
            turns.len(),
            2,
            "no turn may be dropped to satisfy the API's ordering rule"
        );
        assert_eq!(turns[0]["role"], json!("assistant"));
    }

    #[test]
    fn a_buffered_response_is_folded_into_one_completion() {
        let response = json!({
            "output": { "message": { "content": [
                { "type": "text", "text": "Hello" },
                { "type": "text", "text": " there" }
            ]}},
            "stopReason": "end_turn",
            "usage": { "inputTokens": 40, "outputTokens": 7 }
        });
        let mut sink = NullSink;
        let completion = fold_response(&response, &mut sink).expect("should fold");
        assert_eq!(completion.text, "Hello there");
        assert_eq!(completion.stop_reason, StopReason::EndTurn);
        assert_eq!(completion.usage.input_tokens, 40);
        assert_eq!(completion.usage.output_tokens, 7);
    }

    #[test]
    fn a_tool_use_in_a_response_becomes_a_tool_call() {
        let response = json!({
            "output": { "message": { "content": [
                { "type": "toolUse", "toolUseId": "tu_7", "name": "read_file",
                  "input": { "path": "notes.md" } }
            ]}},
            "stopReason": "tool_use"
        });
        let mut sink = NullSink;
        let completion = fold_response(&response, &mut sink).expect("should fold");
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].id, "tu_7");
        assert_eq!(completion.tool_calls[0].name, "read_file");
        assert_eq!(
            completion.tool_calls[0].arguments,
            json!({"path": "notes.md"})
        );
        assert_eq!(completion.stop_reason, StopReason::ToolUse);
    }

    #[test]
    fn reasoning_content_is_kept_out_of_the_reply() {
        let response = json!({
            "output": { "message": { "content": [
                { "type": "reasoningContent",
                  "reasoningContent": { "reasoningText": { "text": "thinking" } } },
                { "type": "text", "text": "answer" }
            ]}}
        });
        let mut sink = NullSink;
        let completion = fold_response(&response, &mut sink).expect("should fold");
        assert_eq!(completion.reasoning, "thinking");
        assert_eq!(completion.text, "answer");
    }

    #[test]
    fn hitting_the_token_cap_is_distinguishable_from_a_clean_stop() {
        let response = json!({
            "output": { "message": { "content": [] }},
            "stopReason": "max_tokens"
        });
        let mut sink = NullSink;
        let completion = fold_response(&response, &mut sink).expect("should fold");
        assert_eq!(completion.stop_reason, StopReason::MaxTokens);
    }

    #[test]
    fn an_empty_response_is_not_reported_as_text() {
        // A reasoning model can finish its budget with nothing to say; the caller
        // needs to see that rather than an empty string that looks like success.
        let response = json!({
            "output": { "message": { "content": [] }},
            "stopReason": "max_tokens",
            "usage": { "outputTokens": 8192 }
        });
        let mut sink = NullSink;
        let completion = fold_response(&response, &mut sink).expect("should fold");
        assert!(completion.text.is_empty());
        assert_eq!(completion.usage.output_tokens, 8192);
    }

    /// Builds a provider without touching the environment, for tests that only
    /// exercise request construction or response folding.
    fn test_provider() -> BedrockProvider {
        BedrockProvider {
            id: "bedrock".into(),
            model_id: "m".into(),
            region: "us-east-1".into(),
            auth: Credentials {
                access_key_id: "k".into(),
                secret_access_key: "s".into(),
                session_token: None,
            },
            client: build_client(5.0).unwrap(),
            chunk_timeout: std::time::Duration::from_secs(5),
            api_base: None,
        }
    }

    /// A provider pointed at `base`, for tests that need a real HTTP peer.
    fn provider_at(base: &str) -> BedrockProvider {
        BedrockProvider {
            api_base: Some(base.to_string()),
            ..test_provider()
        }
    }

    /// Encodes one AWS event-stream frame.
    ///
    /// The decoder exists but there was no encoder, so the streaming path could
    /// not be exercised at all. The format: a 12-byte prelude (total length,
    /// headers length, prelude CRC), a header block, the JSON payload, and a
    /// trailing CRC over everything before it.
    fn event_stream_frame(event_type: &str, payload: &Value) -> Vec<u8> {
        // One header: `:event-type`, type 7 (UTF-8 string with a 2-byte length).
        // The *name* is fixed; the event type is the value.
        const NAME: &str = ":event-type";
        let mut headers = Vec::new();
        headers.push(NAME.len() as u8);
        headers.extend_from_slice(NAME.as_bytes());
        headers.push(7);
        headers.extend_from_slice(&(event_type.len() as u16).to_be_bytes());
        headers.extend_from_slice(event_type.as_bytes());

        let body = payload.to_string().into_bytes();
        let total_length = 12 + headers.len() + body.len() + 4;

        let mut out = Vec::with_capacity(total_length);
        out.extend_from_slice(&(total_length as u32).to_be_bytes());
        out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        let prelude_crc = crate::eventstream::crc32(&out[..8]);
        out.extend_from_slice(&prelude_crc.to_be_bytes());
        out.extend_from_slice(&headers);
        out.extend_from_slice(&body);
        let message_crc = crate::eventstream::crc32(&out);
        out.extend_from_slice(&message_crc.to_be_bytes());
        out
    }

    /// A server that answers with one canned body, for the HTTP paths.
    ///
    /// The Bedrock endpoint is normally `bedrock-runtime.<region>.amazonaws.com`,
    /// which a test cannot reach. `apiBase` overrides it, which is both why that
    /// config key now works and why these paths are testable at all.
    ///
    /// Path-aware, because the adapter asks two different routes: the streaming
    /// one and the buffered one. A server that answered both with the same body
    /// would make the 404 fallback untestable and quietly turn every test into
    /// the streaming path.
    async fn spawn_server(status: u16, body: &'static str) -> String {
        spawn_routed_server(status, body, body).await
    }

    /// A server that answers `/converse-stream` with `stream_body` and
    /// `/converse` with `buffered_body`, recording the request headers.
    async fn spawn_routed_server(
        stream_status: u16,
        stream_body: &'static str,
        buffered_body: &'static str,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 8192];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..read]).to_string();
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let (status, body) = if path.ends_with("converse-stream") {
                    (stream_status.to_string(), stream_body)
                } else {
                    ("200".to_string(), buffered_body)
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
                let _ = socket.flush().await;
            }
        });
        format!("http://{addr}")
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: "m".into(),
            messages: vec![Message::user("hello")],
            tools: Vec::new(),
            settings: Default::default(),
        }
    }

    #[test]
    fn the_body_carries_the_system_prompt_as_a_block_list() {
        // Converse takes `system` as an array of blocks, not a bare string. A
        // string is rejected outright.
        let mut req = request();
        req.messages.insert(0, Message::system("be brief"));
        let body = BedrockProvider::build_body(&req);
        assert_eq!(body["system"], json!([{ "text": "be brief" }]));
    }

    #[test]
    fn several_system_messages_are_joined() {
        let mut req = request();
        req.messages.insert(0, Message::system("one"));
        req.messages.insert(1, Message::system("two"));
        let body = BedrockProvider::build_body(&req);
        assert_eq!(body["system"], json!([{ "text": "one\n\ntwo" }]));
    }

    #[test]
    fn no_system_message_means_no_system_key() {
        // An empty array is not the same as absent.
        let body = BedrockProvider::build_body(&request());
        assert!(body.get("system").is_none());
    }

    #[test]
    fn the_token_cap_is_nested_under_inference_config() {
        let mut req = request();
        req.settings.max_tokens = Some(1234);
        let body = BedrockProvider::build_body(&req);
        assert_eq!(body["inferenceConfig"]["maxTokens"], 1234);
    }

    #[test]
    fn the_token_cap_defaults_when_unset() {
        let body = BedrockProvider::build_body(&request());
        assert_eq!(body["inferenceConfig"]["maxTokens"], 8192);
    }

    #[test]
    fn temperature_is_omitted_when_unset() {
        // `GenerationSettings::default()` sets a temperature, so "unset" means
        // the caller explicitly cleared it.
        let mut req = request();
        req.settings.temperature = None;
        let body = BedrockProvider::build_body(&req);
        assert!(
            body["inferenceConfig"].get("temperature").is_none(),
            "an explicit null would be sent to AWS"
        );
    }

    #[test]
    fn temperature_is_included_when_set() {
        let mut req = request();
        req.settings.temperature = Some(0.25);
        let body = BedrockProvider::build_body(&req);
        assert_eq!(body["inferenceConfig"]["temperature"], 0.25);
    }

    #[test]
    fn tools_nest_their_choice_inside_the_tool_config() {
        // `toolChoice` lives inside `toolConfig` here, not beside it, and takes
        // the Converse object form rather than a bare string.
        let mut req = request();
        req.tools = vec![crate::ToolDefinition {
            name: "read_file".into(),
            description: "reads".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        }];
        let body = BedrockProvider::build_body(&req);
        assert_eq!(body["toolConfig"]["toolChoice"], json!({ "auto": {} }));
        assert_eq!(
            body["toolConfig"]["tools"][0]["toolSpec"]["name"],
            "read_file"
        );
    }

    #[test]
    fn no_tools_means_no_tool_config() {
        let body = BedrockProvider::build_body(&req());
        assert!(body.get("toolConfig").is_none());
    }

    fn req() -> CompletionRequest {
        request()
    }

    #[test]
    fn the_test_encoder_agrees_with_the_decoder() {
        // Without this the streaming tests would fail for reasons that look
        // like adapter bugs. The encoder is new code, so it is checked against
        // the decoder it has to satisfy.
        let mut decoder = crate::eventstream::EventStreamDecoder::new();
        let bytes = event_stream_frame(
            "contentBlockDelta",
            &json!({ "contentBlockIndex": 0, "delta": { "text": "hi" } }),
        );
        let frames = decoder.push(&bytes);

        match frames.as_slice() {
            [Ok(frame)] => {
                assert_eq!(frame.event_type, "contentBlockDelta");
                assert_eq!(frame.payload["delta"]["text"], "hi");
            }
            other => panic!("the frame did not decode: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_buffered_converse_returns_the_models_text() {
        // A 404 on the streaming route means the deployment predates
        // `ConverseStream`, so the buffered route is the right answer. This is
        // also the only path that reaches the buffered parser.
        let base = spawn_routed_server(
            404,
            r#"{"message":"no such stream route"}"#,
            r#"{"output":{"message":{"role":"assistant","content":[{"type":"text","text":"hi there"}]}},"stopReason":"end_turn"}"#,
        )
        .await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        // The streaming route 404s, so the adapter falls back to the buffered
        // one, which answers with a plain Converse body.
        let completion = provider
            .complete(&request(), &mut sink)
            .await
            .expect("converse");

        assert_eq!(completion.text, "hi there");
        assert_eq!(completion.stop_reason, StopReason::EndTurn);
    }

    #[tokio::test]
    async fn a_streamed_converse_is_folded_into_a_completion() {
        // The real streaming path, over a real event-stream body.
        let frames = [
            event_stream_frame(
                "contentBlockDelta",
                &json!({ "contentBlockIndex": 0, "delta": { "text": "hi there" } }),
            ),
            event_stream_frame("messageStop", &json!({ "stopReason": "end_turn" })),
        ];
        let base = spawn_event_stream_server(frames.to_vec()).await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let completion = provider
            .complete(&request(), &mut sink)
            .await
            .expect("converse");

        assert_eq!(completion.text, "hi there");
        assert_eq!(completion.stop_reason, StopReason::EndTurn);
    }

    #[tokio::test]
    async fn a_streamed_tool_use_is_folded_into_a_tool_call() {
        // Tool arguments arrive as JSON fragments in the stream, exactly as they
        // do in the OpenAI-shaped protocols.
        let frames = [
            event_stream_frame(
                "contentBlockStart",
                &json!({
                    "contentBlockIndex": 0,
                    "start": { "toolUse": { "toolUseId": "tool_1", "name": "read_file" } }
                }),
            ),
            event_stream_frame(
                "contentBlockDelta",
                &json!({
                    "contentBlockIndex": 0,
                    "delta": { "toolUse": { "input": "{\"path\":\"a.txt\"}" } }
                }),
            ),
            event_stream_frame("messageStop", &json!({ "stopReason": "tool_use" })),
        ];
        let base = spawn_event_stream_server(frames.to_vec()).await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let completion = provider
            .complete(&request(), &mut sink)
            .await
            .expect("converse");

        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].name, "read_file");
        assert_eq!(completion.tool_calls[0].arguments["path"], "a.txt");
    }

    #[tokio::test]
    async fn a_streamed_reasoning_delta_is_not_the_answer() {
        // Thinking is not the reply. Mixing the two would put the model's
        // scratch work in the chat as though it were the answer.
        let frames = [
            event_stream_frame(
                "contentBlockDelta",
                &json!({
                    "contentBlockIndex": 0,
                    "delta": { "reasoningContent": { "text": "thinking" } }
                }),
            ),
            event_stream_frame(
                "contentBlockDelta",
                &json!({ "contentBlockIndex": 0, "delta": { "text": "answer" } }),
            ),
            event_stream_frame("messageStop", &json!({ "stopReason": "end_turn" })),
        ];
        let base = spawn_event_stream_server(frames.to_vec()).await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let completion = provider
            .complete(&request(), &mut sink)
            .await
            .expect("converse");

        assert_eq!(completion.text, "answer");
        assert!(completion.reasoning.contains("thinking"));
    }

    /// A server that answers with AWS event-stream bytes.
    async fn spawn_event_stream_server(frames: Vec<Vec<u8>>) -> String {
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
            let body: Vec<u8> = frames.concat();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.amazon.eventstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.flush().await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_converse_error_is_reported_with_its_status() {
        let base = spawn_server(400, r#"{"message":"bad model"}"#).await;
        let provider = provider_at(&base);
        let mut sink = crate::TextCollector::default();

        let err = provider
            .complete(&request(), &mut sink)
            .await
            .expect_err("must fail");

        assert!(
            matches!(err, ProviderError::Http { status: 400, .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_transport_failure_is_reported_rather_than_hanging() {
        let provider = provider_at("http://127.0.0.1:1");
        let mut sink = crate::TextCollector::default();

        let err = provider
            .complete(&request(), &mut sink)
            .await
            .expect_err("must fail");

        assert!(matches!(err, ProviderError::Transport(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn the_request_is_signed() {
        // The whole point of the hand-rolled signer. An unsigned request to
        // Bedrock is a 403, and a request signed for the wrong path is also a
        // 403 -- so the headers have to be right, not merely present.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let recorder = seen.clone();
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
            let read = socket.read(&mut buf).await.unwrap_or(0);
            *recorder.lock().unwrap() = String::from_utf8_lossy(&buf[..read]).to_string();
            let body = r#"{"output":{"message":{"role":"assistant","content":[{"text":"ok"}]}}}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body.as_bytes()).await;
            let _ = socket.flush().await;
        });

        let provider = provider_at(&format!("http://{addr}"));
        let mut sink = crate::TextCollector::default();
        let _ = provider.complete(&request(), &mut sink).await;

        let head = seen.lock().unwrap().clone();
        let lower = head.to_lowercase();
        assert!(
            lower.contains("authorization: aws4-hmac-sha256"),
            "the request was not signed: {head}"
        );
        assert!(
            lower.contains("x-amz-content-sha256:"),
            "the content hash was not sent: {head}"
        );
        assert!(
            lower.contains("x-amz-date:"),
            "the request date was not sent: {head}"
        );
    }

    #[test]
    fn streaming_is_reported_as_supported() {
        // `ConverseStream` is a binary event stream rather than SSE, which is why
        // it needed its own decoder. It streams, so channels may render it.
        assert!(Provider::supports_streaming(&test_provider()));
    }

    #[test]
    fn the_stream_path_is_signed_separately_from_the_buffered_one() {
        let provider = test_provider();
        assert_eq!(provider.path("m"), "/model/m/converse");
        assert_eq!(provider.stream_path("m"), "/model/m/converse-stream");
    }

    #[test]
    fn a_streamed_turn_folds_into_one_completion() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;

        let frames: Vec<(&str, Value)> = vec![
            (
                "messageStart",
                json!({"message": {"usage": {"inputTokens": 40}}}),
            ),
            (
                "contentBlockDelta",
                json!({"contentBlockIndex": 0, "delta": {"text": "Hello"}}),
            ),
            (
                "contentBlockDelta",
                json!({"contentBlockIndex": 0, "delta": {"text": " there"}}),
            ),
            ("messageStop", json!({"stopReason": "end_turn"})),
            (
                "metadata",
                json!({"usage": {"inputTokens": 40, "outputTokens": 6}}),
            ),
        ];
        for (event_type, payload) in frames {
            state
                .apply(
                    &crate::eventstream::Frame {
                        event_type: event_type.to_string(),
                        payload,
                    },
                    &mut sink,
                )
                .expect("frame should apply");
        }

        let completion = state.finish(&mut sink).expect("should finish");
        assert_eq!(completion.text, "Hello there");
        assert_eq!(completion.stop_reason, StopReason::EndTurn);
        assert_eq!(completion.usage.input_tokens, 40);
        assert_eq!(completion.usage.output_tokens, 6);
    }

    #[test]
    fn a_streamed_tool_call_reassembles_from_argument_fragments() {
        // Arguments arrive as JSON string fragments. Truncating one here is the
        // failure that surfaces as a confusing tool error at execution time.
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;

        state
            .apply(
                &crate::eventstream::Frame {
                    event_type: "contentBlockStart".into(),
                    payload: json!({"contentBlockIndex": 1, "start": {
                        "toolUse": {"toolUseId": "tu_1", "name": "read_file"}}}),
                },
                &mut sink,
            )
            .unwrap();
        // Plain escaped strings rather than raw ones: a fragment ending in a quote
        // cannot be written as `r#"..."#` without the terminator colliding.
        for fragment in ["{\"path\":\"", "notes.md\",", "\"line\":3}"] {
            state
                .apply(
                    &crate::eventstream::Frame {
                        event_type: "contentBlockDelta".into(),
                        payload: json!({"contentBlockIndex": 1,
                            "delta": {"toolUse": {"input": fragment}}}),
                    },
                    &mut sink,
                )
                .unwrap();
        }
        state
            .apply(
                &crate::eventstream::Frame {
                    event_type: "contentBlockStop".into(),
                    payload: json!({"contentBlockIndex": 1}),
                },
                &mut sink,
            )
            .unwrap();

        let completion = state.finish(&mut sink).expect("should finish");
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].name, "read_file");
        assert_eq!(completion.tool_calls[0].id, "tu_1");
        assert_eq!(
            completion.tool_calls[0].arguments,
            json!({"path": "notes.md", "line": 3})
        );
        assert_eq!(completion.stop_reason, StopReason::ToolUse);
    }

    #[test]
    fn a_tool_call_block_that_never_closes_is_still_emitted() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        state
            .apply(
                &crate::eventstream::Frame {
                    event_type: "contentBlockStart".into(),
                    payload: json!({"contentBlockIndex": 0, "start": {
                        "toolUse": {"toolUseId": "tu_9", "name": "t"}}}),
                },
                &mut sink,
            )
            .unwrap();
        let completion = state.finish(&mut sink).expect("should finish");
        assert_eq!(
            completion.tool_calls[0].name, "t",
            "a stream that dropped mid-call must not lose the call"
        );
    }

    #[test]
    fn a_reasoning_delta_stays_out_of_the_reply() {
        let mut state = TurnState::default();
        let mut sink = crate::NullSink;
        state
            .apply(
                &crate::eventstream::Frame {
                    event_type: "contentBlockDelta".into(),
                    payload: json!({"contentBlockIndex": 0,
                        "delta": {"reasoningContent": {"text": "thinking"}}}),
                },
                &mut sink,
            )
            .unwrap();
        state
            .apply(
                &crate::eventstream::Frame {
                    event_type: "contentBlockDelta".into(),
                    payload: json!({"contentBlockIndex": 1, "delta": {"text": "answer"}}),
                },
                &mut sink,
            )
            .unwrap();
        let completion = state.finish(&mut sink).expect("should finish");
        assert_eq!(completion.reasoning, "thinking");
        assert_eq!(completion.text, "answer");
    }
    #[test]
    fn credentials_are_required_and_named_when_missing() {
        // A missing variable is named rather than producing an opaque 403 from
        // AWS.
        let err = BedrockAuth::from_values(None, Some("s".into()), Some("r".into()), None)
            .expect_err("must fail");
        assert!(err.to_string().contains("AWS_ACCESS_KEY_ID"), "{err}");

        let err = BedrockAuth::from_values(Some("k".into()), None, Some("r".into()), None)
            .expect_err("must fail");
        assert!(err.to_string().contains("AWS_SECRET_ACCESS_KEY"), "{err}");

        let err = BedrockAuth::from_values(Some("k".into()), Some("s".into()), None, None)
            .expect_err("must fail");
        assert!(err.to_string().contains("AWS_REGION"), "{err}");
    }

    #[test]
    fn a_session_token_is_optional() {
        let auth = BedrockAuth::from_values(
            Some("k".into()),
            Some("s".into()),
            Some("eu-west-1".into()),
            None,
        )
        .expect("must build");
        assert!(auth.credentials.session_token.is_none());
        assert_eq!(auth.region, "eu-west-1");

        let auth = BedrockAuth::from_values(
            Some("k".into()),
            Some("s".into()),
            Some("eu-west-1".into()),
            Some("token".into()),
        )
        .expect("must build");
        assert_eq!(auth.credentials.session_token.as_deref(), Some("token"));
    }
    fn auth() -> BedrockAuth {
        BedrockAuth {
            credentials: Credentials {
                access_key_id: "k".into(),
                secret_access_key: "s".into(),
                session_token: None,
            },
            region: "us-east-1".into(),
        }
    }

    fn config() -> BedrockProviderConfig {
        BedrockProviderConfig::default()
    }

    #[test]
    fn the_configured_region_wins_over_the_environment() {
        let settings = BedrockProviderConfig {
            region: Some("eu-west-1".into()),
            ..Default::default()
        };
        let provider = BedrockProvider::with_auth("bedrock", &settings, Some("m"), 5.0, auth())
            .expect("build");
        assert_eq!(provider.region, "eu-west-1");
    }

    #[test]
    fn a_blank_region_falls_back_to_the_environment() {
        let settings = BedrockProviderConfig {
            region: Some("   ".into()),
            ..Default::default()
        };
        let provider = BedrockProvider::with_auth("bedrock", &settings, Some("m"), 5.0, auth())
            .expect("build");
        assert_eq!(provider.region, "us-east-1");
    }

    #[test]
    fn no_configured_region_falls_back_to_the_environment() {
        let provider = BedrockProvider::with_auth("bedrock", &config(), Some("m"), 5.0, auth())
            .expect("build");
        assert_eq!(provider.region, "us-east-1");
    }

    #[test]
    fn the_deployment_id_overrides_the_request_model() {
        let provider =
            BedrockProvider::with_auth("bedrock", &config(), Some("deploy-1"), 5.0, auth())
                .expect("build");
        assert_eq!(provider.model_id, "deploy-1");
    }

    #[test]
    fn no_deployment_id_leaves_the_model_empty() {
        let provider =
            BedrockProvider::with_auth("bedrock", &config(), None, 5.0, auth()).expect("build");
        assert_eq!(provider.model_id, "");
    }

    #[test]
    fn an_api_base_overrides_the_regional_endpoint() {
        let settings = BedrockProviderConfig {
            base: nanobot_config::ProviderConfig {
                api_base: Some("http://127.0.0.1:9000/".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let provider = BedrockProvider::with_auth("bedrock", &settings, Some("m"), 5.0, auth())
            .expect("build");
        // The trailing slash is stripped, so the request URL has no double slash.
        assert_eq!(provider.api_base.as_deref(), Some("http://127.0.0.1:9000"));
        assert_eq!(
            provider.url("/model/m/converse"),
            "http://127.0.0.1:9000/model/m/converse"
        );
    }

    #[test]
    fn a_blank_api_base_leaves_the_regional_endpoint_in_place() {
        let settings = BedrockProviderConfig {
            base: nanobot_config::ProviderConfig {
                api_base: Some("   ".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let provider = BedrockProvider::with_auth("bedrock", &settings, Some("m"), 5.0, auth())
            .expect("build");
        assert!(provider.api_base.is_none());
        assert!(
            provider
                .url("/model/m/converse")
                .starts_with("https://bedrock-runtime.")
        );
    }
}
