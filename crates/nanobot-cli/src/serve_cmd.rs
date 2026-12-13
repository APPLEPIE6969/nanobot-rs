//! The `nanobot serve` command.
//!
//! An OpenAI-compatible HTTP surface over the same agent loop the gateway
//! drives. A client written against the OpenAI API works unchanged, so this is
//! the door that makes the project usable from anything rather than only from
//! Telegram.
//!
//! Headless, like the gateway: no TTY, nothing prompts. A service manager has
//! to be able to start it.

use crate::Cli;
use nanobot_config::{Config, paths};
use nanobot_tools::{AgentLoop, LoopConfig, shared_tools};
use std::sync::Arc;

/// Starts the API server and runs it until Ctrl-C.
///
/// # Errors
///
/// Returns a boxed error for configuration, provider-resolution and startup
/// failures. All of them are startup problems, and a process that exits
/// immediately with a clear message is far easier to diagnose than one that
/// dies silently under a service manager.
pub async fn run(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let config = load(cli)?;
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(paths::default_config_path);

    // The API's own key is separate from the provider's. It authenticates
    // callers, not the model, and confusing the two would mean putting a
    // credential in the wrong place.
    let api = config.api.clone();

    let (_, provider) = nanobot_provider::resolve(&config, None)?;
    let model = config.agents.defaults.model.clone();
    // The media directory is readable by the file tools: an uploaded file that
    // no tool can open is a file the agent cannot answer a question about.
    let media_root = paths::media_dir(&config_path);
    let agent = AgentLoop::with_extra_read_roots(
        Arc::new(nanobot_bus::SessionStore::new(paths::sessions_dir(
            &config_path,
        ))),
        provider,
        shared_tools(
            nanobot_tools::ToolPolicy::from_config(&config, workspace_root(&config))
                .with_extra_read_root(media_root.clone()),
        ),
        LoopConfig {
            model: model.clone(),
            temperature: Some(config.agents.defaults.temperature),
            max_tokens: Some(config.agents.defaults.max_tokens),
            history_messages: nanobot_tools::agent_loop::DEFAULT_HISTORY_MESSAGES,
            compact_trigger_chars: Some(nanobot_tools::agent_loop::COMPACT_TRIGGER_CHARS),
        },
        workspace_root(&config),
        vec![media_root.clone()],
    );

    eprintln!("nanobot API starting (model {model})");
    eprintln!(
        "  sessions: {}",
        paths::sessions_dir(&config_path).display()
    );

    // Uploaded media lives under the instance's media directory, namespaced by
    // channel the way upstream does it, so an API upload is not confused with
    // a Telegram download.
    let media_dir = paths::media_dir(&config_path).join("api");
    nanobot_api::serve_in(agent, &api, model, media_dir).await?;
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
