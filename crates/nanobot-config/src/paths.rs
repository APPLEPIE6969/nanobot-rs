//! Filesystem path resolution for config, workspace, and per-instance data.
//!
//! Mirrors upstream `nanobot/config/paths.py`. Two conventions matter:
//!
//! - The default config lives at `~/.nanobot/config.json`, and its parent
//!   directory doubles as the *instance data directory*. Sessions, logs, media,
//!   and WebUI state live beside the config so a second instance can be
//!   created simply by pointing `--config` at a different directory.
//! - `~` is expanded in every user-supplied path, including inside config values.

use std::path::{Path, PathBuf};

use crate::schema::Config;
use crate::{ConfigError, Paths};

/// Expands a leading `~` to the user's home directory.
///
/// Windows paths with a leading `~` are handled the same way as POSIX ones. A
/// path that is exactly `~` resolves to the home directory itself.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

/// The user's home directory.
///
/// Falls back to the current directory when the platform reports none, so path
/// resolution degrades rather than panicking.
pub fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// The default config path: `~/.nanobot/config.json`.
pub fn default_config_path() -> PathBuf {
    home_dir().join(".nanobot").join("config.json")
}

/// The default workspace path: `~/.nanobot/workspace`.
pub fn default_workspace_path() -> PathBuf {
    home_dir().join(".nanobot").join("workspace")
}

/// Resolves the workspace directory for a loaded config.
///
/// The configured value wins over the built-in default, and `~` is expanded.
pub fn workspace_path(config: &Config) -> PathBuf {
    expand_tilde(&config.agents.defaults.workspace)
}

/// Resolves the per-instance data directory from a config file path.
///
/// Returns the config file's parent directory, so sessions and logs are scoped
/// to whichever config file is active.
pub fn runtime_data_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            default_config_path()
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(home_dir)
        })
}

/// Resolves the sessions directory: `<data-dir>/sessions`.
pub fn sessions_dir(config_path: &Path) -> PathBuf {
    runtime_data_dir(config_path).join("sessions")
}

/// Resolves the logs directory: `<data-dir>/logs`.
pub fn logs_dir(config_path: &Path) -> PathBuf {
    runtime_data_dir(config_path).join("logs")
}

/// Resolves the WebUI state directory: `<data-dir>/webui`.
pub fn webui_dir(config_path: &Path) -> PathBuf {
    runtime_data_dir(config_path).join("webui")
}

/// Resolves the media directory: `<data-dir>/media`.
pub fn media_dir(config_path: &Path) -> PathBuf {
    runtime_data_dir(config_path).join("media")
}

/// Creates every directory the runtime expects to exist.
///
/// Called on startup and by `nanobot onboard`. Individual failures are not
/// fatal: a missing optional directory is recreated on demand by whatever needs
/// it, and refusing to start over an unused log directory would be worse.
pub fn ensure_runtime_dirs(config_path: &Path, workspace: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(workspace)?;
    for dir in [
        sessions_dir(config_path),
        logs_dir(config_path),
        webui_dir(config_path),
        media_dir(config_path),
    ] {
        if let Err(err) = std::fs::create_dir_all(&dir) {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                tracing::warn!(path = %dir.display(), %err, "could not create runtime directory");
            }
        }
    }
    Ok(())
}

/// Reads and parses a config file.
///
/// `~` is expanded in the path first, so a config value of `~/myconfig.json`
/// works. Validation runs after parsing, so an invalid file fails at load with a
/// message naming the offending field.
pub fn load_from_path(path: &str) -> Result<(Config, PathBuf), ConfigError> {
    let expanded = expand_tilde(path);
    let raw = std::fs::read_to_string(&expanded).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => ConfigError::NotFound {
            path: expanded.display().to_string(),
        },
        _ => ConfigError::Parse {
            path: expanded.display().to_string(),
            message: err.to_string(),
        },
    })?;
    // Resolve ${VAR} references before parsing, so a credential can live in the
    // environment and an unset reference never reaches a provider as literal text.
    let text = crate::env::resolve_in_text(&raw)?;
    let config: Config = serde_json::from_str(&text).map_err(|err| ConfigError::Parse {
        path: expanded.display().to_string(),
        message: err.to_string(),
    })?;
    config.validate()?;
    report_unknown_keys(&text, &expanded);
    Ok((config, expanded))
}

