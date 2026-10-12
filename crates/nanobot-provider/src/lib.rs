//! The provider abstraction: one trait every LLM backend implements.
//!
//! ## Why hand-rolled adapters
//!
//! No mature Rust client exists for the Anthropic Messages API. `anthropic-async`
//! has no streaming; `adk-anthropic` has 108 downloads; `async-anthropic` is an
//! unmaintained fork of an unmaintained crate. The wire protocol we need is
//! small — one POST plus SSE parsing — so adapting it directly on `reqwest` is
//! less code and fewer surprises than pinning to a weak dependency. See
//! `PLAN.md` §6.2.
//!
//! ## Memory
//!
//! Exactly one [`HttpClient`] is built per process and shared by every request.
//! `reqwest::Client` owns a connection pool and TLS state; building one per call
//! is a slow, quiet leak under sustained traffic, which matters for a gateway
//! that stays up for days. See `PLAN.md` §2.1 rule 6.

use std::sync::Arc;

use async_trait::async_trait;
use nanobot_types::{LlmUsage, Message, ProviderError};

pub mod anthropic;
pub mod bedrock;
pub mod eventstream;
#[cfg(test)]
mod eventstream_golden;
pub mod factory;
pub mod http;
pub mod openai_compat;
pub mod openai_responses;
pub mod sigv4;
#[cfg(test)]
mod sigv4_golden;
pub mod sse;

pub use anthropic::AnthropicProvider;
pub use bedrock::BedrockProvider;
pub use factory::{build, resolve};
pub use openai_compat::OpenAiCompatProvider;
pub use openai_responses::OpenAiResponsesProvider;

/// Generation parameters for one request.
///
/// `Option<f64>` and friends mean "do not send", which differs from sending a
/// zero: providers reject an explicit `temperature: 0` differently from an
/// omitted one, and an omitted one inherits the account default.
#[derive(Debug, Clone, PartialEq)]
pub struct GenerationSettings {
    /// Sampling temperature. Omitted when `None`.
    pub temperature: Option<f64>,
    /// Maximum completion tokens.
    pub max_tokens: Option<u32>,
    /// Thinking/reasoning effort hint.
    pub reasoning_effort: Option<String>,
}

impl Default for GenerationSettings {
    fn default() -> Self {
        Self {
            temperature: Some(0.1),
            max_tokens: Some(8192),
            reasoning_effort: None,
        }
    }
}

/// A request for one model turn.
#[derive(Debug, Clone)]
pub struct CompletionRequest {
    /// Model identifier, provider-specific.
    pub model: String,
    /// Conversation so far, oldest first.
    pub messages: Vec<Message>,
    /// Tool definitions the model may call.
    pub tools: Vec<ToolDefinition>,
    /// Generation parameters.
    pub settings: GenerationSettings,
}

impl CompletionRequest {
    /// Builds a request with no tools and default settings.
    pub fn simple(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            tools: Vec::new(),
            settings: GenerationSettings::default(),
        }
    }
}

/// One tool the model may call.
///
/// Deliberately a plain JSON Schema rather than a type: tool parameters are a
/// model-facing contract, and adapters pass them through with provider-specific
/// wrapping only.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDefinition {
    /// Tool name as the model sees it.
    pub name: String,
    /// Description shown to the model.
    pub description: String,
    /// JSON Schema for the parameters.
    pub parameters: serde_json::Value,
}

/// Why a provider stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopReason {
    /// The model produced a final answer. Also the default when a stream ends
    /// without a finish reason.
    #[default]
    EndTurn,
    /// The model wants at least one tool executed.
    ToolUse,
    /// The token budget ran out.
    MaxTokens,
    /// The provider stopped for another reason.
    Other,
}

