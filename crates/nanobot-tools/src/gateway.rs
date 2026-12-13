//! The gateway: the composition root.
//!
//! Long-lived and headless. Owns the bus, owns the [`AgentLoop`], and pumps
//! messages between them until shutdown. Channels plug in from the outside by
//! holding an [`InboundSink`] and an outbound handle, so the gateway never needs
//! to know a channel exists.
//!
//! # Concurrency
//!
//! One turn per session at a time, many sessions at once. Running every turn on
//! one task would mean a slow provider call in one chat stalls every other chat,
//! which for a messaging agent is indistinguishable from being down. Ordering is
//! preserved per session, which is the ordering that is observable — two chats
//! have no order to preserve.
//!
//! # Memory
//!
//! The gateway is expected to sit idle for days. Nothing here holds a
//! transcript: the loop loads a bounded window per turn and writes it back to
//! disk. The only retained state is the set of in-flight session keys.

use crate::agent_loop::{AgentLoop, LoopError, TurnOutcome};
use crate::commands::{self, Command};
use crate::streaming::StreamPublisher;
use nanobot_bus::{InboundReceiver, InboundSink, MessageBus};
use nanobot_types::{InboundMessage, LlmUsage, OutboundMessage};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::watch;

/// Why the gateway stopped.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("no inbound messages: the bus was taken apart")]
    BusClosed,
}

/// A handle that asks the gateway to stop.
#[derive(Debug, Clone)]
pub struct ShutdownHandle {
    tx: Arc<watch::Sender<bool>>,
}

impl ShutdownHandle {
    /// Asks the gateway to stop after the current turn.
    ///
    /// `send_replace`, not `send`: `send` fails when the channel has no
    /// receivers and does *not* store the value. The gateway may hold no
    /// receiver yet when a stop is requested before `run` begins, which would
    /// make the flag a notification rather than latched state -- and the stop
    /// would be silently lost.
    pub fn shutdown(&self) {
        self.tx.send_replace(true);
    }

    /// Whether shutdown has been requested.
    pub fn is_shutting_down(&self) -> bool {
        *self.tx.borrow()
    }

    /// A receiver that becomes ready when shutdown is requested.
    ///
    /// For subsystems that run alongside the gateway -- channels -- so they
    /// stop with it rather than being killed with the process.
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.tx.subscribe()
    }
}

/// Publishes replies back to whoever is listening.
pub type OutboundHandle = Arc<MessageBus>;

/// The running gateway.
pub struct Gateway {
    bus: Arc<MessageBus>,
    inbound: InboundReceiver,
    /// Retained deliberately.
    ///
    /// `InboundSink` holds the only sender for the inbound queue. Dropping it
    /// closes that queue, and `recv` then returns `None` -- which looks exactly
    /// like a clean shutdown. The gateway starts, prints its banner, and exits
    /// zero without ever having processed a message.
    sink: InboundSink,
    shutdown: Arc<watch::Sender<bool>>,
}

impl Gateway {
    /// Builds a gateway over a bus.
    pub fn new(bus: MessageBus) -> Self {
        let (sink, inbound) = bus.clone().into_parts();
        Self::from_parts(Arc::new(bus), inbound, sink)
    }

