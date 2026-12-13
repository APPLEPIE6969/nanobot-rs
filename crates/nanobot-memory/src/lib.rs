//! Long-term memory.
//!
//! Three files, and each has a job:
//!
//! - `memory/MEMORY.md` — what the agent has learned that stays true. It is
//!   rewritten wholesale by a consolidation run, so it has to be *good*, not
//!   merely long.
//! - `memory/history.jsonl` — an append-only log of everything, with a
//!   cursor. It is the raw material a consolidation reads, and it is what the
//!   `memory` skill searches when the user asks what was said earlier.
//! - `memory/.dream_cursor` — how far the last consolidation got.
//!
//! The consolidation is a *rewrite*, not an append. A memory that only grows
//! is a transcript with a different filename: within a few runs it is mostly
//! stale, and the agent spends its context reading things that stopped being
//! true.
//!
//! Every consolidation snapshots the old `MEMORY.md` first. A consolidation is
//! a model call, and a model call can be wrong; without a snapshot, "the agent
//! forgot what I told it" is not a bug you can fix.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The maximum length of one history entry.
///
/// A history entry is model-facing text. An unbounded one — a pasted file, a
/// runaway tool result — would be written to disk and then read back into a
/// request.
pub const MAX_HISTORY_ENTRY_CHARS: usize = 4_000;

/// The instruction the consolidation is given.
pub const CONSOLIDATE_PROMPT: &str = "\
You maintain the agent's long-term memory.

You are given the current memory and a log of recent events. Rewrite the memory
so that it contains only what is still true and worth keeping.

Rules:
- Keep facts about the user: preferences, constraints, how they want things
  done, who they are.
- Keep ongoing projects and what was decided about them.
- Drop anything that was superseded, resolved, or was a one-off.
- Drop anything you inferred rather than were told.
- Write it as plain notes. No preamble, no headings that say what the file
  is. Short.
- If nothing in the log is worth remembering, return the current memory
  unchanged.

Reply with the new memory and nothing else.";

/// Why a memory operation failed.
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    /// The files could not be read or written.
    #[error("the memory files could not be used: {0}")]
    Io(String),
    /// The model could not be reached, or said something unusable.
    #[error("the consolidation failed: {0}")]
    Consolidation(String),
}

/// One entry in the history log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// The entry's position in the log.
    pub cursor: u64,
    /// When it was written, in seconds since the epoch.
    pub timestamp: i64,
    /// What happened.
    pub content: String,
}

/// A snapshot of `MEMORY.md`, kept so a bad consolidation can be undone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamSnapshot {
    /// A short id, used to restore it.
    pub id: String,
    /// When it was taken, in seconds since the epoch.
    pub timestamp: i64,
    /// The memory as it was.
    pub content: String,
}

/// The memory files.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    /// The workspace directory.
    workspace: PathBuf,
}

