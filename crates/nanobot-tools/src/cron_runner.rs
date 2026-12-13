//! The cron tool and the runner that executes due jobs.
//!
//! The tool is how the *agent* schedules things — "remind me every morning at
//! nine" becomes a job — and the runner is how those jobs fire. They are two
//! halves of one thing and live together because a job created by one has to
//! be run by the other.

use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::TimeZone;
use nanobot_bus::MessageBus;
use nanobot_cron::{
    CronExecutor, CronJob, CronPayload, CronSchedule, CronService, ScheduleKind, now_ms,
};
use nanobot_types::{InboundMessage, Meta, OutboundMessage};
use serde_json::{Map, Value};

use crate::agent_loop::AgentLoop;
use crate::tool::{Tool, ToolResult};

/// The tool the agent uses to manage scheduled jobs.
pub struct CronTool {
    service: Arc<CronService>,
    /// The timezone a cron expression without one is evaluated in.
    default_timezone: String,
    /// The binding used when there is no turn context.
    ///
    /// The registry is built once and shared, so a new job's binding normally
    /// comes from the turn that asked for it. This is the fallback for a call
    /// outside a turn.
    fallback_binding: JobBinding,
}

/// Where a new job's reply goes.
#[derive(Debug, Clone)]
pub struct JobBinding {
    /// The session the job runs in.
    pub session_key: String,
    /// The channel the reply goes back to.
    pub channel: String,
    /// The chat the reply goes back to.
    pub chat_id: String,
}

impl CronTool {
    /// Builds the tool.
    pub fn new(service: Arc<CronService>, default_timezone: String, binding: JobBinding) -> Self {
        Self {
            service,
            default_timezone,
            fallback_binding: binding,
        }
    }

    /// The binding for a new job.
    ///
    /// The turn's own binding when there is one: a job created in a chat is
    /// bound to that chat, and the reply has to land where the request came
    /// from.
    fn binding(&self) -> JobBinding {
        match crate::context::current() {
            Some(context) => JobBinding {
                session_key: context.session_key,
                channel: context.channel,
                chat_id: context.chat_id,
            },
            None => self.fallback_binding.clone(),
        }
    }

    /// Formats a schedule the way a person reads it.
    fn timing(&self, schedule: &CronSchedule) -> String {
        match schedule.kind {
            ScheduleKind::Cron => {
                let zone = schedule.tz.as_deref().unwrap_or(&self.default_timezone);
                format!(
                    "cron: {} ({zone})",
                    schedule.expr.as_deref().unwrap_or_default()
                )
            }
            ScheduleKind::Every => {
                let seconds = schedule.every_ms.unwrap_or(0) / 1000;
                if seconds % 3600 == 0 && seconds >= 3600 {
                    format!("every {} hour(s)", seconds / 3600)
                } else if seconds % 60 == 0 && seconds >= 60 {
                    format!("every {} minute(s)", seconds / 60)
                } else {
                    format!("every {seconds} second(s)")
                }
            }
            ScheduleKind::At => {
                let at = schedule.at_ms.unwrap_or(0);
                format!("at {}", format_timestamp(at, &self.default_timezone))
            }
        }
    }
}

/// Formats a timestamp in a timezone.
fn format_timestamp(at_ms: i64, timezone: &str) -> String {
    let Some(time) = chrono::DateTime::from_timestamp_millis(at_ms) else {
        return "an unknown time".to_string();
    };
    match chrono_tz::Tz::from_str(timezone) {
        Ok(zone) => time
            .with_timezone(&zone)
            .format("%Y-%m-%d %H:%M %Z")
            .to_string(),
        Err(_) => time.format("%Y-%m-%d %H:%M UTC").to_string(),
    }
}

#[async_trait]
impl Tool for CronTool {
    fn name(&self) -> &str {
        "cron"
    }

    fn description(&self) -> &str {
        "Schedule reminders and recurring tasks. \
         Action-specific parameters: add requires a non-empty message plus one schedule \
         (every_seconds, cron_expr, or at); remove requires job_id; list only needs action."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "description": "Action to perform",
                        "enum": ["add", "list", "remove"]
                    },
                    "name": {
                        "type": "string",
                        "description": "Optional short human-readable label for the job."
                    },
                    "message": {
                        "type": "string",
                        "description": "REQUIRED when action='add'. What the agent should do when the job triggers."
                    },
                    "every_seconds": {
                        "type": "integer",
                        "description": "Interval in seconds, for recurring tasks."
                    },
                    "cron_expr": {
                        "type": "string",
                        "description": "Cron expression like '0 9 * * *', for scheduled tasks."
                    },
                    "tz": {
                        "type": "string",
                        "description": "Optional IANA timezone for cron expressions."
                    },
                    "at": {
                        "type": "string",
                        "description": "ISO datetime for a one-time execution."
                    },
                    "job_id": {
                        "type": "string",
                        "description": "REQUIRED when action='remove'. Obtain it from action='list'."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }))
            .expect("the cron schema is valid")
        })
    }

    fn read_only(&self) -> bool {
        // Listing and removing do not change the world; adding does. The tool
        // as a whole may write, so it is not read-only.
        false
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        match action.as_str() {
            "list" => self.list(),
            "remove" => self.remove(&args),
            "add" => self.add(&args),
            other => ToolResult::err(format!("Unknown action: {other}. Use add, list or remove.")),
        }
    }
}

