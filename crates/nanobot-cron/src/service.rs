//! The cron service.
//!
//! Owns the jobs, decides when they are due, and runs them.
//!
//! Two decisions shape it:
//!
//! - **The store is authoritative.** A job that exists only in memory is a
//!   job that vanishes when the process restarts, and a scheduled job that
//!   silently stops is worse than one that never existed.
//! - **A failed run does not stop the schedule.** The failure is recorded and
//!   the next run is computed as usual. A job that raises an error every time
//!   should keep trying; one that has been removed should not keep firing.

use std::sync::Arc;

use crate::schedule::{self, ScheduleError};
use crate::store::{CronStoreFile, StoreError};
use crate::types::{
    CronJob, CronJobState, CronPayload, CronRunRecord, CronSchedule, CronStore, RunStatus, now_ms,
};

/// How many run records a job keeps.
///
/// Bounded: a job that runs every minute for a year would otherwise write
/// half a million records into its own state.
pub const MAX_RUN_HISTORY: usize = 20;

/// Why a cron operation failed.
#[derive(Debug, thiserror::Error)]
pub enum CronError {
    /// The schedule could not be used.
    #[error("{0}")]
    Schedule(#[from] ScheduleError),
    /// The store could not be read or written.
    #[error("{0}")]
    Store(#[from] StoreError),
    /// No job has that id.
    #[error("no cron job with id '{0}'")]
    NotFound(String),
    /// The job's name is empty.
    #[error("a cron job needs a name")]
    MissingName,
}

/// Runs a job's turn.
///
/// Implemented by the gateway, which owns the agent loop and the bus. The
/// cron service knows *when* a job runs and *what* it says; it does not know
/// how to run a turn.
#[async_trait::async_trait]
pub trait CronExecutor: Send + Sync {
    /// Runs the job and returns the reply.
    ///
    /// # Errors
    ///
    /// Returns the reason the run failed.
    async fn run(&self, job: &CronJob) -> Result<String, String>;
}

/// The cron service.
pub struct CronService {
    store: CronStoreFile,
    jobs: Arc<std::sync::Mutex<CronStore>>,
    /// Woken when the jobs change.
    ///
    /// Without this a job added while the runner is idle waits for the next
    /// poll — up to a minute — before it is noticed. A reminder that arrives a
    /// minute late is still late, but a reminder that arrives *never* because
    /// the runner was asleep when it was added is a broken feature.
    changed: Arc<tokio::sync::Notify>,
}

impl CronService {
    /// Opens the service on a store.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read.
    pub fn open(store: CronStoreFile) -> Result<Self, CronError> {
        let jobs = store.load()?;
        Ok(Self {
            store,
            jobs: Arc::new(std::sync::Mutex::new(jobs)),
            changed: Arc::new(tokio::sync::Notify::new()),
        })
    }

    /// A handle the runner waits on.
    pub fn changes(&self) -> Arc<tokio::sync::Notify> {
        self.changed.clone()
    }

    /// Wakes the runner.
    fn notify(&self) {
        // `notify_one` stores a permit when nobody is waiting, so a change
        // made between two waits is not lost.
        self.changed.notify_one();
    }

    /// The jobs, newest state included.
    pub fn list(&self, include_disabled: bool) -> Vec<CronJob> {
        let store = self.jobs.lock().expect("the cron store lock");
        store
            .jobs
            .iter()
            .filter(|job| include_disabled || job.enabled)
            .cloned()
            .collect()
    }

    /// One job by id.
    pub fn get(&self, id: &str) -> Option<CronJob> {
        let store = self.jobs.lock().expect("the cron store lock");
        store.jobs.iter().find(|job| job.id == id).cloned()
    }

    /// Adds a job.
    ///
    /// # Errors
    ///
    /// Returns [`CronError::Schedule`] when the schedule is not usable, and
    /// [`CronError::Store`] when the store cannot be written.
    pub fn add(
        &self,
        name: &str,
        schedule: CronSchedule,
        payload: CronPayload,
    ) -> Result<CronJob, CronError> {
        if name.trim().is_empty() {
            return Err(CronError::MissingName);
        }
        schedule::validate(&schedule)?;
        let now = now_ms();
        let mut job = CronJob::new(name.trim(), schedule, payload);
        job.state.next_run_at_ms = schedule::next_run(&job.schedule, now);

        {
            let mut store = self.jobs.lock().expect("the cron store lock");
            store.jobs.push(job.clone());
        }
        self.persist()?;
        self.notify();
        Ok(job)
    }

    /// Removes a job.
    ///
    /// # Errors
    ///
    /// Returns [`CronError::Store`] when the store cannot be written.
    pub fn remove(&self, id: &str) -> Result<bool, CronError> {
        let removed = {
            let mut store = self.jobs.lock().expect("the cron store lock");
            let before = store.jobs.len();
            store.jobs.retain(|job| job.id != id);
            before != store.jobs.len()
        };
        if removed {
            self.persist()?;
            self.notify();
        }
        Ok(removed)
    }

    /// Enables or disables a job.
    ///
    /// # Errors
    ///
    /// Returns [`CronError::NotFound`] when there is no such job, and
    /// [`CronError::Store`] when the store cannot be written.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<CronJob, CronError> {
        let job = {
            let mut store = self.jobs.lock().expect("the cron store lock");
            let job = store
                .jobs
                .iter_mut()
                .find(|job| job.id == id)
                .ok_or_else(|| CronError::NotFound(id.to_string()))?;
            job.enabled = enabled;
            job.updated_at_ms = now_ms();
            job.state.next_run_at_ms = if enabled {
                schedule::next_run(&job.schedule, now_ms())
            } else {
                None
            };
            job.clone()
        };
        self.persist()?;
        self.notify();
        Ok(job)
    }

    /// Replaces a job's schedule.
    ///
    /// # Errors
    ///
    /// Returns [`CronError::NotFound`] when there is no such job,
    /// [`CronError::Schedule`] when the schedule is not usable, and
    /// [`CronError::Store`] when the store cannot be written.
    pub fn set_schedule(&self, id: &str, schedule: CronSchedule) -> Result<CronJob, CronError> {
        schedule::validate(&schedule)?;
        let job = {
            let mut store = self.jobs.lock().expect("the cron store lock");
            let job = store
                .jobs
                .iter_mut()
                .find(|job| job.id == id)
                .ok_or_else(|| CronError::NotFound(id.to_string()))?;
            job.schedule = schedule;
            job.updated_at_ms = now_ms();
            job.state.next_run_at_ms = schedule::next_run(&job.schedule, now_ms());
            job.clone()
        };
        self.persist()?;
        self.notify();
        Ok(job)
    }

    /// Recomputes every enabled job's next run.
    ///
    /// Called at startup, so a job whose time passed while the process was
    /// down runs when it comes back rather than waiting a whole interval.
    pub fn recompute(&self) {
        let now = now_ms();
        let mut store = self.jobs.lock().expect("the cron store lock");
        for job in store.jobs.iter_mut() {
            if job.enabled {
                job.state.next_run_at_ms = schedule::next_run(&job.schedule, now);
            } else {
                job.state.next_run_at_ms = None;
            }
        }
    }

    /// The next time any job runs.
    pub fn next_wake_at(&self) -> Option<i64> {
        let store = self.jobs.lock().expect("the cron store lock");
        store
            .jobs
            .iter()
            .filter(|job| job.enabled)
            .filter_map(|job| job.state.next_run_at_ms)
            .min()
    }

    /// The jobs that are due at or before `now`.
    pub fn due(&self, now: i64) -> Vec<CronJob> {
        let store = self.jobs.lock().expect("the cron store lock");
        store
            .jobs
            .iter()
            .filter(|job| job.enabled)
            .filter(|job| job.state.next_run_at_ms.is_some_and(|at| at <= now))
            .cloned()
            .collect()
    }

    /// Runs every due job and records what happened.
    ///
    /// # Errors
    ///
    /// Returns [`CronError::Store`] when the results cannot be written. The
    /// runs themselves have already happened by then, so the error means the
    /// *record* was lost rather than the work.
    pub async fn run_due(
        &self,
        executor: &dyn CronExecutor,
        now: Option<i64>,
    ) -> Result<Vec<(CronJob, CronRunRecord)>, CronError> {
        let now = now.unwrap_or_else(now_ms);
        let due = self.due(now);
        let mut records = Vec::with_capacity(due.len());

        for job in due {
            let started = now_ms();
            let outcome = executor.run(&job).await;
            let finished = now_ms();
            let record = match outcome {
                Ok(_) => CronRunRecord::ok(started, finished - started),
                Err(message) => CronRunRecord::error(started, finished - started, message),
            };
            records.push((job.clone(), record.clone()));
            self.record_run(&job, record, finished).await?;
        }
        Ok(records)
    }

    /// Records a run against a job, and schedules the next one.
    async fn record_run(
        &self,
        job: &CronJob,
        record: CronRunRecord,
        finished_at: i64,
    ) -> Result<(), CronError> {
        let remove = {
            let mut store = self.jobs.lock().expect("the cron store lock");
            let Some(entry) = store.jobs.iter_mut().find(|entry| entry.id == job.id) else {
                return Ok(());
            };
            entry.state.last_run_at_ms = Some(record.run_at_ms);
            entry.state.last_status = Some(record.status);
            entry.state.last_error = record.error.clone();
            entry.state.run_history.push(record);
            // Bounded: a job that runs every minute for a year would otherwise
            // write half a million records into its own state.
            if entry.state.run_history.len() > MAX_RUN_HISTORY {
                let excess = entry.state.run_history.len() - MAX_RUN_HISTORY;
                entry.state.run_history.drain(0..excess);
            }
            entry.state.next_run_at_ms = if entry.enabled {
                schedule::next_run(&entry.schedule, finished_at)
            } else {
                None
            };
            entry.updated_at_ms = finished_at;
            entry.delete_after_run
        };
        if remove {
            let mut store = self.jobs.lock().expect("the cron store lock");
            store.jobs.retain(|entry| entry.id != job.id);
        }
        self.persist()
    }

    /// Writes the store.
    fn persist(&self) -> Result<(), CronError> {
        let store = self.jobs.lock().expect("the cron store lock");
        self.store.save(&store)?;
        Ok(())
    }

    /// A summary of the service, for a status command.
    pub fn status(&self) -> CronStatus {
        let store = self.jobs.lock().expect("the cron store lock");
        let enabled = store.jobs.iter().filter(|job| job.enabled).count();
        CronStatus {
            total: store.jobs.len(),
            enabled,
            next_run_at_ms: store
                .jobs
                .iter()
                .filter(|job| job.enabled)
                .filter_map(|job| job.state.next_run_at_ms)
                .min(),
        }
    }
}

/// A summary of the cron service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronStatus {
    /// How many jobs there are.
    pub total: usize,
    /// How many are enabled.
    pub enabled: usize,
    /// When the next one runs.
    pub next_run_at_ms: Option<i64>,
}

