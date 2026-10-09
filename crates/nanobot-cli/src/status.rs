//! Status report rendering, mirroring upstream `nanobot status`.
//!
//! Kept separate from `main.rs` so the formatting can be unit tested against
//! captured Python output without spawning a process.
//!
//! ## Memory
//!
//! Builds a single `String`. The report is bounded by the provider registry size,
//! so this is not a growth risk — but do not add unbounded sections to it.

use nanobot_config::{Config, ProviderSpec};

/// Whether the config file exists on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPresence {
    /// The file was found.
    Present,
    /// No config file at the expected path.
    Missing,
}

impl ConfigPresence {
    fn mark(self) -> &'static str {
        match self {
            Self::Present => "\u{2713}",
            Self::Missing => "\u{2717}",
        }
    }
}

/// Whether a provider is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderState {
    /// OAuth is complete; the user is not managing a key.
    OAuth,
    /// An API key is set.
    Keyed,
    /// A base URL is set but no key, typical for local runtimes.
    LocalEndpoint(&'static str),
    /// A non-local endpoint configured with a base URL but no key.
    Endpoint,
}

impl ProviderState {
    fn label(self) -> String {
        match self {
            Self::OAuth => "\u{2713} (OAuth)".to_string(),
            Self::Keyed => "\u{2713}".to_string(),
            Self::LocalEndpoint(base) => format!("\u{2713} {base}"),
            Self::Endpoint => "\u{2713} (endpoint)".to_string(),
        }
    }
}

/// Everything needed to render a status report.
#[derive(Debug, Clone)]
pub struct StatusReport<'a> {
    /// Resolved config file path.
    pub config_path: &'a str,
    /// Whether that file exists.
    pub config_presence: ConfigPresence,
    /// Resolved workspace path.
    pub workspace_path: &'a str,
    /// Whether the workspace directory exists.
    pub workspace_exists: bool,
    /// Effective model name.
    pub model: String,
    /// Preset tag, e.g. ` (preset: fast)`, or empty for the implicit default.
    pub preset_tag: String,
    /// Whether provider and model are configured well enough to run.
    pub agent_ready: bool,
    /// Message explaining why the agent is not ready, when it is not.
    pub agent_problem: Option<String>,
    /// Per-provider configuration state.
    pub providers: Vec<(String, ProviderState)>,
}

/// Renders the report as the lines `nanobot status` prints.
///
/// Lines are returned rather than printed so tests can assert on them.
pub fn render(report: &StatusReport<'_>) -> Vec<String> {
    let mut lines = vec![format!("{} nanobot Status", "\u{1F408}"), String::new()];

    lines.push(format!(
        "Config: {} {}",
        report.config_path,
        report.config_presence.mark()
    ));
    lines.push(format!(
        "Workspace: {} {}",
        report.workspace_path,
        if report.workspace_exists {
            "\u{2713}"
        } else {
            "\u{2717}"
        }
    ));

    match report.config_presence {
        ConfigPresence::Missing => {
            lines.push("Agent: \u{2717} configuration file not found".to_string());
            lines.push("Create the provider/model configuration:".to_string());
            lines.push("  1. nanobot onboard".to_string());
            return lines;
        }
        ConfigPresence::Present => {}
    }

    lines.push(format!("Model: {}{}", report.model, report.preset_tag));

    if report.agent_ready {
        lines.push("Agent: \u{2713} provider/model configuration is ready".to_string());
    } else {
        lines.push(format!(
            "Agent: \u{2717} {}",
            report
                .agent_problem
                .as_deref()
                .unwrap_or("configuration is not ready")
        ));
        lines.push("Complete provider/model setup:".to_string());
        lines.push("  1. nanobot onboard".to_string());
    }

    if !report.providers.is_empty() {
        lines.push(String::new());
        for (label, state) in &report.providers {
            lines.push(format!("{label}: {}", state.label()));
        }
    }

    if report.agent_ready {
        lines.push(String::new());
        lines.push("Next: nanobot agent -m \"Hello!\"".to_string());
        lines.push(
            "Note: Status does not call the model or verify network access and credentials."
                .to_string(),
        );
    }

    lines
}

/// Builds a report from a loaded config.
///
/// `config_path` and `workspace_path` are passed in because the caller has
/// already resolved them and may be reporting on a config that failed to load.
pub fn build<'a>(
    config: &Config,
    config_path: &'a str,
    config_presence: ConfigPresence,
    workspace_path: &'a str,
    workspace_exists: bool,
    agent_problem: Option<String>,
) -> StatusReport<'a> {
    let (model, preset_tag) = describe_model(config);
    let agent_ready = agent_problem.is_none() && config_presence == ConfigPresence::Present;

    let providers = nanobot_config::PROVIDERS
        .iter()
        .filter_map(|spec| {
            let state = provider_state(config, spec)?;
            Some((spec.label.to_string(), state))
        })
        .collect();

    StatusReport {
        config_path,
        config_presence,
        workspace_path,
        workspace_exists,
        model,
        preset_tag,
        agent_ready,
        agent_problem,
        providers,
    }
}