impl CronTool {
    /// Lists the jobs.
    fn list(&self) -> ToolResult {
        let jobs = self.service.list(false);
        if jobs.is_empty() {
            return ToolResult::ok("No scheduled jobs.");
        }
        let mut lines = vec!["Scheduled jobs:".to_string()];
        for job in jobs {
            let next = job
                .state
                .next_run_at_ms
                .map(|at| format_timestamp(at, &self.default_timezone))
                .unwrap_or_else(|| "not scheduled".to_string());
            lines.push(format!(
                "- {} | {} | {} | next: {next}",
                job.id,
                job.name,
                self.timing(&job.schedule)
            ));
        }
        ToolResult::ok(lines.join("\n"))
    }

    /// Removes a job.
    fn remove(&self, args: &Value) -> ToolResult {
        let Some(job_id) = args.get("job_id").and_then(Value::as_str).map(str::trim) else {
            return ToolResult::err("job_id is required when action='remove'.");
        };
        match self.service.remove(job_id) {
            Ok(true) => ToolResult::ok(format!("Removed job {job_id}.")),
            Ok(false) => ToolResult::err(format!("No job with id {job_id}.")),
            Err(err) => ToolResult::err(err.to_string()),
        }
    }

    /// Adds a job.
    fn add(&self, args: &Value) -> ToolResult {
        let message = args
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if message.is_empty() {
            return ToolResult::err("message is required when action='add'.");
        }

        let schedule = match self.schedule_from(args) {
            Ok(schedule) => schedule,
            Err(message) => return ToolResult::err(message),
        };

        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let mut label: String = message.chars().take(30).collect();
                if message.chars().count() > 30 {
                    label.push('\u{2026}');
                }
                label
            });

        let payload = CronPayload::agent_turn(
            message,
            self.binding().session_key,
            self.binding().channel,
            self.binding().chat_id,
        );

        match self.service.add(&name, schedule, payload) {
            Ok(job) => ToolResult::ok(format!(
                "Scheduled job {} ({}) — {}.",
                job.id,
                job.name,
                self.timing(&job.schedule)
            )),
            Err(err) => ToolResult::err(err.to_string()),
        }
    }

    /// Builds the schedule from the tool's arguments.
    fn schedule_from(&self, args: &Value) -> Result<CronSchedule, String> {
        let every = args.get("every_seconds").and_then(Value::as_u64);
        let expression = args
            .get("cron_expr")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let at = args
            .get("at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let chosen = [every.is_some(), expression.is_some(), at.is_some()]
            .iter()
            .filter(|present| **present)
            .count();
        if chosen == 0 {
            return Err("a schedule is required: every_seconds, cron_expr or at".to_string());
        }
        if chosen > 1 {
            return Err("give exactly one schedule: every_seconds, cron_expr or at".to_string());
        }

        if let Some(seconds) = every {
            if seconds == 0 {
                return Err("every_seconds must be at least one second".to_string());
            }
            return Ok(CronSchedule::every((seconds * 1000) as i64));
        }
        if let Some(expression) = expression {
            let timezone = args
                .get("tz")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| self.default_timezone.clone());
            return Ok(CronSchedule::cron(expression, Some(timezone)));
        }
        let at = at.expect("one schedule was chosen");
        let timestamp = parse_iso(at, &self.default_timezone)?;
        Ok(CronSchedule::at(timestamp))
    }
}

/// Parses an ISO datetime in a timezone.
fn parse_iso(text: &str, timezone: &str) -> Result<i64, String> {
    let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M"))
        .map_err(|_| format!("'{text}' is not an ISO datetime (try 2026-02-12T10:30:00)"))?;
    let zone =
        chrono_tz::Tz::from_str(timezone).map_err(|_| format!("unknown timezone '{timezone}'"))?;
    let local = zone.from_local_datetime(&naive).single().ok_or_else(|| {
        format!("'{text}' does not exist in {timezone} — it is in a daylight saving gap")
    })?;
    Ok(local.timestamp_millis())
}

/// Runs due jobs and publishes their replies.
pub struct CronRunner {
    service: Arc<CronService>,
    agent: AgentLoop,
    bus: MessageBus,
    unified: bool,
}

