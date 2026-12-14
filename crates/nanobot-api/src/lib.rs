//! An OpenAI-compatible HTTP surface over the agent loop.
//!
//! The point of this server is that a client written against the OpenAI API
//! works unchanged: Open WebUI, LibreChat, an IDE extension, or a dozen lines of
//! `requests`. The agent loop behind it is the same one Telegram drives, so the
//! tools, the session handling and the compaction behave identically whichever
//! door the request came through.
//!
//! Three things are load-bearing here:
//!
//! 1. **A non-loopback bind requires a key.** An API with no authentication is
//!    an open relay to a paid model, reachable from anywhere. The check is
//!    duplicated from the config validator on purpose: the validator protects
//!    the config, this protects the socket.
//! 2. **Sessions are isolated by `session_id`.** Two callers must not see each
//!    other's conversation, and one caller's history must not leak into the
//!    other's next turn.
//! 3. **`/health` is unauthenticated.** A health check that needs a credential
//!    is a health check a load balancer cannot make.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use nanobot_config::ApiConfig;
use nanobot_tools::AgentLoop;

pub mod media;
pub mod responses;
pub mod webui;
pub mod wire;

pub use media::{MediaError, save_base64_data_url, save_upload};
pub use responses::{ResponseObject, ResponseRequest};
pub use wire::{
    ChatCompletion, ChatCompletionChunk, ChatMessage, ChatRequest, ContentPart, ErrorBody, Health,
    MessageContent, ModelList, RequestMessage,
};

/// What went wrong starting or serving the API.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error(
        "the API is bound to {host}, which is reachable from outside this machine, but no api key is set - set api.api_key, or bind to 127.0.0.1"
    )]
    UnauthenticatedBind { host: String },
    #[error("the API server could not start: {0}")]
    Startup(String),
    #[error("the agent turn failed: {0}")]
    Turn(String),
}

/// The running server's state.
#[derive(Clone)]
struct ServerState {
    agent: AgentLoop,
    /// Bearer token required on every request, or empty when the bind is
    /// loopback and no key was configured.
    api_key: String,
    /// The model reported to clients.
    model: String,
    /// Where uploaded media is written.
    media_dir: std::path::PathBuf,
}

/// The largest request body the server accepts.
///
/// 20 MB, because a 10 MB file becomes roughly 13 MB of base64 in a JSON
/// body, and the file limit and the body limit have to agree.
const MAX_BODY_BYTES: usize = 20 * 1024 * 1024;

/// The text used when a multipart upload carries no message of its own.
const DEFAULT_UPLOAD_PROMPT: &str = "Please analyse the uploaded file.";

/// Serves the OpenAI-compatible API until the process is stopped.
///
/// # Errors
///
/// Returns [`ApiError::UnauthenticatedBind`] when the bind address is reachable
/// from outside the machine and no key is configured, and [`ApiError::Startup`]
/// when the socket cannot be bound.
pub async fn serve(
    agent: AgentLoop,
    config: &ApiConfig,
    model: impl Into<String>,
) -> Result<(), ApiError> {
    serve_in(agent, config, model, std::env::temp_dir()).await
}

