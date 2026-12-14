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
use nanobot_tools::{AgentLoop, LoopConfig, shared_tools_with_cron_and};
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
    // The cron service, so a job can be scheduled from an API conversation.
    let cron_store = nanobot_cron::CronStoreFile::new(
        paths::runtime_data_dir(&config_path)
            .join("cron")
            .join("jobs.json"),
    );
    let cron_service = nanobot_cron::CronService::open(cron_store)
        .ok()
        .map(Arc::new);
    let timezone = {
        let configured = config.agents.defaults.timezone.trim();
        if configured.is_empty() {
            "UTC".to_string()
        } else {
            configured.to_string()
        }
    };
    // The MCP servers. Connected before the registry is built, because a
    // server's tools have to be in the registry: an agent that cannot see a
    // tool cannot be asked to use it.
    let mut mcp = nanobot_mcp::McpManager::new();
    mcp.connect_all(&config.tools.mcp_servers)
        .await
        .unwrap_or_else(|err| {
            eprintln!("  mcp: not started ({err})");
        });
    let mcp_tools = mcp.tools().await;
    if !mcp_tools.is_empty() {
        eprintln!(
            "  mcp: {} tool(s) from {} server(s)",
            mcp_tools.len(),
            mcp.servers().len()
        );
    }
    // The skills, discovered from the workspace's own `skills` directory.
    let skills = Arc::new(nanobot_skills::SkillsLoader::new(
        workspace_root(&config),
        None,
        config.agents.defaults.disabled_skills.clone(),
    ));
    // The long-term memory.
    let memory = Arc::new(nanobot_memory::MemoryStore::new(workspace_root(&config)));

    // The bus, built before the tools: a subagent's result comes back through
    // it, and the spawn tool needs the manager that holds it.
    let bus = nanobot_bus::MessageBus::new();

    // The subagents. The manager is built before the registry because the
    // registry holds the `spawn` tool and the spawn tool holds the manager;
    // the registry slot breaks the cycle.
    let subagents = Arc::new(nanobot_subagent::SubagentManager::new(
        provider.clone(),
        model.clone(),
        workspace_root(&config),
        bus.clone(),
    ));
    subagents.set_max_concurrent(config.agents.defaults.max_concurrent_subagents as usize);

    let mut registry_tools = mcp_tools;
    registry_tools.push(Arc::new(nanobot_subagent::SpawnTool::new(
        subagents.clone(),
    )));
    let registry = shared_tools_with_cron_and(
        nanobot_tools::ToolPolicy::from_config(&config, workspace_root(&config))
            .with_extra_read_root(media_root.clone()),
        cron_service
            .clone()
            .map(|service| (service, timezone.clone())),
        Some(skills.clone()),
        registry_tools,
    );
    subagents.with_registry(registry.clone());

    let agent = AgentLoop::with_extra_read_roots(
        Arc::new(nanobot_bus::SessionStore::new(paths::sessions_dir(
            &config_path,
        ))),
        provider,
        registry,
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
    let agent = match cron_service.clone() {
        Some(service) => agent.with_cron(service),
        None => agent,
    };
    let agent = agent.with_skills(skills.clone());
    let agent = agent.with_memory(memory.clone());
    let triggers = Arc::new(nanobot_tools::TriggerStore::new(
        paths::runtime_data_dir(&config_path).join("triggers.json"),
    ));
    let agent = agent.with_triggers(triggers);

    eprintln!("nanobot API starting (model {model})");
    eprintln!(
        "  sessions: {}",
        paths::sessions_dir(&config_path).display()
    );

    // The cron runner, so a job scheduled from an API conversation fires. A
    // job that is stored but never runs is worse than no job at all.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    if let Some(service) = cron_service.clone() {
        let runner = Arc::new(nanobot_tools::CronRunner::new(
            service.clone(),
            agent.clone(),
            bus.clone(),
            config.agents.defaults.unified_session,
        ));
        let executor: Arc<dyn nanobot_cron::CronExecutor> = runner;
        let cron_stop = stop_rx.clone();
        let counted = service.clone();
        tokio::spawn(async move {
            nanobot_tools::cron_runner::run_cron(service, executor, cron_stop).await;
        });
        eprintln!("  cron: {} job(s)", counted.list(true).len());
    }
    // The bus is held so the inbound queue stays open for the process's life.
    let _bus = bus.clone();
    let _stop = stop_tx;
    // Subscribed so a cron job's reply has somewhere to go. Without a
    // receiver the bus refuses the publish and the run is recorded as a
    // failure — and the API's caller sees the reply in the transcript on their
    // next request with the same session id.
    let _keepalive = bus.subscribe_outbound();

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
        command: Some(crate::Command::Status),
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
