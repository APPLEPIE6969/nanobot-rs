//! The configuration schema.
//!
//! Two properties of this module are contractual and must not be "simplified":
//!
//! 1. **Serialization emits camelCase. Deserialization accepts both camelCase
//!    and snake_case.** Upstream saves with camelCase aliases while still
//!    loading files written by older releases, so every field carries
//!    `#[serde(rename_all = "camelCase", alias = "...")]`. Field *names in Rust*
//!    stay snake_case per Rust convention; only the wire form differs.
//!
//! 2. **Unknown keys are preserved, not rejected.** Channels and tools are
//!    discovered plugins, so `channels.telegram.*` and `tools.mcpServers.*` hold
//!    data this crate does not model. `#[serde(flatten)]` extras preserve them
//!    through a load/save round trip instead of dropping them silently.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::registry::{PROVIDERS, ProviderSpec};

/// Map type for typed config sections.
///
/// `BTreeMap` rather than `HashMap` so serialized config is byte-stable across
/// runs and across machines — a config file that reshuffles its keys on every
/// save produces noisy diffs and defeats file-watching reloads.
pub type ConfigMap<V> = BTreeMap<String, V>;

/// A named model configuration for quick switching.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPresetConfig {
    /// Model identifier passed to the provider.
    pub model: String,
    /// Provider name, or `auto` to infer from the model string.
    #[serde(default = "default_provider")]
    pub provider: String,
    /// Maximum completion tokens.
    #[serde(default = "default_max_tokens", alias = "max_tokens")]
    pub max_tokens: u32,
    /// Declared context window, used for compaction decisions.
    #[serde(default = "default_context_window", alias = "context_window_tokens")]
    pub context_window_tokens: u64,
    /// Sampling temperature.
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    /// Thinking effort hint; `None` preserves the provider default.
    #[serde(
        default,
        alias = "reasoning_effort",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_effort: Option<String>,
}

fn default_provider() -> String {
    "auto".to_string()
}
fn default_max_tokens() -> u32 {
    8192
}
fn default_context_window() -> u64 {
    200_000
}
fn default_temperature() -> f64 {
    0.1
}

/// An inline fallback model entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineFallbackConfig {
    /// Model identifier.
    pub model: String,
    /// Provider name.
    pub provider: String,
    /// Maximum completion tokens.
    #[serde(default, alias = "max_tokens", skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Declared context window.
    #[serde(
        default,
        alias = "context_window_tokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_window_tokens: Option<u64>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Thinking effort hint.
    #[serde(
        default,
        alias = "reasoning_effort",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_effort: Option<String>,
}

/// Reasoning-style injection keys accepted by `thinkingStyle`.
///
/// Duplicated from `nanobot/providers/openai_compat_provider.py::_THINKING_STYLE_MAP`
/// rather than imported, so this crate stays free of provider dependencies.
pub const VALID_THINKING_STYLES: &[&str] = &["thinking_type", "enable_thinking", "reasoning_split"];

/// A fallback entry: either a preset name or a fully inline configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FallbackCandidate {
    /// Reference to a key in `modelPresets`.
    PresetName(String),
    /// Fully specified fallback.
    Inline(InlineFallbackConfig),
}

/// Dream memory-consolidation settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamConfig {
    /// Register the periodic Dream job on gateway start.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Interval between consolidations, in hours.
    #[serde(default = "default_dream_interval_h", alias = "interval_h")]
    pub interval_h: u32,
    /// Legacy cron expression that overrides `interval_h` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// Model preset used for Dream sessions.
    #[serde(
        default,
        alias = "model",
        alias = "model_override",
        skip_serializing_if = "Option::is_none"
    )]
    pub model_override: Option<String>,
}

fn default_dream_interval_h() -> u32 {
    2
}

impl Default for DreamConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_h: 2,
            cron: None,
            model_override: None,
        }
    }
}

/// Default agent settings, i.e. `agents.defaults`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefaults {
    /// Workspace directory.
    #[serde(default = "default_workspace")]
    pub workspace: String,
    /// Active preset name. Takes precedence over the fields below.
    #[serde(
        default,
        alias = "model_preset",
        skip_serializing_if = "Option::is_none"
    )]
    pub model_preset: Option<String>,
    /// Model identifier.
    #[serde(default = "default_model")]
    pub model: String,
    /// Provider name, or `auto`.
    #[serde(default = "default_provider")]
    pub provider: String,
    /// Maximum completion tokens.
    #[serde(default = "default_max_tokens", alias = "max_tokens")]
    pub max_tokens: u32,
    /// Declared context window.
    #[serde(default = "default_context_window", alias = "context_window_tokens")]
    pub context_window_tokens: u64,
    /// Sampling temperature.
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    /// Ordered fallback models.
    #[serde(default, alias = "fallback_models")]
    pub fallback_models: Vec<FallbackCandidate>,
    /// Cap on tool-use rounds in a single turn.
    #[serde(default = "default_max_tool_iterations", alias = "max_tool_iterations")]
    pub max_tool_iterations: u32,
    /// Concurrent subagent cap.
    #[serde(default = "default_max_subagents", alias = "max_concurrent_subagents")]
    pub max_concurrent_subagents: u32,
    /// Truncation cap for a single tool result.
    #[serde(
        default = "default_max_tool_result_chars",
        alias = "max_tool_result_chars"
    )]
    pub max_tool_result_chars: usize,
    /// `standard` or `persistent` retry behaviour.
    #[serde(default = "default_retry_mode", alias = "provider_retry_mode")]
    pub provider_retry_mode: String,
    /// Max characters shown in a tool hint.
    #[serde(default = "default_tool_hint_len", alias = "tool_hint_max_length")]
    pub tool_hint_max_length: usize,
    /// Thinking effort hint.
    #[serde(
        default,
        alias = "reasoning_effort",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_effort: Option<String>,
    /// IANA timezone, e.g. `Asia/Shanghai`.
    #[serde(default = "default_timezone")]
    pub timezone: String,
    /// `auto` detects the system zone; `manual` trusts the configured value.
    #[serde(default = "default_timezone_mode", alias = "timezone_mode")]
    pub timezone_mode: String,
    /// Display name used in CLI prompts.
    #[serde(default = "default_bot_name", alias = "bot_name")]
    pub bot_name: String,
    /// Short icon shown beside the bot name. Empty string omits it.
    #[serde(default = "default_bot_icon", alias = "bot_icon")]
    pub bot_icon: String,
    /// Share one session across every channel.
    #[serde(default, alias = "unified_session")]
    pub unified_session: bool,
    /// Skills to exclude from loading.
    #[serde(default, alias = "disabled_skills")]
    pub disabled_skills: Vec<String>,
    /// Idle auto-compaction threshold in minutes. Zero disables it.
    ///
    /// Written as `idleCompactAfterMinutes`. Older releases wrote
    /// `sessionTtlMinutes`, and both that and the snake_case spelling of the
    /// current name are accepted on read.
    #[serde(
        default = "default_idle_compact",
        alias = "idle_compact_after_minutes",
        alias = "sessionTtlMinutes",
        alias = "session_ttl_minutes"
    )]
    pub idle_compact_after_minutes: u32,
    /// Minimum gap between idle-session scans, in seconds.
    #[serde(
        default = "default_idle_check_interval",
        alias = "idleCompactCheckIntervalSeconds",
        alias = "idle_compact_check_interval_seconds"
    )]
    pub idle_compact_check_interval_seconds: u64,
    /// Dream settings.
    #[serde(default)]
    pub dream: DreamConfig,
}

fn default_workspace() -> String {
    "~/.nanobot/workspace".to_string()
}
fn default_model() -> String {
    "anthropic/claude-opus-4-5".to_string()
}
fn default_max_tool_iterations() -> u32 {
    200
}
fn default_max_subagents() -> u32 {
    4
}
fn default_max_tool_result_chars() -> usize {
    16_000
}
fn default_retry_mode() -> String {
    "standard".to_string()
}
fn default_tool_hint_len() -> usize {
    40
}
fn default_timezone() -> String {
    "UTC".to_string()
}
fn default_timezone_mode() -> String {
    "auto".to_string()
}
fn default_bot_name() -> String {
    "nanobot".to_string()
}
fn default_bot_icon() -> String {
    "\u{1F408}".to_string()
}
fn default_idle_compact() -> u32 {
    15
}
fn default_idle_check_interval() -> u64 {
    60
}
fn yes() -> bool {
    true
}

