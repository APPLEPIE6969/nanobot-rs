//! Session key derivation.
//!
//! A session key identifies one conversation thread. It is the primary storage
//! key: sessions, cron bindings, and local triggers all hang off it.
//!
//! Upstream defaults to `<channel>:<chat_id>`. Channels may override it when
//! their notion of "conversation" is narrower than the chat — for example a
//! per-thread session inside a Telegram group.

/// Key used when `unifiedSession` is on: every channel shares one session.
pub const UNIFIED_SESSION_KEY: &str = "unified";

/// Derives the session key for an inbound message's channel and chat.
///
/// The separator is `:` and neither part may contain it: channel names are
/// validated to be identifier-like and chat ids come from transports. Encoding
/// the pair as `<channel>:<chat_id>` keeps the key readable in logs and in
/// on-disk paths, which matters when debugging by hand.
pub fn derive(channel: &str, chat_id: &str) -> String {
    format!("{channel}:{chat_id}")
}

/// Splits a derived key back into its parts.
///
/// Returns `None` for a key without the separator, so callers can distinguish a
/// well-formed key from a hand-written or malformed one.
pub fn parse(key: &str) -> Option<(&str, &str)> {
    key.split_once(':')
}

/// Whether `key` is a well-formed derived key.
pub fn is_well_formed(key: &str) -> bool {
    parse(key).is_some_and(|(channel, chat)| !channel.is_empty() && !chat.is_empty())
}

/// Builds a filesystem-safe directory name for a session key.
///
/// Session files live at `<data-dir>/sessions/<workspace-id>/<key>.jsonl`, so a
/// key containing `:` or path separators has to be encoded. Uses percent-style
/// escaping for the characters that would otherwise traverse directories.
pub fn to_filename(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for ch in key.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ':' => out.push_str("%3A"),
            '/' => out.push_str("%2F"),
            '\\' => out.push_str("%5C"),
            c if c.is_control() => out.push_str(&format!("%{:02X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Reverses [`to_filename`].
///
/// Returns `None` on a malformed escape sequence rather than guessing, so a
/// corrupted session directory cannot silently resolve to the wrong session.
pub fn from_filename(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_channel_colon_chat() {
        assert_eq!(derive("telegram", "12345"), "telegram:12345");
        assert_eq!(derive("discord", "c1"), "discord:c1");
    }

    #[test]
    fn parse_round_trips() {
        let key = derive("slack", "C0123");
        assert_eq!(parse(&key), Some(("slack", "C0123")));
    }

    #[test]
    fn parse_rejects_key_without_separator() {
        assert_eq!(parse("nocolon"), None);
        assert!(!is_well_formed("nocolon"));
    }

    #[test]
    fn well_formed_requires_both_parts() {
        assert!(is_well_formed("a:b"));
        assert!(!is_well_formed(":b"), "empty channel");
        assert!(!is_well_formed("a:"), "empty chat");
    }

    #[test]
    fn filename_escapes_path_separators() {
        let name = to_filename("telegram:12345");
        assert_eq!(name, "telegram%3A12345");
        assert!(!name.contains('/'));
        assert!(!name.contains('\\'));
    }

    #[test]
    fn filename_escapes_percent_first_so_round_trip_works() {
        // A literal `%` must encode to `%25`, otherwise decoding is ambiguous.
        let name = to_filename("a%b:c");
        assert_eq!(name, "a%25b%3Ac");
        assert_eq!(from_filename(&name).as_deref(), Some("a%b:c"));
    }

    #[test]
    fn filename_escapes_backslash_and_control_chars() {
        assert_eq!(to_filename("a\\b"), "a%5Cb");
        assert_eq!(to_filename("a\nb"), "a%0Ab");
    }

    #[test]
    fn filename_round_trips_across_unified_key() {
        let name = to_filename(UNIFIED_SESSION_KEY);
        assert_eq!(from_filename(&name).as_deref(), Some(UNIFIED_SESSION_KEY));
    }

    #[test]
    fn from_filename_rejects_malformed_escape() {
        assert_eq!(from_filename("abc%2"), None);
        assert_eq!(from_filename("abc%ZZ"), None);
    }
}
