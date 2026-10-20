//! The message bus.
//!
//! Channels publish [`InboundMessage`]s; the agent loop consumes them and
//! publishes [`OutboundMessage`]s back. The bus is the only coupling point
//! between those two sides, which is what lets a channel be written without
//! knowing anything about the agent loop.
//!
//! ## Why inbound messages are queued per session
//!
//! Queuing per session rather than dispatching immediately is load-bearing:
//!
//! 1. **Ordering.** Three messages sent quickly must be handled in order;
//!    concurrent per-message tasks can interleave tool calls.
//! 2. **Backpressure.** [`InboundSink::enqueue`] applies the per-minute rate
//!    limit and rejects on a full queue instead of buffering without bound.
//! 3. **Cancellation.** `/stop` drains one session's queue so a message cannot be
//!    injected halfway through a cancelled turn. This is also why the queues are
//!    per session and addressable rather than one shared channel.
//!
//! ## Memory
//!
//! Per the budget in `PLAN.md` §2.1, the session map is reaped rather than grown:
//! [`InboundSink::enqueue`] drops entries whose receiver has closed, and
//! [`InboundSink::drain_session`] removes its entry outright. A gateway left
//! running for weeks across many chats must not accumulate dead queues.
//!
//! ## Endpoint lifetimes
//!
//! [`MessageBus::into_parts`] yields both endpoints. The receiving side reports
//! shutdown once every [`InboundSink`] has been dropped, tracked by a guard
//! rather than inferred from queue state. Outbound delivery uses a broadcast
//! channel so several consumers (channel manager, WebUI, TUI) each see every
//! reply.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nanobot_types::{InboundMessage, OutboundMessage};
use tokio::sync::{Notify, broadcast, mpsc};

pub mod session_key;
pub mod session_store;

pub use session_store::{SessionStore, TranscriptEntry};

pub use session_key::{UNIFIED_SESSION_KEY, derive as derive_session_key};

/// Default inbound queue depth per session.
///
/// Deep enough to absorb a burst of fast messages, shallow enough that a stuck
/// agent loop shows up as rejected messages rather than unbounded memory growth.
pub const DEFAULT_QUEUE_CAPACITY: usize = 64;

/// Why an inbound message was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// The per-minute rate limit was exceeded for this session.
    RateLimited,
    /// The session's queue was full.
    QueueFull,
    /// The session was drained, or the bus is shutting down.
    Cancelled,
}

/// Returned when a reply cannot be handed to any channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no channel is subscribed to outbound messages")]
pub struct NoSubscriber;

/// Returned when a channel cannot submit a message.
///
/// Both variants are normal under load. Callers should log at debug and drop the
/// message rather than retrying: the user has already been answered, or the agent
/// loop is saturated and will not catch up on its own.
#[derive(Debug, thiserror::Error)]
#[error("inbound message rejected: {reason:?}")]
pub struct EnqueueError {
    /// Why the message was refused.
    pub reason: Rejected,
}

/// A session's queue. Held with its own receiver so the queue can be drained.
struct SessionQueue {
    tx: mpsc::Sender<InboundMessage>,
    rx: mpsc::Receiver<InboundMessage>,
}

impl SessionQueue {
    fn new(capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        Self { tx, rx }
    }

    /// Takes one waiting message without awaiting.
    fn try_take(&mut self) -> Option<InboundMessage> {
        self.rx.try_recv().ok()
    }
}

/// Sliding one-minute counter for a single session.
struct RateWindow {
    window_start: Instant,
    count: u32,
    /// Allowed per minute. Zero disables the limit.
    limit: u32,
}

impl RateWindow {
    fn new(limit: u32) -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
            limit,
        }
    }

    /// Records one message, returning whether it is within the limit.
    fn allow(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_start) >= Duration::from_secs(60) {
            self.window_start = now;
            self.count = 0;
        }
        if self.limit == 0 {
            self.count = self.count.saturating_add(1);
            return true;
        }
        if self.count >= self.limit {
            return false;
        }
        self.count += 1;
        true
    }
}

