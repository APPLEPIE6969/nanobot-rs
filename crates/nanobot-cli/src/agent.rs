//! One-shot and interactive agent commands.
//!
//! `nanobot agent -m "..."` runs a single turn and exits. The long-lived gateway
//! lives in `nanobot-gateway` (Phase D); this module is deliberately small so a
//! one-shot invocation allocates nothing that outlives the process.
//!
//! ## Memory
//!
//! A one-shot holds exactly one request and one response. The response text is
//! bounded by the provider's own limits and by `max_tokens` from config; see
//! `PLAN.md` §2.1.

use std::io::Write as _;

use nanobot_config::Config;
use nanobot_provider::{CompletionRequest, EventSink, GenerationSettings, StreamEvent};
use nanobot_types::{Message, ProviderError};

/// Where streamed text goes.
///
/// Streaming exists so a chat channel can render tokens as they arrive. On a
/// terminal the equivalent is writing each delta immediately rather than
/// buffering the whole reply, because a long answer would otherwise appear to
/// hang.
pub enum Output {
    /// Collect and print once at the end.
    Buffered,
    /// Print each delta as it arrives.
    Stream(std::io::Stdout),
}

impl Output {
    /// Writes a line of non-streamed output.
    fn print_line(&mut self, text: &str) {
        match self {
            Self::Buffered => println!("{text}"),
            Self::Stream(out) => {
                let _ = writeln!(out, "{text}");
            }
        }
    }

    /// Writes a streamed delta with no trailing newline.
    fn print_delta(&mut self, text: &str) {
        match self {
            // Buffered mode still needs the text eventually, so it is collected by
            // the sink and printed by `finish`.
            Self::Buffered => {}
            Self::Stream(out) => {
                let _ = write!(out, "{text}");
                let _ = out.flush();
            }
        }
    }

    /// Ends the streamed line, if one is open.
    fn finish_line(&mut self) {
        if let Self::Stream(out) = self {
            let _ = writeln!(out);
            let _ = out.flush();
        }
    }
}

/// Tracks whether any non-whitespace text was emitted.
///
/// A shared flag rather than the text itself: streaming deliberately does not
/// retain the reply, and this is all the caller needs to know about it.
/// `AtomicBool` rather than `Cell` because `EventSink` requires `Send`.
#[derive(Debug, Default)]
struct TextCounter {
    saw_text: std::sync::atomic::AtomicBool,
}

impl TextCounter {
    fn saw_text(&self) -> bool {
        self.saw_text.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn mark(&self) {
        self.saw_text
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Prints deltas straight to stdout as they arrive.
struct StreamingPrinter<'a> {
    output: &'a mut Output,
    counter: &'a TextCounter,
}

impl EventSink for StreamingPrinter<'_> {
    fn on_event(&mut self, event: StreamEvent) -> Result<(), ProviderError> {
        match event {
            StreamEvent::TextDelta(delta) => {
                if !delta.trim().is_empty() {
                    self.counter.mark();
                }
                self.output.print_delta(&delta);
            }
            // Reasoning is not printed on the terminal by default: it is long and
            // low-signal, and channels render it as a subordinate trace instead.
            StreamEvent::ReasoningDelta(_) | StreamEvent::ReasoningEnd => {}
            StreamEvent::ToolCall(_) | StreamEvent::Usage(_) => {}
        }
        Ok(())
    }
}

/// Collects the reply for later reporting.
struct BufferedCollector {
    text: String,
    reasoning: String,
    tool_calls: Vec<nanobot_provider::ToolCall>,
    usage: nanobot_types::LlmUsage,
}

impl EventSink for BufferedCollector {
    fn on_event(&mut self, event: StreamEvent) -> Result<(), ProviderError> {
        match event {
            StreamEvent::TextDelta(delta) => self.text.push_str(&delta),
            StreamEvent::ReasoningDelta(delta) => self.reasoning.push_str(&delta),
            StreamEvent::ReasoningEnd => {}
            StreamEvent::ToolCall(call) => self.tool_calls.push(call),
            StreamEvent::Usage(usage) => self.usage = usage,
        }
        Ok(())
    }
}

/// Outcome of one agent run, for tests and for callers that need the text.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentOutcome {
    /// The model's reply. Empty in streaming mode, where text was printed as it
    /// arrived rather than collected.
    pub text: String,
    /// Reasoning text, when the provider reported it separately.
    pub reasoning: String,
    /// Token accounting.
    pub usage: nanobot_types::LlmUsage,
    /// Registry name of the provider that answered.
    pub provider: String,
    /// Whether the model produced any non-whitespace text.
    ///
    /// A reasoning model can exhaust `maxTokens` before emitting content, so
    /// empty output is a real outcome that needs explaining rather than silence.
    pub produced_text: bool,
}

impl AgentOutcome {
    /// Whether the run yielded nothing the user can read.
    pub fn text_was_empty(&self) -> bool {
        !self.produced_text
    }
}

/// Builds the request for a one-shot prompt.
///
/// The system prompt is deliberately minimal for now; `PLAN.md` Phase C replaces
/// it with the full context builder once memory and skills exist.
fn build_request(config: &Config, model: &str, prompt: &str) -> CompletionRequest {
    let settings = GenerationSettings {
        temperature: Some(config.agents.defaults.temperature),
        max_tokens: Some(config.agents.defaults.max_tokens),
        reasoning_effort: config.agents.defaults.reasoning_effort.clone(),
    };
    CompletionRequest {
        model: model.to_string(),
        messages: vec![Message::user(prompt)],
        tools: Vec::new(),
        settings,
    }
}

