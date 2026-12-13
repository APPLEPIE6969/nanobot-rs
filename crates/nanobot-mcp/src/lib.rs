//! The MCP client.
//!
//! An MCP server is a program that offers tools over a protocol; `nanobot`
//! can drive several at once, and each of their tools becomes a tool the model
//! may call.
//!
//! Two decisions shape this crate.
//!
//! **The transport is rmcp's, not ours.** MCP is a moving protocol — a new
//! spec revision every few months, and a server that implements one revision
//! will not implement the next. A hand-rolled client is a permanent source of
//! protocol bugs, so the official Rust SDK does the talking.
//!
//! **One HTTP client, not two.** rmcp ships its own `reqwest` integration,
//! which would sit beside the `reqwest` this process already has. Two clients
//! means two TLS root stores — about six megabytes resident — and two
//! connection pools, in a process held to an idle-RSS budget. So rmcp's HTTP
//! transport is driven by our client instead: see [`http`].
//!
//! A server that cannot be reached is skipped, not fatal. One broken MCP
//! server must not stop the agent from running.

use std::sync::Arc;
use std::time::Duration;

use nanobot_config::McpServerConfig;
use nanobot_tools::{Tool, ToolResult};
use rmcp::model::{CallToolRequestParams, ContentBlock};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Map, Value};

pub mod http;

/// The maximum length of one tool result.
///
/// An MCP tool can return anything, including a megabyte of file contents.
/// The result goes into the model's context, so it is bounded here rather
/// than at the provider.
pub const MAX_RESULT_CHARS: usize = 16_000;

/// Why an MCP server could not be used.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// The server could not be started or reached.
    #[error("the MCP server '{name}' could not be reached: {reason}")]
    Unreachable {
        /// The server's name.
        name: String,
        /// What went wrong.
        reason: String,
    },
    /// The server was reached, but a call to it failed.
    #[error("the MCP server '{name}' failed: {reason}")]
    Failed {
        /// The server's name.
        name: String,
        /// What went wrong.
        reason: String,
    },
}

/// A connected MCP server.
pub struct McpServer {
    /// The name it was configured under.
    name: String,
    /// The live connection.
    service: Arc<tokio::sync::Mutex<RunningService<RoleClient, ()>>>,
    /// How long a call may take.
    timeout: Duration,
    /// Which tools this server may contribute.
    enabled_tools: Vec<String>,
}

impl McpServer {
    /// The server's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether one of the server's tools is enabled.
    ///
    /// The list may name a tool by the server's own name for it, or by the
    /// qualified `mcp_<server>_<tool>` name. Both are accepted because the
    /// first is what the server's documentation says and the second is what
    /// the model sees.
    fn allows(&self, raw_name: &str, qualified: &str) -> bool {
        self.enabled_tools.is_empty()
            || self
                .enabled_tools
                .iter()
                .any(|allowed| allowed == "*" || allowed == raw_name || allowed == qualified)
    }

    /// The tools the server offers.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be asked.
    pub async fn tools(&self) -> Result<Vec<rmcp::model::Tool>, McpError> {
        let service = self.service.lock().await;
        service
            .list_all_tools()
            .await
            .map_err(|err| McpError::Failed {
                name: self.name.clone(),
                reason: err.to_string(),
            })
    }

    /// Calls a tool.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached or the call fails.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<String, McpError> {
        let mut params = CallToolRequestParams::new(name.to_string());
        params.arguments = arguments.as_object().cloned();
        let service = self.service.lock().await;
        let result = tokio::time::timeout(self.timeout, service.call_tool(params))
            .await
            .map_err(|_| McpError::Failed {
                name: self.name.clone(),
                reason: format!("the call timed out after {}s", self.timeout.as_secs()),
            })?
            .map_err(|err| McpError::Failed {
                name: self.name.clone(),
                reason: err.to_string(),
            })?;

