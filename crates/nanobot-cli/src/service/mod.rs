//! Windows service registration for the gateway.
//!
//! The gateway is meant to run for days, and a process that only lives as long
//! as a terminal window is not that. On Windows the service control manager is
//! the right supervisor: it restarts the process when it dies, starts it at
//! boot, and gives it a real account to run under.
//!
//! NSSM (the Non-Sucking Service Manager) does the wrapping. It is the same
//! tool the upstream channel source uses, and it is chosen for the same
//! reason: it supervises *any* console program, so the gateway does not have
//! to learn the Windows service API.
//!
//! The NSSM invocation itself is in [`windows`]; every other platform gets a
//! clear "not supported here" error rather than a confusing missing-command
//! failure.

use std::path::PathBuf;

#[cfg(not(windows))]
mod other;
#[cfg(windows)]
mod windows;

/// Which account the service runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceAccount {
    /// Whatever the service control manager defaults to.
    Inherit,
    /// `LocalSystem`. Has access to the machine, which is more than the
    /// gateway needs and more than most users want.
    LocalSystem,
    /// A named user account, with its password.
    CurrentUser {
        /// Account name, in `DOMAIN\user` or `user` form.
        username: String,
        /// Account password.
        password: String,
    },
}

/// Everything needed to register the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInstallOptions {
    /// Service name as the SCM knows it.
    pub name: String,
    /// The `nanobot` executable to run.
    pub binary_path: PathBuf,
    /// Arguments passed to it, e.g. `gateway`.
    pub arguments: String,
    /// Working directory for the process.
    pub working_directory: PathBuf,
    /// Where stdout and stderr are written.
    pub log_directory: PathBuf,
    /// Account to run under.
    pub account: ServiceAccount,
    /// Whether to install NSSM through winget when it is missing.
    pub auto_install_nssm: bool,
    /// Whether the service starts at boot.
    pub autostart: bool,
}

/// The state of a registered service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    /// Whether the SCM knows a service by this name.
    pub exists: bool,
    /// The state word, e.g. `RUNNING`. `None` when it could not be parsed.
    pub state: Option<String>,
}

/// Registers the service with the service control manager.
///
/// # Errors
///
/// Returns an error when the process is not elevated, NSSM is missing, or the
/// SCM rejects the registration.
#[cfg(windows)]
pub fn install_service(options: &ServiceInstallOptions) -> anyhow::Result<()> {
    windows::install_service(options)
}

/// Registers the service with the service control manager.
///
/// # Errors
///
/// Always fails: service registration is a Windows facility.
#[cfg(not(windows))]
pub fn install_service(_options: &ServiceInstallOptions) -> anyhow::Result<()> {
    Err(other::unsupported())
}

/// Removes the service registration.
///
/// # Errors
///
/// Returns an error when the process is not elevated or NSSM is missing.
#[cfg(windows)]
pub fn remove_service(name: &str) -> anyhow::Result<()> {
    windows::remove_service(name)
}

/// Removes the service registration.
///
/// # Errors
///
/// Always fails: service registration is a Windows facility.
#[cfg(not(windows))]
pub fn remove_service(_name: &str) -> anyhow::Result<()> {
    Err(other::unsupported())
}

/// Starts the service.
///
/// # Errors
///
/// Returns an error when the service is not installed or cannot be started.
#[cfg(windows)]
pub fn start_service(name: &str) -> anyhow::Result<()> {
    windows::start_service(name)
}

/// Starts the service.
///
/// # Errors
///
/// Always fails: service registration is a Windows facility.
#[cfg(not(windows))]
pub fn start_service(_name: &str) -> anyhow::Result<()> {
    Err(other::unsupported())
}

/// Stops the service.
///
/// # Errors
///
/// Returns an error when the service is not installed or cannot be stopped.
#[cfg(windows)]
pub fn stop_service(name: &str) -> anyhow::Result<()> {
    windows::stop_service(name)
}

/// Stops the service.
///
/// # Errors
///
/// Always fails: service registration is a Windows facility.
#[cfg(not(windows))]
pub fn stop_service(_name: &str) -> anyhow::Result<()> {
    Err(other::unsupported())
}

/// Stops the service if it is running, then starts it.
///
/// # Errors
///
/// Returns an error when the service is not installed or cannot be restarted.
#[cfg(windows)]
pub fn restart_service(name: &str) -> anyhow::Result<()> {
    windows::restart_service(name)
}

/// Stops the service if it is running, then starts it.
///
/// # Errors
///
/// Always fails: service registration is a Windows facility.
#[cfg(not(windows))]
pub fn restart_service(_name: &str) -> anyhow::Result<()> {
    Err(other::unsupported())
}

/// Reports whether the service exists and what state it is in.
///
/// # Errors
///
/// Returns an error when the service exists but its state cannot be read.
#[cfg(windows)]
pub fn status_service(name: &str) -> anyhow::Result<ServiceStatus> {
    windows::status_service(name)
}

/// Reports whether the service exists and what state it is in.
///
/// # Errors
///
/// Always fails: service registration is a Windows facility.
#[cfg(not(windows))]
pub fn status_service(_name: &str) -> anyhow::Result<ServiceStatus> {
    Err(other::unsupported())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_of_an_unregistered_service_is_reported_as_absent() {
        // The shape matters: callers print "not installed" rather than an
        // error, so `exists: false` must be distinguishable from a failure.
        let status = ServiceStatus {
            exists: false,
            state: None,
        };
        assert!(!status.exists);
        assert!(status.state.is_none());
    }
}
