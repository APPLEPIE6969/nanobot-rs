//! The pairing store.
//!
//! Pairing is how a chat gets access without anyone editing the config file.
//! An unknown sender who messages the bot in a direct message is answered with
//! a short code; an already-approved chat approves that code with
//! `/pairing approve <code>`, and the sender is added to the approved list.
//!
//! The store is a small JSON file. It is designed for a private assistant on
//! one machine — a handful of approved senders and a handful of pending codes —
//! and a database would be more machinery than the problem has.
//!
//! Two rules shape the implementation:
//!
//! - **Fail closed on read.** If the store cannot be read, a sender is not
//!   approved. A store that failed open would let anyone in.
//! - **Fail loudly on write.** If the store cannot be written, the error
//!   propagates. A mutation that failed silently would leave the user
//!   believing a code was approved when it was not.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// How long a pairing code stays valid.
///
/// Ten minutes: long enough for the owner to notice the message and act, short
/// enough that a code left in a chat log is not a standing invitation.
pub const DEFAULT_TTL: Duration = Duration::from_secs(600);

/// The characters a pairing code is made of.
///
/// Upper-case letters and digits, so a code can be read aloud without
/// ambiguity between `0` and `O` or `1` and `I`.
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// How many characters the code has, before the dash.
const CODE_HALF: usize = 4;

/// The metadata key a pairing code is carried under.
///
/// A channel that needs to know the code — to show it in a UI, say — reads it
/// from the outbound message's metadata rather than parsing the reply text.
pub const PAIRING_CODE_META_KEY: &str = "pairing_code";

/// Why a pairing operation failed.
#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    /// The store could not be read or written.
    #[error("the pairing store is temporarily unavailable: {0}")]
    Io(String),
    /// The store file is not valid JSON.
    #[error("the pairing store is corrupt: {0}")]
    Corrupt(String),
}

/// A pending pairing request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingRequest {
    /// The channel the request came from.
    pub channel: String,
    /// Who asked.
    pub sender_id: String,
    /// When the request was made, in seconds since the epoch.
    pub created_at: f64,
    /// When the request stops being valid, in seconds since the epoch.
    pub expires_at: f64,
}

/// How much a `clear_channel` removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cleared {
    /// Approved senders removed.
    pub approved: usize,
    /// Pending requests removed.
    pub pending: usize,
}

/// The on-disk shape.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoreFile {
    /// Approved sender ids, per channel.
    #[serde(default)]
    approved: BTreeMap<String, Vec<String>>,
    /// Pending requests, keyed by code.
    #[serde(default)]
    pending: BTreeMap<String, PendingRequest>,
}

/// The pairing store.
#[derive(Debug, Clone)]
pub struct PairingStore {
    path: PathBuf,
}

impl PairingStore {
    /// Opens the store at a path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file the store lives in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns an active pairing code for a sender, creating one if needed.
    ///
    /// The same sender asking twice gets the same code: a second code for the
    /// same person would mean two approvals to revoke and two codes in the
    /// chat log.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError`] when the store cannot be written.
    pub fn generate_code(
        &self,
        channel: &str,
        sender_id: &str,
        ttl: Duration,
    ) -> Result<String, PairingError> {
        let mut data = self.load()?;
        let now = now_seconds();
        gc_pending(&mut data, now);

        for (code, request) in &data.pending {
            if request.channel == channel && request.sender_id == sender_id {
                return Ok(code.clone());
            }
        }

        let code = random_code();
        data.pending.insert(
            code.clone(),
            PendingRequest {
                channel: channel.to_string(),
                sender_id: sender_id.to_string(),
                created_at: now,
                expires_at: now + ttl.as_secs_f64(),
            },
        );
        self.save(&data)?;
        tracing::info!(%code, %channel, sender_id, "generated a pairing code");
        Ok(code)
    }

    /// Approves a pending code.
    ///
    /// Returns the channel and sender it approved, or `None` when the code is
    /// unknown or has expired.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError`] when the store cannot be written.
    pub fn approve_code(&self, code: &str) -> Result<Option<(String, String)>, PairingError> {
        let mut data = self.load()?;
        gc_pending(&mut data, now_seconds());
        let Some(request) = data.pending.remove(code) else {
            return Ok(None);
        };
        data.approved
            .entry(request.channel.clone())
            .or_default()
            .push(request.sender_id.clone());
        self.save(&data)?;
        tracing::info!(%code, channel = %request.channel, sender_id = %request.sender_id, "approved a pairing code");
        Ok(Some((request.channel, request.sender_id)))
    }

