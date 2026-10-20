//! Filesystem tools.
//!
//! Read-only by default, and marked `read_only` so they batch together. The
//! write tools are deliberately absent: a tool that can modify the workspace is
//! a different risk decision and should be added as its own change with its own
//! review, not as a second half of this one.

use crate::tool::{Tool, ToolResult};
use async_trait::async_trait;
use serde_json::{Map, Value};
use std::path::{Component, Path, PathBuf};

/// Caps a read returns.
///
/// A model that reads a 2 GB log should not be handed 2 GB back; the turn fails
/// with a provider-side context error that says nothing about which tool did it.
pub const MAX_READ_BYTES: usize = 64 * 1024;

/// Resolves a model-supplied path inside a workspace.
///
/// Returns an error rather than silently clamping: a request that escapes the
/// workspace is either a confused model or something that should be refused, and
/// quietly rewriting the path hides both.
///
/// Absolute paths and `..` are rejected rather than resolved, so `C:\` and
/// `..\..\Windows` cannot be smuggled through.
pub fn resolve_in(root: &Path, requested: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(requested);
    if candidate.is_absolute() {
        return Err(format!(
            "path must be relative to the workspace: {requested}"
        ));
    }
    let mut out = root.to_path_buf();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => return Err(format!("path escapes the workspace: {requested}")),
            _ => return Err(format!("unsupported path component in {requested}")),
        }
    }
    Ok(out)
}

/// Reads a UTF-8 file.
struct ReadFile {
    root: PathBuf,
}

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read a UTF-8 text file from the workspace. Returns the file's contents. \
         Paths are relative to the workspace root."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path to the file."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }))
            .expect("static schema is valid")
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let Some(requested) = args.get("path").and_then(Value::as_str) else {
            return ToolResult::err("read_file requires a 'path' argument");
        };
        let path = match resolve_in(&self.root, requested) {
            Ok(path) => path,
            Err(message) => return ToolResult::err(message),
        };
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                // The model needs to distinguish "no such file" from "not a
                // directory" to decide whether to list the directory.
                return ToolResult::err(format!("{requested}: {err}"));
            }
        };
        if bytes.len() > MAX_READ_BYTES {
            return ToolResult::err(format!(
                "{requested} is {} bytes, over the {MAX_READ_BYTES}-byte read limit",
                bytes.len()
            ));
        }
        match String::from_utf8(bytes) {
            Ok(text) => ToolResult::ok(text),
            Err(_) => ToolResult::err(format!("{requested} is not valid UTF-8")),
        }
    }
}

/// Lists a directory's entries.
struct ListDir {
    root: PathBuf,
}

#[async_trait]
impl Tool for ListDir {
    fn name(&self) -> &str {
        "list_dir"
    }

    fn description(&self) -> &str {
        "List the files and directories at a workspace-relative path."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative directory path. Defaults to the workspace root."
                    }
                },
                "additionalProperties": false
            }))
            .expect("static schema is valid")
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let requested = args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or(".")
            .to_string();
        let path = match resolve_in(&self.root, &requested) {
            Ok(path) => path,
            Err(message) => return ToolResult::err(message),
        };
        let mut entries = match tokio::fs::read_dir(&path).await {
            Ok(entries) => entries,
            Err(err) => return ToolResult::err(format!("{requested}: {err}")),
        };
        let mut names = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let marker = match entry.file_type().await {
                Ok(kind) if kind.is_dir() => "/",
                _ => "",
            };
            names.push(format!("{name}{marker}"));
        }
        // Sorted: the model sees a stable listing between turns, and an
        // unstable one invites it to claim a file appeared or vanished.
        names.sort();
        ToolResult::ok(names.join("\n"))
    }
}

