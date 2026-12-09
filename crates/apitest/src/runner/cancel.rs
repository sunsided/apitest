//! Cancelling a running run ([`Cancel`]).

use std::sync::Arc;

use tokio::sync::watch;

/// The `Skipped` reason of a test that a cancelled run did not start or
/// whose body it dropped.
pub(crate) const CANCELLED: &str = "cancelled";

/// Stops a run from outside: Ctrl-C, a TUI's stop key, an MCP session's end.
///
/// Clones share the state, so keep a clone of [`RunConfig::cancel`](crate::RunConfig::cancel)
/// and call [`Cancel::cancel`] on it while the run goes on. The run then
/// starts no further test, gives running test bodies
/// [`RunConfig::cancel_grace`](crate::RunConfig::cancel_grace) to finish,
/// drops those still running, and runs every cleanup of every open scope
/// as usual, each bounded by `hook_timeout`. Tests that did not run or were
/// dropped are `Skipped { reason: "cancelled" }`, and the run's
/// `RunFinished` event says `cancelled`.
#[derive(Debug, Clone)]
pub struct Cancel(Arc<watch::Sender<bool>>);

impl Default for Cancel {
    fn default() -> Self {
        Cancel(Arc::new(watch::Sender::new(false)))
    }
}

impl Cancel {
    /// Cancels the run. Calling it again does nothing.
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    /// Whether [`Cancel::cancel`] was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once the run is cancelled (at once if it already is).
    pub async fn cancelled(&self) {
        // The sender lives in `self`, so the channel cannot close while we wait.
        let _ = self.0.subscribe().wait_for(|c| *c).await;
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
