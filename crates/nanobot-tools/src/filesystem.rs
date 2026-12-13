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

/// Resolves a model-supplied path.
///
/// With the workspace restriction on, the path must land inside the workspace
/// or inside one of the extra roots — the media directory, where an uploaded
/// file lives. The path is resolved *through the filesystem* first, so a
/// symlink inside the workspace that points outside it is refused rather
/// than followed.
///
/// With the restriction off, a relative path resolves against the workspace
/// and an absolute path is taken as written. That is upstream's default —
/// `tools.restrictToWorkspace` is false — and it is the difference between a
/// setting that does something and a setting that is silently ignored. The
/// two modes were not the same before: the old code was always restricted, so
/// the setting had no effect in either direction.
///
/// Returns an error rather than silently clamping: a request that escapes the
/// workspace is either a confused model or something that should be refused,
/// and quietly rewriting the path hides both.
pub fn resolve_in(
    root: &Path,
    requested: &str,
    restrict: bool,
    extra_roots: &[PathBuf],
) -> Result<PathBuf, String> {
    if restrict {
        let allowed_root = Some(root);
        return nanobot_security::resolve_allowed_path(
            requested,
            Some(root),
            allowed_root,
            extra_roots,
            &[],
        )
        .map_err(|err| err.message);
    }
    let candidate = Path::new(requested);
    if candidate.is_absolute() {
        return Ok(normalize(candidate));
    }
    Ok(normalize(&root.join(candidate)))
}

/// Removes `.` and `..` from a path without touching the filesystem.
///
/// Lexical rather than canonical, so a path that does not exist yet resolves
/// the same way as one that does.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Reads a UTF-8 file.
struct ReadFile {
    root: PathBuf,
    restrict: bool,
    extra_roots: Vec<PathBuf>,
}

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read a UTF-8 text file by path. A relative path resolves against the \
         workspace; an absolute path is accepted when it is inside an allowed \
         root. Returns the file's contents."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file. Relative to the workspace, or absolute inside an allowed root."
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
        let path = match resolve_in(&self.root, requested, self.restrict, &self.extra_roots) {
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
    restrict: bool,
    extra_roots: Vec<PathBuf>,
}

#[async_trait]
impl Tool for ListDir {
    fn name(&self) -> &str {
        "list_dir"
    }

