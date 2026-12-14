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
use nanobot_tools::{AgentLoop, Gateway, LoopConfig, shared_tools_with_cron_and};
use std::sync::Arc;

/// Starts the gateway and runs it until Ctrl-C.
///
/// With `background`, the gateway is started as a detached child process and
/// this returns immediately.
///
/// # Errors
///
/// Returns a boxed error for configuration and provider-resolution failures.
/// Both are startup problems, and both are clearer than exiting silently and
/// leaving a service manager to report a process that died immediately.
pub async fn run(cli: &Cli, background: bool) -> Result<(), Box<dyn std::error::Error>> {
    let config = load(cli)?;
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(paths::default_config_path);

    if background {
        return start_background(cli, &config, &config_path);
    }

    let (_, provider) = nanobot_provider::resolve(&config, None)?;
    let model = config.agents.defaults.model.clone();
    // The media directory is readable by the file tools: a Telegram download
    // that no tool can open is a download the agent cannot answer about.
    let media_root = paths::media_dir(&config_path);
    // One pairing store, shared by the channel that issues the codes and the
    // loop that approves them.
    let pairing = Arc::new(nanobot_pairing::PairingStore::new(
        paths::runtime_data_dir(&config_path).join("pairing.json"),
    ));
    // The cron service. A job that is stored but never runs is worse than no
    // job at all, so the runner starts with the gateway and stops with it.
    //
    // Built *before* the agent loop, because the loop's registry has to carry
    // the cron tool: an agent that cannot see the tool cannot be asked to
    // schedule anything.
    let cron_store = nanobot_cron::CronStoreFile::new(
        paths::runtime_data_dir(&config_path)
            .join("cron")
            .join("jobs.json"),
    );
    let cron_service = match nanobot_cron::CronService::open(cron_store) {
        Ok(service) => {
            // Recomputed at startup: a job whose time passed while the process
            // was down should run when it comes back rather than waiting a
            // whole interval.
            service.recompute();
            Some(Arc::new(service))
        }
        Err(err) => {
            eprintln!("  cron: not started ({err})");
            None
        }
    };
    let cron_count = cron_service
        .as_ref()
        .map(|s| s.list(true).len())
        .unwrap_or(0);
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
    //
    // A server that cannot be reached is skipped, not fatal. One broken MCP
    // server must not stop the agent from running.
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
    // The long-term memory: MEMORY.md goes into the prompt, and every turn is
    // written to the history log for a later consolidation.
    let memory = Arc::new(nanobot_memory::MemoryStore::new(workspace_root(&config)));

    // The bus, built before the tools: a subagent's result comes back through
    // it, and the spawn tool needs the manager that holds it.
    let bus = MessageBus::new();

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
            model,
            temperature: Some(config.agents.defaults.temperature),
            max_tokens: Some(config.agents.defaults.max_tokens),
            history_messages: nanobot_tools::agent_loop::DEFAULT_HISTORY_MESSAGES,
            compact_trigger_chars: Some(nanobot_tools::agent_loop::COMPACT_TRIGGER_CHARS),
        },
        workspace_root(&config),
        vec![media_root.clone()],
    )
    .with_pairing(pairing.clone());
    let agent = match cron_service.clone() {
        Some(service) => agent.with_cron(service),
        None => agent,
    };
    let agent = agent.with_skills(skills.clone());
    let agent = agent.with_memory(memory.clone());
    // The local triggers: named prompts bound to a chat. The store reads the
    // file on every access, so a trigger added from the CLI is available here
    // without a restart.
    let triggers = Arc::new(nanobot_tools::TriggerStore::new(
        paths::runtime_data_dir(&config_path).join("triggers.json"),
    ));
    let agent = agent.with_triggers(triggers);

    let (sink, inbound) = bus.clone().into_parts();
    let gateway = Gateway::from_parts(Arc::new(bus.clone()), inbound, sink.clone());
    let shutdown = gateway.shutdown_handle();
    let shutdown_tx = shutdown.subscribe();
    // Held for the process lifetime: dropping the last sink closes the inbound
    // queue and the gateway exits as though shut down cleanly.
    let _inbound_sink = sink;

    // Subscribed here so a reply has somewhere to go even before a channel
    // attaches. Without a subscriber `publish_outbound` fails and the reply is
    // dropped, which would look like the agent ignoring the user.
    let _keepalive = gateway.outbound().subscribe_outbound();

    // The cron service runs alongside the gateway.
    if let Some(service) = cron_service {
        let runner = Arc::new(nanobot_tools::CronRunner::new(
            service.clone(),
            agent.clone(),
            bus.clone(),
            config.agents.defaults.unified_session,
        ));
        let executor: Arc<dyn nanobot_cron::CronExecutor> = runner;
        let cron_stop = shutdown_tx.clone();
        tokio::spawn(async move {
            nanobot_tools::cron_runner::run_cron(service, executor, cron_stop).await;
        });
        eprintln!("  cron: {cron_count} job(s)");
    }

    // The heartbeat: a periodic check that speaks only when it has something
    // worth saying. The tasks live in the workspace's HEARTBEAT.md; the
    // notification gate decides whether the result is worth delivering.
    if config.gateway.heartbeat.enabled {
        let interval = config.gateway.heartbeat.interval_s.max(60);
        let sessions = Arc::new(nanobot_bus::SessionStore::new(paths::sessions_dir(
            &config_path,
        )));
        let enabled_channels: Vec<String> =
            if nanobot_tools::telegram_channel::should_start(&config) {
                vec!["telegram".to_string()]
            } else {
                Vec::new()
            };
        let heartbeat = Arc::new(nanobot_tools::Heartbeat::new(
            agent.clone(),
            bus.clone(),
            workspace_root(&config),
        ));
        let stop = shutdown_tx.clone();
        eprintln!("  heartbeat: every {interval}s");
        tokio::spawn(async move {
            let mut stop = stop;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(interval)) => {}
                    _ = stop.changed() => return,
                }
                // The target is picked fresh each time: the chat the user was
                // last in is the one a background result belongs in.
                let (channel, chat_id) = heartbeat.pick_target(&sessions, &enabled_channels);
                heartbeat.with_target(channel, chat_id);
                heartbeat.tick().await;
            }
        });
    }

    eprintln!("nanobot gateway started (model {})", agent.model_name());
    eprintln!(
        "  sessions: {}",
        paths::sessions_dir(&config_path).display()
    );

    // A channel starts only when it is both enabled and configured. Both checks
    // matter: a disabled channel must not start at all, and an enabled one with
    // no token must fail loudly rather than open a connection that never
    // delivers.
    if nanobot_tools::telegram_channel::should_start(&config) {
        match nanobot_tools::TelegramConfig::from_config(&config) {
            Ok(mut cfg) => {
                // The channel and the loop share one pairing store, so a code
                // the sender was given is the code `/pairing approve` acts on.
                cfg.pairing = Some(pairing.clone());
                // A voice note is transcribed before the agent sees it. The
                // service is optional: without one, a voice message still
                // arrives, with a note that it could not be transcribed.
                cfg.transcriber = nanobot_tools::transcription::OpenAiTranscriber::from_config(
                    &config,
                )
                .map(|transcriber| {
                    Arc::new(transcriber) as nanobot_tools::transcription::SharedTranscriber
                });
                cfg.max_audio_bytes = (config.transcription.max_upload_mb as u64) * 1024 * 1024;
                match nanobot_tools::TelegramChannel::new(cfg, gateway.sink()) {
                    Ok(channel) => {
                        let bus = gateway.outbound();
                        let stop = shutdown_tx.clone();
                        let name = "telegram".to_string();
                        tokio::spawn(async move {
                            // Verify before polling. A bad token otherwise shows up as a
                            // channel that quietly never receives anything.
                            match channel.verify().await {
                                Ok(username) => eprintln!("  {name}: connected as @{username}"),
                                Err(err) => {
                                    eprintln!("  {name}: not started ({err})");
                                    return;
                                }
                            }
                            channel.run(bus, stop).await;
                        });
                        eprintln!("  telegram: enabled");
                    }
                    Err(err) => eprintln!("  telegram: enabled but {err}"),
                }
            }
            Err(err) => eprintln!("  telegram: enabled but {err}"),
        }
    } else {
        eprintln!("  telegram: disabled");
    }

    // Discord. The same rule as Telegram: enabled *and* configured, or it
    // does not start at all.
    if nanobot_channel_discord::should_start(&config) {
        match nanobot_channel_discord::DiscordConfig::from_config(&config) {
            Ok(mut cfg) => {
                cfg.pairing = Some(pairing.clone());
                match nanobot_channel_discord::DiscordChannel::new(
                    cfg,
                    gateway.sink(),
                    gateway.outbound(),
                    media_root.clone(),
                ) {
                    Ok(channel) => {
                        let bus = gateway.outbound();
                        let stop = shutdown_tx.clone();
                        let name = "discord".to_string();
                        tokio::spawn(async move {
                            // Verify before connecting. A bad token otherwise
                            // shows up as a channel that quietly never receives
                            // anything.
                            match channel.verify().await {
                                Ok(username) => eprintln!("  {name}: connected as @{username}"),
                                Err(err) => {
                                    eprintln!("  {name}: not started ({err})");
                                    return;
                                }
                            }
                            channel.run(bus, stop).await;
                        });
                    }
                    Err(err) => eprintln!("  discord: enabled but {err}"),
                }
            }
            Err(err) => eprintln!("  discord: enabled but {err}"),
        }
    } else {
        eprintln!("  discord: disabled");
    }

    // Slack. The same rule as Telegram and Discord: enabled *and* configured,
    // or it does not start at all.
    if nanobot_channel_slack::should_start(&config) {
        match nanobot_channel_slack::SlackConfig::from_config(&config) {
            Ok(mut cfg) => {
                cfg.pairing = Some(pairing.clone());
                match nanobot_channel_slack::SlackChannel::new(
                    cfg,
                    gateway.sink(),
                    gateway.outbound(),
                ) {
                    Ok(channel) => {
                        let bus = gateway.outbound();
                        let stop = shutdown_tx.clone();
                        let name = "slack".to_string();
                        tokio::spawn(async move {
                            // Verify before connecting. A bad token otherwise
                            // shows up as a channel that quietly never receives
                            // anything.
                            match channel.verify().await {
                                Ok(user_id) => eprintln!("  {name}: connected as {user_id}"),
                                Err(err) => {
                                    eprintln!("  {name}: not started ({err})");
                                    return;
                                }
                            }
                            channel.run(bus, stop).await;
                        });
                    }
                    Err(err) => eprintln!("  slack: enabled but {err}"),
                }
            }
            Err(err) => eprintln!("  slack: enabled but {err}"),
        }
    } else {
        eprintln!("  slack: disabled");
    }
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

/// Starts the gateway as a detached child process.
///
/// The child's output goes to the instance's log file, and a state file
/// records what it is so that `nanobot stop` can find it again.
fn start_background(
    cli: &Cli,
    config: &Config,
    config_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let paths =
        crate::process_cmd::ProcessPaths::in_data_dir(&paths::runtime_data_dir(config_path));
    let executable =
        std::env::current_exe().map_err(|err| format!("could not find this executable: {err}"))?;
    let workspace = match &cli.workspace {
        Some(explicit) => explicit.clone(),
        None => paths::workspace_path(config),
    };
    let state = crate::process_cmd::start_background(&paths, &executable, config_path, &workspace)?;
    println!(
        "The gateway started in the background (pid {}).\nLogs: {}",
        state.pid, state.log_path
    );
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

/// Keeps the unused-import warning honest about the provider trait.
#[allow(dead_code)]
fn _assert_provider_is_object_safe(_p: &dyn Provider) {}