impl Default for AgentDefaults {
    fn default() -> Self {
        Self {
            workspace: default_workspace(),
            model_preset: None,
            model: default_model(),
            provider: default_provider(),
            max_tokens: default_max_tokens(),
            context_window_tokens: default_context_window(),
            temperature: default_temperature(),
            fallback_models: Vec::new(),
            max_tool_iterations: default_max_tool_iterations(),
            max_concurrent_subagents: default_max_subagents(),
            max_tool_result_chars: default_max_tool_result_chars(),
            provider_retry_mode: default_retry_mode(),
            tool_hint_max_length: default_tool_hint_len(),
            reasoning_effort: None,
            timezone: default_timezone(),
            timezone_mode: default_timezone_mode(),
            bot_name: default_bot_name(),
            bot_icon: default_bot_icon(),
            unified_session: false,
            disabled_skills: Vec::new(),
            idle_compact_after_minutes: default_idle_compact(),
            idle_compact_check_interval_seconds: default_idle_check_interval(),
            dream: DreamConfig::default(),
        }
    }
}

/// The `agents` config section.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsConfig {
    /// Default agent settings.
    #[serde(default)]
    pub defaults: AgentDefaults,
}

/// Settings for one MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    /// Transport. Inferred from `command`/`url` when omitted.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// Remote MCP OAuth. Tokens are stored outside the config file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    /// stdio: executable to run.
    #[serde(default)]
    pub command: String,
    /// stdio: arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// stdio: extra environment variables.
    #[serde(default)]
    pub env: Map<String, Value>,
    /// stdio: working directory for runtime artifacts.
    #[serde(default)]
    pub cwd: String,
    /// HTTP/SSE: endpoint URL.
    #[serde(default)]
    pub url: String,
    /// HTTP/SSE: extra headers.
    #[serde(default)]
    pub headers: Map<String, Value>,
    /// Per-call timeout in seconds. Written as `toolTimeout` by `rename_all`.
    #[serde(default = "default_tool_timeout", alias = "tool_timeout")]
    pub tool_timeout: u64,
    /// Which capabilities to register. `["*"]` means all tools, resources, and
    /// prompts. Any restriction limits registration to tools only.
    #[serde(default = "default_enabled_tools", alias = "enabled_tools")]
    pub enabled_tools: Vec<String>,
}

fn default_tool_timeout() -> u64 {
    30
}
fn default_enabled_tools() -> Vec<String> {
    vec!["*".to_string()]
}

impl McpServerConfig {
    /// Whether this server registers every capability.
    pub fn allows_all_capabilities(&self) -> bool {
        self.enabled_tools.iter().any(|t| t == "*")
    }
}

/// The `tools.web` section.
///
/// The search settings name a provider and, optionally, a credential for it.
/// The credential is never serialised: a config dump must not leak it, the
/// same way `api.api_key` is not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebToolsConfig {
    /// Whether the web tools are available to the agent.
    #[serde(default = "yes")]
    pub enable: bool,
    /// Proxy URL for outgoing web requests. Empty means no proxy.
    #[serde(default)]
    pub proxy: String,
    /// User agent sent with web requests.
    #[serde(default)]
    pub user_agent: String,
    /// Search settings.
    #[serde(default)]
    pub search: WebSearchConfig,
    /// Fetch settings.
    #[serde(default)]
    pub fetch: WebFetchConfig,
}

impl Default for WebToolsConfig {
    fn default() -> Self {
        Self {
            enable: true,
            proxy: String::new(),
            user_agent: String::new(),
            search: WebSearchConfig::default(),
            fetch: WebFetchConfig::default(),
        }
    }
}

/// The `tools.web.search` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchConfig {
    /// Which provider to search with: `duckduckgo`, `brave`, `tavily`, or
    /// `searxng`.
    #[serde(default = "default_search_provider")]
    pub provider: String,
    /// Credential for providers that need one.
    #[serde(default, alias = "api_key", skip_serializing)]
    pub api_key: String,
    /// Base URL for providers that take one, e.g. a SearXNG instance.
    #[serde(default, alias = "base_url")]
    pub base_url: String,
    /// How many results to return.
    #[serde(default = "default_search_results", alias = "max_results")]
    pub max_results: usize,
    /// Per-request timeout in seconds.
    #[serde(default = "default_search_timeout", alias = "timeout")]
    pub timeout: u64,
}

fn default_search_provider() -> String {
    "duckduckgo".to_string()
}

fn default_search_results() -> usize {
    5
}

fn default_search_timeout() -> u64 {
    30
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            provider: default_search_provider(),
            api_key: String::new(),
            base_url: String::new(),
            max_results: default_search_results(),
            timeout: default_search_timeout(),
        }
    }
}

/// The `tools.web.fetch` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebFetchConfig {
    /// Whether to use the Jina Reader service to extract the page.
    ///
    /// Off by default here, unlike upstream. Forwarding a URL to a third party
    /// discloses it, and a user who asked the agent to read a page did not ask
    /// for the page to be sent to somebody else. The local extractor works
    /// without an account and without the disclosure.
    #[serde(default, alias = "use_jina_reader")]
    pub use_jina_reader: bool,
    /// How many characters of extracted text to return.
    #[serde(default = "default_fetch_max_chars", alias = "max_chars")]
    pub max_chars: usize,
}

fn default_fetch_max_chars() -> usize {
    50_000
}

impl Default for WebFetchConfig {
    fn default() -> Self {
        Self {
            use_jina_reader: false,
            max_chars: default_fetch_max_chars(),
        }
    }
}

/// The `tools` config section.
///
/// Tool-specific subsections (`exec`, `file`, `cliApps`, `my`,
/// `imageGeneration`) are not modelled yet; they are preserved in `extra` so a
/// load/save round trip does not discard them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsConfig {
    /// Max inbound session messages accepted per minute.
    #[serde(
        default = "default_messages_per_minute",
        alias = "max_session_messages_per_minute"
    )]
    pub max_session_messages_per_minute: u32,
    /// Policy intent: keep tool access inside the workspace when possible.
    #[serde(default)]
    pub restrict_to_workspace: bool,
    /// Allow WebUI Full Access shell checks against localhost services.
    #[serde(
        default = "yes",
        alias = "webui_allow_local_service_access",
        alias = "allowLocalPreviewAccess",
        alias = "allow_local_preview_access"
    )]
    pub webui_allow_local_service_access: bool,
    /// Allow non-local WebUI clients to install optional packages.
    #[serde(
        default,
        alias = "webui_allow_remote_package_install",
        alias = "webuiAllowRemotePackageInstall"
    )]
    pub webui_allow_remote_package_install: bool,
    /// Configured MCP servers, keyed by name.
    #[serde(default, alias = "mcp_servers")]
    pub mcp_servers: ConfigMap<McpServerConfig>,
    /// CIDR ranges exempted from SSRF blocking.
    #[serde(default, alias = "ssrf_whitelist")]
    pub ssrf_whitelist: Vec<String>,
    /// Web search and fetch settings.
    #[serde(default)]
    pub web: WebToolsConfig,
    /// The shell tool's settings.
    #[serde(default)]
    pub exec: ExecConfig,
    /// Unmodelled keys, preserved verbatim. Includes `file`, `cliApps`, `my`,
    /// and `imageGeneration`.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The shell tool's settings.
