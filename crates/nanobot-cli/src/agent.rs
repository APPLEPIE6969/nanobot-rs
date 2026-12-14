//! One-shot and interactive agent commands.
//!
//! `nanobot agent -m "..."` runs a single turn and exits. The long-lived gateway
//! lives in `nanobot-gateway` (Phase D); this module is deliberately small so a
//! one-shot invocation allocates nothing that outlives the process.
//!
//! ## Memory
//!
//! A one-shot holds exactly one request and one response. The response text is
//! bounded by the provider's own limits and by `max_tokens` from config; see
//! `PLAN.md` §2.1.

use std::io::Write as _;

use nanobot_bus::SessionStore;
use nanobot_config::Config;
use nanobot_config::paths::{media_dir, sessions_dir};
use nanobot_provider::{EventSink, GenerationSettings, StreamEvent};
use nanobot_tools::{AgentLoop, LoopConfig, LoopError, shared_tools};
use nanobot_types::InboundMessage;
use nanobot_types::ProviderError;

/// Where streamed text goes.
///
/// Streaming exists so a chat channel can render tokens as they arrive. On a
/// terminal the equivalent is writing each delta immediately rather than
/// buffering the whole reply, because a long answer would otherwise appear to
/// hang.
pub enum Output {
    /// Collect and print once at the end.
    Buffered,
    /// Print each delta as it arrives.
    Stream(std::io::Stdout),
}

impl Output {
    /// Writes a line of non-streamed output.
    fn print_line(&mut self, text: &str) {
        match self {
            Self::Buffered => println!("{text}"),
            Self::Stream(out) => {
                let _ = writeln!(out, "{text}");
            }
        }
    }

    /// Writes a streamed delta with no trailing newline.
    fn print_delta(&mut self, text: &str) {
        match self {
            // Buffered mode still needs the text eventually, so it is collected by
            // the sink and printed by `finish`.
            Self::Buffered => {}
            Self::Stream(out) => {
                let _ = write!(out, "{text}");
                let _ = out.flush();
            }
        }
    }

    /// Ends the streamed line, if one is open.
    fn finish_line(&mut self) {
        if let Self::Stream(out) = self {
            let _ = writeln!(out);
            let _ = out.flush();
        }
    }
}

/// Tracks whether any non-whitespace text was emitted.
///
/// A shared flag rather than the text itself: streaming deliberately does not
/// retain the reply, and this is all the caller needs to know about it.
/// `AtomicBool` rather than `Cell` because `EventSink` requires `Send`.
#[derive(Debug, Default)]
struct TextCounter {
    saw_text: std::sync::atomic::AtomicBool,
}

impl TextCounter {
    fn saw_text(&self) -> bool {
        self.saw_text.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn mark(&self) {
        self.saw_text
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Prints deltas straight to stdout as they arrive.
struct StreamingPrinter<'a> {
    output: &'a mut Output,
    counter: &'a TextCounter,
}

impl EventSink for StreamingPrinter<'_> {
    fn on_event(&mut self, event: StreamEvent) -> Result<(), ProviderError> {
        match event {
            StreamEvent::TextDelta(delta) => {
                if !delta.trim().is_empty() {
                    self.counter.mark();
                }
                self.output.print_delta(&delta);
            }
            // Reasoning is not printed on the terminal by default: it is long and
            // low-signal, and channels render it as a subordinate trace instead.
            StreamEvent::ReasoningDelta(_) | StreamEvent::ReasoningEnd => {}
            StreamEvent::ToolCall(_) | StreamEvent::Usage(_) => {}
        }
        Ok(())
    }
}

/// Collects the reply for later reporting.
struct BufferedCollector {
    text: String,
    reasoning: String,
    tool_calls: Vec<nanobot_provider::ToolCall>,
    usage: nanobot_types::LlmUsage,
}

impl EventSink for BufferedCollector {
    fn on_event(&mut self, event: StreamEvent) -> Result<(), ProviderError> {
        match event {
            StreamEvent::TextDelta(delta) => self.text.push_str(&delta),
            StreamEvent::ReasoningDelta(delta) => self.reasoning.push_str(&delta),
            StreamEvent::ReasoningEnd => {}
            StreamEvent::ToolCall(call) => self.tool_calls.push(call),
            StreamEvent::Usage(usage) => self.usage = usage,
        }
        Ok(())
    }
}

/// Outcome of one agent run, for tests and for callers that need the text.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentOutcome {
    /// The model's reply. Empty in streaming mode, where text was printed as it
    /// arrived rather than collected.
    pub text: String,
    /// Reasoning text, when the provider reported it separately.
    pub reasoning: String,
    /// Token accounting.
    pub usage: nanobot_types::LlmUsage,
    /// Registry name of the provider that answered.
    pub provider: String,
    /// Whether the model produced any non-whitespace text.
    ///
    /// A reasoning model can exhaust `maxTokens` before emitting content, so
    /// empty output is a real outcome that needs explaining rather than silence.
    pub produced_text: bool,
    /// Tools the model asked for, in call order.
    pub tools_used: Vec<String>,
    /// Why the turn ended badly, when it did.
    pub error: Option<String>,
}

