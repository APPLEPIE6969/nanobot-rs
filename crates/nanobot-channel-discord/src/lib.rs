//! The Discord channel.
//!
//! Discord is two protocols: a Gateway WebSocket that delivers events, and a
//! REST API that sends messages. The Gateway is the awkward half — it needs
//! an identify, a heartbeat, and a reconnect loop — and getting it wrong looks
//! like a channel that silently never receives anything.
//!
//! Ported from `open-vibe/nanobot-rs`, credited in `NOTICE.md`, and adapted to
//! this port's bus, pairing store and shutdown handling.
//!
//! The allow-list follows the same rule as Telegram: **an empty list allows
//! nobody**. A sender who has been paired is allowed, which is how a new chat
//! is added without editing the config.

use std::collections::HashMap;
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

/// The Discord REST API.
pub const API_BASE: &str = "https://discord.com/api/v10";

/// The largest attachment that is downloaded.
///
/// Discord's own limit for a free bot is 8 MiB and 25 MiB for a boosted one;
/// this is the larger of the two, and the download is refused above it rather
/// than filling the disk.
pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// Discord's message length limit.
pub const MESSAGE_LIMIT: usize = 2_000;

/// Why the Discord channel could not be used.
#[derive(Debug, thiserror::Error)]
pub enum DiscordError {
    /// The configuration is missing something the channel cannot run without.
    #[error("discord is not configured: {0}")]
    NotConfigured(String),
    /// The Gateway could not be reached, or the API refused a request.
    #[error("discord transport error: {0}")]
    Transport(String),
}

/// Settings read from `channels.discord`.
#[derive(Debug, Clone)]
pub struct DiscordConfig {
    /// The bot token.
    pub token: String,
    /// The Gateway URL.
    pub gateway_url: String,
    /// Sender ids allowed to talk to the bot.
    ///
    /// Empty means *nobody* is allowed by the list. A paired sender is
    /// allowed too.
    pub allowed_users: Vec<String>,
    /// The Gateway intents.
    pub intents: i64,
    /// The pairing store, when the channel uses one.
    pub pairing: Option<Arc<PairingStore>>,
}

impl DiscordConfig {
    /// Reads the channel section, falling back to `DISCORD_BOT_TOKEN`.
    ///
    /// # Errors
    ///
    /// Fails when no token is configured.
    pub fn from_config(config: &nanobot_config::Config) -> Result<Self, DiscordError> {
        let section = config.channels.channel_section("discord");
        let from_json = |key: &str| -> Option<String> {
            section
                .and_then(|s| s.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let token = std::env::var("DISCORD_BOT_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty())
            .or_else(|| from_json("token"))
            .or_else(|| from_json("botToken"))
            .ok_or_else(|| {
                DiscordError::NotConfigured(
                    "no discord bot token; set DISCORD_BOT_TOKEN or channels.discord.token".into(),
                )
            })?;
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
        let intents = section
            .and_then(|s| s.get("intents"))
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_INTENTS);
        let gateway_url = from_json("gatewayUrl")
            .unwrap_or_else(|| "wss://gateway.discord.gg/?v=10&encoding=json".to_string());
        Ok(Self {
            token,
            gateway_url,
            allowed_users,
            intents,
            pairing: None,
        })
    }

    /// Whether this sender may talk to the bot.
    ///
    /// The order is upstream's: an explicit `*` allows everyone, an exact
    /// entry allows that sender, and a paired sender is allowed.
    ///
    /// An **empty** list allows nobody by itself.
    pub fn permits(&self, sender_id: &str) -> bool {
        if self.allowed_users.iter().any(|user| user == "*") {
            return true;
        }
        if self.allowed_users.iter().any(|user| user == sender_id) {
            return true;
        }
        self.pairing
            .as_ref()
            .map(|store| store.is_approved("discord", sender_id))
            .unwrap_or(false)
    }
}

/// The intents the bot asks for.
///
/// `GUILD_MESSAGES` (512) for guild messages, `DIRECT_MESSAGES` (4096) for
/// DMs, and `MESSAGE_CONTENT` (32768) so the text of a message arrives
/// rather than just its id.
pub const DEFAULT_INTENTS: i64 = 512 | 4096 | 32768;

/// The running channel.
pub struct DiscordChannel {
    config: DiscordConfig,
    sink: InboundSink,
    /// The bus, held so the outbound subscription can be renewed after an
    /// interruption.
    bus: Arc<MessageBus>,
    client: reqwest::Client,
    running: AtomicBool,
    /// The typing indicators, one task per channel.
    typing: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// Where attachments are saved.
    media_dir: std::path::PathBuf,
}

impl DiscordChannel {
    /// Builds the channel.
    ///
    /// # Errors
    ///
    /// Fails when the HTTP client cannot be built.
    pub fn new(
        config: DiscordConfig,
        sink: InboundSink,
        bus: Arc<MessageBus>,
        media_dir: impl Into<std::path::PathBuf>,
    ) -> Result<Self, DiscordError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(70))
            .build()
            .map_err(|err| DiscordError::Transport(err.to_string()))?;
        Ok(Self {
            config,
            sink,
            bus,
            client,
            running: AtomicBool::new(false),
            typing: Mutex::new(HashMap::new()),
            media_dir: media_dir.into(),
        })
    }

