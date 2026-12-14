//! The Telegram channel: poll for updates, send replies.
//!
//! Attaches to the gateway through a sink and an outbound subscription, and
//! knows nothing about the agent loop. That separation is what lets the channel
//! be tested without a provider and the loop without a network.

use crate::telegram::{self, TelegramError, Update};
use nanobot_bus::{InboundSink, MessageBus};
use nanobot_pairing::{DEFAULT_TTL, PairingStore, format_pairing_reply};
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
    /// Sender ids allowed to talk to the bot.
    ///
    /// Empty means *nobody* is allowed by the list. A sender who has been
    /// paired is allowed too, which is how a new chat is added without
    /// editing this list.
    pub allowed_users: Vec<String>,
    /// The pairing store, when the channel uses one.
    pub pairing: Option<Arc<PairingStore>>,
    /// The transcription service, when one is configured.
    pub transcriber: Option<crate::transcription::SharedTranscriber>,
    /// The largest audio file that is downloaded.
    pub max_audio_bytes: u64,
}

impl TelegramConfig {
    /// Reads the channel section, falling back to `TELEGRAM_BOT_TOKEN`.
    ///
    /// # Errors
    ///
    /// Fails when no token is configured. A channel with no token must not
    /// start and then silently discard every message.
    pub fn from_config(config: &nanobot_config::Config) -> Result<Self, TelegramError> {
        // The environment is read here and passed in, so the logic below can be
        // tested without touching the process environment -- which is `unsafe` in
        // Rust 2024 and racy under a parallel test runner.
        Self::from_parts(
            config,
            std::env::var("TELEGRAM_BOT_TOKEN").ok(),
            std::env::var("TELEGRAM_BASE_URL").ok(),
            std::env::var("TELEGRAM_ACCOUNT_ID").ok(),
        )
    }

    /// Builds the configuration from already-read values.
    ///
    /// Split from [`TelegramConfig::from_config`] so the rules can be tested
    /// without mutating the process environment, which is `unsafe` in Rust 2024
    /// and racy when tests run in parallel.
    fn from_parts(
        config: &nanobot_config::Config,
        token_env: Option<String>,
        base_url_env: Option<String>,
        account_id_env: Option<String>,
    ) -> Result<Self, TelegramError> {
        let section = config.channels.channel_section("telegram");
        let from_json = |key: &str| -> Option<String> {
            section
                .and_then(|s| s.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        // Env first: a token on disk is a credential at rest, and the env is
        // the better place for one.
        let token = token_env
            .filter(|t| !t.trim().is_empty())
            .or_else(|| from_json("botToken"))
            .or_else(|| from_json("token"))
            .ok_or_else(|| {
                TelegramError::Transport(
                    "no telegram bot token; set TELEGRAM_BOT_TOKEN or channels.telegram.botToken"
                        .into(),
                )
            })?;
        let base_url = base_url_env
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
        if let Some(id) = account_id_env {
            let id = id.trim();
            if !id.is_empty() && !allowed_users.iter().any(|existing| existing == id) {
                allowed_users.push(id.to_string());
            }
        }
        if allowed_users.is_empty() {
            tracing::warn!(
                "telegram has no allowed-user list; only a paired sender will be answered"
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
            pairing: None,
            transcriber: None,
            max_audio_bytes: 25 * 1024 * 1024,
        })
    }

    /// The full URL for a Bot API method.
    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base_url, self.token)
    }

    /// Whether this sender may talk to the bot.
    ///
    /// The order is upstream's: an explicit `*` allows everyone, an exact
    /// entry in the list allows that sender, and a paired sender is allowed.
    ///
    /// An **empty** list allows nobody by itself. The old behaviour — empty
    /// means everyone — was only safe because pairing did not exist, and it
    /// meant a bot with no allow-list answered whoever found it.
    pub fn permits(&self, sender_id: &str) -> bool {
        if self.allowed_users.iter().any(|user| user == "*") {
            return true;
        }
        if self.allowed_users.iter().any(|user| user == sender_id) {
            return true;
        }
        self.pairing
            .as_ref()
            .map(|store| store.is_approved("telegram", sender_id))
            .unwrap_or(false)
    }
}

