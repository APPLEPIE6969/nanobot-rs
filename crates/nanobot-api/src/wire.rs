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
    pub messages: Vec<RequestMessage>,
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

/// One message in a request.
///
/// The content is either a plain string or a list of parts. OpenAI clients
/// send the list form when they attach an image, and the list form is what
/// carries `image_url` parts — so the shape has to be accepted even when
/// nothing else uses it.
#[derive(Debug, Clone)]
pub struct RequestMessage {
    pub role: String,
    pub content: MessageContent,
}

impl<'de> Deserialize<'de> for RequestMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            role: String,
            #[serde(default)]
            content: serde_json::Value,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            role: raw.role,
            content: MessageContent::from_json(raw.content),
        })
    }
}

/// A message's content: text, or a list of typed parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageContent {
    /// Plain text.
    Text(String),
    /// A list of parts, as sent by a client attaching media.
    Parts(Vec<ContentPart>),
}

impl MessageContent {
    /// Reads the content out of raw JSON.
    ///
    /// A string is text. A list is a list of parts. Anything else — a number,
    /// an object, a null — is empty, because a message with no usable content
    /// is a request to be refused by the caller rather than a crash here.
    pub fn from_json(value: serde_json::Value) -> Self {
        match value {
            serde_json::Value::String(text) => MessageContent::Text(text),
            serde_json::Value::Array(items) => {
                let parts = items
                    .into_iter()
                    .filter_map(ContentPart::from_json)
                    .collect::<Vec<_>>();
                MessageContent::Parts(parts)
            }
            _ => MessageContent::Text(String::new()),
        }
    }

    /// The text of the content, with the text parts joined by a space.
    pub fn text(&self) -> String {
        match self {
            MessageContent::Text(text) => text.clone(),
            MessageContent::Parts(parts) => parts
                .iter()
                .filter_map(|part| part.text.clone())
                .collect::<Vec<_>>()
                .join(" "),
        }
    }

    /// The image parts of the content.
    pub fn images(&self) -> Vec<&ContentPart> {
        match self {
            MessageContent::Text(_) => Vec::new(),
            MessageContent::Parts(parts) => parts
                .iter()
                .filter(|part| part.image_url.is_some())
                .collect(),
        }
    }
}

/// One part of a message's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentPart {
    /// The part type: `text` or `image_url`.
    pub kind: String,
    /// The text of a `text` part.
    pub text: Option<String>,
    /// The URL of an `image_url` part.
    pub image_url: Option<String>,
}

impl ContentPart {
    /// Reads one part out of raw JSON.
    ///
    /// Returns `None` for a part that is not an object, or whose type is not
    /// one this server understands. A client may send parts this API does not
    /// implement; skipping them is better than refusing the whole request.
    pub fn from_json(value: serde_json::Value) -> Option<Self> {
        let object = value.as_object()?;
        let kind = object.get("type")?.as_str()?.to_string();
        match kind.as_str() {
            "text" => Some(Self {
                kind,
                text: object
                    .get("text")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                image_url: None,
            }),
            "image_url" => {
                let url = object
                    .get("image_url")
                    .and_then(|value| value.as_object())
                    .and_then(|image| image.get("url"))
                    .and_then(|url| url.as_str())
                    .map(str::to_string);
                Some(Self {
                    kind,
                    text: None,
                    image_url: url,
                })
            }
            _ => None,
        }
    }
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
        assert_eq!(request.messages[0].content.text(), "hello");
        assert!(request.stream);
        assert_eq!(request.session_id.as_deref(), Some("abc"));
    }

    #[test]
    fn a_request_with_content_parts_parses() {
        // The shape a client sends when it attaches an image.
        let body = r#"{
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "what is this?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}
                ]
            }]
        }"#;
        let request: ChatRequest = serde_json::from_str(body).expect("should parse");
        let content = &request.messages[0].content;
        assert_eq!(content.text(), "what is this?");
        let images = content.images();
        assert_eq!(images.len(), 1);
        assert_eq!(
            images[0].image_url.as_deref(),
            Some("data:image/png;base64,QUJD")
        );
    }

    #[test]
    fn several_text_parts_are_joined_with_a_space() {
        let body = r#"{
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "one"},
                {"type": "text", "text": "two"}
            ]}]
        }"#;
        let request: ChatRequest = serde_json::from_str(body).expect("should parse");
        assert_eq!(request.messages[0].content.text(), "one two");
    }

    #[test]
    fn a_part_this_server_does_not_know_is_skipped() {
        let body = r#"{
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "one"},
                {"type": "input_audio", "input_audio": {"data": "..."}}
            ]}]
        }"#;
        let request: ChatRequest = serde_json::from_str(body).expect("should parse");
        assert_eq!(request.messages[0].content.text(), "one");
    }

    #[test]
    fn a_message_with_no_content_parses_as_empty() {
        let body = r#"{"messages": [{"role": "user"}]}"#;
        let request: ChatRequest = serde_json::from_str(body).expect("should parse");
        assert_eq!(request.messages[0].content.text(), "");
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