impl StopReason {
    /// Maps the OpenAI-compatible `finish_reason` string.
    pub fn from_openai_finish(reason: &str) -> Self {
        match reason {
            "stop" => Self::EndTurn,
            "tool_calls" | "function_call" => Self::ToolUse,
            "length" => Self::MaxTokens,
            _ => Self::Other,
        }
    }
}

/// A completed turn.
#[derive(Debug, Clone, Default)]
pub struct Completion {
    /// Text the model produced, in order.
    pub text: String,
    /// Reasoning text, when the provider exposes it separately.
    pub reasoning: String,
    /// Tools the model asked to run.
    pub tool_calls: Vec<ToolCall>,
    /// Why the model stopped.
    pub stop_reason: StopReason,
    /// Token accounting.
    pub usage: LlmUsage,
}

/// One tool invocation requested by the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// Provider-assigned id, echoed back with the result.
    pub id: String,
    /// Registered tool name.
    pub name: String,
    /// Arguments as supplied, before cast or validation.
    pub arguments: serde_json::Value,
}

/// An incremental event from a streaming response.
///
/// Streaming exists so a chat channel can render tokens as they arrive. These
/// variants are the whole vocabulary; anything a provider reports that does not
/// fit is logged and dropped rather than guessed at.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A chunk of assistant text.
    TextDelta(String),
    /// A chunk of reasoning/thinking text.
    ReasoningDelta(String),
    /// Reasoning segment finished.
    ReasoningEnd,
    /// A completed tool call. Arguments arrive whole, not incrementally.
    ToolCall(ToolCall),
    /// Final token accounting.
    Usage(LlmUsage),
}

/// Receives streaming events.
///
/// Passed as `&mut dyn` rather than a channel so the simplest consumer — print
/// to stdout — needs no allocation, and a channel-based consumer can implement
/// the same trait without the provider allocating a queue per request.
pub trait EventSink: Send {
    /// Handles one event. Returning `Err` aborts the stream.
    fn on_event(&mut self, event: StreamEvent) -> Result<(), ProviderError>;

    /// Called once before each provider request, not once per turn.
    ///
    /// A turn is many provider calls: the runner asks again after every tool
    /// result. Sinks that publish progressively must therefore reset their
    /// displayed text here, or the second attempt appends to the first and the
    /// user watches the same sentence repeat once per iteration.
    ///
    /// Defaults to doing nothing, which is right for sinks that only accumulate
    /// (the transcript wants every call's text) or discard everything.
    fn begin_call(&mut self) {}
}

impl EventSink for TextCollector {
    fn on_event(&mut self, event: StreamEvent) -> Result<(), ProviderError> {
        match event {
            StreamEvent::TextDelta(delta) => self.text.push_str(&delta),
            StreamEvent::ReasoningDelta(delta) => self.reasoning.push_str(&delta),
            StreamEvent::ReasoningEnd => {}
            StreamEvent::ToolCall(call) => self.tool_calls.push(call),
            StreamEvent::Usage(usage) => self.usage = usage,
        }
        Ok(())
    }
}

/// A sink that discards everything. Useful for non-streaming callers.
#[derive(Debug, Default)]
pub struct NullSink;

impl EventSink for NullSink {
    fn on_event(&mut self, _event: StreamEvent) -> Result<(), ProviderError> {
        Ok(())
    }
}

impl TextCollector {
    /// Creates an empty collector.
    pub fn new() -> Self {
        Self::default()
    }

    /// Converts the collected stream into a [`Completion`].
    ///
    /// Tool calls imply a [`StopReason::ToolUse`] stop regardless of what the
    /// provider reported, because the caller must run them before continuing.
    pub fn into_completion(self) -> Completion {
        let stop_reason = if self.tool_calls.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        };
        Completion {
            text: self.text,
            reasoning: self.reasoning,
            tool_calls: self.tool_calls,
            stop_reason,
            usage: self.usage,
        }
    }
}