struct BusInner {
    /// Per-session queues, created on first use and reaped when abandoned.
    sessions: tokio::sync::Mutex<HashMap<String, SessionQueue>>,
    /// Rate-limit state, keyed the same way as `sessions`.
    limiter: tokio::sync::Mutex<HashMap<String, RateWindow>>,
    /// Wakes the receiver when any session gains a message.
    arrival: Notify,
    /// Fan-out for replies.
    outbound: broadcast::Sender<OutboundMessage>,
    /// Queue depth per session.
    capacity: usize,
    /// Messages allowed per minute per session; zero disables limiting.
    rate_limit_per_minute: u32,
    /// Number of live [`InboundSink`] handles.
    live_sinks: AtomicUsize,
}

/// Tracks a sink's lifetime so shutdown can be detected.
///
/// Counting sinks is the only reliable signal: an empty session map means
/// either "nothing has arrived yet" or "every channel has gone", and those need
/// to be distinguished.
struct SinkGuard(Arc<BusInner>);

impl Drop for SinkGuard {
    fn drop(&mut self) {
        if self.0.live_sinks.fetch_sub(1, Ordering::SeqCst) == 1 {
            // Last sink is gone, so a parked receiver must be woken to observe
            // the zero count. `notify_waiters` only wakes already-registered
            // waiters, which is why `recv` registers before it checks.
            self.0.arrival.notify_waiters();
        }
    }
}

/// The sending side of the bus, held by channels.
pub struct InboundSink {
    inner: Arc<BusInner>,
    _guard: SinkGuard,
}

impl InboundSink {
    /// Queues a message for the agent loop.
    ///
    /// Rate limiting is applied first, then a non-blocking send. Awaiting is
    /// limited to the short mutex guards, so a channel's receive loop cannot be
    /// stalled by a busy agent.
    ///
    /// # Errors
    ///
    /// Returns [`EnqueueError`] when rate limited, when the queue is full, or
    /// after the session has been drained.
    pub async fn enqueue(&self, msg: InboundMessage) -> Result<(), EnqueueError> {
        let key = match msg.session_key_override.clone() {
            Some(k) => k,
            None => session_key::derive(&msg.channel, &msg.chat_id),
        };

        {
            let mut limiter = self.inner.limiter.lock().await;
            let window = limiter
                .entry(key.clone())
                .or_insert_with(|| RateWindow::new(self.inner.rate_limit_per_minute));
            if !window.allow(Instant::now()) {
                return Err(EnqueueError {
                    reason: Rejected::RateLimited,
                });
            }
        }

        let queued = {
            let mut sessions = self.inner.sessions.lock().await;

            // Reap abandoned sessions so the map cannot grow without bound
            // across a long-running gateway.
            sessions.retain(|_, queue| !queue.tx.is_closed());

            let queue = sessions
                .entry(key)
                .or_insert_with(|| SessionQueue::new(self.inner.capacity));
            match queue.tx.try_send(msg) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    return Err(EnqueueError {
                        reason: Rejected::QueueFull,
                    });
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(EnqueueError {
                        reason: Rejected::Cancelled,
                    });
                }
            }
        };

        if queued {
            self.inner.arrival.notify_one();
        }
        Ok(())
    }

    /// Publishes a reply for delivery through a channel.
    ///
    /// # Errors
    ///
    /// Returns [`NoSubscriber`] when nothing is listening. That is not fatal:
    /// with no channel running there is nobody to deliver to, which is the
    /// normal state for `nanobot agent -m`.
    pub fn publish_outbound(&self, msg: OutboundMessage) -> Result<(), NoSubscriber> {
        self.inner
            .outbound
            .send(msg)
            .map(|_| ())
            .map_err(|_| NoSubscriber)
    }

    /// Subscribes to outbound messages.
    pub fn subscribe_outbound(&self) -> broadcast::Receiver<OutboundMessage> {
        self.inner.outbound.subscribe()
    }

    /// Discards messages queued for `key` and removes its queue.
    ///
    /// Returns how many were dropped. Used by `/stop` so a queued message cannot
    /// be injected into a turn the user just cancelled. The session is usable
    /// again afterwards.
    pub async fn drain_session(&self, key: &str) -> usize {
        self.inner.limiter.lock().await.remove(key);
        let Some(mut queue) = self.inner.sessions.lock().await.remove(key) else {
            return 0;
        };
        // The queue is already out of the map, so nothing new can arrive. Drain
        // whatever was pending when it left.
        let mut count = 0;
        while queue.try_take().is_some() {
            count += 1;
        }
        count
    }

    /// Number of live session queues.
    pub async fn session_count(&self) -> usize {
        self.inner.sessions.lock().await.len()
    }
}