    /// A fresh outbound subscription.
    fn bus_outbox(&self) -> tokio::sync::broadcast::Receiver<OutboundMessage> {
        self.bus.subscribe_outbound()
    }

    /// Verifies the token with `GET /users/@me`.
    ///
    /// # Errors
    ///
    /// Fails on a bad token, so a wrong credential is a startup error rather
    /// than a channel that silently never receives anything.
    pub async fn verify(&self) -> Result<String, DiscordError> {
        let value = self
            .get("/users/@me")
            .await?
            .ok_or_else(|| DiscordError::Transport("discord returned no user".into()))?;
        Ok(value
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string())
    }

    /// A REST GET.
    async fn get(&self, path: &str) -> Result<Option<Value>, DiscordError> {
        let url = format!("{API_BASE}{path}");
        let response = self
            .client
            .get(&url)
            .header("Authorization", format!("Bot {}", self.config.token))
            .send()
            .await
            .map_err(|err| DiscordError::Transport(err.to_string()))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(DiscordError::Transport(
                "the discord token was refused".into(),
            ));
        }
        if !response.status().is_success() {
            return Ok(None);
        }
        response
            .json::<Value>()
            .await
            .map(Some)
            .map_err(|err| DiscordError::Transport(err.to_string()))
    }

    /// Connects to the Gateway and forwards messages until shutdown.
    pub async fn run(
        self,
        _bus: Arc<MessageBus>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        self.running.store(true, Ordering::Relaxed);
        // The outbound bus carries every channel's traffic, so the reply
        // handler filters on the target channel.
        let mut outbox = self.bus_outbox();
        while self.running.load(Ordering::Relaxed) {
            let connection = tokio_tungstenite::connect_async(&self.config.gateway_url).await;
            let Ok((ws, _)) = connection else {
                tracing::warn!("the discord gateway could not be reached; retrying");
                if wait_or_stop(&mut shutdown, Duration::from_secs(5)).await {
                    return;
                }
                continue;
            };
            self.session(ws, &mut outbox, &mut shutdown).await;
            if self.running.load(Ordering::Relaxed)
                && wait_or_stop(&mut shutdown, Duration::from_secs(5)).await
            {
                return;
            }
        }
        self.stop_typing_all().await;
    }

    /// One Gateway session.
    async fn session(
        &self,
        ws: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        outbox: &mut tokio::sync::broadcast::Receiver<OutboundMessage>,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) {
        let (mut write, mut read) = ws.split();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if write.send(message).await.is_err() {
                    break;
                }
            }
        });

        let mut heartbeat: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            let next = tokio::select! {
                _ = shutdown.changed() => break,
                delivery = outbox.recv() => {
                    match delivery {
                        Ok(message) => {
                            if message.channel == "discord" && !message.partial {
                                if let Err(err) = self.send(&message).await {
                                    tracing::warn!(error = %err, "the discord reply was refused");
                                }
                            }
                            continue;
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "the discord outbound stream was interrupted");
                            // A closed broadcast returns immediately, and left
                            // unhandled it becomes a tight loop that never
                            // reads the Gateway.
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
            if !message.is_text() {
                continue;
            }
            let Ok(payload) =
                serde_json::from_str::<Value>(&message.into_text().unwrap_or_default())
            else {
                continue;
            };

            let op = payload.get("op").and_then(Value::as_i64).unwrap_or(-1);
            let event = payload.get("t").and_then(Value::as_str).unwrap_or_default();
            match op {
                // Hello: identify, and start the heartbeat.
                10 => {
                    let interval = payload
                        .get("d")
                        .and_then(|d| d.get("heartbeat_interval"))
                        .and_then(Value::as_u64)
                        .unwrap_or(45_000);
                    let identify = json!({
                        "op": 2,
                        "d": {
                            "token": self.config.token,
                            "intents": self.config.intents,
                            "properties": {
                                "os": "nanobot-rs",
                                "browser": "nanobot-rs",
                                "device": "nanobot-rs"
                            }
                        }
                    });
                    if tx.send(Message::Text(identify.to_string())).is_err() {
                        break;
                    }
                    if let Some(task) = heartbeat.take() {
                        task.abort();
                    }
                    let heartbeat_tx = tx.clone();
                    heartbeat = Some(tokio::spawn(async move {
                        let mut ticker =
                            tokio::time::interval(Duration::from_millis(interval.max(1_000)));
                        loop {
                            ticker.tick().await;
                            let ping = json!({"op": 1, "d": null});
                            if heartbeat_tx.send(Message::Text(ping.to_string())).is_err() {
                                break;
                            }
                        }
                    }));
                }
                // Dispatch: a message arrived.
                0 if event == "MESSAGE_CREATE" => {
                    if let Some(data) = payload.get("d") {
                        let _ = self.handle_message_create(data).await;
                    }
                }
                // Reconnect (7) and invalid session (9): the session is over.
                7 | 9 => break,
                _ => {}
            }
        }
        if let Some(task) = heartbeat.take() {
            task.abort();
        }
        writer.abort();
        self.stop_typing_all().await;
    }

    /// Handles one `MESSAGE_CREATE` event.
    async fn handle_message_create(&self, payload: &Value) -> Result<(), DiscordError> {
        let author = payload.get("author").cloned().unwrap_or_else(|| json!({}));
        // A bot's own message comes back over the Gateway. Answering it would
        // be a conversation with itself.
        if author.get("bot").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(());
        }
        let sender_id = author
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let channel_id = payload
            .get("channel_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if sender_id.is_empty() || channel_id.is_empty() {
            return Ok(());
        }

        if !self.config.permits(&sender_id) {
            self.issue_pairing_code(&sender_id, &channel_id).await;
            return Ok(());
        }

        let mut content_parts: Vec<String> = Vec::new();
        if let Some(content) = payload.get("content").and_then(Value::as_str) {
            if !content.is_empty() {
                content_parts.push(content.to_string());
            }
        }
        let media = self.download_attachments(payload, &mut content_parts).await;

        let mut metadata = Meta::new();
        metadata.insert(
            "message_id".to_string(),
            payload.get("id").cloned().unwrap_or(Value::Null),
        );
        metadata.insert(
            "guild_id".to_string(),
            payload.get("guild_id").cloned().unwrap_or(Value::Null),
        );
        metadata.insert(
            "reply_to".to_string(),
            payload
                .get("referenced_message")
                .and_then(|v| v.get("id"))
                .cloned()
                .unwrap_or(Value::Null),
        );

        let message = InboundMessage {
            channel: "discord".to_string(),
            sender_id,
            chat_id: channel_id.clone(),
            content: if content_parts.is_empty() {
                "[empty message]".to_string()
            } else {
                content_parts.join("\n")
            },
            media,
            metadata,
            session_key_override: None,
            require_existing_session: false,
        };
        if self.sink.enqueue(message).await.is_err() {
            tracing::warn!("the discord message could not be queued");
            return Ok(());
        }
        self.start_typing(channel_id).await;
        Ok(())
    }

    /// Gives an unknown sender a pairing code.
    async fn issue_pairing_code(&self, sender_id: &str, channel_id: &str) {
        let Some(store) = &self.config.pairing else {
            return;
        };
        match store.generate_code("discord", sender_id, DEFAULT_TTL) {
            Ok(code) => {
                let reply = nanobot_pairing::format_pairing_reply(&code);
                let _ = self
                    .sink
                    .enqueue(InboundMessage {
                        channel: "discord".to_string(),
                        sender_id: "nanobot".to_string(),
                        chat_id: channel_id.to_string(),
                        content: reply,
                        media: Vec::new(),
                        metadata: Meta::new(),
                        session_key_override: None,
                        require_existing_session: false,
                    })
                    .await;
            }
            Err(err) => {
                tracing::warn!(%err, "the discord pairing code could not be issued");
            }
        }
    }

    /// Downloads the message's attachments.
    async fn download_attachments(
        &self,
        payload: &Value,
        content_parts: &mut Vec<String>,
    ) -> Vec<String> {
        let mut paths = Vec::new();
        let Some(attachments) = payload.get("attachments").and_then(Value::as_array) else {
            return paths;
        };
        let _ = tokio::fs::create_dir_all(&self.media_dir).await;
        for attachment in attachments {
            let url = attachment
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let filename = attachment
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("attachment");
            let size = attachment.get("size").and_then(Value::as_u64).unwrap_or(0);
            if url.is_empty() {
                continue;
            }
            if size > MAX_ATTACHMENT_BYTES {
                content_parts.push(format!("[attachment: {filename} - too large]"));
                continue;
            }
            let id = attachment
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("file");
            let safe_name = filename.replace(['/', '\\'], "_");
            let path = self.media_dir.join(format!("{id}_{safe_name}"));
            let downloaded = self
                .client
                .get(url)
                .send()
                .await
                .ok()
                .filter(|response| response.status().is_success())
                .and_then(|response| futures::executor::block_on(response.bytes()).ok());
            match downloaded {
                Some(bytes) if tokio::fs::write(&path, &bytes).await.is_ok() => {
                    paths.push(path.display().to_string());
                    content_parts.push(format!("[attachment: {}]", path.display()));
                }
                _ => {
                    content_parts.push(format!("[attachment: {filename} - download failed]"));
                }
            }
        }
        paths
    }

    /// Shows the typing indicator until the reply is sent.
    async fn start_typing(&self, channel_id: String) {
        self.stop_typing(&channel_id).await;
        let token = self.config.token.clone();
        let client = self.client.clone();
        let url = format!("{API_BASE}/channels/{channel_id}/typing");
        let task = tokio::spawn(async move {
            loop {
                let _ = client
                    .post(&url)
                    .header("Authorization", format!("Bot {token}"))
                    .send()
                    .await;
                tokio::time::sleep(Duration::from_secs(8)).await;
            }
        });
        self.typing.lock().await.insert(channel_id, task);
    }

    /// Stops one typing indicator.
    async fn stop_typing(&self, channel_id: &str) {
        if let Some(task) = self.typing.lock().await.remove(channel_id) {
            task.abort();
        }
    }

    /// Stops every typing indicator.
    async fn stop_typing_all(&self) {
        let mut typing = self.typing.lock().await;
        for (_, task) in typing.drain() {
            task.abort();
        }
    }

    /// Sends a reply.
    ///
    /// # Errors
    ///
    /// Returns an error when the API refuses the message after its retries.
    pub async fn send(&self, message: &OutboundMessage) -> Result<(), DiscordError> {
        let url = format!("{API_BASE}/channels/{}/messages", message.chat_id);
        let mut payload = json!({"content": message.content});
        if let Some(reply_to) = message.metadata.get("reply_to").and_then(Value::as_str) {
            payload["message_reference"] = json!({"message_id": reply_to});
            payload["allowed_mentions"] = json!({"replied_user": false});
        }

        for attempt in 0..3 {
            let response = self
                .client
                .post(&url)
                .header("Authorization", format!("Bot {}", self.config.token))
                .json(&payload)
                .send()
                .await
                .map_err(|err| DiscordError::Transport(err.to_string()))?;

            if response.status().as_u16() == 429 {
                // Discord says how long to wait, in the body. Waiting less than
                // that just earns another 429.
                let data: Value = response.json().await.unwrap_or_else(|_| json!({}));
                let retry_after = data
                    .get("retry_after")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0);
                tokio::time::sleep(Duration::from_secs_f64(retry_after.clamp(0.1, 30.0))).await;
                continue;
            }
            if response.status().is_success() {
                self.stop_typing(&message.chat_id).await;
                return Ok(());
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        self.stop_typing(&message.chat_id).await;
        Err(DiscordError::Transport(format!(
            "discord refused the message to {}",
            message.chat_id
        )))
    }
}

