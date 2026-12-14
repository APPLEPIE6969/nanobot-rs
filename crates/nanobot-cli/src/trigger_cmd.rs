//! The `nanobot trigger` command.
//!
//! A trigger is a named prompt stored in the instance's data directory. The
//! same command that manages them on the command line runs them in a chat:
//! `/trigger standup` sends the stored prompt as an ordinary turn.
//!
//! The CLI and the agent share one store, so a trigger added here is available
//! to the gateway without a restart — the store reads the file on every access.

use std::path::PathBuf;

use clap::Subcommand;
use nanobot_config::paths;
use nanobot_tools::TriggerStore;

use crate::Cli;

/// What to do with the triggers.
#[derive(Debug, Clone, Subcommand)]
pub enum TriggerCommand {
    /// List the stored triggers.
    List,
    /// Store a prompt under a name.
    Add {
        /// The name it is invoked by.
        name: String,
        /// What it says.
        prompt: String,
    },
    /// Remove a trigger.
    Remove {
        /// The name to remove.
        name: String,
    },
}

/// Runs the command.
///
/// # Errors
///
/// Returns an error when the store cannot be written.
pub fn run(cli: &Cli, command: &TriggerCommand) -> Result<(), Box<dyn std::error::Error>> {
    let store = TriggerStore::new(store_path(cli));
    match command {
        TriggerCommand::List => {
            let triggers = store.list();
            if triggers.is_empty() {
                println!("No triggers are stored.");
                return Ok(());
            }
            for trigger in triggers {
                println!("  {} — {}", trigger.name, trigger.prompt);
            }
        }
        TriggerCommand::Add { name, prompt } => {
            let trigger = store.set(name, prompt)?;
            println!("Stored trigger '{}'.", trigger.name);
        }
        TriggerCommand::Remove { name } => {
            if store.remove(name)? {
                println!("Removed trigger '{name}'.");
            } else {
                println!("No trigger named '{name}'.");
            }
        }
    }
    Ok(())
}

/// Where the trigger store lives.
///
/// Beside the config, so a second instance pointed at a different config gets
/// its own triggers rather than sharing the first one's.
pub fn store_path(cli: &Cli) -> PathBuf {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(paths::default_config_path);
    paths::runtime_data_dir(&config_path).join("triggers.json")
}
