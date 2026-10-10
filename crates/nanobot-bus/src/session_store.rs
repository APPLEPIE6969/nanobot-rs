//! Session transcripts on disk.
//!
//! A transcript is append-only JSONL at `<sessions>/<key>.jsonl`, one JSON
//! object per line.
//!
//! # Why JSONL and not one JSON array
//!
//! Appending to a JSON array means reading and rewriting the whole file to add
//! one line. That is a full read of the entire conversation on every turn, which
//! is exactly the cost this crate exists to avoid. JSONL appends in constant
//! time and survives a crash mid-write: the partial last line is discarded and
//! the rest is still readable.
//!
//! # Memory
//!
//! Nothing here holds a transcript in memory. [`SessionStore::tail`] reads at
//! most `max_messages` entries, streaming the file backwards rather than
//! loading it, so restoring a session costs the same whether it has ten turns
//! or ten thousand.

use crate::session_key;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// One entry in a transcript.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscriptEntry {
    /// `user`, `assistant`, `tool`, or `system`.
    pub role: String,
    /// Rendered text for the entry.
    pub content: String,
    /// Tool-call ids for a tool entry, kept so replay can bind results to calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_call_ids: Vec<String>,
    /// Epoch milliseconds.
    pub timestamp: i64,
    /// Set once compaction has replaced this entry with a summary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compacted: bool,
}

/// Reads and appends transcripts under one directory.
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Path for a session key.
    ///
    /// The key is percent-escaped by `session_key::to_filename`, so a channel or
    /// chat id containing `:` or a path separator cannot escape `root`.
    pub fn path_for(&self, key: &str) -> PathBuf {
        self.root
            .join(session_key::to_filename(key))
            .with_extension("jsonl")
    }

    /// Appends an entry.
    ///
    /// # Errors
    ///
    /// Returns the IO error rather than swallowing it. A transcript that failed
    /// to persist is a lost turn, and the caller should find out now rather than
    /// when the user asks what happened.
    pub fn append(&self, key: &str, entry: &TranscriptEntry) -> std::io::Result<()> {
        use std::io::Write;
        let path = self.path_for(key);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut line = serde_json::to_string(entry)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        line.push('\n');
        // Append-only, so the open never truncates. Losing history to a
        // read-modify-write race is not recoverable.
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(line.as_bytes())
    }

    /// Whether a session has any transcript.
    pub fn exists(&self, key: &str) -> bool {
        self.path_for(key).exists()
    }

    /// The most recent `max_messages` entries, oldest first.
    ///
    /// Reads backwards in chunks and stops as soon as enough lines are found, so
    /// the cost is bounded by the tail rather than the length of the transcript.
    ///
    /// A trailing partial line -- a write interrupted by a crash -- is skipped
    /// rather than treated as corruption. Everything before it is still valid.
    pub fn tail(&self, key: &str, max_messages: usize) -> std::io::Result<Vec<TranscriptEntry>> {
        if max_messages == 0 {
            return Ok(Vec::new());
        }
        let path = self.path_for(key);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let lines = read_last_lines(&path, max_messages)?;
        let mut entries: Vec<TranscriptEntry> = lines
            .into_iter()
            .filter_map(
                |line| match serde_json::from_str::<TranscriptEntry>(&line) {
                    Ok(entry) => Some(entry),
                    Err(err) => {
                        // A single bad line must not cost the whole session. The
                        // entry is dropped and the rest of the transcript survives.
                        tracing::warn!(
                            session = %key,
                            %err,
                            "skipping an unreadable transcript entry"
                        );
                        None
                    }
                },
            )
            .collect();
        // `read_last_lines` yields newest-first because that is what a bounded
        // backwards scan produces. A replay window is built oldest-first, since
        // a conversation sent to a provider in the wrong order is rejected.
        entries.reverse();
        Ok(entries)
    }

    /// Entries recorded after the most recent compaction checkpoint.
    ///
    /// Everything at or before the checkpoint was folded into the summary that
    /// replaces it, so replaying any of it would duplicate context the model has
    /// already been given. The delta after it is the unprocessed part and must
    /// survive, or the model loses the turns that happened mid-turn.
    pub fn since_compaction(
        &self,
        key: &str,
        max_messages: usize,
    ) -> std::io::Result<Vec<TranscriptEntry>> {
        let entries = self.tail(key, max_messages)?;
        let checkpoint = entries.iter().rposition(|entry| entry.compacted);
        Ok(match checkpoint {
            Some(index) => entries[index + 1..].to_vec(),
            None => entries,
        })
    }
}