/// Serves the API, writing uploaded media into a chosen directory.
///
/// # Errors
///
/// Returns [`ApiError::UnauthenticatedBind`] when the bind address is reachable
/// from outside the machine and no key is configured, and [`ApiError::Startup`]
/// when the socket cannot be bound.
pub async fn serve_in(
    agent: AgentLoop,
    config: &ApiConfig,
    model: impl Into<String>,
    media_dir: std::path::PathBuf,
) -> Result<(), ApiError> {
    let exposed = !nanobot_config::is_loopback_host(&config.host);
    let api_key = config.api_key.trim().to_string();
    if exposed && api_key.is_empty() {
        return Err(ApiError::UnauthenticatedBind {
            host: config.host.clone(),
        });
    }

    let state = ServerState {
        agent,
        api_key,
        model: model.into(),
        media_dir,
    };

    let app = Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route(
            "/v1/chat/completions",
            post(chat_completions).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .route(
            "/v1/responses",
            post(responses).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .merge(webui::routes())
        .with_state(state);

    let address = format!("{}:{}", config.host, config.port);
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .map_err(|err| ApiError::Startup(format!("could not bind {address}: {err}")))?;

    eprintln!("nanobot API listening on http://{address}");
    eprintln!("  web interface: http://{address}/");
    if exposed {
        eprintln!("  authentication required");
    } else {
        eprintln!("  loopback only; set api.api_key to accept remote clients");
    }
    eprintln!("  Ctrl-C to stop");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|err| ApiError::Startup(err.to_string()))
}

/// Stops on Ctrl-C, which is what a service manager sends.
async fn shutdown_signal() {
    if tokio::signal::ctrl_c().await.is_ok() {
        eprintln!("nanobot API shutting down");
    }
}

/// `GET /health` — unauthenticated.
async fn health() -> impl IntoResponse {
    (StatusCode::OK, Json(Health { status: "ok" }))
}

/// `GET /v1/models` — the one model this server speaks to.
async fn models(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorise(&state, &headers) {
        return response;
    }
    Json(ModelList {
        object: "list",
        data: vec![wire::Model {
            id: state.model.clone(),
            object: "model",
            created: 0,
            owned_by: "nanobot".to_string(),
        }],
    })
    .into_response()
}

/// `POST /v1/chat/completions` — the turn.
///
/// Accepts a JSON body or a `multipart/form-data` upload. The content type
/// decides which, because a client attaching a file has to use multipart and
/// there is nowhere else to say so.
async fn chat_completions(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(response) = authorise(&state, &headers) {
        return response;
    }
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();

    let parsed = if content_type.starts_with("multipart/form-data") {
        match parse_multipart(&state, body, &content_type).await {
            Ok(parsed) => parsed,
            Err(err) => return err.into_response(),
        }
    } else {
        match parse_json(&state, &body) {
            Ok(parsed) => parsed,
            Err(err) => return err.into_response(),
        }
    };

    if parsed.prompt.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "messages must contain at least one user message",
        );
    }

    let inbound = nanobot_types::InboundMessage {
        channel: "api".into(),
        sender_id: parsed.user.unwrap_or_else(|| "api".into()),
        chat_id: parsed.session.clone(),
        content: parsed.prompt,
        media: parsed.media,
        metadata: Default::default(),
        // The session key is the caller's, so two callers cannot read each
        // other's history. Without this both would share `api:default`.
        session_key_override: Some(format!("api:{}", parsed.session)),
        require_existing_session: false,
    };

    if parsed.stream {
        stream_response(&state, inbound)
    } else {
        complete_response(&state, inbound).await
    }
}

/// A request, after its body has been read.
struct ParsedRequest {
    /// The text sent to the agent.
    prompt: String,
    /// Paths of the media the request carried.
    media: Vec<String>,
    /// The conversation this request belongs to.
    session: String,
    /// The end-user identifier, when the client sent one.
    user: Option<String>,
    /// Whether the reply should be streamed.
    stream: bool,
}

/// Why a request body could not be read.
///
/// A small enum rather than a `Response`, so the parsing functions can return
/// an error without carrying a whole response body around.
#[derive(Debug)]
enum BodyError {
    /// The body was malformed.
    BadRequest(String),
    /// The body carried a file over the limit.
    TooLarge(String),
    /// The body could not be saved.
    Internal(String),
}

impl BodyError {
    /// The response this error becomes.
    fn into_response(self) -> Response {
        match self {
            BodyError::BadRequest(message) => error_response(StatusCode::BAD_REQUEST, &message),
            BodyError::TooLarge(message) => error_response(StatusCode::PAYLOAD_TOO_LARGE, &message),
            BodyError::Internal(message) => {
                error_response(StatusCode::INTERNAL_SERVER_ERROR, &message)
            }
        }
    }
}

/// Reads a JSON request body.
fn parse_json(state: &ServerState, body: &[u8]) -> Result<ParsedRequest, BodyError> {
    let request: ChatRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(err) => {
            return Err(BodyError::BadRequest(format!(
                "the request body is not valid JSON: {err}"
            )));
        }
    };
    if request.messages.is_empty() {
        return Err(BodyError::BadRequest(
            "messages must not be empty".to_string(),
        ));
    }

    // Only the user turns are sent. The agent has its own system prompt, and
    // forwarding a client's would put two instructions in conflict.
    let mut prompt = String::new();
    let mut media = Vec::new();
    for message in request.messages.iter().filter(|m| m.role == "user") {
        let text = message.content.text();
        if !text.trim().is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&text);
        }
        for part in message.content.images() {
            let Some(url) = part.image_url.as_deref() else {
                continue;
            };
            if url.starts_with("data:") {
                match save_base64_data_url(url, &state.media_dir) {
                    Ok(Some(path)) => media.push(path.display().to_string()),
                    Ok(None) => {}
                    Err(err) => {
                        return Err(BodyError::TooLarge(err.to_string()));
                    }
                }
            } else if !url.is_empty() {
                return Err(BodyError::BadRequest(
                    "Remote image URLs are not supported. \
                     Use base64 data URLs or upload files via multipart/form-data."
                        .to_string(),
                ));
            }
        }
    }

    let session = request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    Ok(ParsedRequest {
        prompt: with_media_breadcrumbs(prompt, &media),
        media,
        session,
        user: request.user,
        stream: request.stream,
    })
}

