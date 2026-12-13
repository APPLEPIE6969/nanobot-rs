//! The OpenAI Responses API wire shapes.
//!
//! The Responses API is a different surface from Chat Completions: the request
//! has `input` rather than `messages`, the response has `output` — a list of
//! items — rather than `choices`, and the streaming events are named rather
//! than positional.
//!
//! Only the parts a client actually reads are modelled. A client that sends
//! the fields below gets the fields below back, and the rest of the API is
//! accepted and ignored rather than refused: a client that sends an unknown
//! field should still work.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `POST /v1/responses` request.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResponseRequest {
    /// The model. Accepted for compatibility; the server's configured model is
    /// used, because the provider is resolved at startup.
    #[serde(default)]
    pub model: Option<String>,
    /// The conversation.
    ///
    /// Either a list of items or the shorthand for a single user message.
    /// Both are what clients send.
    #[serde(default)]
    pub input: ResponseInputList,
    /// Whether to stream the reply as server-sent events.
    #[serde(default)]
    pub stream: bool,
    /// Isolates this conversation from others.
    #[serde(default)]
    pub session_id: Option<String>,
    /// End-user identifier, for callers that keep their own user table.
    #[serde(default)]
    pub user: Option<String>,
}

/// The `input` of a request: a list, or the shorthand for one message.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ResponseInputList {
    /// A list of items.
    Items(Vec<ResponseInput>),
    /// The shorthand: one user message.
    Text(String),
}

impl Default for ResponseInputList {
    fn default() -> Self {
        ResponseInputList::Items(Vec::new())
    }
}

impl ResponseInputList {
    /// The items, whichever shape the request used.
    pub fn items(&self) -> Vec<ResponseInput> {
        match self {
            ResponseInputList::Items(items) => items.clone(),
            ResponseInputList::Text(text) => vec![ResponseInput::Text(text.clone())],
        }
    }

    /// Whether there is anything to answer.
    pub fn is_empty(&self) -> bool {
        match self {
            ResponseInputList::Items(items) => items.is_empty(),
            ResponseInputList::Text(text) => text.trim().is_empty(),
        }
    }
}

/// One item of a request's `input`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ResponseInput {
    /// A plain string, which is the shorthand for a user message.
    Text(String),
    /// A message object.
    Message {
        /// `user`, `assistant` or `system`.
        role: String,
        /// The content, as a string or as a list of parts.
        content: ResponseContent,
    },
}

impl ResponseInput {
    /// The role of the item.
    pub fn role(&self) -> &str {
        match self {
            ResponseInput::Text(_) => "user",
            ResponseInput::Message { role, .. } => role,
        }
    }

    /// The text of the item.
    pub fn text(&self) -> String {
        match self {
            ResponseInput::Text(text) => text.clone(),
            ResponseInput::Message { content, .. } => content.text(),
        }
    }
}

/// A message's content: a string, or a list of parts.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ResponseContent {
    /// Plain text.
    Text(String),
    /// A list of typed parts.
    Parts(Vec<ResponsePart>),
}

impl ResponseContent {
    /// The text of the content.
    pub fn text(&self) -> String {
        match self {
            ResponseContent::Text(text) => text.clone(),
            ResponseContent::Parts(parts) => parts
                .iter()
                .filter_map(|part| part.text.clone())
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

/// One part of a message's content.
#[derive(Debug, Clone, Deserialize)]
pub struct ResponsePart {
    /// `input_text`, `output_text` or `input_image`.
    #[serde(rename = "type", default)]
    pub kind: String,
    /// The text, for a text part.
    #[serde(default)]
    pub text: Option<String>,
    /// The image URL, for an image part.
    #[serde(default)]
    pub image_url: Option<String>,
}

/// The `POST /v1/responses` response.
#[derive(Debug, Clone, Serialize)]
pub struct ResponseObject {
    /// The response's id.
    pub id: String,
    /// Always `response`.
    pub object: &'static str,
    /// When it was created.
    pub created_at: u64,
    /// The model that answered.
    pub model: String,
    /// The status.
    pub status: &'static str,
    /// The output items.
    pub output: Vec<OutputItem>,
    /// Token accounting.
    pub usage: Usage,
}

/// One item of a response's `output`.
#[derive(Debug, Clone, Serialize)]
pub struct OutputItem {
    /// The item's id.
    pub id: String,
    /// Always `message`.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// The role.
    pub role: &'static str,
    /// The content parts.
    pub content: Vec<OutputContent>,
    /// The status.
    pub status: &'static str,
}

/// One part of an output item's content.
#[derive(Debug, Clone, Serialize)]
pub struct OutputContent {
    /// Always `output_text`.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// The text.
    pub text: String,
}

/// Token accounting.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Usage {
    /// Tokens in the request.
    pub input_tokens: u32,
    /// Tokens in the reply.
    pub output_tokens: u32,
    /// The sum.
    pub total_tokens: u32,
}

/// One streamed event.
#[derive(Debug, Clone, Serialize)]
pub struct StreamEvent {
    /// The event's type.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// The sequence number within the response.
    pub sequence_number: u64,
    /// The item the event is about.
    #[serde(flatten)]
    pub payload: Value,
}

/// Builds a response id.
///
/// The prefix matches the shape a client expects to see, so a client that
/// pattern-matches on the prefix is not surprised.
pub fn response_id() -> String {
    format!("resp_{}", uuid_like())
}

/// A short random-looking suffix.
fn uuid_like() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[cfg(test)]
mod tests {
    use super::{ResponseInput, ResponseInputList, ResponseRequest};

    #[test]
    fn a_request_with_a_string_input_parses() {
        let body = r#"{"model": "gpt-4o", "input": "hello"}"#;
        let request: ResponseRequest = serde_json::from_str(body).expect("should parse");
        assert_eq!(request.model.as_deref(), Some("gpt-4o"));
        assert_eq!(request.input.items().len(), 1);
        assert_eq!(request.input.items()[0].role(), "user");
        assert_eq!(request.input.items()[0].text(), "hello");
    }

    #[test]
    fn a_request_with_message_items_parses() {
        let body = r#"{
            "input": [
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": [{"type": "input_text", "text": "hello"}]}
            ]
        }"#;
        let request: ResponseRequest = serde_json::from_str(body).expect("should parse");
        assert_eq!(request.input.items().len(), 2);
        assert_eq!(request.input.items()[0].role(), "system");
        assert_eq!(request.input.items()[1].text(), "hello");
    }

    #[test]
    fn an_unknown_field_is_ignored() {
        // A client that sends a field this server does not know should still
        // work. Refusing is worse than ignoring.
        let body = r#"{"input": "hi", "temperature": 0.5, "max_output_tokens": 100}"#;
        let request: ResponseRequest = serde_json::from_str(body).expect("should parse");
        assert_eq!(request.input.items().len(), 1);
    }

    #[test]
    fn an_image_part_is_read() {
        let body = r#"{
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "what is this?"},
                    {"type": "input_image", "image_url": "data:image/png;base64,QUJD"}
                ]
            }]
        }"#;
        let request: ResponseRequest = serde_json::from_str(body).expect("should parse");
        assert_eq!(request.input.items()[0].text(), "what is this?");
    }

    #[test]
    fn a_request_without_an_input_parses() {
        let request: ResponseRequest = serde_json::from_str("{}").expect("should parse");
        assert!(request.input.is_empty());
        assert!(matches!(request.input, ResponseInputList::Items(_)));
        assert!(matches!(
            ResponseInput::Text("x".into()),
            ResponseInput::Text(_)
        ));
    }
}