impl MemoryStore {
    /// Opens the store for a workspace.
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
        }
    }

    /// The `memory` directory.
    pub fn directory(&self) -> PathBuf {
        self.workspace.join("memory")
    }

    /// The durable memory file.
    pub fn memory_file(&self) -> PathBuf {
        self.directory().join("MEMORY.md")
    }

    /// The append-only history log.
    pub fn history_file(&self) -> PathBuf {
        self.directory().join("history.jsonl")
    }

    /// The cursor file.
    fn cursor_file(&self) -> PathBuf {
        self.directory().join(".dream_cursor")
    }

    /// The directory of snapshots.
    fn snapshots_directory(&self) -> PathBuf {
        self.directory().join(".dream_snapshots")
    }

    /// Reads the durable memory.
    pub fn read_memory(&self) -> String {
        std::fs::read_to_string(self.memory_file()).unwrap_or_default()
    }

    /// Writes the durable memory.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be written.
    pub fn write_memory(&self, content: &str) -> Result<(), MemoryError> {
        let path = self.memory_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| MemoryError::Io(err.to_string()))?;
        }
        std::fs::write(&path, content).map_err(|err| MemoryError::Io(err.to_string()))
    }

    /// The block the prompt carries.
    ///
    /// Empty when there is no memory yet: an empty section tells the model
    /// that memory is a thing it could have and does not have.
    pub fn memory_context(&self) -> String {
        let memory = self.read_memory();
        if memory.trim().is_empty() {
            return String::new();
        }
        format!("## Long-term Memory\n{memory}")
    }

    /// Appends an entry to the history log.
    ///
    /// Returns the entry's cursor.
    ///
    /// # Errors
    ///
    /// Returns an error when the log cannot be written.
    pub fn append_history(&self, content: &str) -> Result<u64, MemoryError> {
        let content: String = content.chars().take(MAX_HISTORY_ENTRY_CHARS).collect();
        let cursor = self.next_cursor();
        let entry = HistoryEntry {
            cursor,
            timestamp: chrono::Utc::now().timestamp(),
            content,
        };
        let path = self.history_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| MemoryError::Io(err.to_string()))?;
        }
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| MemoryError::Io(err.to_string()))?;
        let mut line =
            serde_json::to_string(&entry).map_err(|err| MemoryError::Io(err.to_string()))?;
        line.push('\n');
        file.write_all(line.as_bytes())
            .map_err(|err| MemoryError::Io(err.to_string()))?;
        Ok(cursor)
    }

    /// The entries since a cursor.
    ///
    /// A malformed line is skipped rather than failing the read: a log with
    /// one bad line is still a log, and refusing to read it would lose every
    /// entry after the bad one too.
    pub fn read_history_since(&self, cursor: u64) -> Vec<HistoryEntry> {
        let Ok(text) = std::fs::read_to_string(self.history_file()) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<HistoryEntry>(line).ok())
            .filter(|entry| entry.cursor > cursor)
            .collect()
    }

    /// Every entry in the log.
    pub fn read_history(&self) -> Vec<HistoryEntry> {
        self.read_history_since(0)
    }

    /// How far the last consolidation got.
    pub fn cursor(&self) -> u64 {
        std::fs::read_to_string(self.cursor_file())
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    /// The next cursor the log will use.
    fn next_cursor(&self) -> u64 {
        self.read_history()
            .last()
            .map(|entry| entry.cursor + 1)
            .unwrap_or(1)
    }

    /// Takes a snapshot of the current memory.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot cannot be written.
    pub fn snapshot(&self) -> Result<DreamSnapshot, MemoryError> {
        let content = self.read_memory();
        let timestamp = chrono::Utc::now().timestamp();
        let id = snapshot_id(&content, timestamp);
        let directory = self.snapshots_directory();
        std::fs::create_dir_all(&directory).map_err(|err| MemoryError::Io(err.to_string()))?;
        let path = directory.join(format!("{id}.md"));
        std::fs::write(&path, &content).map_err(|err| MemoryError::Io(err.to_string()))?;
        Ok(DreamSnapshot {
            id,
            timestamp,
            content,
        })
    }

    /// The snapshots, newest first.
    pub fn snapshots(&self) -> Vec<DreamSnapshot> {
        let Ok(entries) = std::fs::read_dir(self.snapshots_directory()) else {
            return Vec::new();
        };
        let mut snapshots: Vec<DreamSnapshot> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let timestamp = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|since| since.as_secs() as i64)
                .unwrap_or(0);
            snapshots.push(DreamSnapshot {
                id: id.to_string(),
                timestamp,
                content,
            });
        }
        snapshots.sort_by_key(|snapshot| std::cmp::Reverse(snapshot.timestamp));
        snapshots
    }

    /// Restores a snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot does not exist or cannot be written.
    pub fn restore(&self, id: &str) -> Result<DreamSnapshot, MemoryError> {
        let path = self.snapshots_directory().join(format!("{id}.md"));
        if !path.exists() {
            return Err(MemoryError::Io(format!("no snapshot with id '{id}'")));
        }
        let content =
            std::fs::read_to_string(&path).map_err(|err| MemoryError::Io(err.to_string()))?;
        self.write_memory(&content)?;
        Ok(DreamSnapshot {
            id: id.to_string(),
            timestamp: 0,
            content,
        })
    }

    /// Records how far the consolidation got.
    ///
    /// # Errors
    ///
    /// Returns an error when the cursor cannot be written.
    pub fn set_cursor(&self, cursor: u64) -> Result<(), MemoryError> {
        let path = self.cursor_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| MemoryError::Io(err.to_string()))?;
        }
        std::fs::write(&path, cursor.to_string()).map_err(|err| MemoryError::Io(err.to_string()))
    }

    /// The entries a consolidation should read.
    pub fn pending_history(&self) -> Vec<HistoryEntry> {
        self.read_history_since(self.cursor())
    }

    /// The prompt the consolidation is given.
    pub fn consolidate_prompt(&self) -> String {
        let memory = self.read_memory();
        let entries = self.pending_history();
        let mut log = String::new();
        for entry in entries {
            log.push_str(&format!("[{}] {}\n", entry.timestamp, entry.content));
        }
        format!(
            "Current memory:\n\n{}\n\nRecent events:\n\n{}",
            if memory.is_empty() {
                "(empty)"
            } else {
                &memory
            },
            if log.is_empty() { "(none)" } else { &log }
        )
    }

    /// Writes a consolidated memory and advances the cursor.
    ///
    /// The snapshot is taken *first*: a consolidation that goes wrong must be
    /// undoable, and the undo is the previous file.
    ///
    /// # Errors
    ///
    /// Returns an error when the files cannot be written.
    pub fn commit_consolidation(
        &self,
        new_memory: &str,
        cursor: u64,
    ) -> Result<DreamSnapshot, MemoryError> {
        let snapshot = self.snapshot()?;
        self.write_memory(new_memory)?;
        self.set_cursor(cursor)?;
        Ok(snapshot)
    }
}

