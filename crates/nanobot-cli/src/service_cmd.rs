//! The `nanobot service` command.
//!
//! Registers the gateway with the Windows service control manager so it runs
//! unattended: started at boot, restarted when it dies, and not tied to a
//! terminal window.
//!
//! Two decisions here are load-bearing and are explained where they are made:
//!
//! - The config and workspace paths are baked into the service's arguments as
//!   absolute paths. A service runs under a different account, and `~` means
//!   that account's home directory — which is not the home directory of the
//!   person who installed it.
//! - The service name is persisted by editing the config file's raw JSON, not
//!   by saving the parsed config. Saving the parsed config would drop every
//!   credential in it.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use nanobot_config::{Config, paths};

use crate::service::{self, ServiceAccount, ServiceInstallOptions};

/// The default service name.
const DEFAULT_SERVICE_NAME: &str = "nanobot";

/// Arguments shared by every service subcommand.
#[derive(Debug, Clone, Args)]
pub struct ServiceArgs {
    /// The service name. Overrides `service.name` in the config.
    #[arg(long, global = true, value_name = "NAME")]
    pub name: Option<String>,
}

/// `nanobot service <subcommand>`.
#[derive(Debug, Clone, Subcommand)]
pub enum ServiceCommand {
    /// Register the service with the service control manager.
    Install(InstallArgs),
    /// Remove the service registration.
    Remove,
    /// Start the service.
    Start,
    /// Stop the service.
    Stop,
    /// Stop the service if it is running, then start it.
    Restart,
    /// Report whether the service exists and what state it is in.
    Status,
}

/// Arguments for `nanobot service install`.
#[derive(Debug, Clone, Args)]
pub struct InstallArgs {
    /// The executable to run. Defaults to the running `nanobot` binary.
    #[arg(long, value_name = "PATH")]
    pub bin: Option<PathBuf>,

    /// The subcommand the service runs. `gateway` or `serve`.
    #[arg(long, default_value = "gateway", value_name = "COMMAND")]
    pub command: String,

    /// Working directory for the service process. Defaults to the current one.
    #[arg(long, value_name = "PATH")]
    pub workdir: Option<PathBuf>,

    /// Run the service as LocalSystem. Has machine-wide access.
    #[arg(long)]
    pub system: bool,

    /// Run the service as the account that installed it.
    #[arg(long)]
    pub use_current_user: bool,

    /// The password for `--use-current-user`.
    ///
    /// Prefer `NANOBOT_SERVICE_PASSWORD`: a command-line argument is visible
    /// to every other process on the machine for as long as it runs.
    #[arg(long, value_name = "PASSWORD")]
    pub password: Option<String>,

    /// The account name for `--use-current-user`.
    ///
    /// Defaults to the installing account. `NANOBOT_SERVICE_USERNAME` is
    /// honoured when this is absent.
    #[arg(long, value_name = "USER")]
    pub username: Option<String>,

    /// Do not install NSSM through winget when it is missing.
    #[arg(long)]
    pub no_auto_install_nssm: bool,

    /// Do not start the service at boot.
    #[arg(long)]
    pub no_autostart: bool,
}