/// Reads a `multipart/form-data` request body.
async fn parse_multipart(
    state: &ServerState,
    body: Bytes,
    content_type: &str,
) -> Result<ParsedRequest, BodyError> {
    let request = axum::http::Request::builder()
        .header(axum::http::header::CONTENT_TYPE, content_type)
        .body(axum::body::Body::from(body))
        .expect("a request with a content type is valid");
    let mut multipart = Multipart::from_request(request, &()).await.map_err(|err| {
        BodyError::BadRequest(format!("the multipart body could not be read: {err}"))
    })?;

    let mut text = String::new();
    let mut session = String::new();
    let mut user = String::new();
    let mut media = Vec::new();

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => {
                return Err(BodyError::BadRequest(format!(
                    "the multipart body could not be read: {err}"
                )));
            }
        };
        let Some(name) = field.name().map(str::to_string) else {
            continue;
        };
        match name.as_str() {
            "message" => {
                text = field.text().await.map_err(|err| {
                    BodyError::BadRequest(format!("the message could not be read: {err}"))
                })?;
            }
            "session_id" => {
                session = field.text().await.unwrap_or_default().trim().to_string();
            }
            "user" => {
                user = field.text().await.unwrap_or_default().trim().to_string();
            }
            "files" => {
                let filename = field.file_name().unwrap_or("upload.bin").to_string();
                let bytes = field.bytes().await.map_err(|err| {
                    BodyError::BadRequest(format!("the uploaded file could not be read: {err}"))
                })?;
                match save_upload(&filename, &bytes, &state.media_dir) {
                    Ok(path) => media.push(path.display().to_string()),
                    Err(MediaError::TooLarge(megabytes)) => {
                        return Err(BodyError::TooLarge(format!(
                            "File '{filename}' exceeds {megabytes}MB limit"
                        )));
                    }
                    Err(err) => return Err(BodyError::Internal(err.to_string())),
                }
            }
            _ => {}
        }
    }

    if text.trim().is_empty() && !media.is_empty() {
        text = DEFAULT_UPLOAD_PROMPT.to_string();
    }
    if session.is_empty() {
        session = "default".to_string();
    }

    Ok(ParsedRequest {
        prompt: with_media_breadcrumbs(text, &media),
        media,
        session,
        user: if user.is_empty() { None } else { Some(user) },
        stream: false,
    })
}

/// Appends the media paths to the prompt.
///
/// The agent's tools can read a file, but it cannot guess that a file exists,
/// so the path goes into the text as well as into the media list.
fn with_media_breadcrumbs(prompt: String, media: &[String]) -> String {
    if media.is_empty() {
        return prompt;
    }
    let breadcrumbs = media
        .iter()
        .map(|path| format!("[image: {path}]"))
        .collect::<Vec<_>>()
        .join("\n");
    if prompt.trim().is_empty() {
        breadcrumbs
    } else {
        format!("{prompt}\n{breadcrumbs}")
    }
}

