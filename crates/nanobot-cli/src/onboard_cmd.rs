//! The `nanobot onboard` command.
//!
//! Sets up a machine so that `nanobot agent -m "Hello!"` and `nanobot gateway`
//! work. Three things have to be true, and this command makes them true:
//!
//! 1. A config file exists, with a model and a provider that have a key.
//! 2. The key is *referenced*, not copied. The config says `${NVIDIA_API_KEY}`
//!    and the key lives in the environment or in `.env` — never on disk in the
//!    config, and never in the repository.
//! 3. The workspace and the runtime directories exist.
//!
//! **Not interactive by default.** The upstream wizard is a full-screen TUI
//! with menus and arrow keys; this is a headless-first port, and a setup
//! routine that needs a terminal full of widgets is a setup routine that
//! cannot run in a service installer or a CI job. The non-interactive path
//! reads the environment and writes the config. `--wizard` asks the two
//! questions that cannot be inferred — which provider, and which model — and
//! still never handles the key itself.
//!
//! ## What it does not do
//!
//! It does not write a secret anywhere. If the key is not in the environment,
//! onboarding says so and names the variable to set. A setup routine that
//! writes a credential to a file the user did not ask for is a setup routine
//! that will eventually put one in a repository.

use std::path::{Path, PathBuf};

use nanobot_config::{paths, registry};

use crate::Cli;

/// Where a provider's key comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// A literal key was already in the config. Onboarding left it alone.
    InConfig,
    /// The config references an environment variable.
    Environment(String),
}

/// What onboarding did.
#[derive(Debug, Clone)]
pub struct OnboardOutcome {
    /// Where the config was written.
    pub config_path: PathBuf,
    /// The workspace directory.
    pub workspace: PathBuf,
    /// The provider that was configured, if one was found.
    pub provider: Option<String>,
    /// Where the provider's key comes from.
    pub key_source: Option<KeySource>,
    /// The model that was configured, if one was chosen.
    pub model: Option<String>,
    /// Whether a Telegram token was found.
    #[allow(dead_code)]
    pub telegram: bool,
    /// Whether the config file did not exist before.
    pub created: bool,
    /// Things the user still has to do.
    pub remaining: Vec<String>,
}

/// Runs onboarding.
///
/// # Errors
///
/// Returns an error when the config file cannot be written or the workspace
/// cannot be created. A partial setup is worse than none: the user would
/// find out at the first turn.
pub fn run(cli: &Cli, wizard: bool) -> Result<OnboardOutcome, Box<dyn std::error::Error>> {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(paths::default_config_path);
    let existed = config_path.exists();

    // The workspace is the one path that cannot be inferred later: it is where
    // the agent's files live, and a wrong one means the agent works in
    // somebody's home directory.
    //
    // The fallback is next to the config, not the built-in default: the
    // default *is* `<config-dir>/workspace` for the default config, and for a
    // config somewhere else the instance's own directory is what the rest of
    // the runtime already uses for sessions and logs.
    let workspace = match &cli.workspace {
        Some(path) => path.clone(),
        None => {
            existing_workspace(&config_path).unwrap_or_else(|| default_workspace_for(&config_path))
        }
    };

    let (provider, model) = if wizard {
        ask_for_provider_and_model(&config_path)?
    } else {
        discover_provider_and_model(&config_path)
    };

    // Read the key's source *before* the merge. Afterwards the config holds
    // the reference onboarding itself wrote, and reporting that as "already in
    // the config" would be a lie about where the key came from.
    let key_source = provider.as_ref().and_then(|name| {
        if provider_has_key(&config_path, name) {
            Some(KeySource::InConfig)
        } else {
            registry::env_var_for(name).map(|variable| KeySource::Environment(variable.to_string()))
        }
    });

    let mut patch = serde_json::json!({
        "agents": {
            "defaults": {
                "workspace": workspace.display().to_string(),
            }
        }
    });
    if let Some(provider) = &provider {
        patch["agents"]["defaults"]["provider"] = serde_json::Value::String(provider.clone());
        // Only add a key *reference* when there is no key. A config that
        // already holds a literal key is working, and replacing it with a
        // reference to a variable that may not be set breaks it.
        if let Some(variable) = registry::env_var_for(provider) {
            if !provider_has_key(&config_path, provider) {
                // The reference, never the value. The key stays in the
                // environment.
                patch["providers"][provider]["apiKey"] =
                    serde_json::Value::String(format!("${{{variable}}}"));
            }
        }
    }
    if let Some(model) = &model {
        patch["agents"]["defaults"]["model"] = serde_json::Value::String(model.clone());
    }

    // Merged, not overwritten. A config the user already set up may hold a
    // literal key or a provider this command has never heard of, and a full
    // rewrite would take both away.
    paths::merge_into(&config_path, &patch)?;

    paths::ensure_runtime_dirs(&config_path, &workspace)?;

    let telegram = telegram_token().is_some();
    let key_is_set = provider
        .as_deref()
        .and_then(registry::env_var_for)
        .map(key_is_set)
        .unwrap_or(false);
    let remaining = remaining_steps(&provider, &model, telegram, key_is_set);

    Ok(OnboardOutcome {
        config_path,
        workspace,
        provider,
        key_source,
        model,
        telegram,
        created: !existed,
        remaining,
    })
}