///
/// The defaults are deliberately cautious: the tool runs with a *minimal*
/// environment, so the provider's credentials are not in it. A shell that can
/// read `NVIDIA_API_KEY` is a shell that can spend the user's money.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecConfig {
    /// Whether the shell tool is available at all.
    #[serde(default = "yes")]
    pub enable: bool,
    /// The hard timeout in seconds. `0` means no limit.
    #[serde(default = "default_exec_timeout")]
    pub timeout: u64,
    /// Extra directories prepended to `PATH`.
    #[serde(default)]
    pub path_prepend: String,
    /// Extra directories appended to `PATH`.
    #[serde(default)]
    pub path_append: String,
    /// The sandbox to use. Empty means none.
    #[serde(default)]
    pub sandbox: String,
    /// Environment variable names the command may see.
    ///
    /// Empty means *only* the few the shell itself needs (`PATH`, the home
    /// directory, the temporary directory). A credential is not passed
    /// through unless it is named here.
    #[serde(default)]
    pub allowed_env_keys: Vec<String>,
    /// Patterns that allow a command the deny list would otherwise refuse.
    #[serde(default)]
    pub allow_patterns: Vec<String>,
    /// Extra patterns the command must not match.
    #[serde(default)]
    pub deny_patterns: Vec<String>,
}

fn default_exec_timeout() -> u64 {
    60
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            enable: true,
            timeout: default_exec_timeout(),
            path_prepend: String::new(),
            path_append: String::new(),
            sandbox: String::new(),
            allowed_env_keys: Vec::new(),
            allow_patterns: Vec::new(),
            deny_patterns: Vec::new(),
        }
    }
}

fn default_messages_per_minute() -> u32 {
    6
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            max_session_messages_per_minute: default_messages_per_minute(),
            restrict_to_workspace: false,
            webui_allow_local_service_access: true,
            webui_allow_remote_package_install: false,
            mcp_servers: ConfigMap::new(),
            ssrf_whitelist: Vec::new(),
            web: WebToolsConfig::default(),
            exec: ExecConfig::default(),
            extra: Map::new(),
        }
    }
}

/// The `channels` config section.
///
/// Per-channel sections live in `extra`; each channel parses its own config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelsConfig {
    /// Stream the agent's text progress to the channel.
    #[serde(default = "yes")]
    pub send_progress: bool,
    /// Stream tool-call hints, e.g. `read_file("…")`.
    #[serde(default = "yes")]
    pub send_tool_hints: bool,
    /// Surface model reasoning when the channel can render it.
    #[serde(default = "yes")]
    pub show_reasoning: bool,
    /// Emit chat notices when automatic compaction fires.
    #[serde(default)]
    pub show_compaction_notices: bool,
    /// Max delivery attempts, including the initial send. Clamped to 0..=10.
    #[serde(default = "default_send_retries", alias = "send_max_retries")]
    pub send_max_retries: u32,
    /// Per-channel sections, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_send_retries() -> u32 {
    3
}

impl Default for ChannelsConfig {
    fn default() -> Self {
        Self {
            send_progress: true,
            send_tool_hints: true,
            show_reasoning: true,
            show_compaction_notices: false,
            send_max_retries: default_send_retries(),
            extra: Map::new(),
        }
    }
}

impl ChannelsConfig {
    /// Returns a per-channel section as raw JSON.
    pub fn channel_section(&self, name: &str) -> Option<&Value> {
        self.extra.get(name)
    }

    /// Whether a channel is enabled. Absent or malformed sections count as disabled.
    pub fn is_channel_enabled(&self, name: &str) -> bool {
        self.channel_section(name)
            .and_then(Value::as_object)
            .and_then(|o| o.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

/// Cross-channel audio transcription settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptionConfig {
    /// Enable transcription of inbound voice messages.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Transcription backend name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// ISO-639 language code, 2-3 lowercase letters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Maximum clip length, 1..=600 seconds.
    #[serde(default = "default_max_duration", alias = "max_duration_sec")]
    pub max_duration_sec: u32,
    /// Maximum upload size, 1..=100 MB.
    #[serde(default = "default_max_upload_mb", alias = "max_upload_mb")]
    pub max_upload_mb: u32,
}

fn default_max_duration() -> u32 {
    120
}
fn default_max_upload_mb() -> u32 {
    25
}

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: None,
            model: None,
            language: None,
            max_duration_sec: default_max_duration(),
            max_upload_mb: default_max_upload_mb(),
        }
    }
}

/// Configuration for one LLM provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    /// Human-readable name for a dynamically defined custom provider.
    #[serde(
        default,
        alias = "display_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
    /// API key. Never logged or echoed.
    #[serde(default, alias = "api_key", skip_serializing)]
    pub api_key: Option<String>,
    /// Base URL override.
    #[serde(default, alias = "api_base", skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// Request surface: `auto`, `chat_completions`, or `responses`.
    #[serde(default = "default_api_type", alias = "api_type")]
    pub api_type: String,
    /// Extra request headers.
    #[serde(
        default,
        alias = "extra_headers",
        skip_serializing_if = "Option::is_none"
    )]
    pub extra_headers: Option<Map<String, Value>>,
    /// Extra request body fields. Shape depends on provider and API surface.
    #[serde(default, alias = "extra_body", skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<Map<String, Value>>,
    /// Extra query parameters, e.g. Azure's `api-version`.
    #[serde(
        default,
        alias = "extra_query",
        skip_serializing_if = "Option::is_none"
    )]
    pub extra_query: Option<Map<String, Value>>,
    /// Header name for the API key, instead of `Authorization: Bearer`.
    ///
    /// Azure OpenAI authenticates with a bare `api-key` header. Setting this
    /// explicitly replaces a heuristic that guessed from whether the base URL
    /// contained "azure" — which silently picked the wrong header for a
    /// self-hosted proxy named `azure-gateway`, and the bearer header for a real
    /// Azure endpoint behind a vanity domain.
    #[serde(
        default,
        alias = "auth_header",
        skip_serializing_if = "Option::is_none"
    )]
    pub auth_header: Option<String>,
    /// Explicit HTTP proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Reasoning style for custom providers.
    #[serde(
        default,
        alias = "thinking_style",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_style: Option<String>,
}

fn default_api_type() -> String {
    "auto".to_string()
}

/// Hand-written because `#[derive(Default)]` would produce `api_type: ""` while
/// serde's `default_api_type` produces `"auto"`.
///
/// That divergence is not cosmetic: `validate_api_type_scope` rejects any value
/// outside its allow-list, so a derived default would make a fresh `Config`
/// fail validation and no user could ever run the binary before `onboard`.
impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            display_name: None,
            api_key: None,
            api_base: None,
            api_type: default_api_type(),
            extra_headers: None,
            extra_body: None,
            extra_query: None,
            auth_header: None,
            proxy: None,
            thinking_style: None,
        }
    }
}

impl ProviderConfig {
    /// Whether an API key is configured and usable.
    ///
    /// The value itself is never inspected beyond emptiness, and is never
    /// returned by this method's callers for display.
    pub fn has_api_key(&self) -> bool {
        self.api_key
            .as_ref()
            .is_some_and(|k| !k.trim().is_empty() && !is_unresolved_ref(k))
    }

    /// Whether this provider is configured enough to attempt a request.
    ///
    /// A base URL alone is sufficient for local runtimes, which need no key.
    pub fn is_usable(&self) -> bool {
        self.has_api_key() || self.api_base.as_ref().is_some_and(|b| !b.trim().is_empty())
    }

    /// The environment variable a credential is waiting on, if any.
    ///
    /// Lets the CLI name the missing variable instead of sending a literal
    /// `${VAR}` to the provider and reporting an opaque 401.
    pub fn unresolved_key_reference(&self) -> Option<&str> {
        let key = self.api_key.as_deref()?;
        if is_unresolved_ref(key) {
            Some(key)
        } else {
            None
        }
    }
}

/// Whether `value` is still an unexpanded environment reference.
///
/// Matches on the opening `${` / `{{` alone rather than requiring a closing
/// brace. An *unterminated* reference — a typo such as `${VAR` with no `}` —
/// passes through [`crate::env`] untouched, and a credential that begins with
/// `${` is never real. Checking only the opening delimiter means both the
/// well-formed and the malformed case are refused instead of being sent to a
/// provider as a bearer token.
fn is_unresolved_ref(value: &str) -> bool {
    let t = value.trim();
    t.starts_with("${") || t.starts_with("{{")
}

