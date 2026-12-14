//! Telegram over long polling.
//!
//! Long polling rather than a webhook. A webhook needs a public HTTPS URL and
//! a certificate, which a desktop or a home network does not have; long polling
//! needs nothing but the token. The cost is one long-held HTTP request, which
//! for a single-user agent is a good trade.
//!
//! # Why the token is never in a URL
//!
//! The Bot API puts the token in the path, so it will appear in any error
//! message that echoes a URL. Errors here are logged through `tracing` with the
//! token stripped, because a token in a log file is a token leaked to whoever
//! can read logs.

use nanobot_types::{InboundMessage, Meta, OutboundMessage};
use serde_json::{Value, json};

/// Telegram's own limit on `getUpdates`; the API rejects longer waits.
const POLL_TIMEOUT_SECONDS: u64 = 50;

/// A failure talking to Telegram.
#[derive(Debug, thiserror::Error)]
pub enum TelegramError {
    #[error("telegram: {0}")]
    Transport(String),
    #[error("telegram returned {code}: {description}")]
    Api { code: i64, description: String },
}

/// The subset of `getUpdates` this channel reads.
///
/// Only the fields routing needs. Carrying the whole update would pull in
/// presence and join-date churn that nothing uses.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub update_id: i64,
    pub chat_id: i64,
    pub message_id: i64,
    pub text: String,
    /// Telegram's forum topic id, when the chat is a forum.
    pub thread_id: Option<i64>,
    pub sender_id: i64,
    /// Whether this is a direct message.
    ///
    /// A direct message from an unknown sender gets a pairing code; a group
    /// message from one does not, because replying there would announce the
    /// bot to everyone in the room.
    pub is_dm: bool,
    /// The audio file to transcribe, when the message is a voice note.
    ///
    /// Telegram's `file_id` is stable for the file, and the path has to be
    /// fetched separately — the Bot API does not put the path in the update.
    pub audio: Option<AudioFile>,
}

/// An audio file attached to a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFile {
    /// Telegram's file id.
    pub file_id: String,
    /// The file's extension, used to tell the transcriber the format.
    ///
    /// Telegram's voice notes are Ogg Opus; an uploaded audio file can be
    /// mp3, m4a, wav or any of a dozen others.
    pub extension: String,
}

impl Update {
    /// Parses one update, or `None` when it carries nothing to answer.
    ///
    /// Returns `None` for edits, joins and reactions rather than treating them
    /// as empty messages. Answering "I don't understand" to a status update
    /// makes the bot look broken.
    pub fn from_value(update: &Value) -> Option<Self> {
        let message = update.get("message")?;
        // Text, or an audio file to transcribe. A message with a photo has
        // neither, and pretending otherwise would prompt a clarification
        // nobody needs.
        let audio = audio_file(message);
        let text = message
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                audio
                    .as_ref()
                    .map(|_| "[voice message — transcribing]".to_string())
            })?;
        let chat_id = message.get("chat")?.get("id")?.as_i64()?;
        Some(Self {
            update_id: update.get("update_id")?.as_i64().unwrap_or(0),
            chat_id,
            message_id: message.get("message_id")?.as_i64().unwrap_or(0),
            text,
            thread_id: message.get("message_thread_id").and_then(Value::as_i64),
            sender_id: message
                .get("from")
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            is_dm: message
                .get("chat")
                .and_then(|chat| chat.get("type"))
                .and_then(Value::as_str)
                .map(|kind| kind == "private")
                .unwrap_or(false),
            audio,
        })
    }

    /// Converts to a bus message.
    ///
    /// A forum topic gets its own session key. Threads inside one chat are
    /// separate conversations; merging them would leak one topic's history into
    /// another's context.
    pub fn to_inbound(&self) -> InboundMessage {
        let mut metadata = Meta::new();
        if let Some(thread) = self.thread_id {
            metadata.insert("message_thread_id".into(), json!(thread));
        }
        InboundMessage {
            channel: "telegram".into(),
            sender_id: self.sender_id.to_string(),
            chat_id: self.chat_id.to_string(),
            content: self.text.clone(),
            media: Vec::new(),
            metadata,
            session_key_override: self
                .thread_id
                .map(|thread| format!("telegram:{}:{}", self.chat_id, thread)),
            require_existing_session: false,
        }
    }
}

