//! The cron data model.
//!
//! The on-disk shape is upstream's `jobs.json`, field for field: a job has an
//! id, a name, a schedule, a payload, a state and two timestamps. The field
//! names are camelCase, and the snake_case spellings are accepted on the way
//! in, because upstream's own loader accepts both.
//!
//! One oddity is preserved on purpose: `payload.kind` is written in
//! snake_case (`agent_turn`) while every other field is camelCase. It is
//! upstream's format, and a config written by one implementation has to be
//! readable by the other.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// When a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleKind {
    /// Once, at a fixed time.
    At,
    /// Repeatedly, on an interval.
    Every,
    /// On a cron expression.
    Cron,
}

impl ScheduleKind {
    /// The name as it is written.
    pub fn as_str(self) -> &'static str {
        match self {
            ScheduleKind::At => "at",
            ScheduleKind::Every => "every",
            ScheduleKind::Cron => "cron",
        }
    }
}

/// A job's schedule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronSchedule {
    /// Which kind of schedule this is.
    pub kind: ScheduleKind,
    /// For [`ScheduleKind::At`]: the time to run, in milliseconds since the
    /// epoch.
    #[serde(default, alias = "at_ms")]
    pub at_ms: Option<i64>,
    /// For [`ScheduleKind::Every`]: the interval, in milliseconds.
    #[serde(default, alias = "every_ms")]
    pub every_ms: Option<i64>,
    /// For [`ScheduleKind::Cron`]: the cron expression.
    #[serde(default)]
    pub expr: Option<String>,
    /// The IANA timezone a cron expression is evaluated in.
    #[serde(default)]
    pub tz: Option<String>,
}

impl Default for CronSchedule {
    fn default() -> Self {
        Self {
            kind: ScheduleKind::Every,
            at_ms: None,
            every_ms: None,
            expr: None,
            tz: None,
        }
    }
}

impl CronSchedule {
    /// A one-shot schedule.
    pub fn at(at_ms: i64) -> Self {
        Self {
            kind: ScheduleKind::At,
            at_ms: Some(at_ms),
            ..Default::default()
        }
    }

    /// An interval schedule.
    pub fn every(every_ms: i64) -> Self {
        Self {
            kind: ScheduleKind::Every,
            every_ms: Some(every_ms),
            ..Default::default()
        }
    }

    /// A cron schedule, in the given timezone.
    pub fn cron(expr: impl Into<String>, tz: Option<String>) -> Self {
        Self {
            kind: ScheduleKind::Cron,
            expr: Some(expr.into()),
            tz,
            ..Default::default()
        }
    }
}

/// What a job does when it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PayloadKind {
    /// Run an agent turn with the payload's message.
    #[default]
    #[serde(rename = "agent_turn", alias = "agentTurn")]
    AgentTurn,
    /// Raise an internal event.
    #[serde(rename = "system_event", alias = "systemEvent")]
    SystemEvent,
}

/// A job's payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronPayload {
    /// What kind of payload this is.
    #[serde(default)]
    pub kind: PayloadKind,
    /// The message to send.
    #[serde(default)]
    pub message: String,
    /// Whether to deliver the reply.
    ///
    /// Legacy: a job created before session binding stored its target here.
    /// New jobs are bound to a session instead.
    #[serde(default)]
    pub deliver: bool,
    /// Legacy delivery channel.
    #[serde(default)]
    pub channel: Option<String>,
    /// Legacy delivery target.
    #[serde(default)]
    pub to: Option<String>,
    /// Legacy delivery metadata.
    #[serde(default, alias = "channel_meta")]
    pub channel_meta: Map<String, Value>,
    /// The session the job runs in.
    #[serde(default, alias = "session_key")]
    pub session_key: Option<String>,
    /// The channel the reply goes back to.
    #[serde(default, alias = "origin_channel")]
    pub origin_channel: Option<String>,
    /// The chat the reply goes back to.
    #[serde(default, alias = "origin_chat_id")]
    pub origin_chat_id: Option<String>,
    /// The metadata carried with the job's turn.
    #[serde(default, alias = "origin_metadata")]
    pub origin_metadata: Map<String, Value>,
}