/// Runs a service subcommand.
///
/// # Errors
///
/// Returns a boxed error for anything that goes wrong: a config that cannot
/// be read, a service the SCM will not accept, or a platform without service
/// management.
pub fn run(
    config_path: Option<&Path>,
    args: &ServiceArgs,
    command: &ServiceCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = config_path
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::default_config_path);
    let config = load_config(&config_path)?;
    let name = resolve_name(&config, args.name.as_deref())?;

    // An explicit `--name` is remembered, so the next `nanobot service start`
    // addresses the same service without the flag. The edit is surgical: see
    // `paths::set_service_name`.
    if let Some(explicit) = args.name.as_deref() {
        if explicit != config.service.name {
            paths::set_service_name(&config_path, explicit)?;
        }
    }

    match command {
        ServiceCommand::Install(install) => {
            install_service(&config, &config_path, &name, install)?;
        }
        ServiceCommand::Remove => {
            service::remove_service(&name)?;
            println!("Service '{name}' removed.");
        }
        ServiceCommand::Start => {
            service::start_service(&name)?;
            println!("Service '{name}' started.");
        }
        ServiceCommand::Stop => {
            service::stop_service(&name)?;
            println!("Service '{name}' stopped.");
        }
        ServiceCommand::Restart => {
            service::restart_service(&name)?;
            println!("Service '{name}' restarted.");
        }
        ServiceCommand::Status => {
            let status = service::status_service(&name)?;
            if !status.exists {
                println!("Service '{name}' is not installed.");
            } else {
                println!(
                    "Service '{name}' state: {}",
                    status.state.unwrap_or_else(|| "UNKNOWN".to_string())
                );
            }
        }
    }
    Ok(())
}

/// Registers the service.
fn install_service(
    config: &Config,
    config_path: &Path,
    name: &str,
    args: &InstallArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let binary_path = match &args.bin {
        Some(path) => path.clone(),
        None => std::env::current_exe()?,
    };
    let working_directory = match &args.workdir {
        Some(path) => path.clone(),
        None => std::env::current_dir()?,
    };

    let account = resolve_account(args)?;
    let arguments = build_arguments(config, config_path, &args.command);

    let options = ServiceInstallOptions {
        name: name.to_string(),
        binary_path,
        arguments,
        working_directory,
        log_directory: paths::logs_dir(config_path),
        account,
        auto_install_nssm: !args.no_auto_install_nssm,
        autostart: !args.no_autostart,
    };

    service::install_service(&options)?;
    println!("Service '{name}' configured successfully.");
    println!("Use `nanobot service start` to start it.");
    Ok(())
}

/// Builds the argument string the service runs with.
///
/// The config and workspace paths are baked in as absolute paths. A service
/// runs under whichever account it was registered for, and `~` resolves to
/// *that* account's home directory — for LocalSystem that is
/// `C:\Windows\System32\config\systemprofile`, not the home of the person who
/// installed it. Without absolute paths the service would silently look for a
/// config that is not there.
fn build_arguments(config: &Config, config_path: &Path, command: &str) -> String {
    let workspace = paths::workspace_path(config);
    let mut arguments = vec![command.to_string()];
    arguments.push("--config".to_string());
    arguments.push(config_path.display().to_string());
    arguments.push("--workspace".to_string());
    arguments.push(workspace.display().to_string());
    arguments.join(" ")
}

/// Decides which account the service runs as.
fn resolve_account(args: &InstallArgs) -> Result<ServiceAccount, Box<dyn std::error::Error>> {
    if args.system && args.use_current_user {
        return Err("--system and --use-current-user cannot both be given".into());
    }
    if args.system {
        return Ok(ServiceAccount::LocalSystem);
    }
    if !args.use_current_user {
        return Ok(ServiceAccount::Inherit);
    }

    let username = match &args.username {
        Some(name) => name.clone(),
        None => match std::env::var("NANOBOT_SERVICE_USERNAME") {
            Ok(name) if !name.trim().is_empty() => name,
            _ => current_username()?,
        },
    };

    // The password comes from the environment when it can. NSSM takes it as a
    // command-line argument, so a `--password` flag puts it in this process's
    // command line, where every other process on the machine can read it.
    let password = match &args.password {
        Some(value) => {
            eprintln!(
                "warning: the password was given on the command line, where other \
                 processes can read it. Prefer NANOBOT_SERVICE_PASSWORD."
            );
            value.clone()
        }
        None => std::env::var("NANOBOT_SERVICE_PASSWORD").unwrap_or_default(),
    };
    if password.is_empty() {
        return Err(
            "--use-current-user needs a password: set NANOBOT_SERVICE_PASSWORD, \
             or pass --password"
                .into(),
        );
    }

    Ok(ServiceAccount::CurrentUser { username, password })
}

