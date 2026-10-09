//! Shared value types for nanobot-rs.
//!
//! This crate holds the types that cross crate boundaries: the content model
//! providers translate to and from, bus events, error taxonomies, and token
//! accounting. It depends on nothing else in the workspace, so every other
//! crate may depend on it without creating a cycle.

pub mod bus;
pub mod content;
pub mod error;
pub mod usage;

pub use bus::{
    CRON_DELIVERY_META_KEY, INBOUND_META_IS_DM, InboundMessage, Meta, OutboundMessage,
    PAIRING_CODE_META_KEY, PAIRING_COMMAND_META_KEY, RENDER_AS_TEXT,
};
pub use content::{ContentBlock, Message, Role};
pub use error::{ChannelError, ConfigError, ProviderError, ToolError};
pub use usage::LlmUsage;
