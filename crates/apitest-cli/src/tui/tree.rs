//! The suites and tests of the session, with what the latest run of each
//! test did. A rerun of some tests resets only those; the others keep
//! their last results.

use std::collections::HashSet;
use std::time::Instant;

use apitest::Outcome;
use apitest::contract::DriftReport;
use apitest::events::{Event, RequestEvent, ScopeEvent, StepId, SuitePlan};
use apitest::report::{SuiteReport, TestReport};

/// Every suite seen so far, in the order they first ran.
#[derive(Debug, Default)]
pub(crate) struct Tree {
    /// The suites.
    pub(crate) suites: Vec<SuiteNode>,
    /// When the current or last run started; event times count from here.
    started: Option<Instant>,
    /// The suites the current run planned so far: a merged `--cargo` run
    /// plans a suite once per test process, and only the first resets it.
    planned: HashSet<String>,
}

/// One suite.
#[derive(Debug)]
pub(crate) struct SuiteNode {
    /// Suite name.
    pub(crate) name: String,
    /// Its tests, in declaration order.
    pub(crate) tests: Vec<TestNode>,
    /// Whether its tests are shown.
    pub(crate) expanded: bool,
    /// Why its setup failed, in its last run.
    pub(crate) setup: Option<Failure>,
    /// `[contract]` and `[teardown]` lines of its last run.
    pub(crate) notes: Vec<Note>,
    /// How long its last run took, once it finished.
    pub(crate) ms: Option<f64>,
}

/// Where a suite is, from its tests, setup and notes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SuiteState {
    /// Not run yet, only queued, or left unfinished by a stopped run with
    /// nothing failed.
    Idle,
    /// A test of it waits or runs.
    Running,
    /// Its last run passed: every test passed or was skipped, and neither
    /// its setup nor a note failed.
    Passed,
    /// Its setup, a test (a cleanup included) or a note failed.
    Failed,
}

/// A suite-level line: a contract check or a failed teardown.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Note {
    /// What it is about: `[contract] billing @ qa`, `[teardown]`.
    pub(crate) label: String,
    /// `ok`, `compatible`, `breaking`, or the error.
    pub(crate) text: String,
    /// Whether it fails the suite.
    pub(crate) bad: bool,
}

/// One test, as of its latest run.
#[derive(Debug)]
pub(crate) struct TestNode {
    /// Harness id.
    pub(crate) id: String,
    /// Test name.
    pub(crate) name: String,
    /// Where it is.
    pub(crate) status: Status,
    /// Its duration, once it finished.
    pub(crate) ms: Option<f64>,
    /// When it began waiting for locks, in ms since the run started.
    pub(crate) waiting_at: Option<f64>,
    /// When its body began, in ms since the run started.
    pub(crate) began_at: Option<f64>,
    /// When it finished, in ms since the run started.
    pub(crate) ended_at: Option<f64>,
    /// Its steps, in the order they started.
    pub(crate) steps: Vec<StepNode>,
    /// Its fixture setups, hooks, setup, teardown and cleanups, as they
    /// ended.
    pub(crate) phases: Vec<Phase>,
    /// The requests it sent.
    pub(crate) requests: Vec<RequestEvent>,
    /// Its log lines.
    pub(crate) logs: Vec<String>,
    /// Why it failed.
    pub(crate) failure: Option<Failure>,
    /// Its failed cleanups.
    pub(crate) teardown_errors: Vec<String>,
}

/// Where a test is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    /// Selected, not started.
    Queued,
    /// Waiting for resource locks or a slot.
    Waiting,
    /// Its body runs.
    Running,
    /// Passed, cleanups included.
    Passed,
    /// Failed, or a cleanup failed.
    Failed,
    /// Skipped, with the reason.
    Skipped(String),
    /// Its run ended without finishing it.
    Unfinished,
}

