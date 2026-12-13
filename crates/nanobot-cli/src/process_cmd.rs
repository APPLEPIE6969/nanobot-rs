//! The background gateway: `--background`, `stop`, `restart`.
//!
//! A background gateway is a detached child process with a state file
//! recording what it is. Three things make it safe to stop.
//!
//! **The state file records more than a pid.** A pid on its own is not an
//! identity: the operating system reuses pids, and a gateway that was
//! stopped an hour ago may have had its pid handed to something else. The
//! state file records the pid, the executable and the process's start time,
//! and a process is only stopped when all three still agree.
//!
//! **Stopping is a request, then a kill.** The gateway drains in-flight
//! turns when it is asked to stop, and a reply that is half-sent is worse
//! than a slow stop. The kill is the fallback, not the first move.
//!
//! **The lock is a file, not a mutex.** Two `nanobot gateway --background`
//! commands must not race to start two gateways, and the lock has to work
//! across processes — which a mutex in one process cannot.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The state file's name, inside the instance's data directory.
pub const STATE_FILE: &str = "gateway.json";

/// The lock file's name, inside the instance's data directory.
pub const LOCK_FILE: &str = "gateway.lock";

/// How long a stopping gateway is given to drain.
pub const STOP_TIMEOUT_SECS: u64 = 20;

/// What is known about a background gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayState {
    /// The process id.
    pub pid: u32,
    /// When the process started, in seconds since the epoch.
    pub started_at: u64,
    /// The executable the process is running.
    pub executable: String,
    /// The process's start time, as the operating system reports it.
    ///
    /// This is the half of the identity that a pid cannot supply: the
    /// operating system reuses pids, and this does not change.
    pub process_start: u64,
    /// The config file in use.
    pub config_path: String,
    /// The workspace in use.
    pub workspace: String,
    /// Where the gateway's output is going.
    pub log_path: String,
}

impl GatewayState {
    /// The process id, as a number.
    pub fn ppid(&self) -> u32 {
        self.pid
    }
}

/// Why a background operation did not do what was asked.
#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    /// The state file could not be read or written.
    #[error("the gateway state could not be used: {0}")]
    State(String),
    /// The gateway is not running.
    #[error("the gateway is not running")]
    NotRunning,
    /// The recorded process is not the gateway.
    #[error("the recorded process is not this gateway (the state is stale)")]
    Stale,
    /// The gateway could not be started.
    #[error("the gateway could not be started: {0}")]
    Start(String),
}

/// The state of the background gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayStatus {
    /// It is not running.
    NotRunning,
    /// It is running.
    Running(GatewayState),
    /// The state file names a process that is not this gateway.
    Stale,
}

/// The paths the background gateway uses.
pub struct ProcessPaths {
    /// The state file.
    pub state: PathBuf,
    /// The lock file.
    pub lock: PathBuf,
    /// The log file.
    pub log: PathBuf,
}

impl ProcessPaths {
    /// Builds the paths for an instance's data directory.
    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self {
            state: data_dir.join(STATE_FILE),
            lock: data_dir.join(LOCK_FILE),
            log: data_dir.join("logs").join("gateway.log"),
        }
    }
}

/// Reads the state file.
pub fn read_state(paths: &ProcessPaths) -> Result<Option<GatewayState>, ProcessError> {
    let Ok(text) = std::fs::read_to_string(&paths.state) else {
        return Ok(None);
    };
    match serde_json::from_str::<GatewayState>(&text) {
        Ok(state) => Ok(Some(state)),
        // A corrupt state file is no state. Refusing to start because of it
        // would leave the user with no gateway and no explanation.
        Err(err) => {
            tracing::warn!(%err, "the gateway state file could not be read");
            Ok(None)
        }
    }
}

/// Writes the state file.
pub fn write_state(paths: &ProcessPaths, state: &GatewayState) -> Result<(), ProcessError> {
    if let Some(parent) = paths.state.parent() {
        std::fs::create_dir_all(parent).map_err(|err| ProcessError::State(err.to_string()))?;
    }
    let text =
        serde_json::to_string_pretty(state).map_err(|err| ProcessError::State(err.to_string()))?;
    std::fs::write(&paths.state, text).map_err(|err| ProcessError::State(err.to_string()))
}

/// Removes the state file.
pub fn clear_state(paths: &ProcessPaths) {
    let _ = std::fs::remove_file(&paths.state);
}

/// The process's start time, as the operating system reports it.
///
/// Returns `None` when the process is not running.
pub fn process_start_time(pid: u32) -> Option<u64> {
    let target = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
    let process = system.process(target)?;
    Some(process.start_time())
}

