//! Tool definitions, the registry, the agent loop, and the JSON Schema casting
//! and validation that runs before a tool sees its arguments.

pub mod agent_loop;
pub mod commands;
pub mod compaction;
pub mod context;
pub mod cron_runner;
pub mod exec;
pub mod filesystem;
pub mod gateway;
pub mod heartbeat;
pub mod html;
pub mod markdown;
pub mod policy;
pub mod prompts;
pub mod registry;
pub mod runner;
pub mod schema;
pub mod skills;
pub mod streaming;
pub mod telegram;
pub mod telegram_channel;
pub mod tool;
pub mod transcription;
pub mod triggers;
pub mod web;
pub mod write;

pub use agent_loop::{
    AgentLoop, LoopConfig, LoopError, TurnOutcome, shared_tools, shared_tools_with_cron,
    shared_tools_with_cron_and,
};
pub use cron_runner::{CronRunner, CronTool, JobBinding};
pub use filesystem::read_only_tools;
pub use gateway::{Gateway, GatewayError, ShutdownHandle};
pub use heartbeat::Heartbeat;
pub use markdown::to_telegram_html;
pub use policy::ToolPolicy;
pub use prompts::{PromptContext, build_system_prompt};
pub use registry::{ToolCall, ToolRegistry, execute_call, execute_tool_calls};
pub use runner::{AgentRunResult, AgentRunSpec, RunStopReason};
pub use skills::SkillTool;
pub use streaming::{STREAM_INTERVAL, StreamPublisher};
pub use telegram_channel::{TelegramChannel, TelegramConfig};
pub use tool::{SharedTool, Tool, ToolResult, tool_schema};
pub use triggers::{Trigger, TriggerStore};
pub use web::{WebFetch, WebSearch};
pub use write::write_tools;

#[cfg(test)]
mod schema_golden;