/// A sink that appends text to a `String`.
///
/// Bounded by the caller: the agent applies `maxToolResultChars` and the
/// model-response cap in `PLAN.md` §2.1 rule 2.
#[derive(Debug, Default)]
pub struct TextCollector {
    /// Accumulated text.
    pub text: String,
    /// Accumulated reasoning, kept separate so it renders as a subordinate trace.
    pub reasoning: String,
    /// Tool calls requested.
    pub tool_calls: Vec<ToolCall>,
    /// Final token accounting.
    pub usage: LlmUsage,
}

/// An LLM backend.
///
/// One implementation per wire protocol, not per vendor: most hosted providers
/// speak the OpenAI chat-completions shape, so they share
/// [`crate::openai_compat::OpenAiCompatProvider`] and differ only in base URL,
/// auth header, and a few request quirks.
/// Requires `Debug` so a provider can be named in a test failure and in a
/// startup log line. Implementations must write it by hand rather than derive
/// it, because an adapter holds an API key.
#[async_trait]
pub trait Provider: Send + Sync + std::fmt::Debug {
    /// Registry name, e.g. `deepseek`.
    fn id(&self) -> &str;

    /// Upcast, so a test can assert which concrete adapter was built.
    ///
    /// Both adapters report the same registry name, so `id()` alone cannot prove
    /// that a provider dispatched to the right *protocol*. That distinction is
    /// load-bearing: routing Anthropic through the OpenAI-compatible adapter
    /// produces a request its API rejects outright.
    fn as_any(&self) -> &dyn std::any::Any;

    /// Runs one turn, streaming events into `sink`.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] on transport failure, a non-2xx response, or a
    /// body that does not match the expected shape. Cancellation surfaces as
    /// [`ProviderError::Cancelled`].
    async fn complete(
        &self,
        req: &CompletionRequest,
        sink: &mut dyn EventSink,
    ) -> Result<Completion, ProviderError>;

    /// Whether this provider emits incremental deltas.
    ///
    /// Drives whether channels advertise `supports_streaming`.
    fn supports_streaming(&self) -> bool {
        true
    }

    /// Flushes connection-pooled state. Called on shutdown.
    fn close(&self) {}
}

/// Builds the messages array an adapter sends upstream.
///
/// Shared by both wire formats so the ordering rules stay in one place.
pub(crate) fn messages_to_openai(messages: &[Message]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .map(|message| {
            let role = match message.role {
                nanobot_types::Role::System => "system",
                nanobot_types::Role::User => "user",
                nanobot_types::Role::Assistant => "assistant",
                nanobot_types::Role::Tool => "tool",
            };
            let mut out = serde_json::Map::new();
            out.insert("role".into(), serde_json::Value::String(role.into()));

            // A tool result's payload lives on the block, not in a text block,
            // so `message.text()` would send it as empty content. The tool
            // result *is* the content for this role.
            let content = match message.role {
                nanobot_types::Role::Tool => message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        nanobot_types::ContentBlock::ToolResult { content, .. } => {
                            Some(content.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => message.text(),
            };
            out.insert("content".into(), serde_json::Value::String(content));

            // A tool result is only addressable by the id of the call it
            // answers. Flattening it to text produces `{"role":"tool","content":
            // ...}` with no id, which every OpenAI-compatible provider rejects
            // with "missing field tool_call_id".
            //
            // An assistant turn that requested tools carries them alongside its
            // text; without them the result that follows cannot be matched back
            // to a call, and the provider reports the conversation out of order.
            match message.role {
                nanobot_types::Role::Tool => {
                    if let Some(id) = first_tool_use_id(message) {
                        out.insert("tool_call_id".into(), serde_json::Value::String(id));
                    }
                }
                nanobot_types::Role::Assistant => {
                    let calls = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            nanobot_types::ContentBlock::ToolUse {
                                id, name, input, ..
                            } => Some(serde_json::json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    // Arguments travel as a JSON *string*, not an
                                    // object. A nested object is rejected even
                                    // though it is valid JSON.
                                    "name": name,
                                    "arguments": input.to_string(),
                                }
                            })),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if !calls.is_empty() {
                        out.insert("tool_calls".into(), serde_json::Value::Array(calls));
                    }
                }
                _ => {}
            }
            serde_json::Value::Object(out)
        })
        .collect()
}

