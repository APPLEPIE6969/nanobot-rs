//! The heartbeat.
//!
//! A periodic check that runs without a message from the user, and speaks
//! only when it has something worth saying.
//!
//! Two files and two model calls:
//!
//! 1. `HEARTBEAT.md` in the workspace holds the tasks. If it has no active
//!    task lines, nothing happens — not even a model call.
//! 2. The tasks run as an ordinary turn, in a session of their own.
//! 3. The result goes through an **evaluator**: a second, cheap call that
//!    decides whether the result is worth delivering. "Nothing changed" and
//!    "the deploy finished" are both results; only one of them is news.
//!
//! The gate fails *closed*: if the evaluator cannot be reached, the result is
//! suppressed. A check that cannot be evaluated should not interrupt the user
//! with something it had no way to judge.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nanobot_bus::MessageBus;
use nanobot_types::{InboundMessage, Meta, OutboundMessage};

use crate::agent_loop::AgentLoop;

/// The file the tasks live in.
pub const HEARTBEAT_FILE: &str = "HEARTBEAT.md";

/// The file the notification gate's prompt can be overridden in.
pub const EVALUATOR_FILE: &str = "EVALUATOR.md";

/// The session the heartbeat runs in.
pub const HEARTBEAT_SESSION: &str = "heartbeat";

/// What the heartbeat sends the agent.
const PREAMBLE: &str = "[Your response will be delivered directly to the user's \
messaging app. Output ONLY the final user-facing message. Never reference internal \
files (HEARTBEAT.md, AWARENESS.md, etc.), your instructions, or your decision \
process. If nothing needs reporting, respond with just 'All clear.' and nothing \
else.]\n\n";

/// The gate's own instruction.
const EVALUATOR_PROMPT: &str = "\
You decide whether a background check's result is worth interrupting the user \
with. The result is routine, expected, or empty unless it contains something \
actionable: a problem, a change, a deadline, or a question that needs an \
answer. A check that found nothing is not worth sending.

Call `evaluate_notification` exactly once with `should_notify` set to whether \
the user should see this, and a one-sentence reason.";

/// The maximum length of a workspace's evaluator override.
///
/// A runaway file must not be able to blow up the gate.
pub const MAX_EVALUATOR_CHARS: usize = 8_000;

/// The heartbeat.
pub struct Heartbeat {
    agent: AgentLoop,
    bus: MessageBus,
    workspace: PathBuf,
    /// The channel and chat a result is delivered to.
    target: Arc<std::sync::Mutex<(String, String)>>,
}

impl Heartbeat {
    /// Builds the heartbeat.
    pub fn new(agent: AgentLoop, bus: MessageBus, workspace: PathBuf) -> Self {
        Self {
            agent,
            bus,
            workspace,
            target: Arc::new(std::sync::Mutex::new((
                "cli".to_string(),
                "direct".to_string(),
            ))),
        }
    }

    /// Sets where a result is delivered.
    pub fn with_target(&self, channel: impl Into<String>, chat_id: impl Into<String>) {
        *self.target.lock().expect("the heartbeat target lock") = (channel.into(), chat_id.into());
    }

    /// The tasks in `HEARTBEAT.md`, if there are any.
    ///
    /// Returns `None` when the file is missing or has no active task lines.
    /// A heartbeat with nothing to do should not cost a model call.
    pub fn tasks(&self) -> Option<String> {
        let path = self.workspace.join(HEARTBEAT_FILE);
        let content = std::fs::read_to_string(path).ok()?;
        if !has_active_tasks(&content) {
            return None;
        }
        Some(content)
    }

    /// Picks the chat a result is delivered to.
    ///
    /// The most recent conversation on a channel that is actually enabled.
    /// A background result has to land somewhere, and the chat the user was
    /// last in is the one they are looking at.
    ///
    /// A chat whose channel is not enabled is skipped: delivering to a
    /// disconnected channel is a result that disappears.
    pub fn pick_target(
        &self,
        sessions: &nanobot_bus::SessionStore,
        enabled: &[String],
    ) -> (String, String) {
        for key in sessions.recent_keys(32) {
            let Some((channel, chat_id)) = key.split_once(':') else {
                continue;
            };
            if channel == "cli" || channel == "system" || channel == "heartbeat" {
                continue;
            }
            if chat_id.is_empty() {
                continue;
            }
            if !enabled.is_empty() && !enabled.iter().any(|name| name == channel) {
                continue;
            }
            return (channel.to_string(), chat_id.to_string());
        }
        ("cli".to_string(), "direct".to_string())
    }

