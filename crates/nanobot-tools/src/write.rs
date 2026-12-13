//! Workspace-mutating filesystem tools.
//!
//! Separate from the read-only tools in `filesystem.rs` because these are the
//! risk decision: they change the user's files. The separation is deliberate --
//! a batch of reads is a capability review, a batch of writes is a different
//! one.
//!
//! Two invariants hold everywhere here:
//!
//! - paths resolve inside the workspace and nowhere else, exactly as the read
//!   tools do. A writer that can escape its root can overwrite anything the
//!   process can reach.
//! - writes are **not** `read_only`, so they never share a parallel batch. Two
//!   concurrent writes to the same file interleave into a result neither caller
//!   asked for. `exclusive` is redundant with `read_only() == false` but is set
//!   anyway, because the intent is worth stating at the declaration.

use crate::filesystem::resolve_in;
use crate::tool::{Tool, ToolResult};
use async_trait::async_trait;
use serde_json::{Map, Value};
use std::path::PathBuf;

/// Creates or overwrites a file.
struct WriteFile {
    root: PathBuf,
    restrict: bool,
}

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Write text to a file in the workspace, creating it if needed and \
         overwriting it if it exists. Returns the number of bytes written."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path." },
                    "content": { "type": "string", "description": "Full file contents to write." }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }))
            .expect("static schema is valid")
        })
    }

    fn exclusive(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let (Some(path), Some(content)) = (
            args.get("path").and_then(Value::as_str),
            args.get("content").and_then(Value::as_str),
        ) else {
            return ToolResult::err("write_file requires 'path' and 'content'");
        };
        let target = match resolve_in(&self.root, path, self.restrict, &[]) {
            Ok(target) => target,
            Err(message) => return ToolResult::err(message),
        };
        if let Some(parent) = target.parent() {
            if let Err(err) = tokio::fs::create_dir_all(parent).await {
                return ToolResult::err(format!("{path}: {err}"));
            }
        }
        match tokio::fs::write(&target, content).await {
            Ok(()) => ToolResult::ok(format!("wrote {} bytes to {path}", content.len())),
            Err(err) => ToolResult::err(format!("{path}: {err}")),
        }
    }
}

/// Replaces one exact occurrence of a string in a file.
///
/// Edit rather than blind overwrite, because a model that has read a file and
/// writes the whole thing back can silently drop a concurrent change -- or a
/// line it truncated in its own context window. An exact-match edit fails loudly
/// when the file is not what the model believed it was.
struct EditFile {
    root: PathBuf,
    restrict: bool,
}

#[async_trait]
impl Tool for EditFile {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        "Replace an exact string in an existing workspace file. Fails if the \
         old string is not present exactly once. Use read_file first."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path." },
                    "old_string": { "type": "string", "description": "Exact text to replace. Must appear exactly once." },
                    "new_string": { "type": "string", "description": "Replacement text." }
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }))
            .expect("static schema is valid")
        })
    }

    fn exclusive(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let (Some(path), Some(old), Some(new)) = (
            args.get("path").and_then(Value::as_str),
            args.get("old_string").and_then(Value::as_str),
            args.get("new_string").and_then(Value::as_str),
        ) else {
            return ToolResult::err("edit_file requires 'path', 'old_string' and 'new_string'");
        };
        let target = match resolve_in(&self.root, path, self.restrict, &[]) {
            Ok(target) => target,
            Err(message) => return ToolResult::err(message),
        };
        let contents = match tokio::fs::read_to_string(&target).await {
            Ok(contents) => contents,
            Err(err) => return ToolResult::err(format!("{path}: {err}")),
        };
        let matches = contents.matches(old).count();
        if matches == 0 {
            return ToolResult::err(format!(
                "{path} does not contain that text; read the file again before editing"
            ));
        }
        if matches > 1 {
            // Replacing every occurrence is never what the model meant, and it
            // silently corrupts the file. Naming the count tells it how to make
            // the match unique.
            return ToolResult::err(format!(
                "{path} contains that text {matches} times; include more surrounding \
                 context so it matches exactly once"
            ));
        }
        match tokio::fs::write(&target, contents.replacen(old, new, 1)).await {
            Ok(()) => ToolResult::ok(format!("edited {path}")),
            Err(err) => ToolResult::err(format!("{path}: {err}")),
        }
    }
}