/// The state a job starts in when it is added.
pub fn fresh_state(schedule: &CronSchedule) -> CronJobState {
    CronJobState {
        next_run_at_ms: schedule::next_run(schedule, now_ms()),
        ..Default::default()
    }
}

/// Whether a run was a success.
pub fn succeeded(record: &CronRunRecord) -> bool {
    record.status == RunStatus::Ok
}

#[cfg(test)]
mod tests {
    use super::{CronError, CronExecutor, CronService, MAX_RUN_HISTORY};
    use crate::store::CronStoreFile;
    use crate::types::{CronPayload, CronSchedule, RunStatus};

    /// An executor that answers with a fixed reply.
    struct Fixed {
        reply: String,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl CronExecutor for Fixed {
        async fn run(&self, _job: &crate::types::CronJob) -> Result<String, String> {
            if self.fail {
                Err("the provider was unreachable".to_string())
            } else {
                Ok(self.reply.clone())
            }
        }
    }

    fn service() -> (CronService, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let service =
            CronService::open(CronStoreFile::new(dir.path().join("jobs.json"))).expect("service");
        (service, dir)
    }

    fn payload() -> CronPayload {
        CronPayload::agent_turn("check", "telegram:42", "telegram", "42")
    }

    #[tokio::test]
    async fn a_job_is_added_and_persisted() {
        let (service, dir) = service();
        let job = service
            .add("nightly", CronSchedule::every(1_000), payload())
            .expect("added");
        assert!(job.enabled);
        assert!(job.state.next_run_at_ms.is_some());

        // A second service on the same file sees it.
        let reopened =
            CronService::open(CronStoreFile::new(dir.path().join("jobs.json"))).expect("reopened");
        assert_eq!(reopened.list(false).len(), 1);
    }