/// The `toolUseId` of a tool result, which is what `tool_call_id` names.
fn first_tool_use_id(message: &Message) -> Option<String> {
    message.content.iter().find_map(|block| match block {
        nanobot_types::ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
        _ => None,
    })
}

/// Wraps a configured provider in an `Arc` for sharing across tasks.
pub type SharedProvider = Arc<dyn Provider>;

#[cfg(test)]
mod tool_message_tests {
    use super::*;
    use nanobot_types::{ContentBlock, Message, Role};

    fn tool_result(id: &str, content: &str) -> Message {
        Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: content.into(),
                is_error: false,
            }],
        }
    }

    fn assistant_with_call(id: &str, name: &str, args: serde_json::Value) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::text("working on it"),
                ContentBlock::ToolUse {
                    id: id.into(),
                    name: name.into(),
                    input: args,
                },
            ],
        }
    }

    #[test]
    fn a_tool_result_carries_the_call_id_it_answers() {
        // Without this the provider rejects the whole turn with HTTP 400
        // "missing field tool_call_id", which is how a live multi-tool turn
        // failed before this was covered by a test.
        let converted = messages_to_openai(&[tool_result("call_1", "contents")]);
        assert_eq!(converted[0]["role"], "tool");
        assert_eq!(converted[0]["tool_call_id"], "call_1");
        assert_eq!(converted[0]["content"], "contents");
    }

    #[test]
    fn an_errored_tool_result_keeps_its_id() {
        // An error result is still addressed by its id; dropping it here would
        // strand the model with an unattributable observation.
        let converted = messages_to_openai(&[tool_result("call_err", "it broke")]);
        assert_eq!(converted[0]["tool_call_id"], "call_err");
    }

    #[test]
    fn an_assistant_turn_carries_its_tool_calls() {
        let converted = messages_to_openai(&[assistant_with_call(
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )]);
        let calls = converted[0]["tool_calls"].as_array().expect("tool_calls");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "read_file");
    }

    #[test]
    fn tool_arguments_travel_as_a_json_string_not_an_object() {
        // The OpenAI shape nests arguments under `function.arguments` as a
        // *string*. An object there is valid JSON and still rejected.
        let converted = messages_to_openai(&[assistant_with_call(
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )]);
        let arguments = &converted[0]["tool_calls"][0]["function"]["arguments"];
        assert!(
            arguments.is_string(),
            "arguments must be a string, got {arguments}"
        );
        assert_eq!(arguments, "{\"path\":\"a.txt\"}");
    }

    #[test]
    fn a_plain_text_turn_is_unchanged() {
        // The text-only path is what the Python parity fixtures cover; adding
        // tool support must not perturb it.
        let converted = messages_to_openai(&[Message::user("hello")]);
        assert_eq!(converted[0]["role"], "user");
        assert_eq!(converted[0]["content"], "hello");
        assert!(converted[0].get("tool_calls").is_none());
    }

    #[test]
    fn a_full_tool_round_trip_serializes_in_order() {
        let converted = messages_to_openai(&[
            Message::user("read a.txt"),
            assistant_with_call("call_1", "read_file", serde_json::json!({"path": "a.txt"})),
            tool_result("call_1", "alpha\n"),
            Message::assistant("it says alpha"),
        ]);
        assert_eq!(converted.len(), 4);
        assert_eq!(converted[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(converted[2]["tool_call_id"], "call_1");
        assert_eq!(converted[3]["content"], "it says alpha");
        assert!(converted[3].get("tool_calls").is_none());
    }
}