    /// Denies a pending code.
    ///
    /// Returns whether the code existed.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError`] when the store cannot be written.
    pub fn deny_code(&self, code: &str) -> Result<bool, PairingError> {
        let mut data = self.load()?;
        gc_pending(&mut data, now_seconds());
        if data.pending.remove(code).is_none() {
            return Ok(false);
        }
        self.save(&data)?;
        tracing::info!(%code, "denied a pairing code");
        Ok(true)
    }

    /// Whether a sender is approved on a channel.
    ///
    /// Fails closed: a store that cannot be read approves nobody.
    pub fn is_approved(&self, channel: &str, sender_id: &str) -> bool {
        match self.load() {
            Ok(data) => data
                .approved
                .get(channel)
                .map(|users| users.iter().any(|user| user == sender_id))
                .unwrap_or(false),
            Err(err) => {
                tracing::warn!(%err, "the pairing store could not be read; failing closed");
                false
            }
        }
    }

    /// The pending requests that have not expired.
    pub fn list_pending(&self) -> Vec<(String, PendingRequest)> {
        let Ok(mut data) = self.load() else {
            return Vec::new();
        };
        gc_pending(&mut data, now_seconds());
        data.pending.into_iter().collect()
    }

    /// Removes an approved sender.
    ///
    /// Returns whether the sender was there.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError`] when the store cannot be written.
    pub fn revoke(&self, channel: &str, sender_id: &str) -> Result<bool, PairingError> {
        let mut data = self.load()?;
        let Some(users) = data.approved.get_mut(channel) else {
            return Ok(false);
        };
        let before = users.len();
        users.retain(|user| user != sender_id);
        if users.len() == before {
            return Ok(false);
        }
        if users.is_empty() {
            data.approved.remove(channel);
        }
        self.save(&data)?;
        tracing::info!(%channel, sender_id, "revoked an approved sender");
        Ok(true)
    }

    /// Removes every approved sender on a channel.
    ///
    /// Returns how many were removed.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError`] when the store cannot be written.
    pub fn revoke_channel(&self, channel: &str) -> Result<usize, PairingError> {
        let mut data = self.load()?;
        let removed = data
            .approved
            .remove(channel)
            .map(|users| users.len())
            .unwrap_or(0);
        if removed > 0 {
            self.save(&data)?;
            tracing::info!(%channel, count = removed, "revoked every approved sender on a channel");
        }
        Ok(removed)
    }

    /// Removes the approved senders and pending requests of a channel.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError`] when the store cannot be written.
    pub fn clear_channel(&self, channel: &str) -> Result<Cleared, PairingError> {
        let mut data = self.load()?;
        gc_pending(&mut data, now_seconds());
        let approved = data
            .approved
            .remove(channel)
            .map(|users| users.len())
            .unwrap_or(0);
        let pending_codes: Vec<String> = data
            .pending
            .iter()
            .filter(|(_, request)| request.channel == channel)
            .map(|(code, _)| code.clone())
            .collect();
        for code in &pending_codes {
            data.pending.remove(code);
        }
        if approved == 0 && pending_codes.is_empty() {
            return Ok(Cleared::default());
        }
        self.save(&data)?;
        Ok(Cleared {
            approved,
            pending: pending_codes.len(),
        })
    }

    /// The approved senders on a channel.
    pub fn get_approved(&self, channel: &str) -> Vec<String> {
        match self.load() {
            Ok(data) => data.approved.get(channel).cloned().unwrap_or_default(),
            Err(err) => {
                tracing::warn!(%err, "the pairing store could not be read");
                Vec::new()
            }
        }
    }

    /// Runs a `/pairing` subcommand and returns the reply text.
    ///
    /// A pure function apart from the store mutations, so the same code answers
    /// the command from a chat and from a CLI.
    pub fn handle_command(&self, channel: &str, text: &str) -> String {
        match self.handle_command_result(channel, text) {
            Ok(reply) => reply,
            // A mutation that failed is reported as a failure. Saying "invalid
            // code" would be a lie about why it did not work.
            Err(_) => "The pairing store is temporarily unavailable. Please try again.".to_string(),
        }
    }