    #[tokio::test]
    async fn a_job_with_a_bad_schedule_is_refused() {
        let (service, _dir) = service();
        let error = service
            .add("bad", CronSchedule::cron("not a cron", None), payload())
            .unwrap_err();
        assert!(matches!(error, CronError::Schedule(_)), "{error:?}");
        assert!(service.list(true).is_empty());
    }

    #[tokio::test]
    async fn a_job_needs_a_name() {
        let (service, _dir) = service();
        let error = service
            .add("   ", CronSchedule::every(1_000), payload())
            .unwrap_err();
        assert!(matches!(error, CronError::MissingName));
    }

    #[tokio::test]
    async fn a_job_is_removed() {
        let (service, _dir) = service();
        let job = service
            .add("nightly", CronSchedule::every(1_000), payload())
            .expect("added");
        assert!(service.remove(&job.id).expect("removed"));
        assert!(service.list(true).is_empty());
        assert!(!service.remove(&job.id).expect("removed"));
    }

    #[tokio::test]
    async fn a_disabled_job_does_not_run() {
        let (service, _dir) = service();
        let job = service
            .add("nightly", CronSchedule::every(1_000), payload())
            .expect("added");
        service.set_enabled(&job.id, false).expect("disabled");

        assert!(service.due(i64::MAX).is_empty());
        assert_eq!(service.status().enabled, 0);
    }