/// Configuration for AWS Bedrock, which adds region and profile.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BedrockProviderConfig {
    /// Shared base fields.
    #[serde(flatten)]
    pub base: ProviderConfig,
    /// AWS region. Falls back to `AWS_REGION`, `AWS_DEFAULT_REGION`, or profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Optional AWS shared-config profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// The `providers` config section.
///
/// Built-in providers are stored in [`ProvidersConfig::extra`] as raw JSON
/// rather than as 45 typed fields: they are structurally identical to
/// [`ProviderConfig`], so typed fields would add noise without adding safety.
/// The one exception is `custom`, which also backs `openai` and therefore needs
/// to be reachable as a typed field.
///
/// # Secret handling
///
/// `ProviderConfig::api_key` is `skip_serializing`, so typed providers never
/// write their key. Providers in `extra` are raw JSON and would otherwise be
/// copied through verbatim, which means a save would rewrite the user's key
/// file. This type implements `Serialize` manually so extra keys are redacted
/// on the way out. Reading is unaffected.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProvidersConfig {
    /// Any OpenAI-compatible endpoint the user points at their own gateway.
    pub custom: ProviderConfig,
    /// OpenAI proper. A separate slot from `custom`, matching upstream: a user
    /// may configure a company gateway in `custom` while also holding a
    /// first-party OpenAI key, and the two must not shadow each other.
    pub openai: ProviderConfig,
    /// Azure OpenAI, where `model` is a deployment name.
    pub azure_openai: ProviderConfig,
    /// AWS Bedrock Converse.
    pub bedrock: BedrockProviderConfig,
    /// Built-in providers that are not typed fields, keyed by registry name.
    pub builtins: Map<String, Value>,
    /// User-defined providers, keyed by config name.
    ///
    /// Kept separate from `builtins` because the two mean different things: a
    /// built-in name may never be redefined, while a custom name is the user's
    /// own. Upstream gets this distinction for free by declaring all 45
    /// providers as typed fields, leaving `model_extra` holding only customs.
    pub custom_providers: Map<String, Value>,
}

impl<'de> Deserialize<'de> for ProvidersConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        let mut raw = Map::<String, Value>::deserialize(deserializer)?;

        // Take the typed slots, then partition the remainder by registry name.
        let take = |raw: &mut Map<String, Value>, key: &str| -> Option<Value> { raw.remove(key) };
        let custom = take(&mut raw, "custom")
            .map(ProviderConfig::deserialize)
            .transpose()
            .map_err(D::Error::custom)?
            .unwrap_or_default();
        let openai = take(&mut raw, "openai")
            .map(ProviderConfig::deserialize)
            .transpose()
            .map_err(D::Error::custom)?
            .unwrap_or_default();
        let azure_openai = take(&mut raw, "azureOpenAI")
            .or_else(|| take(&mut raw, "azure_openai"))
            .or_else(|| take(&mut raw, "azure-openai"))
            .map(ProviderConfig::deserialize)
            .transpose()
            .map_err(D::Error::custom)?
            .unwrap_or_default();
        let bedrock = take(&mut raw, "bedrock")
            .map(BedrockProviderConfig::deserialize)
            .transpose()
            .map_err(D::Error::custom)?
            .unwrap_or_default();

        let mut builtins = Map::new();
        let mut custom_providers = Map::new();
        for (key, value) in raw {
            match crate::registry::find_by_name(&key) {
                Some(spec) => {
                    builtins.insert(spec.name.to_string(), value);
                }
                None => {
                    custom_providers.insert(key, value);
                }
            }
        }

        Ok(Self {
            custom,
            openai,
            azure_openai,
            bedrock,
            builtins,
            custom_providers,
        })
    }
}

/// Config keys whose values must never be written to disk by us.
const SECRET_KEYS: &[&str] = &[
    "apiKey",
    "api_key",
    "botToken",
    "bot_token",
    "token",
    "password",
    "secret",
];

/// Returns a copy of `value` with secret-looking fields replaced.
///
/// Recurses into objects and arrays so nested extras (for example a channel's
/// credentials nested under a provider) are covered too.
fn redact_secrets(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, val) in map {
                if SECRET_KEYS.iter().any(|s| s.eq_ignore_ascii_case(key)) {
                    out.insert(key.clone(), Value::String("<redacted>".into()));
                } else {
                    out.insert(key.clone(), redact_secrets(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_secrets).collect()),
        other => other.clone(),
    }
}

impl Serialize for ProvidersConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(None)?;
        // The typed slots carry their own skip_serializing for api_key.
        map.serialize_entry("custom", &self.custom)?;
        map.serialize_entry("openai", &self.openai)?;
        // camelCase on the wire, matching every other config key.
        map.serialize_entry("azureOpenAI", &self.azure_openai)?;
        map.serialize_entry("bedrock", &self.bedrock)?;
        // Both remaining maps hold raw JSON, so redact on the way out.
        for (key, value) in &self.builtins {
            map.serialize_entry(key, &redact_secrets(value))?;
        }
        for (key, value) in &self.custom_providers {
            map.serialize_entry(key, &redact_secrets(value))?;
        }
        map.end()
    }
}

/// The `api` config section: the OpenAI-compatible server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiConfig {
    /// Bind address. Loopback by default; anything else requires `api_key`.
    #[serde(default = "default_api_host", alias = "host")]
    pub host: String,
    /// Bind port.
    #[serde(default = "default_api_port", alias = "port")]
    pub port: u16,
    /// Per-request timeout in seconds.
    #[serde(default = "default_api_timeout", alias = "timeout")]
    pub timeout: f64,
    /// Bearer token required when bound beyond loopback.
    #[serde(default, alias = "api_key", skip_serializing)]
    pub api_key: String,
}

fn default_api_host() -> String {
    "127.0.0.1".to_string()
}
fn default_api_port() -> u16 {
    8900
}
fn default_api_timeout() -> f64 {
    120.0
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            host: default_api_host(),
            port: default_api_port(),
            timeout: default_api_timeout(),
            api_key: String::new(),
        }
    }
}

impl ApiConfig {
    /// Whether binding this host would expose the agent beyond this machine.
    pub fn is_network_exposed(&self) -> bool {
        !crate::registry::is_loopback_host(&self.host)
    }

    /// Returns an error when a non-loopback bind has no API key.
    ///
    /// This is a hard failure, not a warning: serving an unauthenticated agent
    /// on `0.0.0.0` hands anyone on the network the agent's tools.
    pub fn validate(&self) -> Result<(), crate::ConfigError> {
        if self.is_network_exposed() && self.api_key.trim().is_empty() {
            return Err(crate::ConfigError::Invalid(format!(
                "api.host is {} (all interfaces) but api.api_key is not set — \
                 set api.api_key to prevent unauthenticated access",
                self.host
            )));
        }
        Ok(())
    }
}

/// Heartbeat settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatConfig {
    /// Register the periodic heartbeat job on gateway start.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Interval in seconds.
    #[serde(default = "default_heartbeat_interval", alias = "interval_s")]
    pub interval_s: u64,
}

fn default_heartbeat_interval() -> u64 {
    30 * 60
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_s: default_heartbeat_interval(),
        }
    }
}

/// Windows service registration settings.
///
/// Only the name lives in the config. The account, autostart flag and nssm
/// location describe the *machine*, not the installation, and a config file
/// copied to another machine would carry the wrong settings with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceConfig {
    /// Service name as registered with the Windows service control manager.
    #[serde(default = "default_service_name", alias = "name")]
    pub name: String,
}

fn default_service_name() -> String {
    "nanobot".to_string()
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            name: default_service_name(),
        }
    }
}

/// The `gateway` config section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayConfig {
    /// Bind address for the health endpoint.
    #[serde(default = "default_gateway_host", alias = "host")]
    pub host: String,
    /// Health endpoint port.
    #[serde(default = "default_gateway_port", alias = "port")]
    pub port: u16,
    /// How `/restart` replaces this process: `auto`, `exec`, `spawn`, or `exit`.
    #[serde(default = "default_restart_mode", alias = "restart_mode")]
    pub restart_mode: String,
    /// Heartbeat job settings.
    #[serde(default)]
    pub heartbeat: HeartbeatConfig,
}

