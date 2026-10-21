//! The OpenAI-compatible wire shapes.
//!
//! Clients are written against this, not against us, so the field names are
//! fixed by the API contract rather than by what reads well in Rust. `serde`
//! field names are therefore literal rather than `rename_all = "camelCase"`,
//! and the handful of genuinely optional fields are optional rather than
//! defaulted to a sentinel.

use serde::{Deserialize, Serialize};

/// `POST /v1/chat/completions` request.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatRequest {
    /// Model name. Accepted for compatibility; the server's configured model is
    /// used, because the provider is resolved at startup.
    #[serde(default)]
    pub model: Option<String>,
    pub messages: Vec<ChatMessage>,
    /// Whether to stream the reply as server-sent events.
    #[serde(default)]
    pub stream: bool,
    /// Isolates this conversation from others.
    ///
    /// Two requests with the same `session_id` share a conversation; different
    /// ids do not. Without one, every request shares a single default session,
    /// which is the behaviour a caller gets from OpenAI's own API.
    #[serde(default)]
    pub session_id: Option<String>,
    /// End-user identifier, for callers that keep their own user table.
    #[serde(default)]
    pub user: Option<String>,
}

/// One message in the conversation.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// `POST /v1/chat/completions` response.
#[derive(Debug, Clone, Serialize)]
pub struct ChatCompletion {
    pub id: String,
    pub object: &'static str,
    pub created: u64,
    pub model: String,
    pub choices: Vec<Choice>,
    pub usage: Usage,
}

/// One completion alternative.
#[derive(Debug, Clone, Serialize)]
pub struct Choice {
    pub index: u32,
    pub message: ChatMessage,
    /// `stop`, `length`, or `tool_calls`.
    pub finish_reason: &'static str,
}

/// Token accounting.
///
/// Zeroed rather than estimated. A wrong number is worse than an obviously
/// absent one, and the agent's own usage is not exposed through this surface.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

/// One streamed chunk.
#[derive(Debug, Clone, Serialize)]
pub struct ChatCompletionChunk {
    pub id: String,
    pub object: &'static str,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChunkChoice>,
}

/// One choice inside a streamed chunk.
#[derive(Debug, Clone, Serialize)]
pub struct ChunkChoice {
    pub index: u32,
    pub delta: Delta,
    pub finish_reason: Option<&'static str>,
}

/// The incremental content of a streamed chunk.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Delta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// One model in `GET /v1/models`.
#[derive(Debug, Clone, Serialize)]
pub struct Model {
    pub id: String,
    pub object: &'static str,
    pub created: u64,
    pub owned_by: String,
}

/// The `GET /v1/models` listing.
#[derive(Debug, Clone, Serialize)]
pub struct ModelList {
    pub object: &'static str,
    pub data: Vec<Model>,
}

/// The `GET /health` body.
///
/// Deliberately trivial and unauthenticated: a health check that needs a
/// credential is a health check a load balancer cannot make.
#[derive(Debug, Clone, Serialize)]
pub struct Health {
    pub status: &'static str,
}

/// The error body, matching OpenAI's shape.
///
/// `error.message` is what a client displays, so it has to be useful rather
/// than a status code repeated.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

/// The inner error object.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorDetail {
    pub message: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl ErrorBody {
    /// Builds an error body.
    pub fn new(message: impl Into<String>, kind: &'static str) -> Self {
        Self {
            error: ErrorDetail {
                message: message.into(),
                kind,
                code: None,
            },
        }
    }
}

/// Builds a completion id in OpenAI's shape.
pub fn completion_id() -> String {
    format!("chatcmpl-{}", uuid_like())
}

/// A short random-looking suffix.
///
/// Not cryptographic: it only has to be unique enough that two concurrent
/// requests are not confused for each other in a client's log.
fn uuid_like() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mixed = nanos ^ (pid << 64);
    format!("{mixed:032x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_parses_the_fields_a_client_sends() {
        let body = r#"{
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true,
            "session_id": "abc"
        }"#;
        let request: ChatRequest = serde_json::from_str(body).expect("should parse");
        assert_eq!(request.model.as_deref(), Some("gpt-4o"));
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].role, "user");
        assert_eq!(request.messages[0].content, "hello");
        assert!(request.stream);
        assert_eq!(request.session_id.as_deref(), Some("abc"));
    }

    #[test]
    fn a_request_without_the_optional_fields_still_parses() {
        // The minimum a client can send.
        let body = r#"{"messages": [{"role": "user", "content": "hi"}]}"#;
        let request: ChatRequest = serde_json::from_str(body).expect("should parse");
        assert!(request.model.is_none());
        assert!(!request.stream);
        assert!(request.session_id.is_none());
        assert!(request.user.is_none());
    }

    #[test]
    fn a_response_carries_the_shape_a_client_expects() {
        let completion = ChatCompletion {
            id: completion_id(),
            object: "chat.completion",
            created: 1,
            model: "m".into(),
            choices: vec![Choice {
                index: 0,
                message: ChatMessage {
                    role: "assistant".into(),
                    content: "hi".into(),
                },
                finish_reason: "stop",
            }],
            usage: Usage::default(),
        };
        let value = serde_json::to_value(&completion).expect("should serialise");
        assert_eq!(value["object"], "chat.completion");
        assert_eq!(value["choices"][0]["message"]["content"], "hi");
        assert_eq!(value["choices"][0]["finish_reason"], "stop");
        assert!(value["usage"]["total_tokens"].is_number());
    }

    #[test]
    fn a_chunk_omits_an_empty_delta() {
        // The final chunk carries only a finish reason. An empty `content` key
        // would be read as an empty message by strict clients.
        let chunk = ChatCompletionChunk {
            id: completion_id(),
            object: "chat.completion.chunk",
            created: 1,
            model: "m".into(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: Delta::default(),
                finish_reason: Some("stop"),
            }],
        };
        let value = serde_json::to_value(&chunk).expect("should serialise");
        assert!(value["choices"][0]["delta"].get("content").is_none());
        assert_eq!(value["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn an_error_body_is_shaped_the_way_a_client_expects() {
        let body = ErrorBody::new("nope", "invalid_request_error");
        let value = serde_json::to_value(&body).expect("should serialise");
        assert_eq!(value["error"]["message"], "nope");
        assert_eq!(value["error"]["type"], "invalid_request_error");
    }

    #[test]
    fn completion_ids_are_unique() {
        assert_ne!(completion_id(), completion_id());
    }
}