/// Keys that are ours to interpret, so silence about them would be misleading.
///
/// `providers` is deliberately absent: it is a free-form map where user-defined
/// custom providers live by name, so any key under it is legitimate. `agents`
/// and `modelPresets` are audited separately because they have a fixed shape.
fn known_root_keys() -> &'static [&'static str] {
    &[
        "agents",
        "channels",
        "transcription",
        "providers",
        "api",
        "gateway",
        "service",
        "tools",
        "modelPresets",
        "model_presets",
        "skills",
        "memory",
        "cron",
        "pairing",
        "ui",
        "logging",
        "workspace",
    ]
}

fn known_agent_default_keys() -> &'static [&'static str] {
    &[
        "workspace",
        "modelPreset",
        "model_preset",
        "model",
        "provider",
        "maxIterations",
        "max_iterations",
        "maxHistoryTokens",
        "max_history_tokens",
        "maxToolResultChars",
        "max_tool_result_chars",
        "idleCompactAfterMinutes",
        "sessionTtlMinutes",
        "session_ttl_minutes",
        "skills",
        "tools",
    ]
}

/// Warns about config keys this build does not understand.
///
/// A silently ignored key is worse than a rejected one: writing `"model"` at the
/// top level when the real key is `agents.defaults.model` leaves the config
/// loading cleanly and then quietly running a different model than the user
/// asked for. That was observed live while testing the provider layer.
///
/// This is a warning rather than a hard failure on purpose. `Config` is still
/// being filled in phase by phase, and a Python config written for a fuller
/// build must keep loading here. Anything already modelled, plus the `providers`
/// free-form map, stays quiet.
fn report_unknown_keys(text: &str, path: &std::path::Path) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let Some(root) = value.as_object() else {
        return;
    };
    let path = path.display();

    for key in root.keys() {
        if !known_root_keys().contains(&key.as_str()) {
            tracing::warn!(
                path = %path,
                key = %key,
                "ignoring unknown config key; this build does not understand it"
            );
        }
    }

    // `agents.defaults` has a fixed shape, so a typo inside it is a real error
    // rather than a custom name.
    let defaults = root.get("agents").and_then(|a| a.get("defaults"));
    if let Some(defaults) = defaults.and_then(|d| d.as_object()) {
        for key in defaults.keys() {
            if !known_agent_default_keys().contains(&key.as_str()) {
                tracing::warn!(
                    path = %path,
                    key = %key,
                    "ignoring unknown config key under agents.defaults"
                );
            }
        }
    }

    // `providers` holds user-defined custom providers keyed by name, so unknown
    // *names* are legitimate and stay quiet. A key inside an entry this build
    // already knows as a built-in is a different matter: those have a fixed
    // shape, and a typo there is silently ignored the same way. This was hit
    // live with `providers.nvidia.timeout`, which is not a ProviderConfig field;
    // per-request timeouts live under `api.timeout`.
    let Some(providers) = root.get("providers").and_then(|p| p.as_object()) else {
        return;
    };
    for (name, entry) in providers {
        if crate::registry::find_by_name(name).is_none() {
            continue;
        }
        let Some(fields) = entry.as_object() else {
            continue;
        };
        for key in fields.keys() {
            if !known_provider_keys().contains(&key.as_str()) {
                tracing::warn!(
                    path = %path,
                    provider = %name,
                    key = %key,
                    "ignoring unknown config key on a built-in provider"
                );
            }
        }
    }
}

fn known_provider_keys() -> &'static [&'static str] {
    &[
        "displayName",
        "display_name",
        "apiKey",
        "api_key",
        "apiBase",
        "api_base",
        "apiType",
        "api_type",
        "extraHeaders",
        "extra_headers",
        "extraBody",
        "extra_body",
        "extraQuery",
        "extra_query",
        "proxy",
        "thinkingStyle",
        "thinking_style",
    ]
}

/// Loads config from [`default_config_path`], or returns defaults when absent.
///
/// Used by commands that should work on a machine that has not run `onboard`
/// yet, so `nanobot status` reports the real problem rather than panicking.
pub fn load_or_default() -> (Config, Option<PathBuf>) {
    let path = default_config_path();
    match load_from_path(&path.display().to_string()) {
        Ok((config, resolved)) => (config, Some(resolved)),
        Err(ConfigError::NotFound { .. }) => (Config::default(), None),
        Err(_) => (Config::default(), None),
    }
}