/// A short id for a snapshot.
///
/// Derived from the content and the timestamp, so two snapshots of the same
/// memory taken at different times get different ids.
fn snapshot_id(content: &str, timestamp: i64) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut hasher);
    timestamp.hash(&mut hasher);
    let hash = hasher.finish();
    format!("{timestamp:x}-{hash:016x}")
}

/// The workspace's memory directory.
pub fn memory_directory(workspace: &Path) -> PathBuf {
    workspace.join("memory")
}

#[cfg(test)]
mod tests {
    use super::{
        CONSOLIDATE_PROMPT, DreamSnapshot, HistoryEntry, MAX_HISTORY_ENTRY_CHARS, MemoryError,
        MemoryStore,
    };

    fn store() -> (MemoryStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        (MemoryStore::new(dir.path()), dir)
    }

    #[test]
    fn an_empty_store_has_no_memory() {
        let (store, _dir) = store();
        assert!(store.read_memory().is_empty());
        assert!(store.memory_context().is_empty());
    }

    #[test]
    fn memory_is_read_back() {
        let (store, _dir) = store();
        store
            .write_memory("The user prefers concise answers.")
            .expect("written");
        assert_eq!(store.read_memory(), "The user prefers concise answers.");
        assert!(store.memory_context().contains("Long-term Memory"));
    }