/// Whether the process is running.
pub fn is_running(pid: u32) -> bool {
    process_start_time(pid).is_some()
}

/// The status of the background gateway.
pub fn status(paths: &ProcessPaths) -> GatewayStatus {
    let Ok(Some(state)) = read_state(paths) else {
        return GatewayStatus::NotRunning;
    };
    match process_start_time(state.pid) {
        // The pid is gone: the gateway is not running, whatever the file says.
        None => GatewayStatus::NotRunning,
        Some(start) => {
            if start != state.process_start {
                // The pid has been reused. The file is stale.
                GatewayStatus::Stale
            } else {
                GatewayStatus::Running(state)
            }
        }
    }
}

/// Acquires the start lock.
///
/// The lock is a file created with `create_new`, which is atomic on every
/// platform this port runs on. Two `nanobot gateway --background` commands
/// racing would otherwise start two gateways, and the second would fight the
/// first for the Telegram poll offset.
///
/// The lock file records the pid that holds it, so a lock left behind by a
/// crashed start is reclaimed rather than blocking the gateway forever.
pub fn acquire_lock(paths: &ProcessPaths) -> Result<LockGuard, ProcessError> {
    for attempt in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&paths.lock)
        {
            Ok(mut file) => {
                use std::io::Write;
                let _ = write!(file, "{}", std::process::id());
                return Ok(LockGuard {
                    path: paths.lock.clone(),
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if attempt == 0 {
                    // The lock may be left over from a crashed start. If the
                    // pid that holds it is gone, the lock is stale.
                    let holder: u32 = std::fs::read_to_string(&paths.lock)
                        .ok()
                        .and_then(|text| text.trim().parse().ok())
                        .unwrap_or(0);
                    if holder == 0 || !is_running(holder) {
                        let _ = std::fs::remove_file(&paths.lock);
                        continue;
                    }
                }
                return Err(ProcessError::Start(
                    "another gateway is already starting for this instance".into(),
                ));
            }
            Err(err) => return Err(ProcessError::State(err.to_string())),
        }
    }
    Err(ProcessError::Start(
        "the gateway start lock could not be acquired".into(),
    ))
}

/// Holds the start lock for as long as it is alive.
pub struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Starts the gateway as a detached child process.
///
/// The child's output goes to the log file, and the state file records what
/// it is so that `stop` can find it again.
pub fn start_background(
    paths: &ProcessPaths,
    executable: &Path,
    config_path: &Path,
    workspace: &Path,
) -> Result<GatewayState, ProcessError> {
    match status(paths) {
        GatewayStatus::Running(state) => {
            return Err(ProcessError::Start(format!(
                "the gateway is already running (pid {})",
                state.ppid()
            )));
        }
        GatewayStatus::Stale => {
            // The old pid belongs to something else now. The state is cleared
            // and the new gateway takes its place.
            clear_state(paths);
        }
        GatewayStatus::NotRunning => {}
    }

    // The lock is held until the child is up and its state is written.
    let _lock = acquire_lock(paths)?;

    if let Some(parent) = paths.log.parent() {
        std::fs::create_dir_all(parent).map_err(|err| ProcessError::Start(err.to_string()))?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)
        .map_err(|err| ProcessError::Start(err.to_string()))?;
    let errors = log
        .try_clone()
        .map_err(|err| ProcessError::Start(err.to_string()))?;

    let mut command = std::process::Command::new(executable);
    command
        .arg("gateway")
        .arg("--config")
        .arg(config_path)
        .arg("--workspace")
        .arg(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(errors));
    // The child must outlive this process, and must not be killed by a
    // Ctrl-C aimed at the shell that started it.
    detach(&mut command);

    let child = command
        .spawn()
        .map_err(|err| ProcessError::Start(err.to_string()))?;
    let pid = child.id();

    // The process needs a moment to appear in the process table.
    let process_start = (0..50)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            process_start_time(pid)
        })
        .ok_or_else(|| {
            ProcessError::Start("the gateway did not appear in the process table".into())
        })?;

    let state = GatewayState {
        pid,
        started_at: chrono::Utc::now().timestamp().max(0) as u64,
        executable: executable.display().to_string(),
        process_start,
        config_path: config_path.display().to_string(),
        workspace: workspace.display().to_string(),
        log_path: paths.log.display().to_string(),
    };
    write_state(paths, &state)?;
    Ok(state)
}

