//! Configuration for nanobot-rs.
//!
//! Responsibilities:
//!
//! - [`schema`] — the config data model, its serde casing rules, and validation
//! - [`registry`] — static metadata for all 45 known LLM providers
//! - [`paths`] — filesystem layout for config, workspace, and instance data
//!
//! The single most important property to preserve: **serialization emits
//! camelCase, deserialization accepts camelCase and snake_case.** Config files
//! written by upstream Python nanobot must load here, and files written here must
//! remain loadable there.

pub mod env;
pub mod paths;
pub mod registry;
pub mod schema;

#[cfg(test)]
mod routing_tests;

pub use nanobot_types::ConfigError;
pub use paths::{
    default_config_path, default_workspace_path, expand_tilde, load_from_path, save_to_path,
    workspace_path,
};
pub use registry::{PROVIDERS, ProviderSpec, find_by_model, find_by_name, is_loopback_host};
pub use schema::{
    AgentDefaults, AgentsConfig, ApiConfig, BedrockProviderConfig, ChannelsConfig, Config,
    DreamConfig, ExecConfig, FallbackCandidate, GatewayConfig, HeartbeatConfig,
    InlineFallbackConfig, McpServerConfig, ModelPresetConfig, ProviderConfig, ProvidersConfig,
    ResolvedProvider, ServiceConfig, ToolsConfig, TranscriptionConfig, WebFetchConfig,
    WebSearchConfig, WebToolsConfig,
};

/// Resolved filesystem locations for one running instance.
///
/// Built by [`paths::paths_from`] so callers pass a single value around instead
/// of recomputing paths from config repeatedly.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    /// Active config file.
    pub config_path: std::path::PathBuf,
    /// Agent workspace directory.
    pub workspace: std::path::PathBuf,
}

impl Paths {
    /// Per-instance data directory: the config file's parent.
    pub fn data_dir(&self) -> std::path::PathBuf {
        paths::runtime_data_dir(&self.config_path)
    }

    /// Sessions directory.
    pub fn sessions(&self) -> std::path::PathBuf {
        paths::sessions_dir(&self.config_path)
    }

    /// Logs directory.
    pub fn logs(&self) -> std::path::PathBuf {
        paths::logs_dir(&self.config_path)
    }

    /// WebUI state directory.
    pub fn webui(&self) -> std::path::PathBuf {
        paths::webui_dir(&self.config_path)
    }

    /// Media directory.
    pub fn media(&self) -> std::path::PathBuf {
        paths::media_dir(&self.config_path)
    }

    /// Long-term memory directory inside the workspace.
    pub fn memory(&self) -> std::path::PathBuf {
        self.workspace.join("memory")
    }

    /// Cron job store inside the instance's data directory.
    ///
    /// The data directory, not the workspace: upstream keeps the cron store
    /// with the rest of the instance state, and a store that moved when the
    /// workspace moved would silently lose every job.
    pub fn cron(&self) -> std::path::PathBuf {
        self.data_dir().join("cron").join("jobs.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Paths {
        Paths {
            config_path: std::path::PathBuf::from("/data/nanobot/config.json"),
            workspace: std::path::PathBuf::from("/work"),
        }
    }

    #[test]
    fn every_path_is_derived_from_the_config_or_the_workspace() {
        // These are the per-instance locations. Getting one wrong writes the
        // user's transcripts or logs somewhere they will never find them.
        let p = paths();
        assert_eq!(p.data_dir(), std::path::PathBuf::from("/data/nanobot"));
        assert_eq!(
            p.sessions(),
            std::path::PathBuf::from("/data/nanobot/sessions")
        );
        assert_eq!(p.logs(), std::path::PathBuf::from("/data/nanobot/logs"));
        assert_eq!(p.webui(), std::path::PathBuf::from("/data/nanobot/webui"));
        assert_eq!(p.media(), std::path::PathBuf::from("/data/nanobot/media"));
        // The workspace ones travel with the workspace, not the config.
        assert_eq!(p.memory(), std::path::PathBuf::from("/work/memory"));
        assert_eq!(
            p.cron(),
            std::path::PathBuf::from("/data/nanobot/cron/jobs.json")
        );
    }
}
