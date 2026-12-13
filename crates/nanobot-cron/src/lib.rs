//! Scheduled jobs.
//!
//! A job is a message to run at a time: every hour, at nine in the morning,
//! once at half past midnight. The job is bound to the chat that created it,
//! so the reply lands where the request came from.
//!
//! The data model and the on-disk format are upstream's `jobs.json`, field for
//! field, so a store written by either implementation is readable by the
//! other. What runs the job is a trait: the cron service knows *when* and
//! *what*, and the gateway — which owns the agent loop and the bus — knows
//! *how*.

pub mod cron;
pub mod schedule;
pub mod service;
pub mod store;
pub mod types;

pub use cron::{CronExpression, CronParseError};
pub use schedule::{ScheduleError, next_run, validate};
pub use service::{CronError, CronExecutor, CronService, CronStatus};
pub use store::{CronStoreFile, StoreError};
pub use types::{
    CronJob, CronJobState, CronPayload, CronRunRecord, CronSchedule, CronStore, PayloadKind,
    RunStatus, ScheduleKind, now_ms,
};
