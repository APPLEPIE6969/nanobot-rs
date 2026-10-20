//! Provider-independent content model for messages sent to and received from LLMs.
//!
//! Anthropic and OpenAI describe message content differently, so provider
//! adapters translate between these blocks and their own wire format. Keeping a
//! neutral representation here means tools, the context builder, and session
//! persistence never need to know which provider is active.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One block of message content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text.
    Text {
        /// The text itself.
        text: String,
    },
    /// An image, either inline base64 or referenced by URL.
    Image {
        /// MIME type, e.g. `image/png`.
        media_type: String,
        /// Base64 payload without a data-URI prefix.
        data: Option<String>,
        /// Remote URL, when the image is not inlined.
        url: Option<String>,
    },
    /// A model request to invoke a tool.
    ToolUse {
        /// Provider-assigned id, echoed back with the result.
        id: String,
        /// Registered tool name.
        name: String,
        /// Arguments as the model supplied them, before casting or validation.
        input: Value,
    },
    /// The outcome of a tool invocation.
    ToolResult {
        /// The `id` of the corresponding `ToolUse`.
        tool_use_id: String,
        /// Textual result payload.
        content: String,
        /// Whether the tool reported failure.
        #[serde(default)]
        is_error: bool,
    },
    /// Model reasoning/thinking content, rendered as a subordinate trace.
    Thinking {
        /// The reasoning text.
        thinking: String,
        /// Provider signature for multi-turn thinking continuity, when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
}

impl ContentBlock {
    /// Builds a text block.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// Builds a tool-use block.
    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    /// Builds a successful tool-result block.
    pub fn tool_result(tool_use_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: content.into(),
            is_error: false,
        }
    }

    /// Builds a failed tool-result block.
    pub fn tool_error(tool_use_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: content.into(),
            is_error: true,
        }
    }

    /// Returns the text of a `Text` block, or `None` for other variants.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            _ => None,
        }
    }

    /// Whether this is a `ToolResult` that reported failure.
    pub fn is_error(&self) -> bool {
        matches!(self, Self::ToolResult { is_error: true, .. })
    }

    /// Collects every text and thinking block into one string.
    ///
    /// Provider adapters need a single string for system prompts and for
    /// providers that do not support structured content.
    pub fn flatten_text(&self) -> String {
        match self {
            Self::Text { text } => text.clone(),
            Self::Thinking { thinking, .. } => thinking.clone(),
            _ => String::new(),
        }
    }
}

/// Author of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Instructions that frame the conversation.
    System,
    /// Input from the user.
    User,
    /// Model output.
    Assistant,
    /// Observation returned by a tool.
    Tool,
}

/// One message in a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Who authored it.
    pub role: Role,
    /// Structured content.
    pub content: Vec<ContentBlock>,
}

impl Message {
    /// Builds a system message with a single text block.
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: vec![ContentBlock::text(text)],
        }
    }

    /// Builds a user message with a single text block.
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::text(text)],
        }
    }

    /// Builds an assistant message with a single text block.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentBlock::text(text)],
        }
    }

    /// Concatenates all text-bearing blocks. Empty when the message has none.
    pub fn text(&self) -> String {
        let parts: Vec<String> = self
            .content
            .iter()
            .map(ContentBlock::flatten_text)
            .filter(|s| !s.is_empty())
            .collect();
        parts.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_block_tagged_with_type() {
        let block = ContentBlock::text("hi");
        assert_eq!(
            serde_json::to_value(&block).unwrap(),
            json!({"type":"text","text":"hi"})
        );
    }

    #[test]
    fn tool_result_defaults_is_error_false_when_absent() {
        let block: ContentBlock =
            serde_json::from_value(json!({"type":"tool_result","tool_use_id":"t1","content":"ok"}))
                .unwrap();
        assert!(!block.is_error());
    }

    #[test]
    fn tool_error_sets_flag() {
        assert!(ContentBlock::tool_error("t1", "boom").is_error());
    }

    #[test]
    fn message_round_trips() {
        let msg = Message {
            role: Role::User,
            content: vec![
                ContentBlock::text("a"),
                ContentBlock::tool_result("t1", "r"),
            ],
        };
        let back: Message = serde_json::from_value(serde_json::to_value(&msg).unwrap()).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn text_concatenates_and_skips_non_text_blocks() {
        let msg = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::text("one"),
                ContentBlock::tool_use("t1", "read_file", json!({})),
                ContentBlock::text("two"),
            ],
        };
        assert_eq!(msg.text(), "one\ntwo");
    }

    #[test]
    fn as_text_returns_none_for_non_text() {
        assert_eq!(ContentBlock::tool_error("t", "x").as_text(), None);
    }
    #[test]
    fn only_a_text_block_is_text() {
        let block = ContentBlock::Text {
            text: "hello".into(),
        };
        assert_eq!(block.as_text(), Some("hello"));
        // A thinking block is not text, even though it carries words.
        let thinking = ContentBlock::Thinking {
            thinking: "hmm".into(),
            signature: None,
        };
        assert_eq!(thinking.as_text(), None);
    }

    #[test]
    fn flattening_gathers_text_and_thinking() {
        // Adapters need one string for a system prompt and for providers that
        // do not support structured content.
        let block = ContentBlock::Thinking {
            thinking: "pondering".into(),
            signature: None,
        };
        assert_eq!(block.flatten_text(), "pondering");
        let text = ContentBlock::Text {
            text: "hello".into(),
        };
        assert_eq!(text.flatten_text(), "hello");
        // A tool result is not prose and flattens to nothing.
        let result = ContentBlock::ToolResult {
            tool_use_id: "t".into(),
            content: "the file".into(),
            is_error: false,
        };
        assert_eq!(result.flatten_text(), "");
    }
}