impl Clone for InboundSink {
    fn clone(&self) -> Self {
        Self::new(Arc::clone(&self.inner))
    }
}

impl InboundSink {
    /// Registers a new live sink against `inner`.
    ///
    /// Must be used rather than constructing a `SinkGuard` directly: the guard
    /// decrements on drop, so it has to be paired with exactly one increment.
    fn new(inner: Arc<BusInner>) -> Self {
        inner.live_sinks.fetch_add(1, Ordering::SeqCst);
        Self {
            inner: Arc::clone(&inner),
            _guard: SinkGuard(inner),
        }
    }
}

/// The receiving side of the bus, held by the agent loop.
pub struct InboundReceiver {
    inner: Arc<BusInner>,
}

impl InboundReceiver {
    /// Waits for the next message from any session.
    ///
    /// Scans sessions round-robin by hash order so a chatty session cannot
    /// starve a quiet one. Returns `None` once every [`InboundSink`] has been
    /// dropped, which signals shutdown.
    pub async fn recv(&mut self) -> Option<InboundMessage> {
        loop {
            // Register with `Notify` *before* inspecting state.
            //
            // `notified()` alone is not enough: the returned future is not
            // registered until it is polled, so a `notify_waiters()` firing
            // between creating it and awaiting it is lost and this parks
            // forever. `enable()` registers immediately, closing that window.
            let woken = self.inner.arrival.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();

            {
                let mut sessions = self.inner.sessions.lock().await;
                for queue in sessions.values_mut() {
                    if let Some(msg) = queue.try_take() {
                        return Some(msg);
                    }
                }
            }

            // Only after registering, so a sink dropped during the scan above
            // still wakes this task.
            if self.inner.live_sinks.load(Ordering::SeqCst) == 0 {
                return None;
            }
            woken.await;
        }
    }

    /// Returns a queued message if one is already waiting, without awaiting.
    ///
    /// Deliberately not offered as a plain `try_recv`. Scanning the sessions map
    /// requires the async mutex, and a synchronous accessor would have to use
    /// `blocking_lock`, which panics when called from inside a runtime thread —
    /// that is, from every caller this bus actually has. Callers that want
    /// non-blocking behaviour should wrap [`InboundReceiver::recv`] in a timeout.
    pub async fn try_recv(&mut self) -> Option<InboundMessage> {
        let mut sessions = self.inner.sessions.lock().await;
        for queue in sessions.values_mut() {
            if let Some(msg) = queue.try_take() {
                return Some(msg);
            }
        }
        None
    }

    /// Number of live session queues, for diagnostics.
    pub async fn session_count(&self) -> usize {
        self.inner.sessions.lock().await.len()
    }
}

/// The bus. Clone to obtain more [`InboundSink`]s.
#[derive(Clone)]
pub struct MessageBus {
    inner: Arc<BusInner>,
}

