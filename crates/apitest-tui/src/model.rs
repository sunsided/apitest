//! What the UI knows about the current or last run, folded from its events.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use apitest::Outcome;
use apitest::events::{Event, RunOutcome};
use apitest::report::TestReport;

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
    /// Ids of the tests counted in `finished`.
    seen: HashSet<String>,
    /// The run's fingerprint, once it started.
    pub(crate) fingerprint: Option<String>,
    /// What went into the fingerprint, readable.
    pub(crate) fingerprint_inputs: Vec<(String, String)>,
    /// The host it runs on, once it started.
    pub(crate) host: Option<String>,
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
            Event::RunStarted {
                suites,
                fingerprint,
                fingerprint_inputs,
                host,
                ..
            } => {
                // A merged `--cargo` run sends one per test process.
                self.planned += suites.iter().map(|s| s.tests.len()).sum::<usize>();
                self.fingerprint = Some(fingerprint.clone());
                self.fingerprint_inputs.clone_from(fingerprint_inputs);
                self.host = Some(host.clone());
            }
            Event::TestFinished { report, .. } => self.count(report),
            // Tests skipped with their suite's setup have no `TestFinished`.
            Event::SuiteFinished { report, .. } => {
                for t in &report.tests {
                    if !self.seen.contains(&t.id) {
                        self.count(t);
                    }
                }
            }
            Event::RunFinished { outcome, .. } => self.end(at, outcome.clone()),
            _ => {}
        }
    }

    /// Counts the finished test `report`.
    fn count(&mut self, report: &TestReport) {
        self.seen.insert(report.id.clone());
        self.finished += 1;
        // Tests the run's policy held back are reported but not planned.
        self.planned = self.planned.max(self.finished);
        match report.outcome {
            Outcome::Skipped { .. } => self.skipped += 1,
            _ if !report.passed() => self.failed += 1,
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