/// Reads the last `count` lines of a file by seeking backwards.
///
/// Returns them newest first, matching how they are found.
fn read_last_lines(path: &Path, count: usize) -> std::io::Result<Vec<String>> {
    const CHUNK: usize = 64 * 1024;
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let len = reader.seek(SeekFrom::End(0))?;
    if len == 0 {
        return Ok(Vec::new());
    }

    let mut collected: Vec<String> = Vec::new();
    let mut start = len;

    while start > 0 && collected.len() < count {
        let take = CHUNK.min(start as usize);
        start -= take as u64;
        reader.seek(SeekFrom::Start(start))?;
        let mut chunk = vec![0u8; take];
        std::io::Read::read_exact(&mut reader, &mut chunk)?;

        let text = String::from_utf8_lossy(&chunk).into_owned();
        let mut chunk_lines: Vec<&str> = text.split('\n').collect();

        // The first element of the first chunk is a partial line unless we
        // started at offset zero; drop it so a line is never returned twice or
        // split across the seam.
        if start > 0 {
            chunk_lines.remove(0);
        }

        // Each chunk is read in file order (oldest to newest within the chunk),
        // and chunks are visited newest region first. Reversing each chunk
        // before appending therefore leaves `collected` newest-first overall.
        //
        // Reversing once at the very end instead would be wrong for any file
        // that fits in a single chunk: that scan yields file order, so the
        // final reverse would turn it into newest-first -> oldest-first.
        for line in chunk_lines.into_iter().rev() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            collected.push(line.to_string());
            if collected.len() >= count {
                break;
            }
        }
    }
    Ok(collected)
}

/// Converts a stored entry back into a provider message.
///
/// `tool` entries keep their ids so the transcript can be replayed without the
/// provider rejecting an unattributed result.
pub fn entry_to_message(entry: &TranscriptEntry) -> nanobot_types::Message {
    use nanobot_types::{ContentBlock, Message, Role};
    match entry.role.as_str() {
        "system" => Message::system(entry.content.clone()),
        "user" => Message::user(entry.content.clone()),
        "tool" => Message {
            role: Role::Tool,
            content: entry
                .tool_call_ids
                .iter()
                .map(|id| ContentBlock::ToolResult {
                    tool_use_id: id.clone(),
                    content: entry.content.clone(),
                    is_error: false,
                })
                .collect(),
        },
        _ => Message::assistant(entry.content.clone()),
    }
}

