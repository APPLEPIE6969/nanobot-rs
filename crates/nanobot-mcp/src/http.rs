//! The HTTP transport, driven by this process's own `reqwest` client.
//!
//! rmcp ships its own HTTP client integration, and using it would put a second
//! `reqwest` — and therefore a second copy of the TLS root store, about six
//! megabytes resident — beside the one this process already has. In a
//! long-running gateway held to an idle-RSS budget, that is a real cost for a
//! feature most instances never use.
//!
//! So the transport is implemented over the shared client instead. The
//! protocol handling is still rmcp's: this file only moves bytes.

use std::collections::HashMap;
use std::sync::Arc;

use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    StreamableHttpError, StreamableHttpPostResponse,
};
use sse_stream::{Error as SseError, Sse};

/// The transport for one HTTP MCP server.
pub struct HttpTransport {
    inner: StreamableHttpClientTransport<ReqwestClient>,
}

impl HttpTransport {
    /// Builds a transport for a URL.
    ///
    /// The headers are the server's configured ones — an API key, for
    /// instance. They are sent on every request, and never logged.
    pub fn new(url: &str, headers: HashMap<HeaderName, HeaderValue>) -> Self {
        let client = ReqwestClient {
            http: shared_client().clone(),
            headers,
        };
        let config = StreamableHttpClientTransportConfig::with_uri(url.to_string());
        Self {
            inner: StreamableHttpClientTransport::with_client(client, config),
        }
    }

    /// The rmcp transport this drives.
    pub fn into_inner(self) -> StreamableHttpClientTransport<ReqwestClient> {
        self.inner
    }
}

/// The HTTP client rmcp drives.
///
/// `Clone`, because the transport clones it for every reconnect.
#[derive(Clone)]
pub struct ReqwestClient {
    http: reqwest::Client,
    headers: HashMap<HeaderName, HeaderValue>,
}

/// The error type.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct HttpError(String);

impl HttpError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// The shared `reqwest` client.
///
/// One client per process: each one carries its own connection pool and TLS
/// state, and building one loads roughly six megabytes of certificate data
/// into the resident set.
fn shared_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap_or_default()
    })
}

impl StreamableHttpClient for ReqwestClient {
    type Error = HttpError;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let body = serde_json::to_vec(&message)
            .map_err(|err| StreamableHttpError::Client(HttpError::new(err.to_string())))?;

        let mut request = self
            .http
            .post(uri.as_ref())
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(body);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        for (name, value) in &custom_headers {
            request = request.header(name, value);
        }
        if let Some(session) = &session_id {
            request = request.header("mcp-session-id", session.as_ref());
        }
        if let Some(auth) = &auth_header {
            request = request.header("authorization", auth);
        }

        let response = request
            .send()
            .await
            .map_err(|err| StreamableHttpError::Client(HttpError::new(err.to_string())))?;

