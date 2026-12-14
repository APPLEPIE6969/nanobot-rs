//! The channel-facing turn.
//!
//! [`runner`] owns the model-facing loop. This owns everything around it:
//! deciding which session a message belongs to, loading that session's history,
//! running the turn, persisting what happened, and producing the reply.
//!
//! The split is the point. A problem about channel routing, session keys or
//! outbound delivery lives here; a problem about provider calls or tool
//! iteration lives in `runner`.
//!
//! # Why the loop returns rather than publishes
//!
//! Upstream's loop writes to the bus. Returning the reply instead keeps this
//! type constructible in a test with no transport and no channel, which is what
//! makes the routing decisions below testable at all. Publishing is the
//! caller's job and belongs in the composition root.
use crate::compaction::{CompactionConfig, CompactionReport, Compactor};
use crate::prompts::{PromptContext, build_system_prompt};
use crate::registry::ToolRegistry;
use crate::runner::{self, AgentRunResult, AgentRunSpec, RunStopReason};
use nanobot_bus::{SessionStore, session_key, session_store::TranscriptEntry};
use nanobot_provider::{GenerationSettings, Provider};
use nanobot_types::{InboundMessage, Message, OutboundMessage};
use serde_json::Value;
use std::sync::Arc;

/// How many past entries are replayed into context.
///
/// Bounded because loading is a full read of the session's tail; a session that
/// grew without limit would make every turn more expensive than the last.
pub const DEFAULT_HISTORY_MESSAGES: usize = 40;

/// Characters in a request above which the turn compacts before sending.
///
/// Roughly 30k tokens, chosen to sit under the smallest context window the
/// supported free-tier models advertise rather than to fill the largest. A
/// trigger that fires too late is the failure mode that matters: the provider
/// rejects the request, and the user sees an error instead of an answer.
pub const COMPACT_TRIGGER_CHARS: usize = 60_000;

/// Errors that stop a turn before or after the provider call.
///
/// Only things the loop itself can decide. Provider failures propagate as their
/// own error so a 401 is never reported as a routing problem.
#[derive(Debug, thiserror::Error)]
pub enum LoopError {
    #[error("no session for this chat, and the channel required an existing one")]
    NoExistingSession,

    #[error("session store: {0}")]
    Store(#[from] std::io::Error),

    #[error(transparent)]
    Provider(#[from] nanobot_types::ProviderError),
}

/// Settings the loop needs from config.
#[derive(Debug, Clone)]
pub struct LoopConfig {
    pub model: String,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub history_messages: usize,
    /// Characters in the outgoing request above which compaction runs first.
    ///
    /// `None` disables automatic compaction entirely, leaving `/compact` as the
    /// only trigger. Measured in characters rather than messages because the
    /// constraint is the model's context window, which is bytes, not turns.
    pub compact_trigger_chars: Option<usize>,
}

impl LoopConfig {
    fn settings(&self) -> GenerationSettings {
        GenerationSettings {
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            reasoning_effort: None,
        }
    }
}

/// One inbound message and the reply it produced.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    /// Session the turn ran in. Useful for logs and for tests asserting routing.
    pub session_key: String,
    pub outbound: OutboundMessage,
    /// The runner's verdict, including the failure reason when the turn produced
    /// no answer.
    pub result: AgentRunResult,
}

/// Drives turns.
///
/// Cloneable and cheap: every field is shared, including the stream counter.
/// A cloned loop handing out the same stream id as its source would collide in
/// exactly the chat it is meant to keep separate.
#[derive(Clone)]
pub struct AgentLoop {
    store: Arc<SessionStore>,
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    config: LoopConfig,
    /// Where the agent's tools are rooted. The system prompt tells the model this,
    /// so it must be the same path the tools actually use.
    workspace: std::path::PathBuf,
    /// Other roots the read tools may reach.
    ///
    /// Named in the system prompt. A file the model cannot name is a file it
    /// cannot read, and it concludes the upload failed.
    extra_read_roots: Vec<std::path::PathBuf>,
    /// The pairing store, when the deployment uses one.
    ///
    /// `None` means pairing is not available: `/pairing` says so, and the
    /// Telegram channel drops an unapproved sender rather than answering one.
    pairing: Option<Arc<nanobot_pairing::PairingStore>>,
    /// The cron service, when the deployment has one.
    ///
    /// `None` means `/cron` says so rather than pretending there are no jobs.
    cron: Option<Arc<nanobot_cron::CronService>>,
    /// The skills available to the agent.
    ///
    /// The summary goes into the prompt; a skill a message names with
    /// `$skill-name` has its body loaded into the turn.
    skills: Option<Arc<nanobot_skills::SkillsLoader>>,
    /// The local triggers, when the deployment has them.
    triggers: Option<Arc<crate::triggers::TriggerStore>>,
    /// The long-term memory.
    ///
    /// `MEMORY.md` goes into the prompt, and every turn is written to the
    /// history log for a later consolidation.
    memory: Option<Arc<nanobot_memory::MemoryStore>>,
    /// Monotonic per-turn id.
    ///
    /// A counter, not a random id, because the value only has to be unique
    /// among streams *currently in flight* for one chat. Streams are keyed so
    /// concurrent replies in a chat do not interleave into each other's message.
    stream_seq: Arc<std::sync::atomic::AtomicU64>,
}

impl AgentLoop {
    pub fn new(
        store: Arc<SessionStore>,
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        config: LoopConfig,
        workspace: std::path::PathBuf,
    ) -> Self {
        Self::with_extra_read_roots(store, provider, tools, config, workspace, Vec::new())
    }

    /// Builds a loop whose read tools may also reach other roots.
    ///
    /// The roots are named in the system prompt as well as enforced by the
    /// tools, because an allowed path the model does not know about is an
    /// allowed path it will never use.
    pub fn with_extra_read_roots(
        store: Arc<SessionStore>,
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        config: LoopConfig,
        workspace: std::path::PathBuf,
        extra_read_roots: Vec<std::path::PathBuf>,
    ) -> Self {
        Self {
            store,
            provider,
            tools,
            workspace,
            extra_read_roots,
            pairing: None,
            cron: None,
            skills: None,
            memory: None,
            triggers: None,
            config,
            stream_seq: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        }
    }

    /// Builds a loop that can answer the `/pairing` command.
    ///
    /// The store is shared with the channel that generates the codes, so a code
    /// a sender was given is the code `/pairing approve` can act on.
    pub fn with_pairing(mut self, store: Arc<nanobot_pairing::PairingStore>) -> Self {
        self.pairing = Some(store);
        self
    }

    /// Builds a loop that can answer the `/cron` command.
    pub fn with_cron(mut self, service: Arc<nanobot_cron::CronService>) -> Self {
        self.cron = Some(service);
        self
    }

    /// Builds a loop that knows about skills.
    pub fn with_skills(mut self, loader: Arc<nanobot_skills::SkillsLoader>) -> Self {
        self.skills = Some(loader);
        self
    }

    /// Builds a loop with long-term memory.
    pub fn with_memory(mut self, store: Arc<nanobot_memory::MemoryStore>) -> Self {
        self.memory = Some(store);
        self
    }

    /// Builds a loop that can run the local triggers.
    pub fn with_triggers(mut self, store: Arc<crate::triggers::TriggerStore>) -> Self {
        self.triggers = Some(store);
        self
    }

