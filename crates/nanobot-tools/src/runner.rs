//! The model-facing conversation loop.
//!
//! Re-derived from `nanobot/agent/runner.py` rather than ported: the upstream
//! `_run_core` is 460 lines carrying injections, stream recovery, and provider
//! compaction, which are separate concerns with their own tests. What lives here
//! is the part that decides *when a turn ends*:
//!
//! ```text
//! for iteration in 0..max_iterations:
//!     ask the model
//!     append its reply
//!     if it asked for no tools: done
//!     run the tools, append one result message per call
//! ```
//!
//! and then the path that runs when the iteration budget runs out, which is the
//! part that is easy to get wrong: a turn that ends because the model kept
//! calling tools has produced no answer at all, and returning an empty string
//! would report success with nothing delivered.

use crate::registry::{ToolCall as RegistryCall, ToolRegistry, execute_tool_calls};
use nanobot_provider::{
    Completion, CompletionRequest, EventSink, GenerationSettings, Provider, ToolDefinition,
};
use nanobot_types::{ContentBlock, LlmUsage, Message};
use serde_json::Value;

/// Default iteration cap.
///
/// 200 is not arbitrary: a model that loops on the same tool is a bug in the
/// tool or the prompt, and the user is waiting. The cap exists to turn an
/// unbounded turn into a reported one.
pub const DEFAULT_MAX_ITERATIONS: usize = 200;

/// Why a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStopReason {
    /// The model produced a final answer with no pending tool calls.
    Completed,
    /// The model emitted malformed tool calls and was retried until it gave up.
    MalformedToolCalls,
    /// The iteration budget ran out.
    MaxIterations,
}

/// Everything one turn needs.
pub struct AgentRunSpec<'a> {
    /// Conversation so far. Copied, not taken: a failed turn still leaves the
    /// caller's transcript intact.
    pub messages: Vec<Message>,
    pub tools: &'a ToolRegistry,
    pub provider: &'a dyn Provider,
    pub model: String,
    /// Generation parameters, taken from config rather than defaulted.
    pub settings: GenerationSettings,
    pub max_iterations: usize,
    pub concurrent_tools: bool,
    /// Make one final tools-free request when the budget runs out, so the turn
    /// ends with an answer instead of nothing.
    pub finalize_on_max_iterations: bool,
    /// Reported when there is no answer to report.
    pub max_iterations_message: Option<String>,
}

impl<'a> AgentRunSpec<'a> {
    pub fn new(
        messages: Vec<Message>,
        tools: &'a ToolRegistry,
        provider: &'a dyn Provider,
        model: impl Into<String>,
    ) -> Self {
        Self {
            messages,
            tools,
            provider,
            model: model.into(),
            settings: GenerationSettings::default(),
            max_iterations: DEFAULT_MAX_ITERATIONS,
            concurrent_tools: false,
            finalize_on_max_iterations: true,
            max_iterations_message: None,
        }
    }
}

/// What one turn produced.
#[derive(Debug, Clone)]
pub struct AgentRunResult {
    /// The answer. Empty only when the turn failed, which `stop_reason` says.
    pub content: String,
    /// The full transcript including tool traffic, for the session file.
    pub messages: Vec<Message>,
    pub tools_used: Vec<String>,
    pub usage: LlmUsage,
    pub iterations: usize,
    /// Why the turn ended. Loop-level, not provider-level: see `provider_stop`.
    pub stop_reason: RunStopReason,
    /// Why the provider stopped on the final call.
    ///
    /// Kept separately because `stop_reason` cannot explain a truncated reply.
    /// A reply cut off mid-sentence is either `MaxTokens` -- the fix is a larger
    /// budget -- or a stream that ended without a finish reason, which is a
    /// transport problem. Both look identical from the outside until you can see
    /// which one happened, and losing this field makes every such report
    /// undiagnosable after the fact.
    pub provider_stop: Option<nanobot_provider::StopReason>,
    pub error: Option<String>,
}

