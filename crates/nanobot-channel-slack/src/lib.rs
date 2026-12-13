//! The Slack channel.
//!
//! Slack's Socket Mode is a WebSocket that delivers events, and it has one
//! rule that catches everyone: **every envelope must be acknowledged**, by
//! echoing its `envelope_id` back. An unacknowledged envelope is retried,
//! and the bot ends up answering the same message three times.
//!
//! Slack also needs *two* tokens: a bot token (`xoxb-…`) for the Web API,
//! and an app token (`xapp-…`) for the socket. The app token is what opens
//! the socket, and the socket URL is short-lived, so the connection is
//! reopened rather than reused.
//!
//! Ported from `open-vibe/nanobot-rs`, credited in `NOTICE.md`, and adapted to
//! this port's bus, pairing store and shutdown handling.
//!
//! The group policy follows upstream: `open` answers everything, `mention`
//! answers only when the bot is mentioned, and `allowlist` answers only in
//! the listed channels. The direct-message policy is separate: a DM needs
//! `dm.enabled`, and with `dm.policy: "allowlist"` only the listed senders
//! are answered — and an **empty** list there means nobody, as everywhere
//! else in this port.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use nanobot_bus::{InboundSink, MessageBus};
use nanobot_pairing::{DEFAULT_TTL, PairingStore};
use nanobot_types::{InboundMessage, Meta, OutboundMessage};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

/// The Slack Web API.
pub const API_BASE: &str = "https://slack.com/api";

/// Why the Slack channel could not be used.
#[derive(Debug, thiserror::Error)]
pub enum SlackError {
    /// The configuration is missing something the channel cannot run without.
    #[error("slack is not configured: {0}")]
    NotConfigured(String),
    /// The API refused a request, or the socket could not be opened.
    #[error("slack transport error: {0}")]
    Transport(String),
}

/// How direct messages are treated.
#[derive(Debug, Clone)]
pub struct DmPolicy {
    /// Whether direct messages are answered at all.
    pub enabled: bool,
    /// `open` answers every sender, `allowlist` only the listed ones.
    pub policy: String,
    /// The senders allowed under the `allowlist` policy.
    ///
    /// Empty means *nobody*: an allow-list that does not allow anybody is an
    /// allow-list.
    pub allow_from: Vec<String>,
}

/// How group messages are treated.
#[derive(Debug, Clone)]
pub struct GroupPolicy {
    /// `open` answers everything, `mention` only when mentioned, `allowlist`
    /// only in the listed channels.
    pub policy: String,
    /// The channels allowed under the `allowlist` policy.
    pub allow_from: Vec<String>,
}

/// Settings read from `channels.slack`.
#[derive(Debug, Clone)]
pub struct SlackConfig {
    /// The bot token (`xoxb-…`).
    pub bot_token: String,
    /// The app token (`xapp-…`), used to open the socket.
    pub app_token: String,
    /// The direct-message policy.
    pub dm: DmPolicy,
    /// The group policy.
    pub group: GroupPolicy,
    /// The pairing store, when the channel uses one.
    pub pairing: Option<Arc<PairingStore>>,
}

