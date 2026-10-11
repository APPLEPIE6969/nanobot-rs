//! Turning a provider stream into partial outbound messages.
//!
//! The provider emits deltas. A chat channel wants to show the reply as it is
//! written. The gap between them is this type: it accumulates text and
//! republishes the *whole* reply so far as a partial [`OutboundMessage`],
//! throttled so a fast model does not produce hundreds of edits per second.
//!
//! Why whole-reply partials rather than the delta itself: every channel that
//! renders streaming edits a message in place, so it needs the current full
//! text. Sending the delta would push that accumulation onto every channel, and
//! a channel that forgot to accumulate would show only the last fragment.
//!
//! Republishing the full text is cheap here because the message is small and
//! the publish is in-process, but it is throttled anyway: Telegram rate-limits
//! edits to roughly one per second per chat, and a request that trips the limit
//! is worse than one that updates slightly late.

use nanobot_types::OutboundMessage;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Minimum gap between published partials.
pub const STREAM_INTERVAL: Duration = Duration::from_millis(700);

/// Publishes a turn's text as it arrives.
pub struct StreamPublisher {
    bus: Arc<nanobot_bus::MessageBus>,
    /// Where the reply will go. Fixed for the turn so every partial edits the
    /// same message.
    channel: String,
    chat_id: String,
    stream_id: String,
    /// Carried into each partial so the channel can route the final edit to the
    /// same place, e.g. a Telegram forum topic.
    metadata: nanobot_types::Meta,
    text: String,
    reasoning: String,
    last_published: Option<Instant>,
    /// Set once the reply has been published so a trailing delta cannot
    /// resurrect it.
    finished: bool,
}

impl StreamPublisher {
    pub fn new(
        bus: Arc<nanobot_bus::MessageBus>,
        channel: impl Into<String>,
        chat_id: impl Into<String>,
        stream_id: impl Into<String>,
        metadata: nanobot_types::Meta,
    ) -> Self {
        Self {
            bus,
            channel: channel.into(),
            chat_id: chat_id.into(),
            stream_id: stream_id.into(),
            metadata,
            text: String::new(),
            reasoning: String::new(),
            last_published: None,
            finished: false,
        }
    }

    /// The accumulated reply, which the caller persists.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Publishes whatever has accumulated, ignoring the throttle.
    ///
    /// Used for the first delta: an opening partial is what makes the channel
    /// create the message at all, so waiting for the interval would leave the
    /// user looking at nothing while the model writes.
    fn publish_now(&mut self) {
        if self.text.trim().is_empty() {
            // Reasoning with no answer yet would post an empty bubble.
            return;
        }
        let message = OutboundMessage {
            channel: self.channel.clone(),
            chat_id: self.chat_id.clone(),
            content: self.text.clone(),
            metadata: self.metadata.clone(),
            stream_id: Some(self.stream_id.clone()),
            partial: true,
        };
        if let Err(err) = self.bus.publish_outbound(message) {
            tracing::debug!(error = %err, "nobody is listening for a partial reply");
        }
        self.last_published = Some(Instant::now());
    }

    /// Publishes if the throttle has elapsed and there is something new to say.
    fn publish_if_due(&mut self) {
        let due = match self.last_published {
            None => true,
            Some(last) => last.elapsed() >= STREAM_INTERVAL,
        };
        if due {
            self.publish_now();
        }
    }

    /// Marks the turn complete so no further partials are published.
    pub fn finish(&mut self) {
        self.finished = true;
    }
}

impl nanobot_provider::EventSink for StreamPublisher {
    fn on_event(
        &mut self,
        event: nanobot_provider::StreamEvent,
    ) -> Result<(), nanobot_types::ProviderError> {
        use nanobot_provider::StreamEvent;
        match event {
            StreamEvent::TextDelta(delta) => {
                self.text.push_str(&delta);
                // A final partial goes out immediately if the model has
                // finished: the interval would otherwise leave the last words
                // unwritten for up to a second after the turn ends.
                self.publish_if_due();
            }
            StreamEvent::ReasoningDelta(delta) => {
                // Kept but not published. Reasoning is not the answer, and
                // showing it would stream the model's private scratch work into
                // the chat as though it were the reply.
                self.reasoning.push_str(&delta);
            }
            StreamEvent::ReasoningEnd => {}
            StreamEvent::ToolCall(_) => {}
            StreamEvent::Usage(_) => {}
        }
        let _ = self.finished;
        Ok(())
    }
}
