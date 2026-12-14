//! `nanobot` — the command-line entry point.
//!
//! Phase A ships only `status`, which needs no network access and no credentials.
//! Commands are added in later phases; see `PLAN.md` §9.
//!
//! ## Memory
//!
//! One-shot commands load config, render a bounded report, and exit. Nothing
//! long-lived is allocated here — the gateway in `nanobot-gateway` is the
//! process that must respect the RSS budgets in `PLAN.md` §2.1.

mod agent;
mod gateway_cmd;
mod info_cmd;
mod onboard_cmd;
mod process_cmd;
mod serve_cmd;
mod service;
mod service_cmd;
mod status;
mod trigger_cmd;

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use nanobot_config::{Config, ConfigError, ProviderSpec, paths};

use agent::Output;
use status::ConfigPresence;

#[derive(Debug, Parser)]
#[command(
    name = "nanobot",
    version,
    about = "Personal AI Assistant",
    long_about = None,
    disable_help_subcommand = true
)]
struct Cli {
    /// Override the config file path.
    #[arg(short = 'c', long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Override the workspace directory.
    #[arg(short = 'w', long, global = true, value_name = "PATH")]
    workspace: Option<PathBuf>,

    /// Increase log verbosity. Repeat for more detail.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Clone, Subcommand)]
enum Command {
    /// Show runtime, provider, and channel status.
    Status,
    /// Run the agent. With `--message`, one turn and exit.
    Agent {
        /// Send this message and exit.
        #[arg(short = 'm', long = "message", value_name = "TEXT")]
        message: Option<String>,

        /// Print the reply only when it is complete instead of as it streams.
        #[arg(long)]
        buffered: bool,
    },

    /// Run the long-lived gateway. Headless: needs no TTY.
    Gateway {
        /// Start as a detached background process and return.
        #[arg(long)]
        background: bool,
    },

    /// Serve an OpenAI-compatible API. Headless: needs no TTY.
    Serve,

    /// Set up this machine: write the config, create the workspace, and say
    /// what is still missing.
    Onboard {
        /// Ask which provider and model to use.
        ///
        /// Without this, onboarding reads the environment and infers both.
        #[arg(long)]
        wizard: bool,
    },

    /// Manage the Windows service registration. Windows only.
    Service {
        #[command(subcommand)]
        command: service_cmd::ServiceCommand,

        #[command(flatten)]
        args: service_cmd::ServiceArgs,
    },

    /// List the conversations, most recent first.
    Sessions,

    /// Show which channels are enabled and configured.
    Channels,

    /// Print the tail of the log files.
    Logs {
        /// How many lines to show per file.
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
    },

    /// Manage the local triggers: named prompts bound to a chat.
    Trigger {
        #[command(subcommand)]
        command: trigger_cmd::TriggerCommand,
    },

    /// Stop the background gateway.
    Stop,

    /// Restart the background gateway.
    Restart,
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);

    // Before anything reads the environment, and therefore before config
    // resolution. `${VAR}` in config.json has to see a value defined in `.env`,
    // or `nanobot status` reports the variable as unset on a machine where it is
    // in fact sitting in a file next to the project.
    let dotenv = load_dotenv_files();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let outcome = runtime.block_on(run(cli));
    // Reported after the command, so it never interleaves into a piped reply.
    for note in dotenv.notes() {
        tracing::debug!("{note}");
    }