impl SlackConfig {
    /// Reads the channel section, falling back to the environment.
    ///
    /// # Errors
    ///
    /// Fails when either token is missing: a Slack channel with one token
    /// cannot open a socket or cannot send.
    pub fn from_config(config: &nanobot_config::Config) -> Result<Self, SlackError> {
        let section = config.channels.channel_section("slack");
        let from_json = |key: &str| -> Option<String> {
            section
                .and_then(|s| s.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let bot_token = std::env::var("SLACK_BOT_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty())
            .or_else(|| from_json("botToken"))
            .or_else(|| from_json("token"))
            .ok_or_else(|| {
                SlackError::NotConfigured(
                    "no slack bot token; set SLACK_BOT_TOKEN or channels.slack.botToken".into(),
                )
            })?;
        let app_token = std::env::var("SLACK_APP_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty())
            .or_else(|| from_json("appToken"))
            .ok_or_else(|| {
                SlackError::NotConfigured(
                    "no slack app token; set SLACK_APP_TOKEN or channels.slack.appToken".into(),
                )
            })?;

        let dm_section = section.and_then(|s| s.get("dm"));
        let dm = DmPolicy {
            enabled: dm_section
                .and_then(|s| s.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
            policy: dm_section
                .and_then(|s| s.get("policy"))
                .and_then(Value::as_str)
                .unwrap_or("allowlist")
                .to_string(),
            allow_from: dm_section
                .and_then(|s| s.get("allowFrom"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        };
        let group = GroupPolicy {
            policy: from_json("groupPolicy").unwrap_or_else(|| "mention".to_string()),
            allow_from: section
                .and_then(|s| s.get("groupAllowFrom"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        };
        Ok(Self {
            bot_token,
            app_token,
            dm,
            group,
            pairing: None,
        })
    }

    /// Whether a direct message may be answered.
    pub fn permits_dm(&self, sender_id: &str) -> bool {
        if !self.dm.enabled {
            return false;
        }
        match self.dm.policy.as_str() {
            "open" => true,
            // An empty list allows nobody.
            "allowlist" => self.dm.allow_from.iter().any(|user| user == sender_id),
            _ => false,
        }
    }

    /// Whether a group message may be answered.
    pub fn permits_group(&self, chat_id: &str) -> bool {
        match self.group.policy.as_str() {
            "open" => true,
            "allowlist" => self.group.allow_from.iter().any(|chat| chat == chat_id),
            _ => false,
        }
    }
}

/// Whether the channel should start.
///
/// Both conditions matter: a disabled channel must not start at all, and an
/// enabled one with no token must fail loudly rather than open a connection
/// that never delivers.
pub fn should_start(config: &nanobot_config::Config) -> bool {
    let section = config.channels.channel_section("slack");
    let enabled = section
        .and_then(|s| s.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let configured = std::env::var("SLACK_BOT_TOKEN")
        .map(|token| !token.trim().is_empty())
        .unwrap_or(false)
        && std::env::var("SLACK_APP_TOKEN")
            .map(|token| !token.trim().is_empty())
            .unwrap_or(false);
    let configured = configured
        || (section
            .and_then(|s| s.get("botToken").or_else(|| s.get("token")))
            .and_then(Value::as_str)
            .map(|token| !token.trim().is_empty())
            .unwrap_or(false)
            && section
                .and_then(|s| s.get("appToken"))
                .and_then(Value::as_str)
                .map(|token| !token.trim().is_empty())
                .unwrap_or(false));
    enabled && configured
}

/// The running channel.
pub struct SlackChannel {
    config: SlackConfig,
    sink: InboundSink,
    /// The bus, held so the outbound subscription can be renewed after an
    /// interruption.
    bus: Arc<MessageBus>,
    client: reqwest::Client,
    running: AtomicBool,
    /// The bot's own user id, so its messages are not answered.
    bot_user_id: Mutex<Option<String>>,
}

impl SlackChannel {
    /// Builds the channel.
    ///
    /// # Errors
    ///
    /// Fails when the HTTP client cannot be built.
    pub fn new(
        config: SlackConfig,
        sink: InboundSink,
        bus: Arc<MessageBus>,
    ) -> Result<Self, SlackError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(70))
            .build()
            .map_err(|err| SlackError::Transport(err.to_string()))?;
        Ok(Self {
            config,
            sink,
            bus,
            client,
            running: AtomicBool::new(false),
            bot_user_id: Mutex::new(None),
        })
    }

    /// A fresh outbound subscription.
    fn bus_outbox(&self) -> tokio::sync::broadcast::Receiver<OutboundMessage> {
        self.bus.subscribe_outbound()
    }

    /// Calls `auth.test` to learn the bot's own user id.
    async fn bot_user_id(&self) -> Option<String> {
        let response = self
            .client
            .post(format!("{API_BASE}/auth.test"))
            .bearer_auth(&self.config.bot_token)
            .send()
            .await
            .ok()?;
        let payload: Value = response.json().await.ok()?;
        if !payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return None;
        }
        payload
            .get("user_id")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// Opens a socket URL.
    ///
    /// The URL is short-lived, so this is called for every connection rather
    /// than once at startup.
    async fn open_socket_url(&self) -> Option<String> {
        let response = self
            .client
            .post(format!("{API_BASE}/apps.connections.open"))
            .bearer_auth(&self.config.app_token)
            .send()
            .await
            .ok()?;
        let payload: Value = response.json().await.ok()?;
        if !payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return None;
        }
        payload
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// Calls a Web API method.
    async fn post_api(&self, path: &str, body: Value) -> Result<Value, SlackError> {
        let response = self
            .client
            .post(format!("{API_BASE}/{path}"))
            .bearer_auth(&self.config.bot_token)
            .json(&body)
            .send()
            .await
            .map_err(|err| SlackError::Transport(err.to_string()))?;
        let payload: Value = response
            .json()
            .await
            .map_err(|err| SlackError::Transport(err.to_string()))?;
        if !payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let error = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(SlackError::Transport(format!(
                "the slack api refused {path}: {error}"
            )));
        }
        Ok(payload)
    }

    /// Verifies the tokens.
    ///
    /// # Errors
    ///
    /// Fails when either token is refused.
    pub async fn verify(&self) -> Result<String, SlackError> {
        let user_id = self
            .bot_user_id()
            .await
            .ok_or_else(|| SlackError::Transport("the slack bot token was refused".into()))?;
        if self.open_socket_url().await.is_none() {
            return Err(SlackError::Transport(
                "the slack app token was refused".into(),
            ));
        }
        Ok(user_id)
    }

    /// Runs the channel until shutdown.
    pub async fn run(
        self,
        _bus: Arc<MessageBus>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        self.running.store(true, Ordering::Relaxed);
        *self.bot_user_id.lock().await = self.bot_user_id().await;
        let mut outbox = self.bus_outbox();

        while self.running.load(Ordering::Relaxed) {
            let Some(socket_url) = self.open_socket_url().await else {
                tracing::warn!("the slack socket could not be opened; retrying");
                if wait_or_stop(&mut shutdown, Duration::from_secs(3)).await {
                    return;
                }
                continue;
            };
            let Ok((ws, _)) = tokio_tungstenite::connect_async(&socket_url).await else {
                tracing::warn!("the slack socket could not be reached; retrying");
                if wait_or_stop(&mut shutdown, Duration::from_secs(3)).await {
                    return;
                }
                continue;
            };
            self.session(ws, &mut outbox, &mut shutdown).await;
            if self.running.load(Ordering::Relaxed)
                && wait_or_stop(&mut shutdown, Duration::from_secs(3)).await
            {
                return;
            }
        }
    }

    /// One socket session.
    async fn session(
        &self,
        ws: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        outbox: &mut tokio::sync::broadcast::Receiver<OutboundMessage>,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) {
        let (mut write, mut read) = ws.split();
        loop {
            let next = tokio::select! {
                _ = shutdown.changed() => break,
                delivery = outbox.recv() => {
                    match delivery {
                        Ok(message) => {
                            if message.channel == "slack" && !message.partial {
                                if let Err(err) = self.send(&message).await {
                                    tracing::warn!(error = %err, "the slack reply was refused");
                                }
                            }
                            continue;
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "the slack outbound stream was interrupted");
                            *outbox = self.bus_outbox();
                            continue;
                        }
                    }
                }
                message = read.next() => message,
            };
            let Some(Ok(message)) = next else {
                break;
            };
            match message {
                Message::Text(text) => {
                    let payload: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
                    // Every envelope must be acknowledged. An unacknowledged
                    // one is retried, and the bot answers the same message
                    // three times.
                    if let Some(envelope_id) = payload.get("envelope_id").and_then(Value::as_str) {
                        let ack = json!({"envelope_id": envelope_id}).to_string();
                        if write.send(Message::Text(ack)).await.is_err() {
                            break;
                        }
                    }
                    if payload.get("type").and_then(Value::as_str) != Some("events_api") {
                        continue;
                    }
                    let _ = self.handle_event(&payload).await;
                }
                Message::Ping(data) => {
                    let _ = write.send(Message::Pong(data)).await;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    }

    /// Handles one event envelope.
    async fn handle_event(&self, payload: &Value) -> Result<(), SlackError> {
        let event = payload.get("event").cloned().unwrap_or_else(|| json!({}));
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type != "message" && event_type != "app_mention" {
            return Ok(());
        }
        // A subtype is an edit, a join, a file share — not a message to answer.
        if event.get("subtype").is_some() {
            return Ok(());
        }
        let sender_id = event
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let chat_id = event
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if sender_id.is_empty() || chat_id.is_empty() {
            return Ok(());
        }

        let bot_id = self.bot_user_id.lock().await.clone();
        if let Some(bot_id) = &bot_id {
            if &sender_id == bot_id {
                return Ok(());
            }
            let text = event.get("text").and_then(Value::as_str).unwrap_or("");
            if event_type == "message" && text.contains(&format!("<@{bot_id}>")) {
                // Slack emits both `message` and `app_mention` for a mention.
                // Answering both means answering twice.
                return Ok(());
            }
        }

        let channel_type = event
            .get("channel_type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let is_dm = channel_type == "im";
        let allowed = if is_dm {
            self.config.permits_dm(&sender_id)
        } else {
            self.config.permits_group(&chat_id)
        };
        if !allowed {
            self.issue_pairing_code(&sender_id, &chat_id, is_dm).await;
            return Ok(());
        }

        let raw_text = event
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_dm && !self.should_respond(event_type, raw_text, &chat_id).await {
            return Ok(());
        }
        let text = strip_bot_mention(raw_text, bot_id.as_deref());
        if text.is_empty() {
            return Ok(());
        }

        let thread_ts = event
            .get("thread_ts")
            .and_then(Value::as_str)
            .or_else(|| event.get("ts").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();

        let mut slack_meta = Meta::new();
        if !thread_ts.is_empty() {
            slack_meta.insert("thread_ts".to_string(), Value::String(thread_ts));
        }
        if !channel_type.is_empty() {
            slack_meta.insert("channel_type".to_string(), Value::String(channel_type));
        }
        let mut metadata = Meta::new();
        metadata.insert("slack".to_string(), Value::Object(slack_meta));

        let message = InboundMessage {
            channel: "slack".to_string(),
            sender_id,
            chat_id,
            content: text,
            media: Vec::new(),
            metadata,
            session_key_override: None,
            require_existing_session: false,
        };
        if self.sink.enqueue(message).await.is_err() {
            tracing::warn!("the slack message could not be queued");
        }
        Ok(())
    }

    /// Whether the bot should answer a group message.
    async fn should_respond(&self, event_type: &str, text: &str, chat_id: &str) -> bool {
        match self.config.group.policy.as_str() {
            "open" => true,
            "mention" => {
                if event_type == "app_mention" {
                    return true;
                }
                match self.bot_user_id.lock().await.clone() {
                    Some(bot_id) => text.contains(&format!("<@{bot_id}>")),
                    None => false,
                }
            }
            "allowlist" => self
                .config
                .group
                .allow_from
                .iter()
                .any(|chat| chat == chat_id),
            _ => false,
        }
    }

    /// Gives an unknown sender a pairing code.
    async fn issue_pairing_code(&self, sender_id: &str, chat_id: &str, is_dm: bool) {
        // A pairing code in a group would announce the bot to the whole
        // channel, so only a direct message gets one.
        if !is_dm {
            tracing::warn!(sender_id, "a slack sender is not approved; message dropped");
            return;
        }
        let Some(store) = &self.config.pairing else {
            return;
        };
        match store.generate_code("slack", sender_id, DEFAULT_TTL) {
            Ok(code) => {
                let reply = nanobot_pairing::format_pairing_reply(&code);
                let _ = self
                    .post_api(
                        "chat.postMessage",
                        json!({"channel": chat_id, "text": reply}),
                    )
                    .await;
            }
            Err(err) => {
                tracing::warn!(%err, "the slack pairing code could not be issued");
            }
        }
    }

    /// Sends a reply.
    ///
    /// # Errors
    ///
    /// Returns an error when the API refuses the message.
    pub async fn send(&self, message: &OutboundMessage) -> Result<(), SlackError> {
        let slack_meta = message.metadata.get("slack").and_then(Value::as_object);
        let thread_ts = slack_meta
            .and_then(|meta| meta.get("thread_ts"))
            .and_then(Value::as_str);
        let channel_type = slack_meta
            .and_then(|meta| meta.get("channel_type"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        // A direct message is already its own conversation; a thread there
        // would be a reply to nothing.
        let use_thread = thread_ts.is_some() && channel_type != "im";

        let mut body = json!({
            "channel": message.chat_id,
            "text": message.content,
        });
        if use_thread {
            body["thread_ts"] = Value::String(thread_ts.unwrap_or_default().to_string());
        }
        self.post_api("chat.postMessage", body).await?;
        Ok(())
    }
}

/// Removes the bot's mention from a message.
fn strip_bot_mention(text: &str, bot_id: Option<&str>) -> String {
    match bot_id {
        Some(bot_id) => text.replace(&format!("<@{bot_id}>"), "").trim().to_string(),
        None => text.trim().to_string(),
    }
}

/// Waits, or returns true when the process is shutting down.
async fn wait_or_stop(shutdown: &mut tokio::sync::watch::Receiver<bool>, wait: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(wait) => false,
        _ = shutdown.changed() => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{SlackConfig, strip_bot_mention};

    fn config() -> SlackConfig {
        SlackConfig {
            bot_token: "xoxb".into(),
            app_token: "xapp".into(),
            dm: super::DmPolicy {
                enabled: true,
                policy: "allowlist".into(),
                allow_from: Vec::new(),
            },
            group: super::GroupPolicy {
                policy: "mention".into(),
                allow_from: Vec::new(),
            },
            pairing: None,
        }
    }

    #[test]
    fn an_empty_dm_allow_list_allows_nobody() {
        // The same rule as everywhere else: an allow-list that does not allow
        // anybody is an allow-list.
        assert!(!config().permits_dm("U123"));
    }

    #[test]
    fn a_listed_dm_sender_is_allowed() {
        let mut config = config();
        config.dm.allow_from = vec!["U123".into()];
        assert!(config.permits_dm("U123"));
        assert!(!config.permits_dm("U456"));
    }

    #[test]
    fn a_disabled_dm_is_not_allowed() {
        let mut config = config();
        config.dm.enabled = false;
        config.dm.policy = "open".into();
        assert!(!config.permits_dm("U123"));
    }

    #[test]
    fn an_open_dm_policy_allows_everyone() {
        let mut config = config();
        config.dm.policy = "open".into();
        assert!(config.permits_dm("U123"));
    }

    #[test]
    fn the_mention_is_stripped() {
        assert_eq!(
            strip_bot_mention("hey <@U123> there", Some("U123")),
            "hey  there"
        );
        assert_eq!(strip_bot_mention("  plain  ", None), "plain");
    }
}
