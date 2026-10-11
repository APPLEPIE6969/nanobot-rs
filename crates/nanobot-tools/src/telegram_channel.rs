//! The Telegram channel: poll for updates, send replies.
//!
//! Attaches to the gateway through a sink and an outbound subscription, and
//! knows nothing about the agent loop. That separation is what lets the channel
//! be tested without a provider and the loop without a network.

use crate::telegram::{self, TelegramError, Update};
use nanobot_bus::{InboundSink, MessageBus};
use nanobot_types::OutboundMessage;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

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
        let allowed_users = section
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

        loop {
            if *shutdown.borrow_and_update() {
                return;
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                delivery = outbox.recv() => {
                    if let Ok(message) = delivery {
                        self.send(&message).await;
                    }
                }
                result = self.poll(offset) => {
                    match result {
                        Ok((updates, next)) => {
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
        Ok(telegram::parse_updates(&value))
    }

    /// Forwards one update onto the bus.
    async fn dispatch(
        &self,
        update: Update,
        last_seen: &mut std::collections::HashMap<String, i64>,
    ) {
        if !self.config.permits(&update.sender_id.to_string()) {
            tracing::info!(sender = update.sender_id, "telegram sender not permitted");
            return;
        }
        let inbound = update.to_inbound();
        last_seen.insert(inbound.chat_id.clone(), update.message_id);
        if let Err(err) = self.sink.enqueue(inbound).await {
            tracing::warn!(error = %err, "could not queue a telegram message");
        }
    }

    /// Sends one outbound message, splitting it when Telegram would reject it.
    async fn send(&self, message: &OutboundMessage) {
        // An empty reply is silence on the user's screen; better to say nothing
        // than to post a blank bubble.
        if message.content.trim().is_empty() {
            tracing::debug!(chat = %message.chat_id, "skipping an empty reply");
            return;
        }
        for chunk in telegram::split_for_telegram(&message.content, MESSAGE_LIMIT) {
            let mut part = message.clone();
            part.content = chunk;
            let body = telegram::send_request_body(&part, None);
            match self.call("sendMessage", body).await {
                Ok(_) => {}
                Err(err) => tracing::warn!(
                    error = %err,
                    url = %telegram::redact(&self.config.url("sendMessage")),
                    chat = %message.chat_id,
                    "telegram send failed"
                ),
            }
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

/// Whether the channel is enabled and configured.
///
/// A disabled channel never starts, which is the Phase D requirement: the
/// gateway must not open a connection to a channel the user turned off.
pub fn should_start(config: &nanobot_config::Config) -> bool {
    config.channels.is_channel_enabled("telegram")
}
