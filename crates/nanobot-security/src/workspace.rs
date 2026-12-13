//! Workspace path boundaries.
//!
//! The rule is containment: a path is allowed when it *resolves* inside a
//! granted root. Resolving first is what makes `..` and symlinks behave —
//! `notes/../../etc/passwd` resolves to `/etc/passwd`, which is outside the
//! root, and a symlink pointing out of the tree resolves to its target.
//!
//! These are application-level guards. They make path decisions consistent
//! across the tools, and they are not a replacement for an OS sandbox.

use std::path::{Path, PathBuf};

use crate::WORKSPACE_BOUNDARY_NOTE;

/// How much of the filesystem a turn may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceAccessMode {
    /// Everything is confined to the project directory.
    Restricted,
    /// The project directory is the default, but other paths may be named.
    Full,
}

impl WorkspaceAccessMode {
    /// The mode as it is written in config and metadata.
    pub fn as_str(self) -> &'static str {
        match self {
            WorkspaceAccessMode::Restricted => "restricted",
            WorkspaceAccessMode::Full => "full",
        }
    }

    /// Parses a mode, accepting the spellings upstream accepts.
    ///
    /// # Errors
    ///
    /// Returns the message upstream uses for an invalid mode.
    pub fn parse(value: &str) -> Result<Self, String> {
        let normalized = value.trim().to_lowercase().replace('_', "-");
        match normalized.as_str() {
            "restricted" | "restrict" => Ok(WorkspaceAccessMode::Restricted),
            "full" | "full-access" => Ok(WorkspaceAccessMode::Full),
            _ => Err("access_mode must be restricted or full".to_string()),
        }
    }
}

/// The mode implied by the `restrict_to_workspace` setting.
///
/// The setting is the policy intent; the mode is what a turn actually runs
/// with. Restricted means the tool cannot leave the project directory.
pub fn default_access_mode(restrict_to_workspace: bool) -> WorkspaceAccessMode {
    if restrict_to_workspace {
        WorkspaceAccessMode::Restricted
    } else {
        WorkspaceAccessMode::Full
    }
}

/// A path escaped the allowed boundary.
///
/// Not a transient failure, and the message says so: a model that thinks the
/// refusal is temporary will try a shell command next.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{message}")]
pub struct WorkspaceBoundaryError {
    /// The full message, including the boundary note.
    pub message: String,
}

/// The effective project root and access mode for a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceScope {
    /// The project directory.
    pub project_path: PathBuf,
    /// The access mode.
    pub access_mode: WorkspaceAccessMode,
    /// Whether tools are confined to `project_path`.
    pub restrict_to_workspace: bool,
}

impl WorkspaceScope {
    /// Builds a scope for a project directory and mode.
    pub fn new(project_path: impl Into<PathBuf>, access_mode: WorkspaceAccessMode) -> Self {
        let restrict_to_workspace = access_mode == WorkspaceAccessMode::Restricted;
        Self {
            project_path: project_path.into(),
            access_mode,
            restrict_to_workspace,
        }
    }

    /// The root tools are confined to, or `None` in full-access mode.
    pub fn allowed_root(&self) -> Option<&Path> {
        if self.restrict_to_workspace {
            Some(self.project_path.as_path())
        } else {
            None
        }
    }
}

/// Whether a path resolves to a root or a descendant of it.
///
/// Both sides are resolved first, so a symlink inside the root that points
/// outside it is correctly refused.
pub fn is_path_within(path: impl AsRef<Path>, root: impl AsRef<Path>) -> bool {
    let resolved_path = resolve_existing(path.as_ref());
    let resolved_root = resolve_existing(root.as_ref());
    path_starts_with(&resolved_path, &resolved_root)
}

/// Whether a path is a root or a descendant of it.
///
/// Compared component by component rather than as strings, and case-insensitively
/// on Windows. The canonical form of a path comes from the filesystem, which
/// uses the on-disk casing, while the root usually comes from a config file
/// written by a person. The two spellings of the same user directory differ
/// only in case on Windows, and a string comparison would say they are
/// different directories.
fn path_starts_with(path: &Path, base: &Path) -> bool {
    let path_parts: Vec<String> = path.components().map(component_key).collect();
    let base_parts: Vec<String> = base.components().map(component_key).collect();
    if base_parts.len() > path_parts.len() {
        return false;
    }
    path_parts[..base_parts.len()] == base_parts[..]
}

/// The comparison key for one path component.
fn component_key(component: std::path::Component) -> String {
    let text = component.as_os_str().to_string_lossy().to_string();
    #[cfg(windows)]
    {
        text.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        text
    }
}

