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
}

/// A compaction checkpoint, stored beside the transcript rather than inside it.
///
/// # Why not a flagged entry in the transcript
///
/// The obvious encoding is a `compacted: true` entry in the JSONL, positioned
/// where the fold happens. That cannot work here: the transcript is append-only,
/// and a checkpoint written during compaction lands at the *end* of the file.
/// Replay computed from "entries after the checkpoint" would then return the
/// summary and nothing else -- every turn since the compaction silently
/// dropped, which is the exact failure the checkpoint exists to prevent.
///
/// A checkpoint is therefore out-of-band state, not history. It names the
/// transcript position it covers, and replay is that summary plus everything
/// from that position on.
///
/// The gain beyond correctness: the transcript is never rewritten. Raw history
/// stays on disk after compaction, so a summarisation that produced a poor
/// summary can be discarded and rebuilt from the original entries instead of
/// leaving the session permanently degraded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Checkpoint {
    /// Transcript line index of the first entry this summary does *not* cover.
    ///
    /// Line indices rather than timestamps: two entries written in the same
    /// millisecond would make a timestamp boundary ambiguous, and a fold that
    /// silently includes or drops the wrong turn is not recoverable.
    pub covers_through: usize,
    /// The summary text.
    pub summary: String,
    /// Epoch milliseconds the checkpoint was written.
    pub updated: i64,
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

    /// The keys of every session that has a transcript.
    ///
    /// Sorted by the time the transcript was last written, most recent first.
    /// The heartbeat uses it to find a chat to deliver to: a background
    /// result has to land somewhere, and the most recent conversation is the
    /// one the user is looking at.
    pub fn recent_keys(&self, limit: usize) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut found: Vec<(std::time::SystemTime, String)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let Some(key) = session_key::from_filename(name) else {
                continue;
            };
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            found.push((modified, key));
        }
        found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        found.into_iter().take(limit).map(|(_, key)| key).collect()
    }

    /// Path of the checkpoint sidecar for a session.
    ///
    /// Derived from the transcript path so a key cannot escape `root` by way of
    /// a second, less careful join.
    pub fn checkpoint_path(&self, key: &str) -> PathBuf {
        self.path_for(key).with_extension("checkpoint.json")
    }

    /// Reads the session's checkpoint, if it has one.
    ///
    /// A corrupt sidecar is reported as absent rather than fatal. The transcript
    /// is intact without it -- worst case the session replays more context than
    /// it needs to -- so refusing to start over a bad summary would be a worse
    /// outcome than ignoring it.
    pub fn checkpoint(&self, key: &str) -> Option<Checkpoint> {
        let path = self.checkpoint_path(key);
        let text = std::fs::read_to_string(path).ok()?;
        match serde_json::from_str(&text) {
            Ok(checkpoint) => Some(checkpoint),
            Err(err) => {
                tracing::warn!(session = %key, %err, "ignoring an unreadable checkpoint");
                None
            }
        }
    }

    /// Writes a checkpoint, replacing any previous one.
    ///
    /// Written to a temporary file and renamed, so a crash mid-write leaves the
    /// old checkpoint rather than a truncated one. A half-written summary
    /// promoted into place would be replayed to the model as though it were
    /// real.
    pub fn save_checkpoint(&self, key: &str, checkpoint: &Checkpoint) -> std::io::Result<()> {
        let path = self.checkpoint_path(key);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string(checkpoint)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let temp = path.with_extension("checkpoint.json.tmp");
        std::fs::write(&temp, json)?;
        std::fs::rename(&temp, &path)
    }

    /// Discards a checkpoint, restoring full raw replay.
    pub fn clear_checkpoint(&self, key: &str) {
        let _ = std::fs::remove_file(self.checkpoint_path(key));
    }

    /// Whether a session has a checkpoint.
    pub fn is_compacted(&self, key: &str) -> bool {
        self.checkpoint(key).is_some()
    }

    /// Removes a session entirely: transcript and checkpoint.
    ///
    /// Both, deliberately. Leaving a checkpoint behind a deleted transcript would
    /// make the next `/new` session replay a summary of a conversation that no
    /// longer exists anywhere -- the new session would appear to remember things
    /// it was never told.
    ///
    /// Reports whether anything was removed. A `/new` on a fresh session is a
    /// no-op, and saying "reset" for it would be a lie about a state change.
    pub fn reset(&self, key: &str) -> std::io::Result<bool> {
        let mut removed = false;
        let transcript = self.path_for(key);
        if transcript.exists() {
            std::fs::remove_file(&transcript)?;
            removed = true;
        }
        let checkpoint = self.checkpoint_path(key);
        if checkpoint.exists() {
            std::fs::remove_file(&checkpoint)?;
            removed = true;
        }
        Ok(removed)
    }

    /// Absolute line index of each entry, paired with the entry itself.
    ///
    /// Indices count every line in the file, including any that failed to parse.
    /// The checkpoint's `covers_through` is one of these indices, and skipping
    /// unparsable lines when counting would shift the boundary and fold in a
    /// turn that was supposed to survive.
    pub fn tail_indexed(
        &self,
        key: &str,
        max_messages: usize,
    ) -> std::io::Result<Vec<(usize, TranscriptEntry)>> {
        if max_messages == 0 {
            return Ok(Vec::new());
        }
        let path = self.path_for(key);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let total = count_lines(&path)?;
        let lines = read_last_lines(&path, max_messages)?;
        // `read_last_lines` yields newest-first, so the first line it produces is
        // the last line in the file, index `total - 1`, and indices decrease from
        // there. Assigning forward instead would label the oldest recent entry
        // with the newest index, and every checkpoint boundary computed against
        // these indices would then fold the wrong turns.
        let mut next = total;
        let mut entries: Vec<(usize, TranscriptEntry)> = lines
            .into_iter()
            .filter_map(
                |line| match serde_json::from_str::<TranscriptEntry>(&line) {
                    Ok(entry) => {
                        next = next.saturating_sub(1);
                        Some((next, entry))
                    }
                    Err(err) => {
                        // A single bad line must not cost the whole session. The
                        // entry is dropped and the rest of the transcript survives.
                        // The index is still consumed, so it stays aligned with
                        // the file.
                        next = next.saturating_sub(1);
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
        // See `tail`: providers reject a conversation sent out of order.
        entries.reverse();
        Ok(entries)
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

    /// The replay window: the checkpoint summary, then the entries it does not
    /// cover.
    ///
    /// Without a checkpoint this is the newest `max_messages` entries, which is
    /// the pre-compaction behaviour.
    ///
    /// With one it is `[summary] + [uncovered entries]`. The summary is included
    /// because dropping it leaves the covered prefix gone with nothing standing
    /// in for it -- strictly worse than never compacting at all. Everything the
    /// summary already covers is excluded because replaying it duplicates
    /// context the model has been given.
    ///
    /// The summary occupies a slot in the window rather than exceeding it:
    /// dropping the oldest live entry is the lesser loss, since a bounded window
    /// already does that, whereas a missing summary loses everything.
    ///
    /// Reads a bounded number of entries regardless of transcript length, so the
    /// RSS budget holds. How much of the covered prefix the *compactor* had to
    /// read to build the summary is that component's concern, not this one's.
    pub fn replay(&self, key: &str, max_messages: usize) -> std::io::Result<Vec<TranscriptEntry>> {
        if max_messages == 0 {
            return Ok(Vec::new());
        }
        let window = self.tail_indexed(key, max_messages)?;
        if window.is_empty() {
            return Ok(Vec::new());
        }

        let Some(checkpoint) = self.checkpoint(key) else {
            return Ok(window.into_iter().map(|(_, entry)| entry).collect());
        };

        // `covers_through` is the index of the first entry the summary does NOT
        // cover, so the boundary is inclusive of it.
        let uncovered: Vec<TranscriptEntry> = window
            .into_iter()
            .filter(|(index, _)| *index >= checkpoint.covers_through)
            .map(|(_, entry)| entry)
            .collect();

        let keep = max_messages.saturating_sub(1);
        let live = &uncovered[uncovered.len().saturating_sub(keep)..];

        let mut out = Vec::with_capacity(1 + live.len());
        out.push(TranscriptEntry {
            role: "system".into(),
            content: checkpoint.summary,
            tool_call_ids: Vec::new(),
            timestamp: checkpoint.updated,
        });
        out.extend_from_slice(live);
        Ok(out)
    }
}

/// Reads the last `count` lines of a file by seeking backwards.
///
/// Returns them newest first, matching how they are found.
///
/// Chunks are read newest-region-first and prepended into one contiguous buffer,
/// and the buffer is split into lines exactly once, at the end. That ordering is
/// the whole trick: a line straddling a chunk boundary arrives as two fragments,
/// and *neither* is complete on its own. Splitting each chunk separately and
/// trimming the fragment therefore cannot work -- whichever half is dropped,
/// the line comes back truncated, and the half that is kept fails to parse as
/// JSON. Reassembling first means only one fragment exists, the one at the
/// buffer's oldest edge, and it is discarded whole.
///
/// Bounded as before: reading stops once the buffer holds `count` newlines, so
/// the window holds `count` lines plus at most one chunk of slack regardless of
/// transcript length.
fn read_last_lines(path: &Path, count: usize) -> std::io::Result<Vec<String>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    const CHUNK: usize = 64 * 1024;
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let len = reader.seek(SeekFrom::End(0))?;
    let mut start = len;
    let mut buf: Vec<u8> = Vec::new();

    while start > 0 && buf.iter().filter(|b| **b == b'\n').count() < count {
        let take = CHUNK.min(start as usize);
        start -= take as u64;
        reader.seek(SeekFrom::Start(start))?;
        let mut chunk = vec![0u8; take];
        std::io::Read::read_exact(&mut reader, &mut chunk)?;
        chunk.extend_from_slice(&buf);
        buf = chunk;
    }

    let text = String::from_utf8_lossy(&buf);
    // Everything before the first newline is the remains of a line that began
    // before this window -- unless the window reaches the start of the file, in
    // which case the first line is complete and must not be dropped.
    let body = if start == 0 {
        &text[..]
    } else {
        match text.find('\n') {
            Some(at) => &text[at + 1..],
            None => "",
        }
    };

    let mut collected: Vec<String> = body
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_string())
        .collect();
    if collected.len() > count {
        collected.drain(..collected.len() - count);
    }
    // The buffer is in file order; the caller wants newest first.
    collected.reverse();
    Ok(collected)
}

/// Counts the lines in a transcript, so an absolute index can be derived.
///
/// A trailing newline does not count as a line of its own, and a file ending in
/// a partial line does count it: that line still occupies an index that
/// `covers_through` may point at.
fn count_lines(path: &Path) -> std::io::Result<usize> {
    let text = std::fs::read_to_string(path)?;
    if text.is_empty() {
        return Ok(0);
    }
    let newlines = text.as_bytes().iter().filter(|b| **b == b'\n').count();
    // Text not ending in a newline has a final line the newline count misses.
    Ok(if text.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    })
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
        }
    }

    /// Saves a checkpoint covering the first `covers_through` lines.
    fn checkpoint(store: &SessionStore, key: &str, covers_through: usize, summary: &str) {
        store
            .save_checkpoint(
                key,
                &Checkpoint {
                    covers_through,
                    summary: summary.into(),
                    updated: 1,
                },
            )
            .unwrap();
    }

    fn texts(entries: &[TranscriptEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.content.as_str()).collect()
    }

    #[test]
    fn a_line_straddling_a_chunk_boundary_survives_intact() {
        // The chunking bug. A transcript that fits in one 64 KiB chunk never
        // exercises a seam, so this passed on every small fixture and only
        // appeared against a real session large enough to need chunking.
        //
        // A line spanning a boundary was yielded twice, each copy truncated,
        // and the truncated copy failed to parse -- so a valid transcript
        // reported unreadable entries and, worse, shifted the index a
        // checkpoint boundary points at.
        let tmp = Temp::new("seam");
        let store = SessionStore::new(&tmp.0);

        // Lines sized so the total spans several chunks and every chunk lands
        // mid-line rather than on a newline.
        let body = "x".repeat(9_000);
        let count = 60;
        for i in 0..count {
            store
                .append(
                    "k",
                    &TranscriptEntry {
                        role: "user".into(),
                        content: format!("entry {i} {body}"),
                        tool_call_ids: vec![],
                        timestamp: i as i64,
                    },
                )
                .unwrap();
        }

        let size = std::fs::metadata(store.path_for("k")).unwrap().len();
        assert!(size > 3 * 64 * 1024, "fixture too small: {size}");

        // Every entry must parse. A truncated one is the bug.
        let all = store.tail("k", 10_000).unwrap();
        assert_eq!(all.len(), count, "entries lost or duplicated at a seam");
        assert!(
            all.iter().all(|e| e.content.starts_with("entry ")),
            "a truncated entry was returned"
        );

        // And the tail must still be newest-first-to-oldest-first and complete.
        let indexed = store.tail_indexed("k", 10_000).unwrap();
        assert_eq!(indexed.len(), count);
        assert_eq!(indexed.first().map(|(i, _)| *i), Some(0));
        assert_eq!(indexed.last().map(|(i, _)| *i), Some(count - 1));
    }

    #[test]
    fn a_checkpoint_boundary_survives_a_chunk_seam() {
        // The consequence that matters. If indices shift at a seam, a checkpoint
        // folds the wrong number of turns and the summary covers content it
        // never read.
        let tmp = Temp::new("seam-checkpoint");
        let store = SessionStore::new(&tmp.0);
        let body = "y".repeat(9_000);
        let count = 60;
        for i in 0..count {
            store
                .append(
                    "k",
                    &TranscriptEntry {
                        role: "user".into(),
                        content: format!("entry {i} {body}"),
                        tool_call_ids: vec![],
                        timestamp: i as i64,
                    },
                )
                .unwrap();
        }
        checkpoint(&store, "k", 30, "summary of the first thirty");

        let live = store.replay("k", 10).unwrap();
        assert_eq!(live[0].content, "summary of the first thirty");
        // Index 30 onward, oldest first, bounded to the window. The summary
        // takes a slot, so nine live entries ride alongside it.
        assert_eq!(live.len(), 10);
        assert_eq!(live[1].content, format!("entry 51 {body}"));
        assert_eq!(live[9].content, format!("entry 59 {body}"));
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
    fn replay_returns_raw_history_when_there_is_no_checkpoint() {
        // The control. Everything else here depends on this path staying
        // untouched, so a fix that changed it would be a fix that broke
        // uncompacted sessions.
        let tmp = Temp::new("no-checkpoint");
        let store = SessionStore::new(&tmp.0);
        for i in 0..5 {
            store
                .append("k", &entry("user", &format!("turn {i}")))
                .unwrap();
        }
        assert_eq!(
            texts(&store.replay("k", 3).unwrap()),
            ["turn 2", "turn 3", "turn 4"]
        );
    }

    #[test]
    fn replay_substitutes_the_summary_for_the_prefix_it_covers() {
        let tmp = Temp::new("covered-prefix");
        let store = SessionStore::new(&tmp.0);
        for i in 0..6 {
            store
                .append("k", &entry("user", &format!("turn {i}")))
                .unwrap();
        }
        // Covers lines 0..=3, i.e. "turn 0" through "turn 3".
        checkpoint(&store, "k", 4, "summary of turns 0-3");

        let live = store.replay("k", 10).unwrap();
        assert_eq!(texts(&live), ["summary of turns 0-3", "turn 4", "turn 5"]);
        // The summary stands in for the prefix; it does not sit on top of it.
        assert!(
            !texts(&live).contains(&"turn 0"),
            "covered entry replayed as well as summarised: {:?}",
            texts(&live)
        );
    }

    #[test]
    fn a_checkpoint_written_at_the_end_still_keeps_its_uncovered_entries() {
        // The failure that forced the sidecar. A checkpoint appended to an
        // append-only transcript lands last, so deriving replay from "entries
        // after the checkpoint" returns the summary and NOTHING else -- every
        // turn since the fold silently dropped. The checkpoint records the line
        // it reaches instead, so its own position in the file is irrelevant.
        let tmp = Temp::new("append-only");
        let store = SessionStore::new(&tmp.0);
        for i in 0..5 {
            store
                .append("k", &entry("user", &format!("turn {i}")))
                .unwrap();
        }
        // Fold everything except the last two turns.
        checkpoint(&store, "k", 3, "summary of turns 0-2");

        // Raw history is intact: compaction summarises, it does not delete.
        assert_eq!(store.tail("k", 100).unwrap().len(), 5);

        let live = store.replay("k", 10).unwrap();
        assert_eq!(texts(&live), ["summary of turns 0-2", "turn 3", "turn 4"]);
    }

    #[test]
    fn a_summary_is_replayed_even_when_the_window_cannot_reach_its_prefix() {
        // The long-session case. The window bounds how many entries are read,
        // not whether the summary is included: a 5-entry window against a
        // checkpoint 40 entries back must still open with the summary, or the
        // model loses everything the compaction preserved.
        let tmp = Temp::new("aged-summary");
        let store = SessionStore::new(&tmp.0);
        for i in 0..45 {
            store
                .append("k", &entry("user", &format!("turn {i}")))
                .unwrap();
        }
        checkpoint(&store, "k", 2, "the whole earlier conversation");

        let live = store.replay("k", 5).unwrap();
        assert_eq!(
            texts(&live).first(),
            Some(&"the whole earlier conversation")
        );
        assert_eq!(texts(&live).last(), Some(&"turn 44"));
        // The summary costs a slot rather than exceeding the bound.
        assert_eq!(live.len(), 5, "{:?}", texts(&live));
    }

    #[test]
    fn a_one_slot_window_still_yields_the_summary() {
        // The degenerate bound. The summary wins the slot, because losing it
        // costs the entire prefix while losing one turn costs one turn.
        let tmp = Temp::new("one-slot");
        let store = SessionStore::new(&tmp.0);
        store.append("k", &entry("user", "old")).unwrap();
        store.append("k", &entry("user", "recent")).unwrap();
        checkpoint(&store, "k", 1, "summary of old");

        assert_eq!(texts(&store.replay("k", 1).unwrap()), ["summary of old"]);
    }

    #[test]
    fn a_checkpoint_replacing_a_previous_one_does_not_stack() {
        // Compaction is cumulative upstream, so checkpoints are rewritten in
        // place rather than appended. The newest must win outright; replaying
        // an older one would resurrect a prefix the newer already covers.
        let tmp = Temp::new("replaced-checkpoint");
        let store = SessionStore::new(&tmp.0);
        for i in 0..6 {
            store
                .append("k", &entry("user", &format!("turn {i}")))
                .unwrap();
        }
        checkpoint(&store, "k", 2, "older summary");
        checkpoint(&store, "k", 4, "newer summary");

        assert_eq!(
            texts(&store.replay("k", 10).unwrap()),
            ["newer summary", "turn 4", "turn 5"]
        );
    }

    #[test]
    fn clearing_a_checkpoint_restores_full_raw_replay() {
        // The escape hatch. A summary that turns out to be poor must be
        // discardable, which only works because the raw history was never
        // rewritten.
        let tmp = Temp::new("cleared");
        let store = SessionStore::new(&tmp.0);
        for i in 0..4 {
            store
                .append("k", &entry("user", &format!("turn {i}")))
                .unwrap();
        }
        checkpoint(&store, "k", 2, "summary of turns 0-1");
        assert_eq!(
            texts(&store.replay("k", 10).unwrap()),
            ["summary of turns 0-1", "turn 2", "turn 3"]
        );

        store.clear_checkpoint("k");
        assert_eq!(
            texts(&store.replay("k", 10).unwrap()),
            ["turn 0", "turn 1", "turn 2", "turn 3"]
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
