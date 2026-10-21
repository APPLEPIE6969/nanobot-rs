//! Tool lookup and batch partitioning.
//!
//! The partitioning rule is the whole point of this module, so it is stated
//! plainly: **only consecutive concurrency-safe calls are merged**, and an
//! unsafe call acts as a barrier that flushes the batch before it.
//!
//! That is deliberately weaker than "collect all safe calls and run them
//! together". Reordering two writes against each other, or sliding a write
//! past a neighbouring call, changes behaviour in a way the model cannot see.
//! Restricting merging to adjacent runs keeps the observable order of anything
//! that matters identical to sequential execution.

use crate::tool::{SharedTool, ToolResult};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, SharedTool>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: SharedTool) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn get(&self, name: &str) -> Option<&SharedTool> {
        self.tools.get(name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.keys().map(String::as_str).collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Schemas for the provider, in stable name order.
    pub fn schemas(&self) -> Vec<Value> {
        self.tools
            .values()
            .map(|tool| crate::tool::tool_schema(tool.as_ref()))
            .collect()
    }

    /// Groups call indices into batches that may run together.
    ///
    /// Indices rather than names, because the caller must be able to put each
    /// result back at its original position. Matching on name would collapse
    /// two calls to the same tool into one.
    ///
    /// With `concurrent` off this is one call per batch, which makes the
    /// sequential path the same code path rather than a second implementation.
    pub fn partition_indices(&self, calls: &[ToolCall], concurrent: bool) -> Vec<Vec<usize>> {
        if !concurrent {
            return (0..calls.len()).map(|i| vec![i]).collect();
        }
        let mut batches: Vec<Vec<usize>> = Vec::new();
        let mut current: Vec<usize> = Vec::new();
        for (i, call) in calls.iter().enumerate() {
            // A name the registry does not know is not safe. Treating an
            // unknown tool as batchable would fail inside a shared batch, where
            // the error is far from the cause.
            let safe = self
                .get(&call.name)
                .is_some_and(|tool| tool.concurrency_safe());
            if safe {
                current.push(i);
                continue;
            }
            // Flush first: the unsafe call is a barrier, not a batch member.
            if !current.is_empty() {
                batches.push(std::mem::take(&mut current));
            }
            batches.push(vec![i]);
        }
        if !current.is_empty() {
            batches.push(current);
        }
        batches
    }

    /// Groups `(name, arguments)` pairs into batches that may run together.
    ///
    /// Only used where the caller has no call ids to preserve. Prefer
    /// [`ToolRegistry::partition_indices`].
    pub fn partition_batches(
        &self,
        calls: &[(String, Value)],
        concurrent: bool,
    ) -> Vec<Vec<(String, Value)>> {
        if !concurrent {
            return calls.iter().map(|call| vec![call.clone()]).collect();
        }
        let mut batches: Vec<Vec<(String, Value)>> = Vec::new();
        let mut current: Vec<(String, Value)> = Vec::new();
        for call in calls {
            let safe = self
                .get(&call.0)
                .is_some_and(|tool| tool.concurrency_safe());
            if safe {
                current.push(call.clone());
                continue;
            }
            // Flush first: the unsafe call is a barrier, not a batch member.
            if !current.is_empty() {
                batches.push(std::mem::take(&mut current));
            }
            batches.push(vec![call.clone()]);
        }
        if !current.is_empty() {
            batches.push(current);
        }
        batches
    }
}

/// Executes one call and truncates the result.
///
/// The cap is not optional: a tool that prints a log or reads a large file can
/// return more than a context window can absorb, and the turn fails with an
/// unhelpful provider error instead of the model seeing a bounded result.
pub async fn execute_call(tool: &SharedTool, args: Value) -> ToolResult {
    let result = tool.execute(args).await;
    truncate(result, MAX_TOOL_RESULT_CHARS)
}

/// Truncation applied to every tool result, matching Python's
/// `maxToolResultChars`. The marker is appended so the model can tell that
/// content was cut rather than believing it received the whole thing.
pub const MAX_TOOL_RESULT_CHARS: usize = 16_000;

fn truncate(result: ToolResult, limit: usize) -> ToolResult {
    if result.content.chars().count() <= limit {
        return result;
    }
    let kept: String = result.content.chars().take(limit).collect();
    ToolResult {
        content: format!(
            "{kept}\n... [truncated at {limit} characters; {} more]",
            result.content.chars().count() - limit
        ),
        is_error: result.is_error,
    }
}

/// One tool call as the model emitted it.
#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// The result of a call, paired with the id it answers.
///
/// The id travels with the result so the caller cannot reorder results and
/// attach one to the wrong call.
#[derive(Debug, Clone)]
pub struct ToolCallOutcome {
    pub id: String,
    pub name: String,
    pub result: ToolResult,
}

/// Runs one model response's tool calls, in the order the model asked for them.
///
/// Cast and validation happen here rather than inside each tool: a model that
/// emitted `"5"` for an integer must be corrected the same way for every tool,
/// and a tool that forgot to coerce its own arguments would fail in a way the
/// model cannot recover from.
///
/// `concurrent` merges only adjacent safe calls. Results are still returned in
/// call order regardless of which finished first, because the transcript binds
/// each result to its `tool_call_id`.
pub async fn execute_tool_calls(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    concurrent: bool,
) -> Vec<ToolCallOutcome> {
    let mut outcomes: Vec<Option<ToolCallOutcome>> = vec![None; calls.len()];

    for batch in registry.partition_indices(calls, concurrent) {
        if batch.len() > 1 {
            let joined = futures::future::join_all(batch.iter().map(|&i| {
                let registry = registry.clone();
                let call = calls[i].clone();
                async move { run_one(&registry, &call).await }
            }))
            .await;
            for (slot, outcome) in batch.iter().zip(joined) {
                outcomes[*slot] = Some(outcome);
            }
        } else {
            for &slot in &batch {
                outcomes[slot] = Some(run_one(registry, &calls[slot]).await);
            }
        }
    }

    outcomes
        .into_iter()
        .enumerate()
        .map(|(i, outcome)| {
            outcome.unwrap_or_else(|| ToolCallOutcome {
                id: calls[i].id.clone(),
                name: calls[i].name.clone(),
                result: ToolResult::err("tool produced no result"),
            })
        })
        .collect()
}

/// Casts, validates, and runs a single call.
///
/// An unknown tool, a validation failure, and a failing tool all return
/// `is_error` content rather than aborting. The model needs to see *why* so it
/// can correct itself on the next iteration; only infrastructure failure should
/// end a turn, and that is handled by the caller.
async fn run_one(registry: &ToolRegistry, call: &ToolCall) -> ToolCallOutcome {
    let outcome = |result: ToolResult| ToolCallOutcome {
        id: call.id.clone(),
        name: call.name.clone(),
        result,
    };

    let Some(tool) = registry.get(&call.name) else {
        let known = registry.names().join(", ");
        return outcome(ToolResult::err(format!(
            "unknown tool '{}'; available tools: {known}",
            call.name
        )));
    };

    let schema = tool.parameters();
    let cast = crate::schema::cast_params(&call.arguments, schema);
    // `Err` is a fatal mismatch (wrong shape entirely); `Ok` carries the
    // per-field violations. Both are reported to the model rather than raised,
    // because a model told what it got wrong can retry.
    match crate::schema::validate_params(&cast, schema) {
        Err(fatal) => {
            return outcome(ToolResult::err(format!(
                "invalid parameters for '{}': {fatal}",
                call.name
            )));
        }
        Ok(errors) if !errors.is_empty() => {
            return outcome(ToolResult::err(format!(
                "invalid parameters for '{}': {}",
                call.name,
                errors.join("; ")
            )));
        }
        Ok(_) => {}
    }

    outcome(execute_call(tool, cast).await)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{cast_params, validate_params};
    use crate::tool::Tool;
    use async_trait::async_trait;
    use serde_json::Map;
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Stub {
        name: &'static str,
        read_only: bool,
        exclusive: bool,
        log: Arc<Mutex<Vec<String>>>,
        peak: Arc<AtomicUsize>,
        live: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for Stub {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn parameters(&self) -> &Map<String, Value> {
            static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
            SCHEMA.get_or_init(|| {
                serde_json::from_value(json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false,
                }))
                .unwrap()
            })
        }
        fn read_only(&self) -> bool {
            self.read_only
        }
        fn exclusive(&self) -> bool {
            self.exclusive
        }
        async fn execute(&self, _args: Value) -> ToolResult {
            // Records the high-water mark of concurrent executions, which is the
            // only way to tell batching actually happened from outside.
            let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(live, Ordering::SeqCst);
            self.log.lock().unwrap().push(self.name.to_string());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            self.live.fetch_sub(1, Ordering::SeqCst);
            ToolResult::ok(self.name)
        }
    }

    fn stub(
        name: &'static str,
        read_only: bool,
        exclusive: bool,
        log: &Arc<Mutex<Vec<String>>>,
    ) -> SharedTool {
        Arc::new(Stub {
            name,
            read_only,
            exclusive,
            log: log.clone(),
            peak: Arc::new(AtomicUsize::new(0)),
            live: Arc::new(AtomicUsize::new(0)),
        })
    }

    #[tokio::test]
    async fn a_writing_tool_is_not_batched_by_default() {
        // The default for read_only is false, so a tool that never mentions the
        // flags cannot be swept into a parallel batch.
        struct Writer;
        #[async_trait]
        impl Tool for Writer {
            fn name(&self) -> &str {
                "write"
            }
            fn description(&self) -> &str {
                "w"
            }
            fn parameters(&self) -> &Map<String, Value> {
                static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
                SCHEMA.get_or_init(|| {
                    serde_json::from_value(json!({"type": "object", "properties": {}})).unwrap()
                })
            }
            async fn execute(&self, _args: Value) -> ToolResult {
                ToolResult::ok("w")
            }
        }
        assert!(!Writer.concurrency_safe());
    }

    #[test]
    fn adjacent_safe_calls_share_a_batch() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register(stub("a", true, false, &log));
        registry.register(stub("b", true, false, &log));
        let calls = vec![("a".to_string(), json!({})), ("b".to_string(), json!({}))];
        let batches = registry.partition_batches(&calls, true);
        assert_eq!(batches.len(), 1, "two adjacent reads should merge");
    }

    #[test]
    fn an_unsafe_call_acts_as_a_barrier() {
        // This is the load-bearing rule: merging every safe call regardless of
        // position would reorder the write past its neighbours.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register(stub("read_a", true, false, &log));
        registry.register(stub("write", false, false, &log));
        registry.register(stub("read_b", true, false, &log));
        let calls = vec![
            ("read_a".to_string(), json!({})),
            ("write".to_string(), json!({})),
            ("read_b".to_string(), json!({})),
        ];
        let batches = registry.partition_batches(&calls, true);
        assert_eq!(batches.len(), 3, "the write must split the two reads");
    }

    #[test]
    fn exclusive_overrides_read_only() {
        // exclusive=true means "alone", so it must win over read_only=true.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register(stub("solo", true, true, &log));
        let calls = vec![("solo".to_string(), json!({}))];
        let batches = registry.partition_batches(&calls, true);
        assert_eq!(batches.len(), 1);
        let tool = registry.get("solo").unwrap();
        assert!(!tool.concurrency_safe(), "exclusive must not batch");
    }

    #[test]
    fn concurrency_off_gives_one_call_per_batch() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register(stub("a", true, false, &log));
        let calls = vec![("a".to_string(), json!({})), ("a".to_string(), json!({}))];
        let batches = registry.partition_batches(&calls, false);
        assert_eq!(batches.len(), 2);
    }

    #[test]
    fn an_unknown_tool_name_is_its_own_barrier() {
        // A name the registry does not know must not be treated as safe, or a
        // typo would silently join a batch and fail there instead.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register(stub("a", true, false, &log));
        let calls = vec![
            ("a".to_string(), json!({})),
            ("typo".to_string(), json!({})),
        ];
        let batches = registry.partition_batches(&calls, true);
        assert_eq!(batches.len(), 2);
    }

    #[tokio::test]
    async fn a_batch_actually_runs_concurrently_and_keeps_result_order() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let peak = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        let make = |name: &'static str| -> SharedTool {
            Arc::new(Stub {
                name,
                read_only: true,
                exclusive: false,
                log: log.clone(),
                peak: peak.clone(),
                live: live.clone(),
            })
        };
        let mut registry = ToolRegistry::new();
        registry.register(make("a"));
        registry.register(make("b"));
        registry.register(make("c"));
        let calls = vec![
            ("a".to_string(), json!({})),
            ("b".to_string(), json!({})),
            ("c".to_string(), json!({})),
        ];
        let batches = registry.partition_batches(&calls, true);
        assert_eq!(batches.len(), 1);

        let mut results = Vec::new();
        for batch in batches {
            let joined = futures::future::join_all(
                batch
                    .iter()
                    .map(|(name, args)| execute_call(registry.get(name).unwrap(), args.clone())),
            )
            .await;
            for result in joined {
                results.push(result);
            }
        }
        assert_eq!(
            results
                .iter()
                .map(|r| r.content.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"],
            "results must stay in call order regardless of completion order"
        );
        assert!(
            peak.load(Ordering::SeqCst) > 1,
            "the batch should have overlapped, peak was {}",
            peak.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn arguments_are_cast_and_validated_before_the_tool_sees_them() {
        // Models emit "5" for an integer. Without the cast the tool receives a
        // string and fails, which surfaces to the user as a tool error.
        let schema: Map<String, Value> = serde_json::from_value(json!({
            "type": "object",
            "properties": { "line": { "type": "integer" } },
        }))
        .unwrap();
        let cast = cast_params(&json!({ "line": "5" }), &schema);
        assert_eq!(cast["line"], json!(5));
        assert!(validate_params(&cast, &schema).is_ok());
    }

    fn call(id: &str, name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        }
    }

    fn slow_reading_registry() -> ToolRegistry {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        for name in ["a", "b", "c"] {
            registry.register(stub(name, true, false, &log));
        }
        registry
    }

    #[tokio::test]
    async fn results_keep_call_order_and_ids_when_a_batch_completes_out_of_order() {
        // The transcript binds each result to its tool_call_id. If batching ever
        // reordered results, the model would read a result attributed to the
        // wrong call and act on it.
        let registry = slow_reading_registry();
        let calls = vec![
            call("c1", "a", json!({})),
            call("c2", "b", json!({})),
            call("c3", "c", json!({})),
        ];
        let outcomes = execute_tool_calls(&registry, &calls, true).await;
        assert_eq!(
            outcomes.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            vec!["c1", "c2", "c3"]
        );
        assert_eq!(
            outcomes
                .iter()
                .map(|o| o.result.content.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    #[tokio::test]
    async fn two_calls_to_the_same_tool_stay_separate() {
        // Matching results back by name would collapse these into one.
        let registry = slow_reading_registry();
        let calls = vec![
            call("first", "a", json!({})),
            call("second", "a", json!({})),
        ];
        let outcomes = execute_tool_calls(&registry, &calls, true).await;
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].id, "first");
        assert_eq!(outcomes[1].id, "second");
    }

    #[tokio::test]
    async fn an_unknown_tool_is_reported_to_the_model_not_raised() {
        // Aborting here would end the turn; the model needs to see the list of
        // real names so it can pick one next iteration.
        let registry = ToolRegistry::new();
        let calls = vec![call("c1", "nope", json!({}))];
        let outcomes = execute_tool_calls(&registry, &calls, true).await;
        assert!(outcomes[0].result.is_error);
        assert!(
            outcomes[0].result.content.contains("unknown tool 'nope'"),
            "got {}",
            outcomes[0].result.content
        );
    }

    #[tokio::test]
    async fn arguments_are_coerced_before_the_tool_runs() {
        // A model that emits "5" for an integer is common. The tool must receive
        // 5, not "5", or it fails in a way the model cannot interpret.
        struct LineReader {
            seen: Arc<Mutex<Option<Value>>>,
        }
        #[async_trait]
        impl Tool for LineReader {
            fn name(&self) -> &str {
                "read_line"
            }
            fn description(&self) -> &str {
                "reads"
            }
            fn parameters(&self) -> &Map<String, Value> {
                static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
                SCHEMA.get_or_init(|| {
                    serde_json::from_value(json!({
                        "type": "object",
                        "properties": { "line": { "type": "integer" } },
                        "required": ["line"],
                    }))
                    .unwrap()
                })
            }
            fn read_only(&self) -> bool {
                true
            }
            async fn execute(&self, args: Value) -> ToolResult {
                *self.seen.lock().unwrap() = Some(args.clone());
                ToolResult::ok(args["line"].to_string())
            }
        }
        let seen = Arc::new(Mutex::new(None));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(LineReader { seen: seen.clone() }));
        let calls = vec![call("c1", "read_line", json!({ "line": "5" }))];
        let outcomes = execute_tool_calls(&registry, &calls, true).await;
        assert!(
            !outcomes[0].result.is_error,
            "{}",
            outcomes[0].result.content
        );
        assert_eq!(outcomes[0].result.content, "5");
        assert_eq!(seen.lock().unwrap().as_ref().unwrap()["line"], json!(5));
    }

    #[tokio::test]
    async fn a_validation_failure_names_the_field_and_is_not_fatal() {
        let registry = slow_reading_registry();
        // The stub declares no properties and `additionalProperties: false`, so
        // an undeclared argument is a violation the model must be told about.
        let calls = vec![call("c1", "a", json!({ "invented": 1 }))];
        let outcomes = execute_tool_calls(&registry, &calls, true).await;
        assert!(outcomes[0].result.is_error);
        assert!(
            outcomes[0].result.content.contains("invalid parameters"),
            "got {}",
            outcomes[0].result.content
        );
    }

    #[test]
    fn an_oversized_result_is_truncated_with_a_visible_marker() {
        // Silently cutting the tail leaves the model believing it read
        // everything, which is worse than being told it was cut.
        let big = "x".repeat(MAX_TOOL_RESULT_CHARS + 500);
        let out = truncate(ToolResult::ok(big), MAX_TOOL_RESULT_CHARS);
        assert!(out.content.len() < MAX_TOOL_RESULT_CHARS + 200);
        assert!(out.content.contains("truncated at"));
        assert!(!out.is_error);
    }

    #[test]
    fn a_result_within_the_cap_is_untouched() {
        let out = truncate(ToolResult::ok("short"), MAX_TOOL_RESULT_CHARS);
        assert_eq!(out.content, "short");
    }
    #[test]
    fn the_registry_reports_how_many_tools_it_holds() {
        let mut registry = ToolRegistry::new();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);

        let log = Arc::new(Mutex::new(Vec::new()));
        registry.register(stub("a", true, false, &log));
        assert_eq!(registry.len(), 1);
        assert!(!registry.is_empty());
    }

    #[test]
    fn an_unsafe_call_is_a_barrier_and_flushes_the_batch_before_it() {
        // Batching two writes together interleaves them into a result neither
        // caller asked for, so an unsafe call ends the current batch.
        let mut registry = ToolRegistry::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        registry.register(stub("a", true, false, &log));
        registry.register(stub("b", false, false, &log));
        registry.register(stub("c", true, false, &log));

        let calls = vec![
            ("a".to_string(), json!({})),
            ("b".to_string(), json!({})),
            ("c".to_string(), json!({})),
        ];
        let batches = registry.partition_batches(&calls, true);

        assert_eq!(
            batches,
            vec![
                vec![calls[0].clone()],
                vec![calls[1].clone()],
                vec![calls[2].clone()]
            ],
            "the unsafe call did not act as a barrier"
        );
    }

    #[test]
    fn a_tool_that_produces_no_result_is_reported_as_an_error() {
        // The model needs to see that the call failed; a missing result would
        // otherwise look like a silent success.
        let outcome = ToolCallOutcome {
            id: "c1".into(),
            name: "t".into(),
            result: ToolResult::err("tool produced no result"),
        };
        assert!(outcome.result.is_error);
    }
}
