//! Live probe for the cron service. Not part of the test suite.

use nanobot_cron::{CronPayload, CronSchedule, CronService, CronStoreFile};
use std::sync::Arc;

#[tokio::main]
async fn main() {
    let dir = std::env::temp_dir().join(format!("nb-cron-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let service = CronService::open(CronStoreFile::new(dir.join("jobs.json"))).expect("service");
    let service = Arc::new(service);

    let job = service
        .add(
            "probe",
            CronSchedule::every(1_000),
            CronPayload::agent_turn("say hello", "telegram:42", "telegram", "42"),
        )
        .expect("added");
    println!("added: {} {}", job.id, job.name);
    println!("next run: {:?}", job.state.next_run_at_ms);

    let service = Arc::clone(&service);
    let executor = Arc::new(Probe);
    let records = service
        .run_due(executor.as_ref(), Some(i64::MAX))
        .await
        .expect("ran");
    for (job, record) in &records {
        println!(
            "ran {} -> {:?} in {}ms",
            job.name, record.status, record.duration_ms
        );
    }

    let after = service.get(&job.id).expect("the job");
    println!("last status: {:?}", after.state.last_status);
    println!("history: {}", after.state.run_history.len());
    println!("jobs on disk: {}", service.list(true).len());
    let _ = std::fs::remove_dir_all(&dir);
}

struct Probe;

#[async_trait::async_trait]
impl nanobot_cron::CronExecutor for Probe {
    async fn run(&self, job: &nanobot_cron::CronJob) -> Result<String, String> {
        Ok(format!("ran: {}", job.payload.message))
    }
}
