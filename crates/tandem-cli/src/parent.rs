//! `tandem mcp` ends with the client that started it (T-368).
//!
//! The MCP client (a Claude session) owns the server's stdin: when it ends, stdin closes and
//! [`crate::mcp::serve`] returns. A pipe inherited by a grandchild can keep stdin open after
//! the client died, though: on Unix the orphan is then adopted (its parent PID changes), and
//! [`until_orphaned`] notices it.

use std::time::Duration;

/// How often the parent is checked: an orphan lingers this long at most.
pub const EVERY: Duration = Duration::from_secs(5);

/// Returns when `current` (the parent PID now) differs from `initial` (the parent at start).
/// Pending forever when `initial` is `None`: the system has no way to tell (Windows does not
/// reparent, and there the client's death closes the pipe anyway).
pub async fn until_orphaned(initial: Option<u32>, current: impl Fn() -> u32, every: Duration) {
    let Some(initial) = initial else {
        return std::future::pending().await;
    };
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if current() != initial {
            return;
        }
    }
}

/// The process's parent PID, where it can change when the parent dies.
#[cfg(unix)]
pub fn parent_id() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
pub fn parent_id() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn returns_once_the_parent_changes() {
        let parent = Arc::new(AtomicU32::new(400));
        let watched = parent.clone();
        let watch = tokio::spawn(until_orphaned(
            Some(400),
            move || watched.load(Ordering::SeqCst),
            EVERY,
        ));
        tokio::time::sleep(EVERY * 3).await;
        assert!(!watch.is_finished(), "the parent is still alive");
        parent.store(1, Ordering::SeqCst);
        tokio::time::timeout(EVERY * 2, watch)
            .await
            .expect("it notices the new parent within a period")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_parent_id_it_never_returns() {
        let watch = until_orphaned(None, || 1, EVERY);
        assert!(
            tokio::time::timeout(EVERY * 100, watch).await.is_err(),
            "nothing to watch: it waits forever"
        );
    }
}
