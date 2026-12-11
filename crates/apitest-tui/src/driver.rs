//! Starting runs: each one a fresh run of the selected tests on a task of
//! its own, with its own event sink, as `apitest run` would run them.

use std::collections::BTreeSet;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinHandle};

use apitest::Cancel;
use apitest::events::{EventReceiver, EventSink, observe_run};
use apitest::runner::{RunConfig, RunFixtures, Selection, run_suite_in, selects_tests, skip_suite};
use apitest::suite::Suite;

use crate::prompt::{Asked, TuiPrompter};

/// What a finished run task hands back: the errors of the run fixtures'
/// teardown, masked. The reports arrive as events.
pub(crate) type RunResult = Result<Vec<String>, JoinError>;

/// Starts runs of the loaded suites.
pub(crate) struct Runner {
    /// The suites, shared with every run task.
    suites: Arc<Vec<Suite>>,
    /// The configuration each run starts from; its prompter sends to
    /// `prompts`.
    pub(crate) cfg: RunConfig,
    /// The prompts of the runs' interactive tests, for the UI to answer.
    pub(crate) prompts: mpsc::UnboundedReceiver<Asked>,
}

/// A run in progress.
#[derive(Debug)]
pub(crate) struct ActiveRun {
    /// Its events.
    pub(crate) rx: EventReceiver,
    /// The task running it.
    pub(crate) task: JoinHandle<Vec<String>>,
    /// Stops it; its cleanups still run.
    pub(crate) cancel: Cancel,
}

impl Runner {
    /// A runner of `suites` under `cfg`, whose tests ask the person through
    /// [`Runner::prompts`] instead of the terminal, which the UI owns.
    pub(crate) fn new(suites: Vec<Suite>, mut cfg: RunConfig) -> Self {
        let (tx, prompts) = mpsc::unbounded_channel();
        cfg.prompter = Arc::new(TuiPrompter(tx));
        Self {
            suites: Arc::new(suites),
            cfg,
            prompts,
        }
    }

    /// Runs `suites` under `cfg` from now on, asking through the same
    /// channel.
    pub(crate) fn reload(&mut self, suites: Vec<Suite>, mut cfg: RunConfig) {
        cfg.prompter = Arc::clone(&self.cfg.prompter);
        self.suites = Arc::new(suites);
        self.cfg = cfg;
    }

    /// Starts a run of the tests `select` picks, in the suites named
    /// `only`, or in every suite without it. Suite and run fixtures, hooks
    /// and the drift check run again, so a rerun behaves like
    /// `apitest run`.
    pub(crate) fn start(&self, select: Selection, only: Option<&BTreeSet<String>>) -> ActiveRun {
        let (sink, rx) = EventSink::new();
        let mut cfg = self.cfg.clone();
        cfg.only.clear();
        cfg.select = select;
        cfg.events = Some(sink);
        // A token of its own: cancelling this run must not cancel the next.
        cfg.cancel = Cancel::default();
        let cancel = cfg.cancel.clone();

        let suites = match only {
            Some(names) => Arc::new(
                self.suites
                    .iter()
                    .filter(|s| names.contains(&s.name))
                    .cloned()
                    .collect(),
            ),
            None => self.suites.clone(),
        };
        let task = tokio::spawn(async move {
            let (owned, c) = (suites.clone(), cfg.clone());
            observe_run(&suites, &cfg, async move { run_all(&owned, &c).await }).await
        });

        ActiveRun { rx, task, cancel }
    }
}

/// Runs `suites` under `cfg` between the run fixtures' setup and teardown,
/// as `apitest run` does. Returns the teardown errors and whether the run
/// passed.
async fn run_all(suites: &[Suite], cfg: &RunConfig) -> (Vec<String>, bool) {
    let selected = suites.iter().any(|s| selects_tests(s, cfg));
    let (setup, fixtures) = if selected {
        match RunFixtures::setup(suites, cfg).await {
            Ok(f) => (Ok(()), f),
            Err(e) => (Err(e), RunFixtures::none()),
        }
    } else {
        (Ok(()), RunFixtures::none())
    };

    let mut passed = setup.is_ok();
    for s in suites {
        let report = match &setup {
            Ok(()) => run_suite_in(s, cfg, &fixtures).await,
            Err(e) => skip_suite(s, cfg, e),
        };
        passed &= report.passed();
    }

    let errors: Vec<String> = fixtures
        .teardown()
        .await
        .iter()
        .map(|e| cfg.redactor.redact(e))
        .collect();
    let passed = passed && errors.is_empty();
    (errors, passed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use apitest::Outcome;
    use apitest::context::Scope;
    use apitest::events::{Event, RunOutcome};

    /// A suite with one passing and one failing test, no HTTP.
    fn suite() -> Suite {
        Suite::new("s")
            .test("ok", |_cx| async { Ok(()) })
            .test("bad", |_cx| async { anyhow::bail!("boom") })
    }

    /// Every event of a run of `select`.
    async fn events(select: Selection) -> Vec<Event> {
        run_events(suite(), select).await
    }

    /// Every event of a run of `select` in `suite`.
    async fn run_events(suite: Suite, select: Selection) -> Vec<Event> {
        let runner = Runner::new(vec![suite], RunConfig::default());
        let mut run = runner.start(select, None);
        let mut out = vec![];
        while let Some(e) = run.rx.recv().await {
            let last = matches!(e, Event::RunFinished { .. });
            out.push(e);
            if last {
                break;
            }
        }

        assert_eq!(run.task.await.unwrap(), Vec::<String>::new());
        out
    }

    #[tokio::test]
    async fn a_run_streams_from_run_started_to_run_finished() {
        let events = events(Selection::All).await;
        assert!(matches!(events[0], Event::RunStarted { .. }));
        let finished = events
            .iter()
            .filter(|e| matches!(e, Event::TestFinished { .. }))
            .count();
        assert_eq!(finished, 2);
        assert!(matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: RunOutcome::Failed,
                ..
            })
        ));
    }

    /// A run fixture that fails skips every suite; a run that selects no
    /// test doesn't set it up at all.
    #[tokio::test]
    async fn a_failing_run_fixture_skips_the_suites() {
        let failing = || {
            suite().fixture("db", Scope::Run, |_cx| async {
                Err::<u8, _>(anyhow::anyhow!("no db"))
            })
        };
        let events = run_events(failing(), Selection::All).await;
        let skipped = events.iter().any(|e| {
            matches!(e, Event::SuiteFinished { report, .. }
                if report.tests.iter().all(|t| matches!(t.outcome, Outcome::Skipped { .. })))
        });
        assert!(skipped, "{events:?}");
        assert!(matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: RunOutcome::Failed,
                ..
            })
        ));

        let events = run_events(failing(), Selection::Exact([].into())).await;
        assert!(matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: RunOutcome::Passed,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn a_rerun_selects_exactly() {
        let id = suite().test_id(&suite().tests[0]);
        let events = events(Selection::Exact([id.clone()].into())).await;
        let ids: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::TestFinished { report, .. } => Some(report.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, [id.as_str()]);
        assert!(matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: RunOutcome::Passed,
                ..
            })
        ));
    }
}