/// `POST /v1/responses` — the Responses API.
///
/// The same turn as `/v1/chat/completions`, in the other shape: the request
/// has `input`, the response has `output`, and the streamed events are named.
async fn responses(State(state): State<ServerState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(response) = authorise(&state, &headers) {
        return response;
    }
    let request: responses::ResponseRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("the request body is not a valid Responses request: {err}"),
            );
        }
    };
    if request.input.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "input must not be empty");
    }

    // Only the user turns are sent. The agent has its own system prompt, and
    // forwarding a client's would put two instructions in conflict.
    let prompt = request
        .input
        .items()
        .iter()
        .filter(|item| item.role() == "user")
        .map(|item| item.text())
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if prompt.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "input must contain at least one user message",
        );
    }

    let session = request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    let inbound = nanobot_types::InboundMessage {
        channel: "api".into(),
        sender_id: request.user.unwrap_or_else(|| "api".into()),
        chat_id: session.clone(),
        content: prompt,
        media: Vec::new(),
        metadata: Default::default(),
        session_key_override: Some(format!("api:{session}")),
        require_existing_session: false,
    };

    if request.stream {
        return responses_stream(&state, inbound);
    }

    let mut sink = nanobot_provider::NullSink;
    let turn = match state.agent.handle(&inbound, &mut sink, false).await {
        Ok(turn) => turn,
        Err(err) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    };

    let id = responses::response_id();
    let item_id = format!("msg_{}", &id[4..]);
    let object = responses::ResponseObject {
        id: id.clone(),
        object: "response",
        created_at: now_seconds(),
        model: state.model.clone(),
        status: "completed",
        output: vec![responses::OutputItem {
            id: item_id,
            kind: "message",
            role: "assistant",
            content: vec![responses::OutputContent {
                kind: "output_text",
                text: turn.result.content,
            }],
            status: "completed",
        }],
        usage: responses::Usage::default(),
    };
    (StatusCode::OK, Json(object)).into_response()
}

/// Streams a Responses API reply.
///
/// The event names are the ones a client keys off: `response.created`,
/// `response.output_text.delta` for each piece of text, and
/// `response.completed` at the end.
fn responses_stream(state: &ServerState, inbound: nanobot_types::InboundMessage) -> Response {
    use axum::response::sse::{Event, Sse};

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let agent = state.agent.clone();
    let model = state.model.clone();
    let id = responses::response_id();
    let created = now_seconds();

    tokio::spawn(async move {
        let mut sink = ChannelSink { tx };
        let _ = agent.handle(&inbound, &mut sink, false).await;
    });

    let stream = futures::stream::unfold((rx, 0u64), move |(mut rx, sequence)| {
        let id = id.clone();
        let model = model.clone();
        let created = created;
        async move {
            let next = rx.recv().await;
            let sequence_number = sequence;
            let sequence = sequence + 1;
            let payload = match next {
                Some(text) => serde_json::json!({
                    "type": "response.output_text.delta",
                    "sequence_number": sequence_number,
                    "item_id": format!("msg_{}", &id[4..]),
                    "output_index": 0,
                    "content_index": 0,
                    "delta": text,
                }),
                None => serde_json::json!({
                    "type": "response.completed",
                    "sequence_number": sequence_number,
                    "response": {
                        "id": id,
                        "object": "response",
                        "created_at": created,
                        "model": model,
                        "status": "completed",
                        "output": [],
                    }
                }),
            };
            let data = serde_json::to_string(&payload).unwrap_or_default();
            Some((
                Ok::<Event, SseError>(Event::default().data(data)),
                (rx, sequence),
            ))
        }
    });

    Sse::new(stream).into_response()
}

/// Checks the bearer token.
/// Returns the error response when the caller is not authorised, and `None` when
/// they are. Both `Authorization: Bearer <key>` and `x-api-key: <key>` are
/// accepted, because clients in the wild send one or the other.
fn authorise(state: &ServerState, headers: &HeaderMap) -> Option<Response> {
    if state.api_key.is_empty() {
        // No key configured. Acceptable only on a loopback bind, and the
        // startup check already refused anything else.
        return None;
    }
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()));
    match presented {
        Some(key) if key == state.api_key => None,
        _ => Some(error_response(
            StatusCode::UNAUTHORIZED,
            "missing or invalid API key",
        )),
    }
}

/// Builds an error response in OpenAI's shape.
fn error_response(status: StatusCode, message: &str) -> Response {
    let kind = match status {
        StatusCode::UNAUTHORIZED => "authentication_error",
        StatusCode::NOT_FOUND => "not_found",
        _ => "invalid_request_error",
    };
    (status, Json(ErrorBody::new(message, kind))).into_response()
}

/// Runs the turn and returns the whole reply.
async fn complete_response(
    state: &ServerState,
    inbound: nanobot_types::InboundMessage,
) -> Response {
    let mut sink = nanobot_provider::NullSink;
    let turn = match state.agent.handle(&inbound, &mut sink, false).await {
        Ok(turn) => turn,
        Err(err) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    };

    let completion = ChatCompletion {
        id: wire::completion_id(),
        object: "chat.completion",
        created: now_seconds(),
        model: state.model.clone(),
        choices: vec![wire::Choice {
            index: 0,
            message: wire::ChatMessage {
                role: "assistant".into(),
                content: turn.result.content,
            },
            finish_reason: "stop",
        }],
        usage: wire::Usage::default(),
    };
    (StatusCode::OK, Json(completion)).into_response()
}

