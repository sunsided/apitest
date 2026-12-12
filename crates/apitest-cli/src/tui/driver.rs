//! Starting runs: each one a fresh run of the selected tests on a task of
//! its own, with its own event sink, as `apitest run` would run them.

use std::collections::BTreeSet;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinHandle};

use apitest::Cancel;
use apitest::SuiteReport;
use apitest::events::{Event, EventReceiver, EventSink, observe_run};
use apitest::interactive::InteractivePolicy;
use apitest::load::{LoadPlan, LoadReport, Scenario, run_load};
use apitest::runner::{RunConfig, Selection, run_suites_reporting, update_lockfile};
use apitest::suite::Suite;

use crate::tui::cargo::{self, Cargo, Record};
use crate::tui::load_tab::LoadProfile;
use crate::tui::prompt::{Asked, TuiPrompter};

/// What a finished run task hands back. The reports arrive as events.
pub(crate) type RunResult = Result<Done, JoinError>;

/// What a run task ends with, besides its events.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Done {
    /// For a run that was to update the lockfile: whether it did, or why
    /// not, masked.
    pub(crate) lock: Option<String>,
    /// For a `--cargo` run: what its file records besides its events.
    pub(crate) cargo: Option<Record>,
}

/// Starts runs of the loaded suites.
pub(crate) struct Runner {
    /// The suites, shared with every run task.
    suites: Arc<Vec<Suite>>,
    /// The configuration each run starts from; its prompter sends to
    /// `prompts`.
    pub(crate) cfg: RunConfig,
    /// The prompts of the runs' interactive tests, for the UI to answer.
    pub(crate) prompts: mpsc::UnboundedReceiver<Asked>,
    /// Whether the loaded suites are only part of the project's, so a
    /// lockfile update keeps the usage of the others.
    pub(crate) partial: bool,
    /// With `--cargo`, runs run this instead of the loaded suites.
    pub(crate) cargo: Option<Cargo>,
}

/// The events of a run in progress.
#[derive(Debug)]
pub(crate) enum Events {
    /// From the sink of a run in this process.
    Sink(EventReceiver),
    /// Merged from the test processes of a `--cargo` run.
    Merged(mpsc::UnboundedReceiver<Event>),
}

impl Events {
    /// The next event; `None` once the stream ended.
    pub(crate) async fn recv(&mut self) -> Option<Event> {
        match self {
            Events::Sink(rx) => rx.recv().await,
            Events::Merged(rx) => rx.recv().await,
        }
    }

    /// The next event if one is queued.
    pub(crate) fn try_recv(&mut self) -> Option<Event> {
        match self {
            Events::Sink(rx) => rx.try_recv(),
            Events::Merged(rx) => rx.try_recv().ok(),
        }
    }
}

/// A run in progress.
#[derive(Debug)]
pub(crate) struct ActiveRun {
    /// Its events.
    pub(crate) rx: Events,
    /// The task running it.
    pub(crate) task: JoinHandle<Done>,
    /// Stops it; its cleanups still run.
    pub(crate) cancel: Cancel,
}

/// A load run in progress.
#[derive(Debug)]
pub(crate) struct ActiveLoad {
    /// Its events, of which its ticks matter.
    pub(crate) rx: EventReceiver,
    /// The task running it; it ends with the report, masked.
    pub(crate) task: JoinHandle<LoadReport>,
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
            partial: false,
            cargo: None,
        }
    }

    /// The loaded suites.
    pub(crate) fn suites(&self) -> &[Suite] {
        &self.suites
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
    /// `apitest run`. With `--cargo`, cargo runs the tests instead.
    pub(crate) fn start(&self, select: Selection, only: Option<&BTreeSet<String>>) -> ActiveRun {
        match &self.cargo {
            Some(c) => cargo::start(c, &select),
            None => self.spawn(select, only, false),
        }
    }

    /// Starts a run of the tests `select` picks in every suite that writes
    /// their contract usage to the lockfile if it passes, as
    /// `apitest run --update-lock` does.
    pub(crate) fn start_locking(&self, select: Selection) -> ActiveRun {
        self.spawn(select, None, true)
    }

    /// Starts a load run of test `test` of suite `suite` under `profile`, as
    /// `apitest load` runs it: quiet, never asking the person (an
    /// interactive test is refused), with suite fixtures and hooks of its
    /// own. `None` if no loaded suite has that name.
    pub(crate) fn start_load(
        &self,
        suite: &str,
        test: &str,
        profile: &LoadProfile,
    ) -> Option<ActiveLoad> {
        let suite = self.suites.iter().find(|s| s.name == suite)?.clone();
        let (sink, rx) = EventSink::new();
        let mut cfg = self.cfg.clone();
        cfg.events = Some(sink);
        cfg.cancel = Cancel::default();
        cfg.quiet = true;
        cfg.interactive = InteractivePolicy::Skip;
        cfg.validate_every = profile.validate_every;
        let cancel = cfg.cancel.clone();

        let mut scenario = Scenario::new(test, profile.executor.clone());
        scenario.thresholds.clone_from(&profile.thresholds);
        let plan = LoadPlan::new(suite).scenario(scenario);
        let task = tokio::spawn(async move { run_load(&plan, &cfg).await });
        Some(ActiveLoad { rx, task, cancel })
    }

    /// [`Runner::start`], updating the lockfile after the run with `lock`.
    fn spawn(&self, select: Selection, only: Option<&BTreeSet<String>>, lock: bool) -> ActiveRun {
        let (sink, rx) = EventSink::new();
        let mut cfg = self.cfg.clone();
        cfg.update_lock = lock;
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
        let partial = self.partial || only.is_some();
        let task = tokio::spawn(async move {
            let (owned, c) = (suites.clone(), cfg.clone());
            observe_run(
                &suites,
                &cfg,
                async move { run_all(&owned, &c, partial).await },
            )
            .await
        });

        ActiveRun {
            rx: Events::Sink(rx),
            task,
            cancel,
        }
    }
}