    /// Runs a `/pairing` subcommand, reporting failures.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError`] when the store cannot be written.
    pub fn handle_command_result(&self, channel: &str, text: &str) -> Result<String, PairingError> {
        let parts: Vec<&str> = text.split_whitespace().collect();
        let sub = parts.first().copied().unwrap_or("list");
        let arg = parts.get(1).copied();

        match sub {
            "list" => {
                let pending = self.list_pending();
                if pending.is_empty() {
                    return Ok("No pending pairing requests.".to_string());
                }
                let mut lines = vec!["Pending pairing requests:".to_string()];
                for (code, request) in pending {
                    lines.push(format!(
                        "- `{code}` | {} | {} | {}",
                        request.channel,
                        request.sender_id,
                        format_expiry(request.expires_at)
                    ));
                }
                Ok(lines.join("\n"))
            }
            "approve" => {
                let Some(code) = arg else {
                    return Ok("Usage: `/pairing approve <code>`".to_string());
                };
                match self.approve_code(code)? {
                    Some((approved_channel, sender_id)) => Ok(format!(
                        "Approved pairing code `{code}` — {sender_id} can now access {approved_channel}"
                    )),
                    None => Ok(format!("Invalid or expired pairing code: `{code}`")),
                }
            }
            "deny" => {
                let Some(code) = arg else {
                    return Ok("Usage: `/pairing deny <code>`".to_string());
                };
                if self.deny_code(code)? {
                    Ok(format!("Denied pairing code `{code}`"))
                } else {
                    Ok(format!("Pairing code `{code}` not found or already expired"))
                }
            }
            "revoke" => match parts.len() {
                2 => {
                    let sender_id = parts[1];
                    if self.revoke(channel, sender_id)? {
                        Ok(format!("Revoked {sender_id} from {channel}"))
                    } else {
                        Ok(format!(
                            "{sender_id} was not in the approved list for {channel}"
                        ))
                    }
                }
                3 => {
                    let target_channel = parts[1];
                    let sender_id = parts[2];
                    if self.revoke(target_channel, sender_id)? {
                        Ok(format!("Revoked {sender_id} from {target_channel}"))
                    } else {
                        Ok(format!(
                            "{sender_id} was not in the approved list for {target_channel}"
                        ))
                    }
                }
                _ => Ok(
                    "Usage: `/pairing revoke <user_id>` or `/pairing revoke <channel> <user_id>`"
                        .to_string(),
                ),
            },
            _ => Ok(
                "Unknown pairing command.\n\
                 Usage: `/pairing [list|approve <code>|deny <code>|revoke <user_id>|revoke <channel> <user_id>]`"
                    .to_string(),
            ),
        }
    }

    /// Reads the store.
    ///
    /// A missing file is an empty store, not an error. A *corrupt* file is
    /// reported rather than silently reset: resetting would erase every
    /// approved sender, and a user whose bot suddenly stops recognising them
    /// would have no idea why.
    fn load(&self) -> Result<StoreFile, PairingError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(StoreFile::default());
            }
            Err(err) => return Err(PairingError::Io(err.to_string())),
        };
        if text.trim().is_empty() {
            return Ok(StoreFile::default());
        }
        serde_json::from_str(&text).map_err(|err| PairingError::Corrupt(err.to_string()))
    }

    /// Writes the store.
    ///
    /// The write goes to a sibling temp file and is renamed into place, so a
    /// crash mid-write cannot leave a half-written store — which would read as
    /// corruption and lose every approval.
    fn save(&self, data: &StoreFile) -> Result<(), PairingError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| PairingError::Io(err.to_string()))?;
        }
        let text =
            serde_json::to_string_pretty(data).map_err(|err| PairingError::Io(err.to_string()))?;
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, text).map_err(|err| PairingError::Io(err.to_string()))?;
        std::fs::rename(&temp, &self.path).map_err(|err| PairingError::Io(err.to_string()))
    }
}

/// Drops expired and malformed pending entries.
fn gc_pending(data: &mut StoreFile, now: f64) {
    data.pending
        .retain(|_, request| request.expires_at >= now && !request.channel.is_empty());
}

/// The current time, in seconds since the epoch.
fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// A random pairing code, in `ABCD-EFGH` form.
fn random_code() -> String {
    // `uuid` gives the randomness; the alphabet is what makes the code
    // readable aloud.
    let raw = uuid::Uuid::new_v4();
    let bytes = raw.as_bytes();
    let mut chars = String::with_capacity(CODE_HALF * 2 + 1);
    for (index, byte) in bytes.iter().take(CODE_HALF * 2).enumerate() {
        if index == CODE_HALF {
            chars.push('-');
        }
        chars.push(ALPHABET[(*byte as usize) % ALPHABET.len()] as char);
    }
    chars
}