/// One step of a test.
#[derive(Debug)]
pub(crate) struct StepNode {
    /// Its id within the run.
    pub(crate) id: StepId,
    /// How deep it is nested: 0 for a top-level step.
    pub(crate) depth: usize,
    /// Step name.
    pub(crate) name: String,
    /// Its duration, once it ended.
    pub(crate) ms: Option<f64>,
    /// When it began, in ms since the run started, once it ended.
    pub(crate) at: Option<f64>,
    /// Its error.
    pub(crate) error: Option<String>,
}

/// A fixture setup, hook, test setup or teardown, or a cleanup of a test:
/// a bar of its own in the waterfall.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Phase {
    /// What ran: `fixture db`, `BeforeEach`, `cleanup drop`.
    pub(crate) label: String,
    /// When it began, in ms since the run started.
    pub(crate) at: Option<f64>,
    /// How long it took.
    pub(crate) ms: f64,
    /// Whether it failed.
    pub(crate) failed: bool,
}

/// A failure with its cause chain, for miette.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Failure {
    /// The error and its causes, joined.
    pub(crate) message: String,
    /// The error and its causes, outermost first.
    pub(crate) chain: Vec<String>,
}

impl Tree {
    /// A run started `at`.
    pub(crate) fn start(&mut self, at: Instant) {
        self.started = Some(at);
        self.planned.clear();
    }

    /// Milliseconds from the run's start to `at`.
    pub(crate) fn ms_at(&self, at: Instant) -> f64 {
        self.started.map_or(0.0, |s| {
            at.saturating_duration_since(s).as_secs_f64() * 1000.0
        })
    }

    /// Folds `event`, received `at`, in.
    pub(crate) fn on_event(&mut self, event: &Event, at: Instant) {
        let t = self.ms_at(at);
        match event {
            Event::RunStarted { suites, .. } => suites.iter().for_each(|p| self.plan(p)),
            // `plan` already cleared the notes; adding keeps those of another
            // suite of the same name that this one's node also shows.
            Event::DriftChecked { suite, reports } => {
                self.suite(suite).notes.extend(drift_notes(reports));
            }
            Event::TestWaiting { id, .. } => self.with_test(id, |n| {
                n.status = Status::Waiting;
                n.waiting_at = Some(t);
            }),
            Event::TestStarted { id } => self.with_test(id, |n| {
                n.status = Status::Running;
                n.began_at = Some(t);
            }),
            Event::StepStarted {
                test,
                step,
                parent,
                name,
            } => self.with_test(test, |n| n.step_started(*step, *parent, name)),
            Event::StepFinished { .. }
            | Event::ScopeFinished { .. }
            | Event::CleanupFinished { .. } => self.timed(event),
            Event::Request(r) => {
                if let Some(id) = &r.test {
                    self.with_test(id, |n| n.requests.push(r.clone()));
                }
            }
            Event::Log { scope, line } => {
                if let Some(t) = self.test_in(scope) {
                    t.logs.push(line.clone());
                }
            }
            Event::TestFinished { report, chain } => self.finished(report, chain, t),
            Event::SuiteFinished {
                report,
                setup_chain,
            } => self.suite_finished(report, setup_chain),
            _ => {}
        }
    }

    /// Folds the end of a step, scope or cleanup in, with its timing.
    fn timed(&mut self, event: &Event) {
        match event {
            Event::StepFinished {
                test,
                step,
                ms,
                at_ms,
                error,
            } => self.with_test(test, |n| {
                if let Some(s) = n.steps.iter_mut().find(|s| s.id == *step) {
                    s.ms = Some(*ms);
                    s.at = *at_ms;
                    s.error.clone_from(error);
                }
            }),
            Event::ScopeFinished {
                path,
                kind,
                ms,
                at_ms,
                error,
            } => self.phase(path, scope_label(kind), *at_ms, *ms, error.is_some()),
            Event::CleanupFinished {
                scope,
                label,
                ms,
                at_ms,
                error,
            } => {
                let label = format!("cleanup {label}");
                self.phase(scope, label, *at_ms, *ms, error.is_some());
            }
            _ => {}
        }
    }