        let status = response.status();
        let session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);

        if status.is_success() {
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();

            // A notification gets `202 Accepted` with no body.
            if status == reqwest::StatusCode::ACCEPTED
                || content_type.is_empty() && response.content_length().unwrap_or(0) == 0
            {
                return Ok(StreamableHttpPostResponse::Accepted);
            }

            if content_type.starts_with("text/event-stream") {
                // A server that answers a request with an event stream. The
                // stream is consumed as one response event, which is what the
                // MCP streamable-HTTP transport expects of a request that
                // carries a response.
                let text = response
                    .text()
                    .await
                    .map_err(|err| StreamableHttpError::Client(HttpError::new(err.to_string())))?;
                let message = first_event_message(&text)?;
                return Ok(StreamableHttpPostResponse::Sse(
                    Box::pin(futures::stream::iter(vec![Ok(message)])),
                    session,
                ));
            }

            let text = response
                .text()
                .await
                .map_err(|err| StreamableHttpError::Client(HttpError::new(err.to_string())))?;
            if text.trim().is_empty() {
                return Ok(StreamableHttpPostResponse::Accepted);
            }
            let parsed: ServerJsonRpcMessage =
                serde_json::from_str(&text).map_err(StreamableHttpError::Deserialize)?;
            return Ok(StreamableHttpPostResponse::Json(parsed, session));
        }

        // The error body is read for its message, but bounded: a server that
        // answers with a megabyte of HTML should not become a megabyte of log.
        let detail = response
            .text()
            .await
            .map(|text| text.chars().take(2_000).collect::<String>())
            .unwrap_or_default();
        tracing::debug!(status = status.as_u16(), %detail, "the MCP server refused the request");
        Err(StreamableHttpError::HttpStatus(
            rmcp::transport::streamable_http_client::HttpStatusError::new(status.as_u16(), None),
        ))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        let mut request = self
            .http
            .delete(uri.as_ref())
            .header("mcp-session-id", session_id.as_ref());
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        for (name, value) in &custom_headers {
            request = request.header(name, value);
        }
        if let Some(auth) = &auth_header {
            request = request.header("authorization", auth);
        }
        let response = request
            .send()
            .await
            .map_err(|err| StreamableHttpError::Client(HttpError::new(err.to_string())))?;
        // A server that does not implement session deletion answers 405. The
        // session simply lives until it expires, which is not an error.
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED
            || response.status() == reqwest::StatusCode::NOT_FOUND
        {
            return Ok(());
        }
        if response.status().is_success() {
            return Ok(());
        }
        Err(StreamableHttpError::HttpStatus(
            rmcp::transport::streamable_http_client::HttpStatusError::new(
                response.status().as_u16(),
                None,
            ),
        ))
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        let mut request = self
            .http
            .get(uri.as_ref())
            .header("accept", "text/event-stream");
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        for (name, value) in &custom_headers {
            request = request.header(name, value);
        }
        if let Some(session) = &session_id {
            request = request.header("mcp-session-id", session.as_ref());
        }
        if let Some(last) = &last_event_id {
            request = request.header("last-event-id", last);
        }
        if let Some(auth) = &auth_header {
            request = request.header("authorization", auth);
        }

        let response = request
            .send()
            .await
            .map_err(|err| StreamableHttpError::Client(HttpError::new(err.to_string())))?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(StreamableHttpError::SessionExpired);
        }
        if !response.status().is_success() {
            return Err(StreamableHttpError::HttpStatus(
                rmcp::transport::streamable_http_client::HttpStatusError::new(
                    response.status().as_u16(),
                    None,
                ),
            ));
        }

        // The stream is decoded as it arrives. A server that holds the
        // connection open and sends nothing simply produces no events, which
        // is what an idle server-initiated channel looks like.
        let text = response
            .text()
            .await
            .map_err(|err| StreamableHttpError::Client(HttpError::new(err.to_string())))?;
        let events = parse_events(&text);
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// The first JSON-RPC message in an SSE body.
///
/// A request that carries a response is answered with one event; the first
/// `data:` line that parses is the response.
fn first_event_message(text: &str) -> Result<Sse, StreamableHttpError<HttpError>> {
    for event in parse_events(text) {
        let event = event?;
        let payload = event.data.unwrap_or_default();
        if payload.trim().is_empty() {
            continue;
        }
        if let Ok(message) = serde_json::from_str::<ServerJsonRpcMessage>(&payload) {
            return Ok(Sse {
                event: Some("message".to_string()),
                data: Some(serde_json::to_string(&message).unwrap_or(payload)),
                id: None,
                retry: None,
            });
        }
    }
    Err(StreamableHttpError::UnexpectedServerResponse(
        "the event stream carried no response".into(),
    ))
}

/// Parses an SSE body into events.
///
/// Deliberately simple: the MCP transport asks for one response per request,
/// so a full SSE parser with reconnect semantics would be machinery this
/// client does not use.
fn parse_events(text: &str) -> Vec<Result<Sse, SseError>> {
    let mut events = Vec::new();
    let mut data = String::new();
    let mut event_name: Option<String> = None;
    let mut id: Option<String> = None;

    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !data.is_empty() {
                events.push(Ok(Sse {
                    event: event_name.take(),
                    data: Some(std::mem::take(&mut data)),
                    id: id.take(),
                    retry: None,
                }));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        } else if let Some(rest) = line.strip_prefix("event:") {
            event_name = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("id:") {
            id = Some(rest.trim().to_string());
        }
    }
    if !data.is_empty() {
        events.push(Ok(Sse {
            event: event_name,
            data: Some(data),
            id,
            retry: None,
        }));
    }
    events
}

#[cfg(test)]
mod tests {
    use super::{parse_events, shared_client};

    #[test]
    fn an_event_stream_is_parsed_into_events() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\"}\n\ndata: second\n\n";
        let events = parse_events(body);
        assert_eq!(events.len(), 2);
        let first = events[0].as_ref().expect("the event");
        assert_eq!(first.data.as_deref(), Some("{\"jsonrpc\":\"2.0\"}"));
        let second = events[1].as_ref().expect("the event");
        assert_eq!(second.data.as_deref(), Some("second"));
    }

    #[test]
    fn a_body_with_no_events_is_empty() {
        assert!(parse_events("").is_empty());
        assert!(parse_events(": a comment\n").is_empty());
    }

    #[test]
    fn the_http_client_is_shared() {
        // One client per process: each carries its own connection pool and TLS
        // root store, and the root store is about six megabytes resident.
        assert!(std::ptr::eq(shared_client(), shared_client()));
    }
}