fn default_gateway_host() -> String {
    "127.0.0.1".to_string()
}
fn default_gateway_port() -> u16 {
    18790
}
fn default_restart_mode() -> String {
    "auto".to_string()
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            host: default_gateway_host(),
            port: default_gateway_port(),
            restart_mode: default_restart_mode(),
            heartbeat: HeartbeatConfig::default(),
        }
    }
}

/// The root configuration object.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// Agent defaults.
    #[serde(default)]
    pub agents: AgentsConfig,
    /// Channel behaviour flags plus per-channel sections.
    #[serde(default)]
    pub channels: ChannelsConfig,
    /// Audio transcription.
    #[serde(default)]
    pub transcription: TranscriptionConfig,
    /// LLM providers.
    #[serde(default)]
    pub providers: ProvidersConfig,
    /// OpenAI-compatible API server.
    #[serde(default)]
    pub api: ApiConfig,
    /// Gateway and health endpoint.
    #[serde(default)]
    pub gateway: GatewayConfig,
    /// Windows service registration.
    #[serde(default)]
    pub service: ServiceConfig,
    /// Tool behaviour and MCP servers.
    #[serde(default)]
    pub tools: ToolsConfig,
    /// Named model presets.
    #[serde(
        default,
        alias = "modelPresets",
        alias = "model_presets",
        skip_serializing_if = "ConfigMap::is_empty"
    )]
    pub model_presets: ConfigMap<ModelPresetConfig>,
    /// Top-level keys this crate does not model, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A provider config resolved together with its registry name.
///
/// The name matters because routing decisions are made on it, not just on the
/// config values — for example whether a provider is OAuth.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedProvider {
    /// Registry name, e.g. `deepseek`.
    pub name: String,
    /// The provider's configuration.
    pub config: ProviderConfig,
}

impl Config {
    /// Whether a spec is configured *and* usable, which is what keyword and
    /// fallback matching both require.
    fn spec_is_usable(config: &Config, spec: &ProviderSpec) -> Option<ProviderConfig> {
        let cfg = config.builtin_provider(spec.name)?;
        cfg.is_usable().then_some(cfg)
    }

    /// Returns the implicit `default` preset built from `agents.defaults`.
    pub fn resolve_default_preset(&self) -> ModelPresetConfig {
        let d = &self.agents.defaults;
        ModelPresetConfig {
            model: d.model.clone(),
            provider: d.provider.clone(),
            max_tokens: d.max_tokens,
            context_window_tokens: d.context_window_tokens,
            temperature: d.temperature,
            reasoning_effort: d.reasoning_effort.clone(),
        }
    }

    /// Returns the effective preset for `name`, or the implicit default.
    pub fn resolve_preset(
        &self,
        name: Option<&str>,
    ) -> Result<ModelPresetConfig, crate::ConfigError> {
        let name = name.or(self.agents.defaults.model_preset.as_deref());
        match name {
            None | Some("") | Some("default") => Ok(self.resolve_default_preset()),
            Some(n) => self.model_presets.get(n).cloned().ok_or_else(|| {
                crate::ConfigError::Invalid(format!("model_preset '{n}' not found in modelPresets"))
            }),
        }
    }

    /// Looks up a built-in provider's config by registry name.
    ///
    /// `custom` and `openai` are typed fields because they need to exist even
    /// when absent, so routing can distinguish "not configured" from "unknown
    /// provider". Every other built-in lives in `providers.extra` as raw JSON
    /// until something reads it.
    pub fn builtin_provider(&self, name: &str) -> Option<ProviderConfig> {
        let spec = crate::registry::find_by_name(name)?;

        // Typed slots win over `builtins`: deserialization pulls the typed keys
        // out of the raw map, so a user writing either `azureOpenAI`,
        // `azure_openai`, or `azure-openai` lands in the typed field rather than
        // in `builtins`.
        match spec.name {
            "custom" => Some(self.providers.custom.clone()),
            "openai" => Some(self.providers.openai.clone()),
            "azure_openai" => Some(self.providers.azure_openai.clone()),
            // Bedrock has extra fields, so it is not a plain ProviderConfig.
            "bedrock" => None,
            _ => self
                .providers
                .builtins
                .get(spec.name)
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
        }
    }

    /// Returns the AWS Bedrock configuration, which is not a plain
    /// [`ProviderConfig`] because it adds `region` and `profile`.
    pub fn bedrock_provider(&self) -> &BedrockProviderConfig {
        &self.providers.bedrock
    }

    /// Looks up a user-defined custom provider by config key.
    ///
    /// Matching is case-insensitive and treats `-` and `_` as equivalent.
    pub fn custom_provider(&self, name: &str) -> Option<(String, ProviderConfig)> {
        let needle = name.to_lowercase().replace('-', "_");
        self.providers
            .custom_providers
            .iter()
            .find(|(key, _)| key.to_lowercase().replace('-', "_") == needle)
            .and_then(|(key, value)| {
                serde_json::from_value(value.clone())
                    .ok()
                    .map(|cfg| (key.clone(), cfg))
            })
    }

    /// Every user-defined custom provider, in key order.
    pub fn custom_providers(&self) -> Vec<(String, ProviderConfig)> {
        self.providers
            .custom_providers
            .iter()
            .filter_map(|(key, value)| {
                serde_json::from_value(value.clone())
                    .ok()
                    .map(|cfg| (key.clone(), cfg))
            })
            .collect()
    }

    /// Every provider that is both present in the config and usable, in registry order.
    ///
    /// Requiring `is_usable` here is what makes an unconfigured provider
    /// transparent to matching: a provider absent from the file must not match
    /// its keywords and then fail at request time. Registry order is preserved
    /// because both keyword matching and the gateway fallback depend on it.
    fn configured_providers(&self) -> Vec<(&'static ProviderSpec, ProviderConfig)> {
        PROVIDERS
            .iter()
            .filter_map(|spec| Self::spec_is_usable(self, spec).map(|cfg| (spec, cfg)))
            .collect()
    }

    /// Resolves the provider for `model`, honouring an explicit preset.
    ///
    /// Precedence, matching upstream `Config._match_provider`:
    ///
    /// 1. An explicit `provider` that is neither `auto` nor empty: registry name,
    ///    then custom-provider name. No keyword matching happens at all, so an
    ///    explicit choice is never overridden.
    /// 2. An explicit model prefix (`provider/model`) that matches a built-in
    ///    which is configured and usable.
    /// 3. A custom provider named by that same prefix. Returning it even when
    ///    `apiBase` is missing makes a malformed prefix fail loudly instead of
    ///    silently falling through to a different provider.
    /// 4. Registry keyword matching, in [`PROVIDERS`] order, skipping
    ///    transcription-only specs.
    /// 5. Local providers by `apiBase` keyword (`detect_by_base_keyword`), which
    ///    beats registry order when several local endpoints are configured.
    /// 6. Any remaining configured gateway with a key.
    /// 7. Any remaining custom provider with a base URL.
    pub fn match_provider(&self, model: Option<&str>) -> Option<ResolvedProvider> {
        let preset = self.resolve_preset(None).ok()?;
        self.match_provider_with(model, &preset)
    }