/// The audio file on a message, if it has one.
///
/// A voice note, an audio file, and an audio document are all audio; they
/// differ in where the file id lives and what it is called.
fn audio_file(message: &Value) -> Option<AudioFile> {
    let (container, extension) = if let Some(voice) = message.get("voice") {
        (voice, "ogg")
    } else if let Some(audio) = message.get("audio") {
        (
            audio,
            audio
                .get("mime_type")
                .and_then(Value::as_str)
                .and_then(mime_extension)
                .unwrap_or("mp3"),
        )
    } else {
        let document = message.get("document")?;
        let mime = document
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !mime.starts_with("audio/") {
            return None;
        }
        (document, mime_extension(mime).unwrap_or("mp3"))
    };
    let file_id = container.get("file_id")?.as_str()?.to_string();
    if file_id.is_empty() {
        return None;
    }
    Some(AudioFile {
        file_id,
        extension: extension.to_string(),
    })
}

/// The file extension for an audio MIME type.
fn mime_extension(mime: &str) -> Option<&'static str> {
    match mime {
        "audio/ogg" | "audio/opus" => Some("ogg"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Some("m4a"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/webm" => Some("webm"),
        "audio/flac" => Some("flac"),
        "audio/aac" => Some("aac"),
        _ => None,
    }
}

/// Splits a Telegram update array into answerable updates and the next offset.
///
/// The offset must advance past every update seen, including ones skipped as
/// non-text, or the server returns the same batch forever.
pub fn parse_updates(payload: &Value) -> (Vec<Update>, Option<i64>) {
    // The Bot API wraps results in `{ok, result}`, and this is handed the whole
    // response. Reading `as_array` off the top level always yields nothing,
    // because the top level is an object -- the updates arrive, and are then
    // discarded before anyone sees them.
    let Some(items) = payload.get("result").and_then(Value::as_array) else {
        return (Vec::new(), None);
    };
    let mut parsed = Vec::new();
    let mut highest: Option<i64> = None;
    for item in items {
        if let Some(id) = item.get("update_id").and_then(Value::as_i64) {
            highest = Some(match highest {
                Some(current) => current.max(id),
                None => id,
            });
        }
        if let Some(update) = Update::from_value(item) {
            parsed.push(update);
        }
    }
    let offset = highest.map(|id| id + 1);
    (parsed, offset)
}

/// Builds the `getUpdates` request body.
pub fn poll_request_body(offset: Option<i64>) -> Value {
    let mut body = json!({
        "timeout": POLL_TIMEOUT_SECONDS,
        // Only new messages: without this the bot replays its whole backlog on
        // every restart and answers everything again.
        "allowed_updates": ["message"],
    });
    if let Some(offset) = offset {
        body["offset"] = json!(offset);
    }
    body
}

/// Renders an outbound message as a `sendMessage` body.
pub fn send_request_body(message: &OutboundMessage, reply_to: Option<i64>) -> Value {
    let mut body = json!({
        "chat_id": message.chat_id,
        "text": message.content,
        // Long agent answers exceed Telegram's 4096-character message limit and
        // the API returns an error rather than truncating. Splitting is the
        // caller's decision on chunk boundaries, not the API's.
        "disable_web_page_preview": true,
    });
    if let Some(thread) = message.metadata.get("message_thread_id") {
        body["message_thread_id"] = thread.clone();
    }
    if let Some(reply) = reply_to {
        body["reply_to_message_id"] = json!(reply);
    }
    // Convert rather than just enabling a parse mode: a model writes
    // CommonMark (`**bold**`, `# heading`), which Telegram renders
    // literally. HTML over MarkdownV2 because it reserves three characters
    // against MarkdownV2's eighteen, and one unescaped character makes
    // Telegram reject the whole reply -- the worse the failure, the more
    // model-shaped the text. Upstream nanobot makes the same choice.
    body["parse_mode"] = json!("HTML");
    body["text"] = json!(crate::markdown::to_telegram_html(&message.content));
    body
}

/// Whether the content contains a GFM pipe table.
///
/// A table is a header row of pipes followed by a delimiter row such as
/// `|---|---|`. This decides *how* a reply is sent, not what it contains: rich
/// messages render tables natively but cannot be edited in place, so a reply
/// with a table is sent rather than streamed.
pub fn has_markdown_table(text: &str) -> bool {
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if !trimmed.contains('|') {
            continue;
        }
        // The next non-empty line must be the delimiter row: pipes, dashes,
        // and an optional colon for alignment.
        let Some(next) = lines.find(|l| !l.trim().is_empty()) else {
            return false;
        };
        let delimiter = next.trim();
        if delimiter.contains('|')
            && delimiter.contains('-')
            && delimiter.trim_matches('|').split('|').all(|cell| {
                let cell = cell.trim().trim_matches(':');
                !cell.is_empty() && cell.chars().all(|c| c == '-')
            })
        {
            return true;
        }
    }
    false
}