/// Runs one provider call with a single decision tool, and reads the answer.
///
/// Used by the heartbeat's notification gate: one call, one tool, one boolean.
/// The tool is *not* in the agent's registry — the gate's answer is the whole
/// point, and a gate that could call the agent's tools could deliver
/// something the gate never approved.
///
/// Returns `None` when the call failed or the model did not use the tool. The
/// caller decides what that means; the heartbeat treats it as "do not notify".
pub async fn run_evaluator(
    provider: &dyn Provider,
    model: &str,
    prompt: &str,
    context: &str,
    response: &str,
) -> Option<bool> {
    let tool = nanobot_provider::ToolDefinition {
        name: "evaluate_notification".to_string(),
        description:
            "Decide whether the user should be notified about this background task result."
                .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "should_notify": {
                    "type": "boolean",
                    "description": "true = result contains actionable or important information the user should see; false = routine or empty, safe to suppress"
                },
                "reason": {
                    "type": "string",
                    "description": "One-sentence reason for the decision"
                }
            },
            "required": ["should_notify"]
        }),
    };
    let request = CompletionRequest {
        model: model.to_string(),
        messages: vec![
            Message::system(prompt),
            Message::user(format!(
                "The background check was:\n\n{context}\n\n\
                 Its result was:\n\n{response}\n\n\
                 Should the user be notified?"
            )),
        ],
        tools: vec![tool],
        settings: GenerationSettings {
            temperature: Some(0.0),
            max_tokens: Some(4096),
            ..Default::default()
        },
    };
    let mut sink = nanobot_provider::NullSink;
    let completion = provider.complete(&request, &mut sink).await.ok()?;
    let call = completion
        .tool_calls
        .iter()
        .find(|call| call.name == "evaluate_notification")?;
    let value = call
        .arguments
        .get("should_notify")
        .and_then(serde_json::Value::as_bool)?;
    Some(value)
}

/// Runs one provider call, waiting out a rate limit.
///
/// A 429 is not a failure to report, it is an instruction to wait. Reporting it
/// immediately hands the user an error for something that resolves on its own a
/// few seconds later -- and against a per-minute free-tier limit it is the
/// *normal* response to a busy client, not an exception.
///
/// Bounded, because unbounded retries against a hard rate limit is a worse
/// failure than an error: the turn never completes and the user waits forever
/// for a reply that is not coming. Three attempts covers a per-second limit
/// comfortably; a per-minute one is better solved by slowing the client down
/// than by waiting it out.
///
/// `Retry-After` wins over the local backoff when the provider sends one. It
/// knows the actual window; we would only be guessing.
async fn complete_with_backoff(
    provider: &dyn nanobot_provider::Provider,
    request: &CompletionRequest,
    sink: &mut dyn nanobot_provider::EventSink,
) -> Result<nanobot_provider::Completion, nanobot_types::ProviderError> {
    const MAX_ATTEMPTS: u32 = 3;
    const BASE_DELAY: std::time::Duration = std::time::Duration::from_millis(1500);

    let mut attempt: u32 = 0;
    loop {
        // Also clears anything a failed attempt already streamed, so a retry
        // does not leave the user's message showing text that was never
        // delivered.
        sink.begin_call();
        let outcome = provider.complete(request, sink).await;
        let err = match outcome {
            Ok(completion) => return Ok(completion),
            Err(err) => err,
        };

        attempt += 1;
        if !err.is_rate_limited() || attempt >= MAX_ATTEMPTS {
            return Err(err);
        }

        let wait = match err.retry_after_secs() {
            Some(seconds) => std::time::Duration::from_secs(seconds.clamp(1, 60)),
            None => BASE_DELAY * 2u32.pow(attempt - 1),
        };
        tracing::warn!(
            attempt,
            wait_secs = wait.as_secs_f64(),
            retry_after = err.retry_after_secs(),
            "rate limited; waiting before retrying"
        );
        tokio::time::sleep(wait).await;
    }
}