    /// The run ended: tests it left queued, waiting or running stay so.
    pub(crate) fn end(&mut self) {
        for n in self.suites.iter_mut().flat_map(|s| &mut s.tests) {
            if matches!(n.status, Status::Queued | Status::Waiting | Status::Running) {
                n.status = Status::Unfinished;
            }
        }
    }

    /// Ids of the tests whose latest run failed.
    pub(crate) fn failed(&self) -> Vec<String> {
        self.suites
            .iter()
            .flat_map(|s| &s.tests)
            .filter(|t| t.status == Status::Failed)
            .map(|t| t.id.clone())
            .collect()
    }

    /// Adds the suite and tests of `plan`, and resets the planned tests.
    fn plan(&mut self, plan: &SuitePlan) {
        // A suite the run leaves out keeps what its last run found.
        let first = !plan.tests.is_empty() && self.planned.insert(plan.suite.clone());
        let suite = self.suite(&plan.suite);
        if first {
            suite.setup = None;
            suite.notes.clear();
            suite.ms = None;
        }

        for p in &plan.tests {
            let fresh = TestNode::new(&p.id, &p.name);
            match suite.tests.iter_mut().find(|t| t.id == p.id) {
                Some(t) => *t = fresh,
                None => suite.tests.push(fresh),
            }
        }
    }

    /// Collapses suite `name` once its run passed, so the tree shows it as
    /// one green line, and expands it otherwise, so what went wrong shows.
    fn fold(&mut self, name: &str) {
        let suite = self.suite(name);
        suite.expanded = suite.state() != SuiteState::Passed;
    }

    /// The suite `name`, added if it is new.
    fn suite(&mut self, name: &str) -> &mut SuiteNode {
        let i = self
            .suites
            .iter()
            .position(|s| s.name == name)
            .unwrap_or_else(|| {
                self.suites.push(SuiteNode::new(name));
                self.suites.len() - 1
            });
        &mut self.suites[i]
    }

    /// Applies `f` to the test `id`, if the tree has it.
    fn with_test(&mut self, id: &str, f: impl FnOnce(&mut TestNode)) {
        if let Some(n) = self
            .suites
            .iter_mut()
            .flat_map(|s| &mut s.tests)
            .find(|t| t.id == id)
        {
            f(n);
        }
    }

    /// The test a scope path (`suite/…/test`) belongs to: the one named by
    /// its innermost matching segment. Suite and run scopes belong to none.
    fn test_in(&mut self, scope: &str) -> Option<&mut TestNode> {
        let mut parts = scope.split('/');
        let suite = parts
            .next()
            .and_then(|s| self.suites.iter_mut().find(|n| n.name == s))?;
        let names: Vec<&str> = parts.collect();
        let i = names
            .iter()
            .rev()
            .find_map(|seg| suite.tests.iter().position(|t| t.name == *seg))?;
        Some(&mut suite.tests[i])
    }

    /// A phase `label` of the test `scope` belongs to, begun `at`.
    fn phase(&mut self, scope: &str, label: String, at: Option<f64>, ms: f64, failed: bool) {
        if let Some(t) = self.test_in(scope) {
            t.phases.push(Phase {
                label,
                at,
                ms,
                failed,
            });
        }
    }

    /// Test `report` finished at `t`.
    fn finished(&mut self, report: &TestReport, chain: &[String], t: f64) {
        self.with_test(&report.id, |n| n.finish(report, chain, t));
    }