    /// [`Config::match_provider`] against an explicit preset.
    pub fn match_provider_with(
        &self,
        model: Option<&str>,
        preset: &ModelPresetConfig,
    ) -> Option<ResolvedProvider> {
        let model_str = model.unwrap_or(&preset.model);
        let forced = &preset.provider;

        // Stage 1: explicit provider selection wins outright.
        if forced != "auto" && !forced.trim().is_empty() {
            if let Some(spec) = crate::registry::find_by_name(forced) {
                return self
                    .builtin_provider(spec.name)
                    .map(|config| ResolvedProvider {
                        name: spec.name.to_string(),
                        config,
                    });
            }
            if let Some((name, config)) = self.custom_provider(forced) {
                return Some(ResolvedProvider { name, config });
            }
            return None;
        }

        let model_lower = model_str.to_lowercase();
        let model_underscored = model_lower.replace('-', "_");
        let (prefix, normalized_prefix) = match model_lower.split_once('/') {
            Some((p, _)) => (p.to_string(), p.replace('-', "_")),
            None => (String::new(), String::new()),
        };

        let configured = self.configured_providers();

        // Stage 2: explicit built-in prefix, e.g. `github-copilot/...codex`
        // must not be captured by openai_codex's `codex` keyword.
        if !prefix.is_empty() {
            for (spec, config) in &configured {
                if !spec.serves_chat() || normalized_prefix != spec.name {
                    continue;
                }
                if spec.is_oauth || spec.is_local || spec.is_direct || config.is_usable() {
                    return Some(ResolvedProvider {
                        name: spec.name.to_string(),
                        config: config.clone(),
                    });
                }
            }
            // Stage 3: custom provider named by prefix. Returned even without an
            // apiBase so a malformed prefix fails instead of silently rerouting.
            if let Some((name, config)) = self.custom_provider(&normalized_prefix) {
                return Some(ResolvedProvider { name, config });
            }
        }

        let prefixed_spec = if prefix.is_empty() {
            None
        } else {
            crate::registry::find_by_name(&prefix)
        };

        // Stage 4: registry keyword matching.
        for (spec, config) in &configured {
            if !spec.serves_chat() {
                continue;
            }
            // Compare both spellings. A keyword written `glm-` must match
            // `glm_4`, and one written `o1` must match `o1-mini`.
            let kw_hit = spec.keywords.iter().any(|kw| {
                let kw_underscored = kw.replace('-', "_");
                model_lower.contains(*kw)
                    || model_underscored.contains(kw)
                    || model_underscored.contains(&kw_underscored)
            });
            if !kw_hit {
                continue;
            }
            if spec.is_local {
                // Local providers keep model-family keywords (`llama`) that
                // collide with hosted models of the same family. Honour the
                // keyword only when the user actually configured this endpoint,
                // and never when the model is explicitly qualified for a
                // different provider.
                let foreign_prefix = prefixed_spec.is_some_and(|p| p.name != spec.name);
                if config.api_base.is_none() || foreign_prefix {
                    continue;
                }
            }
            if spec.is_oauth || spec.is_local || spec.is_direct || config.is_usable() {
                return Some(ResolvedProvider {
                    name: spec.name.to_string(),
                    config: config.clone(),
                });
            }
        }

        // Stage 5: configured local providers, preferring a base-URL keyword hit
        // over plain registry order.
        if prefixed_spec.is_none() {
            let mut first_local: Option<ResolvedProvider> = None;
            for (spec, config) in &configured {
                if !spec.is_local || config.api_base.is_none() {
                    continue;
                }
                if let Some(hint) = spec.detect_by_base_keyword {
                    if hint.contains(config.api_base.as_deref().unwrap_or_default()) {
                        return Some(ResolvedProvider {
                            name: spec.name.to_string(),
                            config: config.clone(),
                        });
                    }
                }
                if first_local.is_none() {
                    first_local = Some(ResolvedProvider {
                        name: spec.name.to_string(),
                        config: config.clone(),
                    });
                }
            }
            if let Some(found) = first_local {
                return Some(found);
            }
        }

        // Stage 6a: the `:free` suffix is OpenRouter's own naming convention.
        //
        // A `vendor/model:free` id carries no provider keyword -- the vendor is
        // the upstream lab, not the gateway -- so nothing above matches and the
        // fallthrough returns whichever provider happens to be configured first.
        // That silently sent a free-model request to an unrelated provider,
        // which answered 404 for a model it had never heard of. Explicit is the
        // only honest reading of the suffix.
        if model_lower.ends_with(":free") || model_lower.ends_with(":free)") {
            if let Some((name, config)) = self.custom_provider("openrouter") {
                return Some(ResolvedProvider { name, config });
            }
            for (spec, config) in &configured {
                if spec.name == "openrouter" && config.is_usable() {
                    return Some(ResolvedProvider {
                        name: spec.name.to_string(),
                        config: config.clone(),
                    });
                }
            }
        }

        // Stage 6: any remaining configured gateway with a key. OAuth is
        // excluded because it requires an explicit model choice.
        for (spec, config) in &configured {
            if !spec.is_fallback_eligible() || !config.has_api_key() {
                continue;
            }
            return Some(ResolvedProvider {
                name: spec.name.to_string(),
                config: config.clone(),
            });
        }

        // Stage 7: any configured custom provider with a base URL.
        self.custom_providers()
            .into_iter()
            .find(|(_, config)| {
                config
                    .api_base
                    .as_ref()
                    .is_some_and(|b| !b.trim().is_empty())
            })
            .map(|(name, config)| ResolvedProvider { name, config })
    }

    /// Returns the API base URL for `model`, falling back to the registry default.
    pub fn api_base_for(&self, model: Option<&str>) -> Option<String> {
        let resolved = self.match_provider(model)?;
        if let Some(base) = resolved.config.api_base.filter(|b| !b.trim().is_empty()) {
            return Some(base);
        }
        crate::registry::find_by_name(&resolved.name)
            .and_then(|spec| spec.default_api_base)
            .map(String::from)
    }

    /// Validates cross-field invariants.
    ///
    /// Runs on load, so a typo in a preset name fails at startup rather than at
    /// the first request.
    pub fn validate(&self) -> Result<(), crate::ConfigError> {
        if self.model_presets.contains_key("default") {
            return Err(crate::ConfigError::Invalid(
                "model_preset name 'default' is reserved for agents.defaults".into(),
            ));
        }
        if let Some(name) = &self.agents.defaults.model_preset {
            if name != "default" && !self.model_presets.contains_key(name) {
                return Err(crate::ConfigError::Invalid(format!(
                    "model_preset '{name}' not found in modelPresets"
                )));
            }
        }
        if let Some(name) = &self.agents.defaults.dream.model_override {
            if name != "default" && !self.model_presets.contains_key(name) {
                return Err(crate::ConfigError::Invalid(format!(
                    "Dream model preset '{name}' not found in modelPresets"
                )));
            }
        }
        for fallback in &self.agents.defaults.fallback_models {
            if let FallbackCandidate::PresetName(name) = fallback {
                if !self.model_presets.contains_key(name) {
                    return Err(crate::ConfigError::Invalid(format!(
                        "fallbackModels entry '{name}' not found in modelPresets"
                    )));
                }
            }
        }
        self.validate_timezone()?;
        self.validate_thinking_styles()?;
        self.api.validate()?;
        self.validate_provider_names()?;
        self.validate_api_type_scope()?;
        Ok(())
    }

    /// Rejects an unknown IANA timezone, which would otherwise surface much later
    /// as confusing cron and heartbeat behaviour.
    fn validate_timezone(&self) -> Result<(), crate::ConfigError> {
        let tz = &self.agents.defaults.timezone;
        if tz.parse::<chrono_tz::Tz>().is_err() {
            return Err(crate::ConfigError::Invalid(format!(
                "unknown timezone '{tz}'"
            )));
        }
        Ok(())
    }

    /// Rejects an unrecognized `thinkingStyle`.
    ///
    /// A typo would otherwise be accepted and silently never inject reasoning,
    /// which is very hard to notice in practice.
    fn validate_thinking_styles(&self) -> Result<(), crate::ConfigError> {
        fn check(label: &str, style: &Option<String>) -> Result<(), crate::ConfigError> {
            let Some(style) = style else { return Ok(()) };
            if style.is_empty() || VALID_THINKING_STYLES.contains(&style.as_str()) {
                return Ok(());
            }
            let allowed = VALID_THINKING_STYLES
                .iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(", ");
            Err(crate::ConfigError::Invalid(format!(
                "{label} has invalid thinkingStyle '{style}'. Must be one of: {allowed} (or empty/omitted)."
            )))
        }
        check("providers.openai", &self.providers.openai.thinking_style)?;
        for (key, config) in self.custom_providers() {
            check(&format!("providers.{key}"), &config.thinking_style)?;
        }
        Ok(())
    }

    /// Rejects custom provider keys that shadow a built-in name.
    fn validate_provider_names(&self) -> Result<(), crate::ConfigError> {
        // `ProvidersConfig::deserialize` routes every registry name into
        // `builtins`, so anything left in `custom_providers` was not a built-in
        // and cannot be shadowing one. The check stays as a guard against a
        // future change to that partitioning.
        for key in self.providers.custom_providers.keys() {
            if let Some(spec) = crate::registry::find_by_name(key) {
                return Err(crate::ConfigError::Invalid(format!(
                    "providers.{key} conflicts with built-in provider '{}'; \
                     use the built-in provider key or choose a different custom provider name",
                    spec.name
                )));
            }
        }
        Ok(())
    }