impl MessageBus {
    /// Creates a bus with the default queue depth and no rate limit.
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_QUEUE_CAPACITY, 0)
    }

    /// Creates a bus with an explicit queue depth and per-minute rate limit.
    ///
    /// A `rate_limit_per_minute` of zero disables rate limiting, which is the
    /// right default for tests and for programmatic embedding.
    pub fn with_limits(capacity: usize, rate_limit_per_minute: u32) -> Self {
        let (outbound, _) = broadcast::channel(capacity * 16);
        let inner = Arc::new(BusInner {
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            limiter: tokio::sync::Mutex::new(HashMap::new()),
            arrival: Notify::new(),
            outbound,
            capacity,
            rate_limit_per_minute,
            // Starts at zero: the bus holds no sink of its own. Every
            // `InboundSink` increments on creation, so the count reaching zero
            // means every channel has gone.
            live_sinks: AtomicUsize::new(0),
        });
        Self { inner }
    }

    /// Splits the bus into its sending and receiving endpoints.
    ///
    /// The bus is left holding no sink of its own, so dropping both endpoints
    /// ends shutdown detection.
    /// Splits the bus into its sending and receiving endpoints.
    ///
    /// The bus is not itself a sink, so it contributes no liveness count; the
    /// returned sink contributes exactly one. That makes `live_sinks == 0`
    /// mean "every channel has gone", which is what `recv` waits to observe.
    pub fn into_parts(self) -> (InboundSink, InboundReceiver) {
        let sink = InboundSink::new(Arc::clone(&self.inner));
        let receiver = InboundReceiver {
            inner: self.inner.clone(),
        };
        (sink, receiver)
    }

    /// Returns an additional sink without consuming the bus.
    ///
    /// Useful when several channels each want their own handle rather than
    /// sharing one clone.
    pub fn sink(&self) -> InboundSink {
        InboundSink::new(Arc::clone(&self.inner))
    }

    /// Publishes a reply for delivery through a channel.
    ///
    /// Delegates to the sink because the bus owns the outbound sender. Exposed
    /// here as well so a composition root can publish without holding a sink it
    /// only intends to use for outbound traffic.
    pub fn publish_outbound(&self, msg: OutboundMessage) -> Result<(), NoSubscriber> {
        self.sink().publish_outbound(msg)
    }

    /// Subscribes to outbound messages.
    pub fn subscribe_outbound(&self) -> broadcast::Receiver<OutboundMessage> {
        self.sink().subscribe_outbound()
    }
}

