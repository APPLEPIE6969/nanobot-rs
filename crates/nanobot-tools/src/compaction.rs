//! Folding a long transcript into a checkpoint summary.
//!
//! Two things are deliberately separate:
//!
//! - **What to fold** is decided here, from the transcript and the previous
//!   checkpoint.
//! - **How to replay it** belongs to [`nanobot_bus::SessionStore::replay`], which
//!   only needs the checkpoint's `covers_through`.
//!
//! Keeping them apart is what lets the transcript stay append-only. Compaction
//! summarises history; it never rewrites it. A summary that turns out to be poor
//! can be discarded and rebuilt from the original entries, which is impossible
//! once the prefix has been deleted.

use nanobot_bus::{
    SessionStore,
    session_store::{Checkpoint, TranscriptEntry},
};
use nanobot_provider::{CompletionRequest, EventSink, GenerationSettings, Provider};
use std::sync::Arc;

/// Tuning for [`Compactor`].
#[derive(Debug, Clone)]
pub struct CompactionConfig {
    /// Entries left untouched after the fold point.
    ///
    /// These stay live rather than being summarised. A turn that happened
    /// mid-turn must survive compaction, or the model loses it entirely.
    pub keep_recent: usize,

    /// Most entries folded into one summary.
    ///
    /// Bounds the summarisation request. The transcript itself stays intact, so
    /// a session longer than this compacts repeatedly rather than in one pass.
    pub fold_window: usize,

    /// Hard cap on summary length in characters.
    ///
    /// A summary that grows without bound defeats the purpose of compacting.
    pub max_summary_chars: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            keep_recent: 6,
            fold_window: 40,
            max_summary_chars: 4_000,
        }
    }
}

/// What a compaction did.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionReport {
    /// Entries folded into the summary.
    pub folded: usize,
    /// Transcript line index of the first entry left uncovered.
    pub covers_through: usize,
    /// False when the model call failed and a raw fallback was written.
    ///
    /// The checkpoint still advances either way: a failed compaction that does
    /// not move the boundary leaves the context stuck at the same size, which is
    /// the failure compaction exists to fix.
    pub summarised: bool,
    /// Characters in the stored summary.
    pub summary_chars: usize,
}

/// Folds transcripts into checkpoints.
pub struct Compactor {
    provider: Arc<dyn Provider>,
    model: String,
    config: CompactionConfig,
}

impl Compactor {
    pub fn new(
        provider: Arc<dyn Provider>,
        model: impl Into<String>,
        config: CompactionConfig,
    ) -> Self {
        Self {
            provider,
            model: model.into(),
            config,
        }
    }

    /// Compacts `key` if there is enough uncovered history to be worth it.
    ///
    /// Returns `None` when the session is already within `keep_recent`, which is
    /// the common case: `/compact` on a short conversation is a no-op rather than
    /// a summary of nothing.
    pub async fn compact(
        &self,
        store: &SessionStore,
        key: &str,
        sink: &mut dyn EventSink,
    ) -> std::io::Result<Option<CompactionReport>> {
        // One extra to tell "exactly at the limit" from "over it".
        let window =
            store.tail_indexed(key, self.config.fold_window + self.config.keep_recent + 1)?;
        if window.is_empty() {
            return Ok(None);
        }

        // Fold only what the previous checkpoint does not already cover.
        let already = store
            .checkpoint(key)
            .map(|checkpoint| checkpoint.covers_through)
            .unwrap_or(0);
        let uncovered: Vec<(usize, TranscriptEntry)> = window
            .into_iter()
            .filter(|(index, _)| *index >= already)
            .collect();

        if uncovered.len() <= self.config.keep_recent {
            return Ok(None);
        }

        let foldable = (uncovered.len() - self.config.keep_recent).min(self.config.fold_window);
        let (folded, live) = uncovered.split_at(foldable);
        let previous = store.checkpoint(key).map(|checkpoint| checkpoint.summary);

        let (material, first_rendered) = self.render(folded, previous.as_deref());
        let (summary, summarised) = match self.summarise(&material, sink).await {
            Ok(text) if !text.trim().is_empty() => {
                (truncate(&text, self.config.max_summary_chars), true)
            }
            // A failed or empty summary still advances the checkpoint, carrying
            // the previous summary plus a raw excerpt. Dropping the history
            // instead would make one bad model call permanent.
            _ => (
                truncate(
                    &fallback(previous.as_deref(), folded),
                    self.config.max_summary_chars,
                ),
                false,
            ),
        };

        // `covers_through` is the index of the first entry the summary does *not*
        // cover. When the whole stretch was rendered, that is the fold point. When
        // the budget excluded the oldest entries, those were never summarised,
        // so the boundary retreats to the first entry the model actually saw --
        // otherwise replay skips them and they are lost with no summary standing
        // in for them.
        let covers_through = if summarised && first_rendered > 0 {
            folded[first_rendered].0
        } else {
            live[0].0
        };

        store.save_checkpoint(
            key,
            &Checkpoint {
                covers_through,
                summary: summary.clone(),
                updated: now_millis(),
            },
        )?;

        Ok(Some(CompactionReport {
            folded: folded.len(),
            covers_through,
            summarised,
            summary_chars: summary.len(),
        }))
    }