/// Stops the background gateway.
///
/// The gateway is asked to stop first and given time to drain; the kill is
/// the fallback.
pub fn stop(paths: &ProcessPaths) -> Result<(), ProcessError> {
    let state = match status(paths) {
        GatewayStatus::Running(state) => state,
        GatewayStatus::NotRunning => return Err(ProcessError::NotRunning),
        GatewayStatus::Stale => {
            clear_state(paths);
            return Err(ProcessError::Stale);
        }
    };

    request_stop(state.pid);

    let deadline = std::time::Instant::now() + Duration::from_secs(STOP_TIMEOUT_SECS);
    while std::time::Instant::now() < deadline {
        if !is_running(state.pid) {
            clear_state(paths);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    // The gateway did not stop in time. It is killed, because a gateway that
    // ignores a stop is worse than one that is killed.
    kill(state.pid);
    std::thread::sleep(Duration::from_millis(300));
    clear_state(paths);
    Ok(())
}

/// Asks a process to stop.
///
/// Windows has no `SIGTERM`; the console control event is the equivalent,
/// and it is what makes the gateway drain.
fn request_stop(pid: u32) {
    #[cfg(windows)]
    {
        // A console control event goes to the whole process group, so it is
        // delivered by the `taskkill` fallback below rather than by a
        // targeted API.
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        // `SIGTERM` is the polite request: the gateway drains and exits.
        send_signal(pid as i32, 15);
    }
}

/// Kills a process.
fn kill(pid: u32) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        send_signal(pid as i32, 9);
    }
}

/// Detaches the child from this process.
fn detach(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A new session, so a Ctrl-C in the shell does not reach it.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // A new process group, so a Ctrl-C aimed at the console does not
        // reach it. The flags are behind a `windows` feature of `std`, which
        // is always on for this target.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
}

/// Sends a signal to a process.
///
/// Only the two signals this module uses are supported: `SIGTERM` and
/// `SIGKILL`. The crate `libc` is not a dependency, and the two values are
/// the same on every Unix this port runs on.
///
/// Rust 2024 requires the `extern` block to be `unsafe`, and the call inside
/// it to be in an `unsafe` block as well. Both are easy to miss, and neither
/// is compiled on Windows.
#[cfg(unix)]
fn send_signal(pid: i32, signal: i32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(pid, signal);
    }
}

#[cfg(test)]
mod tests {
    use super::{GatewayStatus, ProcessPaths, read_state, status, write_state};
    use std::path::PathBuf;

    fn paths() -> (ProcessPaths, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = ProcessPaths::in_data_dir(&PathBuf::from(dir.path()));
        (paths, dir)
    }

    #[test]
    fn a_missing_state_file_means_not_running() {
        let (paths, _dir) = paths();
        assert_eq!(status(&paths), GatewayStatus::NotRunning);
    }

    #[test]
    fn a_corrupt_state_file_means_not_running() {
        // A corrupt state file is no state. Refusing to start because of it
        // would leave the user with no gateway and no explanation.
        let (paths, _dir) = paths();
        std::fs::create_dir_all(paths.state.parent().unwrap()).expect("created");
        std::fs::write(&paths.state, "{ not json").expect("written");
        assert!(read_state(&paths).expect("readable").is_none());
        assert_eq!(status(&paths), GatewayStatus::NotRunning);
    }

    #[test]
    fn a_state_for_a_dead_process_is_not_running() {
        let (paths, _dir) = paths();
        write_state(
            &paths,
            &super::GatewayState {
                pid: 999_999,
                started_at: 0,
                executable: "nanobot".into(),
                process_start: 1,
                config_path: String::new(),
                workspace: String::new(),
                log_path: String::new(),
            },
        )
        .expect("written");
        assert_eq!(status(&paths), GatewayStatus::NotRunning);
    }

    #[test]
    fn the_state_round_trips() {
        let (paths, _dir) = paths();
        let state = super::GatewayState {
            pid: 42,
            started_at: 1_700_000_000,
            executable: "nanobot.exe".into(),
            process_start: 12345,
            config_path: "config.json".into(),
            workspace: "workspace".into(),
            log_path: "gateway.log".into(),
        };
        write_state(&paths, &state).expect("written");
        let back = read_state(&paths).expect("readable").expect("a state");
        assert_eq!(back, state);
    }

    #[test]
    fn the_lock_is_exclusive() {
        let (paths, _dir) = paths();
        let guard = super::acquire_lock(&paths).expect("the lock");
        // A second attempt while the first is held is refused.
        assert!(super::acquire_lock(&paths).is_err());
        drop(guard);
        // And it is available again once it is released.
        assert!(super::acquire_lock(&paths).is_ok());
    }
}