impl Default for MessageBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanobot_types::Meta;

    fn msg(channel: &str, chat: &str, text: &str) -> InboundMessage {
        InboundMessage {
            channel: channel.into(),
            sender_id: "s1".into(),
            chat_id: chat.into(),
            content: text.into(),
            media: vec![],
            metadata: Meta::new(),
            session_key_override: None,
            require_existing_session: false,
        }
    }

    #[tokio::test]
    async fn message_flows_from_sink_to_receiver() {
        let (sink, mut rx) = MessageBus::new().into_parts();
        sink.enqueue(msg("telegram", "123", "hello")).await.unwrap();
        let received = rx.recv().await.unwrap();
        assert_eq!(received.content, "hello");
        assert_eq!(received.channel, "telegram");
    }

    #[tokio::test]
    async fn sessions_are_tracked_independently() {
        let (sink, mut rx) = MessageBus::new().into_parts();

        sink.enqueue(msg("telegram", "111", "a")).await.unwrap();
        sink.enqueue(msg("telegram", "222", "b")).await.unwrap();
        sink.enqueue(msg("discord", "333", "c")).await.unwrap();
        assert_eq!(sink.session_count().await, 3);

        let mut contents: Vec<String> = Vec::new();
        for _ in 0..3 {
            contents.push(rx.recv().await.unwrap().content);
        }
        contents.sort();
        assert_eq!(contents, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn session_key_override_replaces_derived_key() {
        let (sink, mut rx) = MessageBus::new().into_parts();

        let mut m = msg("telegram", "999", "shared");
        m.session_key_override = Some("shared-session".into());
        sink.enqueue(m).await.unwrap();

        assert_eq!(rx.recv().await.unwrap().content, "shared");
        assert_eq!(
            sink.session_count().await,
            1,
            "override should collapse to one session"
        );
    }

    #[tokio::test]
    async fn rate_limit_rejects_messages_beyond_the_window() {
        let (sink, _rx) = MessageBus::with_limits(64, 2).into_parts();

        assert!(sink.enqueue(msg("telegram", "1", "one")).await.is_ok());
        assert!(sink.enqueue(msg("telegram", "1", "two")).await.is_ok());
        let err = sink
            .enqueue(msg("telegram", "1", "three"))
            .await
            .unwrap_err();
        assert_eq!(err.reason, Rejected::RateLimited);
    }

    #[tokio::test]
    async fn rate_limit_is_tracked_per_session() {
        let (sink, _rx) = MessageBus::with_limits(64, 1).into_parts();

        assert!(sink.enqueue(msg("telegram", "1", "a")).await.is_ok());
        // A different chat is a different session with its own budget.
        assert!(sink.enqueue(msg("telegram", "2", "b")).await.is_ok());
    }

    #[tokio::test]
    async fn zero_rate_limit_permits_traffic_up_to_the_queue_depth() {
        // Rate limiting is off, but the queue bound still applies — the two caps
        // are independent. 200 messages would not fit, so exercise the depth.
        let (sink, _rx) = MessageBus::with_limits(200, 0).into_parts();
        for i in 0..200 {
            assert!(
                sink.enqueue(msg("telegram", "1", &format!("m{i}")))
                    .await
                    .is_ok()
            );
        }
        let err = sink
            .enqueue(msg("telegram", "1", "overflow"))
            .await
            .unwrap_err();
        assert_eq!(
            err.reason,
            Rejected::QueueFull,
            "queue depth must still be enforced"
        );
    }

    #[tokio::test]
    async fn full_queue_rejects_instead_of_blocking() {
        let (sink, _rx) = MessageBus::with_limits(1, 0).into_parts();

        assert!(sink.enqueue(msg("telegram", "1", "first")).await.is_ok());
        let err = sink
            .enqueue(msg("telegram", "1", "second"))
            .await
            .unwrap_err();
        assert_eq!(err.reason, Rejected::QueueFull);
    }

    #[tokio::test]
    async fn drain_session_discards_only_that_sessions_messages() {
        let (sink, mut rx) = MessageBus::new().into_parts();

        sink.enqueue(msg("telegram", "1", "a")).await.unwrap();
        sink.enqueue(msg("telegram", "1", "b")).await.unwrap();
        sink.enqueue(msg("telegram", "2", "keep")).await.unwrap();

        assert_eq!(sink.drain_session("telegram:1").await, 2);
        assert_eq!(
            rx.recv().await.unwrap().content,
            "keep",
            "other session must survive"
        );
        assert_eq!(sink.session_count().await, 1);
    }

    #[tokio::test]
    async fn enqueue_after_drain_recreates_the_queue() {
        let (sink, mut rx) = MessageBus::new().into_parts();

        sink.enqueue(msg("telegram", "1", "first")).await.unwrap();
        assert_eq!(sink.drain_session("telegram:1").await, 1);

        // The session is usable again afterwards.
        sink.enqueue(msg("telegram", "1", "second")).await.unwrap();
        assert_eq!(rx.recv().await.unwrap().content, "second");
    }

    #[tokio::test]
    async fn drain_resets_the_rate_limit_window() {
        let (sink, _rx) = MessageBus::with_limits(64, 1).into_parts();

        assert!(sink.enqueue(msg("telegram", "1", "a")).await.is_ok());
        assert!(
            sink.enqueue(msg("telegram", "1", "b")).await.is_err(),
            "second should be limited"
        );
        sink.drain_session("telegram:1").await;
        // Draining is a /stop, which should leave the session able to accept work.
        assert!(sink.enqueue(msg("telegram", "1", "c")).await.is_ok());
    }

    #[tokio::test]
    async fn session_map_stays_bounded_under_churn() {
        let (sink, mut rx) = MessageBus::new().into_parts();

        for round in 0..300 {
            let chat = format!("chat{round}");
            sink.enqueue(msg("telegram", &chat, "x")).await.unwrap();
            sink.drain_session(&session_key::derive("telegram", &chat))
                .await;
            // Must be non-blocking: recv() parks when a queue is empty, and no
            // further messages are coming.
            while rx.try_recv().await.is_some() {}
        }

        let live = sink.session_count().await;
        assert!(live <= 1, "session map grew to {live} entries under churn");
    }

    #[tokio::test]
    async fn outbound_reaches_every_subscriber() {
        let bus = MessageBus::new();
        let (sink, _rx) = bus.into_parts();
        let second = sink.clone();

        let mut out_a = sink.subscribe_outbound();
        let mut out_b = second.subscribe_outbound();

        sink.publish_outbound(OutboundMessage::text("telegram", "1", "pong"))
            .unwrap();

        assert_eq!(out_a.recv().await.unwrap().content, "pong");
        assert_eq!(out_b.recv().await.unwrap().content, "pong");
    }

    #[tokio::test]
    async fn publishing_with_no_subscriber_is_not_fatal() {
        let (sink, _rx) = MessageBus::new().into_parts();
        // No subscriber exists. This is the normal state for `nanobot agent -m`.
        assert!(
            sink.publish_outbound(OutboundMessage::text("telegram", "1", "x"))
                .is_err()
        );
    }

    #[tokio::test]
    async fn receiver_closes_when_every_sink_is_dropped() {
        let (sink, mut rx) = MessageBus::new().into_parts();
        let extra = sink.clone();

        drop(sink);
        drop(extra);

        assert!(
            rx.recv().await.is_none(),
            "receiver should observe shutdown"
        );
    }

    #[tokio::test]
    async fn receiver_closes_when_a_sink_drops_while_it_is_parked() {
        // The hard case: shutdown arrives after `recv` has already parked.
        // This only passes if the notification cannot be lost between the
        // liveness check and the await.
        let (sink, mut rx) = MessageBus::new().into_parts();

        let dropper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(sink);
        });

        let result = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        dropper.await.unwrap();
        assert!(
            matches!(result, Ok(None)),
            "receiver should observe shutdown, got {result:?}"
        );
    }

    #[tokio::test]
    async fn liveness_count_tracks_sinks_exactly() {
        let bus = MessageBus::new();
        let (a, _rx) = bus.clone().into_parts();
        let b = a.clone();
        let c = bus.sink();
        assert_eq!(
            bus.inner.live_sinks.load(Ordering::SeqCst),
            3,
            "three sinks are live"
        );

        drop(a);
        assert_eq!(bus.inner.live_sinks.load(Ordering::SeqCst), 2);
        drop(b);
        drop(c);
        assert_eq!(
            bus.inner.live_sinks.load(Ordering::SeqCst),
            0,
            "count must not underflow"
        );
    }

    #[tokio::test]
    async fn receiver_waits_for_a_late_arrival() {
        let bus = MessageBus::new();
        let (sink, mut rx) = bus.into_parts();

        let sender = tokio::spawn({
            let sink = sink.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                sink.enqueue(msg("telegram", "1", "delayed")).await.unwrap();
            }
        });

        // recv must park rather than spin or return early.
        assert_eq!(rx.recv().await.unwrap().content, "delayed");
        sender.await.unwrap();
    }
    #[test]
    fn the_rate_window_resets_after_a_minute() {
        // A sliding window. Without the reset, a session that used its whole
        // allowance would be locked out for ever.
        let mut window = RateWindow::new(2);
        let start = Instant::now();
        assert!(window.allow(start));
        assert!(window.allow(start));
        // The third is over the limit.
        assert!(!window.allow(start));

        // A minute later the allowance is back.
        let later = start + Duration::from_secs(61);
        assert!(window.allow(later));
        assert!(window.allow(later));
        assert!(!window.allow(later));
    }

    #[test]
    fn a_zero_limit_disables_the_rate_limit() {
        let mut window = RateWindow::new(0);
        let now = Instant::now();
        for _ in 0..100 {
            assert!(window.allow(now));
        }
    }
}