    #[tokio::test]
    async fn a_due_job_runs_and_is_recorded() {
        let (service, _dir) = service();
        let job = service
            .add("nightly", CronSchedule::every(1_000), payload())
            .expect("added");
        let executor = Fixed {
            reply: "done".to_string(),
            fail: false,
        };

        let records = service
            .run_due(&executor, Some(i64::MAX))
            .await
            .expect("ran");

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1.status, RunStatus::Ok);
        let after = service.get(&job.id).expect("the job");
        assert_eq!(after.state.last_status, Some(RunStatus::Ok));
        assert_eq!(after.state.run_history.len(), 1);
        assert!(after.state.last_run_at_ms.is_some());
    }

    #[tokio::test]
    async fn a_failed_run_is_recorded_and_the_schedule_continues() {
        // A job that raises an error every time should keep trying.
        let (service, _dir) = service();
        let job = service
            .add("nightly", CronSchedule::every(1_000), payload())
            .expect("added");
        let executor = Fixed {
            reply: String::new(),
            fail: true,
        };

        service
            .run_due(&executor, Some(i64::MAX))
            .await
            .expect("ran");

        let after = service.get(&job.id).expect("the job");
        assert_eq!(after.state.last_status, Some(RunStatus::Error));
        assert!(
            after.state.last_error.is_some(),
            "the failure was not recorded"
        );
        assert!(
            after.state.next_run_at_ms.is_some(),
            "the job stopped being scheduled"
        );
    }

    #[tokio::test]
    async fn a_job_that_runs_once_is_removed_afterwards() {
        let (service, _dir) = service();
        let mut schedule = CronSchedule::every(1_000);
        schedule.kind = crate::types::ScheduleKind::At;
        schedule.at_ms = Some(i64::MAX);
        let mut job = service.add("once", schedule, payload()).expect("added");
        job.delete_after_run = true;
        // Mark it for deletion, as the store would.
        {
            let mut store = service.jobs.lock().expect("lock");
            let entry = store.jobs.iter_mut().find(|e| e.id == job.id).expect("job");
            entry.delete_after_run = true;
        }
        let executor = Fixed {
            reply: "done".to_string(),
            fail: false,
        };

        service
            .run_due(&executor, Some(i64::MAX))
            .await
            .expect("ran");

        assert!(service.get(&job.id).is_none(), "the job survived");
    }

    #[tokio::test]
    async fn the_run_history_is_bounded() {
        let (service, _dir) = service();
        let job = service
            .add("nightly", CronSchedule::every(1_000), payload())
            .expect("added");
        let executor = Fixed {
            reply: "done".to_string(),
            fail: false,
        };
        for _ in 0..(MAX_RUN_HISTORY + 5) {
            service
                .run_due(&executor, Some(i64::MAX))
                .await
                .expect("ran");
        }
        let after = service.get(&job.id).expect("the job");
        assert_eq!(after.state.run_history.len(), MAX_RUN_HISTORY);
    }

    #[tokio::test]
    async fn the_next_wake_is_the_earliest_of_the_jobs() {
        let (service, _dir) = service();
        service
            .add("late", CronSchedule::every(10_000), payload())
            .expect("added");
        service
            .add("early", CronSchedule::every(1_000), payload())
            .expect("added");
        let next = service.next_wake_at().expect("a next run");
        let early = service
            .list(false)
            .into_iter()
            .find(|job| job.name == "early")
            .expect("the early job");
        assert_eq!(next, early.state.next_run_at_ms.expect("a next run"));
    }
}
