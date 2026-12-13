//! The Windows side of the service module.
//!
//! Everything here drives NSSM and the service control manager through their
//! command-line interfaces. The pieces worth reading are the pure helpers at
//! the bottom — the command lines they build are a contract with NSSM, and
//! they are unit-tested without needing Administrator rights.

use std::fs;
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use super::{ServiceAccount, ServiceInstallOptions, ServiceStatus};

/// Trims a command's captured output into something printable.
fn output_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

/// Runs a command, capturing its output.
fn run_command(program: &str, args: &[&str]) -> Result<Output> {
    Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("failed to execute command: {program} {}", args.join(" ")))
}

/// Runs a command and turns a non-zero exit into an error carrying its output.
fn run_checked(program: &str, args: &[&str]) -> Result<Output> {
    let output = run_command(program, args)?;
    if output.status.success() {
        return Ok(output);
    }

    Err(anyhow!(
        "command failed: {program} {}\nstdout: {}\nstderr: {}",
        args.join(" "),
        output_text(&output.stdout),
        output_text(&output.stderr),
    ))
}

/// Whether an error means the service is already marked for deletion.
///
/// Windows keeps a service in this state until every handle to it is closed.
/// It is a *transient* condition, and the right response is to wait rather
/// than to fail — so it gets its own message instead of a generic error.
fn is_marked_for_delete_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("marked for deletion") || message.contains("已标记为删除")
}

/// Adds a remedy to an error the user can act on.
///
/// The raw messages from `sc` and `nssm` are famously unhelpful: "Access is
/// denied" does not say that the terminal needs to be elevated, and "marked
/// for deletion" does not say to wait. Both answers are here.
fn with_service_hints(error: anyhow::Error, service_name: &str) -> anyhow::Error {
    let message = error.to_string();
    if is_marked_for_delete_error(&message) {
        return anyhow!(
            "{message}\n\
             hint: service '{service_name}' is pending deletion.\n\
             close Services.msc / Event Viewer windows, wait a few seconds, then retry.\n\
             if it still persists, reboot Windows or use a different name via --name."
        );
    }

    let lower = message.to_lowercase();
    let is_access_denied = lower.contains("access is denied") || message.contains("拒绝访问");
    if is_access_denied {
        return anyhow!(
            "{message}\n\
             hint: run the terminal as Administrator and retry.\n\
             suggested: nanobot service install --name {service_name}"
        );
    }
    anyhow!(message)
}

/// Whether a program is on `PATH`.
fn command_exists(name: &str) -> bool {
    run_command("where", &[name])
        .map(|out| out.status.success() && !out.stdout.is_empty())
        .unwrap_or(false)
}

/// Whether this process holds Administrator rights.
///
/// Checked by looking for the high-integrity SID in `whoami /groups` rather
/// than by running `net session`. `net session` needs the Server service to be
/// running, so on a workstation where it is stopped it fails even for an
/// administrator — a false "you are not elevated" that sends the user down
/// the wrong path entirely. The SID is language-independent, which matters
/// because the label next to it is translated.
fn is_elevated() -> bool {
    if let Ok(out) = run_command("whoami", &["/groups"]) {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            // S-1-16-12288 is high integrity, S-1-16-16384 is system integrity.
            if text.contains("S-1-16-12288") || text.contains("S-1-16-16384") {
                return true;
            }
            return false;
        }
    }
    // `whoami` unavailable: fall back to the older test rather than refusing.
    run_command("net", &["session"])
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Fails when the process is not elevated.
fn ensure_admin(command_name: &str) -> Result<()> {
    if is_elevated() {
        return Ok(());
    }
    Err(anyhow!(
        "service {command_name} requires Administrator privileges.\n\
         hint: open PowerShell as Administrator and retry."
    ))
}

/// Makes sure NSSM is available, optionally installing it.
fn ensure_nssm(auto_install: bool) -> Result<()> {
    if command_exists("nssm") {
        return Ok(());
    }

    if !auto_install {
        return Err(anyhow!(
            "nssm is not installed. Install it with: winget install --id NSSM.NSSM -e"
        ));
    }

    if !command_exists("winget") {
        return Err(anyhow!(
            "nssm is missing and winget is unavailable. Install nssm manually first."
        ));
    }

    println!("nssm not found, installing via winget...");
    run_checked(
        "winget",
        &[
            "install",
            "--id",
            "NSSM.NSSM",
            "-e",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ],
    )?;

    if !command_exists("nssm") {
        return Err(anyhow!(
            "nssm install command completed but nssm is still not found in PATH."
        ));
    }

    println!("nssm installed successfully.");
    Ok(())
}

