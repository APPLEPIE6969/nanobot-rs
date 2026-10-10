//! Tool definitions, the registry, and the JSON Schema casting and validation
//! that runs before a tool sees its arguments.

pub mod registry;
pub mod runner;
pub mod schema;
pub mod tool;

pub use registry::{ToolRegistry, execute_call};
pub use tool::{SharedTool, Tool, ToolResult, tool_schema};

#[cfg(test)]
mod schema_golden;