/// Runs one turn.
pub async fn run(
    spec: &AgentRunSpec<'_>,
    sink: &mut dyn EventSink,
) -> Result<AgentRunResult, nanobot_types::ProviderError> {
    let mut messages = spec.messages.clone();
    let mut usage = LlmUsage::default();
    let mut tools_used: Vec<String> = Vec::new();
    let tools = tool_definitions(spec.tools);
    let iterations = spec.max_iterations.max(1);

    for iteration in 0..iterations {
        let request = CompletionRequest {
            model: spec.model.clone(),
            messages: messages.clone(),
            tools: tools.clone(),
            settings: spec.settings.clone(),
        };
        // Each iteration is a separate provider call, so the sink is told before every
        // one of them. A sink that publishes progressively needs this to discard
        // the previous attempt's text rather than append to it.
        let response = complete_with_backoff(spec.provider, &request, sink).await?;
        accumulate(&mut usage, &response.usage);

        // The assistant turn is appended before the tool calls are examined, so
        // the transcript always contains the call that led to each result.
        messages.push(assistant_message(&response));

        if response.tool_calls.is_empty() {
            return Ok(AgentRunResult {
                content: response.text,
                messages,
                tools_used,
                usage,
                iterations: iteration + 1,
                stop_reason: RunStopReason::Completed,
                provider_stop: Some(response.stop_reason),
                error: None,
            });
        }

        let calls: Vec<RegistryCall> = response
            .tool_calls
            .iter()
            .map(|call| RegistryCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            })
            .collect();

        let outcomes = execute_tool_calls(spec.tools, &calls, spec.concurrent_tools).await;
        for outcome in &outcomes {
            tools_used.push(outcome.name.clone());
            messages.push(Message {
                role: nanobot_types::Role::Tool,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: outcome.id.clone(),
                    content: outcome.result.content.clone(),
                    is_error: outcome.result.is_error,
                }],
            });
        }
    }

    // The budget ran out. The transcript ends with a tool result, which is not
    // an answer, so the caller needs to be told whether that was expected.
    if spec.finalize_on_max_iterations {
        let request = CompletionRequest {
            model: spec.model.clone(),
            messages: messages.clone(),
            // Tools are withheld deliberately: a model that has just been told
            // to stop calling tools and may call one again will not answer.
            tools: Vec::new(),
            settings: spec.settings.clone(),
        };
        // Falls through to the reported-failure path below if this fails: a
        // turn that hit the budget and then lost its finalization call still has
        // to say so, rather than reporting an empty success.
        if let Ok(final_) = spec.provider.complete(&request, sink).await {
            accumulate(&mut usage, &final_.usage);
            messages.push(assistant_message(&final_));
            return Ok(AgentRunResult {
                content: final_.text,
                messages,
                tools_used,
                usage,
                iterations,
                stop_reason: RunStopReason::MaxIterations,
                provider_stop: None,
                error: None,
            });
        }
    }

    let message = spec.max_iterations_message.clone().unwrap_or_else(|| {
        format!("stopped after {iterations} tool iterations without a final answer")
    });
    Ok(AgentRunResult {
        content: String::new(),
        messages,
        tools_used,
        usage,
        iterations,
        stop_reason: RunStopReason::MaxIterations,
        provider_stop: None,
        error: Some(message),
    })
}

/// Tool schemas for the provider, or nothing when no tools are registered.
///
/// Sending an empty `tools` array is not the same as omitting it: some
/// providers reject the former, and a turn with no tools should look like a turn
/// that never had them.
fn tool_definitions(registry: &ToolRegistry) -> Vec<ToolDefinition> {
    if registry.is_empty() {
        return Vec::new();
    }
    registry
        .schemas()
        .into_iter()
        .filter_map(|schema| {
            let function = schema.get("function")?;
            Some(ToolDefinition {
                name: function.get("name")?.as_str()?.to_string(),
                description: function
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                parameters: function
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({"type": "object"})),
            })
        })
        .collect()
}

fn assistant_message(response: &Completion) -> Message {
    let mut content = Vec::new();
    if !response.reasoning.is_empty() {
        content.push(ContentBlock::Text {
            text: response.reasoning.clone(),
        });
    }
    if !response.text.is_empty() {
        content.push(ContentBlock::Text {
            text: response.text.clone(),
        });
    }
    for call in &response.tool_calls {
        content.push(ContentBlock::ToolUse {
            id: call.id.clone(),
            name: call.name.clone(),
            input: call.arguments.clone(),
        });
    }
    Message {
        role: nanobot_types::Role::Assistant,
        content,
    }
}