/// Resolves a path and requires it to be inside a root.
///
/// # Errors
///
/// Returns [`WorkspaceBoundaryError`] when the path escapes.
pub fn require_path_within(
    path: impl AsRef<Path>,
    root: impl AsRef<Path>,
) -> Result<PathBuf, WorkspaceBoundaryError> {
    let requested = path.as_ref();
    let resolved = resolve_existing(requested);
    if !is_path_within(&resolved, root.as_ref()) {
        return Err(WorkspaceBoundaryError {
            message: format!(
                "Path {} is outside allowed directory {}{}",
                requested.display(),
                root.as_ref().display(),
                WORKSPACE_BOUNDARY_NOTE
            ),
        });
    }
    Ok(resolved)
}

/// Resolves a path and enforces containment in the allowed roots.
///
/// When there is no allowed root and no allowed file, the path is resolved and
/// returned unchanged — that is the full-access case, and it is the reason
/// this function takes an optional root rather than requiring one.
///
/// # Errors
///
/// Returns [`WorkspaceBoundaryError`] when the path escapes every allowed root
/// and is not one of the exactly-allowed files.
pub fn resolve_allowed_path(
    path: impl AsRef<Path>,
    workspace: Option<&Path>,
    allowed_root: Option<&Path>,
    extra_allowed_roots: &[PathBuf],
    extra_allowed_files: &[PathBuf],
) -> Result<PathBuf, WorkspaceBoundaryError> {
    let requested = path.as_ref();
    let resolved = resolve_against(requested, workspace);
    if allowed_root.is_none() && extra_allowed_files.is_empty() {
        return Ok(resolved);
    }

    let mut roots: Vec<&Path> = Vec::new();
    if let Some(root) = allowed_root {
        roots.push(root);
    }
    for extra in extra_allowed_roots {
        roots.push(extra.as_path());
    }

    // An exactly-allowed file must *resolve* to itself: a path that reaches
    // the file through a symlink pointing elsewhere is not that file.
    let exact_allowed = !extra_allowed_files.is_empty()
        && extra_allowed_files
            .iter()
            .any(|allowed| same_file(allowed, &resolved));

    if !roots.iter().any(|root| is_path_within(&resolved, root)) && !exact_allowed {
        let boundary = allowed_root
            .map(|root| root.display().to_string())
            .unwrap_or_else(|| "allowed files".to_string());
        return Err(WorkspaceBoundaryError {
            message: format!(
                "Path {} is outside allowed directory {}{}",
                requested.display(),
                boundary,
                WORKSPACE_BOUNDARY_NOTE
            ),
        });
    }

    Ok(resolved)
}

/// Resolves a path, following symlinks where the path exists.
///
/// A symlink inside the workspace that points outside it must not be a way
/// out. Resolving lexically would leave the link itself in the path and the
/// check would pass, so the path is resolved through the filesystem.
///
/// A path that does not exist yet — a file about to be written — cannot be
/// canonicalised, so the deepest existing ancestor is canonicalised and the
/// rest is appended. That is what makes the check work for writes as well as
/// reads.
fn resolve_existing(path: &Path) -> PathBuf {
    let absolute = absolutize(&expand_tilde(path));
    if let Ok(resolved) = absolute.canonicalize() {
        return resolved;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current = absolute.as_path();
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(resolved) = parent.canonicalize() {
            let mut out = resolved;
            for part in suffix.iter().rev() {
                out.push(part);
            }
            return out;
        }
        current = parent;
    }
    absolute
}

/// Resolves a path, interpreting a relative one against a workspace.
fn resolve_against(path: &Path, workspace: Option<&Path>) -> PathBuf {
    let candidate = expand_tilde(path);
    if candidate.is_absolute() {
        return absolutize(&candidate);
    }
    match workspace {
        Some(workspace) => absolutize(&expand_tilde(workspace).join(candidate)),
        None => absolutize(&candidate),
    }
}

/// Resolves a path to an absolute, normalised form.
///
/// Symlinks are *not* followed here. The filesystem tools resolve the final
/// target themselves, and a lexical resolution is the conservative one: it
/// cannot be fooled by a symlink that changes underneath the check.
fn resolve_lexically(path: &Path) -> PathBuf {
    absolutize(&expand_tilde(path))
}

/// Makes a path absolute and removes `.` and `..` components.
///
/// `..` is removed lexically rather than by touching the filesystem, so a
/// path that does not exist still resolves the same way.
fn absolutize(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Expands a leading `~` to the user's home directory.
fn expand_tilde(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return nanobot_config_home();
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        return nanobot_config_home().join(rest);
    }
    path.to_path_buf()
}