impl Default for CronPayload {
    fn default() -> Self {
        Self {
            kind: PayloadKind::AgentTurn,
            message: String::new(),
            deliver: false,
            channel: None,
            to: None,
            channel_meta: Map::new(),
            session_key: None,
            origin_channel: None,
            origin_chat_id: None,
            origin_metadata: Map::new(),
        }
    }
}

impl CronPayload {
    /// A payload that runs a message in a session and replies to a chat.
    pub fn agent_turn(
        message: impl Into<String>,
        session_key: impl Into<String>,
        origin_channel: impl Into<String>,
        origin_chat_id: impl Into<String>,
    ) -> Self {
        Self {
            message: message.into(),
            session_key: Some(session_key.into()),
            origin_channel: Some(origin_channel.into()),
            origin_chat_id: Some(origin_chat_id.into()),
            ..Default::default()
        }
    }
}

/// How one run went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    /// It worked.
    Ok,
    /// It failed.
    Error,
    /// It was deliberately not run.
    Skipped,
}

/// One execution record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronRunRecord {
    /// When the run started, in milliseconds since the epoch.
    pub run_at_ms: i64,
    /// How it went.
    pub status: RunStatus,
    /// How long it took.
    #[serde(default, alias = "duration_ms")]
    pub duration_ms: i64,
    /// Why it failed.
    #[serde(default)]
    pub error: Option<String>,
    /// A unique id for the run.
    #[serde(default, alias = "run_id")]
    pub run_id: Option<String>,
}

impl CronRunRecord {
    /// A successful run.
    pub fn ok(run_at_ms: i64, duration_ms: i64) -> Self {
        Self {
            run_at_ms,
            status: RunStatus::Ok,
            duration_ms,
            error: None,
            run_id: Some(new_run_id()),
        }
    }

    /// A failed run.
    pub fn error(run_at_ms: i64, duration_ms: i64, error: impl Into<String>) -> Self {
        Self {
            run_at_ms,
            status: RunStatus::Error,
            duration_ms,
            error: Some(error.into()),
            run_id: Some(new_run_id()),
        }
    }
}

/// A job's runtime state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronJobState {
    /// When the job runs next.
    #[serde(default, alias = "next_run_at_ms")]
    pub next_run_at_ms: Option<i64>,
    /// When the job last ran.
    #[serde(default, alias = "last_run_at_ms")]
    pub last_run_at_ms: Option<i64>,
    /// How the last run went.
    #[serde(default, alias = "last_status")]
    pub last_status: Option<RunStatus>,
    /// Why the last run failed.
    #[serde(default, alias = "last_error")]
    pub last_error: Option<String>,
    /// The recent runs.
    #[serde(default, alias = "run_history")]
    pub run_history: Vec<CronRunRecord>,
}

/// A scheduled job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronJob {
    /// The job's id.
    pub id: String,
    /// The job's name.
    pub name: String,
    /// Whether the job runs.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When the job runs.
    #[serde(default)]
    pub schedule: CronSchedule,
    /// What the job does.
    #[serde(default)]
    pub payload: CronPayload,
    /// The job's runtime state.
    #[serde(default)]
    pub state: CronJobState,
    /// When the job was created.
    #[serde(default, alias = "created_at_ms")]
    pub created_at_ms: i64,
    /// When the job was last changed.
    #[serde(default, alias = "updated_at_ms")]
    pub updated_at_ms: i64,
    /// Whether the job is removed after it runs once.
    #[serde(default, alias = "delete_after_run")]
    pub delete_after_run: bool,
}

fn default_true() -> bool {
    true
}

impl CronJob {
    /// A new job with an id and a name.
    pub fn new(name: impl Into<String>, schedule: CronSchedule, payload: CronPayload) -> Self {
        let now = now_ms();
        Self {
            id: new_job_id(),
            name: name.into(),
            enabled: true,
            schedule,
            payload,
            state: CronJobState::default(),
            created_at_ms: now,
            updated_at_ms: now,
            delete_after_run: false,
        }
    }
}