    /// The model this loop talks to.
    pub fn model_name(&self) -> &str {
        &self.config.model
    }

    /// The conversations this instance holds, most recent first.
    ///
    /// The WebUI lists them. The list is read from disk, so a conversation
    /// from a previous run is still there.
    pub fn sessions(&self, limit: usize) -> Vec<String> {
        self.store.recent_keys(limit)
    }

    /// The messages of one conversation, oldest first.
    ///
    /// The WebUI shows them. The window is bounded by the loop's own history
    /// limit, so a long conversation shows its recent turns rather than all
    /// of them.
    pub fn messages(&self, key: &str) -> Vec<nanobot_bus::TranscriptEntry> {
        self.store
            .replay(key, self.config.history_messages)
            .unwrap_or_default()
    }

    /// The provider this loop talks to.
    ///
    /// Exposed for the things that need a model call *outside* a turn — the
    /// heartbeat's notification gate, most of all. The gate has to be a
    /// separate call with a separate tool, or a heartbeat could deliver
    /// something the gate never approved.
    pub fn provider(&self) -> &dyn nanobot_provider::Provider {
        self.provider.as_ref()
    }

    /// Resolves the session key for an inbound message.
    ///
    /// Precedence is explicit: an override from the channel wins, then the
    /// unified key when the deployment shares one session across channels, then
    /// `<channel>:<chat_id>`. Silently preferring the derived key over an
    /// override would put a thread-scoped conversation in the chat-wide session
    /// and mix two threads together.
    pub fn session_key_for(&self, inbound: &InboundMessage, unified: bool) -> String {
        if let Some(key) = inbound.session_key_override.as_deref() {
            return key.to_string();
        }
        if unified {
            return session_key::UNIFIED_SESSION_KEY.to_string();
        }
        session_key::derive(&inbound.channel, &inbound.chat_id)
    }

    /// The system prompt for a turn on this channel.
    ///
    /// Public so the CLI and the gateway can preview it, and so tests can assert
    /// on what the model is actually told without running a turn.
    pub fn system_prompt_for(&self, inbound: &InboundMessage) -> String {
        let mut ctx = PromptContext::detect(
            &inbound.channel,
            &self.workspace,
            self.tools.names().iter().map(|n| n.to_string()).collect(),
        );
        for root in &self.extra_read_roots {
            ctx = ctx.with_extra_root(root.clone());
        }
        if let Some(loader) = &self.skills {
            let summary = loader.summary();
            if !summary.is_empty() {
                ctx = ctx.with_skills(summary);
            }
        }
        if let Some(memory) = &self.memory {
            let context = memory.memory_context();
            if !context.is_empty() {
                ctx = ctx.with_memory(context);
            }
        }
        build_system_prompt(&ctx)
    }

    /// Runs one turn.
    ///
    /// The turn runs inside a [`crate::context::TurnContext`], so a tool that
    /// needs to know where it was called from — the cron tool, which binds a
    /// new job to this session — can ask.
    pub async fn handle(
        &self,
        inbound: &InboundMessage,
        sink: &mut dyn nanobot_provider::EventSink,
        unified: bool,
    ) -> Result<TurnOutcome, LoopError> {
        let key = self.session_key_for(inbound, unified);
        let context = crate::context::TurnContext {
            session_key: key.clone(),
            channel: inbound.channel.clone(),
            chat_id: inbound.chat_id.clone(),
        };
        crate::context::scope(context, self.handle_in(inbound, sink, unified, &key)).await
    }

