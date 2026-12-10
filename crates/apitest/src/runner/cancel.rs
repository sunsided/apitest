//! Cancelling a running run ([`Cancel`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::watch;

/// The `Skipped` reason of a test that a cancelled run did not start or
/// whose body it dropped.
pub(crate) const CANCELLED: &str = "cancelled";

/// Stops a run from outside: Ctrl-C, a TUI's stop key, an MCP session's end.
///
/// Clones share the state, so keep a clone of [`RunConfig::cancel`](crate::RunConfig::cancel)
/// and call [`Cancel::cancel`] on it while the run goes on. The run then
/// starts no further test, gives the tests that are running
/// [`RunConfig::cancel_grace`](crate::RunConfig::cancel_grace) to finish
/// their fixtures, `before_each` hooks, setup and body, drops those still
/// running, and runs every cleanup of every open scope as usual, each
/// bounded by `hook_timeout`. A fixture dropped during its setup registers
/// no teardown, as on a timeout. Suite and run setup (`before_all`, suite and
/// run fixtures) are not dropped: they run to `hook_timeout`. Tests that did
/// not run or were dropped are `Skipped { reason: "cancelled" }`, and the
/// run's `RunFinished` event says `cancelled` if that happened to any test.
#[derive(Debug, Clone)]
pub struct Cancel {
    /// `true` once [`Cancel::cancel`] was called.
    state: Arc<watch::Sender<bool>>,
    /// `true` once the cancel kept a test from running or dropped one.
    cut_short: Arc<AtomicBool>,
}

impl Default for Cancel {
    fn default() -> Self {
        Cancel {
            state: Arc::new(watch::Sender::new(false)),
            cut_short: Arc::default(),
        }
    }
}

impl Cancel {
    /// Cancels the run. Calling it again does nothing.
    pub fn cancel(&self) {
        self.state.send_replace(true);
    }

    /// Whether [`Cancel::cancel`] was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.state.borrow()
    }

    /// Whether the cancel cut the run short: it kept a test from running or
    /// dropped one. A cancel that came after the last test ended did not.
    #[must_use]
    pub fn cut_short(&self) -> bool {
        self.cut_short.load(Ordering::SeqCst)
    }

    /// Records that the cancel kept a test from running or dropped one.
    pub(crate) fn mark_cut_short(&self) {
        self.cut_short.store(true, Ordering::SeqCst);
    }

    /// Resolves once the run is cancelled (at once if it already is).
    pub async fn cancelled(&self) {
        // The sender lives in `self`, so the channel cannot close while we wait.
        let _ = self.state.subscribe().wait_for(|c| *c).await;
    }
}

/// The error a test body ends with when a cancelled run dropped it, or
/// never started it.
#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(CANCELLED)
    }
}

impl std::error::Error for Cancelled {}