/// The whole store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CronStore {
    /// The format version.
    #[serde(default = "default_version")]
    pub version: u32,
    /// The jobs.
    #[serde(default)]
    pub jobs: Vec<CronJob>,
}

fn default_version() -> u32 {
    1
}

impl Default for CronStore {
    fn default() -> Self {
        Self {
            version: default_version(),
            jobs: Vec::new(),
        }
    }
}

/// A unique id for a job.
fn new_job_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// A unique id for a run.
fn new_run_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// The current time, in milliseconds since the epoch.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::{
        CronJob, CronPayload, CronSchedule, CronStore, PayloadKind, RunStatus, ScheduleKind,
    };

    #[test]
    fn a_job_round_trips_through_json() {
        let job = CronJob::new(
            "nightly",
            CronSchedule::cron("0 9 * * *", Some("Europe/Amsterdam".into())),
            CronPayload::agent_turn("check the mail", "telegram:42", "telegram", "42"),
        );
        let text = serde_json::to_string(&job).expect("serialise");
        let back: CronJob = serde_json::from_str(&text).expect("parse");
        assert_eq!(job, back);
    }

    #[test]
    fn the_written_shape_is_upstreams() {
        // The field names are a contract: a `jobs.json` written here has to be
        // readable by upstream, and the other way round.
        let job = CronJob::new(
            "nightly",
            CronSchedule::every(3_600_000),
            CronPayload::agent_turn("check", "telegram:42", "telegram", "42"),
        );
        let value = serde_json::to_value(&job).expect("serialise");

        assert_eq!(value["schedule"]["kind"], "every");
        assert_eq!(value["schedule"]["everyMs"], 3_600_000);
        assert_eq!(value["payload"]["kind"], "agent_turn");
        assert_eq!(value["payload"]["sessionKey"], "telegram:42");
        assert_eq!(value["payload"]["originChannel"], "telegram");
        assert_eq!(value["payload"]["originChatId"], "42");
        assert_eq!(value["state"]["nextRunAtMs"], serde_json::Value::Null);
        assert_eq!(value["deleteAfterRun"], false);
    }

    #[test]
    fn the_snake_case_spelling_is_accepted() {
        // Upstream's loader accepts both spellings, so this one does too.
        let text = r#"{
            "id": "abc",
            "name": "job",
            "schedule": {"kind": "every", "every_ms": 1000},
            "payload": {"kind": "agent_turn", "message": "hi", "session_key": "s"},
            "state": {"next_run_at_ms": 5, "last_status": "ok"},
            "created_at_ms": 1,
            "updated_at_ms": 2,
            "delete_after_run": true
        }"#;
        let job: CronJob = serde_json::from_str(text).expect("parse");
        assert_eq!(job.schedule.every_ms, Some(1000));
        assert_eq!(job.payload.session_key.as_deref(), Some("s"));
        assert_eq!(job.state.next_run_at_ms, Some(5));
        assert_eq!(job.state.last_status, Some(RunStatus::Ok));
        assert!(job.delete_after_run);
    }

    #[test]
    fn a_store_round_trips() {
        let store = CronStore {
            version: 1,
            jobs: vec![CronJob::new(
                "one",
                CronSchedule::every(1000),
                CronPayload::default(),
            )],
        };
        let text = serde_json::to_string(&store).expect("serialise");
        let back: CronStore = serde_json::from_str(&text).expect("parse");
        assert_eq!(store, back);
    }

    #[test]
    fn the_payload_kind_is_written_in_snake_case() {
        // Upstream writes `agent_turn` here and camelCase everywhere else. It
        // is odd, and it is the format.
        let payload = CronPayload::default();
        let value = serde_json::to_value(&payload).expect("serialise");
        assert_eq!(value["kind"], "agent_turn");
        assert_eq!(payload.kind, PayloadKind::AgentTurn);
        assert_eq!(ScheduleKind::Every.as_str(), "every");
    }
}