        let mut text = String::new();
        for block in &result.content {
            match block {
                ContentBlock::Text(content) => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&content.text);
                }
                ContentBlock::Image(content) => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("[image: {}]", content.mime_type));
                }
                ContentBlock::Audio(content) => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("[audio: {}]", content.mime_type));
                }
                ContentBlock::Resource(resource) => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    let uri = match &resource.resource {
                        rmcp::model::ResourceContents::TextResourceContents { uri, .. }
                        | rmcp::model::ResourceContents::BlobResourceContents { uri, .. } => {
                            uri.as_str()
                        }
                        _ => "unknown",
                    };
                    text.push_str(&format!("[resource: {uri}]"));
                }
                ContentBlock::ResourceLink(resource) => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("[resource: {}]", resource.uri));
                }
                // A content block the SDK does not know yet. Rendering it as
                // unknown is better than dropping it silently: the model would
                // otherwise see a shorter answer than the tool produced.
                _ => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str("[content the client does not understand]");
                }
            }
        }
        // The structured content is often the useful part — a tool that
        // returns a JSON object says so in `structuredContent` and puts a
        // summary in the text.
        if let Some(structured) = &result.structured_content {
            if !structured.is_null() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&structured.to_string());
            }
        }
        if text.chars().count() > MAX_RESULT_CHARS {
            text = text.chars().take(MAX_RESULT_CHARS).collect();
            text.push_str("\n[truncated]");
        }
        if result.is_error.unwrap_or(false) {
            return Err(McpError::Failed {
                name: self.name.clone(),
                reason: text,
            });
        }
        Ok(text)
    }
}

/// The MCP servers this instance talks to.
#[derive(Default)]
pub struct McpManager {
    servers: Vec<Arc<McpServer>>,
}

impl McpManager {
    /// An empty manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// The connected servers.
    pub fn servers(&self) -> &[Arc<McpServer>] {
        &self.servers
    }

    /// Whether any server is connected.
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Connects to every configured server.
    ///
    /// A server that cannot be reached is logged and skipped: one broken
    /// server must not stop the agent from running. The failure is *named*,
    /// because "the agent did not have the tool" and "the tool server was
    /// down" are different problems with different fixes.
    ///
    /// # Errors
    ///
    /// Returns an error only when the server list itself could not be read.
    pub async fn connect_all(
        &mut self,
        servers: &std::collections::BTreeMap<String, McpServerConfig>,
    ) -> Result<(), McpError> {
        for (name, config) in servers.iter() {
            match Self::connect(name, config).await {
                Ok(server) => {
                    tracing::info!(server = %name, "the MCP server is connected");
                    self.servers.push(Arc::new(server));
                }
                Err(err) => {
                    tracing::warn!(server = %name, %err, "skipping the MCP server");
                }
            }
        }
        Ok(())
    }

    /// Connects to one server.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be started or reached.
    pub async fn connect(name: &str, config: &McpServerConfig) -> Result<McpServer, McpError> {
        let timeout = Duration::from_secs(config.tool_timeout.max(1));
        let transport = match transport_for(name, config).await? {
            Some(transport) => transport,
            None => {
                return Err(McpError::Unreachable {
                    name: name.to_string(),
                    reason: "neither a command nor a url is configured".to_string(),
                });
            }
        };

        // The two transports are different types, so the service is built in
        // each arm rather than behind a boxed trait object: rmcp's
        // `serve` is generic over the transport, and boxing it here would
        // mean erasing the type the SDK chose.
        let service = match transport {
            McpTransport::Stdio(transport) => {
                ().serve(*transport)
                    .await
                    .map_err(|err| McpError::Unreachable {
                        name: name.to_string(),
                        reason: err.to_string(),
                    })?
            }
            McpTransport::Http(transport) => {
                ().serve(transport.into_inner())
                    .await
                    .map_err(|err| McpError::Unreachable {
                        name: name.to_string(),
                        reason: err.to_string(),
                    })?
            }
        };

        Ok(McpServer {
            name: name.to_string(),
            service: Arc::new(tokio::sync::Mutex::new(service)),
            timeout,
            enabled_tools: config.enabled_tools.clone(),
        })
    }

    /// The tools every connected server offers, as nanobot tools.
    ///
    /// The names are `mcp_<server>_<tool>`, sanitised: a model has to be able
    /// to type the name, and a server's tool names can contain characters a
    /// provider's function-name rules reject.
    ///
    /// A server's `enabledTools` list is honoured: `["*"]` means everything,
    /// and any other list allows only the tools it names — by the server's own
    /// name for the tool, or by the qualified `mcp_<server>_<tool>` name.
    pub async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for server in &self.servers {
            let listed = match server.tools().await {
                Ok(listed) => listed,
                Err(err) => {
                    tracing::warn!(server = %server.name, %err, "could not list the MCP tools");
                    continue;
                }
            };
            for tool in listed {
                let qualified = qualified_name(&server.name, &tool.name);
                if !server.allows(&tool.name, &qualified) {
                    tracing::debug!(
                        server = %server.name,
                        tool = %tool.name,
                        "the MCP tool is not enabled"
                    );
                    continue;
                }
                tools.push(Arc::new(McpToolWrapper {
                    server: server.clone(),
                    name: qualified,
                    description: tool.description.clone().unwrap_or_default().to_string(),
                    parameters: tool.input_schema.as_ref().clone(),
                    tool_name: tool.name.to_string(),
                }));
            }
        }
        tools
    }
}