    match outcome {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            // Errors go to stderr so the caller can distinguish them from the
            // report, which goes to stdout.
            eprintln!("error: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Which `.env` files were found, for diagnostics.
///
/// Kept as data rather than printed inline because `nanobot agent -m` pipes its
/// reply to stdout and a stray line there corrupts it.
#[derive(Debug, Default)]
struct DotenvReport {
    /// `(path, variables defined, variables already in the environment)`.
    loaded: Vec<(std::path::PathBuf, usize, usize)>,
}

impl DotenvReport {
    /// Human-readable notes. Names files and variable counts, never values.
    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        for (path, defined, skipped) in &self.loaded {
            notes.push(format!(
                "loaded .env {} ({defined} variable(s), {skipped} already in the environment)",
                path.display()
            ));
        }
        notes
    }
}

/// Loads `.env` from the working directory, then from the config directory.
///
/// Precedence follows the shell convention: a variable already exported in the
/// real environment always wins, so `OPENROUTER_API_KEY=... nanobot agent -m`
/// overrides the file. `dotenvy::from_path` does not overwrite existing values,
/// which is exactly the behaviour wanted here.
///
/// A missing file is not an error. Every credential may equally come from the
/// real environment, and failing to start because there is no `.env` would break
/// a machine configured the other way. A *malformed* file is reported, because
/// silently ignoring it leaves credentials unset and surfaces later as an
/// unrelated auth failure.
fn load_dotenv_files() -> DotenvReport {
    let mut report = DotenvReport::default();

    let mut candidates: Vec<std::path::PathBuf> = vec![std::path::PathBuf::from(".env")];
    // A service account or scheduled task has no useful working directory, so the
    // config directory is checked as well. ~/.nanobot/.env is last so a
    // project-local file wins.
    if let Some(dir) = paths::default_config_path().parent() {
        candidates.push(dir.join(".env"));
    }

    for path in candidates {
        if !path.is_file() {
            continue;
        }
        // Counted before loading so the note can distinguish "this file defined
        // it" from "it was already exported and the file was ignored".
        let entries: Vec<(String, String)> = match dotenvy::from_path_iter(&path) {
            Ok(iter) => iter.flatten().collect(),
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "could not parse .env");
                continue;
            }
        };
        let defined = entries.len();
        let already_set = entries
            .iter()
            .filter(|(key, _)| std::env::var_os(key).is_some())
            .count();
        match dotenvy::from_path(&path) {
            Ok(()) => report.loaded.push((path, defined, already_set)),
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "could not parse .env");
            }
        }
    }
    report
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command.clone() {
        // No subcommand: an interactive conversation, which is what a user
        // typing `nanobot` and pressing Enter expects.
        None => cmd_interactive(&cli).await,
        Some(Command::Status) => cmd_status(&cli),
        Some(Command::Gateway { background }) => gateway_cmd::run(&cli, background).await,
        Some(Command::Serve) => serve_cmd::run(&cli).await,
        Some(Command::Onboard { wizard }) => {
            let outcome = onboard_cmd::run(&cli, wizard)?;
            onboard_cmd::report(&outcome);
            Ok(())
        }
        Some(Command::Service { command, args }) => {
            service_cmd::run(cli.config.as_deref(), &args, &command)
        }
        Some(Command::Agent { message, buffered }) => {
            cmd_agent(cli.config.as_deref(), &cli.workspace, message, buffered).await
        }
        Some(Command::Sessions) => info_cmd::sessions(&cli),
        Some(Command::Channels) => info_cmd::channels(&cli),
        Some(Command::Logs { lines }) => info_cmd::logs(&cli, lines),
        Some(Command::Trigger { ref command }) => trigger_cmd::run(&cli, command),
        Some(Command::Stop) => cmd_stop(&cli),
        Some(Command::Restart) => cmd_restart(&cli),
    }
}

/// The paths the background gateway uses for this instance.
fn process_paths(cli: &Cli) -> process_cmd::ProcessPaths {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(nanobot_config::paths::default_config_path);
    process_cmd::ProcessPaths::in_data_dir(&nanobot_config::paths::runtime_data_dir(&config_path))
}