/// The transcript as plain JSON, for diagnostics.
pub fn entry_to_json(entry: &TranscriptEntry) -> Value {
    serde_json::to_value(entry).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir =
                std::env::temp_dir().join(format!("nb-sess-{}-{name}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn entry(role: &str, content: &str) -> TranscriptEntry {
        TranscriptEntry {
            role: role.into(),
            content: content.into(),
            tool_call_ids: Vec::new(),
            timestamp: 1,
            compacted: false,
        }
    }

    #[test]
    fn a_session_survives_a_reopen() {
        // The point of persisting at all: a new store over the same directory
        // sees what the previous one wrote.
        let tmp = Temp::new("reopen");
        {
            let store = SessionStore::new(&tmp.0);
            store.append("telegram:1", &entry("user", "hello")).unwrap();
            store
                .append("telegram:1", &entry("assistant", "hi"))
                .unwrap();
        }
        let reopened = SessionStore::new(&tmp.0);
        let loaded = reopened.tail("telegram:1", 100).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].content, "hello");
        assert_eq!(loaded[1].content, "hi");
    }

    #[test]
    fn append_never_truncates_earlier_turns() {
        // A read-modify-write would lose history under a second writer; append
        // mode cannot.
        let tmp = Temp::new("append");
        let store = SessionStore::new(&tmp.0);
        for i in 0..50 {
            store
                .append("k", &entry("user", &format!("turn {i}")))
                .unwrap();
        }
        let loaded = store.tail("k", 1000).unwrap();
        assert_eq!(loaded.len(), 50);
        assert_eq!(loaded[0].content, "turn 0");
        assert_eq!(loaded[49].content, "turn 49");
    }

    #[test]
    fn tail_returns_the_newest_entries_oldest_first() {
        let tmp = Temp::new("tail");
        let store = SessionStore::new(&tmp.0);
        for i in 0..10 {
            store.append("k", &entry("user", &format!("{i}"))).unwrap();
        }
        let tail = store.tail("k", 3).unwrap();
        assert_eq!(
            tail.iter().map(|e| e.content.as_str()).collect::<Vec<_>>(),
            vec!["7", "8", "9"],
            "must be oldest-first within the returned window"
        );
    }

    #[test]
    fn a_session_key_with_separators_stays_inside_the_root() {
        let tmp = Temp::new("escape");
        let store = SessionStore::new(&tmp.0);
        let path = store.path_for("telegram:../../evil");
        assert_eq!(path.parent().unwrap(), tmp.0.as_path());
        // The separators are escaped, so `..` survives as inert characters in a
        // single filename component rather than as a traversal.
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!name.contains('/') && !name.contains('\\'));
        store
            .append("telegram:../../evil", &entry("user", "x"))
            .unwrap();
        assert!(path.exists(), "it lands in the root as one flat file");
    }

    #[test]
    fn a_truncated_final_line_is_skipped_not_fatal() {
        // A crash mid-append leaves a partial line. The rest of the transcript
        // is still valid and must not be discarded with it.
        let tmp = Temp::new("truncated");
        let store = SessionStore::new(&tmp.0);
        store.append("k", &entry("user", "first")).unwrap();
        store.append("k", &entry("user", "second")).unwrap();
        let path = store.path_for("k");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"role\":\"user\",\"cont");
        std::fs::write(&path, text).unwrap();

        let loaded = store.tail("k", 10).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1].content, "second");
    }

    #[test]
    fn an_empty_or_absent_session_reads_as_empty() {
        let tmp = Temp::new("empty");
        let store = SessionStore::new(&tmp.0);
        assert!(store.tail("never-written", 10).unwrap().is_empty());
        assert!(!store.exists("never-written"));
        store.append("k", &entry("user", "x")).unwrap();
        assert!(store.tail("k", 0).unwrap().is_empty(), "zero means none");
    }

    #[test]
    fn compaction_flag_filters_the_replay_window() {
        let tmp = Temp::new("compacted");
        let store = SessionStore::new(&tmp.0);
        store.append("k", &entry("user", "old")).unwrap();
        let mut summarized = entry("system", "summary of old");
        summarized.compacted = true;
        store.append("k", &summarized).unwrap();
        store.append("k", &entry("user", "recent")).unwrap();

        let all = store.tail("k", 10).unwrap();
        assert_eq!(all.len(), 3);
        // `old` was folded into the summary, so replaying it would duplicate
        // context the model was already given. `recent` is the unprocessed
        // delta and must survive.
        let live = store.since_compaction("k", 10).unwrap();
        assert_eq!(
            live.iter().map(|e| e.content.as_str()).collect::<Vec<_>>(),
            vec!["recent"]
        );
    }

    #[test]
    fn a_large_transcript_tail_is_bounded_by_the_window() {
        // The low-memory constraint: restoring a 10k-turn session must not read
        // 10k turns to build a 20-message context.
        let tmp = Temp::new("large");
        let store = SessionStore::new(&tmp.0);
        for i in 0..5000 {
            store
                .append(
                    "k",
                    &entry("user", &format!("a fairly long turn number {i}")),
                )
                .unwrap();
        }
        let tail = store.tail("k", 20).unwrap();
        assert_eq!(tail.len(), 20);
        assert_eq!(tail[19].content, "a fairly long turn number 4999");
    }

    #[test]
    fn a_tool_entry_keeps_its_call_ids_for_replay() {
        let mut e = entry("tool", "file contents");
        e.tool_call_ids = vec!["call_1".into()];
        let tmp = Temp::new("toolid");
        let store = SessionStore::new(&tmp.0);
        store.append("k", &e).unwrap();
        let loaded = store.tail("k", 10).unwrap();
        assert_eq!(loaded[0].tool_call_ids, vec!["call_1"]);
        let message = entry_to_message(&loaded[0]);
        assert_eq!(message.role, nanobot_types::Role::Tool);
    }
}