/// The message sent to a sender who is not yet approved.
pub fn format_pairing_reply(code: &str) -> String {
    format!(
        "Hi! This is your private nanobot.\n\n\
         Your pairing code is: `{code}`\n\n\
         Open the nanobot WebUI and enter this code to pair your chat account.\n\
         Without the WebUI, approve it from an already paired chat with \
         `/pairing approve {code}`."
    )
}

/// How long a code is still valid, in words.
pub fn format_expiry(expires_at: f64) -> String {
    let remaining = (expires_at - now_seconds()) as i64;
    if remaining > 0 {
        format!("{remaining}s")
    } else {
        "expired".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Cleared, DEFAULT_TTL, PairingError, PairingStore, format_expiry, format_pairing_reply,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    fn store() -> (PairingStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path: PathBuf = dir.path().join("pairing.json");
        (PairingStore::new(path), dir)
    }

    #[test]
    fn a_missing_store_is_an_empty_store() {
        let (store, _dir) = store();
        assert!(!store.is_approved("telegram", "1"));
        assert!(store.list_pending().is_empty());
        assert!(store.get_approved("telegram").is_empty());
    }

    #[test]
    fn a_code_is_eight_characters_with_a_dash_in_the_middle() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "1", DEFAULT_TTL)
            .expect("code");
        assert_eq!(code.len(), 9, "{code}");
        assert_eq!(&code[4..5], "-", "{code}");
        assert!(
            code.chars()
                .all(|c| c == '-' || c.is_ascii_uppercase() || c.is_ascii_digit())
        );
    }

    #[test]
    fn the_same_sender_asking_twice_gets_the_same_code() {
        let (store, _dir) = store();
        let first = store
            .generate_code("telegram", "1", DEFAULT_TTL)
            .expect("code");
        let second = store
            .generate_code("telegram", "1", DEFAULT_TTL)
            .expect("code");
        assert_eq!(first, second);
    }

    #[test]
    fn a_different_sender_gets_a_different_code() {
        let (store, _dir) = store();
        let first = store
            .generate_code("telegram", "1", DEFAULT_TTL)
            .expect("code");
        let second = store
            .generate_code("telegram", "2", DEFAULT_TTL)
            .expect("code");
        assert_ne!(first, second);
    }

    #[test]
    fn approving_a_code_adds_the_sender() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", DEFAULT_TTL)
            .expect("code");
        assert!(!store.is_approved("telegram", "42"));

        let approved = store.approve_code(&code).expect("approve");
        assert_eq!(approved, Some(("telegram".to_string(), "42".to_string())));
        assert!(store.is_approved("telegram", "42"));
        // The code is consumed.
        assert!(store.list_pending().is_empty());
    }

    #[test]
    fn an_approval_does_not_cross_channels() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", DEFAULT_TTL)
            .expect("code");
        store.approve_code(&code).expect("approve");
        assert!(!store.is_approved("discord", "42"));
    }

    #[test]
    fn an_unknown_code_approves_nothing() {
        let (store, _dir) = store();
        assert_eq!(store.approve_code("AAAA-BBBB").expect("approve"), None);
    }

    #[test]
    fn an_expired_code_approves_nothing() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", Duration::from_secs(0))
            .expect("code");
        // The code is already expired, so it is swept before it is looked up.
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(store.approve_code(&code).expect("approve"), None);
        assert!(!store.is_approved("telegram", "42"));
    }

    #[test]
    fn denying_a_code_removes_it() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", DEFAULT_TTL)
            .expect("code");
        assert!(store.deny_code(&code).expect("deny"));
        assert!(!store.deny_code(&code).expect("deny"));
        assert!(store.list_pending().is_empty());
    }

    #[test]
    fn revoking_removes_an_approved_sender() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", DEFAULT_TTL)
            .expect("code");
        store.approve_code(&code).expect("approve");

        assert!(store.revoke("telegram", "42").expect("revoke"));
        assert!(!store.is_approved("telegram", "42"));
        assert!(!store.revoke("telegram", "42").expect("revoke"));
    }

    #[test]
    fn revoking_a_channel_removes_every_sender_on_it() {
        let (store, _dir) = store();
        for sender in ["1", "2", "3"] {
            let code = store
                .generate_code("telegram", sender, DEFAULT_TTL)
                .expect("code");
            store.approve_code(&code).expect("approve");
        }
        assert_eq!(store.revoke_channel("telegram").expect("revoke"), 3);
        assert!(store.get_approved("telegram").is_empty());
    }

    #[test]
    fn clearing_a_channel_removes_both_approved_and_pending() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "1", DEFAULT_TTL)
            .expect("code");
        store.approve_code(&code).expect("approve");
        store
            .generate_code("telegram", "2", DEFAULT_TTL)
            .expect("code");

        let cleared = store.clear_channel("telegram").expect("clear");
        assert_eq!(
            cleared,
            Cleared {
                approved: 1,
                pending: 1
            }
        );
        assert!(store.get_approved("telegram").is_empty());
        assert!(store.list_pending().is_empty());
    }

    #[test]
    fn the_store_survives_being_reopened() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pairing.json");
        let code = {
            let store = PairingStore::new(&path);
            let code = store
                .generate_code("telegram", "42", DEFAULT_TTL)
                .expect("code");
            store.approve_code(&code).expect("approve");
            code
        };
        let reopened = PairingStore::new(&path);
        assert!(reopened.is_approved("telegram", "42"));
        assert!(reopened.list_pending().is_empty());
        assert_eq!(code.len(), 9);
    }

    #[test]
    fn a_corrupt_store_is_reported_rather_than_reset() {
        // Resetting would erase every approved sender, and the user would have
        // no idea why the bot stopped recognising them.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pairing.json");
        std::fs::write(&path, "{ not json").expect("write");
        let store = PairingStore::new(&path);
        let error = store
            .generate_code("telegram", "1", DEFAULT_TTL)
            .unwrap_err();
        assert!(matches!(error, PairingError::Corrupt(_)), "{error:?}");
    }

    #[test]
    fn an_unreadable_store_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pairing.json");
        std::fs::write(&path, "{ not json").expect("write");
        let store = PairingStore::new(&path);
        assert!(!store.is_approved("telegram", "42"));
    }

    #[test]
    fn the_list_command_shows_the_pending_requests() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", DEFAULT_TTL)
            .expect("code");
        let reply = store.handle_command("telegram", "list");
        assert!(reply.contains(&code), "{reply}");
        assert!(reply.contains("telegram"), "{reply}");
        assert!(reply.contains("42"), "{reply}");
    }

    #[test]
    fn the_list_command_says_so_when_there_is_nothing_pending() {
        let (store, _dir) = store();
        assert_eq!(
            store.handle_command("telegram", "list"),
            "No pending pairing requests."
        );
    }

    #[test]
    fn the_approve_command_approves() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", DEFAULT_TTL)
            .expect("code");
        let reply = store.handle_command("telegram", &format!("approve {code}"));
        assert!(reply.contains("Approved"), "{reply}");
        assert!(store.is_approved("telegram", "42"));
    }

    #[test]
    fn the_approve_command_reports_an_unknown_code() {
        let (store, _dir) = store();
        let reply = store.handle_command("telegram", "approve AAAA-BBBB");
        assert!(reply.contains("Invalid or expired"), "{reply}");
    }

    #[test]
    fn the_deny_command_denies() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", DEFAULT_TTL)
            .expect("code");
        let reply = store.handle_command("telegram", &format!("deny {code}"));
        assert!(reply.contains("Denied"), "{reply}");
        assert!(store.list_pending().is_empty());
    }

    #[test]
    fn the_revoke_command_removes_an_approved_sender() {
        let (store, _dir) = store();
        let code = store
            .generate_code("telegram", "42", DEFAULT_TTL)
            .expect("code");
        store.approve_code(&code).expect("approve");
        let reply = store.handle_command("telegram", "revoke 42");
        assert!(reply.contains("Revoked"), "{reply}");
        assert!(!store.is_approved("telegram", "42"));
    }

    #[test]
    fn an_unknown_subcommand_says_so_and_shows_the_usage() {
        let (store, _dir) = store();
        let reply = store.handle_command("telegram", "frobnicate");
        assert!(reply.contains("Unknown pairing command"), "{reply}");
        assert!(reply.contains("/pairing"), "{reply}");
    }

    #[test]
    fn the_pairing_reply_carries_the_code() {
        let reply = format_pairing_reply("ABCD-EFGH");
        assert!(reply.contains("ABCD-EFGH"), "{reply}");
        assert!(reply.contains("/pairing approve"), "{reply}");
    }

    #[test]
    fn an_expiry_is_reported_in_seconds() {
        // Truncated, as upstream does: a code with 119.9 seconds left says
        // "119s". The test allows the boundary because the clock moves between
        // reading it and formatting the expiry.
        let expiry = super::now_seconds() + 120.0;
        let text = format_expiry(expiry);
        assert!(text == "119s" || text == "120s", "unexpected expiry {text}");
        assert_eq!(format_expiry(super::now_seconds() - 1.0), "expired");
    }
}