/// Returns the configured provider state, or `None` when the provider is absent.
///
/// A provider absent from the config is not reported at all, matching upstream:
/// listing 45 "not set" rows would bury the few that are actually configured.
fn provider_state(config: &Config, spec: &ProviderSpec) -> Option<ProviderState> {
    let cfg = config.builtin_provider(spec.name)?;

    if spec.is_oauth {
        return cfg.is_usable().then_some(ProviderState::OAuth);
    }
    if spec.is_local {
        // Local runtimes authenticate by base URL rather than key. Show the
        // registry's default host instead of the user's configured value: the
        // useful information is *which runtime* is set up, and echoing a
        // configured URL could carry credentials in some proxy setups.
        return cfg
            .api_base
            .as_deref()
            .filter(|b| !b.trim().is_empty())
            .map(|_| ProviderState::LocalEndpoint(spec.default_api_base.unwrap_or("configured")));
    }
    if cfg.has_api_key() {
        return Some(ProviderState::Keyed);
    }
    // A non-local provider with only a base URL is a gateway-style endpoint that
    // may not need a key at all (a local reverse proxy, a router, an Ollama
    // behind a tunnel). Report it as set rather than hiding it.
    if cfg.api_base.as_ref().is_some_and(|b| !b.trim().is_empty()) {
        return Some(ProviderState::Endpoint);
    }
    None
}

/// Renders the effective model name and preset tag.
fn describe_model(config: &Config) -> (String, String) {
    match config.agents.defaults.model_preset.as_deref() {
        None | Some("") | Some("default") => (config.agents.defaults.model.clone(), String::new()),
        Some(name) => {
            let model = config
                .model_presets
                .get(name)
                .map(|p| p.model.clone())
                .unwrap_or_else(|| config.agents.defaults.model.clone());
            (model, format!(" (preset: {name})"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config_from(value: serde_json::Value) -> Config {
        serde_json::from_value(value).expect("config should deserialize")
    }

    #[test]
    fn missing_config_reports_the_fix_without_provider_rows() {
        let report = build(
            &Config::default(),
            "/tmp/nanobot/config.json",
            ConfigPresence::Missing,
            "/tmp/ws",
            false,
            None,
        );
        let lines = render(&report);
        let text = lines.join("\n");

        assert!(text.contains("configuration file not found"), "{text}");
        assert!(
            text.contains("nanobot onboard"),
            "should suggest onboard: {text}"
        );
        assert!(
            !text.contains("Next:"),
            "must not suggest running the agent"
        );
    }

    #[test]
    fn ready_config_suggests_the_one_shot_command() {
        let config = config_from(json!({
            "providers": {"anthropic": {"apiKey": "placeholder"}}
        }));
        let report = build(
            &config,
            "/tmp/c.json",
            ConfigPresence::Present,
            "/tmp/ws",
            true,
            None,
        );
        let text = render(&report).join("\n");

        assert!(
            text.contains("Agent: \u{2713} provider/model configuration is ready"),
            "{text}"
        );
        assert!(text.contains("nanobot agent -m \"Hello!\""), "{text}");
        assert!(
            text.contains("does not call the model"),
            "must disclose no network check: {text}"
        );
    }

    #[test]
    fn unready_config_explains_the_problem() {
        let config = Config::default();
        let report = build(
            &config,
            "/tmp/c.json",
            ConfigPresence::Present,
            "/tmp/ws",
            true,
            Some("no provider is configured".into()),
        );
        let text = render(&report).join("\n");

        assert!(text.contains("no provider is configured"), "{text}");
        assert!(text.contains("Complete provider/model setup"), "{text}");
        assert!(
            !text.contains("Next:"),
            "must not suggest running the agent"
        );
    }

    #[test]
    fn configured_provider_is_listed_and_unconfigured_are_omitted() {
        let config = config_from(json!({
            "providers": {
                "anthropic": {"apiKey": "placeholder"},
                "ollama": {"apiBase": "http://localhost:11434/v1"}
            }
        }));
        let report = build(
            &config,
            "/tmp/c.json",
            ConfigPresence::Present,
            "/tmp/ws",
            true,
            None,
        );
        let text = render(&report).join("\n");

        assert!(text.contains("Anthropic:"), "{text}");
        assert!(text.contains("Ollama:"), "{text}");
        // Only configured providers appear; 45 "not set" rows would be noise.
        assert!(
            !text.contains("OpenRouter"),
            "unconfigured provider should be omitted"
        );
        assert_eq!(report.providers.len(), 2);
    }

    #[test]
    fn api_key_value_is_never_rendered() {
        let config = config_from(json!({
            "providers": {"anthropic": {"apiKey": "sk-ant-super-secret-value"}}
        }));
        let report = build(
            &config,
            "/tmp/c.json",
            ConfigPresence::Present,
            "/tmp/ws",
            true,
            None,
        );
        let text = render(&report).join("\n");
        assert!(
            !text.contains("super-secret"),
            "api key leaked into status output: {text}"
        );
    }

    #[test]
    fn selected_preset_is_named_in_the_model_line() {
        let config = config_from(json!({
            "agents": {"defaults": {"modelPreset": "fast"}},
            "modelPresets": {"fast": {"model": "gpt-4o-mini"}}
        }));
        let report = build(
            &config,
            "/tmp/c.json",
            ConfigPresence::Present,
            "/tmp/ws",
            true,
            None,
        );
        let text = render(&report).join("\n");

        assert!(text.contains("Model: gpt-4o-mini (preset: fast)"), "{text}");
    }

    #[test]
    fn default_preset_shows_no_tag() {
        let config = config_from(json!({
            "agents": {"defaults": {"model": "claude-opus-4-5"}}
        }));
        let report = build(
            &config,
            "/tmp/c.json",
            ConfigPresence::Present,
            "/tmp/ws",
            true,
            None,
        );
        let text = render(&report).join("\n");
        assert!(
            text.contains("Model: claude-opus-4-5\n") || text.contains("Model: claude-opus-4-5"),
            "{text}"
        );
        assert!(
            !text.contains("preset:"),
            "implicit default should carry no tag"
        );
    }

    #[test]
    fn config_presence_marks_differ() {
        assert_eq!(ConfigPresence::Present.mark(), "\u{2713}");
        assert_eq!(ConfigPresence::Missing.mark(), "\u{2717}");
    }
}