/// Whether the channel should start.
///
/// Both conditions matter: a disabled channel must not start at all, and an
/// enabled one with no token must fail loudly rather than open a connection
/// that never delivers.
pub fn should_start(config: &nanobot_config::Config) -> bool {
    let section = config.channels.channel_section("discord");
    let enabled = section
        .and_then(|s| s.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let configured = std::env::var("DISCORD_BOT_TOKEN")
        .map(|token| !token.trim().is_empty())
        .unwrap_or(false)
        || section
            .and_then(|s| s.get("token").or_else(|| s.get("botToken")))
            .and_then(Value::as_str)
            .map(|token| !token.trim().is_empty())
            .unwrap_or(false);
    enabled && configured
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
    use super::{DEFAULT_INTENTS, DiscordConfig};
    use nanobot_config::Config;
    use serde_json::json;

    fn config_with(section: serde_json::Value) -> Config {
        let mut config = Config::default();
        config.channels.extra.insert("discord".to_string(), section);
        config
    }

    #[test]
    fn an_empty_allow_list_allows_nobody() {
        // The same rule as Telegram: an allow-list that does not allow
        // anybody is an allow-list.
        let config = DiscordConfig {
            token: "t".into(),
            gateway_url: "wss://example".into(),
            allowed_users: Vec::new(),
            intents: DEFAULT_INTENTS,
            pairing: None,
        };
        assert!(!config.permits("anyone"));
    }

    #[test]
    fn a_star_allows_everyone() {
        let config = DiscordConfig {
            token: "t".into(),
            gateway_url: "wss://example".into(),
            allowed_users: vec!["*".into()],
            intents: DEFAULT_INTENTS,
            pairing: None,
        };
        assert!(config.permits("anyone"));
    }

    #[test]
    fn an_exact_entry_allows_that_sender() {
        let config = DiscordConfig {
            token: "t".into(),
            gateway_url: "wss://example".into(),
            allowed_users: vec!["123".into()],
            intents: DEFAULT_INTENTS,
            pairing: None,
        };
        assert!(config.permits("123"));
        assert!(!config.permits("456"));
    }

    #[test]
    fn the_section_is_read() {
        let config = config_with(json!({
            "token": "abc",
            "allowedUsers": ["1", "2"],
            "intents": 512,
        }));
        let section = config
            .channels
            .channel_section("discord")
            .expect("the section");
        assert_eq!(section.get("token").and_then(|v| v.as_str()), Some("abc"));
        assert_eq!(section.get("intents").and_then(|v| v.as_i64()), Some(512));
    }
}