/// Whether the service control manager knows a service by this name.
fn service_exists(name: &str) -> bool {
    run_command("sc", &["query", name])
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Waits for a service to become visible to the SCM.
///
/// Registration is asynchronous: `nssm install` returns before the SCM has
/// finished creating the entry, so an immediate `set` fails with a confusing
/// "service does not exist" for a service that was just created.
fn wait_for_service(name: &str, retries: usize, delay: Duration) -> bool {
    for _ in 0..retries {
        if service_exists(name) {
            return true;
        }
        sleep(delay);
    }
    false
}

/// Extracts the state word from `sc query` output.
///
/// Handles both shapes Windows produces: `STATE : 4  RUNNING` (numeric code
/// then name) and `STATE : RUNNING` (name only).
fn parse_state(sc_output: &str) -> Option<String> {
    for line in sc_output.lines() {
        if !line.contains("STATE") {
            continue;
        }
        let (_, right) = line.split_once(':')?;
        let tokens = right.split_whitespace().collect::<Vec<_>>();
        if tokens.is_empty() {
            return None;
        }
        if tokens[0].chars().all(|c| c.is_ascii_digit()) {
            return tokens.get(1).map(|s| s.to_string());
        }
        return Some(tokens[0].to_string());
    }
    None
}

/// The NSSM command line that sets one service parameter.
fn nssm_set_args(name: &str, key: &str, value: &str) -> Vec<String> {
    vec![
        "set".to_string(),
        name.to_string(),
        key.to_string(),
        value.to_string(),
    ]
}

/// The NSSM command line that registers a service.
///
/// The arguments are a single element: NSSM takes the program's argument
/// string as one blob, and splitting it here would pass `gateway` and
/// `--config` as two separate arguments to the *program*, not to NSSM.
fn nssm_install_args(name: &str, binary: &str, arguments: &str) -> Vec<String> {
    let mut args = vec!["install".to_string(), name.to_string(), binary.to_string()];
    let trimmed = arguments.trim();
    if !trimmed.is_empty() {
        args.push(trimmed.to_string());
    }
    args
}

/// Sets one service parameter.
fn set_service_value(name: &str, key: &str, value: &str) -> Result<()> {
    let args = nssm_set_args(name, key, value);
    let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
    run_checked("nssm", &borrowed).map_err(|e| with_service_hints(e, name))?;
    Ok(())
}

/// Sets a service parameter that takes several values.
fn set_service_values(name: &str, key: &str, values: &[&str]) -> Result<()> {
    let mut args = vec!["set".to_string(), name.to_string(), key.to_string()];
    args.extend(values.iter().map(|v| v.to_string()));
    let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
    run_checked("nssm", &borrowed).map_err(|e| with_service_hints(e, name))?;
    Ok(())
}

/// Sets the account the service runs as.
fn set_service_account(name: &str, account: &ServiceAccount) -> Result<()> {
    match account {
        ServiceAccount::Inherit => Ok(()),
        ServiceAccount::LocalSystem => {
            set_service_value(name, "ObjectName", "LocalSystem")?;
            Ok(())
        }
        ServiceAccount::CurrentUser { username, password } => {
            // NSSM takes the password as an argument, so it appears in this
            // process's command line for the duration of the call. There is no
            // alternative in NSSM's interface. The caller warns about it.
            let args = [
                "set".to_string(),
                name.to_string(),
                "ObjectName".to_string(),
                username.clone(),
                password.clone(),
            ];
            let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
            run_checked("nssm", &borrowed).map_err(|e| with_service_hints(e, name))?;
            Ok(())
        }
    }
}

/// Registers and configures the service.
pub fn install_service(options: &ServiceInstallOptions) -> Result<()> {
    ensure_admin("install")?;
    ensure_nssm(options.auto_install_nssm)?;
    fs::create_dir_all(&options.log_directory).with_context(|| {
        format!(
            "failed to create log directory: {}",
            options.log_directory.display()
        )
    })?;

    let binary = options.binary_path.to_string_lossy().to_string();
    let workdir = options.working_directory.to_string_lossy().to_string();
    let stdout_log = options
        .log_directory
        .join(format!("{}.out.log", options.name))
        .to_string_lossy()
        .to_string();
    let stderr_log = options
        .log_directory
        .join(format!("{}.err.log", options.name))
        .to_string_lossy()
        .to_string();

    if service_exists(&options.name) {
        println!(
            "Service '{}' already exists, updating configuration...",
            options.name
        );
    } else {
        let args = nssm_install_args(&options.name, &binary, &options.arguments);
        let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
        let out =
            run_command("nssm", &borrowed).map_err(|e| with_service_hints(e, &options.name))?;
        if !out.status.success() {
            return Err(with_service_hints(
                anyhow!(
                    "command failed: nssm {}\nstdout: {}\nstderr: {}",
                    borrowed.join(" "),
                    output_text(&out.stdout),
                    output_text(&out.stderr),
                ),
                &options.name,
            ));
        }
        if !wait_for_service(&options.name, 25, Duration::from_millis(200)) {
            return Err(anyhow!(
                "nssm install reported success but service '{}' is still unavailable.\n\
                 install stdout: {}\n\
                 install stderr: {}\n\
                 hint: run terminal as Administrator and retry.",
                options.name,
                output_text(&out.stdout),
                output_text(&out.stderr),
            ));
        }
        println!("Service '{}' installed.", options.name);
    }

    if !wait_for_service(&options.name, 10, Duration::from_millis(150)) {
        return Err(anyhow!(
            "service '{}' is not visible to SCM yet; cannot apply configuration",
            options.name
        ));
    }

    set_service_value(&options.name, "Application", &binary)?;
    if !options.arguments.trim().is_empty() {
        set_service_value(&options.name, "AppParameters", options.arguments.trim())?;
    }
    set_service_value(&options.name, "AppDirectory", &workdir)?;
    set_service_value(&options.name, "AppStdout", &stdout_log)?;
    set_service_value(&options.name, "AppStderr", &stderr_log)?;
    // Rotate so a service that runs for months cannot fill the disk with logs.
    set_service_value(&options.name, "AppRotateFiles", "1")?;
    set_service_value(&options.name, "AppRotateOnline", "1")?;
    // Restart on exit: the gateway is meant to stay up, and a crash that ends
    // the service quietly is exactly what a supervisor exists to prevent.
    set_service_values(&options.name, "AppExit", &["Default", "Restart"])?;
    set_service_account(&options.name, &options.account)?;
    set_service_value(
        &options.name,
        "Start",
        if options.autostart {
            "SERVICE_AUTO_START"
        } else {
            "SERVICE_DEMAND_START"
        },
    )?;

    Ok(())
}

/// Removes the service registration.
pub fn remove_service(name: &str) -> Result<()> {
    ensure_admin("remove")?;
    ensure_nssm(false)?;
    if !service_exists(name) {
        println!("Service '{}' is not installed.", name);
        return Ok(());
    }
    if let Err(err) = run_checked("nssm", &["remove", name, "confirm"]) {
        let msg = err.to_string();
        if is_marked_for_delete_error(&msg) {
            println!(
                "Service '{}' is already marked for deletion. It will disappear shortly.",
                name
            );
            return Ok(());
        }
        return Err(with_service_hints(err, name));
    }
    Ok(())
}

/// Starts the service.
pub fn start_service(name: &str) -> Result<()> {
    ensure_admin("start")?;
    ensure_nssm(false)?;
    if !service_exists(name) {
        return Err(anyhow!("service '{}' is not installed", name));
    }
    run_checked("nssm", &["start", name])?;
    Ok(())
}

/// Stops the service.
pub fn stop_service(name: &str) -> Result<()> {
    ensure_admin("stop")?;
    ensure_nssm(false)?;
    if !service_exists(name) {
        return Err(anyhow!("service '{}' is not installed", name));
    }
    run_checked("nssm", &["stop", name])?;
    Ok(())
}

/// Stops the service if it is running, then starts it.
pub fn restart_service(name: &str) -> Result<()> {
    ensure_admin("restart")?;
    ensure_nssm(false)?;
    if !service_exists(name) {
        return Err(anyhow!("service '{}' is not installed", name));
    }
    let current = status_service(name)?;
    if current.state.as_deref() == Some("RUNNING") {
        run_checked("nssm", &["stop", name])?;
    }
    run_checked("nssm", &["start", name])?;
    Ok(())
}

/// Reports whether the service exists and what state it is in.
pub fn status_service(name: &str) -> Result<ServiceStatus> {
    if !service_exists(name) {
        return Ok(ServiceStatus {
            exists: false,
            state: None,
        });
    }
    let output = run_checked("sc", &["query", name])?;
    let state = parse_state(&String::from_utf8_lossy(&output.stdout));
    Ok(ServiceStatus {
        exists: true,
        state,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        is_marked_for_delete_error, nssm_install_args, nssm_set_args, parse_state,
        with_service_hints,
    };

    #[test]
    fn parse_state_extracts_running() {
        let sample = "SERVICE_NAME: nanobot-rs\n        STATE              : 4  RUNNING";
        assert_eq!(parse_state(sample).as_deref(), Some("RUNNING"));
    }

    #[test]
    fn parse_state_handles_a_state_with_no_numeric_code() {
        let sample = "SERVICE_NAME: nanobot-rs\n        STATE              : RUNNING";
        assert_eq!(parse_state(sample).as_deref(), Some("RUNNING"));
    }

    #[test]
    fn parse_state_handles_missing_line() {
        let sample = "SERVICE_NAME: nanobot-rs";
        assert_eq!(parse_state(sample), None);
    }

    #[test]
    fn parse_state_handles_a_state_line_with_nothing_after_the_colon() {
        let sample = "SERVICE_NAME: nanobot-rs\n        STATE              :";
        assert_eq!(parse_state(sample), None);
    }

    #[test]
    fn a_pending_deletion_is_recognised_in_both_languages() {
        assert!(is_marked_for_delete_error(
            "The service is marked for deletion."
        ));
        assert!(is_marked_for_delete_error("服务已标记为删除"));
        assert!(!is_marked_for_delete_error("Access is denied."));
    }

    #[test]
    fn an_access_denied_error_gets_an_elevation_hint() {
        let error = with_service_hints(anyhow::anyhow!("Access is denied."), "nanobot");
        let message = error.to_string();
        assert!(message.contains("Administrator"), "{message}");
        assert!(message.contains("nanobot"), "{message}");
    }

    #[test]
    fn a_pending_deletion_gets_a_wait_hint() {
        let error = with_service_hints(
            anyhow::anyhow!("The service is marked for deletion."),
            "nanobot",
        );
        let message = error.to_string();
        assert!(message.contains("pending deletion"), "{message}");
        assert!(message.contains("--name"), "{message}");
    }

    #[test]
    fn an_unrecognised_error_is_passed_through_unchanged() {
        let error = with_service_hints(anyhow::anyhow!("something else"), "nanobot");
        assert_eq!(error.to_string(), "something else");
    }

    #[test]
    fn the_set_command_line_has_exactly_four_parts() {
        assert_eq!(
            nssm_set_args("nanobot", "AppDirectory", "C:\\work"),
            vec!["set", "nanobot", "AppDirectory", "C:\\work"]
        );
    }

    #[test]
    fn the_install_command_line_carries_the_program_arguments_as_one_blob() {
        // NSSM takes the program's argument string as a single element. Split
        // it here and `--config` would become an argument to the *program*
        // rather than part of the argument string.
        let args = nssm_install_args(
            "nanobot",
            "C:\\bin\\nanobot.exe",
            "gateway --config C:\\a.json",
        );
        assert_eq!(
            args,
            vec![
                "install",
                "nanobot",
                "C:\\bin\\nanobot.exe",
                "gateway --config C:\\a.json"
            ]
        );
    }

    #[test]
    fn the_install_command_line_omits_empty_program_arguments() {
        let args = nssm_install_args("nanobot", "C:\\bin\\nanobot.exe", "   ");
        assert_eq!(args, vec!["install", "nanobot", "C:\\bin\\nanobot.exe"]);
    }
}