    fn description(&self) -> &str {
        "List the files and directories at a path. A relative path resolves \
         against the workspace; an absolute path is accepted when it is inside \
         an allowed root."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path. Relative to the workspace, or absolute inside an allowed root. Defaults to the workspace root."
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
        let path = match resolve_in(&self.root, &requested, self.restrict, &self.extra_roots) {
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
///
/// `restrict` is the workspace restriction: with it on, every path must stay
/// inside the workspace.
pub fn read_only_tools(
    root: impl Into<PathBuf>,
    restrict: bool,
    extra_roots: Vec<PathBuf>,
) -> Vec<std::sync::Arc<dyn Tool>> {
    let root = root.into();
    vec![
        std::sync::Arc::new(ReadFile {
            root: root.clone(),
            restrict,
            extra_roots: extra_roots.clone(),
        }),
        std::sync::Arc::new(ListDir {
            root,
            restrict,
            extra_roots,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory per call: these tests run in parallel and would
    /// otherwise read each other's files.
    fn tools() -> Vec<std::sync::Arc<dyn Tool>> {
        restricted_tools()
    }

    /// The same, with the workspace restriction on.
    fn restricted_tools() -> Vec<std::sync::Arc<dyn Tool>> {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("nb-fs-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(dir.join("b.txt"), "beta\n").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        read_only_tools(dir, true, Vec::new())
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
        //
        // A traversal that lands *inside* the workspace is not an escape and
        // is allowed, which is what upstream does: the path is resolved and
        // then checked for containment, not rejected because it contains a
        // dot-dot.
        let t = tools();
        for attempt in ["../a.txt", "../../Windows/win.ini"] {
            let result = by_name(&t, "read_file")
                .execute(serde_json::json!({ "path": attempt }))
                .await;
            assert!(result.is_error, "{attempt} should be refused");
        }
        let inside = by_name(&t, "read_file")
            .execute(serde_json::json!({ "path": "sub/../a.txt" }))
            .await;
        assert!(!inside.is_error, "{inside:?}");
        assert!(inside.content.contains("alpha"), "{inside:?}");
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
        // Upstream's wording, and the note that stops a model from retrying
        // with a shell command.
        assert!(
            result.content.contains("outside allowed directory"),
            "{result:?}"
        );
        assert!(
            result.content.contains("hard policy boundary"),
            "{result:?}"
        );
    }

    #[test]
    fn a_path_in_another_platforms_style_does_not_escape_the_workspace() {
        // On Linux `C:\Windows\win.ini` is one ordinary filename, so it resolves
        // *inside* the workspace rather than being refused as absolute. What
        // matters is that it cannot escape either way, and that the check is
        // not a string match -- a rule that rejected any string containing a
        // colon or a backslash would refuse legitimate relative paths.
        let root = std::env::temp_dir().join(format!("nb-foreign-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create");
        for foreign in ["C:\\Windows\\win.ini", "C:/Windows/win.ini"] {
            let resolved = resolve_in(&root, foreign, true, &[]);
            if let Ok(path) = resolved {
                assert!(
                    path.starts_with(&root),
                    "{foreign} escaped the workspace: {path:?}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&root);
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
        let err =
            resolve_in(root, &absolute.to_string_lossy(), true, &[]).expect_err("must be refused");
        assert!(err.contains("outside allowed directory"), "{err}");
    }

    #[test]
    fn an_absolute_path_is_allowed_when_the_workspace_is_not_restricted() {
        // `tools.restrictToWorkspace` is false by default upstream, and the
        // setting has to actually do something in both directions. When the
        // restriction is off, an absolute path is taken as written.
        let root = std::path::Path::new("/tmp/workspace-root");
        let absolute = std::env::temp_dir().join("outside.txt");
        let resolved =
            resolve_in(root, &absolute.to_string_lossy(), false, &[]).expect("must be allowed");
        assert_eq!(resolved, absolute);
    }

    #[test]
    fn a_parent_path_is_refused_when_the_workspace_is_restricted() {
        let root = std::path::Path::new("/tmp/workspace-root");
        let err = resolve_in(root, "../outside.txt", true, &[]).expect_err("must be refused");
        assert!(err.contains("outside allowed directory"), "{err}");
    }

    #[test]
    fn a_parent_path_that_lands_inside_the_workspace_is_allowed() {
        // The path is resolved and then checked for containment, not rejected
        // because it contains a dot-dot. Upstream does the same.
        let root = std::path::Path::new("/tmp/workspace-root");
        let resolved = resolve_in(root, "sub/../notes.txt", true, &[]).expect("must be allowed");
        assert!(resolved.ends_with("notes.txt"), "{resolved:?}");
    }

    #[test]
    fn a_file_in_an_extra_root_is_readable() {
        // The media directory is where an uploaded file lands. Without this the
        // file exists on disk and no tool can open it.
        let root = std::env::temp_dir().join(format!("nb-extra-{}", std::process::id()));
        let extra = root.join("media");
        std::fs::create_dir_all(&extra).expect("create");
        let file = extra.join("upload.txt");
        std::fs::write(&file, "uploaded").expect("write");
        let _ = std::fs::remove_dir_all(&root);

        let resolved = resolve_in(
            &root,
            &file.to_string_lossy(),
            true,
            std::slice::from_ref(&extra),
        )
        .expect("must be allowed");
        assert!(resolved.ends_with("upload.txt"), "{resolved:?}");
    }

    #[test]
    fn a_parent_path_is_resolved_when_the_workspace_is_not_restricted() {
        let root = std::path::Path::new("/tmp/workspace-root");
        let resolved = resolve_in(root, "../outside.txt", false, &[]).expect("must be allowed");
        assert_eq!(resolved, std::path::Path::new("/tmp/outside.txt"));
    }
}
