//! The `Tool` trait and its result type.
//!
//! Tool names, parameter schemas and error strings are part of the model
//! contract, so they match the Python original rather than this crate's
//! internal shape. Everything else is ours.

use async_trait::async_trait;
use serde_json::{Map, Value};
use std::sync::Arc;

/// What a tool produced.
///
/// `is_error` is a field rather than a variant because a failed tool call is
/// still *content*: it goes back to the model so the model can react to it,
/// whereas an infrastructure failure aborts the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub content: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

/// A tool the model may call.
///
/// # Concurrency
///
/// The three flags interact, and the defaults are chosen so that a new tool is
/// safe until it says otherwise:
///
/// - `read_only` is side-effect free. Defaults to `false`.
/// - `exclusive` must run alone even when concurrency is on. Defaults to `false`.
/// - `concurrency_safe` may share a batch with other concurrency-safe tools.
///   Defaults to `read_only && !exclusive`.
///
/// A tool that writes must either declare `read_only = false` (the default) or
/// set `exclusive = true`. There is no way for a writing tool to be batched by
/// accident, because the safe default is not safe.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Model-facing name. Unique within a registry; this is the contract.
    fn name(&self) -> &str;

    fn description(&self) -> &str;

    /// JSON Schema for the parameters object.
    ///
    /// A full schema, not a bare properties map: `cast_params` and
    /// `validate_params` read `type` and `properties` from it, and a bare map
    /// would silently validate nothing.
    fn parameters(&self) -> &Map<String, Value>;

    fn read_only(&self) -> bool {
        false
    }

    fn exclusive(&self) -> bool {
        false
    }

    /// Defaults to read-only and not exclusive. Overriding this without a
    /// reason is how two writers end up in one batch.
    fn concurrency_safe(&self) -> bool {
        self.read_only() && !self.exclusive()
    }

    /// Runs the tool. Arguments have already been cast and validated.
    async fn execute(&self, args: Value) -> ToolResult;
}

pub type SharedTool = Arc<dyn Tool>;

/// The JSON Schema advertised to the provider.
///
/// Passed through as-is rather than re-wrapped. Adding `additionalProperties:
/// false` here would silently override a tool that deliberately accepts extras,
/// and would disagree with the schema the tool actually validates against.
pub fn tool_schema(tool: &dyn Tool) -> Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": tool.name(),
            "description": tool.description(),
            "parameters": tool.parameters(),
        }
    })
}
