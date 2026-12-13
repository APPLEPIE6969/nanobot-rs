//! The web tools: `web_fetch` and `web_search`.
//!
//! Both go through the SSRF guard in `nanobot-security`. The guard resolves
//! the hostname and checks the addresses, and the response's *actual* peer
//! address is checked afterwards — so a name that resolves differently on the
//! second lookup cannot slip through between the check and the fetch.
//!
//! Redirects are followed by hand, one at a time, with each target validated
//! before it is requested. An automatic redirect policy would fetch the next
//! hop before anything had looked at it.
//!
//! Both tools are read-only and safe to batch.

use async_trait::async_trait;
use nanobot_config::{WebFetchConfig, WebSearchConfig};
use nanobot_security::{NetworkError, NetworkPolicy};
use serde_json::{Map, Value};
use std::sync::{Arc, OnceLock};

use crate::html;
use crate::tool::{Tool, ToolResult};

/// The user agent sent with web requests.
///
/// A browser-shaped one, because a large share of the web refuses requests
/// that do not look like they came from a browser.
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// The user agent sent with API requests.
///
/// Honest rather than browser-shaped. Wikimedia's robot policy asks for a
/// descriptive agent with a contact, and answers a browser impersonation with
/// a 429 and a note about automation. A tool that identifies itself is both
/// more likely to be served and easier to reason about when it is not.
const API_USER_AGENT: &str = "nanobot-rs/0.1 (+https://github.com/APPLEPIE6969/nanobot-rs)";

/// How many bytes of a response body are read.
///
/// The cap is on bytes rather than characters because a body is read into
/// memory before it is decoded, and a page is mostly markup.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// How many redirects a fetch follows.
const MAX_REDIRECTS: usize = 5;

/// The endpoint DuckDuckGo's HTML search posts to.
///
/// The GET form of this URL answers with an anti-bot challenge; the POST does
/// not. That is not a design choice, it is what the service does.
const DUCKDUCKGO_ENDPOINT: &str = "https://html.duckduckgo.com/html/";

/// Fetches a URL and extracts its readable content.
pub struct WebFetch {
    policy: NetworkPolicy,
    client: Arc<OnceLock<Result<reqwest::Client, String>>>,
    config: WebFetchConfig,
    user_agent: String,
}

impl WebFetch {
    /// Builds the tool.
    ///
    /// # Errors
    ///
    /// Returns an error when the HTTP client cannot be built.
    pub fn new(policy: NetworkPolicy, config: WebFetchConfig, user_agent: String) -> Self {
        Self::with_client(policy, config, user_agent, Arc::new(OnceLock::new()))
    }

    /// Builds the tool on a shared, lazily-built HTTP client.
    ///
    /// One client, not one per tool: each client carries its own connection
    /// pool and its own copy of the TLS root store, and the idle-RSS budget
    /// does not have room for two of those.
    ///
    /// Lazily, because building it loads the root store — about six megabytes
    /// of resident memory — and a gateway that never fetches anything should
    /// not pay for a web client it will never use.
    pub fn with_client(
        policy: NetworkPolicy,
        config: WebFetchConfig,
        user_agent: String,
        client: Arc<OnceLock<Result<reqwest::Client, String>>>,
    ) -> Self {
        Self {
            policy,
            client,
            config,
            user_agent: if user_agent.trim().is_empty() {
                DEFAULT_USER_AGENT.to_string()
            } else {
                user_agent
            },
        }
    }

    /// The HTTP client, built on first use.
    fn http(&self) -> Result<&reqwest::Client, String> {
        self.client
            .get_or_init(|| {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(std::time::Duration::from_secs(30))
                    .build()
                    .map_err(|err| err.to_string())
            })
            .as_ref()
            .map_err(|err| err.clone())
    }
}

#[async_trait]
impl Tool for WebFetch {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn description(&self) -> &str {
        "Fetch a URL and extract readable content (HTML to text). \
         Output is capped at maxChars (default 50 000). \
         Works for most web pages and docs; may fail on login-walled or JS-heavy sites."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "URL to fetch"
                    },
                    "extractMode": {
                        "type": "string",
                        "enum": ["markdown", "text"],
                        "default": "markdown",
                        "description": "How to extract the page content."
                    },
                    "maxChars": {
                        "type": "integer",
                        "minimum": 100,
                        "description": "Maximum characters to return."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }))
            .expect("web_fetch schema is valid")
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let params = match args.as_object() {
            Some(params) => params.clone(),
            None => Map::new(),
        };
        let raw_url = params
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_matches([' ', '\t', '\r', '\n', '`', '"', '\'']);
        let max_chars = params
            .get("maxChars")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(self.config.max_chars)
            .clamp(100, 1_000_000);

        if raw_url.is_empty() {
            return ToolResult::err("url is required");
        }

        let (body, content_type) = match self.fetch(raw_url).await {
            Ok(found) => found,
            Err(message) => {
                return ToolResult::ok(
                    serde_json::json!({ "error": message, "url": raw_url }).to_string(),
                );
            }
        };

        let text = if content_type.contains("html") || looks_like_html(&body) {
            html::to_text(&body)
        } else {
            body
        };

        let truncated = if text.chars().count() > max_chars {
            let mut out: String = text.chars().take(max_chars).collect();
            out.push_str("\n\n[truncated]");
            out
        } else {
            text
        };

        ToolResult::ok(truncated)
    }
}

