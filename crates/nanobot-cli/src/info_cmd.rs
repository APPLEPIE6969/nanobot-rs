//! The `nanobot sessions`, `nanobot channels` and `nanobot logs` commands.
//!
//! Three questions a user asks of a running instance: what conversations exist,
//! which channels are live, and what did it say. All three read what is already
//! on disk — none of them start a turn.

use std::path::{Path, PathBuf};

use nanobot_config::{Config, paths};

use crate::Cli;

/// Lists the conversations, most recent first.
///
/// # Errors
///
/// Returns an error when the sessions directory cannot be read.
pub fn sessions(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = config_path(cli);
    let store = nanobot_bus::SessionStore::new(paths::sessions_dir(&config_path));
    let keys = store.recent_keys(50);
    if keys.is_empty() {
        println!("No conversations yet.");
        return Ok(());
    }
    println!("Conversations (most recent first):");
    for key in keys {
        let turns = store
            .tail(&key, usize::MAX)
            .map(|entries| entries.len())
            .unwrap_or(0);
        let compacted = if store.is_compacted(&key) {
            ", compacted"
        } else {
            ""
        };
        println!("  {key} — {turns} turn(s){compacted}");
    }
    Ok(())
}

/// Shows which channels are enabled and whether they are configured.
///
/// # Errors
///
/// Returns an error when the config cannot be read.
pub fn channels(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = config_path(cli);
    let config = load(&config_path);
    println!("Channels:");
    for (name, enabled, configured) in [
        (
            "telegram",
            nanobot_tools::telegram_channel::should_start(&config),
            std::env::var("TELEGRAM_BOT_TOKEN")
                .map(|token| !token.trim().is_empty())
                .unwrap_or(false)
                || section_has(&config, "telegram", "botToken"),
        ),
        ("websocket", false, false),
        ("discord", false, false),
        ("slack", false, false),
        ("email", false, false),
    ] {
        let state = match (enabled, configured) {
            (true, true) => "enabled",
            (false, true) => "configured, not enabled",
            _ => "not configured",
        };
        println!("  {name}: {state}");
    }
    println!();
    println!("Only Telegram is implemented. The others are listed so the shape of the");
    println!("config is visible; see GAPS.md for what is still missing.");
    Ok(())
}

/// Prints the tail of the log files.
///
/// # Errors
///
/// Returns an error when the logs cannot be read.
pub fn logs(cli: &Cli, lines: usize) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = config_path(cli);
    let directory = paths::logs_dir(&config_path);
    let files = log_files(&directory);
    if files.is_empty() {
        println!("No logs in {}.", directory.display());
        return Ok(());
    }
    for file in files {
        println!("== {} ==", file.display());
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let all: Vec<&str> = text.lines().collect();
        let start = all.len().saturating_sub(lines);
        for line in &all[start..] {
            println!("  {line}");
        }
    }
    Ok(())
}

/// The log files, newest first.
///
/// Every regular file in the logs directory counts. The service wrapper and a
/// hand-rolled `nanobot gateway > gateway.log` both land here, and neither
/// agrees on an extension — filtering by one would hide half the logs.
fn log_files(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        files.push((modified, path));
    }
    files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    files.into_iter().map(|(_, path)| path).collect()
}

/// Whether a channel's config section carries a key.
fn section_has(config: &Config, channel: &str, key: &str) -> bool {
    config
        .channels
        .channel_section(channel)
        .and_then(|section| section.get(key))
        .is_some()
}

/// The config file in use.
fn config_path(cli: &Cli) -> PathBuf {
    cli.config
        .clone()
        .unwrap_or_else(paths::default_config_path)
}

/// Loads the config, tolerating its absence.
fn load(path: &Path) -> Config {
    paths::load_from_path(&path.display().to_string())
        .map(|(config, _)| config)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{log_files, section_has};
    use nanobot_config::Config;

    #[test]
    fn the_log_files_are_the_newest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("old.log"), "old").expect("written");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(dir.path().join("new.log"), "new").expect("written");
        // A subdirectory is not a log.
        std::fs::create_dir(dir.path().join("archive")).expect("created");

        let files = log_files(dir.path());
        let names: Vec<String> = files
            .iter()
            .map(|path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, vec!["new.log".to_string(), "old.log".to_string()]);
    }

    #[test]
    fn a_missing_log_directory_lists_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(log_files(&dir.path().join("absent")).is_empty());
    }

    #[test]
    fn a_channel_section_is_found_by_name() {
        let mut config = Config::default();
        assert!(!section_has(&config, "telegram", "botToken"));
        config
            .channels
            .extra
            .insert("telegram".to_string(), serde_json::json!({"botToken": "x"}));
        assert!(section_has(&config, "telegram", "botToken"));
    }
}
