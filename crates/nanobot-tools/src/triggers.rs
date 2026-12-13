//! Local triggers.
//!
//! A trigger is a named prompt bound to a chat. Where a cron job runs on a
//! *schedule*, a trigger runs when somebody asks for it — from any chat, by
//! name — and it says the same thing every time.
//!
//! They are the answer to "I keep typing the same thing": the prompt is
//! stored once and invoked by name, so it cannot drift between chats or be
//! mistyped.
//!
//! The store is a small JSON file in the instance's data directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A named prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    /// The name it is invoked by.
    pub name: String,
    /// What it says.
    pub prompt: String,
    /// When it was created, in seconds since the epoch.
    #[serde(default)]
    pub created_at: i64,
}

/// The trigger store.
#[derive(Debug, Clone)]
pub struct TriggerStore {
    path: PathBuf,
}

impl TriggerStore {
    /// Opens the store at a path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file the store lives in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every trigger, sorted by name.
    ///
    /// A missing file is an empty store, and a corrupt one is too: a
    /// trigger file the user cannot edit by hand is not worth refusing to
    /// start over.
    pub fn list(&self) -> Vec<Trigger> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let Ok(triggers) = serde_json::from_str::<BTreeMap<String, Trigger>>(&text) else {
            tracing::warn!(
                path = %self.path.display(),
                "the trigger store could not be read; treating it as empty"
            );
            return Vec::new();
        };
        triggers.into_values().collect()
    }

    /// One trigger by name.
    pub fn get(&self, name: &str) -> Option<Trigger> {
        self.list()
            .into_iter()
            .find(|trigger| trigger.name.eq_ignore_ascii_case(name))
    }

    /// Adds or replaces a trigger.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be written.
    pub fn set(&self, name: &str, prompt: &str) -> Result<Trigger, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("a trigger needs a name".to_string());
        }
        if prompt.trim().is_empty() {
            return Err("a trigger needs a prompt".to_string());
        }
        let trigger = Trigger {
            name: name.to_lowercase(),
            prompt: prompt.trim().to_string(),
            created_at: chrono::Utc::now().timestamp(),
        };
        let mut triggers: BTreeMap<String, Trigger> = self
            .list()
            .into_iter()
            .map(|existing| (existing.name.clone(), existing))
            .collect();
        triggers.insert(trigger.name.clone(), trigger.clone());
        self.write(&triggers)?;
        Ok(trigger)
    }

    /// Removes a trigger.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be written.
    pub fn remove(&self, name: &str) -> Result<bool, String> {
        let mut triggers: BTreeMap<String, Trigger> = self
            .list()
            .into_iter()
            .map(|existing| (existing.name.clone(), existing))
            .collect();
        let removed = triggers.remove(&name.trim().to_lowercase()).is_some();
        if removed {
            self.write(&triggers)?;
        }
        Ok(removed)
    }

    /// Writes the store.
    fn write(&self, triggers: &BTreeMap<String, Trigger>) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let text = serde_json::to_string_pretty(triggers).map_err(|err| err.to_string())?;
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, text).map_err(|err| err.to_string())?;
        std::fs::rename(&temp, &self.path).map_err(|err| err.to_string())
    }

    /// The text of a trigger, if it exists.
    pub fn expand(&self, name: &str) -> Option<String> {
        self.get(name).map(|trigger| trigger.prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::TriggerStore;

    fn store() -> (TriggerStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        (TriggerStore::new(dir.path().join("triggers.json")), dir)
    }

    #[test]
    fn a_missing_store_is_empty() {
        let (store, _dir) = store();
        assert!(store.list().is_empty());
        assert!(store.get("anything").is_none());
    }

    #[test]
    fn a_trigger_is_added_and_read_back() {
        let (store, _dir) = store();
        store
            .set("standup", "list yesterday's commits")
            .expect("set");
        let trigger = store.get("standup").expect("the trigger");
        assert_eq!(trigger.prompt, "list yesterday's commits");
    }

    #[test]
    fn a_trigger_name_is_case_insensitive() {
        let (store, _dir) = store();
        store.set("Standup", "hello").expect("set");
        assert!(store.get("standup").is_some());
        assert!(store.get("STANDUP").is_some());
    }

    #[test]
    fn a_trigger_is_replaced_by_setting_it_again() {
        let (store, _dir) = store();
        store.set("standup", "first").expect("set");
        store.set("standup", "second").expect("set");
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.get("standup").expect("the trigger").prompt, "second");
    }

    #[test]
    fn a_trigger_is_removed() {
        let (store, _dir) = store();
        store.set("standup", "hello").expect("set");
        assert!(store.remove("standup").expect("removed"));
        assert!(!store.remove("standup").expect("removed"));
        assert!(store.list().is_empty());
    }

    #[test]
    fn a_trigger_needs_a_name_and_a_prompt() {
        let (store, _dir) = store();
        assert!(store.set("  ", "hello").is_err());
        assert!(store.set("standup", "   ").is_err());
    }

    #[test]
    fn a_trigger_survives_the_store_being_reopened() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("triggers.json");
        {
            let store = TriggerStore::new(&path);
            store
                .set("standup", "list yesterday's commits")
                .expect("set");
        }
        let reopened = TriggerStore::new(&path);
        assert_eq!(
            reopened.expand("standup").as_deref(),
            Some("list yesterday's commits")
        );
    }

    #[test]
    fn a_corrupt_store_is_treated_as_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("triggers.json");
        std::fs::write(&path, "{ not json").expect("written");
        let store = TriggerStore::new(&path);
        assert!(store.list().is_empty());
    }
}
