//! The policy the tools run under.
//!
//! One struct, because the decisions belong together: where the file tools
//! may write, and which URLs the web tools may fetch. A caller that built
//! them separately could end up with a restricted workspace and an
//! unrestricted network, or the other way round, without noticing.

use std::path::PathBuf;

use nanobot_config::{Config, ExecConfig, WebToolsConfig};
use nanobot_security::NetworkPolicy;

/// What the tools are allowed to do.
#[derive(Debug, Clone)]
pub struct ToolPolicy {
    /// The workspace directory.
    pub workspace: PathBuf,
    /// Whether tools are confined to the workspace.
    ///
    /// This is `tools.restrict_to_workspace`. It is a real switch, not a
    /// label: when it is off the file tools may name paths outside the
    /// workspace, and when it is on they may not.
    pub restrict_to_workspace: bool,
    /// Roots the read tools may reach besides the workspace.
    ///
    /// The media directory, where an uploaded file is written. Without this an
    /// uploaded file exists on disk but no tool can open it, and the agent
    /// tells the user the file "does not exist" — which is true of the
    /// workspace and false of the disk.
    pub extra_read_roots: Vec<PathBuf>,
    /// The policy applied to outgoing requests.
    pub network: NetworkPolicy,
    /// Web tool settings.
    pub web: WebToolsConfig,
    /// The shell tool's settings.
    pub exec: ExecConfig,
}

impl ToolPolicy {
    /// Builds the policy from a loaded configuration.
    pub fn from_config(config: &Config, workspace: PathBuf) -> Self {
        // Loopback stays blocked. The one upstream case that allows it is a
        // WebUI turn in Full Access mode, and this build has no WebUI scope
        // switching to grant it to.
        let network = NetworkPolicy::new().with_allowed_cidrs(&config.tools.ssrf_whitelist);
        Self {
            workspace,
            restrict_to_workspace: config.tools.restrict_to_workspace,
            extra_read_roots: Vec::new(),
            network,
            web: config.tools.web.clone(),
            exec: config.tools.exec.clone(),
        }
    }

    /// Builds a policy with the defaults: full file access, no web tools.
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            workspace,
            restrict_to_workspace: false,
            extra_read_roots: Vec::new(),
            network: NetworkPolicy::new(),
            web: WebToolsConfig::default(),
            exec: ExecConfig::default(),
        }
    }

    /// Adds a root the read tools may reach.
    pub fn with_extra_read_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.extra_read_roots.push(root.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::ToolPolicy;
    use nanobot_config::Config;
    use std::path::PathBuf;

    #[test]
    fn the_restrict_setting_reaches_the_policy() {
        let mut config = Config::default();
        assert!(!config.tools.restrict_to_workspace);
        let policy = ToolPolicy::from_config(&config, PathBuf::from("/work"));
        assert!(!policy.restrict_to_workspace);

        config.tools.restrict_to_workspace = true;
        let policy = ToolPolicy::from_config(&config, PathBuf::from("/work"));
        assert!(policy.restrict_to_workspace);
    }

    #[test]
    fn the_ssrf_allow_list_reaches_the_policy() {
        let mut config = Config::default();
        config.tools.ssrf_whitelist = vec!["100.64.0.0/10".to_string()];
        let policy = ToolPolicy::from_config(&config, PathBuf::from("/work"));
        let address: std::net::IpAddr = "100.100.1.1".parse().expect("address");
        assert!(!policy.network.is_blocked(&address));
    }
}