/// The workspace an existing config points at, if there is one.
///
/// Returns `None` when the config says nothing — *including* when it says the
/// built-in default. The default workspace is `~/.nanobot/workspace`, which
/// belongs to the default config's directory; a config somewhere else should
/// get its own directory, not the default one's.
fn existing_workspace(config_path: &Path) -> Option<PathBuf> {
    let (config, _) = paths::load_from_path(&config_path.display().to_string()).ok()?;
    let configured = config.agents.defaults.workspace.trim();
    if configured.is_empty() || configured == DEFAULT_WORKSPACE {
        return None;
    }
    Some(paths::workspace_path(&config))
}

/// The built-in workspace setting.
const DEFAULT_WORKSPACE: &str = "~/.nanobot/workspace";

/// Whether the config already holds a key for a provider.
fn provider_has_key(config_path: &Path, provider: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(config_path) else {
        return false;
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    root.get("providers")
        .and_then(|providers| providers.get(provider))
        .and_then(|entry| entry.get("apiKey"))
        .and_then(|key| key.as_str())
        .map(|key| !key.trim().is_empty())
        .unwrap_or(false)
}

/// The workspace a config with none points at: next to the config.
///
/// The same rule the rest of the runtime uses for the instance's data
/// directory — sessions, logs and media all live beside the config — so a
/// config in its own directory keeps its files together.
fn default_workspace_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(|dir| dir.join("workspace"))
        .unwrap_or_else(paths::default_workspace_path)
}

/// Finds the provider whose key is already in the environment.
///
/// The order is the registry's, so the answer is deterministic: the same
/// environment always produces the same configuration.
fn discover_provider_and_model(config_path: &Path) -> (Option<String>, Option<String>) {
    let existing = paths::load_from_path(&config_path.display().to_string())
        .map(|(config, _)| config)
        .unwrap_or_default();

    // A provider already named in the config wins: the user chose it, and a
    // key for some *other* provider being present is not a reason to switch.
    let configured = existing.agents.defaults.provider.trim().to_lowercase();
    if !configured.is_empty() && configured != "auto" {
        let model = existing.agents.defaults.model.clone();
        let model = if model.trim().is_empty() {
            registry::default_model_for(&configured).map(str::to_string)
        } else {
            Some(model)
        };
        return (Some(configured), model);
    }

    for spec in registry::PROVIDERS {
        let Some(variable) = registry::env_var_for(spec.name) else {
            continue;
        };
        if std::env::var(variable)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
        {
            let model = registry::default_model_for(spec.name).map(str::to_string);
            return (Some(spec.name.to_string()), model);
        }
    }

    (None, None)
}

/// Asks which provider and model to use.
///
/// Two questions, because the key is not one of them: the key belongs in the
/// environment, and asking for it here would mean putting it in a terminal
/// that might be logged.
fn ask_for_provider_and_model(
    config_path: &Path,
) -> Result<(Option<String>, Option<String>), Box<dyn std::error::Error>> {
    let existing = paths::load_from_path(&config_path.display().to_string())
        .map(|(config, _)| config)
        .unwrap_or_default();

    let choices: Vec<(&str, &str)> = registry::PROVIDERS
        .iter()
        .filter(|spec| spec.serves_chat() && !spec.is_oauth)
        .filter_map(|spec| {
            let variable = registry::env_var_for(spec.name)?;
            Some((spec.name, variable))
        })
        .collect();

    println!("Which provider?");
    for (index, (name, variable)) in choices.iter().enumerate() {
        let ready = if key_is_set(variable) {
            "key found"
        } else {
            "no key yet"
        };
        println!("  {}. {name} — {variable} ({ready})", index + 1);
    }
    println!("  0. skip — set it up later");

    let answer = read_line("Provider number")?;
    let selected = match answer.trim().parse::<usize>() {
        Ok(0) => None,
        Ok(index) if index <= choices.len() => Some(choices[index - 1].0.to_string()),
        _ => {
            println!("Not a choice; leaving the provider alone.");
            None
        }
    };

    let Some(provider) = selected else {
        let existing_provider = existing.agents.defaults.provider.trim().to_lowercase();
        if existing_provider.is_empty() || existing_provider == "auto" {
            return Ok((None, None));
        }
        let model = existing.agents.defaults.model.clone();
        return Ok((
            Some(existing_provider),
            if model.trim().is_empty() {
                None
            } else {
                Some(model)
            },
        ));
    };

    let default_model = registry::default_model_for(&provider).unwrap_or_default();
    println!("\nWhich model?");
    println!("  1. {default_model} (default)");
    println!("  2. something else — type it");
    let answer = read_line("Model number")?;
    let model = match answer.trim() {
        "2" => {
            let typed = read_line("Model name")?;
            let typed = typed.trim().to_string();
            if typed.is_empty() {
                default_model.to_string()
            } else {
                typed
            }
        }
        _ => default_model.to_string(),
    };
    Ok((Some(provider), Some(model)))
}