impl WebFetch {
    /// Fetches a URL, following redirects one validated hop at a time.
    async fn fetch(&self, raw_url: &str) -> Result<(String, String), String> {
        let mut current = raw_url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let target = self
                .policy
                .resolve_url_target(&current)
                .await
                .map_err(|err| format!("URL validation failed: {err}"))?;

            let response = self
                .http()
                .map_err(|err| format!("fetch failed: {err}"))?
                .get(target.url.clone())
                .header(reqwest::header::USER_AGENT, &self.user_agent)
                .send()
                .await
                .map_err(|err| format!("fetch failed: {err}"))?;

            // The peer address is checked after the connection, not only
            // before it. A name can resolve to a public address during the
            // check and to a private one when the socket is opened; this is
            // the check that closes that window.
            if let Some(peer) = response.remote_addr() {
                if !self.policy.allows_peer(&peer.ip()) {
                    return Err(format!(
                        "URL validation failed: Blocked: {} connects to private/internal address {}",
                        target.host,
                        peer.ip()
                    ));
                }
            }

            let status = response.status();
            if status.is_redirection() {
                let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                    return Err("redirect without a location header".to_string());
                };
                let location = location.to_str().unwrap_or_default().to_string();
                let next = target
                    .url
                    .join(&location)
                    .map_err(|err| format!("invalid redirect target: {err}"))?;
                self.policy
                    .validate_redirect(next.as_str())
                    .await
                    .map_err(|err| format!("Redirect blocked: {err}"))?;
                current = next.to_string();
                continue;
            }

            if !status.is_success() {
                return Err(format!("HTTP {status}"));
            }

            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();

            let bytes = response
                .bytes()
                .await
                .map_err(|err| format!("could not read the response: {err}"))?;
            if bytes.len() > MAX_BODY_BYTES {
                return Err(format!(
                    "the response is larger than {MAX_BODY_BYTES} bytes"
                ));
            }
            let body = String::from_utf8_lossy(&bytes).to_string();
            return Ok((body, content_type));
        }
        Err(format!(
            "Too many redirects: exceeded limit of {MAX_REDIRECTS}"
        ))
    }
}

/// Searches the web using the configured provider.
pub struct WebSearch {
    policy: NetworkPolicy,
    client: Arc<OnceLock<Result<reqwest::Client, String>>>,
    config: WebSearchConfig,
    user_agent: String,
    api_user_agent: String,
}

impl WebSearch {
    /// Builds the tool.
    ///
    /// # Errors
    ///
    /// Returns an error when the HTTP client cannot be built.
    pub fn new(policy: NetworkPolicy, config: WebSearchConfig, user_agent: String) -> Self {
        Self::with_client(policy, config, user_agent, Arc::new(OnceLock::new()))
    }

    /// Builds the tool on a shared, lazily-built HTTP client.
    ///
    /// One client, not one per tool: each client carries its own connection
    /// pool and its own copy of the TLS root store, and the idle-RSS budget
    /// does not have room for two of those.
    ///
    /// Lazily, because building it loads the root store — about six megabytes
    /// of resident memory — and a gateway that never searches for anything
    /// should not pay for a web client it will never use.
    pub fn with_client(
        policy: NetworkPolicy,
        config: WebSearchConfig,
        user_agent: String,
        client: Arc<OnceLock<Result<reqwest::Client, String>>>,
    ) -> Self {
        let configured = user_agent.trim().is_empty();
        Self {
            policy,
            client,
            config,
            user_agent: if configured {
                DEFAULT_USER_AGENT.to_string()
            } else {
                user_agent.clone()
            },
            api_user_agent: if configured {
                API_USER_AGENT.to_string()
            } else {
                user_agent
            },
        }
    }