    #[test]
    fn a_history_entry_gets_a_cursor() {
        let (store, _dir) = store();
        assert_eq!(store.append_history("first").expect("appended"), 1);
        assert_eq!(store.append_history("second").expect("appended"), 2);
        let entries = store.read_history();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].content, "first");
        assert_eq!(entries[1].cursor, 2);
    }

    #[test]
    fn a_history_entry_is_bounded() {
        let (store, _dir) = store();
        let long = "x".repeat(MAX_HISTORY_ENTRY_CHARS + 500);
        store.append_history(&long).expect("appended");
        let entries = store.read_history();
        assert_eq!(entries[0].content.chars().count(), MAX_HISTORY_ENTRY_CHARS);
    }

    #[test]
    fn the_cursor_selects_what_a_consolidation_reads() {
        let (store, _dir) = store();
        store.append_history("one").expect("appended");
        store.append_history("two").expect("appended");
        assert_eq!(store.pending_history().len(), 2);

        store.set_cursor(1).expect("cursor set");
        let pending = store.pending_history();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].content, "two");
    }

    #[test]
    fn a_consolidation_takes_a_snapshot_first() {
        let (store, _dir) = store();
        store.write_memory("old memory").expect("written");
        let snapshot = store
            .commit_consolidation("new memory", 5)
            .expect("committed");

        assert_eq!(store.read_memory(), "new memory");
        assert_eq!(snapshot.content, "old memory");
        assert_eq!(store.cursor(), 5);
        // And it can be undone.
        store.restore(&snapshot.id).expect("restored");
        assert_eq!(store.read_memory(), "old memory");
    }

    #[test]
    fn the_snapshots_are_listed_newest_first() {
        let (store, _dir) = store();
        store.write_memory("one").expect("written");
        store.snapshot().expect("snapshot");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        store.write_memory("two").expect("written");
        store.snapshot().expect("snapshot");

        let snapshots = store.snapshots();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].content, "two");
        assert_eq!(snapshots[1].content, "one");
    }

    #[test]
    fn restoring_a_snapshot_that_does_not_exist_is_an_error() {
        let (store, _dir) = store();
        let error = store.restore("nope").unwrap_err();
        assert!(matches!(error, MemoryError::Io(_)), "{error:?}");
    }

    #[test]
    fn a_malformed_history_line_does_not_lose_the_rest() {
        let (store, _dir) = store();
        store.append_history("good one").expect("appended");
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(store.history_file())
                .expect("opened");
            file.write_all(b"{ not json\n").expect("written");
        }
        store.append_history("good two").expect("appended");

        let entries = store.read_history();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].content, "good one");
        assert_eq!(entries[1].content, "good two");
    }

    #[test]
    fn the_consolidation_prompt_carries_the_memory_and_the_log() {
        let (store, _dir) = store();
        store
            .write_memory("the user likes brevity")
            .expect("written");
        store.append_history("they asked again").expect("appended");

        let prompt = store.consolidate_prompt();
        assert!(prompt.contains("the user likes brevity"), "{prompt}");
        assert!(prompt.contains("they asked again"), "{prompt}");
    }

    #[test]
    fn the_consolidation_prompt_says_so_when_there_is_nothing() {
        let (store, _dir) = store();
        let prompt = store.consolidate_prompt();
        assert!(prompt.contains("(empty)"), "{prompt}");
        assert!(prompt.contains("(none)"), "{prompt}");
    }

    #[test]
    fn the_consolidation_instruction_asks_for_a_rewrite() {
        assert!(CONSOLIDATE_PROMPT.contains("Rewrite the memory"));
        assert!(CONSOLIDATE_PROMPT.contains("nothing else"));
    }

    #[test]
    fn a_history_entry_round_trips() {
        let entry = HistoryEntry {
            cursor: 3,
            timestamp: 1_700_000_000,
            content: "something happened".to_string(),
        };
        let text = serde_json::to_string(&entry).expect("serialised");
        let back: HistoryEntry = serde_json::from_str(&text).expect("parsed");
        assert_eq!(entry, back);
    }

    #[test]
    fn a_snapshot_round_trips() {
        let snapshot = DreamSnapshot {
            id: "abc".to_string(),
            timestamp: 1_700_000_000,
            content: "memory".to_string(),
        };
        let text = serde_json::to_string(&snapshot).expect("serialised");
        let back: DreamSnapshot = serde_json::from_str(&text).expect("parsed");
        assert_eq!(snapshot, back);
    }
}