impl AgentOutcome {
    /// Whether the run yielded nothing the user can read.
    pub fn text_was_empty(&self) -> bool {
        !self.produced_text
    }
}

/// Builds the request for a one-shot prompt.
///
/// The system prompt is deliberately minimal for now; `PLAN.md` Phase C replaces
/// it with the full context builder once memory and skills exist.
/// Session key for one-shot CLI turns.
///
/// Fixed rather than per-invocation: the one-shot agent command is stateless,
/// so giving each run its own key would persist a transcript nothing reads.
pub const ONESHOT_SESSION_KEY: &str = "cli:oneshot";

/// The session key the interactive conversation uses.
///
/// Fixed, so the conversation carries across turns *and* across processes:
/// the next `nanobot` picks up where this one stopped.
pub const INTERACTIVE_SESSION_KEY: &str = "cli:interactive";

/// How many past entries are replayed into context.
///
/// Bounded because this is a full-history read on every one-shot invocation, and
/// the cost of a turn should not grow without limit with session length.
pub const HISTORY_MESSAGES: usize = 40;

/// Where the agent's tools are rooted.
///
/// Falls back to the default workspace when config leaves it empty, so a tool
/// path never silently means "relative to wherever the process started".
fn workspace_root(config: &Config) -> std::path::PathBuf {
    let configured = config.agents.defaults.workspace.trim();
    if configured.is_empty() {
        nanobot_config::default_workspace_path()
    } else {
        nanobot_config::workspace_path(config)
    }
}

/// Generation parameters taken from config.
///
/// Split out from request construction because the runner now builds the
/// request, and this is the part that still comes from configuration.
fn build_settings(config: &Config) -> GenerationSettings {
    GenerationSettings {
        temperature: Some(config.agents.defaults.temperature),
        max_tokens: Some(config.agents.defaults.max_tokens),
        reasoning_effort: config.agents.defaults.reasoning_effort.clone(),
    }
}
/// Runs a single prompt to completion and returns the reply.
///
/// Goes through the runner rather than calling `provider.complete` directly, so
/// a turn that calls a tool actually executes it and feeds the result back. The
/// previous direct call could only ever produce one provider round-trip, which
/// meant the tool path existed but nothing exercised it.
///
/// # Errors
///
/// Propagates provider errors unchanged so the CLI can map them to exit codes.
pub async fn run_once(
    config: &Config,
    config_path: &std::path::Path,
    prompt: &str,
    output: &mut Output,
) -> Result<AgentOutcome, ProviderError> {
    let (provider_name, agent_loop) = build_loop(config, config_path)?;

    let inbound = InboundMessage {
        channel: "cli".into(),
        sender_id: "local".into(),
        chat_id: "oneshot".into(),
        content: prompt.to_string(),
        media: Vec::new(),
        metadata: Default::default(),
        // Fixed so every one-shot run shares a conversation. A per-invocation
        // key would persist a transcript nothing ever reads back.
        session_key_override: Some(ONESHOT_SESSION_KEY.to_string()),
        require_existing_session: false,
    };
    run_turn(&provider_name, &agent_loop, inbound, output).await
}

/// Builds the agent loop and the provider behind it.
///
/// # Errors
///
/// Returns an error when no provider is configured or usable.
pub fn build_loop(
    config: &Config,
    config_path: &std::path::Path,
) -> Result<(String, AgentLoop), ProviderError> {
    let (provider_name, provider) = nanobot_provider::resolve(config, None)?;
    let media_root = media_dir(config_path);
    let tools = shared_tools(
        nanobot_tools::ToolPolicy::from_config(config, workspace_root(config))
            .with_extra_read_root(media_root.clone()),
    );

    let agent_loop = AgentLoop::with_extra_read_roots(
        std::sync::Arc::new(SessionStore::new(sessions_dir(config_path))),
        provider,
        tools,
        LoopConfig {
            model: config.agents.defaults.model.clone(),
            temperature: build_settings(config).temperature,
            max_tokens: build_settings(config).max_tokens,
            history_messages: HISTORY_MESSAGES,
            compact_trigger_chars: Some(nanobot_tools::agent_loop::COMPACT_TRIGGER_CHARS),
        },
        workspace_root(config),
        vec![media_root],
    );
    Ok((provider_name, agent_loop))
}