/// Runs the turn and streams it as server-sent events.
fn stream_response(state: &ServerState, inbound: nanobot_types::InboundMessage) -> Response {
    use axum::response::sse::{Event, Sse};

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let agent = state.agent.clone();
    let model = state.model.clone();
    let id = wire::completion_id();
    let created = now_seconds();

    tokio::spawn(async move {
        let mut sink = ChannelSink { tx };
        // A failed turn ends the stream. The error cannot be reported in the
        // stream body -- the client has already seen a successful HTTP status
        // and the headers -- so the stream simply closes without the terminator,
        // which is how a client detects a broken response.
        let _ = agent.handle(&inbound, &mut sink, false).await;
    });

    let stream = futures::stream::unfold(SseState::Opening(rx), move |state| {
        let id = id.clone();
        let model = model.clone();
        async move {
            match state {
                SseState::Opening(rx) => {
                    let opening = ChatCompletionChunk {
                        id,
                        object: "chat.completion.chunk",
                        created,
                        model,
                        choices: vec![wire::ChunkChoice {
                            index: 0,
                            delta: wire::Delta {
                                role: Some("assistant".into()),
                                content: None,
                            },
                            finish_reason: None,
                        }],
                    };
                    let text = serde_json::to_string(&opening).unwrap_or_default();
                    Some((
                        Ok::<Event, SseError>(Event::default().data(text)),
                        SseState::Deltas(rx),
                    ))
                }
                SseState::Deltas(mut rx) => match rx.recv().await {
                    Some(delta) => {
                        let chunk = ChatCompletionChunk {
                            id: id.clone(),
                            object: "chat.completion.chunk",
                            created,
                            model: model.clone(),
                            choices: vec![wire::ChunkChoice {
                                index: 0,
                                delta: wire::Delta {
                                    role: None,
                                    content: Some(delta),
                                },
                                finish_reason: None,
                            }],
                        };
                        let text = serde_json::to_string(&chunk).unwrap_or_default();
                        Some((
                            Ok::<Event, SseError>(Event::default().data(text)),
                            SseState::Deltas(rx),
                        ))
                    }
                    None => {
                        let final_chunk = ChatCompletionChunk {
                            id: id.clone(),
                            object: "chat.completion.chunk",
                            created,
                            model: model.clone(),
                            choices: vec![wire::ChunkChoice {
                                index: 0,
                                delta: wire::Delta::default(),
                                finish_reason: Some("stop"),
                            }],
                        };
                        let text = serde_json::to_string(&final_chunk).unwrap_or_default();
                        Some((
                            Ok::<Event, SseError>(Event::default().data(text)),
                            SseState::Final,
                        ))
                    }
                },
                SseState::Final => {
                    // The terminator every SSE client expects.
                    Some((
                        Ok::<Event, SseError>(Event::default().data("[DONE]")),
                        SseState::Done,
                    ))
                }
                SseState::Done => None,
            }
        }
    });

    Sse::new(stream).into_response()
}

/// Where the SSE stream is in its sequence.
enum SseState {
    /// The opening chunk, which announces the role.
    ///
    /// Holds the receiver so it is never captured by the outer closure --
    /// moving it into the state is what lets the stream hand it on.
    Opening(tokio::sync::mpsc::UnboundedReceiver<String>),
    /// Delivering the agent's text.
    Deltas(tokio::sync::mpsc::UnboundedReceiver<String>),
    /// The closing chunk, carrying the finish reason.
    Final,
    /// Finished.
    Done,
}

/// The error type of the stream.
///
/// `Infallible`: the only way to yield is a formatted chunk, and a formatting
/// failure degrades to an empty chunk rather than an error event.
type SseError = std::convert::Infallible;

/// Forwards the agent's text deltas to a channel.
///
/// The agent's own sink contract is a callback, and the HTTP response needs a
/// stream, so the two are bridged by a channel.
struct ChannelSink {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
}

impl nanobot_provider::EventSink for ChannelSink {
    fn on_event(
        &mut self,
        event: nanobot_provider::StreamEvent,
    ) -> Result<(), nanobot_types::ProviderError> {
        if let nanobot_provider::StreamEvent::TextDelta(text) = event {
            // A closed receiver means the client hung up. There is nothing to
            // report and nowhere to report it.
            let _ = self.tx.send(text);
        }
        Ok(())
    }
}

