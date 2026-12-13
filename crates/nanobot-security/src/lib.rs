//! Security policy for nanobot-rs.
//!
//! Two boundaries, and both of them are decisions rather than defaults:
//!
//! - [`network`] decides which URLs the agent may fetch. An agent that can
//!   fetch a URL can reach anything the machine can reach, including services
//!   on the local network and the cloud metadata endpoint. The guard resolves
//!   the hostname and checks the *addresses*, not the spelling of the URL,
//!   because `http://evil.test` and `http://127.0.0.1` are the same request
//!   as far as the network is concerned.
//! - [`workspace`] decides which paths the agent may touch. The rule is
//!   containment: a path is allowed when it resolves inside a granted root.
//!   Resolving first is what makes symlinks and `..` traversals behave.
//!
//! Both are application-level guards. They are not a substitute for an OS
//! sandbox, and they are not claimed to be one.

pub mod network;
pub mod workspace;

pub use network::{AllowedTarget, NetworkError, NetworkPolicy};
pub use workspace::{
    WorkspaceAccessMode, WorkspaceBoundaryError, WorkspaceScope, default_access_mode,
    is_path_within, require_path_within, resolve_allowed_path,
};

/// The note appended to every workspace-boundary error.
///
/// The wording is deliberate. A boundary is not a transient failure: retrying
/// with a different tool, a shell command or an encoded path will not make the
/// path allowed, and a model that believes it might will try. Telling it so
/// stops a loop of increasingly creative attempts.
pub const WORKSPACE_BOUNDARY_NOTE: &str = " (this is a hard policy boundary, not a transient failure; \
     do not retry with shell tricks or alternative tools, and ask \
     the user how to proceed if the resource is genuinely required)";
