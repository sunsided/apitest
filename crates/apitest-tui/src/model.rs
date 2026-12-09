//! What the UI knows about the current or last run, folded from its events.

use std::time::{Duration, Instant};

use apitest::Outcome;
use apitest::events::{Event, RunOutcome};

/// The current or last run.
#[derive(Debug, Default)]
pub(crate) struct RunInfo {
    /// Display number: the first run of the session is 1.
    pub(crate) number: u32,
    /// When it started; `None` before the first run.
    pub(crate) started: Option<Instant>,
    /// When it ended and how; `None` while it runs.
    pub(crate) ended: Option<(Instant, RunOutcome)>,
    /// Tests the run selected.
    pub(crate) planned: usize,
    /// Tests that finished.
    pub(crate) finished: usize,
    /// Finished tests that failed.
    pub(crate) failed: usize,
    /// Finished tests that were skipped.
    pub(crate) skipped: usize,
}

impl RunInfo {
    /// Resets for the next run, started `at`.
    pub(crate) fn start(&mut self, at: Instant) {
        *self = RunInfo {
            number: self.number + 1,
            started: Some(at),
            ..RunInfo::default()
        };
    }

    /// Whether a run is in progress.
    pub(crate) fn running(&self) -> bool {
        self.started.is_some() && self.ended.is_none()
    }

    /// Time since the run started, or its whole duration once it ended.
    pub(crate) fn elapsed(&self, now: Instant) -> Duration {
        let end = self.ended.as_ref().map_or(now, |(at, _)| *at);
        self.started
            .map_or(Duration::ZERO, |s| end.saturating_duration_since(s))
    }

    /// Folds `event`, received `at`, in.
    pub(crate) fn on_event(&mut self, event: &Event, at: Instant) {
        match event {
            Event::RunStarted { suites, .. } => {
                self.planned = suites.iter().map(|s| s.tests.len()).sum();
            }
            Event::TestFinished { report, .. } => {
                self.finished += 1;
                match report.outcome {
                    Outcome::Failed { .. } => self.failed += 1,
                    Outcome::Skipped { .. } => self.skipped += 1,
                    Outcome::Passed if !report.passed() => self.failed += 1,
                    Outcome::Passed => {}
                }
            }
            Event::RunFinished { outcome, .. } => self.end(at, outcome.clone()),
            _ => {}
        }
    }

    /// Ends the run `at` with `outcome`, unless it already ended.
    pub(crate) fn end(&mut self, at: Instant, outcome: RunOutcome) {
        if self.ended.is_none() {
            self.ended = Some((at, outcome));
        }
    }
}