/// Runs a single prompt to completion and returns the reply.
///
/// # Errors
///
/// Propagates provider errors unchanged so the CLI can map them to exit codes.
pub async fn run_once(
    config: &Config,
    prompt: &str,
    output: &mut Output,
) -> Result<AgentOutcome, ProviderError> {
    let (provider_name, provider) = nanobot_provider::resolve(config, None)?;

    let request = build_request(config, &config.agents.defaults.model, prompt);

    match output {
        Output::Buffered => {
            let mut collector = BufferedCollector {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: Vec::new(),
                usage: Default::default(),
            };
            provider.complete(&request, &mut collector).await?;
            let produced_text = !collector.text.trim().is_empty();
            if produced_text {
                output.print_line(&collector.text);
            }
            Ok(AgentOutcome {
                text: collector.text,
                reasoning: collector.reasoning,
                usage: collector.usage,
                provider: provider_name,
                produced_text,
            })
        }
        Output::Stream(_) => {
            let counter = TextCounter::default();
            let mut printer = StreamingPrinter {
                output,
                counter: &counter,
            };
            provider.complete(&request, &mut printer).await?;
            output.finish_line();
            // Streaming printed the text as it went; the outcome carries no copy
            // so a long answer is not held twice.
            Ok(AgentOutcome {
                provider: provider_name,
                produced_text: counter.saw_text(),
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config_from(value: serde_json::Value) -> Config {
        serde_json::from_value(value).expect("config should deserialize")
    }

    #[test]
    fn request_carries_config_generation_settings() {
        let config = config_from(json!({
            "agents": {"defaults": {"model": "m", "temperature": 0.7, "maxTokens": 256}}
        }));
        let req = build_request(&config, "m", "hello");
        assert_eq!(req.model, "m");
        assert_eq!(req.settings.temperature, Some(0.7));
        assert_eq!(req.settings.max_tokens, Some(256));
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].text(), "hello");
    }

    #[test]
    fn request_carries_reasoning_effort_when_set() {
        let config = config_from(json!({
            "agents": {"defaults": {"reasoningEffort": "high"}}
        }));
        assert_eq!(
            build_request(&config, "m", "x")
                .settings
                .reasoning_effort
                .as_deref(),
            Some("high")
        );
    }

    #[test]
    fn request_leaves_reasoning_effort_unset_by_default() {
        let config = Config::default();
        assert!(
            build_request(&config, "m", "x")
                .settings
                .reasoning_effort
                .is_none()
        );
    }

    #[test]
    fn buffered_mode_prints_once_at_the_end() {
        let mut out = Output::Buffered;
        out.print_delta("ignored");
        // Buffered output never writes during streaming.
        let mut collector = BufferedCollector {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            usage: Default::default(),
        };
        collector
            .on_event(StreamEvent::TextDelta("hello ".into()))
            .unwrap();
        collector
            .on_event(StreamEvent::TextDelta("world".into()))
            .unwrap();
        out.print_line(&collector.text);
        assert_eq!(collector.text, "hello world");
    }

    #[test]
    fn collector_separates_reasoning_from_text() {
        let mut c = BufferedCollector {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            usage: Default::default(),
        };
        c.on_event(StreamEvent::TextDelta("answer".into())).unwrap();
        c.on_event(StreamEvent::ReasoningDelta("because".into()))
            .unwrap();
        assert_eq!(c.text, "answer");
        assert_eq!(c.reasoning, "because");
    }

    #[test]
    fn collector_records_tool_calls() {
        let mut c = BufferedCollector {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            usage: Default::default(),
        };
        c.on_event(StreamEvent::ToolCall(nanobot_provider::ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "a"}),
        }))
        .unwrap();
        assert_eq!(c.tool_calls.len(), 1);
        assert_eq!(c.tool_calls[0].name, "read_file");
    }

    #[test]
    fn streaming_printer_ignores_reasoning() {
        // Reasoning is low-signal on a terminal; it must not pollute the reply.
        let mut out = Output::Buffered;
        let counter = TextCounter::default();
        let mut printer = StreamingPrinter {
            output: &mut out,
            counter: &counter,
        };
        printer
            .on_event(StreamEvent::ReasoningDelta("hidden".into()))
            .unwrap();
        assert!(
            !counter.saw_text(),
            "reasoning alone is not user-visible text"
        );
    }

    #[test]
    fn streaming_printer_counts_non_whitespace_text() {
        let mut out = Output::Buffered;
        let counter = TextCounter::default();
        let mut printer = StreamingPrinter {
            output: &mut out,
            counter: &counter,
        };

        // A leading-newline-only delta is whitespace, not an answer.
        printer
            .on_event(StreamEvent::TextDelta("\n\n".into()))
            .unwrap();
        assert!(!counter.saw_text());

        printer
            .on_event(StreamEvent::TextDelta("4".into()))
            .unwrap();
        assert!(counter.saw_text());
    }

    #[test]
    fn outcome_reports_an_empty_reply() {
        // The case where a reasoning model exhausts maxTokens before answering.
        let outcome = AgentOutcome::default();
        assert!(outcome.text_was_empty());
    }

    #[test]
    fn outcome_reports_a_non_empty_reply() {
        let outcome = AgentOutcome {
            produced_text: true,
            ..Default::default()
        };
        assert!(!outcome.text_was_empty());
    }
}