    /// Builds a gateway over an existing bus and receiver.
    pub fn from_parts(bus: Arc<MessageBus>, inbound: InboundReceiver, sink: InboundSink) -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            bus,
            inbound,
            sink,
            shutdown: Arc::new(tx),
        }
    }

    /// The sink a channel enqueues into.
    pub fn sink(&self) -> InboundSink {
        self.sink.clone()
    }

    /// The handle channels use to publish outbound traffic.
    pub fn outbound(&self) -> OutboundHandle {
        self.bus.clone()
    }

    /// A handle that stops the gateway.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            tx: self.shutdown.clone(),
        }
    }

    /// Runs until shutdown, then drains in-flight turns.
    ///
    /// In-flight turns are awaited rather than abandoned. A dropped turn would
    /// leave a transcript ending on an unanswered question, and the next message
    /// would replay it as though the agent had ignored it.
    pub async fn run(mut self, agent: AgentLoop, unified: bool) -> Result<(), GatewayError> {
        let mut rx = self.shutdown.subscribe();
        // Session -> the handle that can abort its turn. Not a plain set:
        // /stop has to reach the specific task, and only the handle can stop it.
        let mut running: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
        // Messages held because their session is mid-turn. Bounded by the
        // bus queue depth, which is already bounded.
        let mut pending: Vec<(String, InboundMessage)> = Vec::new();
        // When each session's batch last received a message. A turn starts once
        // its window has passed with nothing new, so a burst collapses into one
        // reply instead of one reply per message.
        let mut debounce: HashMap<String, std::time::Instant> = HashMap::new();
        let mut tasks = tokio::task::JoinSet::new();
        let bus = self.bus.clone();

        loop {
            // Checked before waiting for work, so a shutdown requested before
            // `run` began is honoured. `changed()` alone only fires for values
            // set after the subscription and would never see it.
            if *rx.borrow_and_update() {
                break;
            }
            tokio::select! {
                // Only ever set to true, so any change is a stop.
                _ = rx.changed() => break,
                incoming = self.inbound.recv() => {
                    let Some(message) = incoming else {
                        break;
                    };
                    let key = agent.session_key_for(&message, unified);

                    // A second message for a session already in flight must not
                    // run alongside it -- two turns writing one transcript
                    // would interleave. It is *held*, not dropped: `recv` has
                    // already removed it from the bus queue, so discarding it
                    // here loses the user's message entirely.
                    // `/stop` is handled here and nowhere else, and it must come *before* the
                    // busy check below. A turn in flight marks its session busy,
                    // so a `/stop` arriving through the normal path would be
                    // held as pending -- delivered precisely when it is no longer
                    // needed, having cancelled nothing. By then the turn it was
                    // meant to stop has already finished.
                    if commands::parse(&message.content) == Some(Command::Stop) {
                        if let Some(handle) = running.get(&key) {
                            handle.abort();
                            // Left in `running` on purpose. The aborted task is
                            // still in the JoinSet and reaping is what clears it,
                            // so removing the entry now would let a new message
                            // start a turn alongside one that is still winding
                            // down.
                            let reply = OutboundMessage::text(
                                &message.channel,
                                &message.chat_id,
                                "Stopped. Nothing further will be sent for that turn.",
                            );
                            if bus.publish_outbound(reply).is_err() {
                                tracing::debug!(session = %key, "/stop reply dropped");
                            }
                            continue;
                        }
                        // Nothing running: fall through, so the loop answers
                        // "nothing to stop" rather than the gateway staying
                        // silent on a command it did not act on.
                    }

                    if running.contains_key(&key) {
                        pending.push((key, message));
                        continue;
                    }
                    // Not running, but not started either: every message waits
                    // out the coalescing window so a burst collapses into one
                    // reply rather than one reply each.
                    let deadline = std::time::Instant::now() + COALESCE_WINDOW;
                    pending.push((key.clone(), message));
                    debounce.insert(key, deadline);
                }
                // Wakes periodically so finished turns are reaped. Without this
                // a completed task is only noticed when the next message
                // arrives, which for a quiet gateway is never.
                _ = tokio::time::sleep(REAP_INTERVAL) => {}
            }

            // Reap finished turns so `running` reflects reality rather than
            // growing for the lifetime of the process. An unbounded map here is
            // a slow leak in something meant to run for days.
            while let Some(joined) = tasks.try_join_next() {
                if let Ok(key) = joined {
                    running.remove(&key);
                    // Anything still held for this session now has a free slot.
                    // Re-arming the window rather than starting immediately gives
                    // a message that landed while the turn was finishing time to
                    // join the batch instead of becoming a reply of its own.
                    debounce.insert(key, std::time::Instant::now() + COALESCE_WINDOW);
                }
            }

            // Start every session whose batch has settled and whose slot is free.
            let now = std::time::Instant::now();
            let ready: Vec<String> = debounce
                .iter()
                .filter(|(key, deadline)| **deadline <= now && !running.contains_key(*key))
                .map(|(key, _)| key.clone())
                .collect();
            for key in ready {
                debounce.remove(&key);
                // One turn at a time per session. `running` is keyed by session,
                // so starting a second would overwrite the first handle and
                // leave that turn unstoppable -- which is how `/stop` would
                // silently stop working.
                if let Some(message) = take_next_message(&mut pending, &key) {
                    start_turn(
                        &key,
                        message,
                        &agent,
                        &bus,
                        unified,
                        &mut running,
                        &mut tasks,
                    );
                }
            }
        }

        // Drain: every message already accepted gets answered.
        //
        // Messages still inside their coalescing window have not started a turn yet, and
        // dropping them loses the user's message silently -- the transcript would end on
        // a question nobody answered, which replays as though the agent ignored it. So
        // the window is bypassed here, and the drain runs in rounds: one turn per session
        // at a time, because `running` is keyed by session and starting a second would
        // overwrite the first turn's abort handle.
        while !pending.is_empty() {
            let mut sessions: Vec<String> = Vec::new();
            for (key, _) in &pending {
                if !sessions.iter().any(|seen| seen == key) {
                    sessions.push(key.clone());
                }
            }
            let mut started = 0usize;
            for key in sessions {
                if let Some(message) = take_next_message(&mut pending, &key) {
                    start_turn(
                        &key,
                        message,
                        &agent,
                        &bus,
                        unified,
                        &mut running,
                        &mut tasks,
                    );
                    started += 1;
                }
            }
            // `take_next_message` always removes at least one entry, so `pending` shrinks
            // every round. The guard is belt and braces against a spin.
            if started == 0 {
                break;
            }
            while let Some(joined) = tasks.join_next().await {
                let _ = joined;
            }
            running.clear();
        }
        Ok(())
    }
}