/// Writes config as pretty-printed JSON with a trailing newline.
///
/// `skip_serializing` fields are absent from the output, so `apiKey` is never
/// written by a save triggered from the CLI. The file is written to a sibling
/// temp path and renamed into place so a crash mid-write cannot truncate an
/// existing config.
pub fn save_to_path(config: &Config, path: &Path) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| ConfigError::Write {
            path: parent.display().to_string(),
            message: err.to_string(),
        })?;
    }
    let mut text = serde_json::to_string_pretty(config).map_err(|err| ConfigError::Write {
        path: path.display().to_string(),
        message: err.to_string(),
    })?;
    text.push('\n');

    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|err| ConfigError::Write {
        path: tmp.display().to_string(),
        message: err.to_string(),
    })?;
    std::fs::rename(&tmp, path).map_err(|err| ConfigError::Write {
        path: path.display().to_string(),
        message: err.to_string(),
    })
}

/// Merges a patch into the config file's raw JSON.
///
/// # Errors
///
/// Returns [`ConfigError::Parse`] when the file is not valid JSON, and
/// [`ConfigError::Write`] when it cannot be written.
pub fn merge_into(path: &Path, patch: &serde_json::Value) -> Result<(), ConfigError> {
    let mut root = match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str::<serde_json::Value>(&text).map_err(|err| ConfigError::Parse {
                path: path.display().to_string(),
                message: err.to_string(),
            })?
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Object(serde_json::Map::new())
        }
        Err(err) => {
            return Err(ConfigError::Write {
                path: path.display().to_string(),
                message: err.to_string(),
            });
        }
    };
    merge_json(&mut root, patch);

    let mut text = serde_json::to_string_pretty(&root).map_err(|err| ConfigError::Write {
        path: path.display().to_string(),
        message: err.to_string(),
    })?;
    text.push('\n');

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| ConfigError::Write {
            path: parent.display().to_string(),
            message: err.to_string(),
        })?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|err| ConfigError::Write {
        path: tmp.display().to_string(),
        message: err.to_string(),
    })?;
    std::fs::rename(&tmp, path).map_err(|err| ConfigError::Write {
        path: path.display().to_string(),
        message: err.to_string(),
    })
}

/// Merges `patch` into `base`, recursively for objects.
///
/// A scalar or an array in the patch replaces what was there. Two objects are
/// merged key by key, so a patch that sets one provider does not delete the
/// others.
///
/// # Panics
///
/// Never. The function is total; it only reports failure through the values it
/// writes.
fn merge_json(base: &mut serde_json::Value, patch: &serde_json::Value) {
    match (base, patch) {
        (serde_json::Value::Object(base_map), serde_json::Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                match base_map.get_mut(key) {
                    Some(existing) => merge_json(existing, value),
                    None => {
                        base_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base_slot, patch_value) => *base_slot = patch_value.clone(),
    }
}

/// Writes `service.name` into the config file, leaving every other byte alone.
///
/// # Why not [`save_to_path`]
///
/// A full round-trip through [`Config`]'s serializer *drops every credential*:
/// `api.api_key` is `skip_serializing`, and `ProvidersConfig` has a hand-written
/// `Serialize` that redacts provider secrets on the way out. Saving the config
/// to remember a service name would therefore log the user out of their
/// provider — a silent, destructive side effect of an unrelated command.
///
/// So this edits the raw JSON instead: read the file as a `Value`, set one
/// field, write it back. The file is written to a sibling temp path and renamed
/// into place, so a crash mid-write cannot truncate the existing config.
///
/// # Errors
///
/// Returns [`ConfigError::Parse`] when the file is not valid JSON, and
/// [`ConfigError::Write`] when it cannot be written.
pub fn set_service_name(path: &Path, name: &str) -> Result<(), ConfigError> {
    let mut root = match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str::<serde_json::Value>(&text).map_err(|err| ConfigError::Parse {
                path: path.display().to_string(),
                message: err.to_string(),
            })?
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Object(serde_json::Map::new())
        }
        Err(err) => {
            return Err(ConfigError::Write {
                path: path.display().to_string(),
                message: err.to_string(),
            });
        }
    };

    let Some(object) = root.as_object_mut() else {
        return Err(ConfigError::Parse {
            path: path.display().to_string(),
            message: "the config file is not a JSON object".to_string(),
        });
    };
    let section = object
        .entry("service")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(section) = section.as_object_mut() else {
        return Err(ConfigError::Parse {
            path: path.display().to_string(),
            message: "the 'service' section is not a JSON object".to_string(),
        });
    };
    section.insert(
        "name".to_string(),
        serde_json::Value::String(name.to_string()),
    );

    let mut text = serde_json::to_string_pretty(&root).map_err(|err| ConfigError::Write {
        path: path.display().to_string(),
        message: err.to_string(),
    })?;
    text.push('\n');

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| ConfigError::Write {
            path: parent.display().to_string(),
            message: err.to_string(),
        })?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|err| ConfigError::Write {
        path: tmp.display().to_string(),
        message: err.to_string(),
    })?;
    std::fs::rename(&tmp, path).map_err(|err| ConfigError::Write {
        path: path.display().to_string(),
        message: err.to_string(),
    })
}

