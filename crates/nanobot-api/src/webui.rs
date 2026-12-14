//! The web interface.
//!
//! A single page, served by the API server, that talks to the same agent
//! loop every other door does. It is deliberately small: one HTML file with
//! no build step, no framework and no assets to keep in sync.
//!
//! What it does:
//!
//! - Lists the conversations on disk, so a conversation from a previous run is
//!   still there.
//! - Shows one conversation's messages.
//! - Sends a message and streams the reply.
//!
//! What it does not do: everything upstream's WebUI does. There are no
//! topics, no pane layouts, no per-turn workspace switching, no apps
//! catalogue. That is the gap `GAPS.md` records, and this is the floor rather
//! than the ceiling.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{ServerState, authorise, error_response};

/// The page itself.
///
/// Embedded in the binary: a WebUI that reads a file from disk is a WebUI
/// that is missing after an upgrade, and the whole point of this one is that
/// it is always there.
pub const PAGE: &str = include_str!("webui.html");

/// The routes the web interface adds.
pub(crate) fn routes() -> Router<ServerState> {
    Router::new()
        .route("/", get(index))
        .route("/v1/webui/sessions", get(sessions))
        .route("/v1/webui/session", get(session_messages))
        .route("/v1/webui/chat", post(chat))
}

/// One conversation in the list.
#[derive(Debug, Serialize)]
pub struct SessionSummary {
    /// The session key.
    pub key: String,
    /// A short title: the first thing the user said.
    pub title: String,
    /// How many turns it holds.
    pub turns: usize,
}

/// The list of conversations.
#[derive(Debug, Serialize)]
pub struct SessionList {
    /// The conversations, most recent first.
    pub sessions: Vec<SessionSummary>,
}

/// One message in a conversation.
#[derive(Debug, Serialize)]
pub struct MessageSummary {
    /// `user`, `assistant` or `tool`.
    pub role: String,
    /// The text.
    pub content: String,
}

/// A conversation's messages.
#[derive(Debug, Serialize)]
pub struct SessionMessages {
    /// The messages, oldest first.
    pub messages: Vec<MessageSummary>,
}

/// The body of a chat request.
#[derive(Debug, Deserialize)]
pub struct ChatRequest {
    /// The conversation the message belongs to.
    #[serde(default)]
    pub session: String,
    /// The message.
    pub message: String,
}

/// `GET /` — the page.
async fn index() -> Response {
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        PAGE,
    )
        .into_response()
}

/// `GET /v1/webui/sessions` — the conversations.
async fn sessions(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorise(&state, &headers) {
        return response;
    }
    let sessions = state
        .agent
        .sessions(50)
        .into_iter()
        .map(|key| {
            let messages = state.agent.messages(&key);
            let title = messages
                .iter()
                .find(|entry| entry.role == "user")
                .map(|entry| {
                    let text = entry.content.trim().replace('\n', " ");
                    if text.chars().count() > 40 {
                        let head: String = text.chars().take(40).collect();
                        format!("{head}…")
                    } else {
                        text
                    }
                })
                .unwrap_or_else(|| key.clone());
            SessionSummary {
                key,
                title,
                turns: messages.len(),
            }
        })
        .collect();
    (StatusCode::OK, Json(SessionList { sessions })).into_response()
}

/// `GET /v1/webui/session?key=…` — one conversation.
async fn session_messages(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Query(query): Query<SessionQuery>,
) -> Response {
    if let Some(response) = authorise(&state, &headers) {
        return response;
    }
    let key = query.key.unwrap_or_default();
    if key.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "the session key is required");
    }
    let messages = state
        .agent
        .messages(&key)
        .into_iter()
        .map(|entry| MessageSummary {
            role: entry.role,
            content: entry.content,
        })
        .collect();
    (StatusCode::OK, Json(SessionMessages { messages })).into_response()
}

/// The query for one conversation.
#[derive(Debug, Deserialize)]
struct SessionQuery {
    /// The session key.
    key: Option<String>,
}

/// `POST /v1/webui/chat` — a turn, streamed.
///
/// The stream is server-sent events with a small vocabulary: `delta` for a
/// piece of the answer, `error` for a failure. It is not the OpenAI chunk
/// shape, because this endpoint is for this page and nothing else.
async fn chat(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = authorise(&state, &headers) {
        return response;
    }
    let request: ChatRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("the request body is not valid JSON: {err}"),
            );
        }
    };
    let message = request.message.trim();
    if message.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "the message is required");
    }
    let session = if request.session.trim().is_empty() {
        "web-default".to_string()
    } else {
        request.session.trim().to_string()
    };

    let inbound = nanobot_types::InboundMessage {
        channel: "webui".into(),
        sender_id: "webui".into(),
        chat_id: session.clone(),
        content: message.to_string(),
        media: Vec::new(),
        metadata: Default::default(),
        // The session key is the caller's, so two browser tabs do not read
        // each other's conversation.
        session_key_override: Some(format!("webui:{session}")),
        require_existing_session: false,
    };

    stream_chat(state, inbound)
}

/// Streams a turn as server-sent events.
fn stream_chat(state: ServerState, inbound: nanobot_types::InboundMessage) -> Response {
    use axum::response::sse::{Event, KeepAlive, Sse};

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let agent = state.agent.clone();
    tokio::spawn(async move {
        let mut sink = WebSink { tx };
        // A failed turn ends the stream. The client has already seen a
        // successful HTTP status, so the failure is reported as an event.
        if let Err(err) = agent.handle(&inbound, &mut sink, false).await {
            let payload = json!({"type": "error", "message": err.to_string()});
            let _ = sink.tx.send(payload.to_string());
        }
    });

    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|text| {
            (
                Ok::<Event, std::convert::Infallible>(Event::default().data(text)),
                rx,
            )
        })
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// The sink that turns the agent's deltas into stream events.
struct WebSink {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
}

#[async_trait::async_trait]
impl nanobot_provider::EventSink for WebSink {
    fn on_event(
        &mut self,
        event: nanobot_provider::StreamEvent,
    ) -> Result<(), nanobot_types::ProviderError> {
        match event {
            nanobot_provider::StreamEvent::TextDelta(text) => {
                if text.is_empty() {
                    return Ok(());
                }
                let payload = json!({"type": "delta", "text": text});
                let _ = self.tx.send(payload.to_string());
            }
            nanobot_provider::StreamEvent::ToolCall(call) => {
                let payload = json!({"type": "tool", "name": call.name});
                let _ = self.tx.send(payload.to_string());
            }
            _ => {}
        }
        Ok(())
    }
}
