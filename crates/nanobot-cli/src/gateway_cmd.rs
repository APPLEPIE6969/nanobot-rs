//! The `nanobot gateway` command.
//!
//! Headless and long-lived. Builds the bus and the agent loop, then pumps
//! messages between them until interrupted.
//!
//! No TTY is required and nothing prompts: a gateway that asks a question on a
//! machine with no terminal either hangs or fails, and neither is a useful
//! behaviour for a service that should be started by a service manager.

use crate::Cli;
use nanobot_bus::MessageBus;
use nanobot_config::{Config, paths};
use nanobot_provider::Provider;
use nanobot_tools::{AgentLoop, Gateway, LoopConfig, shared_tools};
use std::sync::Arc;

/// Starts the gateway and runs it until Ctrl-C.
///
/// # Errors
///
/// Returns a boxed error for configuration and provider-resolution failures.
/// Both are startup problems, and both are clearer than exiting silently and
/// leaving a service manager to report a process that died immediately.
pub async fn run(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let config = load(cli)?;
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(paths::default_config_path);

    let (_, provider) = nanobot_provider::resolve(&config, None)?;
    let model = config.agents.defaults.model.clone();
    let agent = AgentLoop::new(
        Arc::new(nanobot_bus::SessionStore::new(paths::sessions_dir(
            &config_path,
        ))),
        provider,
        shared_tools(workspace_root(&config)),
        LoopConfig {
            model,
            temperature: Some(config.agents.defaults.temperature),
            max_tokens: Some(config.agents.defaults.max_tokens),
            history_messages: nanobot_tools::agent_loop::DEFAULT_HISTORY_MESSAGES,
        },
    );

    let bus = MessageBus::new();
    let (sink, inbound) = bus.clone().into_parts();
    let gateway = Gateway::from_parts(Arc::new(bus), inbound, sink.clone());
    let shutdown = gateway.shutdown_handle();
    // Held for the process lifetime: dropping the last sink closes the inbound
    // queue and the gateway exits as though shut down cleanly.
    let _inbound_sink = sink;

    // Subscribed here so a reply has somewhere to go even before a channel
    // attaches. Without a subscriber `publish_outbound` fails and the reply is
    // dropped, which would look like the agent ignoring the user.
    let _keepalive = gateway.outbound().subscribe_outbound();

    eprintln!("nanobot gateway started (model {})", agent.model_name());
    eprintln!(
        "  sessions: {}",
        paths::sessions_dir(&config_path).display()
    );
    eprintln!("  Ctrl-C to stop");

    tokio::spawn(async move {
        // Ctrl-C is the documented way to stop, and a service manager sends it.
        // A hard kill is the alternative and it skips the drain, so in-flight
        // turns would be lost mid-answer.
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("nanobot gateway shutting down");
            shutdown.shutdown();
        }
    });

    gateway
        .run(agent, config.agents.defaults.unified_session)
        .await?;
    Ok(())
}

/// Loads config, or explains precisely what is missing.
fn load(cli: &Cli) -> Result<Config, Box<dyn std::error::Error>> {
    let probe = Cli {
        config: cli.config.clone(),
        workspace: cli.workspace.clone(),
        verbose: cli.verbose,
        command: crate::Command::Status,
    };
    let (config, _path, _presence, error) = crate::load_runtime_config(&probe);
    if let Some(problem) = error {
        return Err(problem.into());
    }
    Ok(config)
}

/// Where tools are rooted.
///
/// Never empty: an empty path resolves tool paths against the process's
/// current directory, so `read_file("notes.md")` would mean something different
/// depending on where the service manager started the process.
fn workspace_root(config: &Config) -> std::path::PathBuf {
    let configured = config.agents.defaults.workspace.trim();
    if configured.is_empty() {
        paths::default_workspace_path()
    } else {
        paths::workspace_path(config)
    }
}

/// Keeps the unused-import warning honest about the provider trait.
#[allow(dead_code)]
fn _assert_provider_is_object_safe(_p: &dyn Provider) {}