/// Removes and returns the next message held for `key`.
///
/// Consecutive non-command messages are merged into one, so a burst produces a
/// single reply. A command is returned alone and breaks the batch: `/new`
/// sitting between two questions has to run as its own turn, or those questions
/// would be answered against a session it had just wiped.
///
/// Order is preserved. A batch is consumed one item at a time so only one turn
/// runs per session; the remainder is picked up when that turn finishes.
fn take_next_message(
    pending: &mut Vec<(String, InboundMessage)>,
    key: &str,
) -> Option<InboundMessage> {
    let first = pending.iter().position(|(held, _)| held == key)?;

    // A command stands alone.
    if commands::is_command(&pending[first].1.content) {
        let (_, message) = pending.remove(first);
        return Some(message);
    }

    // Otherwise consume the run of ordinary messages that follows, up to the
    // next command or the next session's message.
    let mut end = first;
    while end < pending.len()
        && pending[end].0 == key
        && !commands::is_command(&pending[end].1.content)
    {
        end += 1;
    }

    let mut merged = pending[first].1.clone();
    for (_, next) in pending.drain(first + 1..end) {
        // Blank-line separated, so two one-line questions stay two lines rather
        // than running together into a paragraph the model reads as one ask.
        merged.content.push_str("\n\n");
        merged.content.push_str(&next.content);
        merged.media.extend(next.media);
    }
    let _ = pending.remove(first);
    Some(merged)
}

/// Starts a turn and records its session as busy.
///
/// The task publishes its own reply. Publishing from the caller's reap loop
/// instead looks tidier but strands the last message: after spawning, control
/// returns to `select`, which blocks with nothing left to wake it when the turn
/// finishes.
fn start_turn(
    key: &str,
    message: InboundMessage,
    agent: &AgentLoop,
    bus: &OutboundHandle,
    unified: bool,
    running: &mut HashMap<String, tokio::task::AbortHandle>,
    tasks: &mut tokio::task::JoinSet<String>,
) {
    let agent = agent.clone();
    let bus = bus.clone();
    let task_key = key.to_string();
    let log_key = key.to_string();
    let handle = tasks.spawn(async move {
        if let Some(turn) = run_turn(&agent, &bus, &message, unified).await {
            if bus.publish_outbound(turn.outbound).is_err() {
                tracing::debug!(
                    session = %log_key,
                    "nobody is subscribed for outbound; the reply was dropped"
                );
            }
        }
        task_key
    });
    running.insert(key.to_string(), handle);
}

/// Mints stream ids. Monotonic, so two turns in one chat never share one.
static STREAM_SEQ: AtomicU64 = AtomicU64::new(1);