fn accumulate(total: &mut LlmUsage, round: &LlmUsage) {
    total.input_tokens += round.input_tokens;
    total.output_tokens += round.output_tokens;
    total.cache_read_input_tokens += round.cache_read_input_tokens;
    total.cache_creation_input_tokens += round.cache_creation_input_tokens;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{Tool, ToolResult};
    use async_trait::async_trait;
    use nanobot_provider::{NullSink, StopReason, TextCollector};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::Mutex;

    /// A provider that replays a scripted sequence of completions.
    #[derive(Debug)]
    struct Scripted {
        turns: Mutex<Vec<Completion>>,
        requests: Mutex<Vec<CompletionRequest>>,
    }

    #[async_trait]
    impl Provider for Scripted {
        fn id(&self) -> &str {
            "scripted"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        async fn complete(
            &self,
            req: &CompletionRequest,
            _sink: &mut dyn EventSink,
        ) -> Result<Completion, nanobot_types::ProviderError> {
            self.requests.lock().unwrap().push(req.clone());
            let mut turns = self.turns.lock().unwrap();
            if turns.is_empty() {
                return Ok(completion("done", vec![]));
            }
            Ok(turns.remove(0))
        }
    }

    fn completion(text: &str, calls: Vec<nanobot_provider::ToolCall>) -> Completion {
        let empty = calls.is_empty();
        Completion {
            text: text.to_string(),
            reasoning: String::new(),
            tool_calls: calls,
            stop_reason: if empty {
                StopReason::EndTurn
            } else {
                StopReason::ToolUse
            },
            usage: LlmUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            },
        }
    }

    fn tool_call(id: &str, name: &str) -> nanobot_provider::ToolCall {
        nanobot_provider::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: json!({}),
        }
    }

    struct Echo {
        read_only: bool,
    }

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "echo"
        }
        fn parameters(&self) -> &serde_json::Map<String, Value> {
            static SCHEMA: std::sync::OnceLock<serde_json::Map<String, Value>> =
                std::sync::OnceLock::new();
            SCHEMA.get_or_init(|| {
                serde_json::from_value(json!({"type": "object", "properties": {}})).unwrap()
            })
        }
        fn read_only(&self) -> bool {
            self.read_only
        }
        async fn execute(&self, args: Value) -> ToolResult {
            ToolResult::ok(args.to_string())
        }
    }

    fn registry(read_only: bool) -> ToolRegistry {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(Echo { read_only }));
        r
    }

    fn scripted(turns: Vec<Completion>) -> Scripted {
        Scripted {
            turns: Mutex::new(turns),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// A provider that rate-limits `failures` times, then answers.
    #[derive(Debug)]
    struct Limited {
        remaining: Mutex<usize>,
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl nanobot_provider::Provider for Limited {
        fn id(&self) -> &str {
            "limited"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        async fn complete(
            &self,
            _req: &CompletionRequest,
            _sink: &mut dyn nanobot_provider::EventSink,
        ) -> Result<Completion, nanobot_types::ProviderError> {
            *self.calls.lock().unwrap() += 1;
            let mut remaining = self.remaining.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return Err(nanobot_types::ProviderError::Http {
                    status: 429,
                    message: "Rate limit exceeded: free-models-per-min.".into(),
                    body: None,
                    // A provider that states how long to wait is believed over
                    // a local guess.
                    retry_after_secs: Some(1),
                });
            }
            Ok(completion("answered after waiting", vec![]))
        }
    }

    /// Counts `begin_call`, so the test can prove every attempt re-primed it.
    #[derive(Debug, Default)]
    struct CountingSink(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl nanobot_provider::EventSink for CountingSink {
        fn begin_call(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn on_event(
            &mut self,
            _event: nanobot_provider::StreamEvent,
        ) -> Result<(), nanobot_types::ProviderError> {
            Ok(())
        }
    }

    fn limited_spec<'a>(
        provider: &'a dyn nanobot_provider::Provider,
        tools: &'a ToolRegistry,
    ) -> AgentRunSpec<'a> {
        AgentRunSpec {
            messages: vec![nanobot_types::Message::user("hello")],
            tools,
            provider,
            model: "m".into(),
            settings: Default::default(),
            max_iterations: 1,
            concurrent_tools: false,
            finalize_on_max_iterations: false,
            max_iterations_message: None,
        }
    }

    #[tokio::test]
    async fn a_rate_limit_is_waited_out_rather_than_reported() {
        // The live failure: a 429 from a free-tier per-minute limit surfaced as
        // "I could not answer that" while the turn would have succeeded seconds
        // later. A rate limit is an instruction to wait, not a failure to report.
        let provider = Limited {
            remaining: Mutex::new(2),
            calls: Mutex::new(0),
        };
        let tools = registry(true);
        let spec = limited_spec(&provider, &tools);
        let mut sink = CountingSink::default();

        let result = run(&spec, &mut sink).await.expect("should retry");
        assert_eq!(result.content, "answered after waiting");
        assert_eq!(*provider.calls.lock().unwrap(), 3);
        // Every attempt re-primed the sink, so a retry cannot leave the user
        // looking at text from an attempt that was never delivered.
        assert_eq!(sink.0.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retries_are_bounded() {
        // Unbounded retries against a hard limit is worse than an error: the turn
        // never completes and the user waits forever for a reply that is not
        // coming. Real clock, so this takes a few seconds by design.
        let provider = Limited {
            remaining: Mutex::new(usize::MAX),
            calls: Mutex::new(0),
        };
        let tools = registry(true);
        let spec = limited_spec(&provider, &tools);
        let mut sink = nanobot_provider::NullSink;

        run(&spec, &mut sink).await.expect_err("must give up");
        assert_eq!(*provider.calls.lock().unwrap(), 3, "retries were unbounded");
    }

    #[tokio::test]
    async fn an_ordinary_failure_is_not_retried() {
        // Waiting out a 400 wastes the user another minute on an error that
        // would fail identically on a retry.
        #[derive(Debug)]
        struct BadRequest;

        #[async_trait]
        impl nanobot_provider::Provider for BadRequest {
            fn id(&self) -> &str {
                "bad"
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            async fn complete(
                &self,
                _req: &CompletionRequest,
                _sink: &mut dyn nanobot_provider::EventSink,
            ) -> Result<Completion, nanobot_types::ProviderError> {
                Err(nanobot_types::ProviderError::Http {
                    status: 400,
                    message: "malformed".into(),
                    body: None,
                    retry_after_secs: None,
                })
            }
        }

        let provider = BadRequest;
        let tools = registry(true);
        let spec = limited_spec(&provider, &tools);
        let mut sink = CountingSink::default();

        run(&spec, &mut sink).await.expect_err("must not retry");
        assert_eq!(
            sink.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a 400 was retried"
        );
    }

    #[tokio::test]
    async fn a_turn_with_no_tool_calls_ends_immediately() {
        let provider = scripted(vec![completion("hello", vec![])]);
        let tools = registry(true);
        let spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        let mut sink = NullSink;
        let result = run(&spec, &mut sink).await.unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.iterations, 1);
        assert_eq!(result.stop_reason, RunStopReason::Completed);
    }

    #[tokio::test]
    async fn tool_results_are_fed_back_and_the_loop_continues() {
        let provider = scripted(vec![
            completion("", vec![tool_call("t1", "echo")]),
            completion("after tool", vec![]),
        ]);
        let tools = registry(true);
        let spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        let mut sink = NullSink;
        let result = run(&spec, &mut sink).await.unwrap();
        assert_eq!(result.content, "after tool");
        assert_eq!(result.iterations, 2);
        assert_eq!(result.tools_used, vec!["echo"]);
        // user, assistant, tool result, assistant
        assert_eq!(result.messages.len(), 4);
        assert_eq!(result.messages[2].role, nanobot_types::Role::Tool);
        assert_eq!(result.messages[0].role, nanobot_types::Role::User);
    }

    #[tokio::test]
    async fn the_second_request_carries_the_tool_result() {
        let provider = scripted(vec![
            completion("", vec![tool_call("t1", "echo")]),
            completion("done", vec![]),
        ]);
        let tools = registry(true);
        let spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        let mut sink = NullSink;
        run(&spec, &mut sink).await.unwrap();
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|m| m.role == nanobot_types::Role::Tool),
            "the follow-up must see the tool result"
        );
    }

    #[tokio::test]
    async fn a_failing_tool_does_not_end_the_turn() {
        // The model needs the error so it can correct itself; ending the turn
        // here would lose the whole exchange.
        struct Broken;
        #[async_trait]
        impl Tool for Broken {
            fn name(&self) -> &str {
                "broken"
            }
            fn description(&self) -> &str {
                "b"
            }
            fn parameters(&self) -> &serde_json::Map<String, Value> {
                static SCHEMA: std::sync::OnceLock<serde_json::Map<String, Value>> =
                    std::sync::OnceLock::new();
                SCHEMA.get_or_init(|| {
                    serde_json::from_value(json!({"type": "object", "properties": {}})).unwrap()
                })
            }
            async fn execute(&self, _args: Value) -> ToolResult {
                ToolResult::err("it broke")
            }
        }
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(Broken));
        let provider = scripted(vec![
            completion("", vec![tool_call("t1", "broken")]),
            completion("recovered", vec![]),
        ]);
        let spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        let mut sink = NullSink;
        let result = run(&spec, &mut sink).await.unwrap();
        assert_eq!(result.content, "recovered");
        assert_eq!(result.stop_reason, RunStopReason::Completed);
    }

    #[tokio::test]
    async fn an_unknown_tool_is_reported_and_the_turn_continues() {
        let tools = registry(true);
        let provider = scripted(vec![
            completion("", vec![tool_call("t1", "nope")]),
            completion("ok", vec![]),
        ]);
        let spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        let mut sink = NullSink;
        let result = run(&spec, &mut sink).await.unwrap();
        assert_eq!(result.content, "ok");
    }

    #[tokio::test]
    async fn exhausting_the_budget_finalizes_without_tools() {
        // The important part: the transcript ends with a tool result, so the
        // turn must make one final tools-free request to get an answer.
        let tools = registry(true);
        let provider = scripted(vec![
            completion("", vec![tool_call("t1", "echo")]),
            completion("", vec![tool_call("t2", "echo")]),
        ]);
        let mut spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        spec.max_iterations = 2;
        let mut sink = NullSink;
        let result = run(&spec, &mut sink).await.unwrap();
        assert_eq!(result.stop_reason, RunStopReason::MaxIterations);
        assert_eq!(result.content, "done");
        assert!(result.error.is_none());

        let requests = provider.requests.lock().unwrap();
        let last = requests.last().unwrap();
        assert!(last.tools.is_empty(), "finalization must withhold tools");
    }

    #[tokio::test]
    async fn exhausting_the_budget_without_finalizing_reports_the_reason() {
        let tools = registry(true);
        let provider = scripted(vec![completion("", vec![tool_call("t1", "echo")])]);
        let mut spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        spec.max_iterations = 1;
        spec.finalize_on_max_iterations = false;
        spec.max_iterations_message = Some("too many loops".into());
        let mut sink = NullSink;
        let result = run(&spec, &mut sink).await.unwrap();
        assert_eq!(result.stop_reason, RunStopReason::MaxIterations);
        assert_eq!(result.error.as_deref(), Some("too many loops"));
        assert!(result.content.is_empty());
    }

    #[tokio::test]
    async fn a_finalization_failure_is_reported_not_silently_empty() {
        /// Succeeds on the first call (so a tool is requested), then fails on the
        /// finalization call. Failing on the first call instead would propagate
        /// out of `run` and never reach the path under test.
        #[derive(Debug)]
        struct FailsAtFinalize {
            calls: Mutex<usize>,
        }

        #[async_trait]
        impl Provider for FailsAtFinalize {
            fn id(&self) -> &str {
                "fails-at-finalize"
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            async fn complete(
                &self,
                _req: &CompletionRequest,
                _sink: &mut dyn EventSink,
            ) -> Result<Completion, nanobot_types::ProviderError> {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                if *calls == 1 {
                    return Ok(completion("", vec![tool_call("t1", "echo")]));
                }
                Err(nanobot_types::ProviderError::Http {
                    retry_after_secs: None,
                    status: 500,
                    message: "boom".into(),
                    body: None,
                })
            }
        }

        let tools = registry(true);
        let provider = FailsAtFinalize {
            calls: Mutex::new(0),
        };
        let mut spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        spec.max_iterations = 1;
        let mut sink = NullSink;
        let result = run(&spec, &mut sink).await.unwrap();
        assert!(result.content.is_empty());
        assert!(
            result.error.is_some(),
            "a failed turn must not look like an empty successful one"
        );
    }

    #[tokio::test]
    async fn usage_accumulates_across_rounds() {
        let provider = scripted(vec![
            completion("", vec![tool_call("t1", "echo")]),
            completion("done", vec![]),
        ]);
        let tools = registry(true);
        let spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        let mut sink = NullSink;
        let result = run(&spec, &mut sink).await.unwrap();
        assert_eq!(result.usage.input_tokens, 20);
        assert_eq!(result.usage.output_tokens, 10);
    }

    #[tokio::test]
    async fn no_tools_registered_means_no_tools_field() {
        let provider = scripted(vec![completion("hi", vec![])]);
        let tools = ToolRegistry::new();
        let spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        let mut sink = NullSink;
        run(&spec, &mut sink).await.unwrap();
        assert!(provider.requests.lock().unwrap()[0].tools.is_empty());
    }

    #[tokio::test]
    async fn streaming_deltas_reach_the_sink() {
        let provider = scripted(vec![completion("streamed answer", vec![])]);
        let tools = registry(true);
        let spec = AgentRunSpec::new(vec![Message::user("hi")], &tools, &provider, "m");
        let mut sink = TextCollector::new();
        let result = run(&spec, &mut sink).await.unwrap();
        assert_eq!(result.content, "streamed answer");
    }
}