/// Runs one turn and renders it.
async fn run_turn(
    provider_name: &str,
    agent_loop: &AgentLoop,
    inbound: InboundMessage,
    output: &mut Output,
) -> Result<AgentOutcome, ProviderError> {
    match output {
        Output::Buffered => {
            let mut collector = BufferedCollector {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: Vec::new(),
                usage: Default::default(),
            };
            let turn = agent_loop
                .handle(&inbound, &mut collector, false)
                .await
                .map_err(provider_error_from)?;
            let produced_text = !collector.text.trim().is_empty();
            if produced_text {
                output.print_line(&turn.result.content);
            }
            Ok(AgentOutcome {
                text: turn.result.content,
                reasoning: collector.reasoning,
                usage: turn.result.usage,
                provider: provider_name.to_string(),
                produced_text,
                error: turn.result.error,
                tools_used: turn.result.tools_used,
            })
        }
        Output::Stream(_) => {
            let counter = TextCounter::default();
            let mut printer = StreamingPrinter {
                output,
                counter: &counter,
            };
            let turn = agent_loop
                .handle(&inbound, &mut printer, false)
                .await
                .map_err(provider_error_from)?;
            output.finish_line();
            // Streaming printed the text as it went, so there is usually nothing
            // left to print. A slash command is the exception: it answers
            // without ever touching the stream, so its reply has to be written
            // here. Without this, `/help` produced no output at all and the CLI
            // then reported the model as having returned nothing -- blaming the
            // model for a reply that was never streamed.
            let produced_text = counter.saw_text();
            if !produced_text && !turn.result.content.trim().is_empty() {
                output.print_line(&turn.result.content);
                output.finish_line();
            }
            Ok(AgentOutcome {
                provider: provider_name.to_string(),
                produced_text: produced_text || !turn.result.content.trim().is_empty(),
                error: turn.result.error,
                tools_used: turn.result.tools_used,
                ..Default::default()
            })
        }
    }
}

/// Maps a loop error onto the provider error the CLI reports.
///
/// The CLI's error path is provider-shaped; a store failure or a refused session
/// would otherwise have nowhere to go. Provider failures pass through unchanged
/// so a 401 is never reported as a routing problem.
/// Runs an interactive conversation on the terminal.
///
/// The loop is built **once** and reused, so the conversation carries across
/// turns: the second question sees the first one's answer. A loop rebuilt per
/// turn would be a series of unrelated questions.
///
/// The session key is fixed, so the conversation survives the process: the
/// next `nanobot` picks up where this one stopped.
///
/// # Errors
///
/// Returns an error when no provider is configured or usable.
pub async fn run_interactive(
    config: &Config,
    config_path: &std::path::Path,
    output: &mut Output,
) -> Result<(), ProviderError> {
    let (provider_name, agent_loop) = build_loop(config, config_path)?;
    eprintln!(
        "nanobot ({}). Type /exit to leave, /help for the commands.",
        provider_name
    );

    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    loop {
        eprint!("> ");
        let _ = std::io::stderr().flush();
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            // End of input: the user pressed Ctrl-D, or the pipe closed.
            Ok(None) => break,
            Err(_) => break,
        };
        let prompt = line.trim();
        if prompt.is_empty() {
            continue;
        }
        if matches!(prompt, "/exit" | "/quit" | "exit" | "quit") {
            break;
        }

        let inbound = InboundMessage {
            channel: "cli".into(),
            sender_id: "local".into(),
            chat_id: "interactive".into(),
            content: prompt.to_string(),
            media: Vec::new(),
            metadata: Default::default(),
            // Fixed, so the conversation carries across turns and survives the
            // process.
            session_key_override: Some(INTERACTIVE_SESSION_KEY.to_string()),
            require_existing_session: false,
        };
        // A failed turn is reported and the loop continues: the user is still
        // there, and the next question might be the one that works.
        if let Err(err) = run_turn(&provider_name, &agent_loop, inbound, output).await {
            eprintln!("error: {err}");
        }
    }
    Ok(())
}