    /// The HTTP client, built on first use.
    fn http(&self) -> Result<&reqwest::Client, String> {
        self.client
            .get_or_init(|| {
                let timeout = std::time::Duration::from_secs(self.config.timeout.clamp(1, 300));
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(timeout)
                    .build()
                    .map_err(|err| err.to_string())
            })
            .as_ref()
            .map_err(|err| err.clone())
    }
}

#[async_trait]
impl Tool for WebSearch {
    fn name(&self) -> &str {
        "web_search"
    }

    fn description(&self) -> &str {
        "Search the web. Returns titles, URLs, and snippets. \
         count defaults to 5 (max 10). \
         Use web_fetch to read a specific page in full."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query"
                    },
                    "count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 10,
                        "description": "Results (1-10)"
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }))
            .expect("web_search schema is valid")
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let params = match args.as_object() {
            Some(params) => params.clone(),
            None => Map::new(),
        };
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if query.is_empty() {
            return ToolResult::err("query is required");
        }
        let count = params
            .get("count")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(self.config.max_results)
            .clamp(1, 10);

        let provider = self.config.provider.trim().to_lowercase();
        let results = match provider.as_str() {
            "duckduckgo" | "" => self.search_duckduckgo(query, count).await,
            "brave" => self.search_brave(query, count).await,
            "tavily" => self.search_tavily(query, count).await,
            "searxng" => self.search_searxng(query, count).await,
            "wikipedia" => self.search_wikipedia(query, count).await,
            other => Err(format!(
                "unknown search provider '{other}'. Supported: duckduckgo, wikipedia, brave, \
                 tavily, searxng."
            )),
        };

        match results {
            Ok(items) if items.is_empty() => ToolResult::ok(format!("No results for: {query}")),
            Ok(items) => ToolResult::ok(format_results(query, &items, count)),
            Err(message) => ToolResult::err(message),
        }
    }
}

/// One search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    /// The result title.
    pub title: String,
    /// The result URL.
    pub url: String,
    /// A short excerpt.
    pub content: String,
}

impl WebSearch {
    /// Searches DuckDuckGo's HTML endpoint.
    async fn search_duckduckgo(
        &self,
        query: &str,
        count: usize,
    ) -> Result<Vec<SearchResult>, String> {
        let target = self
            .policy
            .resolve_url_target(DUCKDUCKGO_ENDPOINT)
            .await
            .map_err(|err: NetworkError| format!("search endpoint blocked: {err}"))?;

        let response = self
            .http()
            .map_err(|err| format!("DuckDuckGo search failed: {err}"))?
            .post(target.url.clone())
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .form(&[("q", query)])
            .send()
            .await
            .map_err(|err| format!("DuckDuckGo search failed: {err}"))?;

        if let Some(peer) = response.remote_addr() {
            if !self.policy.allows_peer(&peer.ip()) {
                return Err("search endpoint resolved to a private address".to_string());
            }
        }
        if !response.status().is_success() {
            return Err(format!(
                "DuckDuckGo search failed: HTTP {}",
                response.status()
            ));
        }
        let body = response
            .text()
            .await
            .map_err(|err| format!("DuckDuckGo search failed: {err}"))?;

        let results = parse_duckduckgo(&body);
        if results.is_empty() {
            return Err(
                "DuckDuckGo returned no parseable results — it is probably showing an \
                 anti-bot challenge. Set tools.web.search.provider to another provider: \
                 'wikipedia' needs no key, 'brave' and 'tavily' need tools.web.search.apiKey, \
                 and 'searxng' needs tools.web.search.baseUrl."
                    .to_string(),
            );
        }
        Ok(results.into_iter().take(count).collect())
    }

    /// The endpoint to search, for the providers whose endpoint can be moved.
    ///
    /// SearXNG needs this — it is an instance the user runs. For the hosted
    /// providers it overrides the default endpoint, which is useful for a
    /// compatible gateway or a proxy.
    fn endpoint(&self, default: &str) -> String {
        let configured = self.config.base_url.trim();
        if configured.is_empty() {
            default.to_string()
        } else {
            configured.trim_end_matches('/').to_string()
        }
    }