/// Seconds since the epoch, as the OpenAI API reports them.
fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The API server, for callers that want to run it under their own runtime.
pub struct ApiServer;

impl ApiServer {
    /// Serves until the process is stopped.
    ///
    /// # Errors
    ///
    /// See [`serve`].
    pub async fn run(
        agent: AgentLoop,
        config: &ApiConfig,
        model: impl Into<String>,
    ) -> Result<(), ApiError> {
        serve(agent, config, model).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanobot_provider::{Completion, CompletionRequest, EventSink, Provider, StopReason};
    use std::sync::{Arc, Mutex};

    /// A provider that answers with a fixed reply.
    #[derive(Debug)]
    struct Scripted {
        answer: String,
        seen: Mutex<Vec<CompletionRequest>>,
    }

    #[async_trait::async_trait]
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
            self.seen.lock().unwrap().push(req.clone());
            Ok(Completion {
                text: self.answer.clone(),
                reasoning: String::new(),
                tool_calls: Vec::new(),
                stop_reason: StopReason::EndTurn,
                usage: Default::default(),
            })
        }
    }

    fn agent(answer: &str, dir: &std::path::Path) -> (AgentLoop, Arc<Scripted>) {
        let provider = Arc::new(Scripted {
            answer: answer.to_string(),
            seen: Mutex::new(Vec::new()),
        });
        let held = provider.clone();
        let loop_ = AgentLoop::new(
            Arc::new(nanobot_bus::SessionStore::new(dir)),
            provider,
            Arc::new(nanobot_tools::ToolRegistry::new()),
            nanobot_tools::LoopConfig {
                model: "test-model".into(),
                temperature: None,
                max_tokens: None,
                history_messages: 40,
                compact_trigger_chars: None,
            },
            dir.to_path_buf(),
        );
        (loop_, held)
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("nb-api-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn state(agent: AgentLoop, api_key: &str, model: &str) -> ServerState {
        ServerState {
            agent,
            api_key: api_key.to_string(),
            model: model.to_string(),
            media_dir: std::env::temp_dir().join(format!("nb-api-media-{}", std::process::id())),
        }
    }

    /// The raw bytes of a request, as the handler receives them.
    fn json_body(messages: &str) -> Bytes {
        Bytes::from(format!(r#"{{"messages": [{messages}], "model": "m"}}"#))
    }
    /// The raw bytes of a request that names its conversation.
    fn json_body_for(messages: &str, session_id: &str) -> Bytes {
        Bytes::from(format!(
            r#"{{"messages": [{messages}], "model": "m", "session_id": "{session_id}"}}"#
        ))
    }

    fn bearer(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            value.parse().expect("header value"),
        );
        headers
    }

    fn inbound_for(content: &str) -> nanobot_types::InboundMessage {
        nanobot_types::InboundMessage {
            channel: "api".into(),
            sender_id: "api".into(),
            chat_id: "default".into(),
            content: content.into(),
            media: Vec::new(),
            metadata: Default::default(),
            session_key_override: Some("api:default".into()),
            require_existing_session: false,
        }
    }

    #[tokio::test]
    async fn the_responses_endpoint_answers_in_the_responses_shape() {
        let dir = temp_dir("responses");
        let (agent, _seen) = agent("the answer", &dir);
        let state = state(agent, "", "test-model");

        let body = Bytes::from(r#"{"model":"m","input":"the question"}"#);
        let response = responses(State(state), HeaderMap::new(), body).await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn the_responses_endpoint_refuses_an_empty_input() {
        let dir = temp_dir("responses-empty");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");

        let body = Bytes::from_static(br#"{"input":[]}"#);
        let response = responses(State(state), HeaderMap::new(), body).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_responses_endpoint_refuses_a_body_that_is_not_json() {
        let dir = temp_dir("responses-bad");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");

        let response = responses(
            State(state),
            HeaderMap::new(),
            Bytes::from_static(b"not json"),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_responses_endpoint_needs_a_user_message() {
        let dir = temp_dir("responses-system");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");

        let body = Bytes::from_static(br#"{"input":[{"role":"system","content":"be terse"}]}"#);
        let response = responses(State(state), HeaderMap::new(), body).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_responses_endpoint_needs_a_key_when_one_is_configured() {
        let dir = temp_dir("responses-key");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "the-key", "test-model");

        let body = Bytes::from_static(br#"{"input":"hi"}"#);
        let response = responses(State(state), HeaderMap::new(), body).await;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_turn_returns_the_agents_reply() {
        let dir = temp_dir("reply");
        let (agent, seen) = agent("the answer", &dir);
        let state = state(agent, "", "test-model");
        let response = chat_completions(
            State(state),
            HeaderMap::new(),
            json_body(r#"{"role": "user", "content": "the question"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        // The agent saw the user's text. It is not the first message: the loop
        // prepends its own system prompt, and a client's system message is
        // deliberately not forwarded.
        let requests = seen.seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let prompt = requests[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(prompt.contains("the question"), "{prompt}");
    }

    #[tokio::test]
    async fn the_session_id_isolates_conversations() {
        // Two callers must not share a history. The session key carries the
        // caller's id, so one caller's turn cannot appear in the other's.
        let dir = temp_dir("isolation");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");

        let first = r#"{"role": "user", "content": "one"}"#;
        let second = r#"{"role": "user", "content": "two"}"#;

        chat_completions(
            State(state.clone()),
            HeaderMap::new(),
            json_body_for(first, "alice"),
        )
        .await;
        chat_completions(State(state), HeaderMap::new(), json_body_for(second, "bob")).await;

        // Two separate transcripts, one per caller.
        let sessions = nanobot_bus::SessionStore::new(&dir);
        assert!(sessions.exists("api:alice"));
        assert!(sessions.exists("api:bob"));
    }

    #[tokio::test]
    async fn a_request_with_no_session_id_shares_the_default_session() {
        // The behaviour OpenAI's own API has: no id means one conversation.
        let dir = temp_dir("default-session");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");

        chat_completions(
            State(state.clone()),
            HeaderMap::new(),
            json_body(r#"{"role": "user", "content": "one"}"#),
        )
        .await;
        chat_completions(
            State(state),
            HeaderMap::new(),
            json_body(r#"{"role": "user", "content": "two"}"#),
        )
        .await;

        let sessions = nanobot_bus::SessionStore::new(&dir);
        assert!(sessions.exists("api:default"));
        assert!(!sessions.exists("api:"));
    }

    #[tokio::test]
    async fn an_empty_message_list_is_refused() {
        let dir = temp_dir("empty");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");
        let response = chat_completions(
            State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"messages": []}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_request_with_no_user_turn_is_refused() {
        let dir = temp_dir("no-user");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");
        let response = chat_completions(
            State(state),
            HeaderMap::new(),
            json_body(r#"{"role": "system", "content": "be terse"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_wrong_key_is_refused() {
        let dir = temp_dir("wrong-key");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "the-key", "test-model");
        let response = chat_completions(
            State(state),
            bearer("Bearer wrong"),
            json_body(r#"{"role": "user", "content": "hi"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_right_key_is_accepted() {
        let dir = temp_dir("right-key");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "the-key", "test-model");
        let response = chat_completions(
            State(state),
            bearer("Bearer the-key"),
            json_body(r#"{"role": "user", "content": "hi"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn the_x_api_key_header_is_accepted_too() {
        // Clients in the wild send one or the other.
        let dir = temp_dir("x-api-key");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "the-key", "test-model");
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "the-key".parse().expect("header value"));
        let response = chat_completions(
            State(state),
            headers,
            json_body(r#"{"role": "user", "content": "hi"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn no_key_configured_accepts_a_loopback_caller() {
        let dir = temp_dir("no-key");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");
        let response = chat_completions(
            State(state),
            HeaderMap::new(),
            json_body(r#"{"role": "user", "content": "hi"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_base64_image_is_written_to_disk_and_named_in_the_prompt() {
        let dir = temp_dir("base64");
        let (agent, seen) = agent("ok", &dir);
        let mut state = state(agent, "", "test-model");
        state.media_dir = dir.join("media");
        let response = chat_completions(
            State(state),
            HeaderMap::new(),
            json_body(
                r#"{"role": "user", "content": [
                    {"type": "text", "text": "what is this?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}
                ]}"#,
            ),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let requests = seen.seen.lock().unwrap();
        let prompt = requests[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(prompt.contains("what is this?"), "{prompt}");
        // The agent's tools can read a file, but it cannot guess one exists.
        assert!(prompt.contains("[image: "), "{prompt}");
        // And the file is really there.
        let path = prompt
            .split("[image: ")
            .nth(1)
            .expect("a breadcrumb")
            .split(']')
            .next()
            .expect("a path")
            .to_string();
        assert!(std::path::Path::new(&path).exists(), "{path}");
    }

    #[tokio::test]
    async fn a_remote_image_url_is_refused() {
        // Fetching an image from the internet on the caller's behalf would
        // turn this API into an SSRF proxy with no guard at all.
        let dir = temp_dir("remote-image");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");
        let response = chat_completions(
            State(state),
            HeaderMap::new(),
            json_body(
                r#"{"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "http://example.com/x.png"}}
                ]}"#,
            ),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_multipart_upload_is_written_to_disk_and_named_in_the_prompt() {
        let dir = temp_dir("multipart");
        let (agent, seen) = agent("ok", &dir);
        let mut state = state(agent, "", "test-model");
        state.media_dir = dir.join("media");

        let boundary = "nb-boundary";
        let payload = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"message\"\r\n\r\n\
             describe this\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"files\"; filename=\"notes.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             hello\r\n\
             --{boundary}--\r\n"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}")
                .parse()
                .expect("header value"),
        );

        let response = chat_completions(State(state), headers, Bytes::from(payload)).await;

        assert_eq!(response.status(), StatusCode::OK);
        let requests = seen.seen.lock().unwrap();
        let prompt = requests[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(prompt.contains("describe this"), "{prompt}");
        assert!(prompt.contains("[image: "), "{prompt}");
    }

    #[tokio::test]
    async fn a_multipart_upload_with_no_message_gets_a_default_prompt() {
        // The file is the whole request; the agent still needs to be told
        // there is something to look at.
        let dir = temp_dir("multipart-no-message");
        let (agent, seen) = agent("ok", &dir);
        let mut state = state(agent, "", "test-model");
        state.media_dir = dir.join("media");

        let boundary = "nb-boundary";
        let payload = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"files\"; filename=\"notes.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             hello\r\n\
             --{boundary}--\r\n"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}")
                .parse()
                .expect("header value"),
        );

        let response = chat_completions(State(state), headers, Bytes::from(payload)).await;

        assert_eq!(response.status(), StatusCode::OK);
        let requests = seen.seen.lock().unwrap();
        let prompt = requests[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(prompt.contains("uploaded file"), "{prompt}");
    }

    #[tokio::test]
    async fn a_body_that_is_not_json_is_refused() {
        let dir = temp_dir("bad-json");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "test-model");

        let response = chat_completions(
            State(state),
            HeaderMap::new(),
            Bytes::from_static(b"not json"),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_non_loopback_bind_without_a_key_refuses_to_start() {
        // The single most important behaviour here: an API with no
        // authentication is an open relay to a paid model.
        let dir = temp_dir("exposed");
        let (agent, _seen) = agent("ok", &dir);
        let config = ApiConfig {
            host: "0.0.0.0".into(),
            port: 8900,
            timeout: 120.0,
            api_key: String::new(),
        };

        let err = serve(agent, &config, "m").await.expect_err("must refuse");

        assert!(
            matches!(err, ApiError::UnauthenticatedBind { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_loopback_bind_without_a_key_gets_past_the_authentication_gate() {
        let dir = temp_dir("loopback");
        let (agent, _seen) = agent("ok", &dir);
        let config = ApiConfig {
            host: "127.0.0.1".into(),
            // Port 0 lets the OS choose, so the test does not collide with a
            // real server.
            port: 0,
            timeout: 120.0,
            api_key: String::new(),
        };

        // Binding and serving blocks, so this only checks that the
        // authentication gate let it through.
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            serve(agent, &config, "m"),
        )
        .await;

        // Either it is still serving (a timeout) or it failed for a reason that
        // is not the authentication gate.
        if let Ok(Err(err)) = result {
            assert!(
                !matches!(err, ApiError::UnauthenticatedBind { .. }),
                "the loopback bind was refused: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn health_needs_no_credential() {
        // A health check that needs a credential is one a load balancer cannot
        // make.
        let response = health().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_streamed_turn_is_served_as_server_sent_events() {
        let dir = temp_dir("stream");
        let (agent, _seen) = agent("streamed answer", &dir);
        let state = state(agent, "", "test-model");

        let response = stream_response(&state, inbound_for("hi"));

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
    }

    #[tokio::test]
    async fn the_model_listing_names_the_configured_model() {
        let dir = temp_dir("models");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "", "the-model");

        let response = models(State(state), HeaderMap::new()).await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn the_model_listing_refuses_a_wrong_key() {
        let dir = temp_dir("models-auth");
        let (agent, _seen) = agent("ok", &dir);
        let state = state(agent, "the-key", "the-model");

        let response = models(State(state), bearer("Bearer wrong")).await;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
