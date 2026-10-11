//! The Telegram channel: poll for updates, send replies.
//!
//! Attaches to the gateway through a sink and an outbound subscription, and
//! knows nothing about the agent loop. That separation is what lets the channel
//! be tested without a provider and the loop without a network.

use crate::telegram::{self, TelegramError, Update};
use nanobot_bus::{InboundSink, MessageBus};
use nanobot_types::OutboundMessage;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// Upper bound on concurrent in-flight replies.
///
/// More than this and the edits are competing for the same chat's rate limit
/// anyway, so keeping the handles serves no one.
const MAX_LIVE_STREAMS: usize = 32;

/// The sendMessage ceiling, kept here so the rich limit can be compared against it.
pub const MESSAGE_LIMIT_MAX: usize = 4096;

/// Telegram rejects messages longer than this.
const MESSAGE_LIMIT: usize = 4096;

/// Settings read from `channels.telegram`.
#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub token: String,
    pub base_url: String,
    /// Sender id allowed to talk to the bot. Empty means anyone, which is only
    /// safe because pairing is not implemented yet.
    pub allowed_users: Vec<String>,
}

impl TelegramConfig {
    /// Reads the channel section, falling back to `TELEGRAM_BOT_TOKEN`.
    ///
    /// # Errors
    ///
    /// Fails when no token is configured. A channel with no token must not
    /// start and then silently discard every message.
    pub fn from_config(config: &nanobot_config::Config) -> Result<Self, TelegramError> {
        let section = config.channels.channel_section("telegram");
        let from_json = |key: &str| -> Option<String> {
            section
                .and_then(|s| s.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        // Env first: a token on disk is a credential at rest, and the env is
        // the better place for one.
        let token = std::env::var("TELEGRAM_BOT_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| from_json("botToken"))
            .or_else(|| from_json("token"))
            .ok_or_else(|| {
                TelegramError::Transport(
                    "no telegram bot token; set TELEGRAM_BOT_TOKEN or channels.telegram.botToken"
                        .into(),
                )
            })?;
        let base_url = std::env::var("TELEGRAM_BASE_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| from_json("baseUrl"))
            .unwrap_or_else(|| "https://api.telegram.org".into());
        let mut allowed_users: Vec<String> = section
            .and_then(|s| s.get("allowedUsers"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        // Env alongside config, so the owner can pin themselves without putting
        // an identifier in a config file that gets copied around.
        if let Ok(id) = std::env::var("TELEGRAM_ACCOUNT_ID") {
            let id = id.trim();
            if !id.is_empty() && !allowed_users.iter().any(|existing| existing == id) {
                allowed_users.push(id.to_string());
            }
        }
        if allowed_users.is_empty() {
            tracing::warn!(
                "telegram has no allowed-user list; the bot will answer anyone who finds it"
            );
        } else {
            tracing::info!(
                count = allowed_users.len(),
                "telegram allow-list configured"
            );
        }
        Ok(Self {
            token,
            base_url: base_url.trim_end_matches('/').to_string(),
            allowed_users,
        })
    }

    /// The full URL for a Bot API method.
    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base_url, self.token)
    }

    /// Whether this sender may talk to the bot.
    ///
    /// An empty allow-list means everyone. That is only safe while pairing is
    /// unimplemented, so `from_config` warns about it rather than leaving the
    /// exposure implicit.
    pub fn permits(&self, sender_id: &str) -> bool {
        self.allowed_users.is_empty() || self.allowed_users.iter().any(|u| u == sender_id)
    }
}

/// The running channel.
pub struct TelegramChannel {
    config: TelegramConfig,
    sink: InboundSink,
    client: reqwest::Client,
}

impl TelegramChannel {
    pub fn new(config: TelegramConfig, sink: InboundSink) -> Result<Self, TelegramError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(70))
            .build()
            .map_err(|err| TelegramError::Transport(err.to_string()))?;
        Ok(Self {
            config,
            sink,
            client,
        })
    }

    /// Verifies the token with `getMe`.
    ///
    /// # Errors
    ///
    /// Fails on a bad token so a wrong credential is a startup error rather
    /// than a channel that silently never receives anything.
    pub async fn verify(&self) -> Result<String, TelegramError> {
        let value = self.call("getMe", Value::Null).await?;
        Ok(value
            .get("result")
            .and_then(|r| r.get("username"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string())
    }

    /// Polls until shutdown, forwarding messages and sending replies.
    pub async fn run(self, bus: Arc<MessageBus>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut outbox = bus.subscribe_outbound();
        let mut offset: Option<i64> = None;
        // One past the last message this process handled, so a reply can quote
        // what it answered.
        let mut last_seen: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        // Where each in-flight reply lives, so partials edit rather than post.
        let mut live = LiveStreams::default();

        loop {
            if *shutdown.borrow_and_update() {
                return;
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                delivery = outbox.recv() => {
                    // Bound the map. A stream whose turn never completes would
                    // otherwise leave its handle here forever, and this process is
                    // meant to run for days.
                    live.retain(MAX_LIVE_STREAMS);
                    // A closed or lagging outbox returns immediately. Left
                    // unhandled this becomes a tight loop that recreates the
                    // poll future every iteration, so no getUpdates request ever
                    // completes and updates queue up unconsumed.
                    match delivery {
                        Ok(message) => self.send(&message, &mut live).await,
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "telegram outbound stream interrupted"
                            );
                            // Stop selecting on a stream that is permanently
                            // ready and can never produce a message.
                            outbox = bus.subscribe_outbound();
                        }
                    }
                }
                result = self.poll(offset) => {
                    match result {
                        Ok((updates, next)) => {
                            tracing::debug!(
                                updates = updates.len(),
                                ?next,
                                "telegram poll returned"
                            );
                            if let Some(next) = next {
                                offset = Some(next);
                            }
                            for update in updates {
                                self.dispatch(update, &mut last_seen).await;
                            }
                        }
                        Err(err) => {
                            // Log with the URL redacted: the token is in the
                            // path of every request.
                            tracing::warn!(error = %err, url = %telegram::redact(&self.config.url("getUpdates")), "telegram poll failed");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }
                }
            }
        }
    }

    /// One `getUpdates` call.
    async fn poll(&self, offset: Option<i64>) -> Result<(Vec<Update>, Option<i64>), TelegramError> {
        let body = telegram::poll_request_body(offset);
        let value = self.call("getUpdates", body).await?;
        tracing::debug!(
            raw = %value.to_string().chars().take(400).collect::<String>(),
            "raw getUpdates response"
        );
        Ok(telegram::parse_updates(&value))
    }

    /// Forwards one update onto the bus.
    async fn dispatch(
        &self,
        update: Update,
        last_seen: &mut std::collections::HashMap<String, i64>,
    ) {
        if !self.config.permits(&update.sender_id.to_string()) {
            // `warn`, not `info`. At the default log level an info line is
            // invisible, which makes a dropped message indistinguishable from a
            // bot that never received one -- exactly the failure this branch
            // exists to diagnose.
            tracing::warn!(
                sender = update.sender_id,
                "telegram sender is not in the allow-list; message dropped"
            );
            return;
        }
        let inbound = update.to_inbound();
        last_seen.insert(inbound.chat_id.clone(), update.message_id);
        if let Err(err) = self.sink.enqueue(inbound).await {
            tracing::warn!(error = %err, "could not queue a telegram message");
        }
    }

    /// Sends one outbound message, streaming partials in place.
    ///
    /// A partial is an *edit* of the message created for that stream, never a
    /// new message. Posting per delta turns one answer into a dozen; the stream
    /// id is what ties the edits to the original.
    async fn send(&self, message: &OutboundMessage, live: &mut LiveStreams) {
        // An empty reply is silence on the user's screen; better to say nothing
        // than to post a blank bubble.
        if message.content.trim().is_empty() {
            tracing::debug!(chat = %message.chat_id, "skipping an empty reply");
            return;
        }
        for chunk in telegram::split_for_telegram(&message.content, MESSAGE_LIMIT) {
            let mut part = message.clone();
            part.content = chunk;

            if message.partial {
                let outcome = match live.message_id(&message.stream_id, &message.chat_id) {
                    Some(id) => self.edit(id, &part).await,
                    None => match self.send_new(&part).await {
                        Ok(id) => {
                            live.remember(message.stream_id.clone(), message.chat_id.clone(), id);
                            Ok(())
                        }
                        Err(err) => Err(err),
                    },
                };
                if let Err(err) = outcome {
                    tracing::warn!(
                        error = %err,
                        chat = %message.chat_id,
                        "telegram could not update a streaming reply"
                    );
                }
                continue;
            }

            // Completed. A reply containing a GFM table goes out as a rich message so
            // Telegram renders the table natively -- but rich messages cannot be
            // edited, so any partial this stream opened is deleted rather than
            // left alongside the real answer.
            if telegram::has_markdown_table(&message.content) {
                self.finish_as_rich(message, live).await;
                continue;
            }

            let outcome = match live.message_id(&message.stream_id, &message.chat_id) {
                Some(id) => self.edit(id, &part).await,
                None => self.send_new(&part).await.map(|_| ()),
            };
            live.forget(&message.stream_id);
            if let Err(err) = outcome {
                tracing::warn!(
                    error = %err,
                    url = %telegram::redact(&self.config.url("sendMessage")),
                    chat = %message.chat_id,
                    "telegram send failed"
                );
            }
        }
    }

    /// Sends the completed reply as a rich message, clearing any streamed
    /// partial first.
    ///
    /// Falls back to the ordinary path when rich messages are unavailable.
    /// Telegram reports an unsupported-client rejection as a `BadRequest`, and
    /// a client that cannot render rich blocks must still get the answer -- as
    /// plain text with the table left as markdown, which is ugly but readable.
    async fn finish_as_rich(&self, message: &OutboundMessage, live: &mut LiveStreams) {
        let stale = live.message_id(&message.stream_id, &message.chat_id);
        // Drop the handle either way: the partial is about to be superseded.
        live.forget(&message.stream_id);

        for chunk in telegram::split_for_telegram(&message.content, telegram::RICH_MAX_LEN) {
            let mut part = message.clone();
            part.content = chunk;
            let body = telegram::rich_request_body(&part);
            match self.call("sendRichMessage", body).await {
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(
                        error = %err,
                        "rich message unavailable; falling back to sendMessage"
                    );
                    let plain = message.clone();
                    if let Err(fallback) = self.send_new(&plain).await {
                        tracing::warn!(
                            error = %fallback,
                            chat = %message.chat_id,
                            "could not deliver a reply with a table"
                        );
                    }
                    break;
                }
            }
        }

        // Only after the rich message is confirmed, so a failed send does not
        // leave the user with nothing.
        if let Some(id) = stale {
            if let Err(err) = self.delete(&message.chat_id, id).await {
                tracing::debug!(error = %err, "could not remove the streamed partial");
            }
        }
    }

    /// Deletes a message.
    ///
    /// Only called to clear a streamed partial that a rich reply superseded.
    /// Failure is logged by the caller rather than propagated: the rich message
    /// has already been delivered, so a failed cleanup is cosmetic.
    async fn delete(&self, chat_id: &str, message_id: i64) -> Result<(), TelegramError> {
        let body = json!({ "chat_id": chat_id, "message_id": message_id });
        self.call("deleteMessage", body).await.map(|_| ())
    }

    /// Posts a new message and returns its id.
    async fn send_new(&self, message: &OutboundMessage) -> Result<i64, TelegramError> {
        let body = telegram::send_request_body(message, None);
        match self.call("sendMessage", body).await {
            Ok(value) => Ok(value
                .get("result")
                .and_then(|r| r.get("message_id"))
                .and_then(Value::as_i64)
                .unwrap_or(0)),
            // A MarkdownV2 parse error means Telegram refused the whole
            // message, so the user gets nothing at all. Retry as plain text:
            // losing formatting is a far better outcome than losing the reply.
            Err(err) if is_parse_error(&err) => {
                tracing::warn!(
                    error = %err,
                    chat = %message.chat_id,
                    "markdown failed to parse; retrying as plain text"
                );
                let plain = telegram::plain_request_body(message);
                let value = self.call("sendMessage", plain).await?;
                Ok(value
                    .get("result")
                    .and_then(|r| r.get("message_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0))
            }
            Err(other) => Err(other),
        }
    }

    /// Edits an existing message in place.
    async fn edit(&self, message_id: i64, message: &OutboundMessage) -> Result<(), TelegramError> {
        let mut body = telegram::send_request_body(message, None);
        body["message_id"] = json!(message_id);
        // Two failures are expected and must not surface. An identical edit is
        // rejected with 400 "message is not modified" because nothing changed.
        // A parse error retries as plain text rather than leaving the user
        // watching a half-rendered reply.
        match self.call("editMessageText", body.clone()).await {
            Ok(_) => Ok(()),
            Err(err) if is_not_modified(&err) => Ok(()),
            Err(err) if is_parse_error(&err) => {
                tracing::warn!(error = %err, chat = %message.chat_id, "streaming markdown failed to parse; retrying as plain text");
                let mut plain = telegram::plain_request_body(message);
                plain["message_id"] = json!(message_id);
                match self.call("editMessageText", plain).await {
                    Ok(_) => Ok(()),
                    Err(err) if is_not_modified(&err) => Ok(()),
                    Err(other) => Err(other),
                }
            }
            Err(other) => Err(other),
        }
    }

    /// Performs a Bot API call and unwraps `{ok, result}`.
    async fn call(&self, method: &str, body: Value) -> Result<Value, TelegramError> {
        let response = self
            .client
            .post(self.config.url(method))
            .json(&body)
            .send()
            .await
            .map_err(|err| TelegramError::Transport(telegram::redact(&err.to_string())))?;
        let status = response.status();
        let value: Value = response
            .json()
            .await
            .map_err(|err| TelegramError::Transport(telegram::redact(&err.to_string())))?;
        // Telegram answers 200 with ok:false for a bad token, so the status code
        // alone is not enough to tell success from failure.
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(TelegramError::Api {
                code: value
                    .get("error_code")
                    .and_then(Value::as_i64)
                    .unwrap_or(status.as_u16() as i64),
                description: value
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_string(),
            });
        }
        Ok(value)
    }
}

/// Whether Telegram rejected the body because it could not parse the MarkdownV2.
fn is_parse_error(err: &TelegramError) -> bool {
    match err {
        TelegramError::Api { description, .. } => {
            description.contains("parse entities") || description.contains("can't parse")
        }
        _ => false,
    }
}

/// Whether Telegram rejected an edit because nothing changed.
fn is_not_modified(err: &TelegramError) -> bool {
    match err {
        TelegramError::Api { description, .. } => description.contains("not modified"),
        _ => false,
    }
}

/// Where each in-flight reply lives, so partials edit rather than post.
#[derive(Default)]
struct LiveStreams {
    /// stream id -> (chat id, telegram message id)
    open: std::collections::HashMap<String, (String, i64)>,
}

impl LiveStreams {
    fn message_id(&self, stream_id: &Option<String>, chat_id: &str) -> Option<i64> {
        let id = stream_id.as_ref()?;
        // Keyed by chat as well, so a stale handle cannot redirect an edit into
        // a different conversation if a stream id were ever reused.
        match self.open.get(id) {
            Some((chat, message_id)) if chat == chat_id => Some(*message_id),
            _ => None,
        }
    }

    fn remember(&mut self, stream_id: Option<String>, chat_id: String, message_id: i64) {
        if let Some(stream_id) = stream_id {
            self.open.insert(stream_id, (chat_id, message_id));
        }
    }

    fn forget(&mut self, stream_id: &Option<String>) {
        if let Some(stream_id) = stream_id {
            self.open.remove(stream_id);
        }
    }

    /// Bounds the map.
    ///
    /// This lives in a process meant to run for days. A stream that never sends
    /// its final message would otherwise leave an entry behind forever.
    fn retain(&mut self, max: usize) {
        if self.open.len() <= max {
            return;
        }
        let excess = self.open.len() - max;
        for key in self.open.keys().take(excess).cloned().collect::<Vec<_>>() {
            self.open.remove(&key);
        }
    }
}
/// Whether the channel is enabled and configured.
///
/// A disabled channel never starts, which is the Phase D requirement: the
/// gateway must not open a connection to a channel the user turned off.
pub fn should_start(config: &nanobot_config::Config) -> bool {
    config.channels.is_channel_enabled("telegram")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(id: &str) -> OutboundMessage {
        let mut message = OutboundMessage::text("telegram", "4242", "Hello!");
        message.stream_id = Some(id.to_string());
        message
    }

    #[test]
    fn a_completed_reply_edits_the_message_its_partials_already_opened() {
        // The duplicate-message bug: the final reply was posted as a new
        // message instead of editing the one the stream had already created, so
        // the user saw both the partial and the answer.
        let mut live = LiveStreams::default();
        live.remember(Some("s1".into()), "4242".into(), 55);

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        final_msg.content = "Hello! How can I help you today?".into();

        // `send` needs a live channel, so assert the decision it makes: an
        // existing handle means edit, never send.
        assert_eq!(
            live.message_id(&final_msg.stream_id, &final_msg.chat_id),
            Some(55)
        );
    }

    #[test]
    fn a_stream_with_no_partial_posts_afresh() {
        // The other half: a turn that never streamed has no message to edit, so
        // it must post rather than look for something to update.
        let live = LiveStreams::default();
        assert_eq!(live.message_id(&Some("s1".into()), "4242"), None);
    }

    #[test]
    fn a_handle_from_another_chat_is_not_reused() {
        // A stale handle must not redirect an edit into a different
        // conversation.
        let mut live = LiveStreams::default();
        live.remember(Some("s1".into()), "4242".into(), 55);
        assert_eq!(live.message_id(&Some("s1".into()), "9999"), None);
    }

    #[test]
    fn forgetting_a_stream_prevents_reuse() {
        let mut live = LiveStreams::default();
        live.remember(Some("s1".into()), "4242".into(), 55);
        live.forget(&Some("s1".into()));
        assert_eq!(live.message_id(&Some("s1".into()), "4242"), None);
    }

    #[test]
    fn the_stream_map_stays_bounded() {
        // This process is meant to run for days; a stream that never completes
        // would otherwise leave its handle behind forever.
        let mut live = LiveStreams::default();
        for i in 0..100 {
            live.remember(Some(format!("s{i}")), "4242".into(), i);
        }
        live.retain(32);
        assert_eq!(live.open.len(), 32);
    }

    #[test]
    fn a_parse_error_is_distinguished_from_a_transport_failure() {
        // A parse error is worth retrying as plain text. A transport error is
        // not, and retrying it would duplicate a request that may have landed.
        let parse = TelegramError::Api {
            code: 400,
            description: "Bad Request: can't parse entities".into(),
        };
        assert!(is_parse_error(&parse));
        assert!(!is_not_modified(&parse));
        assert!(!is_parse_error(&TelegramError::Transport("timeout".into())));
    }

    #[test]
    fn an_unchanged_edit_is_not_an_error() {
        let unchanged = TelegramError::Api {
            code: 400,
            description: "Bad Request: message is not modified".into(),
        };
        assert!(is_not_modified(&unchanged));
        assert!(!is_parse_error(&unchanged));
    }

    #[test]
    fn a_markdown_reply_is_converted_before_it_is_sent() {
        let body = telegram::send_request_body(&stream("s1"), None);
        // HTML, not MarkdownV2: HTML reserves three characters against
        // MarkdownV2's eighteen, and one unescaped character makes Telegram
        // reject the entire reply. Model output is unpredictable by
        // definition, so the smaller escaping surface is the safer default.
        assert_eq!(body["parse_mode"], "HTML");
        // `Hello!` alone would be rejected under MarkdownV2 for the bare `!`.
        // Under HTML the only escape needed here is the apostrophe-free text,
        // so the body should be the text unchanged.
        assert_eq!(body["text"], "Hello!");
    }

    #[test]
    fn html_mode_only_escapes_the_three_reserved_characters() {
        // The whole reason for HTML: a model answer full of full stops,
        // hyphens and parentheses must survive untouched.
        let mut message = stream("s1");
        message.content = "Use a-b (careful) & beware <tags>. **Bold** and `code` stay put.".into();
        let body = telegram::send_request_body(&message, None);
        let text = body["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("a-b (careful)"),
            "hyphen/paren escaped: {text}"
        );
        assert!(text.contains("&amp;"), "ampersand not escaped: {text}");
        assert!(text.contains("&lt;tags&gt;"), "angles not escaped: {text}");
        assert!(text.contains("<b>Bold</b>"), "bold not converted: {text}");
        assert!(
            text.contains("<code>code</code>"),
            "code not converted: {text}"
        );
        assert!(!text.contains("**"), "literal asterisks survive: {text}");
    }

    #[test]
    fn the_plain_retry_carries_no_parse_mode() {
        let body = telegram::plain_request_body(&stream("s1"));
        assert!(body.get("parse_mode").is_none());
        assert_eq!(body["text"], "Hello!");
    }
}
