//! LLM usage accounting, mirroring upstream `nanobot/providers/base.py::LLMUsage`.
//!
//! Used for `/status` reporting and for the WebUI context indicator, which
//! distinguishes fresh input tokens from cached ones.

use serde::{Deserialize, Serialize};

/// Token counts for one request/response pair.
///
/// Providers disagree on whether they report cache reads, so those fields are
/// optional and default to zero when absent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmUsage {
    /// Tokens billed as fresh input.
    #[serde(default)]
    pub input_tokens: u64,
    /// Tokens billed as cache writes.
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    /// Tokens served from the provider's prompt cache.
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    /// Tokens generated in the response.
    #[serde(default)]
    pub output_tokens: u64,
}

impl LlmUsage {
    /// Total input tokens including cache reads, i.e. the real context size.
    pub fn effective_input_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_input_tokens
    }

    /// Fraction of input tokens served from cache, in `0.0..=1.0`.
    ///
    /// Returns `0.0` when there was no input at all, so callers can render a
    /// percentage without a divide-by-zero guard.
    pub fn cache_hit_ratio(&self) -> f64 {
        let total = self.effective_input_tokens();
        if total == 0 {
            return 0.0;
        }
        self.cache_read_input_tokens as f64 / total as f64
    }

    /// Adds `other`'s counts into `self`. Used to aggregate a multi-round turn.
    pub fn merge(&mut self, other: &LlmUsage) {
        self.input_tokens += other.input_tokens;
        self.cache_creation_input_tokens += other.cache_creation_input_tokens;
        self.cache_read_input_tokens += other.cache_read_input_tokens;
        self.output_tokens += other.output_tokens;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_input_includes_cache_reads() {
        let usage = LlmUsage {
            input_tokens: 100,
            cache_read_input_tokens: 400,
            ..Default::default()
        };
        assert_eq!(usage.effective_input_tokens(), 500);
    }

    #[test]
    fn cache_hit_ratio_is_safe_when_empty() {
        assert_eq!(LlmUsage::default().cache_hit_ratio(), 0.0);
    }

    #[test]
    fn cache_hit_ratio_computes_fraction() {
        let usage = LlmUsage {
            input_tokens: 100,
            cache_read_input_tokens: 300,
            ..Default::default()
        };
        assert!((usage.cache_hit_ratio() - 0.75).abs() < f64::EPSILON);
    }

    #[test]
    fn merge_accumulates_all_four_fields() {
        let mut a = LlmUsage {
            input_tokens: 1,
            cache_creation_input_tokens: 2,
            cache_read_input_tokens: 3,
            output_tokens: 4,
        };
        a.merge(&LlmUsage {
            input_tokens: 10,
            cache_creation_input_tokens: 20,
            cache_read_input_tokens: 30,
            output_tokens: 40,
        });
        assert_eq!(a.input_tokens, 11);
        assert_eq!(a.cache_creation_input_tokens, 22);
        assert_eq!(a.cache_read_input_tokens, 33);
        assert_eq!(a.output_tokens, 44);
    }

    #[test]
    fn deserializes_partial_payload_from_provider() {
        // Providers report a subset of these fields.
        let usage: LlmUsage =
            serde_json::from_str(r#"{"input_tokens":50,"output_tokens":10}"#).unwrap();
        assert_eq!(usage.input_tokens, 50);
        assert_eq!(usage.cache_read_input_tokens, 0);
    }
}