    /// The body of a turn, with the session key already worked out.
    async fn handle_in(
        &self,
        inbound: &InboundMessage,
        sink: &mut dyn nanobot_provider::EventSink,
        _unified: bool,
        key: &str,
    ) -> Result<TurnOutcome, LoopError> {
        // A trigger is a stored prompt invoked by name. It runs as an ordinary
        // turn, with the stored prompt as the user's message — so the answer
        // goes back the same way and the transcript reads the same way.
        //
        // A triggered turn skips command parsing: the stored prompt is what
        // the user asked for, and re-parsing it could turn a prompt that
        // happens to begin with a slash into a different command.
        let expanded = self.expand_trigger(&inbound.content);
        let is_trigger = expanded.is_some();
        let content: String = expanded.unwrap_or_else(|| inbound.content.clone());

        // Answered before any request is built. A command handed to the model comes
        // back as prose, because the model has never heard of `/new`.
        if !is_trigger {
            if let Some(command) = crate::commands::parse(&content) {
                return self.run_command(command, key, inbound, sink).await;
            }
        }

        // Checked before loading so a channel that requires an existing session
        // is refused rather than silently creating one.
        if inbound.require_existing_session && !self.store.exists(key) {
            return Err(LoopError::NoExistingSession);
        }

        // `replay`, not `tail`: replay substitutes the checkpoint summary for the
        // prefix it covers. Calling `tail` here would bypass compaction entirely
        // and the summary would never reach the model -- the one way a correct
        // `SessionStore::replay` is still useless.
        let mut messages: Vec<Message> = vec![Message::system(self.system_prompt_for(inbound))];
        messages.extend(
            self.store
                .replay(key, self.config.history_messages)?
                .iter()
                .map(entry_to_message),
        );
        messages.push(Message::user(&content));

        // A skill the message named with `$skill-name` has its instructions
        // loaded into the turn. The user asked for that skill by name, so
        // making the model go and find it would be a needless round trip.
        if let Some(loader) = &self.skills {
            let context = loader.context_for(&content);
            if !context.is_empty() {
                messages.push(Message::system(&context));
            }
        }

        // Upstream checks the request it is about to send rather than counting
        // turns: a count guesses at pressure, while the actual request is what
        // will be rejected. Runs before the prompt is recorded so a compaction
        // failure cannot cost the question.
        if let Some(limit) = self.config.compact_trigger_chars {
            if request_chars(&messages) > limit {
                match self.compact(key, sink).await {
                    Ok(Some(report)) => {
                        tracing::info!(
                            session = %key,
                            folded = report.folded,
                            summarised = report.summarised,
                            "compacted before send"
                        );
                        // Rebuilt: the fold removed entries this request still
                        // carries. Sending the pre-compaction copy would waste
                        // the context the compaction just reclaimed.
                        messages.clear();
                        messages.push(Message::system(self.system_prompt_for(inbound)));
                        messages.extend(
                            self.store
                                .replay(key, self.config.history_messages)?
                                .iter()
                                .map(entry_to_message),
                        );
                        messages.push(Message::user(&content));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        // Non-fatal. The turn proceeds with a longer context,
                        // which may still fit. Failing the turn instead would
                        // make a compaction problem look like an agent problem.
                        tracing::warn!(session = %key, %err, "compaction before send failed");
                    }
                }
            }
        }
        let prompt_count = messages.len();

        // Recorded before the run, so a turn that fails still leaves the
        // question on disk. Losing the question while keeping the answer is
        // worse than the reverse.
        self.append(key, "user", &content, &[]);

        let spec = AgentRunSpec {
            messages,
            tools: &self.tools,
            provider: self.provider.as_ref(),
            model: self.config.model.clone(),
            settings: self.config.settings(),
            max_iterations: runner::DEFAULT_MAX_ITERATIONS,
            // Safe: a tool that is not read-only gets its own batch regardless.
            concurrent_tools: true,
            finalize_on_max_iterations: true,
            max_iterations_message: None,
        };

        let result = runner::run(&spec, sink).await?;

        // A turn can end with nothing to say in three ways: it answered, the
        // runner reported a failure, or the finalization call succeeded but
        // returned no text at all. The third is the dangerous one -- recording
        // nothing leaves the transcript ending on an unanswered question, which
        // replays as the agent having silently ignored it.
        let mut result = result;
        if result.content.trim().is_empty() && result.error.is_none() {
            result.error = Some(format!(
                "the model produced no answer after {} tool iterations",
                result.iterations
            ));
        }
        // Tool traffic is persisted before the reply, so the transcript reads in the
        // order it happened. A transcript that records only the questions and
        // the final answer loses every fact the model learned along the way, so
        // a later turn sees a conclusion with no evidence for it.
        self.persist_tool_traffic(key, &result.messages, prompt_count);

        if !result.content.trim().is_empty() {
            // A reply that stops mid-sentence is the failure users notice, and
            // until `provider_stop` existed there was nothing to look at when it
            // happened. Now the cause is logged with the turn, so the next one is
            // diagnosable rather than a mystery -- and it is not an error, since
            // a truncated answer is still an answer and the user should get it
            // rather than a failure message instead.
            if looks_truncated(&result.content) {
                tracing::warn!(
                    session = %key,
                    provider_stop = ?result.provider_stop,
                    chars = result.content.len(),
                    "reply appears to have been cut off mid-sentence"
                );
            }
            self.append(key, "assistant", &result.content, &[]);
        } else if let Some(error) = &result.error {
            self.append(key, "assistant", error, &[]);
        }

        let stream_id = format!(
            "{key}:{}",
            self.stream_seq
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        // The reply carries the reason when there is no answer, so a channel posts
        // something rather than an empty bubble.
        let body = if result.content.trim().is_empty() {
            result.error.clone().unwrap_or_default()
        } else {
            result.content.clone()
        };
        let outbound = OutboundMessage {
            stream_id: Some(stream_id),
            ..OutboundMessage::text(&inbound.channel, &inbound.chat_id, body)
        };

        Ok(TurnOutcome {
            session_key: key.to_string(),
            outbound,
            result,
        })
    }

    /// Records the assistant and tool messages the runner produced.
    ///
    /// Starts at `prompt_count` because everything before that is already on
    /// disk -- replayed history plus this turn's question.
    fn persist_tool_traffic(&self, key: &str, messages: &[Message], prompt_count: usize) {
        for message in messages.iter().skip(prompt_count) {
            let role = match message.role {
                nanobot_types::Role::Tool => "tool",
                nanobot_types::Role::Assistant => "assistant",
                _ => continue,
            };
            let ids: Vec<String> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    nanobot_types::ContentBlock::ToolResult { tool_use_id, .. } => {
                        Some(tool_use_id.clone())
                    }
                    _ => None,
                })
                .collect();

            if role == "assistant" {
                // Only assistant turns that *called tools* are new here. The
                // final reply is written separately, and writing it again would
                // duplicate it in the transcript.
                let called_a_tool = message
                    .content
                    .iter()
                    .any(|block| matches!(block, nanobot_types::ContentBlock::ToolUse { .. }));
                if !called_a_tool {
                    continue;
                }
                let content = message.text();
                if content.trim().is_empty() {
                    continue;
                }
                self.append(key, role, &content, &[]);
                continue;
            }

            let content = message
                .content
                .iter()
                .filter_map(|block| match block {
                    nanobot_types::ContentBlock::ToolResult { content, .. } => {
                        Some(content.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if content.trim().is_empty() {
                continue;
            }
            self.append(key, role, &content, &ids);
        }
    }

    /// Expands a `/trigger <name>` into the stored prompt.
    ///
    /// Returns `None` when the message is not a trigger, or names one that
    /// does not exist — the latter is reported by the command handler rather
    /// than silently treated as ordinary prose.
    fn expand_trigger(&self, content: &str) -> Option<String> {
        let store = self.triggers.as_ref()?;
        let rest = content.strip_prefix("/trigger")?;
        let rest = rest.trim();
        if rest.is_empty() {
            return None;
        }
        // The name is the first word; anything after it is ignored, because a
        // trigger is a fixed prompt.
        let name = rest.split_whitespace().next()?;
        store.expand(name)
    }

    /// Consolidates the history into the long-term memory.
    ///
    /// The model rewrites `MEMORY.md` from the events since the last
    /// consolidation. A rewrite, not an append: a memory that only grows is a
    /// transcript with a different filename.
    ///
    /// The previous memory is snapshotted first, so a bad consolidation can be
    /// undone — and the cursor only advances when the new memory is written,
    /// so a failed run is retried rather than skipped.
    pub async fn dream(
        &self,
        memory: &Arc<nanobot_memory::MemoryStore>,
        sink: &mut dyn nanobot_provider::EventSink,
    ) -> String {
        let pending = memory.pending_history();
        if pending.is_empty() {
            return "Nothing to consolidate — the memory is already up to date.".to_string();
        }

        let request = nanobot_provider::CompletionRequest {
            model: self.config.model.clone(),
            messages: vec![
                nanobot_types::Message::system(nanobot_memory::CONSOLIDATE_PROMPT),
                nanobot_types::Message::user(memory.consolidate_prompt()),
            ],
            tools: Vec::new(),
            settings: nanobot_provider::GenerationSettings {
                temperature: Some(0.0),
                max_tokens: Some(4096),
                ..Default::default()
            },
        };
        let mut quiet = nanobot_provider::NullSink;
        let completion = match self.provider.complete(&request, &mut quiet).await {
            Ok(completion) => completion,
            Err(err) => return format!("The consolidation failed: {err}"),
        };
        let _ = sink;

        let new_memory = completion.text.trim();
        if new_memory.is_empty() {
            return "The consolidation produced nothing; the memory was left alone.".to_string();
        }
        let cursor = pending
            .last()
            .map(|entry| entry.cursor)
            .unwrap_or_else(|| memory.cursor());
        match memory.commit_consolidation(new_memory, cursor) {
            Ok(snapshot) => format!(
                "Consolidated {} event(s) into the memory. The previous version is snapshot {}.",
                pending.len(),
                snapshot.id
            ),
            Err(err) => format!("The consolidation could not be saved: {err}"),
        }
    }

    /// Appends an entry, logging rather than failing the turn.
    ///
    /// A transcript that cannot be written is a lost turn, but failing the whole
    /// command over it would mean the user gets neither answer nor record.
    /// Answers a slash command without involving the model.
    ///
    /// Every branch produces a real reply: a command that ends silently reads as
    /// a dropped message, and a user who typed `/new` and saw nothing has no way
    /// to tell a no-op from a failure.
    pub async fn run_command(
        &self,
        command: crate::commands::Command,
        key: &str,
        inbound: &InboundMessage,
        sink: &mut dyn nanobot_provider::EventSink,
    ) -> Result<TurnOutcome, LoopError> {
        let body = match command {
            crate::commands::Command::Compact => match self.compact(key, sink).await {
                Ok(Some(report)) => {
                    let how = if report.summarised {
                        "summarised by the model"
                    } else {
                        // Said plainly rather than hidden: the turn worked, but the
                        // summary is verbatim text until a later compaction
                        // succeeds, and the user should know which they have.
                        "kept verbatim — the summary call did not succeed this time"
                    };
                    format!(
                        "Compacted: folded {} turn(s), {} ({}) char summary.",
                        report.folded, report.summary_chars, how
                    )
                }
                Ok(None) => "Nothing to compact yet — this session is still short.".to_string(),
                Err(err) => format!("Compaction failed: {err}"),
            },
            crate::commands::Command::Stop => {
                // Reached only when no turn was in flight. The gateway intercepts
                // `/stop` while one is, so getting here means there was nothing
                // to cancel.
                "Nothing to stop — no turn is running.".to_string()
            }
            crate::commands::Command::Pairing => match self.pairing.as_ref() {
                Some(store) => {
                    // The subcommand is the rest of the line: `/pairing approve
                    // ABCD-EFGH`.
                    let rest = inbound
                        .content
                        .strip_prefix('/')
                        .and_then(|line| line.split_once(char::is_whitespace))
                        .map(|(_, args)| args.trim())
                        .unwrap_or("");
                    store.handle_command(&inbound.channel, rest)
                }
                None => "Pairing is not available here.".to_string(),
            },
            crate::commands::Command::Dream => match self.memory.clone() {
                Some(memory) => self.dream(&memory, sink).await,
                None => "Long-term memory is not available here.".to_string(),
            },
            crate::commands::Command::Trigger => match self.triggers.as_ref() {
                Some(store) => {
                    // A name was given but the trigger does not exist. Saying
                    // so is more useful than listing everything, which looks
                    // like the command ignored what was asked.
                    let named = inbound
                        .content
                        .strip_prefix("/trigger")
                        .map(str::trim)
                        .filter(|rest| !rest.is_empty());
                    let missing = named.and_then(|rest| {
                        let name = rest.split_whitespace().next().unwrap_or(rest);
                        store.get(name).is_none().then_some(name.to_string())
                    });
                    if let Some(name) = missing {
                        format!("No trigger named '{name}'.")
                    } else {
                        let triggers = store.list();
                        if triggers.is_empty() {
                            "No triggers are stored.".to_string()
                        } else {
                            let mut lines = vec!["Triggers:".to_string()];
                            for trigger in triggers {
                                lines.push(format!("- {} — {}", trigger.name, trigger.prompt));
                            }
                            lines.join("\n")
                        }
                    }
                }
                None => "Triggers are not available here.".to_string(),
            },
            crate::commands::Command::Cron => match self.cron.as_ref() {
                Some(service) => {
                    let jobs = service.list(true);
                    if jobs.is_empty() {
                        "No scheduled jobs.".to_string()
                    } else {
                        let mut lines = vec!["Scheduled jobs:".to_string()];
                        for job in jobs {
                            let timing = match job.schedule.kind {
                                nanobot_cron::ScheduleKind::Cron => format!(
                                    "cron: {}",
                                    job.schedule.expr.as_deref().unwrap_or_default()
                                ),
                                nanobot_cron::ScheduleKind::Every => format!(
                                    "every {} minute(s)",
                                    job.schedule.every_ms.unwrap_or(0) / 60_000
                                ),
                                nanobot_cron::ScheduleKind::At => "once".to_string(),
                            };
                            lines.push(format!(
                                "- {} | {} | {} | {}",
                                job.id,
                                job.name,
                                timing,
                                if job.enabled { "enabled" } else { "disabled" }
                            ));
                        }
                        lines.join("\n")
                    }
                }
                None => "Scheduled jobs are not available here.".to_string(),
            },
            other => {
                crate::commands::run(other, &self.store, key, &self.config.model, &self.workspace)
                    .unwrap_or_else(|| "That command is not available here.".to_string())
            }
        };

        // Commands are not persisted to the transcript. Replaying `/new` on a
        // later turn would tell the model the user reset a session they never
        // did, and would re-run `/compact` from history.
        Ok(TurnOutcome {
            session_key: key.to_string(),
            outbound: OutboundMessage::text(&inbound.channel, &inbound.chat_id, body.clone()),
            result: runner::AgentRunResult {
                // Carried here as well as in `outbound`, because the CLI prints
                // `result.content`. Leaving it empty made every command look
                // like a turn that produced no text, and the CLI reported the
                // model as having failed when nothing had called it.
                content: body,
                messages: Vec::new(),
                tools_used: Vec::new(),
                usage: nanobot_types::LlmUsage::default(),
                iterations: 0,
                stop_reason: runner::RunStopReason::Completed,
                provider_stop: None,
                error: None,
            },
        })
    }

    /// Folds `key` into a checkpoint, returning what the compaction did.
    ///
    /// Compaction shares the turn's sink rather than opening its own: a
    /// summarisation call streams like any other, and a second sink would split
    /// the reply across two streams the channel renders as separate messages.
    pub async fn compact(
        &self,
        key: &str,
        sink: &mut dyn nanobot_provider::EventSink,
    ) -> std::io::Result<Option<CompactionReport>> {
        let compactor = Compactor::new(
            Arc::clone(&self.provider),
            self.config.model.clone(),
            CompactionConfig::default(),
        );
        compactor.compact(&self.store, key, sink).await
    }

    fn append(&self, key: &str, role: &str, content: &str, tool_call_ids: &[String]) {
        let entry = TranscriptEntry {
            role: role.to_string(),
            content: content.to_string(),
            tool_call_ids: tool_call_ids.to_vec(),
            timestamp: now_millis(),
        };
        if let Err(err) = self.store.append(key, &entry) {
            eprintln!("warning: could not persist session entry: {err}");
        }
        // The history log is the raw material a consolidation reads. It is
        // separate from the transcript: the transcript is per session and
        // compacted, the log is one and append-only.
        if let Some(memory) = &self.memory {
            if let Err(err) = memory.append_history(&format!("{role}: {content}")) {
                tracing::warn!(error = %err, "could not append to the history log");
            }
        }
    }

    /// Whether a turn produced a real answer.
    ///
    /// Exposed so a caller can decide between sending an empty message and
    /// sending an apology; a failed turn should not post silence.
    pub fn produced_answer(result: &AgentRunResult) -> bool {
        result.stop_reason == RunStopReason::Completed && !result.content.trim().is_empty()
    }
}

fn entry_to_message(entry: &TranscriptEntry) -> Message {
    nanobot_bus::session_store::entry_to_message(entry)
}

/// Approximate size of a request, in characters.
///
/// A proxy for tokens, and deliberately so: counting real tokens means embedding
/// a tokenizer per provider family, which is a dependency and a maintenance
/// burden to guard a heuristic. Chars is monotonic in tokens and within a small
/// factor, which is all a trigger threshold needs -- the real limit is enforced
/// by the provider rejecting an oversized request, not by this number.
fn request_chars(messages: &[Message]) -> usize {
    messages.iter().map(render_chars).sum()
}

/// Characters in one message's content blocks.
fn render_chars(message: &Message) -> usize {
    message
        .content
        .iter()
        .map(|block| match block {
            nanobot_types::ContentBlock::Text { text } => text.len(),
            other => format!("{other:?}").len(),
        })
        .sum()
}
/// Whether a reply looks like it was cut off part-way.
///
/// Deliberately conservative: it only fires on text that ends with neither
/// terminal punctuation nor a structural character. Markdown bullets and code
/// fences legitimately end without punctuation, so a naive check would warn on
/// every list -- which trains you to ignore the warning, which is worse than not
/// having one. A reply ending `Just let` is the shape this catches.
fn looks_truncated(text: &str) -> bool {
    let body = text.trim_end();
    // Too short to judge. A one-word answer has no sentence to be cut from.
    if body.chars().count() < 40 {
        return false;
    }
    // A list, code block or quoted span can end anywhere; not evidence of
    // anything. Checked on the last non-blank line, because that is where a
    // truncated reply would also land -- a reply cut mid-list looks identical.
    let last = body
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim_start();
    if last.starts_with(['-', '*', '+', '>'])
        || last.ends_with('*')
        || last.ends_with('`')
        || last.ends_with(')')
        || last.ends_with(']')
    {
        return false;
    }
    !body.ends_with(['.', '!', '?', ':', '"', '\'', '”', '。'])
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Tools the loop should see, built once and shared.
///
/// Returns an `Arc` so the loop and any MCP provider can share one registry
/// rather than each holding a copy that could disagree.
///
/// The web tools are built here rather than by the caller so that they get the
/// same network policy as everything else. A registry assembled from parts
/// could end up with a web tool that has no SSRF guard, and nothing would say
/// so.
pub fn shared_tools(policy: crate::policy::ToolPolicy) -> Arc<ToolRegistry> {
    shared_tools_with_cron(policy, None, None)
}

/// The tools the loop should see, with the cron and skill tools when their
/// services are given.
///
/// The cron tool is registered here rather than by the caller so that it gets
/// the same registry as everything else, and so a gateway that has a cron
/// service always has the tool that can use it. The same is true of the skill
/// tool.
pub fn shared_tools_with_cron(
    policy: crate::policy::ToolPolicy,
    cron: Option<(Arc<nanobot_cron::CronService>, String)>,
    skills: Option<Arc<nanobot_skills::SkillsLoader>>,
) -> Arc<ToolRegistry> {
    shared_tools_with_cron_and(policy, cron, skills, Vec::new())
}

/// The tools the loop should see, with the cron and skill tools, and any
/// tools the caller has of its own.
///
/// The extra tools are registered last, so they come after the built-ins in
/// the registry's order — which is what the model sees.
pub fn shared_tools_with_cron_and(
    policy: crate::policy::ToolPolicy,
    cron: Option<(Arc<nanobot_cron::CronService>, String)>,
    skills: Option<Arc<nanobot_skills::SkillsLoader>>,
    extra: Vec<crate::SharedTool>,
) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    for tool in crate::read_only_tools(
        &policy.workspace,
        policy.restrict_to_workspace,
        policy.extra_read_roots.clone(),
    ) {
        registry.register(tool);
    }
    for tool in crate::write_tools(&policy.workspace, policy.restrict_to_workspace) {
        registry.register(tool);
    }
    if policy.exec.enable {
        registry.register(std::sync::Arc::new(crate::exec::ExecTool::new(
            policy.workspace.clone(),
            policy.exec.clone(),
            policy.extra_read_roots.clone(),
            policy.restrict_to_workspace,
        )));
    }
    if let Some(loader) = &skills {
        registry.register(std::sync::Arc::new(crate::skills::SkillTool::new(
            loader.clone(),
        )));
    }
    if let Some((service, timezone)) = cron {
        registry.register(std::sync::Arc::new(crate::cron_runner::CronTool::new(
            service,
            timezone,
            crate::cron_runner::JobBinding {
                // The real binding comes from the turn; this is the fallback
                // for a call outside one.
                session_key: String::new(),
                channel: String::new(),
                chat_id: String::new(),
            },
        )));
    }
    if policy.web.enable {
        let user_agent = policy.web.user_agent.clone();
        // One HTTP client for both web tools, built on first use.
        //
        // Each client carries its own connection pool and its own copy of the
        // TLS root store — about six megabytes resident — and the idle-RSS
        // budget does not have room for two of those. Lazily, because a
        // gateway that never fetches anything should not pay for a web client
        // it will never use.
        let client = Arc::new(std::sync::OnceLock::<Result<reqwest::Client, String>>::new());
        registry.register(std::sync::Arc::new(crate::web::WebFetch::with_client(
            policy.network.clone(),
            policy.web.fetch.clone(),
            user_agent.clone(),
            client.clone(),
        )));
        registry.register(std::sync::Arc::new(crate::web::WebSearch::with_client(
            policy.network.clone(),
            policy.web.search.clone(),
            user_agent,
            client,
        )));
    }
    for tool in extra {
        registry.register(tool);
    }
    Arc::new(registry)
}

/// Message metadata a channel can attach, used by the loop for routing hints.
pub type ChannelMeta = Value;

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use nanobot_provider::{Completion, CompletionRequest, EventSink, StopReason, ToolCall};
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct Scripted {
        turns: Mutex<Vec<Completion>>,
        seen: Mutex<Vec<Vec<Message>>>,
        /// Reply for a summarisation request, keyed by the call it came from.
        ///
        /// A compaction summary is a model call like any other, so the scripted
        /// provider has to be able to answer it. Without this a test can only
        /// exercise the fallback path, which is not the path being verified.
        summary: Option<String>,
    }

    #[async_trait]
    impl Provider for Scripted {
        fn id(&self) -> &str {
            "scripted"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        async fn complete(
            &self,
            req: &CompletionRequest,
            _sink: &mut dyn EventSink,
        ) -> Result<Completion, nanobot_types::ProviderError> {
            self.seen.lock().unwrap().push(req.messages.clone());
            // A summarisation request carries no tools and opens with the compaction
            // instructions. An ordinary turn is answered from the script.
            if req.tools.is_empty()
                && req.messages.len() == 2
                && req.messages.iter().any(|m| {
                    m.content.iter().any(|b| matches!(b,
                        nanobot_types::ContentBlock::Text { text } if text.contains("You are compacting")))
                })
            {
                if let Some(summary) = &self.summary {
                    return Ok(text(summary));
                }
            }
            let mut turns = self.turns.lock().unwrap();
            if turns.is_empty() {
                return Ok(text("done"));
            }
            Ok(turns.remove(0))
        }
    }

    fn text(t: &str) -> Completion {
        Completion {
            text: t.into(),
            reasoning: String::new(),
            tool_calls: vec![],
            stop_reason: StopReason::EndTurn,
            usage: nanobot_types::LlmUsage::default(),
        }
    }

    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp() -> Temp {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("nb-loop-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Temp(dir)
    }

    fn inbound(channel: &str, chat: &str, content: &str) -> InboundMessage {
        InboundMessage {
            channel: channel.into(),
            sender_id: "s".into(),
            chat_id: chat.into(),
            content: content.into(),
            media: vec![],
            metadata: Default::default(),
            session_key_override: None,
            require_existing_session: false,
        }
    }

    fn loop_for(dir: &std::path::Path, provider: Scripted) -> (AgentLoop, Arc<Scripted>) {
        let provider = Arc::new(provider);
        let held = provider.clone();
        let loop_ = AgentLoop::new(
            Arc::new(SessionStore::new(dir)),
            provider,
            Arc::new(ToolRegistry::new()),
            LoopConfig {
                model: "m".into(),
                temperature: None,
                max_tokens: None,
                history_messages: 40,
                compact_trigger_chars: None,
            },
            dir.to_path_buf(),
        );
        (loop_, held)
    }

    fn scripted(turns: Vec<Completion>) -> Scripted {
        Scripted {
            turns: Mutex::new(turns),
            seen: Mutex::new(Vec::new()),
            summary: None,
        }
    }

    #[tokio::test]
    async fn a_reply_routes_back_to_the_originating_chat() {
        let tmp = temp();
        let (loop_, _) = loop_for(&tmp.0, scripted(vec![text("hello back")]));
        let mut sink = nanobot_provider::NullSink;
        let out = loop_
            .handle(&inbound("telegram", "42", "hi"), &mut sink, false)
            .await
            .unwrap();
        assert_eq!(out.outbound.channel, "telegram");
        assert_eq!(out.outbound.chat_id, "42");
        assert_eq!(out.outbound.content, "hello back");
    }

    #[tokio::test]
    async fn an_override_beats_the_derived_key() {
        // A per-thread session must not be merged into the chat-wide one, or
        // two threads read each other's history.
        let tmp = temp();
        let (loop_, _) = loop_for(&tmp.0, scripted(vec![text("ok")]));
        let mut msg = inbound("telegram", "42", "hi");
        msg.session_key_override = Some("telegram:42:thread7".into());
        let mut sink = nanobot_provider::NullSink;
        let out = loop_.handle(&msg, &mut sink, false).await.unwrap();
        assert_eq!(out.session_key, "telegram:42:thread7");
    }

    #[tokio::test]
    async fn unified_sessions_collapse_channels() {
        let tmp = temp();
        let (loop_, _) = loop_for(&tmp.0, scripted(vec![text("ok")]));
        let mut sink = nanobot_provider::NullSink;
        let a = loop_
            .handle(&inbound("telegram", "1", "hi"), &mut sink, true)
            .await
            .unwrap();
        let b = loop_
            .handle(&inbound("discord", "2", "hi"), &mut sink, true)
            .await
            .unwrap();
        assert_eq!(a.session_key, b.session_key);
    }

    #[tokio::test]
    async fn history_is_replayed_into_the_next_turn() {
        // The whole reason a store exists: the second turn must see the first.
        let tmp = temp();
        let (loop_, provider) = loop_for(
            &tmp.0,
            scripted(vec![text("first answer"), text("second answer")]),
        );
        let mut sink = nanobot_provider::NullSink;
        loop_
            .handle(&inbound("telegram", "1", "one"), &mut sink, false)
            .await
            .unwrap();
        loop_
            .handle(&inbound("telegram", "1", "two"), &mut sink, false)
            .await
            .unwrap();

        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let second = seen[1]
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("|");
        assert!(
            second.contains("first answer"),
            "turn 2 did not see turn 1: {second}"
        );
    }

    #[tokio::test]
    async fn requiring_an_existing_session_refuses_to_create_one() {
        let tmp = temp();
        let (loop_, _) = loop_for(&tmp.0, scripted(vec![]));
        let mut msg = inbound("telegram", "9", "hi");
        msg.require_existing_session = true;
        let mut sink = nanobot_provider::NullSink;
        let err = loop_.handle(&msg, &mut sink, false).await.unwrap_err();
        assert!(matches!(err, LoopError::NoExistingSession));
    }

    #[tokio::test]
    async fn a_turn_persists_both_sides() {
        let tmp = temp();
        let (loop_, _) = loop_for(&tmp.0, scripted(vec![text("stored answer")]));
        let mut sink = nanobot_provider::NullSink;
        loop_
            .handle(&inbound("telegram", "1", "the question"), &mut sink, false)
            .await
            .unwrap();

        let store = SessionStore::new(&tmp.0);
        let tail = store.tail("telegram:1", 10).unwrap();
        let roles: Vec<&str> = tail.iter().map(|e| e.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant"]);
        assert_eq!(tail[0].content, "the question");
        assert_eq!(tail[1].content, "stored answer");
    }

    #[tokio::test]
    async fn each_turn_gets_its_own_stream_id() {
        // Two replies in flight in one chat must not share a buffer.
        let tmp = temp();
        let (loop_, _) = loop_for(&tmp.0, scripted(vec![text("a"), text("b")]));
        let mut sink = nanobot_provider::NullSink;
        let one = loop_
            .handle(&inbound("telegram", "1", "hi"), &mut sink, false)
            .await
            .unwrap();
        let two = loop_
            .handle(&inbound("telegram", "1", "hi again"), &mut sink, false)
            .await
            .unwrap();
        assert_ne!(one.outbound.stream_id, two.outbound.stream_id);
        assert!(one.outbound.stream_id.is_some());
    }

    #[tokio::test]
    async fn a_turn_that_produces_no_answer_records_the_reason() {
        // Silence in the transcript replays as the agent having ignored the
        // question. Recording the reason keeps it legible instead.
        struct Forever;
        #[async_trait]
        impl crate::Tool for Forever {
            fn name(&self) -> &str {
                "loop"
            }
            fn description(&self) -> &str {
                "never satisfied"
            }
            fn parameters(&self) -> &serde_json::Map<String, Value> {
                static S: std::sync::OnceLock<serde_json::Map<String, Value>> =
                    std::sync::OnceLock::new();
                S.get_or_init(|| {
                    serde_json::from_value(json!({"type": "object", "properties": {}})).unwrap()
                })
            }
            async fn execute(&self, _a: Value) -> crate::ToolResult {
                crate::ToolResult::ok("x")
            }
        }

        // Always asks for a tool, so the loop never reaches a final answer.
        #[derive(Debug)]
        struct AlwaysCalls;
        #[async_trait]
        impl Provider for AlwaysCalls {
            fn id(&self) -> &str {
                "always-calls"
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            async fn complete(
                &self,
                _req: &CompletionRequest,
                _sink: &mut dyn EventSink,
            ) -> Result<Completion, nanobot_types::ProviderError> {
                Ok(Completion {
                    text: String::new(),
                    reasoning: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "t1".into(),
                        name: "loop".into(),
                        arguments: json!({}),
                    }],
                    stop_reason: StopReason::ToolUse,
                    usage: nanobot_types::LlmUsage::default(),
                })
            }
        }

        let tmp = temp();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(Forever));
        let loop_ = AgentLoop::new(
            Arc::new(SessionStore::new(&tmp.0)),
            Arc::new(AlwaysCalls),
            Arc::new(tools),
            LoopConfig {
                model: "m".into(),
                temperature: None,
                max_tokens: None,
                history_messages: 40,
                compact_trigger_chars: None,
            },
            tmp.0.clone(),
        );

        let mut sink = nanobot_provider::NullSink;
        let out = loop_
            .handle(&inbound("telegram", "1", "loop forever"), &mut sink, false)
            .await
            .unwrap();
        assert_eq!(out.result.stop_reason, RunStopReason::MaxIterations);
        assert!(!AgentLoop::produced_answer(&out.result));

        let store = SessionStore::new(&tmp.0);
        let tail = store.tail("telegram:1", 500).unwrap();
        let last = tail.last().unwrap();
        assert_eq!(last.role, "assistant");
        assert!(
            !last.content.is_empty(),
            "a turn with no answer must say why, not leave a question unanswered"
        );
    }

    #[test]
    fn shared_tools_include_reads_and_writes() {
        let tmp = temp();
        let tools = shared_tools(crate::policy::ToolPolicy::new(tmp.0.clone()));
        assert!(tools.get("read_file").is_some());
        assert!(tools.get("write_file").is_some());
        // Writes must stay out of a parallel batch.
        assert!(!tools.get("write_file").unwrap().concurrency_safe());
        assert!(tools.get("read_file").unwrap().concurrency_safe());
    }

    #[test]
    fn the_web_tools_are_registered_when_they_are_enabled() {
        let tmp = temp();
        let mut policy = crate::policy::ToolPolicy::new(tmp.0.clone());
        policy.web.enable = true;
        let tools = shared_tools(policy);
        assert!(tools.get("web_fetch").is_some());
        assert!(tools.get("web_search").is_some());
        // Both are read-only, so they may share a parallel batch.
        assert!(tools.get("web_fetch").unwrap().concurrency_safe());
        assert!(tools.get("web_search").unwrap().concurrency_safe());
    }

    #[test]
    fn the_web_tools_are_absent_when_they_are_disabled() {
        let tmp = temp();
        let mut policy = crate::policy::ToolPolicy::new(tmp.0.clone());
        policy.web.enable = false;
        let tools = shared_tools(policy);
        assert!(tools.get("web_fetch").is_none());
        assert!(tools.get("web_search").is_none());
    }

    #[tokio::test]
    async fn the_pairing_command_approves_a_code() {
        // The command half of the pairing flow: the sender was given a code,
        // and an approved chat acts on it.
        let tmp = temp();
        let store = Arc::new(nanobot_pairing::PairingStore::new(
            tmp.0.join("pairing.json"),
        ));
        let code = store
            .generate_code("telegram", "9999", nanobot_pairing::DEFAULT_TTL)
            .expect("code");
        let (agent, _seen) = loop_for(&tmp.0, scripted(vec![text("ok")]));
        let agent = agent.with_pairing(store.clone());

        let mut sink = nanobot_provider::NullSink;
        let outcome = agent
            .handle(
                &inbound("telegram", "4242", &format!("/pairing approve {code}")),
                &mut sink,
                false,
            )
            .await
            .expect("a reply");

        assert!(outcome.result.content.contains("Approved"), "{outcome:?}");
        assert!(store.is_approved("telegram", "9999"));
    }

    #[tokio::test]
    async fn the_pairing_command_lists_the_pending_requests() {
        let tmp = temp();
        let store = Arc::new(nanobot_pairing::PairingStore::new(
            tmp.0.join("pairing.json"),
        ));
        let code = store
            .generate_code("telegram", "9999", nanobot_pairing::DEFAULT_TTL)
            .expect("code");
        let (agent, _seen) = loop_for(&tmp.0, scripted(vec![text("ok")]));
        let agent = agent.with_pairing(store);

        let mut sink = nanobot_provider::NullSink;
        let outcome = agent
            .handle(
                &inbound("telegram", "4242", "/pairing list"),
                &mut sink,
                false,
            )
            .await
            .expect("a reply");

        assert!(outcome.result.content.contains(&code), "{outcome:?}");
    }

    #[tokio::test]
    async fn the_pairing_command_says_so_when_pairing_is_not_available() {
        let tmp = temp();
        let (agent, _seen) = loop_for(&tmp.0, scripted(vec![text("ok")]));
        let mut sink = nanobot_provider::NullSink;
        let outcome = agent
            .handle(
                &inbound("telegram", "4242", "/pairing list"),
                &mut sink,
                false,
            )
            .await
            .expect("a reply");

        assert!(
            outcome.result.content.contains("not available"),
            "{outcome:?}"
        );
    }

    /// A provider that answers a summarisation request with a fixed summary and
    /// an ordinary turn with a fixed reply, recording every request it saw.
    fn summarising(summary: &'static str) -> Scripted {
        Scripted {
            turns: Mutex::new(Vec::new()),
            seen: Mutex::new(Vec::new()),
            summary: Some(summary.to_string()),
        }
    }
    /// Text of every message in the request at `turn`, or the most recent request
    /// when `turn` is past the end.
    ///
    /// Compaction makes a provider call of its own ahead of the turn's, so the
    /// turn under test is not always the first request seen. Reading index 0 here
    /// silently inspects the summarisation call instead and reports a failure
    /// that looks like the summary never arrived.
    fn seen_texts(scripted: &Scripted, turn: usize) -> Vec<String> {
        let seen = scripted.seen.lock().unwrap();
        let index = turn.min(seen.len().saturating_sub(1));
        seen.get(index)
            .map(|messages| {
                messages
                    .iter()
                    .map(|m| {
                        m.content
                            .iter()
                            .filter_map(|b| match b {
                                nanobot_types::ContentBlock::Text { text } => Some(text.clone()),
                                _ => None,
                            })
                            .collect::<String>()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn truncation_detection_is_conservative() {
        // The real reply that prompted this: a 1194-character answer ending
        // "Just let". It must be caught.
        assert!(looks_truncated(
            "Here is a fairly long analysis of the playlist you shared with me. Just let"
        ));

        // A list legitimately ends without punctuation. Warning on every bullet
        // point would train the reader to ignore the warning, which is worse
        // than having none at all.
        assert!(!looks_truncated(
            "Here is what I found in your playlist:\n\n- The Opposites\n- Yes-R\n- Big2"
        ));
        assert!(!looks_truncated("A complete sentence that ends properly."));
        assert!(!looks_truncated("Ends inside a code fence:"));
        // Too short to have a sentence to be cut from.
        assert!(!looks_truncated("Sure."));
    }

    #[tokio::test]
    async fn a_command_is_answered_without_calling_the_model() {
        // The proof that a command is intercepted: a provider with an empty
        // script would answer "done" if it were consulted, and the
        // summarisation reply is distinct from that, so the assertion is on the
        // content rather than on the provider being quiet.
        let tmp = temp();
        let (loop_, _provider) = loop_for(&tmp.0, scripted(vec![]));

        let mut sink = nanobot_provider::NullSink;
        let turn = loop_
            .handle(&inbound("cli", "c1", "/help"), &mut sink, false)
            .await
            .unwrap();

        assert!(
            turn.result.content.contains("/compact"),
            "help text missing: {:?}",
            turn.result.content
        );
        assert!(
            turn.outbound.content.contains("/compact"),
            "outbound body missing: {:?}",
            turn.outbound.content
        );
        // A command is not conversation, so it is never persisted.
        assert!(
            !SessionStore::new(&tmp.0).exists("telegram:c1"),
            "a command was written to the transcript"
        );
    }

    #[tokio::test]
    async fn a_trigger_runs_the_stored_prompt() {
        let tmp = temp();
        let (loop_, provider) = loop_for(&tmp.0, scripted(vec![text("the standup answer")]));
        let store = Arc::new(crate::triggers::TriggerStore::new(
            tmp.0.join("triggers.json"),
        ));
        store
            .set("standup", "list yesterday's commits")
            .expect("the trigger");
        let loop_ = loop_.with_triggers(store);

        let mut sink = nanobot_provider::NullSink;
        let turn = loop_
            .handle(
                &inbound("cli", "c-trig", "/trigger standup"),
                &mut sink,
                false,
            )
            .await
            .unwrap();

        assert_eq!(turn.result.content, "the standup answer");
        // The model was given the *stored* prompt, not the command.
        let seen = provider.seen.lock().unwrap();
        let last = seen.last().expect("the request");
        assert!(
            last.iter().any(|message| {
                message.content.iter().any(|block| matches!(block,
                    nanobot_types::ContentBlock::Text { text } if text == "list yesterday's commits"))
            }),
            "the stored prompt was not sent: {last:?}"
        );
    }

    #[tokio::test]
    async fn a_trigger_that_does_not_exist_is_reported_not_run() {
        let tmp = temp();
        let (loop_, provider) = loop_for(&tmp.0, scripted(vec![]));
        let store = Arc::new(crate::triggers::TriggerStore::new(
            tmp.0.join("triggers.json"),
        ));
        let loop_ = loop_.with_triggers(store);

        let mut sink = nanobot_provider::NullSink;
        let turn = loop_
            .handle(
                &inbound("cli", "c-trig2", "/trigger nope"),
                &mut sink,
                false,
            )
            .await
            .unwrap();

        assert!(
            turn.result.content.contains("No trigger named 'nope'"),
            "{}",
            turn.result.content
        );
        assert!(
            provider.seen.lock().unwrap().is_empty(),
            "the model was called for a missing trigger"
        );
    }

    #[tokio::test]
    async fn the_trigger_command_lists_the_stored_triggers() {
        let tmp = temp();
        let (loop_, _provider) = loop_for(&tmp.0, scripted(vec![]));
        let store = Arc::new(crate::triggers::TriggerStore::new(
            tmp.0.join("triggers.json"),
        ));
        store
            .set("standup", "list yesterday's commits")
            .expect("the trigger");
        let loop_ = loop_.with_triggers(store);

        let mut sink = nanobot_provider::NullSink;
        let turn = loop_
            .handle(&inbound("cli", "c-trig3", "/trigger"), &mut sink, false)
            .await
            .unwrap();

        assert!(
            turn.result.content.contains("standup"),
            "{}",
            turn.result.content
        );
    }

    #[tokio::test]
    async fn an_unknown_slash_word_is_answered_by_the_model_not_rejected() {
        // Making `/usr/bin/env` unaskable would be a regression in ordinary
        // conversation, so an unrecognised slash-word has to fall through.
        let tmp = temp();
        let (loop_, _provider) = loop_for(&tmp.0, scripted(vec![text("model answer")]));

        let mut sink = nanobot_provider::NullSink;
        let turn = loop_
            .handle(
                &inbound("cli", "c2", "/usr/bin/env is on the path"),
                &mut sink,
                false,
            )
            .await
            .unwrap();

        assert_eq!(turn.result.content, "model answer");
    }

    #[tokio::test]
    async fn a_compacted_session_replays_the_summary_to_the_model() {
        // The integration that was never wired. `SessionStore::replay` can be
        // correct and still be useless if the loop reads history with `tail`
        // instead -- the summary then never reaches the model, and compaction
        // silently does nothing.
        let tmp = temp();
        let provider = Arc::new(summarising("EARLIER: the user asked about X"));
        let loop_ = AgentLoop::new(
            Arc::new(SessionStore::new(&tmp.0)),
            provider.clone(),
            Arc::new(ToolRegistry::new()),
            LoopConfig {
                model: "m".into(),
                temperature: None,
                max_tokens: None,
                history_messages: 40,
                compact_trigger_chars: None,
            },
            tmp.0.clone(),
        );
        let store = SessionStore::new(&tmp.0);

        // Seed history, then compact with an explicit store handle.
        for i in 0..10 {
            store
                .append(
                    "telegram:1",
                    &TranscriptEntry {
                        role: "user".into(),
                        content: format!("old turn {i}"),
                        tool_call_ids: vec![],
                        timestamp: i as i64,
                    },
                )
                .unwrap();
        }
        let mut sink = nanobot_provider::NullSink;
        let report = loop_.compact("telegram:1", &mut sink).await.unwrap();
        assert!(report.is_some(), "nothing was compacted");
        assert!(report.unwrap().summarised, "summary came from the fallback");

        // The next turn must open with the summary, not the raw old turns.
        let mut sink = nanobot_provider::NullSink;
        loop_
            .handle(
                &inbound("telegram", "1", "what did I ask about?"),
                &mut sink,
                false,
            )
            .await
            .unwrap();

        // `usize::MAX` selects the most recent request: compaction made a provider call
        // of its own first, so the turn under test is the last one, not the first.
        let sent = seen_texts(&provider, usize::MAX);
        assert!(
            sent.iter()
                .any(|t| t.contains("EARLIER: the user asked about X")),
            "summary never reached the model: {sent:?}"
        );
        assert!(
            !sent.iter().any(|t| t.contains("old turn 0")),
            "covered prefix was replayed as well as summarised: {sent:?}"
        );
    }

    #[tokio::test]
    async fn request_pressure_compacts_before_sending() {
        // Upstream triggers on the request about to be sent, not on a turn count.
        // A tiny threshold stands in for a full context window.
        let tmp = temp();
        let provider = Arc::new(summarising("SUMMARY"));
        let store = Arc::new(SessionStore::new(&tmp.0));
        for i in 0..12 {
            store
                .append(
                    "telegram:2",
                    &TranscriptEntry {
                        role: "user".into(),
                        content: format!("a fairly long old turn number {i}"),
                        tool_call_ids: vec![],
                        timestamp: i as i64,
                    },
                )
                .unwrap();
        }
        let loop_ = AgentLoop::new(
            store.clone(),
            provider.clone(),
            Arc::new(ToolRegistry::new()),
            LoopConfig {
                model: "m".into(),
                temperature: None,
                max_tokens: None,
                history_messages: 40,
                compact_trigger_chars: Some(1),
            },
            tmp.0.clone(),
        );

        let mut sink = nanobot_provider::NullSink;
        loop_
            .handle(&inbound("telegram", "2", "hello"), &mut sink, false)
            .await
            .unwrap();

        // The checkpoint exists, so compaction ran during the turn.
        assert!(
            store.checkpoint("telegram:2").is_some(),
            "pressure did not trigger compaction"
        );
    }

    #[tokio::test]
    async fn a_turn_below_the_threshold_does_not_compact() {
        // The control. Without this, a compactor that fires every turn would
        // pass the pressure test above.
        let tmp = temp();
        let provider = Arc::new(summarising("SUMMARY"));
        let store = Arc::new(SessionStore::new(&tmp.0));
        store
            .append(
                "telegram:3",
                &TranscriptEntry {
                    role: "user".into(),
                    content: "short".into(),
                    tool_call_ids: vec![],
                    timestamp: 1,
                },
            )
            .unwrap();
        let loop_ = AgentLoop::new(
            store.clone(),
            provider.clone(),
            Arc::new(ToolRegistry::new()),
            LoopConfig {
                model: "m".into(),
                temperature: None,
                max_tokens: None,
                history_messages: 40,
                compact_trigger_chars: Some(1_000_000),
            },
            tmp.0.clone(),
        );

        let mut sink = nanobot_provider::NullSink;
        loop_
            .handle(&inbound("telegram", "3", "hello"), &mut sink, false)
            .await
            .unwrap();

        assert!(
            store.checkpoint("telegram:3").is_none(),
            "compacted a request that was nowhere near the limit"
        );
    }
    #[test]
    fn the_loop_names_the_model_it_talks_to() {
        let tmp = temp();
        let (loop_, _) = loop_for(&tmp.0, scripted(vec![]));
        assert_eq!(loop_.model_name(), "m");
    }
}