    /// A suite finished: its setup failure, teardown errors and the tests
    /// only its report has (those the run's policy held back).
    fn suite_finished(&mut self, report: &SuiteReport, setup_chain: &[String]) {
        if report.not_run {
            return;
        }

        let suite = self.suite(&report.suite);
        suite.ms = Some(report.duration_ms);
        suite.setup = report.setup_error.as_ref().map(|m| Failure {
            message: m.clone(),
            chain: setup_chain.to_vec(),
        });
        suite
            .notes
            .extend(report.teardown_errors.iter().map(|e| Note {
                label: "[teardown]".into(),
                text: e.clone(),
                bad: true,
            }));

        for r in &report.tests {
            let i = suite
                .tests
                .iter()
                .position(|t| t.id == r.id)
                .unwrap_or_else(|| {
                    suite.tests.push(TestNode::new(&r.id, &r.name));
                    suite.tests.len() - 1
                });
            let n = &mut suite.tests[i];
            if n.ms.is_none() {
                n.finish(r, &[], 0.0);
            }
        }

        self.fold(&report.suite);
    }
}

/// The waterfall label of a scope: `fixture db`, `BeforeEach` (as the
/// runner names hooks in its errors), `setup`.
fn scope_label(kind: &ScopeEvent) -> String {
    match kind {
        ScopeEvent::Fixture { name, .. } => format!("fixture {name}"),
        ScopeEvent::Hook { hook } => format!("{hook:?}"),
        ScopeEvent::TestSetup => "setup".into(),
        ScopeEvent::TestTeardown => "teardown".into(),
    }
}

/// The `[contract]` lines of a suite's drift check.
fn drift_notes(reports: &[DriftReport]) -> Vec<Note> {
    reports
        .iter()
        .map(|d| {
            let (text, bad) = match (d.findings.is_empty(), d.is_breaking()) {
                (true, _) => ("ok", false),
                (false, false) => ("compatible", false),
                (false, true) => ("breaking", true),
            };
            Note {
                label: format!("[contract] {}", d.label()),
                text: text.into(),
                bad,
            }
        })
        .collect()
}

impl SuiteNode {
    /// Where the suite is: running while any test waits or runs, then
    /// failed or passed as its last run ended.
    pub(crate) fn state(&self) -> SuiteState {
        let has = |f: fn(&Status) -> bool| self.tests.iter().any(|t| f(&t.status));
        if has(|s| matches!(s, Status::Waiting | Status::Running)) {
            SuiteState::Running
        } else if self.setup.is_some()
            || self.notes.iter().any(|n| n.bad)
            || has(|s| matches!(s, Status::Failed))
        {
            SuiteState::Failed
        } else if self.ms.is_some()
            && self
                .tests
                .iter()
                .all(|t| matches!(t.status, Status::Passed | Status::Skipped(_)))
        {
            SuiteState::Passed
        } else {
            SuiteState::Idle
        }
    }

    /// An empty, expanded suite.
    fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            tests: vec![],
            expanded: true,
            setup: None,
            notes: vec![],
            ms: None,
        }
    }
}

impl TestNode {
    /// A queued test.
    fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            status: Status::Queued,
            ms: None,
            waiting_at: None,
            began_at: None,
            ended_at: None,
            steps: vec![],
            phases: vec![],
            requests: vec![],
            logs: vec![],
            failure: None,
            teardown_errors: vec![],
        }
    }

    /// Step `id` started inside `parent`.
    fn step_started(&mut self, id: StepId, parent: Option<StepId>, name: &str) {
        let depth = parent
            .and_then(|p| self.steps.iter().find(|s| s.id == p))
            .map_or(0, |p| p.depth + 1);
        self.steps.push(StepNode {
            id,
            depth,
            name: name.into(),
            ms: None,
            at: None,
            error: None,
        });
    }

    /// The test ended at `t` with `report`; `chain` is its failure's.
    fn finish(&mut self, report: &TestReport, chain: &[String], t: f64) {
        self.ms = Some(report.duration_ms);
        self.ended_at = Some(t);
        self.teardown_errors.clone_from(&report.teardown_errors);
        self.status = match &report.outcome {
            Outcome::Skipped { reason } => Status::Skipped(reason.clone()),
            _ if report.passed() => Status::Passed,
            _ => Status::Failed,
        };
        if let Outcome::Failed { message, .. } = &report.outcome {
            self.failure = Some(Failure {
                message: message.clone(),
                chain: chain.to_vec(),
            });
        }

        // A report without step events (a test that never got a sink).
        if self.steps.is_empty() {
            self.steps = report
                .steps
                .iter()
                .enumerate()
                .map(|(i, s)| StepNode {
                    id: s.id.unwrap_or(StepId(i as u64)),
                    depth: 0,
                    name: s.name.clone(),
                    ms: Some(s.duration_ms),
                    at: None,
                    error: s.error.clone(),
                })
                .collect();
        }
    }
}

