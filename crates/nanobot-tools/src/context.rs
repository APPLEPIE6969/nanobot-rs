//! The context of the turn a tool call belongs to.
//!
//! Some tools need to know *where* they were called from — the cron tool
//! binds a new job to the session and chat that asked for it, so the reply
//! lands where the request came from.
//!
//! The registry is built once and shared by every session, so the binding
//! cannot live in the tool. It lives in the turn, and the turn's task carries
//! it.
//!
//! A task-local is the right shape here: each turn runs in its own task, so
//! two sessions running at the same time cannot see each other's context. A
//! shared `Mutex` would work for one session and race for two.

use std::future::Future;

use tokio::task_local;

/// What the current turn knows about itself.
#[derive(Debug, Clone)]
pub struct TurnContext {
    /// The session the turn runs in.
    pub session_key: String,
    /// The channel the turn came from.
    pub channel: String,
    /// The chat the turn came from.
    pub chat_id: String,
}

task_local! {
    /// The context of the turn currently running.
    ///
    /// Empty when a tool is called outside a turn — a test, or a command.
    static TURN_CONTEXT: TurnContext;
}

/// Runs a future with a turn context in scope.
pub async fn scope<F>(context: TurnContext, future: F) -> F::Output
where
    F: Future,
{
    TURN_CONTEXT.scope(context, future).await
}

/// The current turn's context, if there is one.
///
/// Returns `None` outside a turn. A tool that needs the binding says so,
/// rather than guessing.
pub fn current() -> Option<TurnContext> {
    TURN_CONTEXT.try_with(|context| context.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::{TurnContext, current, scope};

    fn context() -> TurnContext {
        TurnContext {
            session_key: "telegram:42".to_string(),
            channel: "telegram".to_string(),
            chat_id: "42".to_string(),
        }
    }

    #[tokio::test]
    async fn the_context_is_visible_inside_the_scope() {
        let seen = scope(context(), async { current() }).await;
        assert_eq!(seen.map(|c| c.session_key).as_deref(), Some("telegram:42"));
    }

    #[tokio::test]
    async fn there_is_no_context_outside_a_turn() {
        assert!(current().is_none());
    }

    #[tokio::test]
    async fn two_turns_do_not_see_each_other() {
        let first = scope(
            TurnContext {
                session_key: "one".to_string(),
                channel: "telegram".to_string(),
                chat_id: "1".to_string(),
            },
            async {
                tokio::task::yield_now().await;
                current().map(|c| c.session_key)
            },
        );
        let second = scope(
            TurnContext {
                session_key: "two".to_string(),
                channel: "telegram".to_string(),
                chat_id: "2".to_string(),
            },
            async { current().map(|c| c.session_key) },
        );
        let (one, two) = tokio::join!(first, second);
        assert_eq!(one.as_deref(), Some("one"));
        assert_eq!(two.as_deref(), Some("two"));
    }
}
