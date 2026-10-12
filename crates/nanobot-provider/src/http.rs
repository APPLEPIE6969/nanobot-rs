//! Shared HTTP client construction.
//!
//! Kept separate from the adapters so the "one client per process" rule has a
//! single home and a single test.

use std::time::Duration;

use nanobot_config::ProviderConfig;
use nanobot_types::ProviderError;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};

/// Connect timeout.
///
/// Short on purpose: a hung TCP connect is always a failure, and a long timeout
/// would keep a gateway's outbound slot occupied waiting for it.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Total request timeout when the config does not specify one.
///
/// Callers normally pass `config.api.timeout`; this is the floor used when that
/// value is missing or non-positive.
const MIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum idle gap between chunks of a streaming response.
///
/// A single total timeout is not enough. NVIDIA NIM accepts a request, returns
/// 200, and then can sit silent while its worker pool is saturated — observed as
/// a stall well past the point where the answer was never coming. Without a
/// per-chunk deadline the connection holds a gateway's outbound slot for the
/// full request timeout and then reports a generic timeout, hiding the real
/// cause. Three layers are needed, matching opencode's `headerTimeout`,
/// `chunkTimeout`, and `timeout`:
///
/// - connect: refuse a dead TCP connect fast
/// - chunk: refuse a stalled stream fast
/// - total: bound the whole request
pub const DEFAULT_CHUNK_TIMEOUT: Duration = Duration::from_secs(90);

/// Deadline for the gap between two SSE chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkTimeout(pub Duration);

impl Default for ChunkTimeout {
    fn default() -> Self {
        Self(DEFAULT_CHUNK_TIMEOUT)
    }
}

/// Builds the process-wide client.
///
/// Must be called once per process and the result reused. `reqwest::Client`
/// pools connections and holds TLS state, so one per request would leak
/// steadily under load.
///
/// # Errors
///
/// Returns [`ProviderError::Transport`] if TLS or the client builder fails.
pub fn build_client(timeout: f64) -> Result<Client, ProviderError> {
    let builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs_f64(
            timeout.max(MIN_TIMEOUT.as_secs_f64()),
        ))
        .user_agent(concat!("nanobot-rs/", env!("CARGO_PKG_VERSION")));
    builder
        .build()
        .map_err(|e| ProviderError::Transport(e.to_string()))
}

/// Whether a config looks like it points at Azure, for the auth fallback.
///
/// Only consulted when `authHeader` is unset. A URL or display name containing
/// "azure" is the signal, which is why the explicit field exists.
fn looks_like_azure(config: &ProviderConfig) -> bool {
    config
        .api_base
        .as_deref()
        .unwrap_or_default()
        .contains("azure")
        || config
            .display_name
            .as_deref()
            .unwrap_or_default()
            .contains("azure")
}

/// Applies authentication and configured headers to a request builder.
///
/// `apiKey` is written to the header map only. It is never logged, never placed
/// in a query string, and never included in an error message — see `PLAN.md`
/// §13 and the secret-handling rule in `CLAUDE.md`.
pub fn apply_auth(
    builder: reqwest::RequestBuilder,
    config: &ProviderConfig,
) -> Result<reqwest::RequestBuilder, ProviderError> {
    let mut builder = builder;

    if let Some(key) = config.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
        // Almost every OpenAI-compatible gateway uses a bearer token. Azure
        // OpenAI uses a bare `api-key` header instead, and can be told so
        // explicitly rather than by guessing from the URL.
        let explicit = config
            .auth_header
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty());
        let header_name: HeaderName = match explicit {
            Some(name) => HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                ProviderError::Unconfigured(format!("invalid header name '{name}'"))
            })?,
            // Legacy fallback for configs written before `authHeader` existed.
            None if looks_like_azure(config) => HeaderName::from_static("api-key"),
            None => AUTHORIZATION,
        };
        let mut value = HeaderValue::from_str(key).map_err(|_| {
            // Deliberately does not include the key.
            ProviderError::Unconfigured("apiKey contains characters invalid in a header".into())
        })?;
        // A `Bearer ` prefix belongs only to the Authorization header. Prefixing
        // an `api-key` header makes Azure reject the request.
        if header_name == AUTHORIZATION {
            value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| {
                ProviderError::Unconfigured("apiKey is not a valid bearer token".into())
            })?;
        }
        builder = builder.header(header_name, value);
    }

    if let Some(extra) = &config.extra_headers {
        let mut headers = HeaderMap::new();
        for (name, raw) in extra {
            let text = match raw {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                ProviderError::Unconfigured(format!("invalid header name '{name}'"))
            })?;
            let value = HeaderValue::from_str(&text).map_err(|_| {
                ProviderError::Unconfigured(format!("invalid value for header '{name}'"))
            })?;
            headers.insert(name, value);
        }
        builder = builder.headers(headers);
    }

    if let Some(proxy) = config.proxy.as_deref().filter(|p| !p.trim().is_empty()) {
        // reqwest applies proxies per client, so honouring one here requires the
        // shared client to have been built with it. Validated here and recorded
        // rather than silently ignored; adapters log this once at construction.
        reqwest::Proxy::all(proxy)
            .map_err(|e| ProviderError::Unconfigured(format!("invalid proxy: {e}")))?;
        tracing::debug!("proxy configured; ensure the shared client was built with it");
    }

    Ok(builder)
}