/// Stops the background gateway.
fn cmd_stop(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let paths = process_paths(cli);
    match process_cmd::stop(&paths) {
        Ok(()) => {
            println!("The gateway is stopped.");
            Ok(())
        }
        Err(process_cmd::ProcessError::NotRunning) => {
            println!("The gateway is not running.");
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Restarts the background gateway.
fn cmd_restart(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let paths = process_paths(cli);
    match process_cmd::stop(&paths) {
        Ok(()) | Err(process_cmd::ProcessError::NotRunning) => {}
        Err(err) => return Err(err.into()),
    }
    let (config, resolved, _, load_error) = load_runtime_config(cli);
    if let Some(err) = load_error {
        return Err(err.into());
    }
    let workspace = match &cli.workspace {
        Some(explicit) => explicit.clone(),
        None => nanobot_config::paths::workspace_path(&config),
    };
    let executable = std::env::current_exe()
        .map_err(|err| format!("could not find this executable to restart the gateway: {err}"))?;
    let state = process_cmd::start_background(&paths, &executable, &resolved, &workspace)?;
    println!(
        "The gateway restarted in the background (pid {}).",
        state.pid
    );
    Ok(())
}

/// Runs one agent turn, or reports why it cannot run.
///
/// # Errors
///
/// Returns a boxed error carrying the provider failure, so the CLI can print it
/// and exit non-zero without a second error type.
async fn cmd_agent(
    config_path: Option<&std::path::Path>,
    workspace: &Option<PathBuf>,
    message: Option<String>,
    buffered: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli {
        config: config_path.map(std::path::Path::to_path_buf),
        workspace: workspace.clone(),
        verbose: 0,
        command: Some(Command::Status),
    };
    let (config, resolved_path, presence, load_error) = load_runtime_config(&cli);
    if let Some(err) = load_error {
        return Err(err.into());
    }
    if presence == ConfigPresence::Missing {
        return Err("no config file found; run `nanobot onboard` first".into());
    }

    let prompt = match message {
        Some(prompt) => prompt,
        // No `--message`: an interactive conversation.
        None => {
            let mut output = Output::Stream(std::io::stdout());
            return cmd_interactive_with(cli.config.as_deref(), &cli.workspace, &mut output).await;
        }
    };
    if prompt.trim().is_empty() {
        return Ok(());
    }

    let mut output = if buffered {
        Output::Buffered
    } else {
        Output::Stream(std::io::stdout())
    };

    // Same readiness check `status` uses, so an unset `${VAR}` is named here too
    // rather than becoming an opaque 401 from the provider.
    if let Some(problem) = provider_setup_problem(&config).err() {
        return Err(problem.into());
    }

    let outcome = agent::run_once(&config, &resolved_path, &prompt, &mut output).await?;

    // Diagnostics go to stderr so they never contaminate a piped reply.
    if outcome.usage.input_tokens > 0 || outcome.usage.output_tokens > 0 {
        eprintln!(
            "[{}] {} in / {} out",
            outcome.provider, outcome.usage.input_tokens, outcome.usage.output_tokens
        );
    }

    // A reasoning model can spend its whole budget before emitting any content.
    // Silence here reads as a crash, so say what actually happened. Applies to
    // buffered mode too: previously it exited 0 with no output at all, which is the
    // same silent failure wearing a different hat.
    if outcome.text_was_empty() {
        eprintln!(
            "note: the model returned no text. If it hit maxTokens ({}), \
             raise agents.defaults.maxTokens.",
            config.agents.defaults.max_tokens
        );
    }
    Ok(())
}

/// Runs an interactive conversation on the terminal.
///
/// # Errors
///
/// Returns an error when the configuration or the provider is not usable.
async fn cmd_interactive(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let mut output = Output::Stream(std::io::stdout());
    cmd_interactive_with(cli.config.as_deref(), &cli.workspace, &mut output).await
}

/// Runs an interactive conversation with a chosen output.
///
/// # Errors
///
/// Returns an error when the configuration or the provider is not usable.
async fn cmd_interactive_with(
    config_path: Option<&std::path::Path>,
    workspace: &Option<PathBuf>,
    output: &mut Output,
) -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli {
        config: config_path.map(std::path::Path::to_path_buf),
        workspace: workspace.clone(),
        verbose: 0,
        command: None,
    };
    let (config, resolved, presence, load_error) = load_runtime_config(&cli);
    if let Some(err) = load_error {
        return Err(err.into());
    }
    if presence == ConfigPresence::Missing {
        return Err("no config file found; run `nanobot onboard` first".into());
    }
    if let Some(problem) = provider_setup_problem(&config).err() {
        return Err(problem.into());
    }
    agent::run_interactive(&config, &resolved, output).await?;
    Ok(())
}

/// Loads config for a command, reporting which failure mode occurred.
fn load_runtime_config(cli: &Cli) -> (Config, PathBuf, ConfigPresence, Option<String>) {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(paths::default_config_path);

    match paths::load_from_path(&config_path.display().to_string()) {
        Ok((mut config, resolved)) => {
            if let Some(workspace) = &cli.workspace {
                config.agents.defaults.workspace = workspace.display().to_string();
            }
            (config, resolved, ConfigPresence::Present, None)
        }
        Err(ConfigError::NotFound { .. }) => {
            let mut config = Config::default();
            if let Some(workspace) = &cli.workspace {
                config.agents.defaults.workspace = workspace.display().to_string();
            }
            (config, config_path, ConfigPresence::Missing, None)
        }
        // A present but invalid config should explain itself rather than being
        // silently replaced by defaults, which would hide a real misconfiguration.
        Err(err) => {
            let mut config = Config::default();
            if let Some(workspace) = &cli.workspace {
                config.agents.defaults.workspace = workspace.display().to_string();
            }
            (
                config,
                config_path,
                ConfigPresence::Present,
                Some(err.to_string()),
            )
        }
    }
}

fn cmd_status(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let (config, config_path, presence, load_error) = load_runtime_config(cli);

    let workspace = match &cli.workspace {
        Some(explicit) => explicit.clone(),
        None => paths::workspace_path(&config),
    };
    let workspace_display = workspace.display().to_string();
    let workspace_exists = workspace.is_dir();

    // Distinguish "the config is broken" from "no provider is set up yet", since
    // the remedy is different in each case.
    let problem = match load_error {
        Some(err) => Some(err),
        None => provider_setup_problem(&config).err(),
    };

    let config_display = config_path.display().to_string();
    let report = status::build(
        &config,
        &config_display,
        presence,
        &workspace_display,
        workspace_exists,
        problem,
    );

    for line in status::render(&report) {
        println!("{line}");
    }
    Ok(())
}

/// Returns why the agent cannot run yet, or `Ok(())` when it can.
///
/// Mirrors upstream's readiness check: a provider must be resolved *and* usable.
/// Resolution alone is not enough, because an unresolved provider is usually the
/// symptom of a missing key rather than an ambiguous model name.
fn provider_setup_problem(config: &Config) -> Result<(), String> {
    let model = &config.agents.defaults.model;
    let forced = &config.agents.defaults.provider;

    // Checked first so an unset `${VAR}` is named directly, rather than sent to
    // the provider as a literal credential and reported as an opaque 401.
    if let Some(reference) = unresolved_key_reference(config) {
        return Err(reference);
    }

    if forced != "auto" && !forced.trim().is_empty() {
        if let Some(spec) = nanobot_config::find_by_name(forced) {
            return match config.builtin_provider(spec.name) {
                Some(cfg) if cfg.is_usable() => Ok(()),
                Some(_) | None => Err(describe_missing(spec)),
            };
        }
        if let Some((_, cfg)) = config.custom_provider(forced) {
            return if cfg.is_usable() {
                Ok(())
            } else {
                Err(format!("providers.{forced} needs an apiKey or apiBase"))
            };
        }
        return Err(format!("unknown provider '{forced}'"));
    }

    match config.match_provider(Some(model)) {
        Some(found) if found.config.is_usable() => Ok(()),
        Some(found) => Err(format!(
            "providers.{} needs an apiKey or apiBase",
            found.name
        )),
        None => Err(format!("could not match a provider for model '{model}'")),
    }
}

/// Names the environment variable a credential is waiting on.
///
/// Scans the resolved provider when routing succeeds, and otherwise every typed
/// and custom slot, so the message is still useful when routing failed because
/// the key was the missing piece.
fn unresolved_key_reference(config: &Config) -> Option<String> {
    let describe = |cfg: &nanobot_config::ProviderConfig| {
        cfg.unresolved_key_reference().map(|reference| {
            format!(
                "{reference} is not set — export the variable it names, or give \
                 providers.<name>.apiKey a literal value"
            )
        })
    };

    if let Some(found) = config.match_provider(Some(&config.agents.defaults.model)) {
        return describe(&found.config);
    }

    // Routing failed, quite possibly *because* the key was unresolved. Scan every
    // slot — typed, built-in, and custom — so the variable can still be named.
    nanobot_config::PROVIDERS
        .iter()
        .filter_map(|spec| config.builtin_provider(spec.name))
        .chain(config.custom_providers().into_iter().map(|(_, cfg)| cfg))
        .find_map(|cfg| describe(&cfg))
}

fn describe_missing(spec: &ProviderSpec) -> String {
    if spec.is_local {
        format!("providers.{} needs an apiBase", spec.name)
    } else if spec.is_oauth {
        format!("providers.{} needs `nanobot provider login`", spec.name)
    } else {
        format!("providers.{} needs an apiKey", spec.name)
    }
}

/// Configures logging to stderr.
///
/// `status` writes its report to stdout and `agent -m` writes the reply to
/// stdout, so logs must never be interleaved into either.
fn init_logging(verbose: u8) {
    use tracing_subscriber::EnvFilter;

    let default = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = EnvFilter::try_from_env("NANOBOT_LOG").unwrap_or_else(|_| EnvFilter::new(default));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
