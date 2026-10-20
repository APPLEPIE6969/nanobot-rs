//! Shared value types for the bus: inbound and outbound messages.
//!
//! Field names are a wire contract with channels and providers, so they
//! serialize in snake_case exactly like upstream `nanobot/bus/events.py`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Metadata bag carried alongside a message.
///
/// Channels attach transport-specific hints here (Telegram thread ids, Discord
/// reply targets, WebUI pane state). The agent treats it as opaque, so new keys
/// must not break older readers.
pub type Meta = serde_json::Map<String, Value>;

/// A message arriving from a channel into the agent loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboundMessage {
    /// Channel name, e.g. `telegram`.
    pub channel: String,
    /// Identity of the sender as recorded by the transport.
    pub sender_id: String,
    /// Chat/room the message arrived in.
    pub chat_id: String,
    /// Message text.
    pub content: String,
    /// Attached media paths or references, already downloaded by the channel.
    #[serde(default)]
    pub media: Vec<String>,
    /// Transport metadata. Always present in practice; defaulted for robustness.
    #[serde(default)]
    pub metadata: Meta,
    /// Overrides the session key the loop would otherwise derive.
    ///
    /// Used by channels that scope a session more narrowly than
    /// `<channel>:<chat_id>` (for example a per-thread session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key_override: Option<String>,
    /// When true, the loop must route to an existing session or reject the
    /// message rather than creating one.
    #[serde(default)]
    pub require_existing_session: bool,
}

impl InboundMessage {
    /// Reads a metadata key as a string. Returns `None` for absent or non-string values.
    pub fn meta_str(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).and_then(Value::as_str)
    }

    /// Reads a metadata key as a boolean, treating absent keys as `false`.
    pub fn meta_bool(&self, key: &str) -> bool {
        self.metadata
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

/// Metadata key marking a message as a direct message rather than group traffic.
pub const INBOUND_META_IS_DM: &str = "is_dm";

/// Metadata key carrying a pairing code back to the client that requested it.
pub const PAIRING_CODE_META_KEY: &str = "pairing_code";

/// Metadata key set on replies to a `/pairing` command so the channel can
/// render the approval flow.
pub const PAIRING_COMMAND_META_KEY: &str = "pairing_command";

/// Metadata key asking the channel to render the payload as plain text rather
/// than as markdown.
pub const RENDER_AS_TEXT: &str = "render_as";

/// A message produced by the agent loop for delivery through a channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboundMessage {
    /// Target channel name.
    pub channel: String,
    /// Target chat/room.
    pub chat_id: String,
    /// Message text.
    pub content: String,
    /// Transport metadata. Empty map is omitted on the wire.
    #[serde(default, skip_serializing_if = "Meta::is_empty")]
    pub metadata: Meta,
    /// Stream correlation id. Channels should key streaming buffers by this
    /// rather than by `chat_id` alone, so concurrent streams in one chat do not
    /// interleave.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    /// True while a reply is still being generated.
    ///
    /// Partial messages are progress, not content: a channel must edit the
    /// existing message rather than post a new one per delta, or a single
    /// answer turns into a dozen. Always false on a completed reply, so a
    /// consumer that ignores this field behaves correctly for non-streaming
    /// transports.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
}

impl OutboundMessage {
    /// Builds a plain-text outbound message with no metadata.
    pub fn text(
        channel: impl Into<String>,
        chat_id: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            channel: channel.into(),
            chat_id: chat_id.into(),
            content: content.into(),
            metadata: Meta::new(),
            stream_id: None,
            partial: false,
        }
    }

    /// Returns a copy marked as still in progress.
    pub fn as_partial(mut self) -> Self {
        self.partial = true;
        self
    }

    /// Returns a copy marked for plain-text rendering.
    pub fn as_plain_text(mut self) -> Self {
        self.metadata
            .insert(RENDER_AS_TEXT.into(), Value::String("text".into()));
        self
    }
}

/// Metadata key carrying a job identifier for scheduled automations.
pub const CRON_DELIVERY_META_KEY: &str = "cron_job_id";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inbound_round_trips_with_snake_case_keys() {
        let msg = InboundMessage {
            channel: "telegram".into(),
            sender_id: "12345".into(),
            chat_id: "12345".into(),
            content: "Hello!".into(),
            media: vec![],
            metadata: Meta::new(),
            session_key_override: None,
            require_existing_session: false,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["sender_id"], "12345");
        assert_eq!(json["require_existing_session"], false);

        let back: InboundMessage = serde_json::from_value(json).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn inbound_tolerates_missing_optional_fields() {
        // Channels and persisted sessions may omit defaults.
        let msg: InboundMessage = serde_json::from_value(json!({
            "channel": "discord",
            "sender_id": "u1",
            "chat_id": "c1",
            "content": "hi"
        }))
        .unwrap();
        assert!(msg.media.is_empty());
        assert!(msg.metadata.is_empty());
        assert_eq!(msg.session_key_override, None);
    }

    #[test]
    fn outbound_omits_empty_metadata_and_null_stream_id() {
        let msg = OutboundMessage::text("telegram", "1", "pong");
        let json = serde_json::to_value(&msg).unwrap();
        assert!(json.get("metadata").is_none());
        assert!(json.get("stream_id").is_none());
    }

    #[test]
    fn outbound_as_plain_text_sets_render_marker() {
        let msg = OutboundMessage::text("slack", "C1", "hello").as_plain_text();
        assert_eq!(msg.metadata[RENDER_AS_TEXT], json!("text"));
    }

    #[test]
    fn meta_accessors_are_type_safe() {
        let msg = InboundMessage {
            channel: "websocket".into(),
            sender_id: "s".into(),
            chat_id: "c".into(),
            content: String::new(),
            media: vec![],
            metadata: Meta::from_iter([
                ("name".to_string(), json!("bob")),
                ("count".to_string(), json!(3)),
                ("stream".to_string(), json!(true)),
            ]),
            session_key_override: None,
            require_existing_session: false,
        };
        assert_eq!(msg.meta_str("name"), Some("bob"));
        // A number must not be coerced into a string.
        assert_eq!(msg.meta_str("count"), None);
        // Nor into a bool: a non-bool value reads as absent rather than guessing.
        assert!(!msg.meta_bool("count"));
        assert!(!msg.meta_bool("absent"));
        assert!(!msg.meta_bool("name"));
        assert!(msg.meta_bool("stream"));
    }
    #[test]
    fn a_message_can_be_marked_as_still_in_progress() {
        // A partial is an edit of the message the stream already opened, not a
        // new message. The flag is what tells the channel which.
        let message = OutboundMessage::text("telegram", "1", "hi");
        assert!(!message.partial);
        let partial = message.clone().as_partial();
        assert!(partial.partial);
        // The original is untouched.
        assert!(!message.partial);
    }
}