/// Builds a `sendRichMessage` body.
///
/// Raw model markdown goes through untouched. Telegram's own parser renders
/// GFM, including pipe tables as bordered, striped blocks -- so unlike
/// `sendMessage` this needs no conversion step at all, and therefore cannot be
/// defeated by a reserved character the converter forgot to escape.
///
/// Rich messages cannot be edited, so these are finals only. See
/// [`has_markdown_table`].
pub fn rich_request_body(message: &OutboundMessage) -> Value {
    let mut body = json!({
        "chat_id": message.chat_id,
        "rich_message": { "markdown": message.content },
    });
    if let Some(thread) = message.metadata.get("message_thread_id") {
        body["message_thread_id"] = thread.clone();
    }
    body
}

/// Rich messages allow more text than `sendMessage`.
pub const RICH_MAX_LEN: usize = 32_768;
/// Builds a body without `parse_mode`, for the plain-text retry.
///
/// Losing formatting is a far better outcome than losing the reply: Telegram
/// reports a MarkdownV2 parse error as a failed request, so a reply that fails
/// to parse would simply never arrive.
pub fn plain_request_body(message: &OutboundMessage) -> Value {
    let mut body = json!({
        "chat_id": message.chat_id,
        "text": message.content,
        "disable_web_page_preview": true,
    });
    if let Some(thread) = message.metadata.get("message_thread_id") {
        body["message_thread_id"] = thread.clone();
    }
    body
}
/// Splits text into chunks Telegram will accept.
///
/// Breaks on whitespace where possible so a word is not cut in half, which is
/// only cosmetic in Markdown but is visible in a code block.
pub fn split_for_telegram(text: &str, limit: usize) -> Vec<String> {
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for line in text.split_inclusive('\n') {
        // A single line longer than the limit has to be cut somewhere.
        if line.chars().count() > limit {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            for piece in split_hard(line, limit) {
                chunks.push(piece);
            }
            continue;
        }
        if current.chars().count() + line.chars().count() > limit {
            chunks.push(std::mem::take(&mut current));
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Splits on whitespace, falling back to a hard cut.
fn split_hard(line: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for word in line.split_inclusive(' ') {
        if word.chars().count() > limit {
            // A single word longer than the limit has no whitespace to break
            // on. Cutting by character is the only option left: a base64 blob or
            // a stack trace is exactly the case that overflows, and refusing to
            // split it drops the whole reply.
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            out.extend(chunk_by_chars(word, limit));
            continue;
        }
        if current.chars().count() + word.chars().count() > limit {
            out.push(std::mem::take(&mut current));
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Cuts a string into fixed-size pieces, never splitting a character.
fn chunk_by_chars(text: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if current.chars().count() == limit {
            out.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Strips the token from a URL so it cannot reach a log.
///
/// The token is in the path of every Bot API URL, so any error that echoes the
/// URL leaks it.
pub fn redact(url: &str) -> String {
    match url.split_once("/bot") {
        Some((prefix, rest)) => match rest.find('/') {
            // Keep the method path so the log stays diagnosable; drop only the
            // token between `/bot` and the next `/`.
            Some(index) => format!("{prefix}/bot<token>{}", &rest[index..]),
            None => format!("{prefix}/bot<token>"),
        },
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(text: &str, thread: Option<i64>) -> Value {
        let mut message = json!({
            "message_id": 7,
            "chat": {"id": 4242},
            "from": {"id": 99},
            "text": text,
        });
        if let Some(thread) = thread {
            message["message_thread_id"] = json!(thread);
        }
        json!({"update_id": 100, "message": message})
    }

    #[test]
    fn parses_a_text_message() {
        let parsed = Update::from_value(&update("hello", None)).unwrap();
        assert_eq!(parsed.chat_id, 4242);
        assert_eq!(parsed.text, "hello");
        assert_eq!(parsed.sender_id, 99);
    }

    #[test]
    fn ignores_updates_with_nothing_to_answer() {
        // A join or an edit must not become an empty question the agent tries
        // to answer.
        assert!(Update::from_value(&json!({"update_id": 1})).is_none());
        assert!(Update::from_value(&json!({"update_id": 1, "message": {}})).is_none());
        assert!(
            Update::from_value(&json!({
                "update_id": 1, "message": {"message_id": 2, "chat": {"id": 1}, "photo": []}
            }))
            .is_none(),
            "a photo has no text to act on"
        );
    }

    #[test]
    fn a_voice_message_carries_the_audio_to_transcribe() {
        let parsed = Update::from_value(&json!({
            "update_id": 1,
            "message": {
                "message_id": 2,
                "chat": {"id": 1, "type": "private"},
                "from": {"id": 99},
                "voice": {"file_id": "abc123", "duration": 3}
            }
        }))
        .expect("a voice message is answerable");
        let audio = parsed.audio.expect("the audio file");
        assert_eq!(audio.file_id, "abc123");
        assert_eq!(audio.extension, "ogg");
        assert!(parsed.text.contains("voice message"));
    }

    #[test]
    fn an_audio_file_carries_its_format() {
        let parsed = Update::from_value(&json!({
            "update_id": 1,
            "message": {
                "message_id": 2,
                "chat": {"id": 1},
                "audio": {"file_id": "def456", "mime_type": "audio/mpeg"}
            }
        }))
        .expect("an audio message is answerable");
        let audio = parsed.audio.expect("the audio file");
        assert_eq!(audio.file_id, "def456");
        assert_eq!(audio.extension, "mp3");
    }

    #[test]
    fn an_audio_document_is_audio() {
        let parsed = Update::from_value(&json!({
            "update_id": 1,
            "message": {
                "message_id": 2,
                "chat": {"id": 1},
                "document": {"file_id": "ghi789", "mime_type": "audio/wav"}
            }
        }))
        .expect("an audio document is answerable");
        assert_eq!(parsed.audio.expect("the audio file").extension, "wav");
    }

    #[test]
    fn a_document_that_is_not_audio_is_not_a_message() {
        assert!(
            Update::from_value(&json!({
                "update_id": 1,
                "message": {
                    "message_id": 2,
                    "chat": {"id": 1},
                    "document": {"file_id": "x", "mime_type": "application/pdf"}
                }
            }))
            .is_none(),
            "a PDF is not something to transcribe"
        );
    }

    #[test]
    fn a_forum_topic_gets_its_own_session() {
        let inbound = Update::from_value(&update("hi", Some(11)))
            .unwrap()
            .to_inbound();
        assert_eq!(inbound.channel, "telegram");
        assert_eq!(inbound.chat_id, "4242");
        assert_eq!(
            inbound.session_key_override.as_deref(),
            Some("telegram:4242:11"),
            "threads are separate conversations"
        );
    }

    #[test]
    fn a_plain_chat_gets_no_override() {
        let inbound = Update::from_value(&update("hi", None))
            .unwrap()
            .to_inbound();
        assert!(inbound.session_key_override.is_none());
    }

    #[test]
    fn offset_advances_past_skipped_updates() {
        // Skipped-but-unacknowledged updates would be returned again forever.
        // The payload is the full `{ok, result}` envelope, not the bare array:
        // an earlier version of this test passed the array and so passed
        // against a parser that silently discarded every real response.
        let payload = json!({
            "ok": true,
            "result": [
                {"update_id": 1, "message": {"message_id": 1, "chat": {"id": 1}, "text": "a"}},
                {"update_id": 2},
                {"update_id": 3, "message": {"message_id": 3, "chat": {"id": 1}, "text": "b"}}
            ]
        });
        let (parsed, offset) = parse_updates(&payload);
        assert_eq!(parsed.len(), 2);
        assert_eq!(offset, Some(4));
    }

    #[test]
    fn a_real_response_envelope_yields_its_updates() {
        // Captured shape from the live API. This is the input that matters;
        // the array-only case above is the one that hid the bug.
        //
        // Synthetic ids, deliberately. A real account id in a fixture is
        // personal data committed to a repository, and it outlives the bug that
        // motivated the test.
        const TEST_USER_ID: i64 = 100_000_001;
        let payload = json!({
            "ok": true,
            "result": [{
                "update_id": 48011178,
                "message": {
                    "message_id": 1,
                    "from": {"id": TEST_USER_ID, "is_bot": false, "first_name": "Someone"},
                    "chat": {"id": TEST_USER_ID, "type": "private"},
                    "date": 1791723129,
                    "text": "/start",
                    "entities": [{"offset": 0, "length": 6, "type": "bot_command"}]
                }
            }]
        });
        let (parsed, offset) = parse_updates(&payload);
        assert_eq!(
            parsed.len(),
            1,
            "a wrapped response must not parse as empty"
        );
        assert_eq!(parsed[0].text, "/start");
        assert_eq!(parsed[0].sender_id, TEST_USER_ID);
        assert_eq!(offset, Some(48011179));
    }

    #[test]
    fn a_bare_array_is_not_a_response() {
        // Defensive: given the wrong shape, return nothing rather than guessing.
        let (parsed, offset) = parse_updates(&json!([{"update_id": 1}]));
        assert!(parsed.is_empty());
        assert_eq!(offset, None);
    }

    #[test]
    fn first_poll_sends_no_offset() {
        let body = poll_request_body(None);
        assert!(body.get("offset").is_none());
        assert_eq!(body["timeout"], POLL_TIMEOUT_SECONDS);
        assert_eq!(body["allowed_updates"], json!(["message"]));
    }

    #[test]
    fn later_polls_advance_the_offset() {
        assert_eq!(poll_request_body(Some(42))["offset"], json!(42));
    }

    #[test]
    fn send_body_carries_thread_and_reply() {
        let mut message = OutboundMessage::text("telegram", "4242", "hi");
        message
            .metadata
            .insert("message_thread_id".into(), json!(11));
        let body = send_request_body(&message, Some(7));
        assert_eq!(body["chat_id"], "4242");
        assert_eq!(body["text"], "hi");
        assert_eq!(body["message_thread_id"], json!(11));
        assert_eq!(body["reply_to_message_id"], json!(7));
    }

    #[test]
    fn short_text_is_one_chunk() {
        assert_eq!(split_for_telegram("hello", 100), vec!["hello"]);
    }

    #[test]
    fn long_text_splits_without_exceeding_the_limit() {
        let text = "word ".repeat(500);
        let chunks = split_for_telegram(&text, 100);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(
                chunk.chars().count() <= 100,
                "chunk of {} chars exceeds the limit",
                chunk.chars().count()
            );
        }
        // Nothing lost in the split.
        assert_eq!(chunks.join(""), text);
    }

    #[test]
    fn a_single_overlong_line_is_still_split() {
        let text = "x".repeat(500);
        let chunks = split_for_telegram(&text, 100);
        assert!(chunks.len() >= 5);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 100);
        }
        assert_eq!(chunks.join(""), text);
    }

    #[test]
    fn the_token_never_survives_into_an_error() {
        // The token is in the path, so any URL echoed into a log leaks it.
        let url = "https://api.telegram.org/bot123456:ABC-DEF/getUpdates";
        let redacted = redact(url);
        assert!(
            !redacted.contains("123456:ABC-DEF"),
            "token leaked: {redacted}"
        );
        assert!(redacted.contains("/bot<token>"), "got {redacted}");
    }

    #[test]
    fn redaction_leaves_an_unexpected_url_alone() {
        assert_eq!(redact("https://example.com/x"), "https://example.com/x");
    }
}

#[cfg(test)]
mod rich_tests {
    use super::*;
    use nanobot_types::OutboundMessage;

    fn msg(text: &str) -> OutboundMessage {
        OutboundMessage::text("telegram", "4242", text)
    }

    /// The `sendMessage` ceiling, for comparison.
    const PLAIN_LIMIT: usize = 4096;

    #[test]
    fn a_pipe_table_with_a_delimiter_row_is_detected() {
        let text = "| Item | Price |\n|------|-------|\n| ham  | $3.99 |";
        assert!(has_markdown_table(text));
    }

    #[test]
    fn alignment_markers_are_accepted() {
        assert!(has_markdown_table("| a | b |\n|:--|--:|\n| 1 | 2 |"));
        assert!(has_markdown_table("| a | b |\n| :--- | ---: |\n| 1 | 2 |"));
    }

    #[test]
    fn a_piped_line_without_a_delimiter_is_not_a_table() {
        // A single row of pipes is prose, not a table. Gating on this keeps
        // ordinary replies on the streaming path, where they can be edited.
        assert!(!has_markdown_table("| a | b |\n| 1 | 2 |"));
        assert!(!has_markdown_table("value | other | value |"));
    }

    #[test]
    fn a_separator_without_a_header_is_not_a_table() {
        assert!(!has_markdown_table("|---|---|\n| 1 | 2 |"));
    }

    #[test]
    fn ordinary_prose_is_not_a_table() {
        assert!(!has_markdown_table("Just a normal reply with | a pipe."));
        assert!(!has_markdown_table(""));
    }

    #[test]
    fn a_table_anywhere_in_a_long_reply_is_found() {
        let text = "Intro paragraph.\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\nClosing.";
        assert!(has_markdown_table(text));
    }

    #[test]
    fn the_rich_body_passes_markdown_through_unconverted() {
        // The point of rich messages: Telegram's own parser handles the GFM,
        // so there is no conversion step to get wrong.
        let mut message = msg("**bold** & <tag>");
        message
            .metadata
            .insert("message_thread_id".into(), json!(11));
        let body = rich_request_body(&message);
        assert_eq!(body["rich_message"]["markdown"], "**bold** & <tag>");
        assert_eq!(body["chat_id"], "4242");
        assert_eq!(body["message_thread_id"], json!(11));
        assert!(
            body.get("parse_mode").is_none(),
            "rich messages carry markdown, not a parse mode"
        );
    }

    #[test]
    fn the_rich_limit_is_larger_than_the_plain_one() {
        // Both are documented API limits, pinned so a change to either is deliberate.
        // The rich path's ceiling is eight times the plain one, which is why a
        // long answer with a table is not split into eight messages.
        assert_eq!(RICH_MAX_LEN, 32_768);
        assert_eq!(PLAIN_LIMIT, 4096);
    }
    #[test]
    fn a_long_line_is_cut_rather_than_dropped() {
        // A single line longer than the limit has to be cut somewhere. Cutting
        // is better than dropping: the user would lose the whole reply.
        let line = "x".repeat(250);
        let chunks = split_for_telegram(&line, 100);
        assert_eq!(chunks.len(), 3, "{chunks:?}");
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 100, "a chunk was too long");
        }
        assert_eq!(chunks.concat(), line, "characters were lost in the cut");
    }

    #[test]
    fn two_lines_that_together_exceed_the_limit_become_two_chunks() {
        // Two short lines that together are over the limit become two chunks.
        let text = "aaaa\nbbbb";
        let chunks = split_for_telegram(text, 6);
        assert_eq!(chunks.len(), 2, "{chunks:?}");
        // The line separator stays with its line, so the chunks reassemble exactly.
        assert_eq!(chunks[0], "aaaa\n");
    }

    #[test]
    fn a_reply_exactly_at_the_limit_is_not_split() {
        let text = "x".repeat(100);
        let chunks = split_for_telegram(&text, 100);
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        assert_eq!(chunks[0], text);
    }

    #[test]
    fn trailing_text_is_not_lost_when_the_reply_is_split() {
        let text = format!("{}\n{}", "a".repeat(120), "tail");
        let chunks = split_for_telegram(&text, 100);
        assert!(chunks.len() >= 2, "{chunks:?}");
        assert!(
            chunks.last().unwrap().contains("tail"),
            "the tail was lost: {chunks:?}"
        );
    }

    #[test]
    fn a_word_longer_than_the_limit_is_broken_by_character() {
        // A URL or a base64 blob is one word with no spaces. It has to be cut
        // by character, or the reply is lost entirely.
        let word = "y".repeat(250);
        let chunks = split_for_telegram(&word, 100);
        assert_eq!(chunks.len(), 3, "{chunks:?}");
        assert_eq!(chunks.concat(), word);
    }

    #[test]
    fn a_redacted_url_keeps_the_method_path() {
        // The path is what makes the log diagnosable; only the token goes.
        let redacted = redact("https://api.telegram.org/bot123456:ABCDEF/getUpdates?x=1");
        assert!(!redacted.contains("123456"), "{redacted}");
        assert!(!redacted.contains("ABCDEF"), "{redacted}");
        assert!(redacted.contains("/getUpdates"), "{redacted}");
    }

    #[test]
    fn a_url_with_a_token_and_nothing_after_it_is_redacted() {
        let redacted = redact("https://api.telegram.org/bot123456:ABCDEF");
        assert!(!redacted.contains("123456"), "{redacted}");
        assert!(!redacted.contains("ABCDEF"), "{redacted}");
    }

    #[test]
    fn a_url_with_no_token_is_left_alone() {
        let url = "https://api.telegram.org/getMe";
        assert_eq!(redact(url), url);
    }

    #[test]
    fn a_forum_thread_id_is_sent_when_the_metadata_carries_one() {
        // A Telegram forum topic is addressed by the thread id, without it the
        // reply lands in the main chat instead of the topic.
        let mut message = OutboundMessage::text("telegram", "4242", "hi");
        message
            .metadata
            .insert("message_thread_id".to_string(), serde_json::json!(77));
        let body = send_request_body(&message, None);
        assert_eq!(body["message_thread_id"], 77);
    }

    #[test]
    fn no_thread_id_is_sent_when_there_is_none() {
        let message = OutboundMessage::text("telegram", "4242", "hi");
        let body = send_request_body(&message, None);
        assert!(body.get("message_thread_id").is_none());
    }
}