/// Re-export so callers can build a [`Paths`] from a config without importing
/// this module directly.
pub fn paths_from(config: &Config, config_path: Option<&Path>) -> Paths {
    Paths {
        config_path: config_path
            .map(Path::to_path_buf)
            .unwrap_or_else(default_config_path),
        workspace: workspace_path(config),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_config_path_ends_with_nanobot_config_json() {
        let p = default_config_path();
        assert!(
            p.ends_with(Path::new(".nanobot").join("config.json")),
            "got {}",
            p.display()
        );
    }

    #[test]
    fn setting_the_service_name_keeps_every_credential() {
        // The reason this edit is surgical rather than a config round-trip:
        // `api.api_key` is `skip_serializing` and the provider map redacts
        // secrets on the way out, so saving the parsed config to remember a
        // service name would log the user out of their provider.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
              "api": { "apiKey": "sk-not-real", "host": "127.0.0.1" },
              "providers": { "nvidia": { "apiKey": "sk-also-not-real" } },
              "agents": { "defaults": { "model": "nvidia/some-model" } }
            }"#,
        )
        .expect("write");

        set_service_name(&path, "nanobot-gateway").expect("set");

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        assert_eq!(raw["service"]["name"], json!("nanobot-gateway"));
        assert_eq!(raw["api"]["apiKey"], json!("sk-not-real"));
        assert_eq!(
            raw["providers"]["nvidia"]["apiKey"],
            json!("sk-also-not-real")
        );
        assert_eq!(
            raw["agents"]["defaults"]["model"],
            json!("nvidia/some-model")
        );
    }

    #[test]
    fn setting_the_service_name_creates_the_section_when_it_is_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"agents":{}}"#).expect("write");

        set_service_name(&path, "svc").expect("set");

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        assert_eq!(raw["service"]["name"], json!("svc"));
        assert_eq!(raw["agents"], json!({}));
    }

    #[test]
    fn setting_the_service_name_on_a_missing_file_writes_a_minimal_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("config.json");

        set_service_name(&path, "svc").expect("set");

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        assert_eq!(raw["service"]["name"], json!("svc"));
    }

    #[test]
    fn a_config_that_is_not_json_is_reported_rather_than_overwritten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        std::fs::write(&path, "this is not json").expect("write");

        let error = set_service_name(&path, "svc").unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }), "{error}");
        // The original file is still there: a failed edit must not leave the
        // user with no config at all.
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "this is not json"
        );
    }

    #[test]
    fn default_workspace_path_ends_with_nanobot_workspace() {
        let p = default_workspace_path();
        assert!(
            p.ends_with(Path::new(".nanobot").join("workspace")),
            "got {}",
            p.display()
        );
    }

    #[test]
    fn runtime_data_dir_is_config_parent() {
        let cfg = PathBuf::from("/tmp/instance-a/config.json");
        assert_eq!(runtime_data_dir(&cfg), PathBuf::from("/tmp/instance-a"));
        assert_eq!(
            sessions_dir(&cfg),
            PathBuf::from("/tmp/instance-a/sessions")
        );
        assert_eq!(logs_dir(&cfg), PathBuf::from("/tmp/instance-a/logs"));
    }

    #[test]
    fn workspace_path_expands_configured_tilde() {
        let mut config = Config::default();
        config.agents.defaults.workspace = "~/custom-ws".into();
        assert_eq!(workspace_path(&config), home_dir().join("custom-ws"));
    }

    #[test]
    fn workspace_path_keeps_absolute_values() {
        let mut config = Config::default();
        config.agents.defaults.workspace = "/srv/agent".into();
        assert_eq!(workspace_path(&config), PathBuf::from("/srv/agent"));
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let mut config = Config::default();
        config.agents.defaults.model = "gpt-4o".into();
        config.agents.defaults.max_tool_iterations = 12;
        save_to_path(&config, &path).unwrap();

        let (loaded, resolved) = load_from_path(&path.display().to_string()).unwrap();
        assert_eq!(loaded.agents.defaults.model, "gpt-4o");
        assert_eq!(loaded.agents.defaults.max_tool_iterations, 12);
        assert_eq!(resolved, path);
    }

    #[test]
    fn a_typo_in_a_provider_key_is_reported() {
        // `timeout` is not a ProviderConfig field. Per-request timeouts live
        // under `api.timeout`, so this config silently used the default.
        let json = r#"{"providers":{"nvidia":{"apiKey":"k","timeout":120}}}"#;
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let providers = value["providers"].as_object().unwrap();
        assert!(crate::registry::find_by_name("nvidia").is_some());

        let unknown: Vec<&String> = providers["nvidia"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| !known_provider_keys().contains(&k.as_str()))
            .collect();
        assert_eq!(
            unknown,
            vec!["timeout"],
            "timeout must be reported as unknown"
        );
    }

    #[test]
    fn known_provider_config_keys_are_not_reported() {
        let json = r#"{"providers":{"nvidia":{"apiKey":"k","apiBase":"https://x",
            "extraHeaders":{"a":"b"},"thinkingStyle":"x"}}}"#;
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let entry = value["providers"]["nvidia"].as_object().unwrap();
        let unknown: Vec<&String> = entry
            .keys()
            .filter(|k| !known_provider_keys().contains(&k.as_str()))
            .collect();
        assert!(
            unknown.is_empty(),
            "real keys reported as unknown: {unknown:?}"
        );
    }

    #[test]
    fn a_custom_provider_name_is_never_reported() {
        // User-defined providers live in the same map keyed by name, so an
        // unknown name there is legitimate and must stay quiet.
        assert!(crate::registry::find_by_name("my-local-proxy").is_none());
    }

    #[test]
    fn a_typo_in_agents_defaults_is_reported() {
        let json = r#"{"agents":{"defaults":{"modle":"x","model":"y"}}}"#;
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let defaults = value["agents"]["defaults"].as_object().unwrap();
        let unknown: Vec<&String> = defaults
            .keys()
            .filter(|k| !known_agent_default_keys().contains(&k.as_str()))
            .collect();
        assert_eq!(unknown, vec!["modle"]);
        assert!(!unknown.contains(&&"model".to_string()));
    }

    #[test]
    fn the_real_agent_default_keys_are_known() {
        // Guards the list against the exact failure it exists to catch: a key
        // the schema supports being wrongly reported as unknown.
        let json = r#"{"agents":{"defaults":{"workspace":"w","model":"m","provider":"p",
            "modelPreset":"x","maxIterations":3}}}"#;
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let defaults = value["agents"]["defaults"].as_object().unwrap();
        for key in defaults.keys() {
            assert!(
                known_agent_default_keys().contains(&key.as_str()),
                "schema-supported key '{key}' is missing from known_agent_default_keys"
            );
        }
    }

    #[test]
    fn saved_file_ends_with_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        save_to_path(&Config::default(), &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.ends_with('\n'),
            "saved config should end with a newline"
        );
    }

    #[test]
    fn save_creates_missing_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("deeper").join("config.json");
        save_to_path(&Config::default(), &path).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn load_missing_file_reports_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.json");
        match load_from_path(&path.display().to_string()) {
            Err(ConfigError::NotFound { .. }) => {}
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn load_malformed_json_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, "{ not json").unwrap();
        match load_from_path(&path.display().to_string()) {
            Err(ConfigError::Parse { path: p, .. }) => assert!(p.ends_with("broken.json")),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn load_runs_validation_and_rejects_bad_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // api.host 0.0.0.0 with no apiKey must fail at load.
        std::fs::write(&path, json!({"api": {"host": "0.0.0.0"}}).to_string()).unwrap();
        assert!(load_from_path(&path.display().to_string()).is_err());
    }

    #[test]
    fn ensure_runtime_dirs_creates_workspace_and_data_subdirs() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let workspace = dir.path().join("workspace");
        ensure_runtime_dirs(&config_path, &workspace).unwrap();

        assert!(workspace.exists());
        assert!(sessions_dir(&config_path).exists());
        assert!(logs_dir(&config_path).exists());
        assert!(media_dir(&config_path).exists());
        assert!(webui_dir(&config_path).exists());
    }

    #[test]
    fn expand_tilde_leaves_bare_relative_paths_alone() {
        assert_eq!(
            expand_tilde("relative/path"),
            PathBuf::from("relative/path")
        );
        assert_eq!(
            expand_tilde("/absolute/path"),
            PathBuf::from("/absolute/path")
        );
    }
}