/// Why a provider failure passes through unchanged.
fn provider_error_from(err: LoopError) -> ProviderError {
    match err {
        LoopError::Provider(inner) => inner,
        other => ProviderError::Unconfigured(other.to_string()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config_from(value: serde_json::Value) -> Config {
        serde_json::from_value(value).expect("config should deserialize")
    }

    #[test]
    fn settings_carry_config_generation_parameters() {
        let config = config_from(json!({
            "agents": {"defaults": {"model": "m", "temperature": 0.7, "maxTokens": 256}}
        }));
        let settings = build_settings(&config);
        assert_eq!(settings.temperature, Some(0.7));
        assert_eq!(settings.max_tokens, Some(256));
    }

    #[test]
    fn settings_carry_reasoning_effort_when_set() {
        let config = config_from(json!({
            "agents": {"defaults": {"reasoningEffort": "high"}}
        }));
        assert_eq!(
            build_settings(&config).reasoning_effort.as_deref(),
            Some("high")
        );
    }

    #[test]
    fn settings_leave_reasoning_effort_unset_by_default() {
        let config = Config::default();
        assert!(build_settings(&config).reasoning_effort.is_none());
    }

    #[test]
    fn buffered_mode_prints_once_at_the_end() {
        let mut out = Output::Buffered;
        out.print_delta("ignored");
        // Buffered output never writes during streaming.
        let mut collector = BufferedCollector {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            usage: Default::default(),
        };
        collector
            .on_event(StreamEvent::TextDelta("hello ".into()))
            .unwrap();
        collector
            .on_event(StreamEvent::TextDelta("world".into()))
            .unwrap();
        out.print_line(&collector.text);
        assert_eq!(collector.text, "hello world");
    }

    #[test]
    fn collector_separates_reasoning_from_text() {
        let mut c = BufferedCollector {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            usage: Default::default(),
        };
        c.on_event(StreamEvent::TextDelta("answer".into())).unwrap();
        c.on_event(StreamEvent::ReasoningDelta("because".into()))
            .unwrap();
        assert_eq!(c.text, "answer");
        assert_eq!(c.reasoning, "because");
    }

    #[test]
    fn collector_records_tool_calls() {
        let mut c = BufferedCollector {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            usage: Default::default(),
        };
        c.on_event(StreamEvent::ToolCall(nanobot_provider::ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "a"}),
        }))
        .unwrap();
        assert_eq!(c.tool_calls.len(), 1);
        assert_eq!(c.tool_calls[0].name, "read_file");
    }

    #[test]
    fn streaming_printer_ignores_reasoning() {
        // Reasoning is low-signal on a terminal; it must not pollute the reply.
        let mut out = Output::Buffered;
        let counter = TextCounter::default();
        let mut printer = StreamingPrinter {
            output: &mut out,
            counter: &counter,
        };
        printer
            .on_event(StreamEvent::ReasoningDelta("hidden".into()))
            .unwrap();
        assert!(
            !counter.saw_text(),
            "reasoning alone is not user-visible text"
        );
    }

    #[test]
    fn streaming_printer_counts_non_whitespace_text() {
        let mut out = Output::Buffered;
        let counter = TextCounter::default();
        let mut printer = StreamingPrinter {
            output: &mut out,
            counter: &counter,
        };

        // A leading-newline-only delta is whitespace, not an answer.
        printer
            .on_event(StreamEvent::TextDelta("\n\n".into()))
            .unwrap();
        assert!(!counter.saw_text());

        printer
            .on_event(StreamEvent::TextDelta("4".into()))
            .unwrap();
        assert!(counter.saw_text());
    }

    #[test]
    fn outcome_reports_an_empty_reply() {
        // The case where a reasoning model exhausts maxTokens before answering.
        let outcome = AgentOutcome::default();
        assert!(outcome.text_was_empty());
    }

    #[test]
    fn outcome_reports_a_non_empty_reply() {
        let outcome = AgentOutcome {
            produced_text: true,
            ..Default::default()
        };
        assert!(!outcome.text_was_empty());
    }

    #[test]
    fn an_empty_workspace_falls_back_to_the_default_not_the_process_directory() {
        // An empty `workspace` expands to an empty path, and an empty path
        // resolves against the current directory. Tools rooted there would read
        // a different file depending on where nanobot was launched from.
        let config = Config::default();
        let root = workspace_root(&config);
        assert!(
            !root.as_os_str().is_empty(),
            "an empty root would resolve relative to the CWD"
        );
        assert!(root.is_absolute(), "got {}", root.display());
    }

    #[test]
    fn a_configured_workspace_is_honoured() {
        let config = config_from(json!({
            "agents": {"defaults": {"workspace": "~/some-workspace"}}
        }));
        let root = workspace_root(&config);
        assert!(
            root.to_string_lossy().ends_with("some-workspace"),
            "got {}",
            root.display()
        );
    }
}