/// Builds the read-only filesystem tools rooted at `root`.
pub fn read_only_tools(root: impl Into<PathBuf>) -> Vec<std::sync::Arc<dyn Tool>> {
    let root = root.into();
    vec![
        std::sync::Arc::new(ReadFile { root: root.clone() }),
        std::sync::Arc::new(ListDir { root }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory per call: these tests run in parallel and would
    /// otherwise read each other's files.
    fn tools() -> Vec<std::sync::Arc<dyn Tool>> {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("nb-fs-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(dir.join("b.txt"), "beta\n").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        read_only_tools(dir)
    }

    fn by_name<'a>(
        tools: &'a [std::sync::Arc<dyn Tool>],
        name: &str,
    ) -> &'a std::sync::Arc<dyn Tool> {
        tools.iter().find(|t| t.name() == name).unwrap()
    }

    #[tokio::test]
    async fn reads_a_file_in_the_workspace() {
        let t = tools();
        let result = by_name(&t, "read_file")
            .execute(serde_json::json!({ "path": "a.txt" }))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "alpha\n");
    }

    #[tokio::test]
    async fn a_missing_file_is_reported_not_panicked() {
        let t = tools();
        let result = by_name(&t, "read_file")
            .execute(serde_json::json!({ "path": "nope.txt" }))
            .await;
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn listing_marks_directories_and_sorts() {
        let t = tools();
        let result = by_name(&t, "list_dir").execute(serde_json::json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "a.txt\nb.txt\nsub/");
    }

    #[tokio::test]
    async fn parent_traversal_is_refused() {
        // The workspace boundary is the whole point of `root`; a read that
        // escaped it would turn a file reader into a filesystem browser.
        let t = tools();
        for attempt in ["../a.txt", "../../Windows/win.ini", "sub/../a.txt"] {
            let result = by_name(&t, "read_file")
                .execute(serde_json::json!({ "path": attempt }))
                .await;
            assert!(result.is_error, "{attempt} should be refused");
        }
    }

    #[tokio::test]
    async fn an_absolute_path_is_refused() {
        // `std::env::temp_dir()` is absolute on every platform, which a
        // hard-coded `C:\...` is not: on Linux that is a *relative* filename
        // containing a backslash, and refusing it would be wrong. This test
        // passed on Windows and failed on Linux, which is the point of running
        // the matrix.
        let t = tools();
        let absolute = std::env::temp_dir().join("outside-the-workspace.txt");
        let result = by_name(&t, "read_file")
            .execute(serde_json::json!({ "path": absolute.to_string_lossy() }))
            .await;
        assert!(result.is_error, "{absolute:?} should be refused");
        assert!(result.content.contains("relative"));
    }

    #[test]
    fn a_path_in_another_platforms_style_does_not_escape_the_workspace() {
        // On Linux `C:\Windows\win.ini` is one ordinary filename, so it resolves
        // *inside* the workspace rather than being refused as absolute. What
        // matters is that it cannot escape either way, and that the check is
        // not a string match -- a rule that rejected any string containing a
        // colon or a backslash would refuse legitimate relative paths.
        let root = std::path::Path::new("/tmp/workspace-root");
        for foreign in ["C:\\Windows\\win.ini", "C:/Windows/win.ini"] {
            let resolved = resolve_in(root, foreign);
            if let Ok(path) = resolved {
                assert!(
                    path.starts_with(root),
                    "{foreign} escaped the workspace: {path:?}"
                );
            }
        }
    }

    #[test]
    fn both_tools_are_batchable() {
        // Read-only is what makes these merge into one parallel batch.
        for tool in tools() {
            assert!(tool.read_only());
            assert!(tool.concurrency_safe());
        }
    }

    #[test]
    fn schemas_forbid_undeclared_arguments() {
        for tool in tools() {
            assert_eq!(
                tool.parameters().get("additionalProperties"),
                Some(&serde_json::json!(false))
            );
        }
    }
    #[test]
    fn the_read_tool_describes_itself() {
        // The description is what the model reads to decide whether to call the
        // tool.
        let tools = tools();
        let tool = by_name(&tools, "read_file");
        assert!(!tool.description().is_empty());
        assert!(tool.description().contains("workspace"));
    }

    #[test]
    fn the_read_schema_requires_a_path() {
        let tools = tools();
        let schema = by_name(&tools, "read_file").parameters().clone();
        assert_eq!(schema["type"], "object");
        let required = schema["required"].as_array().expect("required list");
        assert!(required.contains(&serde_json::json!("path")));
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn the_list_tool_describes_itself() {
        let tools = tools();
        let tool = by_name(&tools, "list_dir");
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn the_list_schema_takes_an_optional_path() {
        // Listing the workspace root is the common case, so the path is
        // optional rather than required.
        let tools = tools();
        let schema = by_name(&tools, "list_dir").parameters().clone();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["path"]["type"], "string");
        assert!(
            schema.get("required").is_none(),
            "list_dir should not require a path"
        );
    }

    #[test]
    fn an_absolute_path_is_refused_by_the_resolver() {
        // std::env::temp_dir() is absolute on every platform. A hard-coded
        // /absolute is not: on Windows a leading slash is not a root, and the
        // test would pass there for the wrong reason.
        let root = std::path::Path::new("/tmp/workspace-root");
        let absolute = std::env::temp_dir().join("outside.txt");
        let err = resolve_in(root, &absolute.to_string_lossy()).expect_err("must be refused");
        assert!(err.contains("relative to the workspace"), "{err}");
    }
}