    /// Searches Brave's search API.
    async fn search_brave(&self, query: &str, count: usize) -> Result<Vec<SearchResult>, String> {
        if self.config.api_key.trim().is_empty() {
            return Err("tools.web.search.apiKey is required for the brave provider".to_string());
        }
        let target = self
            .policy
            .resolve_url_target(&self.endpoint("https://api.search.brave.com/res/v1/web/search"))
            .await
            .map_err(|err| format!("search endpoint blocked: {err}"))?;

        let response = self
            .http()
            .map_err(|err| format!("Brave search failed: {err}"))?
            .get(target.url.clone())
            .query(&[("q", query), ("count", count.to_string().as_str())])
            .header("X-Subscription-Token", &self.config.api_key)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, &self.api_user_agent)
            .send()
            .await
            .map_err(|err| format!("Brave search failed: {err}"))?;
        let body = response
            .text()
            .await
            .map_err(|err| format!("Brave search failed: {err}"))?;
        let parsed: Value =
            serde_json::from_str(&body).map_err(|err| format!("Brave search failed: {err}"))?;
        let items: Vec<SearchResult> = parsed
            .get("web")
            .and_then(|web| web.get("results"))
            .and_then(Value::as_array)
            .map(|results| {
                results
                    .iter()
                    .map(|item| SearchResult {
                        title: item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        url: item
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        content: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(items.into_iter().take(count).collect())
    }

    /// Searches Tavily's search API.
    async fn search_tavily(&self, query: &str, count: usize) -> Result<Vec<SearchResult>, String> {
        if self.config.api_key.trim().is_empty() {
            return Err("tools.web.search.apiKey is required for the tavily provider".to_string());
        }
        let target = self
            .policy
            .resolve_url_target(&self.endpoint("https://api.tavily.com/search"))
            .await
            .map_err(|err| format!("search endpoint blocked: {err}"))?;

        let response = self
            .http()
            .map_err(|err| format!("Tavily search failed: {err}"))?
            .post(target.url.clone())
            .header(reqwest::header::USER_AGENT, &self.api_user_agent)
            .json(&serde_json::json!({
                "api_key": self.config.api_key,
                "query": query,
                "max_results": count,
            }))
            .send()
            .await
            .map_err(|err| format!("Tavily search failed: {err}"))?;
        let body = response
            .text()
            .await
            .map_err(|err| format!("Tavily search failed: {err}"))?;
        let parsed: Value =
            serde_json::from_str(&body).map_err(|err| format!("Tavily search failed: {err}"))?;
        let items: Vec<SearchResult> = parsed
            .get("results")
            .and_then(Value::as_array)
            .map(|results| {
                results
                    .iter()
                    .map(|item| SearchResult {
                        title: item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        url: item
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        content: item
                            .get("content")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(items.into_iter().take(count).collect())
    }

    /// Searches Wikipedia's search API.
    ///
    /// The only keyless provider here that is reliably reachable. Every
    /// general search engine that answers without a key answers with an
    /// anti-bot challenge sooner or later, so this one exists to give a
    /// working default for factual questions.
    async fn search_wikipedia(
        &self,
        query: &str,
        count: usize,
    ) -> Result<Vec<SearchResult>, String> {
        let endpoint = self.endpoint("https://en.wikipedia.org/w/api.php");
        let target = self
            .policy
            .resolve_url_target(&format!(
                "{endpoint}?action=query&list=search&format=json&origin=*"
            ))
            .await
            .map_err(|err| format!("search endpoint blocked: {err}"))?;

        let response = self
            .http()
            .map_err(|err| format!("Wikipedia search failed: {err}"))?
            .get(target.url.clone())
            .query(&[("srsearch", query), ("srlimit", count.to_string().as_str())])
            .header(reqwest::header::USER_AGENT, &self.api_user_agent)
            .send()
            .await
            .map_err(|err| format!("Wikipedia search failed: {err}"))?;
        let body = response
            .text()
            .await
            .map_err(|err| format!("Wikipedia search failed: {err}"))?;
        let parsed: Value =
            serde_json::from_str(&body).map_err(|err| format!("Wikipedia search failed: {err}"))?;
        let items: Vec<SearchResult> = parsed
            .pointer("/query/search")
            .and_then(Value::as_array)
            .map(|results| {
                results
                    .iter()
                    .map(|item| {
                        let title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let url =
                            format!("https://en.wikipedia.org/wiki/{}", title.replace(' ', "_"));
                        SearchResult {
                            title: title.clone(),
                            url,
                            // The snippet carries highlight markup.
                            content: html::to_text(
                                item.get("snippet")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                            ),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(items.into_iter().take(count).collect())
    }

    /// Searches a SearXNG instance.
    async fn search_searxng(&self, query: &str, count: usize) -> Result<Vec<SearchResult>, String> {
        let base = self.config.base_url.trim();
        if base.is_empty() {
            return Err(
                "tools.web.search.baseUrl is required for the searxng provider".to_string(),
            );
        }
        let endpoint = format!("{}/search", base.trim_end_matches('/'));
        let target = self
            .policy
            .resolve_url_target(&endpoint)
            .await
            .map_err(|err| format!("search endpoint blocked: {err}"))?;

        let response = self
            .http()
            .map_err(|err| format!("SearXNG search failed: {err}"))?
            .get(target.url.clone())
            .query(&[("q", query), ("format", "json")])
            .header(reqwest::header::USER_AGENT, &self.api_user_agent)
            .send()
            .await
            .map_err(|err| format!("SearXNG search failed: {err}"))?;
        let body = response
            .text()
            .await
            .map_err(|err| format!("SearXNG search failed: {err}"))?;
        let parsed: Value =
            serde_json::from_str(&body).map_err(|err| format!("SearXNG search failed: {err}"))?;
        let items: Vec<SearchResult> = parsed
            .get("results")
            .and_then(Value::as_array)
            .map(|results| {
                results
                    .iter()
                    .map(|item| SearchResult {
                        title: item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        url: item
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        content: item
                            .get("content")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(items.into_iter().take(count).collect())
    }
}

/// Formats results the way upstream does.
fn format_results(query: &str, items: &[SearchResult], count: usize) -> String {
    let mut lines = vec![format!("Results for: {query}\n")];
    for (index, item) in items.iter().take(count).enumerate() {
        let title = html::to_text(&item.title);
        let snippet = html::to_text(&item.content);
        lines.push(format!("{}. {title}\n   {}", index + 1, item.url));
        if !snippet.trim().is_empty() {
            lines.push(format!("   {}", snippet.trim()));
        }
    }
    lines.join("\n")
}

/// Whether a body looks like HTML despite its content type.
fn looks_like_html(body: &str) -> bool {
    body.trim_start().starts_with('<')
}

/// Parses DuckDuckGo's HTML result page.
///
/// The results are anchors with `result__a` for the title and `result__snippet`
/// for the excerpt. The href is a redirect through DuckDuckGo, so the real
/// URL is in its `uddg` parameter.
fn parse_duckduckgo(body: &str) -> Vec<SearchResult> {
    let mut results = Vec::new();
    let mut cursor = 0usize;
    while let Some(start) = body[cursor..].find("result__a") {
        let start = cursor + start;
        let Some(open_end) = body[start..].find('>') else {
            break;
        };
        let tag_start = body[..start].rfind('<').unwrap_or(start);
        let tag = &body[tag_start..start + open_end];
        let href = attribute(tag, "href").unwrap_or_default();
        let close = body[start + open_end..]
            .find("</a>")
            .map(|offset| start + open_end + offset);
        let Some(close) = close else { break };
        let title = html::to_text(&body[start + open_end + 1..close]);

        // The snippet follows the title anchor.
        let snippet = body[close..]
            .find("result__snippet")
            .and_then(|offset| {
                let from = close + offset;
                let open = body[from..].find('>')? + from;
                let end = body[open..].find("</a>")? + open;
                Some(html::to_text(&body[open + 1..end]))
            })
            .unwrap_or_default();

        results.push(SearchResult {
            title,
            url: unwrap_duckduckgo_url(&href),
            content: snippet,
        });
        cursor = close + 4;
        if results.len() >= 10 {
            break;
        }
    }
    results
}

/// Unwraps DuckDuckGo's redirect to the real destination.
fn unwrap_duckduckgo_url(href: &str) -> String {
    if let Some(query) = href.split_once("uddg=") {
        let raw = query.1.split(['&', '#']).next().unwrap_or_default();
        if let Ok(decoded) = percent_decode(raw) {
            return decoded;
        }
    }
    if let Some(rest) = href.strip_prefix("//") {
        return format!("https://{rest}");
    }
    href.to_string()
}

/// Decodes `%XX` escapes.
fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err("truncated escape".to_string());
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                .map_err(|_| "bad escape".to_string())?;
            let value = u8::from_str_radix(hex, 16).map_err(|_| "bad escape".to_string())?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "bad utf-8".to_string())
}

/// Reads an attribute out of a tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let tag = tag.trim_end_matches('>');
    let lowered = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let start = lowered.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let quote = rest.chars().next()?;
    if quote == '"' || quote == '\'' {
        let end = rest[1..].find(quote)? + 1;
        Some(rest[1..end].to_string())
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SearchResult, WebFetch, WebSearch, attribute, format_results, looks_like_html,
        parse_duckduckgo, percent_decode, unwrap_duckduckgo_url,
    };
    use nanobot_config::{WebFetchConfig, WebSearchConfig};
    use nanobot_security::NetworkPolicy;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// Calls the tool's `execute` through the trait, so the test exercises the
    /// same path the agent does.
    use crate::tool::Tool;

    /// A tiny HTTP server that answers with canned responses.
    ///
    /// The web tools are the one part of this crate that cannot be tested
    /// without a socket, and a socket is exactly what they talk to. Loopback
    /// has to be allowed explicitly, which is itself worth asserting: the
    /// guard blocks it by default.
    struct FakeWeb {
        base_url: String,
        shutdown: tokio::sync::watch::Sender<bool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeWeb {
        /// Starts a server. `replies` is `(path, status, location, body)`.
        ///
        /// An empty `location` means no `Location` header, which is how a
        /// redirect is told apart from a plain error page.
        fn start(replies: Vec<(&str, &str, &str, &str)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            listener.set_nonblocking(true).expect("nonblocking");
            let base_url = format!("http://{addr}");
            let replies = Arc::new(Mutex::new(
                replies
                    .into_iter()
                    .map(|(path, status, location, body)| {
                        (
                            path.to_string(),
                            status.to_string(),
                            location.to_string(),
                            body.to_string(),
                        )
                    })
                    .collect::<Vec<_>>(),
            ));
            let (shutdown, rx) = tokio::sync::watch::channel(false);
            let replies_c = replies.clone();
            let handle = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if *rx.borrow() {
                        return;
                    }
                    let Ok(mut stream) = stream else { continue };
                    let Some(request) = read_request(&mut stream) else {
                        continue;
                    };
                    let (status, location, body) = {
                        let mut list = replies_c.lock().unwrap();
                        match list
                            .iter()
                            .position(|(path, _, _, _)| request.contains(path))
                        {
                            Some(i) => {
                                let (_, s, l, b) = list.remove(i);
                                (s, l, b)
                            }
                            None => ("404".to_string(), String::new(), "not found".to_string()),
                        }
                    };
                    let location_header = if location.is_empty() {
                        String::new()
                    } else {
                        format!("Location: {location}\r\n")
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} OK\r\n{location_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Self {
                base_url,
                shutdown,
                handle: Some(handle),
            }
        }

        /// The URL of a path on this server.
        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base_url)
        }
    }

    impl Drop for FakeWeb {
        fn drop(&mut self) {
            let _ = self.shutdown.send(true);
            let _ = std::net::TcpStream::connect(
                self.base_url.trim_start_matches("http://").to_string(),
            );
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Reads the whole request, so the server can route on the path.
    ///
    /// Blocking with a timeout, and read until the headers end: a single
    /// `read` on a socket that has not been scheduled yet returns nothing, and
    /// the server would answer an empty request.
    ///
    /// The body has to be consumed too. A provider that POSTs a JSON query
    /// leaves those bytes in the socket, and a server that answers without
    /// reading them closes the connection under the client's feet — which
    /// shows up as "error decoding response body" rather than as anything
    /// about the server.
    fn read_request(stream: &mut std::net::TcpStream) -> Option<String> {
        stream.set_nonblocking(false).ok()?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok()?;
        let mut raw: Vec<u8> = Vec::new();
        let mut byte = [0u8; 1];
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
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        if length > 0 {
            let mut body = vec![0u8; length];
            stream.read_exact(&mut body).ok()?;
            raw.extend_from_slice(&body);
        }
        Some(String::from_utf8_lossy(&raw).to_string())
    }

    /// A policy that allows loopback, so the fake server can be reached.
    fn local_policy() -> NetworkPolicy {
        NetworkPolicy::new().with_loopback(true)
    }

    #[tokio::test]
    async fn a_page_is_fetched_and_reduced_to_its_text() {
        let fake = FakeWeb::start(vec![(
            "/page",
            "200",
            "",
            "<html><head><style>b{}</style></head><body><h1>Title</h1><p>Body & more</p></body></html>",
        )]);
        let tool = WebFetch::new(local_policy(), WebFetchConfig::default(), String::new());

        let result = tool.execute(json!({ "url": fake.url("/page") })).await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("Title"), "{}", result.content);
        assert!(result.content.contains("Body & more"), "{}", result.content);
        // The style body is code, not prose.
        assert!(!result.content.contains("color"), "{}", result.content);
    }

    #[tokio::test]
    async fn a_plain_text_response_is_returned_as_it_is() {
        let fake = FakeWeb::start(vec![("/notes.txt", "200", "", "just words")]);
        let tool = WebFetch::new(local_policy(), WebFetchConfig::default(), String::new());

        let result = tool.execute(json!({ "url": fake.url("/notes.txt") })).await;

        assert_eq!(result.content, "just words");
    }

    #[tokio::test]
    async fn a_redirect_is_followed() {
        let fake = FakeWeb::start(vec![
            ("/from", "302", "/to", ""),
            ("/to", "200", "", "arrived"),
        ]);
        let tool = WebFetch::new(local_policy(), WebFetchConfig::default(), String::new());

        let result = tool.execute(json!({ "url": fake.url("/from") })).await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("arrived"), "{}", result.content);
    }

    #[tokio::test]
    async fn a_missing_page_is_reported_as_an_http_error() {
        let fake = FakeWeb::start(vec![]);
        let tool = WebFetch::new(local_policy(), WebFetchConfig::default(), String::new());

        let result = tool.execute(json!({ "url": fake.url("/missing") })).await;

        // The failure is reported as content, not as a tool error: the model
        // has to be able to read it and decide what to do.
        assert!(result.content.contains("404"), "{}", result.content);
    }

    #[tokio::test]
    async fn a_loopback_target_is_refused_by_default() {
        // The guard's default matters: a bot that can fetch `127.0.0.1` can
        // reach whatever else is listening on the machine.
        let tool = WebFetch::new(
            NetworkPolicy::new(),
            WebFetchConfig::default(),
            String::new(),
        );

        let result = tool.execute(json!({ "url": "http://127.0.0.1:9/x" })).await;

        assert!(
            result.content.contains("URL validation failed"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn a_fetch_with_no_url_is_refused() {
        let tool = WebFetch::new(
            NetworkPolicy::new(),
            WebFetchConfig::default(),
            String::new(),
        );

        let result = tool.execute(json!({})).await;

        assert!(result.is_error);
        assert!(
            result.content.contains("url is required"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn a_fetch_is_truncated_at_the_requested_length() {
        let fake = FakeWeb::start(vec![("/long", "200", "", &"x".repeat(5000))]);
        let tool = WebFetch::new(local_policy(), WebFetchConfig::default(), String::new());

        let result = tool
            .execute(json!({ "url": fake.url("/long"), "maxChars": 200 }))
            .await;

        assert!(result.content.contains("[truncated]"), "{}", result.content);
        assert!(result.content.len() < 500, "{}", result.content.len());
    }

    #[tokio::test]
    async fn a_search_with_no_query_is_refused() {
        let tool = WebSearch::new(
            NetworkPolicy::new(),
            WebSearchConfig::default(),
            String::new(),
        );

        let result = tool.execute(json!({})).await;

        assert!(result.is_error);
        assert!(
            result.content.contains("query is required"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn an_unknown_search_provider_is_refused_by_name() {
        let tool = WebSearch::new(
            NetworkPolicy::new(),
            WebSearchConfig {
                provider: "altavista".to_string(),
                ..Default::default()
            },
            String::new(),
        );

        let result = tool.execute(json!({ "query": "x" })).await;

        assert!(result.is_error);
        assert!(result.content.contains("altavista"), "{}", result.content);
    }

    #[tokio::test]
    async fn the_brave_provider_returns_its_results() {
        let fake = FakeWeb::start(vec![(
            "/brave",
            "200",
            "",
            r#"{"web":{"results":[{"title":"A title","url":"http://a.test","description":"A snippet"}]}}"#,
        )]);
        let tool = WebSearch::new(
            local_policy(),
            WebSearchConfig {
                provider: "brave".to_string(),
                api_key: "not-a-real-key".to_string(),
                base_url: fake.url("/brave"),
                ..Default::default()
            },
            String::new(),
        );

        let result = tool.execute(json!({ "query": "x", "count": 3 })).await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("A title"), "{}", result.content);
        assert!(
            result.content.contains("http://a.test"),
            "{}",
            result.content
        );
        assert!(result.content.contains("A snippet"), "{}", result.content);
    }

    #[tokio::test]
    async fn the_tavily_provider_returns_its_results() {
        let fake = FakeWeb::start(vec![(
            "/tavily",
            "200",
            "",
            r#"{"results":[{"title":"T title","url":"http://t.test","content":"T snippet"}]}"#,
        )]);
        let tool = WebSearch::new(
            local_policy(),
            WebSearchConfig {
                provider: "tavily".to_string(),
                api_key: "not-a-real-key".to_string(),
                base_url: fake.url("/tavily"),
                ..Default::default()
            },
            String::new(),
        );

        let result = tool.execute(json!({ "query": "x" })).await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("T title"), "{}", result.content);
    }

    #[tokio::test]
    async fn the_wikipedia_provider_returns_its_results() {
        let fake = FakeWeb::start(vec![(
            "/wiki",
            "200",
            "",
            r#"{"query":{"search":[{"title":"W title","snippet":"W <b>snippet</b>"}]}}"#,
        )]);
        let tool = WebSearch::new(
            local_policy(),
            WebSearchConfig {
                provider: "wikipedia".to_string(),
                base_url: fake.url("/wiki"),
                ..Default::default()
            },
            String::new(),
        );

        let result = tool.execute(json!({ "query": "x" })).await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("W title"), "{}", result.content);
        // The snippet carries highlight markup, which is stripped.
        assert!(result.content.contains("W snippet"), "{}", result.content);
        assert!(!result.content.contains("<b>"), "{}", result.content);
    }

    #[tokio::test]
    async fn the_searxng_provider_returns_its_results() {
        let fake = FakeWeb::start(vec![(
            "/search",
            "200",
            "",
            r#"{"results":[{"title":"S title","url":"http://s.test","content":"S snippet"}]}"#,
        )]);
        let tool = WebSearch::new(
            local_policy(),
            WebSearchConfig {
                provider: "searxng".to_string(),
                base_url: fake.base_url.clone(),
                ..Default::default()
            },
            String::new(),
        );

        let result = tool.execute(json!({ "query": "x" })).await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("S title"), "{}", result.content);
    }

    #[tokio::test]
    async fn a_search_provider_that_needs_a_key_says_which_one() {
        let tool = WebSearch::new(
            NetworkPolicy::new(),
            WebSearchConfig {
                provider: "brave".to_string(),
                ..Default::default()
            },
            String::new(),
        );

        let result = tool.execute(json!({ "query": "x" })).await;

        assert!(result.is_error);
        assert!(result.content.contains("apiKey"), "{}", result.content);
    }

    #[test]
    fn an_attribute_is_read_out_of_a_tag() {
        assert_eq!(
            attribute(r#"<a class="result__a" href="http://x.test/a">"#, "href").as_deref(),
            Some("http://x.test/a")
        );
        assert_eq!(
            attribute(r#"<a href='http://y.test'>"#, "href").as_deref(),
            Some("http://y.test")
        );
        assert_eq!(
            attribute("<a href=http://z.test>", "href").as_deref(),
            Some("http://z.test")
        );
        assert_eq!(attribute("<a>", "href"), None);
    }

    #[test]
    fn percent_escapes_are_decoded() {
        assert_eq!(percent_decode("a%20b").unwrap(), "a b");
        assert_eq!(
            percent_decode("https%3A%2F%2Fx.test%2Fa").unwrap(),
            "https://x.test/a"
        );
        assert!(percent_decode("%zz").is_err());
    }

    #[test]
    fn a_duckduckgo_redirect_is_unwrapped() {
        let href = "//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fpage&rut=x";
        assert_eq!(unwrap_duckduckgo_url(href), "https://example.com/page");
    }

    #[test]
    fn a_plain_duckduckgo_url_is_left_alone() {
        assert_eq!(
            unwrap_duckduckgo_url("//duckduckgo.com/x"),
            "https://duckduckgo.com/x"
        );
    }

    #[test]
    fn duckduckgo_results_are_parsed() {
        let body = r##"
<div class="result">
  <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa">Example <b>One</b></a>
  <a class="result__snippet" href="#">The first <b>snippet</b>.</a>
</div>
<div class="result">
  <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fb">Example Two</a>
  <a class="result__snippet" href="#">The second snippet.</a>
</div>
"##;
        let results = parse_duckduckgo(body);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Example One");
        assert_eq!(results[0].url, "https://example.com/a");
        assert_eq!(results[0].content, "The first snippet.");
        assert_eq!(results[1].title, "Example Two");
        assert_eq!(results[1].url, "https://example.org/b");
    }

    #[test]
    fn a_page_with_no_results_yields_nothing() {
        assert!(parse_duckduckgo("<html><body>nothing here</body></html>").is_empty());
    }

    #[test]
    fn results_are_formatted_the_way_upstream_formats_them() {
        let items = vec![SearchResult {
            title: "Title".to_string(),
            url: "http://example.com".to_string(),
            content: "Snippet".to_string(),
        }];
        let text = format_results("query", &items, 5);
        assert!(text.starts_with("Results for: query"), "{text}");
        assert!(text.contains("1. Title"), "{text}");
        assert!(text.contains("http://example.com"), "{text}");
        assert!(text.contains("Snippet"), "{text}");
    }

    #[test]
    fn html_is_recognised_by_its_shape() {
        assert!(looks_like_html("<!DOCTYPE html><html></html>"));
        assert!(looks_like_html("<p>hi</p>"));
        assert!(!looks_like_html("plain text"));
        assert!(!looks_like_html(""));
    }
}