/// A tool from an MCP server, exposed as a nanobot tool.
struct McpToolWrapper {
    server: Arc<McpServer>,
    /// The name the model sees.
    name: String,
    description: String,
    parameters: Map<String, Value>,
    /// The name the server knows the tool by.
    tool_name: String,
}

#[async_trait::async_trait]
impl Tool for McpToolWrapper {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: Value) -> ToolResult {
        match self.server.call_tool(&self.tool_name, args).await {
            Ok(text) => ToolResult::ok(text),
            Err(err) => ToolResult::err(err.to_string()),
        }
    }
}

/// The transport for one server.
///
/// The stdio variant is boxed: it carries the child's pipes and buffers, and
/// an enum sized to its largest variant would be copied around for every
/// server.
enum McpTransport {
    Stdio(Box<rmcp::transport::TokioChildProcess>),
    Http(http::HttpTransport),
}

/// Builds the transport for a configured server.
///
/// # Errors
///
/// Returns an error when the server cannot be started.
async fn transport_for(
    name: &str,
    config: &McpServerConfig,
) -> Result<Option<McpTransport>, McpError> {
    let kind = config
        .transport
        .as_deref()
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .map(str::to_lowercase);

    let is_stdio = match kind.as_deref() {
        Some("stdio") => true,
        Some("sse") | Some("streamablehttp") | Some("streamable_http") | Some("http") => false,
        // Inferred: a command means stdio, a url means HTTP.
        _ => !config.command.trim().is_empty(),
    };

    if is_stdio {
        let command = config.command.trim();
        if command.is_empty() {
            return Ok(None);
        }
        let mut process = tokio::process::Command::new(command);
        process.args(&config.args);
        for (key, value) in &config.env {
            let value = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            process.env(key, value);
        }
        if !config.cwd.trim().is_empty() {
            process.current_dir(&config.cwd);
        }
        // A server that writes to stdout outside the protocol breaks the
        // protocol stream. rmcp reads stdout as the message channel, so the
        // child's stdout is piped and its stderr is inherited: a diagnostic
        // on stderr reaches the log, and nothing can corrupt the protocol.
        process.stdout(std::process::Stdio::piped());
        process.stderr(std::process::Stdio::inherit());
        process.stdin(std::process::Stdio::piped());

        let transport = rmcp::transport::TokioChildProcess::new(process).map_err(|err| {
            McpError::Unreachable {
                name: name.to_string(),
                reason: format!("could not start '{command}': {err}"),
            }
        })?;
        return Ok(Some(McpTransport::Stdio(Box::new(transport))));
    }

    let url = config.url.trim();
    if url.is_empty() {
        return Ok(None);
    }
    let headers = config
        .headers
        .iter()
        .filter_map(|(key, value)| {
            let value = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let name = ::http::HeaderName::from_bytes(key.as_bytes()).ok()?;
            let value = ::http::HeaderValue::from_str(&value).ok()?;
            Some((name, value))
        })
        .collect();
    Ok(Some(McpTransport::Http(http::HttpTransport::new(
        url, headers,
    ))))
}
/// The name the model sees for a server's tool.
///
/// `mcp_<server>_<tool>`, with everything outside `[a-z0-9_]` replaced by an
/// underscore. A provider's function-name rules reject punctuation, and a
/// server's tool names can contain it.
pub fn qualified_name(server: &str, tool: &str) -> String {
    let mut name = String::with_capacity(server.len() + tool.len() + 5);
    name.push_str("mcp_");
    name.push_str(&sanitise(server));
    name.push('_');
    name.push_str(&sanitise(tool));
    name
}

/// Replaces everything outside `[a-z0-9_]` with an underscore, and lowercases.
fn sanitise(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{MAX_RESULT_CHARS, qualified_name, sanitise};

    #[test]
    fn a_tool_is_named_after_its_server() {
        assert_eq!(
            qualified_name("github", "create_issue"),
            "mcp_github_create_issue"
        );
    }

    #[test]
    fn punctuation_in_a_tool_name_is_replaced() {
        // A provider's function-name rules reject a dash; a model cannot call
        // a tool whose name it is not allowed to type.
        assert_eq!(
            qualified_name("my-server", "read-file"),
            "mcp_my_server_read_file"
        );
    }

    #[test]
    fn the_result_bound_is_a_character_count() {
        assert_eq!(MAX_RESULT_CHARS, 16_000);
    }

    #[test]
    fn sanitising_keeps_the_shape_of_the_name() {
        assert_eq!(sanitise("GitHub"), "github");
        assert_eq!(sanitise("a.b-c d"), "a_b_c_d");
    }
}