    /// Renders the material a summariser sees, and reports where in `folded` it
    /// started.
    ///
    /// That index is load-bearing. The checkpoint must only advance past content
    /// the summary actually read; if the boundary is set from the fold point
    /// regardless, entries the budget excluded are silently dropped from replay
    /// while the checkpoint claims they were summarised -- the prefix gone and
    /// the replacement missing, which is the failure compaction exists to avoid.
    ///
    /// Tool traffic is included deliberately: folding only the questions and
    /// answers leaves the model holding conclusions with none of the evidence
    /// behind them, which is worse than not compacting at all.
    ///
    /// The material is budgeted, and the *newest* folded entries are kept first.
    /// An unbounded render makes the summarisation request as large as the
    /// conversation that triggered it, so the summary call fails on precisely the
    /// sessions that needed compacting -- and the fallback, which is verbatim
    /// text rather than a summary, saves the turn while making compaction
    /// useless. Keeping the newest end is safe precisely because the boundary
    /// reported here stops the checkpoint from advancing over the rest, so a
    /// later compaction picks up whatever this one had to leave behind.
    fn render(
        &self,
        folded: &[(usize, TranscriptEntry)],
        previous: Option<&str>,
    ) -> (String, usize) {
        const MATERIAL_BUDGET: usize = 20_000;

        let mut budget = MATERIAL_BUDGET;
        let mut chosen: Vec<&TranscriptEntry> = Vec::new();
        for (_, entry) in folded.iter().rev() {
            let cost = entry.content.len() + entry.role.len() + 4;
            if cost > budget {
                break;
            }
            budget -= cost;
            chosen.push(entry);
        }
        let omitted = folded.len() - chosen.len();
        chosen.reverse();

        let mut out = String::new();
        if let Some(previous) = previous {
            out.push_str("Running summary of the conversation so far:\n\n");
            out.push_str(previous);
            out.push_str("\n\n---\n\nWhat has happened since:\n\n");
        }
        if omitted > 0 {
            out.push_str(&format!(
                "(The {omitted} oldest entries of this stretch are omitted here and will be \
picked up by the next compaction.)\n\n"
            ));
        }
        for entry in &chosen {
            let label = match entry.role.as_str() {
                "tool" => "tool result",
                role => role,
            };
            out.push_str(&format!("[{label}] {}\n\n", entry.content.trim()));
        }
        // Index into `folded` of the first entry actually rendered.
        (out, folded.len() - chosen.len())
    }

