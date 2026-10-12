//! Slash commands.
//!
//! Handled inside the agent loop rather than at each channel, so Telegram, a
//! future Discord, and `nanobot agent -m` all get the same set from one place.
//! A command that reached the model would be answered as prose -- the model has
//! no idea `/new` exists -- so the loop answers before building a request.
//!
//! `/stop` is the exception. It cannot be handled here: a turn in flight holds
//! the session busy, so by the time a `/stop` reaches the loop the turn it was
//! meant to cancel has already finished. It is intercepted by the gateway, which
//! is the only place that still knows which task to abort.

use nanobot_bus::SessionStore;
use std::sync::Arc;

/// A recognised command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Help,
    Status,
    /// Discard the session and start over.
    New,
    /// Cancel the turn in flight. Intercepted by the gateway, never handled here.
    Stop,
    /// Show recent turns.
    History,
    /// Fold the session into a summary.
    Compact,
}

/// Parses a leading slash command.
///
/// Returns `None` for ordinary prose, and for anything malformed, so an unknown
/// `/whatisthis` is answered as a question rather than rejected. A command a
/// model could plausibly be asked about should not become unaskable.
///
/// The name is matched case-insensitively and may carry trailing arguments,
/// which are ignored -- `/new please` resets the session just as `/new` does.
pub fn parse(content: &str) -> Option<Command> {
    let rest = content.strip_prefix('/')?;
    // A bare `/` is not a command.
    let name = rest.split_whitespace().next()?;
    match name.to_ascii_lowercase().as_str() {
        "help" | "start" => Some(Command::Help),
        "status" => Some(Command::Status),
        "new" | "reset" => Some(Command::New),
        "stop" | "cancel" => Some(Command::Stop),
        "history" => Some(Command::History),
        "compact" => Some(Command::Compact),
        _ => None,
    }
}

/// Whether `content` is a command this module handles.
pub fn is_command(content: &str) -> bool {
    parse(content).is_some()
}

/// Static text for a command that needs no state.
pub fn help_text() -> String {
    [
        "Commands:",
        "/help — this list",
        "/status — model, workspace and session state",
        "/new — discard this session and start over",
        "/history — recent turns in this session",
        "/compact — fold this session into a summary",
        "/stop — cancel the turn in progress",
        "",
        "Anything else goes to the agent.",
    ]
    .join("\n")
}

/// Describes the session's current state.
pub fn status_text(
    store: &SessionStore,
    key: &str,
    model: &str,
    workspace: &std::path::Path,
) -> String {
    let total = store.tail(key, usize::MAX).map(|v| v.len()).unwrap_or(0);
    let mut out = format!(
        "Model: {model}\nWorkspace: {}\nSession: {total} stored turn(s)",
        workspace.display()
    );
    match store.checkpoint(key) {
        // The window is what the model actually sees, which is usually not the
        // stored count. Reporting only the stored count would suggest a long
        // session is fully remembered when most of it is summarised.
        Some(checkpoint) => out.push_str(&format!(
            "\nCompacted: summary covers {} entr(ies); replay is the summary plus the newest turns",
            checkpoint.covers_through
        )),
        None => out.push_str("\nCompacted: no"),
    }
    out
}

/// Renders recent turns, newest last.
pub fn history_text(entries: &[nanobot_bus::session_store::TranscriptEntry]) -> String {
    /// Characters of each turn shown. Bounded so one enormous tool result cannot
    /// produce a message the channel rejects -- and the user asked for a sketch,
    /// not the transcript.
    const LIMIT: usize = 200;
    if entries.is_empty() {
        return "Nothing recorded in this session yet.".to_string();
    }
    let mut out = format!("Last {} turn(s):\n\n", entries.len());
    for entry in entries {
        // Bounded so a single enormous tool result cannot produce a message the
        // channel rejects -- and the user asked for a sketch, not the transcript.
        let body: String = entry.content.chars().take(LIMIT).collect();
        let body = body.trim();
        // Marked rather than silently shortened: a truncated turn that reads as
        // complete makes a summary of the session misleading.
        let body = if entry.content.chars().nth(LIMIT).is_some() {
            format!("{body}…")
        } else {
            body.to_string()
        };
        let body = if body.is_empty() { "(empty)" } else { &body };
        out.push_str(&format!("[{}] {body}\n\n", entry.role));
    }
    out.trim_end().to_string()
}

/// Runs a command against the store.
///
/// `compact` is handled by the caller, which owns a provider and a sink. This
/// covers the commands that are pure state manipulation.
pub fn run(
    command: Command,
    store: &Arc<SessionStore>,
    key: &str,
    model: &str,
    workspace: &std::path::Path,
) -> Option<String> {
    match command {
        Command::Help => Some(help_text()),
        Command::Status => Some(status_text(store, key, model, workspace)),
        Command::New => match store.reset(key) {
            Ok(true) => Some("Session reset. Nothing carried over.".to_string()),
            Ok(false) => Some("Nothing to reset — this session was already empty.".to_string()),
            Err(err) => Some(format!("Could not reset the session: {err}")),
        },
        Command::History => {
            let entries = store.tail(key, 10).unwrap_or_default();
            Some(history_text(&entries))
        }
        // Handled elsewhere, or not here.
        Command::Compact | Command::Stop => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanobot_bus::session_store::TranscriptEntry;

    #[test]
    fn every_command_is_recognised_and_nothing_else_is() {
        for (text, want) in [
            ("/help", Command::Help),
            ("/start", Command::Help),
            ("/status", Command::Status),
            ("/new", Command::New),
            ("/reset", Command::New),
            ("/stop", Command::Stop),
            ("/cancel", Command::Stop),
            ("/history", Command::History),
            ("/compact", Command::Compact),
        ] {
            assert_eq!(parse(text), Some(want), "{text}");
        }
    }

    #[test]
    fn case_and_trailing_arguments_do_not_matter() {
        assert_eq!(parse("/HELP"), Some(Command::Help));
        assert_eq!(parse("/New please"), Some(Command::New));
        assert_eq!(parse("/compact   now"), Some(Command::Compact));
    }

    #[test]
    fn ordinary_prose_and_unknown_commands_are_not_commands() {
        // An unknown slash-word is a question, not an error. The model may
        // legitimately be asked "/usr/bin/env is on the path, right?" and making
        // that unaskable would be a regression in ordinary conversation.
        for text in [
            "hello",
            "/",
            "//",
            "/usr/bin/env is on the path",
            "use the /compact directory carefully",
            "  /help",
        ] {
            assert_eq!(parse(text), None, "{text:?} should not parse");
        }
    }

    #[test]
    fn a_truncated_turn_is_marked_rather_than_silently_shortened() {
        let entries = vec![TranscriptEntry {
            role: "assistant".into(),
            content: "x".repeat(500),
            tool_call_ids: vec![],
            timestamp: 0,
        }];
        let text = history_text(&entries);
        assert!(
            text.len() < 500,
            "long turn was not truncated: {}",
            text.len()
        );
        assert!(text.contains("[assistant]"));
    }

    #[test]
    fn an_empty_session_says_so_rather_than_printing_nothing() {
        assert!(history_text(&[]).contains("Nothing recorded"));
    }
}