    /// `apiType` is only meaningful for OpenAI, which is the sole provider with
    /// a genuine Responses API. Rejecting it elsewhere prevents a silently
    /// ignored setting.
    ///
    /// `providers.openai` is the one provider where `apiType` is meaningful.
    fn validate_api_type_scope(&self) -> Result<(), crate::ConfigError> {
        const ALLOWED: &[&str] = &["auto", "chat_completions", "responses"];
        if !ALLOWED.contains(&self.providers.openai.api_type.as_str()) {
            return Err(crate::ConfigError::Invalid(format!(
                "providers.openai.apiType '{}' is not one of {}",
                self.providers.openai.api_type,
                ALLOWED.join(", ")
            )));
        }
        for (key, config) in self.custom_providers() {
            if config.api_type != "auto" {
                return Err(crate::ConfigError::Invalid(format!(
                    "providers.{key}.apiType is only supported for providers.openai"
                )));
            }
        }
        Ok(())
    }
}

/// Clamped accessor for `sendMaxRetries`.
impl ChannelsConfig {
    /// Delivery attempts clamped to the documented 0..=10 range.
    pub fn effective_send_retries(&self) -> u32 {
        self.send_max_retries.min(10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config_from(value: Value) -> Config {
        serde_json::from_value(value).expect("config should deserialize")
    }

    #[test]
    fn defaults_serialize_with_camel_case_keys() {
        let json = serde_json::to_value(Config::default()).unwrap();
        assert_eq!(json["agents"]["defaults"]["maxToolIterations"], 200);
        assert_eq!(json["agents"]["defaults"]["contextWindowTokens"], 200_000);
        assert_eq!(json["agents"]["defaults"]["maxToolResultChars"], 16_000);
        assert_eq!(json["agents"]["defaults"]["unifiedSession"], false);
        assert!(
            json["api"].get("apiKey").is_none(),
            "api_key is skip_serializing"
        );
        // snake_case must never appear in output.
        let text = serde_json::to_string(&Config::default()).unwrap();
        assert!(
            !text.contains("max_tool_iterations"),
            "found snake_case key in output"
        );
        assert!(
            !text.contains("context_window_tokens"),
            "found snake_case key in output"
        );
    }

    #[test]
    fn deserializes_camel_case_input() {
        let cfg = config_from(json!({
            "agents": {"defaults": {"model": "gpt-4o", "maxToolIterations": 7}}
        }));
        assert_eq!(cfg.agents.defaults.max_tool_iterations, 7);
    }

    #[test]
    fn deserializes_snake_case_input() {
        // Every snake_case spelling must be accepted, not just the ones with a
        // legacy alias. `rename_all = "camelCase"` renames the *written* form to
        // camelCase, so snake_case needs its own alias on each field.
        let cfg = config_from(json!({
            "agents": {"defaults": {"model": "gpt-4o", "max_tool_iterations": 9}}
        }));
        assert_eq!(cfg.agents.defaults.max_tool_iterations, 9);
    }

    #[test]
    fn camel_and_snake_inputs_agree() {
        let camel = config_from(json!({
            "agents": {"defaults": {"maxToolResultChars": 500, "toolHintMaxLength": 60}}
        }));
        let snake = config_from(json!({
            "agents": {"defaults": {"max_tool_result_chars": 500, "tool_hint_max_length": 60}}
        }));
        assert_eq!(camel.agents.defaults, snake.agents.defaults);
    }

    #[test]
    fn every_agent_default_field_accepts_both_spellings() {
        // Guards against a future field being added without its snake_case alias.
        let camel = json!({
            "agents": {"defaults": {
                "workspace": "/ws", "modelPreset": "p", "model": "m", "provider": "auto",
                "maxTokens": 1, "contextWindowTokens": 2, "temperature": 0.5,
                "maxToolIterations": 3, "maxConcurrentSubagents": 4, "maxToolResultChars": 5,
                "providerRetryMode": "persistent", "toolHintMaxLength": 20,
                "reasoningEffort": "high", "timezone": "UTC", "timezoneMode": "manual",
                "botName": "b", "botIcon": "i", "unifiedSession": true,
                "disabledSkills": ["s"], "idleCompactAfterMinutes": 6,
                "idleCompactCheckIntervalSeconds": 7
            }}
        });
        let snake = json!({
            "agents": {"defaults": {
                "workspace": "/ws", "model_preset": "p", "model": "m", "provider": "auto",
                "max_tokens": 1, "context_window_tokens": 2, "temperature": 0.5,
                "max_tool_iterations": 3, "max_concurrent_subagents": 4, "max_tool_result_chars": 5,
                "provider_retry_mode": "persistent", "tool_hint_max_length": 20,
                "reasoning_effort": "high", "timezone": "UTC", "timezone_mode": "manual",
                "bot_name": "b", "bot_icon": "i", "unified_session": true,
                "disabled_skills": ["s"], "idle_compact_after_minutes": 6,
                "idle_compact_check_interval_seconds": 7
            }}
        });
        assert_eq!(
            config_from(camel).agents.defaults,
            config_from(snake).agents.defaults,
            "camelCase and snake_case spellings must produce identical config"
        );
    }

    #[test]
    fn model_preset_fields_accept_both_spellings() {
        let camel = config_from(json!({
            "modelPresets": {"p": {"model": "m", "provider": "openai", "maxTokens": 1,
                                   "contextWindowTokens": 2, "temperature": 0.0,
                                   "reasoningEffort": "low"}}
        }));
        let snake = config_from(json!({
            "model_presets": {"p": {"model": "m", "provider": "openai", "max_tokens": 1,
                                     "context_window_tokens": 2, "temperature": 0.0,
                                     "reasoning_effort": "low"}}
        }));
        assert_eq!(camel.model_presets["p"], snake.model_presets["p"]);
    }

    #[test]
    fn dream_fields_accept_both_spellings() {
        let camel = config_from(json!({
            "agents": {"defaults": {"dream": {"enabled": false, "intervalH": 4,
                                              "cron": "0 3 * * *", "modelOverride": "fast"}}}
        }));
        let snake = config_from(json!({
            "agents": {"defaults": {"dream": {"enabled": false, "interval_h": 4,
                                              "cron": "0 3 * * *", "model_override": "fast"}}}
        }));
        assert_eq!(camel.agents.defaults.dream, snake.agents.defaults.dream);
        assert_eq!(camel.agents.defaults.dream.interval_h, 4);
    }

    #[test]
    fn camel_case_round_trips_through_serde() {
        let original = config_from(json!({
            "agents": {"defaults": {"model": "gpt-4o", "maxToolIterations": 42}},
            "channels": {"sendMaxRetries": 5},
            "tools": {"maxSessionMessagesPerMinute": 12}
        }));
        let text = serde_json::to_string(&original).unwrap();
        let back: Config = serde_json::from_str(&text).unwrap();
        assert_eq!(original, back);
    }

    #[test]
    fn idle_compact_accepts_all_three_spellings() {
        for key in [
            "idleCompactAfterMinutes",
            "sessionTtlMinutes",
            "session_ttl_minutes",
        ] {
            let cfg = config_from(json!({
                "agents": {"defaults": {key: 33}}
            }));
            assert_eq!(
                cfg.agents.defaults.idle_compact_after_minutes, 33,
                "key {key}"
            );
        }
    }

    #[test]
    fn model_presets_accepts_both_spellings() {
        let camel = config_from(json!({
            "modelPresets": {"fast": {"model": "gpt-4o-mini"}}
        }));
        let snake = config_from(json!({
            "model_presets": {"fast": {"model": "gpt-4o-mini"}}
        }));
        assert_eq!(camel.model_presets, snake.model_presets);
        assert!(camel.model_presets.contains_key("fast"));
        // Output must be camelCase.
        let out = serde_json::to_value(&camel).unwrap();
        assert!(out.get("modelPresets").is_some());
    }

    #[test]
    fn unknown_channel_sections_are_preserved() {
        let cfg = config_from(json!({
            "channels": {
                "sendProgress": false,
                "telegram": {"enabled": true, "botToken": "placeholder", "customKey": 1}
            }
        }));
        assert!(!cfg.channels.send_progress);
        assert!(cfg.channels.is_channel_enabled("telegram"));
        let section = cfg.channels.channel_section("telegram").unwrap();
        assert_eq!(
            section["customKey"], 1,
            "unmodelled channel key must survive"
        );

        // And survive a round trip.
        let back: Config = serde_json::from_value(serde_json::to_value(&cfg).unwrap()).unwrap();
        assert_eq!(back.channels.extra["telegram"]["customKey"], 1);
    }

    #[test]
    fn disabled_channel_reports_disabled() {
        let cfg = config_from(json!({
            "channels": {
                "telegram": {"enabled": false},
                "discord": {"enabled": true}
            }
        }));
        assert!(!cfg.channels.is_channel_enabled("telegram"));
        assert!(cfg.channels.is_channel_enabled("discord"));
        assert!(
            !cfg.channels.is_channel_enabled("slack"),
            "absent section is disabled"
        );
    }

    #[test]
    fn unknown_tool_sections_are_preserved() {
        let cfg = config_from(json!({
            "tools": {
                "maxSessionMessagesPerMinute": 9,
                "my": {"something": 1}
            }
        }));
        assert_eq!(cfg.tools.max_session_messages_per_minute, 9);
        assert_eq!(cfg.tools.extra["my"]["something"], 1);

        let back: Config = serde_json::from_value(serde_json::to_value(&cfg).unwrap()).unwrap();
        assert_eq!(back.tools.extra["my"]["something"], 1);
    }

    #[test]
    fn the_exec_section_is_modelled_rather_than_preserved_verbatim() {
        let cfg = config_from(json!({
            "tools": {
                "exec": {
                    "enable": false,
                    "timeout": 30,
                    "allowedEnvKeys": ["MY_TOKEN"]
                }
            }
        }));
        assert!(!cfg.tools.exec.enable);
        assert_eq!(cfg.tools.exec.timeout, 30);
        assert_eq!(
            cfg.tools.exec.allowed_env_keys,
            vec!["MY_TOKEN".to_string()]
        );

        let back: Config = serde_json::from_value(serde_json::to_value(&cfg).unwrap()).unwrap();
        assert_eq!(back.tools.exec.timeout, 30);
        assert_eq!(
            back.tools.exec.allowed_env_keys,
            vec!["MY_TOKEN".to_string()]
        );
    }

    #[test]
    fn the_web_section_is_modelled_rather_than_preserved_verbatim() {
        let cfg = config_from(json!({
            "tools": {
                "web": {
                    "enable": false,
                    "search": {"provider": "perplexity", "maxResults": 3},
                    "fetch": {"maxChars": 1234}
                }
            }
        }));
        assert!(!cfg.tools.web.enable);
        assert_eq!(cfg.tools.web.search.provider, "perplexity");
        assert_eq!(cfg.tools.web.search.max_results, 3);
        assert_eq!(cfg.tools.web.fetch.max_chars, 1234);
        // It is a typed field now, so it is not also sitting in the catch-all.
        assert!(!cfg.tools.extra.contains_key("web"));
    }

    #[test]
    fn the_web_search_credential_is_never_serialised() {
        // A config dump must not leak a search credential, the same way
        // `api.api_key` is not written.
        let mut cfg = Config::default();
        cfg.tools.web.search.api_key = "not-a-real-key".to_string();
        let dumped = serde_json::to_string(&cfg).expect("serialise");
        assert!(!dumped.contains("not-a-real-key"), "{dumped}");
    }

    #[test]
    fn mcp_servers_parse_and_preserve_shape() {
        let cfg = config_from(json!({
            "tools": {
                "mcpServers": {
                    "github": {
                        "type": "stdio",
                        "command": "docker",
                        "args": ["run", "-i", "--rm"],
                        "toolTimeout": 60
                    },
                    "remote": {"url": "https://example.com/mcp"}
                }
            }
        }));
        let gh = &cfg.tools.mcp_servers["github"];
        assert_eq!(gh.transport.as_deref(), Some("stdio"));
        assert_eq!(gh.args.len(), 3);
        assert_eq!(gh.tool_timeout, 60);
        assert!(
            gh.allows_all_capabilities(),
            "default enabledTools is [\"*\"]"
        );
        assert!(cfg.tools.mcp_servers["remote"].transport.is_none());
    }

    #[test]
    fn mcp_enabled_tools_restriction_disables_all_capabilities_flag() {
        let cfg = config_from(json!({
            "tools": {"mcpServers": {"x": {"enabledTools": ["tool_a"]}}}
        }));
        assert!(!cfg.tools.mcp_servers["x"].allows_all_capabilities());
    }

    #[test]
    fn send_retries_clamp_to_documented_range() {
        let cfg = config_from(json!({"channels": {"sendMaxRetries": 99}}));
        assert_eq!(cfg.channels.send_max_retries, 99);
        assert_eq!(cfg.channels.effective_send_retries(), 10);
    }

    #[test]
    fn validate_rejects_reserved_default_preset_name() {
        let mut cfg = Config::default();
        cfg.model_presets.insert(
            "default".into(),
            ModelPresetConfig {
                model: "x".into(),
                provider: "auto".into(),
                max_tokens: 1,
                context_window_tokens: 1,
                temperature: 0.0,
                reasoning_effort: None,
            },
        );
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_unknown_preset_references() {
        let mut cfg = Config::default();
        cfg.agents.defaults.model_preset = Some("nope".into());
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("nope"), "unexpected message: {err}");
    }

    #[test]
    fn validate_rejects_unknown_fallback_preset() {
        let mut cfg = Config::default();
        cfg.agents.defaults.fallback_models = vec![FallbackCandidate::PresetName("ghost".into())];
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_bad_timezone() {
        let mut cfg = Config::default();
        cfg.agents.defaults.timezone = "Mars/Olympus".into();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn default_config_validates() {
        // Guards against a default that cannot start. Every phase depends on this:
        // a user who has not run `onboard` should still get a working `status`.
        Config::default()
            .validate()
            .expect("default config must validate");
    }

    #[test]
    fn validate_accepts_real_timezone() {
        let mut cfg = Config::default();
        cfg.agents.defaults.timezone = "Asia/Shanghai".into();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_rejects_wildcard_host_without_key() {
        let mut cfg = Config::default();
        cfg.api.host = "0.0.0.0".into();
        cfg.api.api_key = String::new();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("api.api_key"), "unexpected message: {err}");
    }

    #[test]
    fn validate_accepts_wildcard_host_with_key() {
        let mut cfg = Config::default();
        cfg.api.host = "0.0.0.0".into();
        cfg.api.api_key = "placeholder".into();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_rejects_api_type_on_non_openai_provider() {
        let mut cfg = Config::default();
        cfg.providers
            .custom_providers
            .insert("mygateway".into(), json!({"apiType": "responses"}));
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("mygateway"), "unexpected message: {err}");
    }

    #[test]
    fn validate_accepts_api_type_on_openai() {
        let mut cfg = Config::default();
        cfg.providers.openai.api_type = "responses".into();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn resolve_preset_prefers_named_preset() {
        let cfg = config_from(json!({
            "agents": {"defaults": {"modelPreset": "fast"}},
            "modelPresets": {
                "fast": {"model": "gpt-4o-mini", "maxTokens": 111},
                "smart": {"model": "gpt-4o", "maxTokens": 999}
            }
        }));
        let preset = cfg.resolve_preset(None).unwrap();
        assert_eq!(preset.model, "gpt-4o-mini");
        assert_eq!(preset.max_tokens, 111);
    }

    #[test]
    fn resolve_preset_falls_back_to_implicit_default() {
        let cfg = Config::default();
        assert_eq!(
            cfg.resolve_preset(None).unwrap().model,
            "anthropic/claude-opus-4-5"
        );
    }
}