/// One visible line of the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Row {
    /// The suite at this index.
    Suite(usize),
    /// The test at these suite and test indices.
    Test(usize, usize),
}

impl Tree {
    /// The visible rows: suites with a test whose name contains `filter`
    /// (every suite for an empty one), and the matching tests of expanded
    /// suites.
    pub(crate) fn rows(&self, filter: &str) -> Vec<Row> {
        let mut rows = vec![];
        for (s, suite) in self.suites.iter().enumerate() {
            let tests: Vec<usize> = (0..suite.tests.len())
                .filter(|&t| suite.tests[t].name.contains(filter))
                .collect();
            if !filter.is_empty() && tests.is_empty() {
                continue;
            }

            rows.push(Row::Suite(s));
            if suite.expanded {
                rows.extend(tests.into_iter().map(|t| Row::Test(s, t)));
            }
        }

        rows
    }

    /// Ids of the tests of suite `s` whose name contains `filter`.
    pub(crate) fn suite_ids(&self, s: usize, filter: &str) -> Vec<String> {
        self.suites[s]
            .tests
            .iter()
            .filter(|t| t.name.contains(filter))
            .map(|t| t.id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use apitest::contract::{Finding, Severity};

    use super::*;
    use crate::tui::sample::{self, TESTS, id};

    /// The status of sample test `name` in `tree`.
    fn status(tree: &Tree, name: &str) -> Status {
        let t = tree.suites[0].tests.iter().find(|t| t.name == name);
        t.expect("in the tree").status.clone()
    }

    #[test]
    fn events_build_statuses_steps_requests_and_logs() {
        let t0 = Instant::now();
        let app = sample::app(t0);
        let tree = &app.tree;
        let want = [
            Status::Passed,
            Status::Failed,
            Status::Running,
            Status::Queued,
        ];
        for (name, want) in TESTS.iter().zip(want) {
            assert_eq!(status(tree, name), want, "{name}");
        }

        let create = &tree.suites[0].tests[1];
        let depths: Vec<usize> = create.steps.iter().map(|s| s.depth).collect();
        assert_eq!(depths, [0, 0, 1]);
        assert_eq!(create.requests.len(), 1);
        assert_eq!(create.failure.as_ref().unwrap().chain.len(), 2);
        assert_eq!(create.began_at, Some(300.0));
        assert_eq!(tree.suites[0].tests[2].logs, ["voiding 42"]);
        assert_eq!(tree.failed(), [id(TESTS[1])]);
    }

    #[test]
    fn a_rerun_resets_only_its_tests_and_the_end_marks_the_rest() {
        let t0 = Instant::now();
        let mut app = sample::app(t0);
        app.tree.end();
        assert_eq!(status(&app.tree, TESTS[3]), Status::Unfinished);

        let Some((_, Event::RunStarted { mut suites, .. })) = sample::events().into_iter().next()
        else {
            unreachable!("the sample starts with RunStarted")
        };
        suites[0].tests.retain(|t| t.name == TESTS[1]);
        let rerun = Event::RunStarted {
            version: 1,
            run: apitest::events::RunId("r2".into()),
            fingerprint: String::new(),
            fingerprint_inputs: vec![],
            host: "h".into(),
            suites,
        };
        app.run_started(t0 + Duration::from_secs(5));
        app.on_event(&rerun, t0 + Duration::from_secs(5));
        assert_eq!(status(&app.tree, TESTS[1]), Status::Queued);
        assert!(app.tree.suites[0].tests[1].steps.is_empty());
        assert_eq!(status(&app.tree, TESTS[0]), Status::Passed);
    }

    /// A suite runs while a test does, fails with a failed test, and once
    /// a run of it passed it folds into one line; a failed run unfolds it.
    #[test]
    fn suites_show_their_state_and_fold_once_they_passed() {
        let t0 = Instant::now();
        let mut app = sample::app(t0);
        assert_eq!(app.tree.suites[0].state(), SuiteState::Running);
        app.tree.end();
        assert_eq!(app.tree.suites[0].state(), SuiteState::Failed);
        // A stopped run leaves tests unfinished; that alone is no failure.
        app.tree.suites[0]
            .tests
            .retain(|t| t.status == Status::Unfinished);
        assert_eq!(app.tree.suites[0].state(), SuiteState::Idle);

        let test = |name: &str, outcome: Outcome| TestReport {
            name: name.into(),
            id: id(name),
            outcome,
            duration_ms: 1.0,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![],
        };
        let finished = |tests: Vec<TestReport>| Event::SuiteFinished {
            report: SuiteReport {
                suite: "s".into(),
                tests,
                setup_error: None,
                setup_chain: vec![],
                teardown_errors: vec![],
                drift: vec![],
                notes: vec![],
                duration_ms: 2.0,
                not_run: false,
            },
            setup_chain: vec![],
        };
        let mut tree = Tree::default();
        assert_eq!(tree.suite("s").state(), SuiteState::Idle);
        tree.on_event(&finished(vec![test("a", Outcome::Passed)]), t0);
        let s = &tree.suites[0];
        assert_eq!((s.state(), s.expanded), (SuiteState::Passed, false));

        tree.suites[0].tests.clear();
        tree.on_event(
            &finished(vec![test("a", Outcome::failed(&anyhow::anyhow!("boom")))]),
            t0,
        );
        let s = &tree.suites[0];
        assert_eq!((s.state(), s.expanded), (SuiteState::Failed, true));

        // A passed body with a failed cleanup fails, as `TestReport::passed` says.
        tree.suites[0].tests.clear();
        let cleanup = TestReport {
            teardown_errors: vec!["drop: 503".into()],
            ..test("a", Outcome::Passed)
        };
        tree.on_event(&finished(vec![cleanup]), t0);
        let s = &tree.suites[0];
        assert_eq!((s.state(), s.expanded), (SuiteState::Failed, true));
    }

    #[test]
    fn held_back_tests_come_from_the_suite_report() {
        let mut app = sample::app(Instant::now());
        let held = TestReport {
            name: "approve".into(),
            id: id("approve"),
            outcome: Outcome::Skipped {
                reason: "interactive (non-interactive run)".into(),
            },
            duration_ms: 0.0,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![],
        };
        let report = SuiteReport {
            suite: "billing".into(),
            tests: vec![held],
            setup_error: None,
            setup_chain: vec![],
            teardown_errors: vec!["cleanup: 503".into()],
            drift: vec![],
            notes: vec![],
            duration_ms: 2500.0,
            not_run: false,
        };
        app.on_event(
            &Event::SuiteFinished {
                report,
                setup_chain: vec![],
            },
            Instant::now(),
        );
        let suite = &app.tree.suites[0];
        assert!(matches!(suite.tests[4].status, Status::Skipped(_)));
        assert_eq!(suite.notes[0].label, "[teardown]");
        assert_eq!(suite.ms, Some(2500.0));
    }

    /// Findings grade a contract note: compatible without a breaking one,
    /// breaking with one.
    #[test]
    fn drift_findings_grade_the_contract_note() {
        let finding = |severity| Finding {
            severity,
            operation: "op".into(),
            location: "-".into(),
            message: "changed".into(),
        };
        let drift = |f| DriftReport {
            contract: "billing".into(),
            target: "qa".into(),
            pinned_version: "1".into(),
            live_version: "2".into(),
            source: "spec.yaml".into(),
            scope: "all".into(),
            findings: vec![finding(f)],
        };
        let mut tree = Tree::default();
        let reports = vec![drift(Severity::Warning), drift(Severity::Breaking)];
        tree.on_event(
            &Event::DriftChecked {
                suite: "billing".into(),
                reports,
            },
            Instant::now(),
        );
        let notes: Vec<(&str, bool)> = tree.suites[0]
            .notes
            .iter()
            .map(|n| (n.text.as_str(), n.bad))
            .collect();
        assert_eq!(notes, [("compatible", false), ("breaking", true)]);
    }

    /// `TestWaiting` marks a test waiting; events for steps, suites or
    /// tests the tree doesn't know change nothing.
    #[test]
    fn waits_and_stray_events() {
        let t0 = Instant::now();
        let mut app = sample::app(t0);
        let at = t0 + Duration::from_secs(3);
        let refund = id(TESTS[3]);
        app.on_event(
            &Event::TestWaiting {
                id: refund.clone(),
                on: vec!["db".into()],
            },
            at,
        );
        assert_eq!(status(&app.tree, TESTS[3]), Status::Waiting);

        let stray = [
            Event::StepFinished {
                test: id(TESTS[2]),
                step: StepId(99),
                ms: 1.0,
                at_ms: None,
                error: None,
            },
            Event::Log {
                scope: "nowhere/void_invoice".into(),
                line: "lost".into(),
            },
            Event::Log {
                scope: "billing/nobody".into(),
                line: "lost".into(),
            },
        ];
        for e in &stray {
            app.on_event(e, at);
        }

        let logs: Vec<&String> = app.tree.suites[0]
            .tests
            .iter()
            .flat_map(|t| &t.logs)
            .collect();
        assert_eq!(logs, ["voiding 42"]);
    }

    /// A test without step events gets its steps from its report.
    #[test]
    fn a_report_fills_in_missing_steps() {
        let t0 = Instant::now();
        let mut app = sample::app(t0);
        let report = TestReport {
            name: TESTS[3].into(),
            id: id(TESTS[3]),
            outcome: Outcome::Passed,
            duration_ms: 5.0,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![apitest::report::StepReport {
                name: "from the report".into(),
                duration_ms: 4.0,
                error: None,
                id: None,
                parent: None,
                verdict: None,
            }],
        };
        app.on_event(
            &Event::TestFinished {
                report,
                chain: vec![],
            },
            t0 + Duration::from_secs(3),
        );
        let steps = &app.tree.suites[0].tests[3].steps;
        assert_eq!(steps.len(), 1);
        assert_eq!(
            (steps[0].id, steps[0].name.as_str()),
            (StepId(0), "from the report")
        );
    }

    #[test]
    fn a_drift_check_adds_to_the_suite_notes() {
        let mut app = sample::app(Instant::now());
        let teardown = SuiteReport {
            suite: "billing".into(),
            tests: vec![],
            setup_error: None,
            setup_chain: vec![],
            teardown_errors: vec!["cleanup: 503".into()],
            drift: vec![],
            notes: vec![],
            duration_ms: 1.0,
            not_run: false,
        };
        app.on_event(
            &Event::SuiteFinished {
                report: teardown,
                setup_chain: vec![],
            },
            Instant::now(),
        );
        let drift = DriftReport {
            contract: "billing".into(),
            target: "qa".into(),
            pinned_version: "1".into(),
            live_version: "1".into(),
            source: "spec.yaml".into(),
            scope: "all".into(),
            findings: vec![],
        };
        app.on_event(
            &Event::DriftChecked {
                suite: "billing".into(),
                reports: vec![drift],
            },
            Instant::now(),
        );
        let labels: Vec<&str> = app.tree.suites[0]
            .notes
            .iter()
            .map(|n| n.label.as_str())
            .collect();
        assert_eq!(labels.len(), 2, "{labels:?}");
        assert_eq!(labels[0], "[teardown]");
        assert!(labels[1].starts_with("[contract]"), "{labels:?}");
    }
}