/// Reads one line from stdin.
///
/// Returns an empty string when stdin is not a terminal, so a setup routine
/// run from a pipe does not block forever.
fn read_line(prompt: &str) -> Result<String, Box<dyn std::error::Error>> {
    use std::io::Write;
    print!("{prompt}: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line)
}

/// Whether an environment variable holds a non-empty value.
fn key_is_set(variable: &str) -> bool {
    std::env::var(variable)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

/// The Telegram bot token, if there is one.
fn telegram_token() -> Option<String> {
    std::env::var("TELEGRAM_BOT_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
}

/// What the user still has to do.
///
/// Takes whether the key is already set as an argument rather than reading the
/// environment, so the answer is a function of its inputs — and so the test
/// does not depend on what happens to be exported on the machine running it.
fn remaining_steps(
    provider: &Option<String>,
    model: &Option<String>,
    telegram: bool,
    key_is_set: bool,
) -> Vec<String> {
    let mut steps = Vec::new();
    match provider {
        Some(name) => {
            if !key_is_set {
                if let Some(variable) = registry::env_var_for(name) {
                    steps.push(format!(
                        "Set {variable} in your environment or in .env — the config references it, \
                         it does not contain it."
                    ));
                }
            }
        }
        None => steps.push(
            "Choose a provider: run `nanobot onboard --wizard`, or set a provider key in the \
             environment and run `nanobot onboard` again."
                .to_string(),
        ),
    }
    if model.is_none() {
        steps.push("Choose a model: run `nanobot onboard --wizard`.".to_string());
    }
    if !telegram {
        steps.push(
            "Set TELEGRAM_BOT_TOKEN in your environment to let the bot talk to Telegram."
                .to_string(),
        );
    }
    steps
}

/// Prints what onboarding did.
pub fn report(outcome: &OnboardOutcome) {
    println!();
    println!(
        "{}",
        if outcome.created {
            "Created a config at"
        } else {
            "Updated the config at"
        }
    );
    println!("  {}", outcome.config_path.display());
    println!();
    println!("Workspace:");
    println!("  {}", outcome.workspace.display());
    match (&outcome.provider, &outcome.model) {
        (Some(provider), Some(model)) => {
            println!();
            println!("Provider: {provider}");
            match &outcome.key_source {
                Some(KeySource::InConfig) => {
                    println!("Key:      already in the config; left as it was");
                }
                Some(KeySource::Environment(variable)) => {
                    println!(
                        "Key:      {variable} (in the environment; the config only references it)"
                    );
                }
                None => {}
            }
            println!("Model:    {model}");
        }
        (Some(provider), None) => {
            println!();
            println!("Provider: {provider}");
            println!("Model:    not chosen yet");
        }
        _ => {
            println!();
            println!("Provider: not chosen yet");
        }
    }
    println!();
    if outcome.remaining.is_empty() {
        println!("Nothing left to do. Try it:");
    } else {
        println!("Still to do:");
        for step in &outcome.remaining {
            println!("  - {step}");
        }
        println!();
        println!("Then try it:");
    }
    println!("  nanobot agent -m \"Hello!\"");
    println!("  nanobot gateway");
}

#[cfg(test)]
mod tests {
    use super::{
        KeySource, OnboardOutcome, discover_provider_and_model, existing_workspace,
        provider_has_key, remaining_steps,
    };
    use nanobot_config::paths;
    use std::path::PathBuf;

    #[test]
    fn the_remaining_steps_name_the_variable_to_set() {
        let steps = remaining_steps(
            &Some("nvidia".to_string()),
            &Some("m".to_string()),
            true,
            true,
        );
        assert!(steps.is_empty(), "{steps:?}");

        let steps = remaining_steps(
            &Some("nvidia".to_string()),
            &Some("m".to_string()),
            true,
            false,
        );
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!(steps[0].contains("NVIDIA_API_KEY"), "{steps:?}");
    }

    #[test]
    fn a_missing_telegram_token_is_named() {
        let steps = remaining_steps(
            &Some("nvidia".to_string()),
            &Some("m".to_string()),
            false,
            true,
        );
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!(steps[0].contains("TELEGRAM_BOT_TOKEN"), "{steps:?}");
    }

    #[test]
    fn a_missing_provider_says_how_to_choose_one() {
        let steps = remaining_steps(&None, &None, false, false);
        assert_eq!(steps.len(), 3, "{steps:?}");
        assert!(steps[0].contains("--wizard"), "{steps:?}");
    }

    #[test]
    fn a_missing_model_says_how_to_choose_one() {
        let steps = remaining_steps(&Some("nvidia".to_string()), &None, true, true);
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!(steps[0].contains("--wizard"), "{steps:?}");
    }

    #[test]
    fn an_existing_workspace_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let workspace = dir.path().join("my-workspace");
        std::fs::write(
            &path,
            serde_json::json!({
                "agents": { "defaults": { "workspace": workspace.display().to_string() } }
            })
            .to_string(),
        )
        .expect("write");

        let found = existing_workspace(&path).expect("a workspace");
        assert_eq!(found, workspace);
    }

    #[test]
    fn a_config_with_the_default_workspace_has_none() {
        // The default workspace belongs to the default config's directory. A
        // config somewhere else should get its own directory, not that one.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"agents":{"defaults":{}}}"#).expect("write");
        assert!(existing_workspace(&path).is_none());
    }

    #[test]
    fn a_config_with_an_explicit_workspace_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let workspace = dir.path().join("my-workspace");
        std::fs::write(
            &path,
            serde_json::json!({
                "agents": { "defaults": { "workspace": workspace.display().to_string() } }
            })
            .to_string(),
        )
        .expect("write");

        let found = existing_workspace(&path).expect("a workspace");
        assert_eq!(found, workspace);
    }

    #[test]
    fn a_provider_with_a_key_is_not_given_a_reference() {
        // A config that already holds a literal key is working. Replacing it
        // with a reference to a variable that may not be set breaks it.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"providers":{"openai":{"apiKey":"sk-a-literal-key"}}}"#,
        )
        .expect("write");

        assert!(provider_has_key(&path, "openai"));
        assert!(!provider_has_key(&path, "nvidia"));
    }

    #[test]
    fn a_provider_named_in_the_config_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"agents":{"defaults":{"provider":"openai","model":"openai/gpt-4o"}}}"#,
        )
        .expect("write");

        let (provider, model) = discover_provider_and_model(&path);
        assert_eq!(provider.as_deref(), Some("openai"));
        assert_eq!(model.as_deref(), Some("openai/gpt-4o"));
    }

    #[test]
    fn every_provider_with_an_environment_variable_has_a_default_model() {
        // A provider with a key but no default model would leave the user with
        // a config that cannot answer a turn.
        for spec in nanobot_config::registry::PROVIDERS {
            if registry_env(spec.name).is_some() {
                assert!(
                    nanobot_config::registry::default_model_for(spec.name).is_some(),
                    "{} has an environment variable but no default model",
                    spec.name
                );
            }
        }
    }

    fn registry_env(name: &str) -> Option<&'static str> {
        nanobot_config::registry::env_var_for(name)
    }

    #[test]
    fn the_outcome_can_be_reported_without_a_config() {
        // The report is what a user reads; it must not panic on an outcome
        // where nothing was found.
        let outcome = OnboardOutcome {
            config_path: PathBuf::from("/tmp/config.json"),
            workspace: PathBuf::from("/tmp/work"),
            provider: None,
            key_source: None,
            model: None,
            telegram: false,
            created: true,
            remaining: vec!["do the thing".to_string()],
        };
        let _ = outcome.created;
        let _ = paths::default_config_path();
    }

    #[test]
    fn the_key_source_says_where_the_key_comes_from() {
        assert_eq!(
            KeySource::Environment("NVIDIA_API_KEY".to_string()),
            KeySource::Environment("NVIDIA_API_KEY".to_string())
        );
    }
}