impl CronRunner {
    /// Builds the runner.
    pub fn new(
        service: Arc<CronService>,
        agent: AgentLoop,
        bus: MessageBus,
        unified: bool,
    ) -> Self {
        Self {
            service,
            agent,
            bus,
            unified,
        }
    }

    /// The service, for the tool and for status.
    pub fn service(&self) -> &Arc<CronService> {
        &self.service
    }
}

#[async_trait]
impl CronExecutor for CronRunner {
    async fn run(&self, job: &CronJob) -> Result<String, String> {
        let Some(session_key) = job.payload.session_key.clone() else {
            return Err("the job is not bound to a session".to_string());
        };
        let Some(channel) = job.payload.origin_channel.clone() else {
            return Err("the job has no channel to reply to".to_string());
        };
        let Some(chat_id) = job.payload.origin_chat_id.clone() else {
            return Err("the job has no chat to reply to".to_string());
        };

        let mut metadata = Meta::new();
        for (key, value) in &job.payload.origin_metadata {
            metadata.insert(key.clone(), value.clone());
        }

        let inbound = InboundMessage {
            channel: channel.clone(),
            sender_id: "cron".to_string(),
            chat_id: chat_id.clone(),
            content: job.payload.message.clone(),
            media: Vec::new(),
            metadata,
            session_key_override: Some(session_key),
            require_existing_session: false,
        };

        let mut sink = nanobot_provider::NullSink;
        let turn = self
            .agent
            .handle(&inbound, &mut sink, self.unified)
            .await
            .map_err(|err| err.to_string())?;

        // The reply goes back to the chat the job was created from. A job whose
        // reply goes nowhere is a job that appears to do nothing.
        self.bus
            .publish_outbound(turn.outbound)
            .map_err(|err| format!("the reply could not be delivered: {err}"))?;
        Ok(turn.result.content)
    }
}

/// Runs the cron service until shutdown.
///
/// Wakes when the next job is due, or every minute when there is nothing to
/// do — the minute tick is what notices a job that was added while the
/// service was idle.
pub async fn run_cron(
    service: Arc<CronService>,
    executor: Arc<dyn CronExecutor>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let changed = service.changes();
    loop {
        if *shutdown.borrow_and_update() {
            return;
        }
        let wait = match service.next_wake_at() {
            Some(at) => {
                let delay = (at - now_ms()).max(0) as u64;
                std::time::Duration::from_millis(delay.min(60_000))
            }
            None => std::time::Duration::from_secs(60),
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            // A job added while the service was idle wakes the runner at once.
            // Without this the new job waits for the next poll — up to a
            // minute — which is a reminder that arrives late.
            _ = changed.notified() => {}
            _ = shutdown.changed() => return,
        }
        if let Err(err) = service.run_due(executor.as_ref(), None).await {
            tracing::warn!(error = %err, "a cron run could not be recorded");
        }
    }
}

/// The reply a job's turn produced, for a caller that wants the text rather
/// than the delivery.
pub fn reply_of(message: &OutboundMessage) -> &str {
    &message.content
}

#[cfg(test)]
mod tests {
    use super::{CronTool, JobBinding, format_timestamp, parse_iso};
    use crate::tool::Tool;
    use nanobot_cron::{CronSchedule, CronService, CronStoreFile};
    use serde_json::json;
    use std::sync::Arc;

    fn tool() -> (CronTool, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = Arc::new(
            CronService::open(CronStoreFile::new(dir.path().join("jobs.json"))).expect("service"),
        );
        let tool = CronTool::new(
            service,
            "UTC".to_string(),
            JobBinding {
                session_key: "telegram:42".to_string(),
                channel: "telegram".to_string(),
                chat_id: "42".to_string(),
            },
        );
        (tool, dir)
    }

    #[tokio::test]
    async fn a_job_is_added_and_listed() {
        let (tool, _dir) = tool();
        let added = tool
            .execute(json!({
                "action": "add",
                "name": "standup",
                "message": "summarise the day",
                "every_seconds": 3600
            }))
            .await;
        assert!(!added.is_error, "{}", added.content);
        assert!(added.content.contains("standup"), "{}", added.content);

        let listed = tool.execute(json!({ "action": "list" })).await;
        assert!(listed.content.contains("standup"), "{}", listed.content);
        assert!(
            listed.content.contains("every 1 hour"),
            "{}",
            listed.content
        );
    }

    #[tokio::test]
    async fn a_job_is_removed() {
        let (tool, _dir) = tool();
        let added = tool
            .execute(json!({
                "action": "add",
                "message": "do a thing",
                "every_seconds": 60
            }))
            .await;
        let id = added
            .content
            .split_whitespace()
            .nth(2)
            .expect("an id")
            .to_string();

        let removed = tool
            .execute(json!({ "action": "remove", "job_id": id }))
            .await;
        assert!(!removed.is_error, "{}", removed.content);
        assert!(
            tool.execute(json!({ "action": "list" }))
                .await
                .content
                .contains("No scheduled")
        );
    }