    /// Asks the model to rewrite the material as a summary.
    ///
    /// Errors are swallowed rather than propagated: a failed summary has a
    /// defined fallback, and the caller has a better report to write about it
    /// than a bare transport error.
    async fn summarise(&self, material: &str, sink: &mut dyn EventSink) -> Result<String, ()> {
        const INSTRUCTIONS: &str = "You are compacting a conversation so it can continue \
in a smaller context. Rewrite the material below as a single running summary that \
later turns will rely on.\n\nKeep: decisions made, facts established, file paths, \
names, identifiers, anything the user asked to be remembered, and anything still \
outstanding.\n\nDrop: pleasantries, restatements, and tool output that no longer \
supports a conclusion.\n\nWrite the summary only. No preamble, no headings, no \
commentary about the summarisation itself.";

        let mut messages = vec![
            nanobot_types::Message::user(INSTRUCTIONS),
            nanobot_types::Message::user(material),
        ];
        let request = CompletionRequest {
            model: self.model.clone(),
            messages: std::mem::take(&mut messages),
            tools: Vec::new(),
            // Summarisation is transcription, not reasoning. Temperature 0 makes
            // the same transcript summarise the same way twice, which matters
            // when a user retries a compaction that looked wrong.
            settings: GenerationSettings {
                temperature: Some(0.0),
                // Generous, because the failure is silent when it is tight: a
                // reasoning model can spend the entire budget on reasoning and
                // finish with `MaxTokens` and no text at all, which then falls
                // back to verbatim turns. Observed on a free-tier model at 2048.
                max_tokens: Some(4096),
                reasoning_effort: None,
            },
        };

        match self.provider.complete(&request, sink).await {
            Ok(completion) => {
                if completion.text.trim().is_empty() {
                    // Worth its own log line. Without it an empty completion is
                    // indistinguishable from a failed call, and the fallback
                    // looks like a normal compaction.
                    tracing::warn!(
                        stop_reason = ?completion.stop_reason,
                        "compaction summary came back empty"
                    );
                }
                Ok(completion.text)
            }
            Err(err) => {
                tracing::warn!(%err, "compaction summary call failed");
                Err(())
            }
        }
    }
}

/// A summary to use when the model could not produce one.
///
/// Keeps the previous summary and a raw excerpt of the newly folded entries.
/// The excerpt is what makes this lossy-but-lossless rather than a black hole:
/// the entries are still on disk, and this text is only a placeholder until the
/// next successful compaction replaces it.
fn fallback(previous: Option<&str>, folded: &[(usize, TranscriptEntry)]) -> String {
    let mut out = String::from(
        "(Automatic compaction could not summarise this stretch of the conversation. \
The turns below are preserved verbatim.)",
    );
    if let Some(previous) = previous {
        out.push_str("\n\nSummary of earlier conversation:\n\n");
        out.push_str(previous);
    }
    for (_, entry) in folded {
        out.push_str(&format!("\n[{}] {}", entry.role, entry.content.trim()));
    }
    out
}

/// Truncates on a character boundary, marking that it did.
fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n(summary truncated)", &text[..end])
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_never_splits_a_character() {
        // Byte-slicing a multi-byte string panics. A summary containing any
        // non-ASCII text -- which is most of them -- would take compaction down.
        let text = "héllo wörld — this is a test of truncation".repeat(40);
        let cut = truncate(&text, 101);
        assert!(cut.len() <= 140, "{}", cut.len());
        assert!(cut.ends_with("(summary truncated)"));
    }

    #[test]
    fn text_under_the_limit_is_untouched() {
        assert_eq!(truncate("short", 100), "short");
    }

    #[test]
    fn the_fallback_keeps_the_earlier_summary_and_the_raw_entries() {
        let entries = vec![
            (0usize, entry("user", "question one")),
            (1usize, entry("assistant", "answer one")),
        ];
        let text = fallback(Some("what came before"), &entries);
        assert!(text.contains("what came before"), "{text}");
        assert!(text.contains("question one"), "{text}");
        assert!(text.contains("answer one"), "{text}");
    }

    fn entry(role: &str, content: &str) -> TranscriptEntry {
        TranscriptEntry {
            role: role.into(),
            content: content.into(),
            tool_call_ids: Vec::new(),
            timestamp: 1,
        }
    }
}