/// How often finished turns are reaped.
///
/// Short enough that a session frees up promptly, long enough not to spin. Only
/// affects how soon a session accepts its next message, never correctness.
const REAP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

/// How long a session must be quiet before its batch is answered.
///
/// Short on purpose. The obvious alternative -- start the first message
/// immediately and merge only the rest -- costs nothing in latency and still
/// collapses a burst from N replies to 2. This costs a fixed delay on *every*
/// message, including a lone one, to get it to 1.
///
/// The trade is worth it because a turn costs seconds: 400 ms is a small
/// fraction of a reply the user is already waiting on, and the user is often
/// still typing when it elapses. A longer window would merge more aggressively
/// and make every single message feel broken.
const COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(400);

/// Runs one turn, converting a failure into something publishable.
///
/// A turn that fails still produces an outbound message. Dropping it would leave
/// the user waiting on a reply that will never come, with no indication of
/// whether the agent is busy or broken.
async fn run_turn(
    agent: &AgentLoop,
    bus: &Arc<MessageBus>,
    message: &InboundMessage,
    unified: bool,
) -> Option<TurnOutcome> {
    // A sink that republishes the reply as it is written, so a channel can edit
    // the message in place. A `NullSink` here would discard every delta, which
    // is why streaming did nothing even when the provider was streaming.
    //
    // The id is minted here rather than by the loop so the partials and the
    // final message agree on it. If they differed, a channel would create a
    // message for the partials and a second one for the reply.
    let stream_id = format!(
        "{}:{}",
        agent.session_key_for(message, unified),
        STREAM_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let mut sink = StreamPublisher::new(
        bus.clone(),
        &message.channel,
        &message.chat_id,
        stream_id.clone(),
        message.metadata.clone(),
    );
    let outcome = agent.handle(message, &mut sink, unified).await;
    sink.finish();
    match outcome {
        Ok(mut turn) => {
            turn.outbound.stream_id = Some(stream_id);
            Some(turn)
        }
        Err(LoopError::NoExistingSession) => {
            tracing::info!(
                channel = %message.channel,
                chat = %message.chat_id,
                "no session and the channel requires one; refusing rather than creating"
            );
            None
        }
        Err(other) => {
            tracing::warn!(error = %other, "turn failed");
            let mut out = nanobot_types::OutboundMessage::text(
                &message.channel,
                &message.chat_id,
                format!("I could not answer that: {other}"),
            );
            out.stream_id = Some(format!("{}:error", agent.session_key_for(message, unified)));
            Some(TurnOutcome {
                session_key: agent.session_key_for(message, unified),
                outbound: out,
                result: crate::runner::AgentRunResult {
                    content: String::new(),
                    messages: Vec::new(),
                    tools_used: Vec::new(),
                    usage: LlmUsage::default(),
                    iterations: 0,
                    stop_reason: crate::runner::RunStopReason::MaxIterations,
                    provider_stop: None,
                    error: Some(other.to_string()),
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_loop::LoopConfig;
    use crate::registry::ToolRegistry;
    use async_trait::async_trait;
    use nanobot_provider::{Completion, CompletionRequest, EventSink};
    use nanobot_types::{InboundMessage, LlmUsage, OutboundMessage};
    use std::sync::Mutex;

    /// Answers after a delay, so ordering and concurrency can be observed.
    #[derive(Debug)]
    struct Slow {
        delay_ms: u64,
        turns: Mutex<Vec<(String, u64)>>,
        /// When each turn started and finished.
        ///
        /// Recorded so overlap can be observed directly. Measuring the total
        /// wall-clock time instead makes the test a race against the machine's
        /// load: on a busy CI runner two turns that *did* overlap can take
        /// longer than two turns that did not.
        spans: Mutex<Vec<(std::time::Instant, std::time::Instant)>>,
    }

    #[async_trait]
    impl nanobot_provider::Provider for Slow {
        fn id(&self) -> &str {
            "slow"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        async fn complete(
            &self,
            req: &CompletionRequest,
            _sink: &mut dyn EventSink,
        ) -> Result<Completion, nanobot_types::ProviderError> {
            // The whole request, not just the first message: history is
            // replayed ahead of the new question, so `messages.first()` is the
            // start of the prior turn rather than the current prompt.
            let transcript = req
                .messages
                .iter()
                .map(|m| m.text())
                .collect::<Vec<_>>()
                .join(" | ");
            let started = std::time::Instant::now();
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            let finished = std::time::Instant::now();
            self.turns
                .lock()
                .unwrap()
                .push((transcript.clone(), self.delay_ms));
            self.spans.lock().unwrap().push((started, finished));
            Ok(Completion {
                text: format!("re: {transcript}"),
                reasoning: String::new(),
                tool_calls: vec![],
                stop_reason: nanobot_provider::StopReason::EndTurn,
                usage: LlmUsage::default(),
            })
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
        let d = std::env::temp_dir().join(format!("nb-gw-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        Temp(d)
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

    fn agent(dir: &std::path::Path, delay_ms: u64) -> (AgentLoop, Arc<Slow>) {
        let provider = Arc::new(Slow {
            delay_ms,
            turns: Mutex::new(Vec::new()),
            spans: Mutex::new(Vec::new()),
        });
        let held = provider.clone();
        let agent = AgentLoop::new(
            Arc::new(nanobot_bus::SessionStore::new(dir)),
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
        (agent, held)
    }

    /// Waits for one outbound message, or fails.
    async fn next_outbound(
        rx: &mut tokio::sync::broadcast::Receiver<OutboundMessage>,
    ) -> OutboundMessage {
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for a reply")
            .expect("broadcast closed")
    }

    #[tokio::test]
    async fn stop_aborts_the_turn_in_flight() {
        // The one command that cannot live in the agent loop. A running turn
        // marks its session busy, so a `/stop` arriving through the normal path
        // would be held as pending and delivered precisely when it is no longer
        // needed -- having cancelled nothing. The gateway has to intercept it
        // before the busy check, and has to abort the task rather than merely
        // stop listening to it.
        let tmp = temp();
        // Long enough that the turn is certainly still running when `/stop` lands.
        let (agent, _) = agent(&tmp.0, 3_000);
        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();

        let worker = tokio::spawn(gateway.run(agent, false));
        sink.enqueue(inbound("telegram", "1", "a long question"))
            .await
            .unwrap();
        // Past the coalescing window, so the turn has genuinely started. Sending
        // `/stop` earlier is a different case: nothing is running yet, so the
        // command is answered as "nothing to stop" rather than cancelling.
        tokio::time::sleep(COALESCE_WINDOW + std::time::Duration::from_millis(200)).await;
        sink.enqueue(inbound("telegram", "1", "/stop"))
            .await
            .unwrap();

        let reply = next_outbound(&mut rx).await;
        assert!(
            reply.content.contains("Stopped"),
            "expected a stop acknowledgement, got {:?}",
            reply.content
        );

        // The aborted turn must never publish a reply afterwards.
        let leaked = tokio::time::timeout(std::time::Duration::from_millis(4_500), rx.recv())
            .await
            .ok()
            .and_then(|received| received.ok())
            .map(|message| message.content);
        assert!(
            leaked
                .as_deref()
                .is_none_or(|text| text.contains("Stopped")),
            "the cancelled turn still delivered: {leaked:?}"
        );

        shutdown.shutdown();
        worker.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn stop_with_nothing_running_says_so_rather_than_staying_silent() {
        let tmp = temp();
        let (agent, _) = agent(&tmp.0, 0);
        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();

        let worker = tokio::spawn(gateway.run(agent, false));
        sink.enqueue(inbound("telegram", "9", "/stop"))
            .await
            .unwrap();

        let reply = next_outbound(&mut rx).await;
        assert!(
            reply.content.contains("Nothing to stop"),
            "a no-op /stop was silent: {:?}",
            reply.content
        );

        shutdown.shutdown();
        worker.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_burst_of_messages_produces_one_reply() {
        // The bug this exists for: 18 queued Telegram messages produced 18
        // replies in about a second, because every message became its own turn.
        let tmp = temp();
        let (agent, _) = agent(&tmp.0, 0);
        let gateway = Gateway::new(MessageBus::with_limits(64, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();
        let worker = tokio::spawn(gateway.run(agent, false));

        for i in 0..18 {
            sink.enqueue(inbound("telegram", "1", &format!("question {i}")))
                .await
                .unwrap();
        }

        let reply = next_outbound(&mut rx).await;
        // One turn means the model saw all eighteen in one request.
        for i in 0..18 {
            assert!(
                reply.content.contains(&format!("question {i}")),
                "message {i} was dropped by coalescing: {}",
                reply.content
            );
        }

        // And only one. Anything further means the batch did not merge.
        let extra = tokio::time::timeout(std::time::Duration::from_millis(800), rx.recv()).await;
        assert!(
            extra.is_err(),
            "a burst produced a second reply: {:?}",
            extra.ok().map(|r| r.map(|m| m.content))
        );

        shutdown.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[tokio::test]
    async fn a_command_in_a_burst_is_not_merged_into_the_reply() {
        // `/new` between two questions has to run as its own turn. Merged in,
        // the questions would be answered against a session it had just wiped.
        let tmp = temp();
        let (agent, _) = agent(&tmp.0, 0);
        let gateway = Gateway::new(MessageBus::with_limits(64, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();
        let worker = tokio::spawn(gateway.run(agent, false));

        sink.enqueue(inbound("telegram", "1", "first question"))
            .await
            .unwrap();
        sink.enqueue(inbound("telegram", "1", "/new"))
            .await
            .unwrap();
        sink.enqueue(inbound("telegram", "1", "second question"))
            .await
            .unwrap();

        let mut replies = Vec::new();
        for _ in 0..3 {
            let Ok(received) =
                tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await
            else {
                break;
            };
            replies.push(received.unwrap().content);
        }

        assert!(
            replies.iter().any(|r| r.contains("Session reset")),
            "the command never ran on its own: {replies:?}"
        );
        assert!(
            !replies.iter().any(|r| r.contains("/new")),
            "a command was merged into a model turn: {replies:?}"
        );

        shutdown.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[tokio::test]
    async fn messages_from_different_sessions_are_never_merged() {
        // The merge is per session. Two chats coalescing into one turn would
        // deliver one chat's answer to the other.
        let tmp = temp();
        let (agent, _) = agent(&tmp.0, 0);
        let gateway = Gateway::new(MessageBus::with_limits(64, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();
        let worker = tokio::spawn(gateway.run(agent, false));

        sink.enqueue(inbound("telegram", "1", "chat one"))
            .await
            .unwrap();
        sink.enqueue(inbound("telegram", "2", "chat two"))
            .await
            .unwrap();

        let first = next_outbound(&mut rx).await;
        let second = next_outbound(&mut rx).await;
        assert_ne!(first.chat_id, second.chat_id, "the two chats merged");

        shutdown.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[test]
    fn a_batch_keeps_its_order_and_joins_with_a_blank_line() {
        let mut pending: Vec<(String, InboundMessage)> = vec![
            ("k".into(), inbound("telegram", "1", "first")),
            ("k".into(), inbound("telegram", "1", "second")),
            ("k".into(), inbound("telegram", "1", "third")),
        ];
        let merged = take_next_message(&mut pending, "k").unwrap();
        // Blank-line separated, so two one-line questions stay two lines rather
        // than running together into one paragraph.
        assert_eq!(merged.content, "first\n\nsecond\n\nthird");
        assert!(pending.is_empty(), "the batch was not fully consumed");
    }

    #[test]
    fn a_command_breaks_a_batch_and_leaves_the_rest_held() {
        let mut pending: Vec<(String, InboundMessage)> = vec![
            ("k".into(), inbound("telegram", "1", "before")),
            ("k".into(), inbound("telegram", "1", "/new")),
            ("k".into(), inbound("telegram", "1", "after")),
        ];
        let first = take_next_message(&mut pending, "k").unwrap();
        assert_eq!(first.content, "before", "a command was merged in");

        let command = take_next_message(&mut pending, "k").unwrap();
        assert_eq!(command.content, "/new");

        let last = take_next_message(&mut pending, "k").unwrap();
        assert_eq!(last.content, "after");
        assert!(pending.is_empty());
    }

    #[test]
    fn another_sessions_message_is_never_swallowed() {
        // `pending` is shared across sessions, so the scan must stop at the
        // boundary rather than merging across it.
        let mut pending: Vec<(String, InboundMessage)> = vec![
            ("a".into(), inbound("telegram", "1", "chat a")),
            ("b".into(), inbound("telegram", "2", "chat b")),
            ("a".into(), inbound("telegram", "1", "chat a again")),
        ];
        let merged = take_next_message(&mut pending, "a").unwrap();
        assert_eq!(merged.content, "chat a");
        assert_eq!(pending.len(), 2, "a session's message was consumed");
        assert!(take_next_message(&mut pending, "a").is_some());
        assert_eq!(pending.len(), 1);
    }

    #[tokio::test]
    async fn an_inbound_message_produces_an_outbound_reply() {
        let tmp = temp();
        let (agent, _) = agent(&tmp.0, 0);
        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();

        let worker = tokio::spawn(gateway.run(agent, false));
        sink.enqueue(inbound("telegram", "1", "hello"))
            .await
            .unwrap();

        let reply = next_outbound(&mut rx).await;
        assert_eq!(reply.channel, "telegram");
        assert_eq!(reply.chat_id, "1");
        // The provider echoes the whole request, which now begins with the system
        // prompt. Assert on the user text, not the echo shape.
        assert!(reply.content.contains("hello"), "{}", reply.content);
        assert!(reply.stream_id.is_some());

        shutdown.shutdown();
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn shutdown_stops_the_gateway_promptly() {
        let tmp = temp();
        let (agent, _) = agent(&tmp.0, 0);
        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let shutdown = gateway.shutdown_handle();
        shutdown.shutdown();
        let worker = tokio::spawn(gateway.run(agent, false));
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .expect("shutdown hung")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn two_sessions_run_concurrently() {
        // One task for every turn would let a slow chat stall every other chat,
        // which reads to a user as being down.
        let tmp = temp();
        let (agent, slow) = agent(&tmp.0, 300);
        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();
        let worker = tokio::spawn(gateway.run(agent, false));

        sink.enqueue(inbound("telegram", "1", "a")).await.unwrap();
        sink.enqueue(inbound("telegram", "2", "b")).await.unwrap();
        let one = next_outbound(&mut rx).await;
        let two = next_outbound(&mut rx).await;

        assert!(one.chat_id != two.chat_id, "expected two distinct chats");

        // Overlap is the property under test, and it is checked by looking at
        // when each turn ran rather than at the total wall-clock time.
        //
        // A total is a race against the machine's load. On a loaded CI runner
        // two turns that *did* overlap can take longer end to end than the
        // budget, and the test fails for a reason that has nothing to do with
        // the gateway. The spans say exactly what happened: the second turn
        // started before the first one finished.
        let spans = slow.spans.lock().unwrap().clone();
        assert_eq!(spans.len(), 2, "expected two turns");
        let (first_start, first_end) = spans[0];
        let (second_start, second_end) = spans[1];
        let overlapped = second_start < first_end && first_start < second_end;
        assert!(
            overlapped,
            "the two turns did not overlap: first {first_start:?}..{first_end:?}, \
             second {second_start:?}..{second_end:?}"
        );

        shutdown.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[tokio::test]
    async fn a_refused_session_produces_no_reply() {
        // A channel that requires an existing session must be refused quietly,
        // not answered as though a new conversation had started.
        let tmp = temp();
        let (agent, _) = agent(&tmp.0, 0);
        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();
        let worker = tokio::spawn(gateway.run(agent, false));

        let mut msg = inbound("telegram", "9", "hi");
        msg.require_existing_session = true;
        sink.enqueue(msg).await.unwrap();

        let got = tokio::time::timeout(std::time::Duration::from_millis(600), rx.recv()).await;
        assert!(got.is_err(), "a refused session should stay silent");

        shutdown.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[tokio::test]
    async fn an_in_flight_turn_is_answered_even_while_shutting_down() {
        // Abandoning it would leave a transcript ending on a question nobody
        // answered, which replays as though the agent ignored it.
        let tmp = temp();
        let (agent, _) = agent(&tmp.0, 250);
        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();
        let worker = tokio::spawn(gateway.run(agent, false));

        sink.enqueue(inbound("telegram", "1", "slow"))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        shutdown.shutdown();

        // Draining means the reply still arrives.
        let reply = next_outbound(&mut rx).await;
        assert!(reply.content.contains("slow"), "{}", reply.content);
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn history_carries_across_two_messages_in_one_session() {
        let tmp = temp();
        let (agent, provider) = agent(&tmp.0, 0);
        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();
        let worker = tokio::spawn(gateway.run(agent, false));

        sink.enqueue(inbound("telegram", "1", "first"))
            .await
            .unwrap();
        next_outbound(&mut rx).await;
        sink.enqueue(inbound("telegram", "1", "second"))
            .await
            .unwrap();
        next_outbound(&mut rx).await;

        let recorded = provider.turns.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        // Turn 1 answered with an echo of the whole request, which begins with
        // the system prompt. Turn 2 must see turn 1's *user text* in its
        // transcript, which is what proves history carried.
        assert!(
            recorded[1].0.contains("first"),
            "turn 2 did not see turn 1: {}",
            recorded[1].0
        );

        shutdown.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[tokio::test]
    async fn a_tool_turn_round_trips_through_the_gateway() {
        use crate::tool::{Tool, ToolResult};
        use serde_json::Value;
        struct Echo;
        #[async_trait]
        impl Tool for Echo {
            fn name(&self) -> &str {
                "echo"
            }
            fn description(&self) -> &str {
                "e"
            }
            fn parameters(&self) -> &serde_json::Map<String, Value> {
                static S: std::sync::OnceLock<serde_json::Map<String, Value>> =
                    std::sync::OnceLock::new();
                S.get_or_init(|| {
                    serde_json::from_value(serde_json::json!({"type": "object", "properties": {}}))
                        .unwrap()
                })
            }
            fn read_only(&self) -> bool {
                true
            }
            async fn execute(&self, _a: Value) -> ToolResult {
                ToolResult::ok("tool ran")
            }
        }

        /// Calls the tool once, then answers.
        #[derive(Debug)]
        struct CallsOnce {
            called: Mutex<bool>,
        }
        #[async_trait]
        impl nanobot_provider::Provider for CallsOnce {
            fn id(&self) -> &str {
                "calls-once"
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            async fn complete(
                &self,
                _req: &CompletionRequest,
                _sink: &mut dyn EventSink,
            ) -> Result<Completion, nanobot_types::ProviderError> {
                let already = *self.called.lock().unwrap();
                *self.called.lock().unwrap() = true;
                Ok(Completion {
                    text: if already {
                        "done".into()
                    } else {
                        String::new()
                    },
                    reasoning: String::new(),
                    tool_calls: if already {
                        vec![]
                    } else {
                        vec![nanobot_provider::ToolCall {
                            id: "t1".into(),
                            name: "echo".into(),
                            arguments: serde_json::json!({}),
                        }]
                    },
                    stop_reason: if already {
                        nanobot_provider::StopReason::EndTurn
                    } else {
                        nanobot_provider::StopReason::ToolUse
                    },
                    usage: LlmUsage::default(),
                })
            }
        }

        let tmp = temp();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(Echo));
        let agent = AgentLoop::new(
            Arc::new(nanobot_bus::SessionStore::new(&tmp.0)),
            Arc::new(CallsOnce {
                called: Mutex::new(false),
            }),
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

        let gateway = Gateway::new(MessageBus::with_limits(16, 600));
        let sink = gateway.sink();
        let mut rx = gateway.outbound().subscribe_outbound();
        let shutdown = gateway.shutdown_handle();
        let worker = tokio::spawn(gateway.run(agent, false));

        sink.enqueue(inbound("telegram", "1", "use the tool"))
            .await
            .unwrap();
        let reply = next_outbound(&mut rx).await;
        assert_eq!(reply.content, "done");

        // The tool call and its result are both in the transcript.
        let store = nanobot_bus::SessionStore::new(&tmp.0);
        let tail = store.tail("telegram:1", 20).unwrap();
        assert!(
            tail.iter().any(|e| e.role == "tool"),
            "no tool result persisted"
        );

        shutdown.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }
}