/// Builds the workspace-writing tools rooted at `root`.
///
/// `restrict` is the workspace restriction: with it on, every path must stay
/// inside the workspace.
pub fn write_tools(root: impl Into<PathBuf>, restrict: bool) -> Vec<std::sync::Arc<dyn Tool>> {
    let root = root.into();
    vec![
        std::sync::Arc::new(WriteFile {
            root: root.clone(),
            restrict,
        }),
        std::sync::Arc::new(EditFile { root, restrict }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory per call.
    ///
    /// Tests run in parallel, and a directory keyed only by process id is
    /// shared by all of them -- one test's `write_file` lands inside another's
    /// `edit_file` assertion.
    #[test]
    fn the_write_tool_describes_itself() {
        // The description is what the model reads to decide whether to call the
        // tool. An empty one makes the tool unusable however correct the
        // implementation is.
        let (_, tools) = setup();
        let tool = by_name(&tools, "write_file");
        assert!(!tool.description().is_empty());
        assert!(tool.description().contains("workspace"));
    }

    #[test]
    fn the_write_schema_requires_a_path_and_content() {
        let (_, tools) = setup();
        let schema = by_name(&tools, "write_file").parameters().clone();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["path"]["type"], "string");
        assert_eq!(schema["properties"]["content"]["type"], "string");
        let required = schema["required"].as_array().expect("required list");
        assert!(required.contains(&serde_json::json!("path")));
        assert!(required.contains(&serde_json::json!("content")));
        // Extra properties are refused, so a model cannot pass a typo'd key and
        // have it silently ignored.
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn the_edit_tool_describes_itself() {
        let (_, tools) = setup();
        let tool = by_name(&tools, "edit_file");
        assert!(!tool.description().is_empty());
        assert!(tool.description().contains("exactly once"));
    }

    #[test]
    fn the_edit_schema_requires_all_three_fields() {
        let (_, tools) = setup();
        let schema = by_name(&tools, "edit_file").parameters().clone();
        assert_eq!(schema["type"], "object");
        let required = schema["required"].as_array().expect("required list");
        assert!(required.contains(&serde_json::json!("path")));
        assert!(required.contains(&serde_json::json!("old_string")));
        assert!(required.contains(&serde_json::json!("new_string")));
        assert_eq!(schema["additionalProperties"], false);
    }

    #[tokio::test]
    async fn a_write_without_a_path_is_refused() {
        let (_, tools) = setup();
        let result = by_name(&tools, "write_file")
            .execute(serde_json::json!({ "content": "x" }))
            .await;
        assert!(result.is_error, "a write with no path was accepted");
    }

    #[tokio::test]
    async fn a_write_without_content_is_refused() {
        let (_, tools) = setup();
        let result = by_name(&tools, "write_file")
            .execute(serde_json::json!({ "path": "a.txt" }))
            .await;
        assert!(result.is_error, "a write with no content was accepted");
    }

    fn setup() -> (PathBuf, Vec<std::sync::Arc<dyn Tool>>) {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("nb-write-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tools = write_tools(dir.clone(), true);
        (dir, tools)
    }

    fn by_name<'a>(
        tools: &'a [std::sync::Arc<dyn Tool>],
        name: &str,
    ) -> &'a std::sync::Arc<dyn Tool> {
        tools.iter().find(|t| t.name() == name).unwrap()
    }

    #[tokio::test]
    async fn writes_a_new_file_and_creates_parents() {
        let (dir, tools) = setup();
        let result = by_name(&tools, "write_file")
            .execute(serde_json::json!({"path": "nested/deep/a.txt", "content": "hi"}))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            std::fs::read_to_string(dir.join("nested/deep/a.txt")).unwrap(),
            "hi"
        );
    }

    #[tokio::test]
    async fn overwrites_an_existing_file() {
        let (dir, tools) = setup();
        std::fs::write(dir.join("a.txt"), "old").unwrap();
        by_name(&tools, "write_file")
            .execute(serde_json::json!({"path": "a.txt", "content": "new"}))
            .await;
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "new");
    }

    #[tokio::test]
    async fn an_edit_that_does_not_match_leaves_the_file_alone() {
        // The whole point of edit-instead-of-overwrite: a stale read must not
        // become a silent whole-file replacement.
        let (dir, tools) = setup();
        std::fs::write(dir.join("a.txt"), "actual contents").unwrap();
        let result = by_name(&tools, "edit_file")
            .execute(serde_json::json!({
                "path": "a.txt", "old_string": "what I thought", "new_string": "x"
            }))
            .await;
        assert!(result.is_error);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "actual contents"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_edit_is_refused_and_names_the_count() {
        let (dir, tools) = setup();
        std::fs::write(dir.join("a.txt"), "x x x").unwrap();
        let result = by_name(&tools, "edit_file")
            .execute(serde_json::json!({"path": "a.txt", "old_string": "x", "new_string": "y"}))
            .await;
        assert!(result.is_error);
        assert!(result.content.contains('3'), "got {}", result.content);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "x x x");
    }

    #[tokio::test]
    async fn a_unique_edit_succeeds() {
        let (dir, tools) = setup();
        std::fs::write(dir.join("a.txt"), "alpha beta").unwrap();
        let result = by_name(&tools, "edit_file")
            .execute(serde_json::json!({
                "path": "a.txt", "old_string": "beta", "new_string": "gamma"
            }))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "alpha gamma"
        );
    }

    #[tokio::test]
    async fn writes_cannot_escape_the_workspace() {
        let (dir, tools) = setup();
        for attempt in ["../escape.txt", "../../Windows/escape.txt"] {
            let result = by_name(&tools, "write_file")
                .execute(serde_json::json!({"path": attempt, "content": "x"}))
                .await;
            assert!(result.is_error, "{attempt} should be refused");
        }
        assert!(!dir.parent().unwrap().join("escape.txt").exists());
    }

    #[tokio::test]
    async fn an_absolute_write_path_is_refused() {
        // `std::env::temp_dir()` is absolute on every platform. A hard-coded
        // `C:\...` is not: on Linux that is a relative filename containing a
        // backslash, so refusing it would be wrong -- and this test failed on
        // Linux while passing on Windows, which is what the CI matrix is for.
        let (_, tools) = setup();
        let absolute = std::env::temp_dir().join("outside-the-workspace.txt");
        let result = by_name(&tools, "write_file")
            .execute(serde_json::json!({
                "path": absolute.to_string_lossy(),
                "content": "x"
            }))
            .await;
        assert!(result.is_error, "{absolute:?} should be refused");
    }

    #[test]
    fn write_tools_are_never_batched() {
        // Two concurrent writes to one file interleave into a result neither
        // caller asked for. This is the property that keeps writes sequential.
        for tool in write_tools(std::env::temp_dir(), true) {
            assert!(!tool.read_only());
            assert!(!tool.concurrency_safe());
            assert!(tool.exclusive());
        }
    }
}