    #[tokio::test]
    async fn a_job_needs_a_message_and_a_schedule() {
        let (tool, _dir) = tool();
        let no_message = tool
            .execute(json!({ "action": "add", "every_seconds": 60 }))
            .await;
        assert!(no_message.is_error);
        assert!(
            no_message.content.contains("message is required"),
            "{no_message:?}"
        );

        let no_schedule = tool
            .execute(json!({ "action": "add", "message": "x" }))
            .await;
        assert!(no_schedule.is_error);
        assert!(
            no_schedule.content.contains("schedule is required"),
            "{no_schedule:?}"
        );
    }

    #[tokio::test]
    async fn exactly_one_schedule_is_accepted() {
        let (tool, _dir) = tool();
        let both = tool
            .execute(json!({
                "action": "add",
                "message": "x",
                "every_seconds": 60,
                "cron_expr": "0 9 * * *"
            }))
            .await;
        assert!(both.is_error);
        assert!(both.content.contains("exactly one"), "{both:?}");
    }

    #[tokio::test]
    async fn an_unknown_action_is_refused() {
        let (tool, _dir) = tool();
        let result = tool.execute(json!({ "action": "frobnicate" })).await;
        assert!(result.is_error);
        assert!(result.content.contains("Unknown action"), "{result:?}");
    }

    #[tokio::test]
    async fn a_cron_expression_is_accepted_with_a_timezone() {
        let (tool, _dir) = tool();
        let added = tool
            .execute(json!({
                "action": "add",
                "message": "morning briefing",
                "cron_expr": "0 9 * * *",
                "tz": "Europe/Amsterdam"
            }))
            .await;
        assert!(!added.is_error, "{}", added.content);
        assert!(
            added.content.contains("Europe/Amsterdam"),
            "{}",
            added.content
        );
    }

    #[tokio::test]
    async fn an_invalid_cron_expression_is_refused() {
        let (tool, _dir) = tool();
        let added = tool
            .execute(json!({
                "action": "add",
                "message": "x",
                "cron_expr": "not a cron expression"
            }))
            .await;
        assert!(added.is_error);
        assert!(added.content.contains("invalid cron"), "{added:?}");
    }

    #[tokio::test]
    async fn a_one_time_job_is_accepted() {
        let (tool, _dir) = tool();
        let added = tool
            .execute(json!({
                "action": "add",
                "message": "ring the bell",
                "at": "2026-02-12T10:30:00"
            }))
            .await;
        assert!(!added.is_error, "{}", added.content);
        assert!(added.content.contains("2026-02-12"), "{}", added.content);
    }

    #[test]
    fn an_iso_datetime_is_parsed_in_the_default_timezone() {
        // 2026-02-12T10:30:00Z
        let at = parse_iso("2026-02-12T10:30:00", "UTC").expect("parsed");
        assert_eq!(at, 1_770_892_200_000);
    }

    #[test]
    fn an_iso_datetime_is_parsed_in_a_named_timezone() {
        let utc = parse_iso("2026-02-12T10:30:00", "UTC").expect("parsed");
        let tokyo = parse_iso("2026-02-12T10:30:00", "Asia/Tokyo").expect("parsed");
        assert_eq!(utc - tokyo, 9 * 3600 * 1000);
    }

    #[test]
    fn an_iso_datetime_that_is_not_one_is_refused() {
        let error = parse_iso("tomorrow", "UTC").unwrap_err();
        assert!(error.contains("ISO datetime"), "{error}");
    }

    #[test]
    fn a_timestamp_is_formatted_in_its_timezone() {
        let at = 1_770_892_200_000;
        let text = format_timestamp(at, "UTC");
        assert!(text.contains("2026-02-12"), "{text}");
        assert!(text.contains("10:30"), "{text}");
    }

    #[test]
    fn an_unknown_timezone_falls_back_to_utc() {
        let text = format_timestamp(1_770_892_200_000, "Mars/Olympus");
        assert!(text.contains("2026-02-12"), "{text}");
    }

    #[test]
    fn a_schedule_is_described_the_way_a_person_reads_it() {
        let (tool, _dir) = tool();
        assert_eq!(
            tool.timing(&CronSchedule::every(3_600_000)),
            "every 1 hour(s)"
        );
        assert_eq!(
            tool.timing(&CronSchedule::every(60_000)),
            "every 1 minute(s)"
        );
        assert_eq!(
            tool.timing(&CronSchedule::every(90_000)),
            "every 90 second(s)"
        );
    }
}