/// The account the current process runs as, in `DOMAIN\user` form.
fn current_username() -> Result<String, Box<dyn std::error::Error>> {
    let output = std::process::Command::new("whoami").output()?;
    if !output.status.success() {
        return Err("could not determine the current user; pass --username".into());
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() {
        return Err("could not determine the current user; pass --username".into());
    }
    Ok(name)
}

/// The service name: the flag wins, then the config, then the default.
fn resolve_name(
    config: &Config,
    explicit: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(name) = explicit {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("--name cannot be empty".into());
        }
        return Ok(trimmed.to_string());
    }
    let configured = config.service.name.trim();
    if configured.is_empty() {
        Ok(DEFAULT_SERVICE_NAME.to_string())
    } else {
        Ok(configured.to_string())
    }
}

/// Loads the config, tolerating its absence.
///
/// A service can be installed before a config exists — the user may install
/// first and configure later. Refusing to install in that case would make the
/// command order mandatory for no good reason.
fn load_config(config_path: &Path) -> Result<Config, Box<dyn std::error::Error>> {
    match paths::load_from_path(&config_path.display().to_string()) {
        Ok((config, _)) => Ok(config),
        Err(nanobot_config::ConfigError::NotFound { .. }) => Ok(Config::default()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_SERVICE_NAME, InstallArgs, build_arguments, resolve_account, resolve_name,
    };
    use crate::service::ServiceAccount;
    use nanobot_config::Config;
    use std::path::Path;

    fn install_args() -> InstallArgs {
        InstallArgs {
            bin: None,
            command: "gateway".to_string(),
            workdir: None,
            system: false,
            use_current_user: false,
            password: None,
            username: None,
            no_auto_install_nssm: false,
            no_autostart: false,
        }
    }

    #[test]
    fn the_service_name_comes_from_the_flag_then_the_config_then_the_default() {
        let mut config = Config::default();
        assert_eq!(config.service.name, DEFAULT_SERVICE_NAME);

        config.service.name = "from-config".to_string();
        assert_eq!(
            resolve_name(&config, Some("from-flag")).unwrap(),
            "from-flag"
        );
        assert_eq!(resolve_name(&config, None).unwrap(), "from-config");

        config.service.name = "   ".to_string();
        assert_eq!(resolve_name(&config, None).unwrap(), DEFAULT_SERVICE_NAME);
    }

    #[test]
    fn an_empty_service_name_is_rejected() {
        let config = Config::default();
        let error = resolve_name(&config, Some("  ")).unwrap_err();
        assert!(error.to_string().contains("--name"), "{error}");
    }

    #[test]
    fn the_service_arguments_carry_absolute_config_and_workspace_paths() {
        // A service runs under a different account, so `~` would resolve to
        // that account's home directory rather than the installer's.
        let config = Config::default();
        let arguments =
            build_arguments(&config, Path::new("C:/data/nanobot/config.json"), "gateway");
        assert!(arguments.starts_with("gateway "), "{arguments}");
        assert!(
            arguments.contains("--config C:/data/nanobot/config.json"),
            "{arguments}"
        );
        assert!(arguments.contains("--workspace "), "{arguments}");
        // The workspace must be absolute, never a bare `~`.
        let workspace = arguments
            .split("--workspace ")
            .nth(1)
            .expect("workspace argument");
        assert!(!workspace.contains('~'), "{arguments}");
        assert!(Path::new(workspace).is_absolute(), "{arguments}");
    }

    #[test]
    fn no_account_flag_means_inherit() {
        let account = resolve_account(&install_args()).unwrap();
        assert_eq!(account, ServiceAccount::Inherit);
    }

    #[test]
    fn system_and_current_user_cannot_both_be_asked_for() {
        let mut args = install_args();
        args.system = true;
        args.use_current_user = true;
        let error = resolve_account(&args).unwrap_err();
        assert!(error.to_string().contains("cannot both"), "{error}");
    }
}