/// Reads `Retry-After` from a response, in seconds.
///
/// Must be called *before* the body is consumed -- `Response::text` takes the
/// response by value, and the headers go with it. Forgetting that reads as
/// "the provider never sent a header", which is exactly the kind of thing that
/// sends you looking for a server-side bug.
///
/// Only the delta-seconds form is parsed. The header also permits an HTTP date,
/// and a chat client gains nothing from parsing it: an absent value falls back
/// to a local backoff, which is no worse than sending nothing at all.
pub fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
}

/// Extracts an error message from a non-2xx body.
///
/// Tries the OpenAI-compatible `error.message` shape first, then falls back to a
/// length-capped raw slice so an HTML error page cannot flood the logs.
pub fn error_message(status: u16, body: &str) -> (String, Option<serde_json::Value>) {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let message = value
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .map(str::to_string);
        if let Some(message) = message {
            return (message, Some(value));
        }
    }
    let snippet: String = body.chars().take(400).collect();
    (format!("HTTP {status}: {snippet}"), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_builds_with_default_timeout() {
        build_client(120.0).expect("client should build");
    }

    #[test]
    fn non_positive_timeout_is_clamped() {
        // A config with `timeout: 0` must not mean "no timeout at all".
        build_client(0.0).expect("client should build with a clamped timeout");
    }

    #[test]
    fn error_message_prefers_structured_field() {
        let (msg, parsed) =
            error_message(429, r#"{"error":{"message":"rate limited","code":429}}"#);
        assert_eq!(msg, "rate limited");
        assert!(parsed.is_some());
    }

    #[test]
    fn error_message_falls_back_to_raw_body() {
        let (msg, parsed) = error_message(502, "<html>Bad Gateway</html>");
        assert!(msg.contains("502"));
        assert!(msg.contains("Bad Gateway"));
        assert!(parsed.is_none());
    }

    #[test]
    fn error_message_caps_a_huge_body() {
        let (msg, _) = error_message(500, &"x".repeat(50_000));
        assert!(
            msg.len() < 1_000,
            "body was not capped: {} chars",
            msg.len()
        );
    }

    #[tokio::test]
    async fn api_key_is_sent_as_bearer_header() {
        let client = build_client(10.0).unwrap();
        let config = ProviderConfig {
            api_key: Some("sk-test-not-real".into()),
            ..Default::default()
        };

        let req = apply_auth(client.get("http://127.0.0.1:1/v1"), &config)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            req.headers().get(AUTHORIZATION).unwrap(),
            "Bearer sk-test-not-real"
        );
    }

    #[tokio::test]
    async fn missing_api_key_sends_no_auth_header() {
        let client = build_client(10.0).unwrap();
        let config = ProviderConfig::default();

        let req = apply_auth(client.get("http://127.0.0.1:1/v1"), &config)
            .unwrap()
            .build()
            .unwrap();
        assert!(req.headers().get(AUTHORIZATION).is_none());
    }

    #[tokio::test]
    async fn invalid_api_key_does_not_leak_into_the_error() {
        let client = build_client(10.0).unwrap();
        // A newline is illegal in a header value; the error must not echo it.
        let config = ProviderConfig {
            api_key: Some("sk-bad\nsk-leaked".into()),
            ..Default::default()
        };

        let message = match apply_auth(client.get("http://127.0.0.1:1/v1"), &config) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected a header error"),
        };
        assert!(
            !message.contains("sk-leaked"),
            "error leaked the key: {message}"
        );
    }

    #[tokio::test]
    async fn extra_headers_are_applied() {
        let client = build_client(10.0).unwrap();
        let config = ProviderConfig {
            extra_headers: Some(
                [(
                    "HTTP-Referer".to_string(),
                    serde_json::json!("https://example.test"),
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        };

        let req = apply_auth(client.get("http://127.0.0.1:1/v1"), &config)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            req.headers().get("http-referer").unwrap(),
            "https://example.test"
        );
    }
}