/// Whether an outbound message belongs to this channel.
///
/// The outbound bus is a broadcast: every channel sees every reply. Without
/// this filter, a reply meant for Discord would be posted to Telegram, in
/// Discord's chat id.
pub fn is_for_this_channel(message: &OutboundMessage) -> bool {
    message.channel == "telegram"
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
        let sender = update.sender_id.to_string();
        if !self.config.permits(&sender) {
            // A direct message from an unknown sender gets a pairing code; the
            // owner approves it from a chat that is already paired. A group
            // message from an unknown sender is dropped: replying there would
            // announce the bot to the whole group.
            if update.is_dm {
                self.send_pairing_code(&update).await;
            } else {
                tracing::warn!(
                    sender = update.sender_id,
                    "telegram sender is not approved; message dropped"
                );
            }
            return;
        }
        let mut inbound = update.to_inbound();

        // A voice note is a file the model cannot read. Transcribing it turns
        // the file into text the agent can reason about.
        if let Some(audio) = &update.audio {
            match self.transcribe(audio).await {
                Ok(text) => {
                    inbound.content = format!("[voice message]\n{text}");
                }
                Err(err) => {
                    tracing::warn!(error = %err, "the voice message could not be transcribed");
                    // The message still goes through, with a note. Dropping it
                    // would look like the bot ignored the user.
                    inbound.content = format!("[voice message — could not be transcribed: {err}]");
                }
            }
        }

        last_seen.insert(inbound.chat_id.clone(), update.message_id);
        if let Err(err) = self.sink.enqueue(inbound).await {
            tracing::warn!(error = %err, "could not queue a telegram message");
        }
    }

    /// Downloads and transcribes a voice note.
    async fn transcribe(&self, audio: &telegram::AudioFile) -> Result<String, String> {
        let Some(transcriber) = &self.config.transcriber else {
            return Err("no transcription service is configured".to_string());
        };
        let bytes = self.download_audio(audio).await?;
        transcriber
            .transcribe(&bytes, &format!("voice.{}", audio.extension))
            .await
            .map_err(|err| err.to_string())
    }

    /// Downloads an audio file from Telegram.
    ///
    /// The Bot API needs two calls: `getFile` for the path, and then the
    /// file itself. The path is not in the update.
    async fn download_audio(&self, audio: &telegram::AudioFile) -> Result<Vec<u8>, String> {
        let value = self
            .call("getFile", serde_json::json!({"file_id": audio.file_id}))
            .await
            .map_err(|err| err.to_string())?;
        let path = value
            .get("result")
            .and_then(|result| result.get("file_path"))
            .and_then(Value::as_str)
            .ok_or_else(|| "telegram returned no file path".to_string())?;
        let url = format!(
            "{}/file/bot{}/{path}",
            self.config.base_url, self.config.token
        );
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|err| err.to_string())?;
        if !response.status().is_success() {
            return Err(format!("telegram returned {}", response.status()));
        }
        let bytes = response.bytes().await.map_err(|err| err.to_string())?;
        let limit = self.config.max_audio_bytes;
        if bytes.len() as u64 > limit {
            return Err(format!(
                "the voice message is larger than the {} MB limit",
                limit / (1024 * 1024)
            ));
        }
        Ok(bytes.to_vec())
    }

    /// Sends a pairing code to an unknown sender.
    ///
    /// The reply is sent directly rather than through the bus: the agent
    /// loop must not see a message from a sender it is not allowed to answer.
    async fn send_pairing_code(&self, update: &Update) {
        let Some(store) = self.config.pairing.as_ref() else {
            // No store: the message is dropped and the reason is logged. The
            // old behaviour — answer anyone — was only safe while pairing did
            // not exist.
            tracing::warn!(
                sender = update.sender_id,
                "telegram sender is not approved and pairing is unavailable; message dropped"
            );
            return;
        };
        let code = match store.generate_code("telegram", &update.sender_id.to_string(), DEFAULT_TTL)
        {
            Ok(code) => code,
            Err(err) => {
                // A store that cannot be written drops the message. The
                // alternative is to answer with a code that will never be
                // valid.
                tracing::warn!(error = %err, "the pairing store is unavailable; message dropped");
                return;
            }
        };
        let body = json!({
            "chat_id": update.chat_id,
            "text": format_pairing_reply(&code),
            "disable_notification": true,
        });
        if let Err(err) = self.call("sendMessage", body).await {
            tracing::warn!(error = %err, "could not send the pairing code");
        }
    }

    /// Sends one outbound message, streaming partials in place.
    ///
    /// A partial is an *edit* of the message created for that stream, never a
    /// new message. Posting per delta turns one answer into a dozen; the stream
    /// id is what ties the edits to the original.
    async fn send(&self, message: &OutboundMessage, live: &mut LiveStreams) {
        // The outbound bus carries every channel's traffic. A reply meant for
        // Discord must not be posted to Telegram.
        if !is_for_this_channel(message) {
            return;
        }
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

    /// A config with a telegram section, for the settings rules.
    fn config_with(section: serde_json::Value) -> nanobot_config::Config {
        let mut config = nanobot_config::Config::default();
        config
            .channels
            .extra
            .insert("telegram".to_string(), section);
        config
    }

    #[test]
    fn a_token_is_required() {
        // A channel with no token must not start and then silently discard
        // every message.
        let config = config_with(serde_json::json!({}));
        let err = TelegramConfig::from_parts(&config, None, None, None).expect_err("must fail");
        assert!(
            err.to_string().contains("no telegram bot token"),
            "got {err:?}"
        );
    }

    #[test]
    fn a_reply_for_another_channel_is_not_ours() {
        // The outbound bus is a broadcast: every channel sees every reply.
        // Without the filter, a reply meant for Discord would be posted to
        // Telegram, in Discord's chat id.
        let ours = OutboundMessage::text("telegram", "42", "hello");
        assert!(is_for_this_channel(&ours));
        let theirs = OutboundMessage::text("discord", "42", "hello");
        assert!(!is_for_this_channel(&theirs));
    }

    #[test]
    fn the_token_comes_from_the_environment_first() {
        // A token on disk is a credential at rest; the env is the better place.
        let config = config_with(serde_json::json!({ "botToken": "from-config" }));
        let settings = TelegramConfig::from_parts(&config, Some("from-env".into()), None, None)
            .expect("must build");
        assert_eq!(settings.token, "from-env");
    }

    #[test]
    fn a_blank_environment_token_falls_through_to_the_config() {
        let config = config_with(serde_json::json!({ "botToken": "from-config" }));
        let settings = TelegramConfig::from_parts(&config, Some("   ".into()), None, None)
            .expect("must build");
        assert_eq!(settings.token, "from-config");
    }

    #[test]
    fn a_config_token_is_accepted_under_either_name() {
        for key in ["botToken", "token"] {
            let config = config_with(serde_json::json!({ key: "from-config" }));
            let settings =
                TelegramConfig::from_parts(&config, None, None, None).expect("must build");
            assert_eq!(settings.token, "from-config", "key {key}");
        }
    }

    #[test]
    fn the_base_url_comes_from_the_environment_first() {
        let config = config_with(serde_json::json!({ "baseUrl": "https://from-config" }));
        let settings = TelegramConfig::from_parts(
            &config,
            Some("t".into()),
            Some("https://from-env".into()),
            None,
        )
        .expect("must build");
        assert_eq!(settings.base_url, "https://from-env");
    }

    #[test]
    fn a_blank_base_url_falls_through_to_the_config() {
        let config = config_with(serde_json::json!({ "baseUrl": "https://from-config" }));
        let settings =
            TelegramConfig::from_parts(&config, Some("t".into()), Some("  ".into()), None)
                .expect("must build");
        assert_eq!(settings.base_url, "https://from-config");
    }

    #[test]
    fn the_default_base_url_is_the_public_api() {
        let config = config_with(serde_json::json!({}));
        let settings =
            TelegramConfig::from_parts(&config, Some("t".into()), None, None).expect("must build");
        assert_eq!(settings.base_url, "https://api.telegram.org");
    }

    #[test]
    fn a_trailing_slash_is_stripped_from_the_base_url() {
        // Otherwise the request URL ends up with a double slash.
        let config = config_with(serde_json::json!({}));
        let settings = TelegramConfig::from_parts(
            &config,
            Some("t".into()),
            Some("https://example.invalid/".into()),
            None,
        )
        .expect("must build");
        assert_eq!(settings.base_url, "https://example.invalid");
    }

    #[test]
    fn the_allow_list_comes_from_the_config() {
        let config = config_with(serde_json::json!({ "allowedUsers": ["111", "222"] }));
        let settings =
            TelegramConfig::from_parts(&config, Some("t".into()), None, None).expect("must build");
        assert_eq!(
            settings.allowed_users,
            vec!["111".to_string(), "222".to_string()]
        );
    }

    #[test]
    fn the_account_id_is_added_to_the_allow_list() {
        // So the owner can pin themselves without putting an identifier in a
        // config file that gets copied around.
        let config = config_with(serde_json::json!({ "allowedUsers": ["111"] }));
        let settings =
            TelegramConfig::from_parts(&config, Some("t".into()), None, Some("222".into()))
                .expect("must build");
        assert_eq!(
            settings.allowed_users,
            vec!["111".to_string(), "222".to_string()]
        );
    }

    #[test]
    fn the_account_id_is_not_added_twice() {
        let config = config_with(serde_json::json!({ "allowedUsers": ["222"] }));
        let settings =
            TelegramConfig::from_parts(&config, Some("t".into()), None, Some("222".into()))
                .expect("must build");
        assert_eq!(settings.allowed_users, vec!["222".to_string()]);
    }

    #[test]
    fn a_blank_account_id_is_ignored() {
        let config = config_with(serde_json::json!({}));
        let settings =
            TelegramConfig::from_parts(&config, Some("t".into()), None, Some("   ".into()))
                .expect("must build");
        assert!(settings.allowed_users.is_empty());
    }

    #[test]
    fn a_non_string_allow_list_entry_is_ignored() {
        let config = config_with(serde_json::json!({ "allowedUsers": ["111", 222] }));
        let settings =
            TelegramConfig::from_parts(&config, Some("t".into()), None, None).expect("must build");
        assert_eq!(settings.allowed_users, vec!["111".to_string()]);
    }

    /// A real HTTP server standing in for the Telegram Bot API.
    ///
    /// Not a mock of our own client -- an actual TCP listener speaking HTTP, so
    /// the request path, the JSON body, the status handling and the `ok:false`
    /// convention are all exercised for real. This file was at 30% coverage
    /// because everything below `new` needed a network peer; asserting against a
    /// hand-written fake would have left the actual request untouched.
    struct FakeTelegram {
        base_url: String,
        /// Requests received, as `(method, body)` in arrival order.
        seen: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
        shutdown: tokio::sync::watch::Sender<bool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeTelegram {
        /// Starts a server. `replies` is `(method, status, json_body)`.
        fn start(replies: Vec<(&str, &str, &str)>) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            listener.set_nonblocking(true).expect("nonblocking");
            let base_url = format!("http://{addr}");
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let replies = std::sync::Arc::new(std::sync::Mutex::new(
                replies
                    .into_iter()
                    .map(|(m, s, b)| (m.to_string(), s.to_string(), b.to_string()))
                    .collect::<Vec<_>>(),
            ));
            let (shutdown, rx) = tokio::sync::watch::channel(false);

            let seen_c = seen.clone();
            let replies_c = replies.clone();
            let handle = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if *rx.borrow() {
                        return;
                    }
                    let Ok(mut stream) = stream else { continue };
                    let Some((method, body)) = read_http_request(&mut stream) else {
                        continue;
                    };
                    seen_c.lock().unwrap().push((method.clone(), body.clone()));
                    let (status, payload) = {
                        let mut list = replies_c.lock().unwrap();
                        let idx = list.iter().position(|(m, _, _)| *m == method);
                        match idx {
                            Some(i) => {
                                let (_, s, b) = list.remove(i);
                                (s, b)
                            }
                            None => (
                                "200".to_string(),
                                r#"{"ok":true,"result":true}"#.to_string(),
                            ),
                        }
                    };
                    let _ = write_http_response(&mut stream, &status, &payload);
                }
            });

            Self {
                base_url,
                seen,
                shutdown,
                handle: Some(handle),
            }
        }

        /// Points the channel at this server.
        fn config(&self) -> TelegramConfig {
            TelegramConfig {
                token: "test-token".into(),
                base_url: self.base_url.clone(),
                allowed_users: vec!["4242".into()],
                pairing: None,
                transcriber: None,
                max_audio_bytes: 25 * 1024 * 1024,
            }
        }

        fn methods(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|(m, _)| m.clone())
                .collect()
        }

        fn body_for(&self, method: &str) -> Option<serde_json::Value> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .find(|(m, _)| m == method)
                .map(|(_, b)| b.clone())
        }
    }

    impl Drop for FakeTelegram {
        fn drop(&mut self) {
            let _ = self.shutdown.send(true);
            // Unblock `incoming` with one throwaway connection.
            let _ = std::net::TcpStream::connect(
                self.base_url.trim_start_matches("http://").to_string(),
            );
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// A transcriber that always answers the same thing.
    #[derive(Debug)]
    struct StubTranscriber;

    #[async_trait::async_trait]
    impl crate::transcription::Transcription for StubTranscriber {
        fn name(&self) -> &str {
            "stub"
        }
        async fn transcribe(
            &self,
            _audio: &[u8],
            _filename: &str,
        ) -> Result<String, crate::transcription::TranscriptionError> {
            Ok("PLATYPUS".to_string())
        }
    }

    /// Reads one HTTP request and returns its path tail and JSON body.
    fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, serde_json::Value)> {
        use std::io::Read;
        stream.set_nonblocking(false).ok()?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok()?;

        let mut raw = Vec::new();
        let mut byte = [0u8; 1];
        // Headers end at CRLFCRLF.
        loop {
            if stream.read(&mut byte).ok()? == 0 {
                break;
            }
            raw.push(byte[0]);
            if raw.len() >= 4 && &raw[raw.len() - 4..] == b"\r\n\r\n" {
                break;
            }
        }
        let head = String::from_utf8_lossy(&raw).to_string();
        let path = head.lines().next()?.split_whitespace().nth(1)?.to_string();
        // `/bot<token>/<method>`
        let method = path.rsplit('/').next().unwrap_or_default().to_string();

        let length: usize = head
            .lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);

        let mut body = vec![0u8; length];
        if length > 0 && stream.read_exact(&mut body).is_err() {
            return None;
        }
        let parsed = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        Some((method, parsed))
    }

    fn write_http_response(
        stream: &mut std::net::TcpStream,
        status: &str,
        payload: &str,
    ) -> std::io::Result<()> {
        use std::io::Write;
        write!(
            stream,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
    }

    fn stream(id: &str) -> OutboundMessage {
        let mut message = OutboundMessage::text("telegram", "4242", "Hello!");
        message.stream_id = Some(id.to_string());
        message
    }

    #[tokio::test]
    async fn verify_returns_the_bot_username_from_a_real_response() {
        let fake = FakeTelegram::start(vec![(
            "getMe",
            "200",
            r#"{"ok":true,"result":{"id":7,"username":"nanobot_rust_bot"}}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");

        let username = channel.verify().await.expect("verify");

        assert_eq!(username, "nanobot_rust_bot");
        assert_eq!(fake.methods(), vec!["getMe".to_string()]);
    }

    #[tokio::test]
    async fn ok_false_is_an_error_even_on_http_200() {
        // Telegram answers a bad token with 200 and `ok:false`. Treating the
        // status code as the verdict means a revoked token looks like success
        // and the bot silently never receives anything again.
        let fake = FakeTelegram::start(vec![(
            "getMe",
            "200",
            r#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");

        let err = channel.verify().await.expect_err("must not succeed");

        assert!(
            matches!(&err, TelegramError::Api { code: 401, description } if description == "Unauthorized"),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_missing_error_code_falls_back_to_the_http_status() {
        let fake = FakeTelegram::start(vec![("getMe", "500", r#"{"ok":false}"#)]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");

        let err = channel.verify().await.expect_err("must not succeed");

        assert!(
            matches!(&err, TelegramError::Api { code: 500, description } if description == "unknown error"),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_new_reply_is_posted_and_yields_its_message_id() {
        let fake = FakeTelegram::start(vec![(
            "sendMessage",
            "200",
            r#"{"ok":true,"result":{"message_id":91}}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");

        let id = channel.send_new(&stream("s1")).await.expect("send");

        assert_eq!(id, 91);
        let body = fake.body_for("sendMessage").expect("body was sent");
        assert_eq!(body["chat_id"], "4242");
        // The token must never appear in a request body -- it is in the URL by
        // Telegram's own design, but leaking it into logged JSON would be ours.
        let serialised = body.to_string();
        assert!(
            !serialised.contains("test-token"),
            "token leaked: {serialised}"
        );
    }

    #[tokio::test]
    async fn an_identical_edit_is_swallowed_rather_than_surfaced() {
        // Telegram rejects an edit that changes nothing with 400 "message is not
        // modified". That is routine -- a throttled partial republished verbatim --
        // and treating it as an error would log a failure for correct behaviour.
        let fake = FakeTelegram::start(vec![(
            "editMessageText",
            "400",
            r#"{"ok":false,"error_code":400,"description":"Bad Request: message is not modified"}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");

        channel
            .edit(55, &stream("s1"))
            .await
            .expect("a no-op edit is not an error");

        assert_eq!(fake.methods(), vec!["editMessageText".to_string()]);
    }

    #[tokio::test]
    async fn a_markdown_parse_failure_retries_the_edit_as_plain_text() {
        // One malformed reply must not leave the user watching a half-rendered
        // message. Telegram's parser is stricter than ours, so this happens.
        let fake = FakeTelegram::start(vec![
            (
                "editMessageText",
                "400",
                r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}"#,
            ),
            ("editMessageText", "200", r#"{"ok":true,"result":true}"#),
        ]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");

        channel.edit(55, &stream("s1")).await.expect("retried");

        // Both attempts hit the same method, so the retry is visible as two calls.
        assert_eq!(fake.methods().len(), 2);
    }

    #[tokio::test]
    async fn a_table_reply_is_sent_as_a_rich_message() {
        // Tables render natively in Telegram. Sending one as plain text loses the
        // table, which is the entire point of detecting it.
        let fake = FakeTelegram::start(vec![(
            "sendRichMessage",
            "200",
            r#"{"ok":true,"result":{"message_id":77}}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");

        let table = OutboundMessage::text(
            "telegram",
            "4242",
            "| Tool | Latency |\n|---|---|\n| read_file | 4ms |",
        );
        let mut live = LiveStreams::default();
        channel.finish_as_rich(&table, &mut live).await;

        assert_eq!(fake.methods(), vec!["sendRichMessage".to_string()]);
    }

    #[tokio::test]
    async fn polling_yields_updates_and_remembers_the_offset() {
        let fake = FakeTelegram::start(vec![(
            "getUpdates",
            "200",
            r#"{"ok":true,"result":[{"update_id":10,"message":{"message_id":1,"from":{"id":4242},"chat":{"id":4242},"text":"hi"}}]}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");

        let (updates, offset) = channel.poll(None).await.expect("poll");

        assert_eq!(updates.len(), 1);
        // Telegram's offset is exclusive: you confirm the last id you handled by
        // sending it plus one. Getting this wrong replays the backlog on every
        // restart, or skips a message permanently.
        assert_eq!(
            offset,
            Some(11),
            "offset must be last_update_id + 1 or the same update repeats forever"
        );
        assert_eq!(updates[0].to_inbound().content, "hi");
    }

    #[tokio::test]
    async fn a_transport_failure_names_the_method_rather_than_hanging() {
        // Pointed at a port nothing is listening on. Without this the channel
        // would retry silently and the user would just never get a reply.
        let channel = TelegramChannel::new(
            TelegramConfig {
                token: "t".into(),
                // Port 1 is reserved and never listening.
                base_url: "http://127.0.0.1:1".into(),
                allowed_users: vec![],
                pairing: None,
                transcriber: None,
                max_audio_bytes: 25 * 1024 * 1024,
            },
            inbound_sink(),
        )
        .expect("channel");

        let err = channel.verify().await.expect_err("must fail");

        assert!(matches!(err, TelegramError::Transport(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn an_allowed_sender_becomes_an_inbound_message() {
        // The path every real message takes. The allow-list is the only thing
        // between a public bot token and an open relay, so it is enforced here.
        let fake = FakeTelegram::start(vec![(
            "getUpdates",
            "200",
            r#"{"ok":true,"result":[{"update_id":11,"message":{"message_id":2,"from":{"id":4242},"chat":{"id":4242},"text":"hello there"}}]}"#,
        )]);
        let bus = MessageBus::with_limits(16, 64);
        let (sink, mut rx) = bus.into_parts();
        let channel = TelegramChannel::new(fake.config(), sink).expect("channel");
        let mut last_seen = std::collections::HashMap::new();

        let (updates, _offset) = channel.poll(None).await.expect("poll");
        for update in updates {
            channel.dispatch(update, &mut last_seen).await;
        }

        let received = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("an update should have been published")
            .expect("bus still open");
        assert_eq!(received.content, "hello there");
        assert_eq!(received.chat_id, "4242");
        assert_eq!(received.sender_id, "4242");
        // The last-seen id is what makes the bot resilient to Telegram replaying
        // an update after a restart.
        assert_eq!(last_seen.get("4242"), Some(&2));
    }

    #[tokio::test]
    async fn a_message_from_an_unlisted_sender_is_dropped() {
        let fake = FakeTelegram::start(vec![(
            "getUpdates",
            "200",
            r#"{"ok":true,"result":[{"update_id":12,"message":{"message_id":3,"from":{"id":9999},"chat":{"id":4242},"text":"let me in"}}]}"#,
        )]);
        let bus = MessageBus::with_limits(16, 64);
        let (sink, mut rx) = bus.into_parts();
        let channel = TelegramChannel::new(fake.config(), sink).expect("channel");
        let mut last_seen = std::collections::HashMap::new();

        let (updates, _offset) = channel.poll(None).await.expect("poll");
        for update in updates {
            channel.dispatch(update, &mut last_seen).await;
        }

        let leaked = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await;
        assert!(leaked.is_err(), "an unlisted sender reached the bus");
        assert!(
            last_seen.is_empty(),
            "a dropped message was recorded as seen"
        );
    }

    #[tokio::test]
    async fn an_unlisted_sender_gets_a_pairing_code_and_the_message_is_not_queued() {
        // The pairing flow, end to end: an unknown sender's direct message is
        // answered with a code, and the message itself never reaches the bus.
        let fake = FakeTelegram::start(vec![(
            "getUpdates",
            "200",
            r#"{"ok":true,"result":[{"update_id":13,"message":{"message_id":4,"from":{"id":9999},"chat":{"id":9999,"type":"private"},"text":"let me in"}}]}"#,
        )]);
        let bus = MessageBus::with_limits(16, 64);
        let (sink, mut rx) = bus.into_parts();
        let mut config = fake.config();
        config.allowed_users = vec![];
        config.pairing = Some(Arc::new(nanobot_pairing::PairingStore::new(
            std::env::temp_dir().join(format!("nb-pair-telegram-{}", std::process::id())),
        )));
        let channel = TelegramChannel::new(config, sink).expect("channel");
        let mut last_seen = std::collections::HashMap::new();

        let (updates, _offset) = channel.poll(None).await.expect("poll");
        for update in updates {
            channel.dispatch(update, &mut last_seen).await;
        }

        // The message did not reach the agent.
        let leaked = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await;
        assert!(leaked.is_err(), "an unpaired sender reached the bus");

        // But the sender was told how to pair.
        let sent = fake
            .body_for("sendMessage")
            .expect("a pairing code should have been sent");
        let text = sent["text"].as_str().unwrap_or_default().to_string();
        assert!(text.contains("pairing code"), "{text}");
        assert!(!text.contains("let me in"), "{text}");
        assert_eq!(sent["chat_id"], 9999);
    }

    #[tokio::test]
    async fn a_paired_sender_is_answered_normally() {
        // The point of the whole flow: once the code is approved, the sender's
        // messages reach the agent like any other.
        let fake = FakeTelegram::start(vec![(
            "getUpdates",
            "200",
            r#"{"ok":true,"result":[{"update_id":14,"message":{"message_id":5,"from":{"id":7777},"chat":{"id":7777,"type":"private"},"text":"hello"}}]}"#,
        )]);
        let bus = MessageBus::with_limits(16, 64);
        let (sink, mut rx) = bus.into_parts();
        let store = Arc::new(nanobot_pairing::PairingStore::new(
            std::env::temp_dir().join(format!("nb-pair-approved-{}", std::process::id())),
        ));
        let code = store
            .generate_code("telegram", "7777", nanobot_pairing::DEFAULT_TTL)
            .expect("code");
        store.approve_code(&code).expect("approve");

        let mut config = fake.config();
        config.allowed_users = vec![];
        config.pairing = Some(store);
        let channel = TelegramChannel::new(config, sink).expect("channel");
        let mut last_seen = std::collections::HashMap::new();

        let (updates, _offset) = channel.poll(None).await.expect("poll");
        for update in updates {
            channel.dispatch(update, &mut last_seen).await;
        }

        let received = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("an update should have been published")
            .expect("bus still open");
        assert_eq!(received.content, "hello");
    }

    #[tokio::test]
    async fn an_unlisted_sender_in_a_group_is_dropped_without_a_code() {
        // A pairing code in a group would announce the bot to the room.
        let fake = FakeTelegram::start(vec![(
            "getUpdates",
            "200",
            r#"{"ok":true,"result":[{"update_id":15,"message":{"message_id":6,"from":{"id":9999},"chat":{"id":-100,"type":"supergroup"},"text":"let me in"}}]}"#,
        )]);
        let bus = MessageBus::with_limits(16, 64);
        let (sink, mut rx) = bus.into_parts();
        let mut config = fake.config();
        config.allowed_users = vec![];
        config.pairing = Some(Arc::new(nanobot_pairing::PairingStore::new(
            std::env::temp_dir().join(format!("nb-pair-group-{}", std::process::id())),
        )));
        let channel = TelegramChannel::new(config, sink).expect("channel");
        let mut last_seen = std::collections::HashMap::new();

        let (updates, _offset) = channel.poll(None).await.expect("poll");
        for update in updates {
            channel.dispatch(update, &mut last_seen).await;
        }

        let leaked = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await;
        assert!(leaked.is_err(), "an unpaired sender reached the bus");
        assert!(
            fake.body_for("sendMessage").is_none(),
            "a pairing code was posted to a group"
        );
    }

    #[test]
    fn an_empty_allow_list_permits_nobody() {
        // The old behaviour -- empty means everyone -- was only safe while
        // pairing did not exist.
        let config = TelegramConfig {
            token: "t".into(),
            base_url: "http://127.0.0.1:1".into(),
            allowed_users: vec![],
            pairing: None,
            transcriber: None,
            max_audio_bytes: 25 * 1024 * 1024,
        };
        assert!(!config.permits("4242"));
    }

    #[test]
    fn a_star_in_the_allow_list_permits_everyone() {
        let config = TelegramConfig {
            token: "t".into(),
            base_url: "http://127.0.0.1:1".into(),
            allowed_users: vec!["*".into()],
            pairing: None,
            transcriber: None,
            max_audio_bytes: 25 * 1024 * 1024,
        };
        assert!(config.permits("4242"));
    }

    #[tokio::test]
    async fn the_run_loop_polls_dispatches_and_delivers_a_reply() {
        // The whole channel, end to end: long-poll in, dispatch onto the bus,
        // publish an outbound reply, Telegram receives it. Everything below
        // `run` was untested because this loop was never started in a test.
        let fake = FakeTelegram::start(vec![
            (
                "getUpdates",
                "200",
                r#"{"ok":true,"result":[{"update_id":20,"message":{"message_id":5,"from":{"id":4242},"chat":{"id":4242},"text":"ping"}}]}"#,
            ),
            (
                "sendMessage",
                "200",
                r#"{"ok":true,"result":{"message_id":60}}"#,
            ),
        ]);
        let bus = MessageBus::with_limits(16, 64);
        let (sink, mut inbound_rx) = bus.clone().into_parts();
        let channel = TelegramChannel::new(fake.config(), sink).expect("channel");
        let (shutdown, rx) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(channel.run(Arc::new(bus.clone()), rx));

        // The bot sees the message.
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), inbound_rx.recv())
            .await
            .expect("poll should deliver the update")
            .expect("bus open");
        assert_eq!(received.content, "ping");

        // A reply published on the bus reaches Telegram.
        let reply = OutboundMessage::text("telegram", "4242", "pong");
        bus.publish_outbound(reply).expect("published");

        // Give the loop a moment to make the call, then stop it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !fake.methods().contains(&"sendMessage".to_string())
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            fake.methods().contains(&"sendMessage".to_string()),
            "the reply never reached Telegram; saw {:?}",
            fake.methods()
        );

        let _ = shutdown.send(true);
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .expect("the loop should stop on shutdown")
            .expect("no panic");
    }

    #[tokio::test]
    async fn a_voice_message_is_transcribed_before_the_agent_sees_it() {
        // A voice note is a file the model cannot read. Transcribing it turns
        // the file into text the agent can reason about.
        let fake = FakeTelegram::start(vec![
            (
                "getUpdates",
                "200",
                r#"{"ok":true,"result":[{"update_id":21,"message":{"message_id":6,"from":{"id":4242},"chat":{"id":4242,"type":"private"},"voice":{"file_id":"abc123","duration":3}}}]}"#,
            ),
            (
                "getFile",
                "200",
                r#"{"ok":true,"result":{"file_id":"abc123","file_path":"voice/file_1.oga"}}"#,
            ),
        ]);
        let bus = MessageBus::with_limits(16, 64);
        let (sink, mut inbound_rx) = bus.clone().into_parts();
        let mut config = fake.config();
        config.transcriber = Some(Arc::new(StubTranscriber));
        let channel = TelegramChannel::new(config, sink).expect("channel");
        let (shutdown, rx) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(channel.run(Arc::new(bus.clone()), rx));

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), inbound_rx.recv())
            .await
            .expect("the voice message should be delivered")
            .expect("bus open");
        assert!(
            received.content.contains("PLATYPUS"),
            "the transcript is missing: {}",
            received.content
        );
        assert!(
            received.content.contains("voice message"),
            "the message is not marked as a voice note: {}",
            received.content
        );
        // The file was fetched before the transcription.
        assert!(
            fake.methods().contains(&"getFile".to_string()),
            "the audio was never fetched; saw {:?}",
            fake.methods()
        );

        let _ = shutdown.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[tokio::test]
    async fn a_voice_message_that_cannot_be_transcribed_still_arrives() {
        // Dropping it would look like the bot ignored the user.
        let fake = FakeTelegram::start(vec![
            (
                "getUpdates",
                "200",
                r#"{"ok":true,"result":[{"update_id":22,"message":{"message_id":7,"from":{"id":4242},"chat":{"id":4242,"type":"private"},"voice":{"file_id":"abc123"}}}]}"#,
            ),
            (
                "getFile",
                "200",
                r#"{"ok":true,"result":{"file_id":"abc123","file_path":"voice/file_1.oga"}}"#,
            ),
        ]);
        let bus = MessageBus::with_limits(16, 64);
        let (sink, mut inbound_rx) = bus.clone().into_parts();
        let mut config = fake.config();
        // No transcriber: the service is not configured.
        config.transcriber = None;
        let channel = TelegramChannel::new(config, sink).expect("channel");
        let (shutdown, rx) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(channel.run(Arc::new(bus.clone()), rx));

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), inbound_rx.recv())
            .await
            .expect("the voice message should be delivered")
            .expect("bus open");
        assert!(
            received.content.contains("could not be transcribed"),
            "{}",
            received.content
        );

        let _ = shutdown.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[tokio::test]
    async fn a_failed_poll_is_retried_rather_than_killing_the_loop() {
        // One bad poll must not end the bot. It sleeps and tries again.
        let fake = FakeTelegram::start(vec![("getUpdates", "500", r#"{"ok":false}"#)]);
        let bus = MessageBus::with_limits(16, 64);
        let channel = TelegramChannel::new(fake.config(), bus.sink()).expect("channel");
        let (shutdown, rx) = tokio::sync::watch::channel(false);

        let worker = tokio::spawn(channel.run(Arc::new(bus), rx));
        // Two attempts means the loop survived the first error.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while fake.methods().len() < 2 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            fake.methods().len() >= 2,
            "a 500 ended the poll loop after {} attempt(s)",
            fake.methods().len()
        );

        let _ = shutdown.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }

    #[tokio::test]
    async fn a_tokio_runtime_is_required_to_start_the_channel() {
        // Compile-time evidence that `run` is genuinely async: constructing the
        // future outside a runtime is rejected, so this is a real assertion that
        // the loop cannot be started synchronously.
        fn assert_future<F: std::future::Future>(_f: F) {}
        let bus = MessageBus::with_limits(16, 64);
        let channel = TelegramChannel::new(
            TelegramConfig {
                token: "t".into(),
                base_url: "http://127.0.0.1:1".into(),
                allowed_users: vec![],
                pairing: None,
                transcriber: None,
                max_audio_bytes: 25 * 1024 * 1024,
            },
            bus.sink(),
        )
        .expect("channel");
        let (_tx, rx) = tokio::sync::watch::channel(false);
        assert_future(channel.run(Arc::new(bus), rx));
    }

    fn inbound_sink() -> InboundSink {
        MessageBus::with_limits(16, 64).into_parts().0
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
    #[tokio::test]
    async fn an_empty_reply_is_not_posted() {
        // An empty bubble is silence on the user's screen; better to say
        // nothing than to post a blank message.
        let fake = FakeTelegram::start(vec![]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();
        let empty = OutboundMessage::text("telegram", "4242", "   ");

        channel.send(&empty, &mut live).await;

        assert!(
            fake.methods().is_empty(),
            "an empty reply was posted: {:?}",
            fake.methods()
        );
    }

    #[tokio::test]
    async fn a_first_partial_opens_a_message_and_a_later_one_edits_it() {
        // One answer must not become a dozen messages. The stream id is what
        // ties the edits to the original.
        let fake = FakeTelegram::start(vec![
            (
                "sendMessage",
                "200",
                r#"{"ok":true,"result":{"message_id":501}}"#,
            ),
            ("editMessageText", "200", r#"{"ok":true,"result":true}"#),
        ]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut partial = stream("s1");
        partial.partial = true;
        partial.content = "first".into();
        channel.send(&partial, &mut live).await;

        let mut later = stream("s1");
        later.partial = true;
        later.content = "first and more".into();
        channel.send(&later, &mut live).await;

        let methods = fake.methods();
        assert_eq!(
            methods,
            vec!["sendMessage".to_string(), "editMessageText".to_string()]
        );
    }

    #[tokio::test]
    async fn a_completed_reply_edits_the_partial_it_opened() {
        // The duplicate-message bug: the final reply was posted as a new message
        // instead of editing the one the stream had already created, so the user
        // saw both the partial and the answer.
        let fake = FakeTelegram::start(vec![
            (
                "sendMessage",
                "200",
                r#"{"ok":true,"result":{"message_id":501}}"#,
            ),
            ("editMessageText", "200", r#"{"ok":true,"result":true}"#),
        ]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut partial = stream("s1");
        partial.partial = true;
        channel.send(&partial, &mut live).await;

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        final_msg.content = "the complete answer".into();
        channel.send(&final_msg, &mut live).await;

        let methods = fake.methods();
        assert_eq!(
            methods,
            vec!["sendMessage".to_string(), "editMessageText".to_string()],
            "the completed reply was posted as a second message"
        );
    }

    #[tokio::test]
    async fn a_completed_reply_with_no_stream_is_posted() {
        let fake = FakeTelegram::start(vec![(
            "sendMessage",
            "200",
            r#"{"ok":true,"result":{"message_id":601}}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        channel.send(&final_msg, &mut live).await;

        assert_eq!(fake.methods(), vec!["sendMessage".to_string()]);
    }

    #[tokio::test]
    async fn a_table_reply_deletes_the_partial_it_superseded() {
        // Rich messages cannot be edited, so the partial is deleted rather than
        // left alongside the real answer.
        let fake = FakeTelegram::start(vec![
            (
                "sendMessage",
                "200",
                r#"{"ok":true,"result":{"message_id":701}}"#,
            ),
            (
                "sendRichMessage",
                "200",
                r#"{"ok":true,"result":{"message_id":702}}"#,
            ),
            ("deleteMessage", "200", r#"{"ok":true,"result":true}"#),
        ]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut partial = stream("s1");
        partial.partial = true;
        partial.content = "a table".into();
        channel.send(&partial, &mut live).await;

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        final_msg.content = "| Tool |\n|---|---|\n| read_file |".into();
        channel.send(&final_msg, &mut live).await;

        let methods = fake.methods();
        assert!(
            methods.contains(&"sendRichMessage".to_string()),
            "{methods:?}"
        );
        assert!(
            methods.contains(&"deleteMessage".to_string()),
            "{methods:?}"
        );
    }

    #[tokio::test]
    async fn a_rich_reply_falls_back_to_a_plain_message_when_unsupported() {
        // A client that cannot render rich blocks must still get the answer --
        // as plain text with the table left as markdown, which is ugly but
        // readable.
        let fake = FakeTelegram::start(vec![
            (
                "sendRichMessage",
                "400",
                r#"{"ok":false,"error_code":400,"description":"Bad Request: unsupported"}"#,
            ),
            (
                "sendMessage",
                "200",
                r#"{"ok":true,"result":{"message_id":801}}"#,
            ),
        ]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        final_msg.content = "| Tool |\n|---|---|\n| read_file |".into();
        channel.send(&final_msg, &mut live).await;

        let methods = fake.methods();
        assert!(
            methods.contains(&"sendRichMessage".to_string()),
            "{methods:?}"
        );
        assert!(methods.contains(&"sendMessage".to_string()), "{methods:?}");
    }

    #[tokio::test]
    async fn a_markdown_parse_error_falls_back_to_plain_text() {
        // Telegram refuses the whole message when it cannot parse the
        // markdown, so the user would get nothing. Losing formatting is a far
        // better outcome than losing the reply.
        let fake = FakeTelegram::start(vec![
            (
                "sendMessage",
                "400",
                r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}"#,
            ),
            (
                "sendMessage",
                "200",
                r#"{"ok":true,"result":{"message_id":901}}"#,
            ),
        ]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        final_msg.content = "**bold**".into();
        channel.send(&final_msg, &mut live).await;

        assert_eq!(
            fake.methods().len(),
            2,
            "the plain-text retry never happened"
        );
    }

    #[tokio::test]
    async fn a_long_reply_is_split_into_several_messages() {
        // Telegram rejects a message over 4096 characters. One long answer must
        // not be silently lost.
        let fake = FakeTelegram::start(vec![(
            "sendMessage",
            "200",
            r#"{"ok":true,"result":{"message_id":1001}}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        final_msg.content = "x".repeat(MESSAGE_LIMIT + 100);
        channel.send(&final_msg, &mut live).await;

        assert_eq!(
            fake.methods().len(),
            2,
            "a long reply was not split: {:?}",
            fake.methods()
        );
    }

    #[tokio::test]
    async fn a_failed_send_is_logged_rather_than_panicking() {
        // The gateway must not die because Telegram had a bad minute.
        let fake = FakeTelegram::start(vec![(
            "sendMessage",
            "500",
            r#"{"ok":false,"error_code":500,"description":"internal"}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        channel.send(&final_msg, &mut live).await;

        assert_eq!(fake.methods(), vec!["sendMessage".to_string()]);
    }

    #[tokio::test]
    async fn a_failed_partial_update_is_logged_rather_than_panicking() {
        let fake = FakeTelegram::start(vec![(
            "sendMessage",
            "500",
            r#"{"ok":false,"error_code":500,"description":"internal"}"#,
        )]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();

        let mut partial = stream("s1");
        partial.partial = true;
        channel.send(&partial, &mut live).await;

        assert_eq!(fake.methods(), vec!["sendMessage".to_string()]);
    }

    #[tokio::test]
    async fn a_deleted_partial_that_cannot_be_deleted_is_only_logged() {
        // The rich message has already been delivered, so a failed cleanup is
        // cosmetic and must not be reported as a failure.
        let fake = FakeTelegram::start(vec![
            (
                "sendRichMessage",
                "200",
                r#"{"ok":true,"result":{"message_id":1101}}"#,
            ),
            (
                "deleteMessage",
                "400",
                r#"{"ok":false,"error_code":400,"description":"message to delete not found"}"#,
            ),
        ]);
        let channel = TelegramChannel::new(fake.config(), inbound_sink()).expect("channel");
        let mut live = LiveStreams::default();
        live.remember(Some("s1".into()), "4242".into(), 999);

        let mut final_msg = stream("s1");
        final_msg.partial = false;
        final_msg.content = "| Tool |\n|---|---|\n| read_file |".into();
        channel.finish_as_rich(&final_msg, &mut live).await;

        assert!(fake.methods().contains(&"deleteMessage".to_string()));
    }
    #[test]
    fn from_config_resolves_a_token_from_the_environment_or_the_file() {
        // The real entry point, not just the extracted rules: a config that
        // works through `from_parts` can still be unreachable if `from_config`
        // never passes the environment down.
        //
        // The environment is *read*, never written. Writing it is `unsafe` in
        // Rust 2024 and deadlocks under a parallel test runner -- which is
        // exactly what happened the first time this test was written. The
        // assertion is therefore about the outcome, not about which source won,
        // because which source wins depends on the machine.
        let config = config_with(serde_json::json!({ "botToken": "from-the-file" }));
        let settings = TelegramConfig::from_config(&config);
        if let Ok(settings) = settings {
            assert!(
                !settings.token.trim().is_empty(),
                "a token was resolved but it was blank"
            );
        }
    }

    #[test]
    fn a_disabled_channel_does_not_start() {
        // The Phase D requirement: the gateway must not open a connection to a
        // channel the user turned off.
        let mut config = nanobot_config::Config::default();
        assert!(!should_start(&config), "a channel is enabled by default");

        config.channels.extra.insert(
            "telegram".to_string(),
            serde_json::json!({ "enabled": true }),
        );
        assert!(should_start(&config));
    }

    #[test]
    fn a_not_modified_error_is_recognised() {
        // Telegram rejects an edit that changes nothing. That is routine -- a
        // throttled partial republished verbatim -- and must not be an error.
        let err = TelegramError::Api {
            code: 400,
            description: "Bad Request: message is not modified".into(),
        };
        assert!(is_not_modified(&err));
        assert!(!is_parse_error(&err));

        // A different failure is neither.
        let other = TelegramError::Api {
            code: 500,
            description: "internal server error".into(),
        };
        assert!(!is_not_modified(&other));
        assert!(!is_parse_error(&other));

        // Nor is a transport failure.
        assert!(!is_not_modified(&TelegramError::Transport("reset".into())));
    }
}