/// Runs `suites` under `cfg` between the run fixtures' setup and teardown,
/// as `apitest run` does (the last suite's report carries their teardown
/// failures), and then updates the lockfile if `cfg` asks for it; a
/// `partial` run is some of the loaded suites. Returns how it ended and
/// whether the run passed.
async fn run_all(suites: &[Suite], cfg: &RunConfig, partial: bool) -> (Done, bool) {
    let (reports, _) = run_suites_reporting(suites, cfg, |_| {}).await;
    let passed = reports.iter().all(SuiteReport::passed);
    let lock = cfg
        .update_lock
        .then(|| match update_lockfile(cfg, suites, &reports, partial) {
            Ok(None) => "lockfile updated".to_string(),
            Ok(Some(why)) => format!("lockfile not updated: {why}"),
            Err(e) => cfg.redactor.redact(&format!("lockfile not updated: {e:#}")),
        });
    let done = Done { lock, cargo: None };
    (done, passed)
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

        assert_eq!(run.task.await.unwrap(), Done::default());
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

    /// A run fixture whose teardown fails fails the run: the last suite's
    /// one `SuiteFinished` carries the error, and the run is failed.
    #[tokio::test]
    async fn a_failed_run_fixture_teardown_fails_the_last_suite() {
        let fixture = Suite::new("a")
            .fixture_with_teardown(
                "db",
                Scope::Run,
                |_| async { Ok(1) },
                |_| async { Err(anyhow::anyhow!("db gone")) },
            )
            .test("ok", |_cx| async { Ok(()) });
        let other = Suite::new("b").test("ok", |_cx| async { Ok(()) });
        let runner = Runner::new(vec![fixture, other], RunConfig::default());
        let mut run = runner.start(Selection::All, None);
        let mut finished = vec![];
        let mut outcome = None;
        while let Some(e) = run.rx.recv().await {
            match e {
                Event::SuiteFinished { report, .. } => finished.push(report),
                Event::RunFinished { outcome: o, .. } => {
                    outcome = Some(o);
                    break;
                }
                _ => {}
            }
        }

        assert_eq!(run.task.await.unwrap(), Done::default());
        let names: Vec<&str> = finished.iter().map(|r| r.suite.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(finished[0].teardown_errors, Vec::<String>::new());
        let errors = finished[1].teardown_errors.join("\n");
        assert!(errors.contains("db gone"), "{errors}");
        assert!(matches!(outcome, Some(RunOutcome::Failed)), "{outcome:?}");
    }

    /// A run that updates the lockfile writes nothing when a test failed,
    /// and says why.
    #[tokio::test]
    async fn a_failed_run_does_not_update_the_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("apitest.lock.nova");
        let cfg = RunConfig::default().lockfile(&path);
        let runner = Runner::new(vec![suite()], cfg);
        let mut run = runner.start_locking(Selection::All);
        while let Some(e) = run.rx.recv().await {
            if matches!(e, Event::RunFinished { .. }) {
                break;
            }
        }

        let done = run.task.await.unwrap();
        assert_eq!(
            done.lock.as_deref(),
            Some("lockfile not updated: 1 test failed")
        );
        assert!(!path.exists());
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