/// The user's home directory.
fn nanobot_config_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Whether two paths name the same file.
///
/// Falls back to a lexical comparison when the files do not exist, so the
/// check still works for a path the tool is about to create.
fn same_file(left: &Path, right: &Path) -> bool {
    let left = resolve_lexically(left);
    let right = resolve_lexically(right);
    if left == right {
        return true;
    }
    match (std::fs::metadata(&left), std::fs::metadata(&right)) {
        (Ok(a), Ok(b)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                a.dev() == b.dev() && a.ino() == b.ino()
            }
            #[cfg(not(unix))]
            {
                a.len() == b.len() && a.modified().ok() == b.modified().ok()
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        WorkspaceAccessMode, default_access_mode, is_path_within, require_path_within,
        resolve_allowed_path,
    };
    use std::path::{Path, PathBuf};

    fn tempdir() -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("nb-policy-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create");
        dir
    }

    #[test]
    fn the_access_mode_accepts_the_spellings_upstream_accepts() {
        assert_eq!(
            WorkspaceAccessMode::parse("restricted").unwrap(),
            WorkspaceAccessMode::Restricted
        );
        assert_eq!(
            WorkspaceAccessMode::parse("restrict").unwrap(),
            WorkspaceAccessMode::Restricted
        );
        assert_eq!(
            WorkspaceAccessMode::parse("Full").unwrap(),
            WorkspaceAccessMode::Full
        );
        assert_eq!(
            WorkspaceAccessMode::parse("full-access").unwrap(),
            WorkspaceAccessMode::Full
        );
        assert_eq!(
            WorkspaceAccessMode::parse("full_access").unwrap(),
            WorkspaceAccessMode::Full
        );
    }

    #[test]
    fn an_unknown_access_mode_is_refused_with_the_upstream_message() {
        let error = WorkspaceAccessMode::parse("sideways").unwrap_err();
        assert_eq!(error, "access_mode must be restricted or full");
    }

    #[test]
    fn the_default_mode_follows_the_restrict_setting() {
        assert_eq!(default_access_mode(true), WorkspaceAccessMode::Restricted);
        assert_eq!(default_access_mode(false), WorkspaceAccessMode::Full);
    }

    #[test]
    fn a_path_inside_the_root_is_within_it() {
        let root = tempdir();
        assert!(is_path_within(root.join("a/b.txt"), &root));
        assert!(is_path_within(&root, &root));
    }

    #[test]
    fn a_path_that_climbs_out_of_the_root_is_not_within_it() {
        let root = tempdir();
        assert!(!is_path_within(root.join("../outside.txt"), &root));
        assert!(!is_path_within(Path::new("/etc/passwd"), &root));
    }

    #[test]
    fn requiring_a_path_inside_the_root_returns_the_resolved_path() {
        let root = tempdir();
        let resolved = require_path_within(root.join("a.txt"), &root).expect("allowed");
        assert!(resolved.ends_with("a.txt"));
    }

    #[test]
    fn requiring_a_path_outside_the_root_is_a_boundary_error() {
        let root = tempdir();
        let error = require_path_within(root.join("../outside.txt"), &root).unwrap_err();
        assert!(
            error.message.contains("outside allowed directory"),
            "{error:?}"
        );
        // The note is what stops a model from retrying with a shell command.
        assert!(error.message.contains("hard policy boundary"), "{error:?}");
    }

    #[test]
    fn with_no_allowed_root_a_path_is_resolved_but_not_contained() {
        // Full access: the path resolves against the workspace and is allowed
        // to leave it.
        let root = tempdir();
        let resolved =
            resolve_allowed_path("../elsewhere.txt", Some(&root), None, &[], &[]).expect("allowed");
        assert!(!resolved.starts_with(&root));
    }

    #[test]
    fn with_an_allowed_root_a_path_outside_it_is_refused() {
        let root = tempdir();
        let error = resolve_allowed_path("../elsewhere.txt", Some(&root), Some(&root), &[], &[])
            .unwrap_err();
        assert!(
            error.message.contains("outside allowed directory"),
            "{error:?}"
        );
    }

    #[test]
    fn an_extra_allowed_root_is_reachable() {
        let root = tempdir();
        let extra = tempdir();
        let file = extra.join("allowed.txt");
        std::fs::write(&file, "ok").expect("write");
        let resolved = resolve_allowed_path(
            &file,
            Some(&root),
            Some(&root),
            std::slice::from_ref(&extra),
            &[],
        )
        .expect("allowed");
        assert_eq!(resolved, file);
    }

    #[test]
    fn an_exactly_allowed_file_is_reachable_even_outside_the_root() {
        let root = tempdir();
        let outside = tempdir();
        let file = outside.join("special.txt");
        std::fs::write(&file, "ok").expect("write");
        let resolved = resolve_allowed_path(
            &file,
            Some(&root),
            Some(&root),
            &[],
            std::slice::from_ref(&file),
        )
        .expect("allowed");
        assert_eq!(resolved, file);
    }

    #[test]
    fn a_relative_path_resolves_against_the_workspace() {
        let root = tempdir();
        let resolved = resolve_allowed_path("notes.txt", Some(&root), None, &[], &[]).expect("ok");
        assert!(resolved.ends_with("notes.txt"));
        assert!(resolved.is_absolute());
    }
}