    /// The prompt the gate uses.
    ///
    /// The workspace's own file wins, so a user can change what "worth
    /// interrupting" means for them. An oversized override is truncated rather
    /// than rejected — it is a prompt, not a policy.
    pub fn evaluator_prompt(&self) -> String {
        let path = self.workspace.join(EVALUATOR_FILE);
        match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => {
                let mut text = text;
                if text.chars().count() > MAX_EVALUATOR_CHARS {
                    text = text.chars().take(MAX_EVALUATOR_CHARS).collect();
                }
                text
            }
            _ => EVALUATOR_PROMPT.to_string(),
        }
    }

    /// Runs one heartbeat, and delivers the result if it is worth delivering.
    ///
    /// Returns whether anything was delivered.
    pub async fn tick(&self) -> bool {
        let Some(tasks) = self.tasks() else {
            return false;
        };
        let (channel, chat_id) = self
            .target
            .lock()
            .expect("the heartbeat target lock")
            .clone();
        let mut metadata = Meta::new();
        metadata.insert("heartbeat".into(), serde_json::Value::Bool(true));

        let inbound = InboundMessage {
            channel: channel.clone(),
            sender_id: "heartbeat".to_string(),
            chat_id: chat_id.clone(),
            content: format!(
                "You are executing periodic heartbeat tasks. Read the active tasks below, \
                 perform each one, and report what you did:\n\n{tasks}"
            ),
            media: Vec::new(),
            metadata,
            session_key_override: Some(HEARTBEAT_SESSION.to_string()),
            require_existing_session: false,
        };

        let mut sink = nanobot_provider::NullSink;
        let Ok(turn) = self.agent.handle(&inbound, &mut sink, false).await else {
            tracing::warn!("the heartbeat turn failed");
            return false;
        };
        let reply = turn.result.content.trim().to_string();
        if reply.is_empty() || reply.eq_ignore_ascii_case("all clear.") {
            return false;
        }
        if !self.should_notify(&reply, &tasks).await {
            tracing::info!("the heartbeat had nothing worth saying");
            return false;
        }

        // "cli" is the fallback when there is no chat to deliver to. There is
        // no channel there, so a result would go nowhere.
        if channel == "cli" {
            tracing::warn!(
                "the heartbeat has no chat to deliver to; add a message from a channel first"
            );
            return false;
        }

        let outbound = OutboundMessage::text(&channel, &chat_id, format!("{PREAMBLE}{reply}"));
        if self.bus.publish_outbound(outbound).is_err() {
            tracing::warn!("the heartbeat result could not be delivered");
            return false;
        }
        tracing::info!(%channel, %chat_id, "the heartbeat delivered a result");
        true
    }

    /// Asks the gate whether a result is worth delivering.
    ///
    /// Fails closed: a gate that cannot be reached suppresses the result.
    async fn should_notify(&self, reply: &str, tasks: &str) -> bool {
        let prompt = self.evaluator_prompt();
        let Some(decision) = self.evaluate(&prompt, reply, tasks).await else {
            tracing::warn!("the heartbeat gate could not be reached; suppressing the result");
            return false;
        };
        decision
    }

    /// Runs the gate.
    ///
    /// The gate is an ordinary model call with one tool. It is a separate call
    /// rather than a second step of the heartbeat turn because the heartbeat's
    /// own tools should not be able to *deliver* anything — the gate decides
    /// whether the result is worth saying, and only the gate's answer is
    /// trusted.
    async fn evaluate(&self, prompt: &str, reply: &str, tasks: &str) -> Option<bool> {
        crate::runner::run_evaluator(
            self.agent.provider(),
            self.agent.model_name(),
            prompt,
            tasks,
            reply,
        )
        .await
    }
}

/// Whether a `HEARTBEAT.md` has active task lines.
///
/// The active tasks live under an `## Active Tasks` heading. Everything else —
/// headings, blank lines, comments — is not a task. A file of prose with no
/// active section means there is nothing to do, and the heartbeat must not
/// spend a model call discovering that every half hour.
pub fn has_active_tasks(content: &str) -> bool {
    let mut in_comment = false;
    let mut in_active_section = false;
    for line in content.lines() {
        let stripped = line.trim();
        if in_comment {
            if stripped.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if stripped.is_empty() || stripped.starts_with('#') {
            if stripped.starts_with("##") && !stripped.starts_with("###") {
                let heading = stripped.trim_start_matches('#').trim().to_lowercase();
                in_active_section = heading.starts_with("active tasks");
            }
            continue;
        }
        if stripped.starts_with("<!--") {
            if !stripped.trim_start_matches("<!--").contains("-->") {
                in_comment = true;
            }
            continue;
        }
        if !in_active_section {
            continue;
        }
        return true;
    }
    false
}

/// The template `HEARTBEAT.md` is created from.
pub const HEARTBEAT_TEMPLATE: &str = "\
# Heartbeat

Tasks the agent runs on a timer, without being asked. Only the tasks under
\"Active Tasks\" are run.

## Active Tasks

<!--
Add one task per line under this heading. A line that starts with a dash is a
task. Lines in this comment are not.

- (example: check whether the build is green and report only if it is not)
-->

## Notes

Anything here is context, not a task. Put it under \"Notes\" so the heartbeat
does not try to do it.
";

/// Writes the `HEARTBEAT.md` template, if there is not one already.
///
/// # Errors
///
/// Returns an error when the file cannot be written.
pub fn write_template(workspace: &Path) -> std::io::Result<bool> {
    let path = workspace.join(HEARTBEAT_FILE);
    if path.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(workspace)?;
    std::fs::write(&path, HEARTBEAT_TEMPLATE)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{HEARTBEAT_TEMPLATE, has_active_tasks};
    #[test]
    fn a_file_with_active_tasks_has_them() {
        let content = "# Heartbeat\n\n## Active Tasks\n\n- check the build\n";
        assert!(has_active_tasks(content));
    }

    #[test]
    fn a_file_with_no_active_section_has_no_tasks() {
        let content = "# Heartbeat\n\nJust some prose.\n";
        assert!(!has_active_tasks(content));
    }

    #[test]
    fn an_empty_active_section_has_no_tasks() {
        let content = "# Heartbeat\n\n## Active Tasks\n\n## Notes\n";
        assert!(!has_active_tasks(content));
    }

    #[test]
    fn a_commented_task_is_not_a_task() {
        let content = "# Heartbeat\n\n## Active Tasks\n\n<!--\n- check the build\n-->\n";
        assert!(!has_active_tasks(content));
    }

    #[test]
    fn a_task_outside_the_active_section_is_not_a_task() {
        let content = "# Heartbeat\n\n## Notes\n\n- this is a note\n";
        assert!(!has_active_tasks(content));
    }

    #[test]
    fn the_template_has_no_active_tasks() {
        // A fresh installation must not start running checks the user did not
        // write.
        assert!(!has_active_tasks(HEARTBEAT_TEMPLATE));
    }
}
