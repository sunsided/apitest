//! The streams of a `--cargo` run's test processes, merged into the one
//! stream of one run, as the UI follows an in-process run.
//!
//! Each process sends `RunStarted` … `RunFinished` on its own connection.
//! The merge passes most events on as they come, sends one `RunStarted`
//! (later processes only add their new tests), the first `SuiteStarted` of
//! a suite, drift reports once, and keeps each suite's reports until the
//! end, when it sends them combined, then the summed `Dropped` and one
//! `RunFinished`.

use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use apitest::Outcome;
use apitest::events::{Event, RunId, RunOutcome, SuitePlan, TestPlan};
use apitest::report::{SuiteReport, TestReport};
use apitest::suite::Concurrency;

use crate::tui::history::{Dropped, FingerprintEntry};

/// The suite of the tests that show a failed build or cargo run.
pub(crate) const BUILD_SUITE: &str = "[cargo]";

/// One test process's connection.
#[derive(Debug, Default)]
struct Conn {
    /// Its fingerprint and host, from its `RunStarted`.
    fingerprint: Option<(String, String)>,
    /// The tests it planned, by suite.
    planned: Vec<(String, TestPlan)>,
    /// The tests it started.
    started: HashSet<String>,
    /// The tests it finished.
    finished: HashSet<String>,
    /// Its `RunFinished` outcome, or what its end without one counts as.
    outcome: Option<RunOutcome>,
    /// Whether it ended without `RunFinished`.
    cut: bool,
    /// Its last `Dropped`.
    dropped: Dropped,
}

impl Conn {
    /// The ids of the tests it planned in `suite`, or in every suite.
    fn ids(&self, suite: Option<&str>) -> String {
        let ids: Vec<&str> = self
            .planned
            .iter()
            .filter(|(s, _)| suite.is_none_or(|n| n == s))
            .map(|(_, t)| t.id.as_str())
            .collect();
        if ids.is_empty() {
            "none".into()
        } else {
            ids.join(", ")
        }
    }
}

/// One suite, combined over the processes that ran it.
#[derive(Debug)]
struct SuiteAcc {
    /// The combined report.
    report: SuiteReport,
    /// The first setup chain any process sent.
    setup_chain: Vec<String>,
    /// When its first `SuiteStarted` arrived.
    first_start: Option<Instant>,
    /// When its last `SuiteFinished` arrived.
    last_finish: Option<Instant>,
}

/// What a merged run records besides its events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// Whether any test process connected; without one, nothing ran and
    /// nothing is recorded.
    pub(crate) connected: bool,
    /// The fingerprint every process agreed on; `None` if they differ.
    pub(crate) fingerprint: Option<String>,
    /// Each fingerprint with its inputs and the tests started under it,
    /// when they differ.
    pub(crate) fingerprints: BTreeMap<String, FingerprintEntry>,
    /// The host every process agreed on; `None` if they differ.
    pub(crate) host: Option<String>,
    /// Each host with the tests started on it, when they differ.
    pub(crate) hosts: BTreeMap<String, Vec<String>>,
    /// Whether the `Dropped` sums are exact: every stream ended with
    /// `RunFinished`.
    pub(crate) dropped_exact: bool,
}

/// How cargo ended, for [`Merge::finish`].
#[derive(Debug, Default)]
pub(crate) struct Exit {
    /// Whether the person cancelled the run.
    pub(crate) cancelled: bool,
    /// Whether cargo exited unsuccessfully, if not cancelled.
    pub(crate) failed: bool,
    /// What cargo printed, last lines last, for a failed cargo.
    pub(crate) output: Vec<String>,
}

/// The merge of a `--cargo` run's streams.
#[derive(Debug, Default)]
pub(crate) struct Merge {
    /// The connections, by the number the listener gave them.
    conns: BTreeMap<usize, Conn>,
    /// The first `RunStarted`, without its plans: its run id,
    /// fingerprint, inputs and host.
    first: Option<Event>,
    /// Every planned test id.
    planned: HashSet<String>,
    /// Suites whose `SuiteStarted` was passed on.
    suites_started: HashSet<String>,
    /// Drift reports passed on: suite, contract, target.
    drift: HashSet<(String, String, String)>,
    /// The combined suites, in the order they appeared.
    suites: Vec<SuiteAcc>,
    /// Whether a `Truncated` was passed on.
    truncated: bool,
    /// The inputs of each fingerprint and the tests started under it.
    fingerprints: BTreeMap<String, FingerprintEntry>,
    /// The tests started on each host.
    hosts: BTreeMap<String, Vec<String>>,
    /// What cargo's build flags resolve to, added to every process's
    /// fingerprint: the processes don't know how they were built.
    pub(crate) build: Vec<(String, String)>,
    /// Whether the run is under nextest, which runs each test in a process
    /// of its own, so a test id may come from several processes.
    pub(crate) nextest: bool,
}

impl Merge {
    /// Folds in `event` from connection `conn`, received `at`; returns the
    /// events to pass on.
    #[expect(clippy::too_many_lines, reason = "one short arm per kind of event")]
    pub(crate) fn on_event(&mut self, conn: usize, event: Event, at: Instant) -> Vec<Event> {
        let c = self.conns.entry(conn).or_default();
        match event {
            e @ Event::RunStarted { .. } => self.run_started(conn, e),
            Event::SuiteStarted { suite } => {
                self.suite(&suite).first_start.get_or_insert(at);
                let first = self.suites_started.insert(suite.clone());
                first
                    .then_some(Event::SuiteStarted { suite })
                    .into_iter()
                    .collect()
            }
            Event::DriftChecked { suite, mut reports } => {
                reports.retain(|r| {
                    let key = (suite.clone(), r.contract.clone(), r.target.clone());
                    self.drift.insert(key)
                });
                let new = !reports.is_empty();
                new.then_some(Event::DriftChecked { suite, reports })
                    .into_iter()
                    .collect()
            }
            Event::TestStarted { id } => {
                c.started.insert(id.clone());
                if let Some((fp, host)) = &c.fingerprint {
                    if let Some(e) = self.fingerprints.get_mut(fp) {
                        e.tests.push(id.clone());
                    }
                    self.hosts.entry(host.clone()).or_default().push(id.clone());
                }
                vec![Event::TestStarted { id }]
            }
            Event::TestFinished { report, chain } => {
                c.finished.insert(report.id.clone());
                vec![Event::TestFinished { report, chain }]
            }
            Event::SuiteFinished {
                report,
                setup_chain,
            } => {
                let tag = c.ids(Some(&report.suite));
                self.combine(report, &setup_chain, &tag, at);
                vec![]
            }
            Event::Dropped {
                requests,
                logs,
                lifecycle,
            } => {
                c.dropped = Dropped {
                    requests,
                    logs,
                    lifecycle,
                };
                vec![self.dropped()]
            }
            Event::Truncated { lifecycle_bytes } => {
                let first = !std::mem::replace(&mut self.truncated, true);
                first
                    .then_some(Event::Truncated { lifecycle_bytes })
                    .into_iter()
                    .collect()
            }
            Event::RunFinished { outcome, .. } => {
                c.outcome = Some(outcome);
                vec![]
            }
            Event::Unknown => vec![],
            other => vec![other],
        }
    }

    /// The `RunStarted` `event` of connection `conn`: passed on with the
    /// tests no process planned before, under the first process's
    /// identity, so the UI's run doesn't change under it; [`Facts`] has
    /// every fingerprint and host.
    fn run_started(&mut self, conn: usize, mut event: Event) -> Vec<Event> {
        let Event::RunStarted {
            fingerprint,
            fingerprint_inputs,
            host,
            suites,
            ..
        } = &mut event
        else {
            return vec![];
        };
        if !self.build.is_empty() {
            *fingerprint = with_build(fingerprint, &self.build);
            fingerprint_inputs.extend(self.build.iter().cloned());
        }
        let c = self.conns.entry(conn).or_default();
        c.fingerprint = Some((fingerprint.clone(), host.clone()));
        c.planned = suites
            .iter()
            .flat_map(|s| s.tests.iter().map(|t| (s.suite.clone(), t.clone())))
            .collect();
        self.fingerprints
            .entry(fingerprint.clone())
            .or_insert_with(|| FingerprintEntry {
                inputs: fingerprint_inputs.clone(),
                tests: vec![],
            });
        self.hosts.entry(host.clone()).or_default();
        for s in suites.iter_mut() {
            s.tests.retain(|t| self.planned.insert(t.id.clone()));
        }

        let new = std::mem::take(suites);
        let mut first = self.first.get_or_insert(event).clone();
        if let Event::RunStarted { suites, .. } = &mut first {
            *suites = new;
        }
        vec![first]
    }

    /// Connection `conn` closed. Without `RunFinished`, its process crashed
    /// or, if the run was `cancelled`, was cancelled: its unfinished tests
    /// end so, and the events that show it are returned.
    /// A connection that sent no event, such as one turned away for a
    /// wrong token, is not a process of the run and changes nothing.
    pub(crate) fn closed(&mut self, conn: usize, cancelled: bool) -> Vec<Event> {
        let Some(c) = self.conns.get_mut(&conn) else {
            return vec![];
        };
        if c.outcome.is_some() {
            return vec![];
        }

        c.cut = true;
        let message = format!(
            "test process exited without RunFinished (tests: {})",
            c.ids(None)
        );
        c.outcome = Some(if cancelled {
            RunOutcome::Cancelled
        } else {
            RunOutcome::Crashed {
                message: message.clone(),
            }
        });
        let unfinished: Vec<(String, TestPlan, bool)> = c
            .planned
            .iter()
            .filter(|(_, t)| !c.finished.contains(&t.id))
            .map(|(s, t)| (s.clone(), t.clone(), c.started.contains(&t.id)))
            .collect();

        let mut events = vec![];
        for (suite, t, started) in unfinished {
            let outcome = match (cancelled, started) {
                (true, _) => Outcome::Skipped {
                    reason: "cancelled".into(),
                },
                (false, true) => Outcome::Failed {
                    message: message.clone(),
                    chain: vec![],
                },
                (false, false) => Outcome::Skipped {
                    reason: message.clone(),
                },
            };
            let report = TestReport {
                name: t.name,
                id: t.id,
                outcome,
                duration_ms: 0.0,
                paused_ms: 0.0,
                teardown_errors: vec![],
                steps: vec![],
            };
            let r = &mut self.suite(&suite).report;
            r.not_run = false;
            put_test(r, report.clone());
            events.push(Event::TestFinished {
                report,
                chain: vec![],
            });
        }

        events
    }

    /// The run ended as `exit` says, after every connection closed: the
    /// combined suite reports, the summed `Dropped` and `RunFinished` of
    /// `ms`, and what the run's file records besides. Without any
    /// connection, a failed cargo shows its output as a failed test; with
    /// one, so does a failed cargo that no failed test explains. Under
    /// `cargo test`, test ids that two processes planned fail the test
    /// `[cargo]::duplicate_ids`.
    pub(crate) fn finish(mut self, exit: Exit, ms: f64) -> (Vec<Event>, Facts) {
        let facts = self.facts();
        if !facts.connected {
            let events = if exit.failed && !exit.cancelled {
                build_failed(exit.output, ms)
            } else {
                vec![]
            };
            return (events, facts);
        }

        let mut outcome = self.outcome(&exit);
        let mut events = vec![];
        let red = |t: &TestReport| !t.passed() && !matches!(t.outcome, Outcome::Skipped { .. });
        // A failed setup or teardown already shows why, though its tests are only skipped.
        let shown = |r: &SuiteReport| {
            r.setup_error.is_some() || !r.teardown_errors.is_empty() || r.tests.iter().any(red)
        };
        if outcome == RunOutcome::Failed
            && exit.failed
            && !self.suites.iter().any(|s| shown(&s.report))
        {
            // A test binary whose harness setup failed never connects.
            let message = "cargo failed, but no apitest test did: a test binary whose setup failed, \
                           or a test target that doesn't report to apitest, failed (see cargo's output)";
            events = self.fail("exit", message, exit.output);
        }
        if let Some(message) = self.duplicates() {
            events.extend(self.fail("duplicate_ids", &message, vec![]));
            if outcome == RunOutcome::Passed {
                outcome = RunOutcome::Failed;
            }
        }
        events.extend(self.suites.drain(..).map(|mut s| {
            if let (Some(a), Some(b)) = (s.first_start, s.last_finish) {
                s.report.duration_ms = b.saturating_duration_since(a).as_secs_f64() * 1000.0;
            }
            Event::SuiteFinished {
                report: s.report,
                setup_chain: s.setup_chain,
            }
        }));
        events.push(self.dropped());
        let run = match self.first.take() {
            Some(Event::RunStarted { run, .. }) => run,
            _ => RunId(String::new()),
        };
        events.push(Event::RunFinished { run, outcome, ms });
        (events, facts)
    }

    /// Adds the failed test `name` of [`BUILD_SUITE`] with `message` and
    /// `logs` to the run, under the first process's identity; returns its
    /// events, from its plan to its `TestFinished`.
    fn fail(&mut self, name: &str, message: &str, logs: Vec<String>) -> Vec<Event> {
        let Some(started) = self.first.clone() else {
            return vec![];
        };
        let (events, report) = cargo_test(started, name, message, logs, 0.0);
        let r = &mut self.suite(BUILD_SUITE).report;
        r.not_run = false;
        put_test(r, report);
        events
    }

    /// Under `cargo test`, one line per test id that more than one
    /// process planned, naming each by its tests in that id's suite; `None`
    /// if there is none
    /// or under nextest. Each binary runs once per cargo invocation, and a
    /// rerun's invocations select distinct ids, so such an id is defined
    /// in two binaries, and the merge keeps only one of its results.
    /// (`Selection::Matching`, whose filters could overlap, can't reach a
    /// `--cargo` run: `--only` conflicts with `--cargo`.)
    fn duplicates(&self) -> Option<String> {
        if self.nextest {
            return None;
        }
        let mut by_id: BTreeMap<(&str, &str), Vec<&Conn>> = BTreeMap::new();
        for c in self.conns.values() {
            for (suite, t) in &c.planned {
                let cs = by_id.entry((&t.id, suite)).or_default();
                // A process that planned an id twice is still one binary.
                if !cs.last().is_some_and(|l| std::ptr::eq(*l, c)) {
                    cs.push(c);
                }
            }
        }
        let lines: Vec<String> = by_id
            .into_iter()
            .filter(|(_, cs)| cs.len() > 1)
            .map(|((id, suite), cs)| {
                let procs: Vec<String> = cs
                    .iter()
                    .map(|c| format!("({suite}: {})", c.ids(Some(suite))))
                    .collect();
                format!(
                    "test id {id} is defined in {} test binaries, whose processes planned {}; only one result is kept, so rename one",
                    cs.len(),
                    procs.join(" and ")
                )
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// The run's outcome: crashed if a process crashed, one line each;
    /// else cancelled if the person or a process cancelled it; else failed
    /// if a process or cargo failed; else passed.
    fn outcome(&self, exit: &Exit) -> RunOutcome {
        let crashes: Vec<String> = self
            .conns
            .values()
            .filter_map(|c| match &c.outcome {
                Some(RunOutcome::Crashed { message }) if c.cut => Some(message.clone()),
                Some(RunOutcome::Crashed { message }) => {
                    Some(format!("{message} (tests: {})", c.ids(None)))
                }
                _ => None,
            })
            .collect();
        let any = |o: &RunOutcome| self.conns.values().any(|c| c.outcome.as_ref() == Some(o));
        if !crashes.is_empty() {
            RunOutcome::Crashed {
                message: crashes.join("\n"),
            }
        } else if exit.cancelled || any(&RunOutcome::Cancelled) {
            RunOutcome::Cancelled
        } else if exit.failed || any(&RunOutcome::Failed) {
            RunOutcome::Failed
        } else {
            RunOutcome::Passed
        }
    }

    /// The per-field sums of each stream's last `Dropped`.
    fn dropped(&self) -> Event {
        let mut sum = Dropped::default();
        for d in self.conns.values().map(|c| c.dropped) {
            sum.requests += d.requests;
            sum.logs += d.logs;
            sum.lifecycle += d.lifecycle;
        }
        Event::Dropped {
            requests: sum.requests,
            logs: sum.logs,
            lifecycle: sum.lifecycle,
        }
    }

    /// What the run's file records besides its events.
    fn facts(&self) -> Facts {
        let one = |n: usize| n <= 1;
        let fingerprint_same = one(self.fingerprints.len());
        let host_same = one(self.hosts.len());
        Facts {
            connected: !self.conns.is_empty(),
            fingerprint: self
                .fingerprints
                .keys()
                .next()
                .filter(|_| fingerprint_same)
                .cloned(),
            fingerprints: if fingerprint_same {
                BTreeMap::new()
            } else {
                self.fingerprints.clone()
            },
            host: self.hosts.keys().next().filter(|_| host_same).cloned(),
            hosts: if host_same {
                BTreeMap::new()
            } else {
                self.hosts.clone()
            },
            dropped_exact: !self.conns.values().any(|c| c.cut),
        }
    }

    /// The combined suite `name`, added if it is new.
    fn suite(&mut self, name: &str) -> &mut SuiteAcc {
        let i = self
            .suites
            .iter()
            .position(|s| s.report.suite == name)
            .unwrap_or_else(|| {
                self.suites.push(SuiteAcc {
                    report: SuiteReport {
                        suite: name.to_string(),
                        tests: vec![],
                        setup_error: None,
                        setup_chain: vec![],
                        teardown_errors: vec![],
                        drift: vec![],
                        notes: vec![],
                        duration_ms: 0.0,
                        not_run: true,
                    },
                    setup_chain: vec![],
                    first_start: None,
                    last_finish: None,
                });
                self.suites.len() - 1
            });
        &mut self.suites[i]
    }

    /// Combines one process's `report` of a suite, received `at`, into the
    /// suite's: tests by id, setup and teardown errors one line each,
    /// tagged with the process's tests `tag`, drift once per contract and
    /// target.
    fn combine(&mut self, report: SuiteReport, setup_chain: &[String], tag: &str, at: Instant) {
        let acc = self.suite(&report.suite);
        acc.last_finish = Some(at);
        if acc.setup_chain.is_empty() {
            acc.setup_chain = setup_chain.to_vec();
        }

        let r = &mut acc.report;
        r.not_run &= report.not_run;
        r.duration_ms = r.duration_ms.max(report.duration_ms);
        if let Some(e) = report.setup_error {
            let line = format!("{e} (tests: {tag})");
            r.setup_error = Some(match r.setup_error.take() {
                Some(before) => format!("{before}\n{line}"),
                None => line,
            });
        }

        r.teardown_errors.extend(
            report
                .teardown_errors
                .into_iter()
                .map(|e| format!("{e} (tests: {tag})")),
        );
        for d in report.drift {
            if !r
                .drift
                .iter()
                .any(|o| o.contract == d.contract && o.target == d.target)
            {
                r.drift.push(d);
            }
        }

        for n in report.notes {
            if !r.notes.contains(&n) {
                r.notes.push(n);
            }
        }

        for t in report.tests {
            put_test(r, t);
        }
    }
}

/// Adds test `t` to `report`, or replaces the one of its id that didn't
/// run there (a process lists the tests of its suite it skipped).
fn put_test(report: &mut SuiteReport, t: TestReport) {
    match report.tests.iter_mut().find(|o| o.id == t.id) {
        Some(o) if matches!(o.outcome, Outcome::Skipped { .. }) => *o = t,
        Some(_) => {}
        None => report.tests.push(t),
    }
}

/// The events of a run whose build failed before any test process
/// connected: one failed test in [`BUILD_SUITE`] whose logs are cargo's
/// `output`.
fn build_failed(output: Vec<String>, ms: f64) -> Vec<Event> {
    let message = "the run failed before any test process connected; cargo's output and the error are in Logs";
    let started = Event::RunStarted {
        version: apitest::events::VERSION,
        run: RunId(String::new()),
        fingerprint: String::new(),
        fingerprint_inputs: vec![],
        host: String::new(),
        suites: vec![],
    };
    let (mut events, _) = cargo_test(started, "build", message, output, ms);
    events.push(Event::RunFinished {
        run: RunId(String::new()),
        outcome: RunOutcome::Failed,
        ms,
    });
    events
}

/// The events of the failed test `name` of [`BUILD_SUITE`] that took
/// `ms` and failed with `message`: `started` planning it alone, then its
/// start, `logs` as its Logs, and its end; and its report.
fn cargo_test(
    mut started: Event,
    name: &str,
    message: &str,
    logs: Vec<String>,
    ms: f64,
) -> (Vec<Event>, TestReport) {
    let id = format!("{BUILD_SUITE}::{name}");
    let report = TestReport {
        name: name.into(),
        id: id.clone(),
        outcome: Outcome::Failed {
            message: message.into(),
            chain: vec![],
        },
        duration_ms: ms,
        paused_ms: 0.0,
        teardown_errors: vec![],
        steps: vec![],
    };
    if let Event::RunStarted { suites, .. } = &mut started {
        *suites = vec![SuitePlan {
            suite: BUILD_SUITE.into(),
            tests: vec![TestPlan {
                id: id.clone(),
                name: name.into(),
                concurrency: Concurrency::default(),
                resources: vec![],
            }],
        }];
    }
    let scope = format!("{BUILD_SUITE}/{name}");
    let mut events = vec![started, Event::TestStarted { id }];
    events.extend(logs.into_iter().map(|line| Event::Log {
        scope: scope.clone(),
        line,
    }));
    events.push(Event::TestFinished {
        report: report.clone(),
        chain: vec![],
    });
    (events, report)
}

/// `fingerprint` with `build` folded in: SHA-256 over both, as hex.
///
/// # Cryptography note
///
/// A fingerprint, not a protection: it only tells runs with the same
/// measuring conditions apart, and the build flags hold no secret.
fn with_build(fingerprint: &str, build: &[(String, String)]) -> String {
    use std::fmt::Write as _;

    let mut text = format!("{fingerprint}\n");
    for (k, v) in build {
        // Writing into a `String` cannot fail.
        let _ = writeln!(text, "{k}\0{v}");
    }
    sha256_hex(&text)
}

/// SHA-256 over `text`, as hex.
///
/// # Cryptography note
///
/// For fingerprints only: it tells equal inputs apart from different
/// ones, and protects nothing.
pub(super) fn sha256_hex(text: &str) -> String {
    use std::fmt::Write as _;

    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, text.as_bytes());
    digest.as_ref().iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// The ids of the tests `events` finished, in order, for the tests.
#[cfg(test)]
fn finished_ids(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::TestFinished { report, .. } => Some(report.id.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `RunStarted` of a process with fingerprint `fp` on `host` that
    /// planned tests `ids` of suite `s`.
    fn started(fp: &str, host: &str, ids: &[&str]) -> Event {
        Event::RunStarted {
            version: apitest::events::VERSION,
            run: RunId(format!("run-{fp}")),
            fingerprint: fp.into(),
            fingerprint_inputs: vec![("base_url".into(), fp.into())],
            host: host.into(),
            suites: vec![SuitePlan {
                suite: "s".into(),
                tests: ids
                    .iter()
                    .map(|id| TestPlan {
                        id: (*id).into(),
                        name: id.trim_start_matches("s::").into(),
                        concurrency: Concurrency::default(),
                        resources: vec![],
                    })
                    .collect(),
            }],
        }
    }

    /// `TestFinished` of `id` with `outcome`.
    fn finished(id: &str, outcome: Outcome) -> Event {
        Event::TestFinished {
            report: TestReport {
                name: id.trim_start_matches("s::").into(),
                id: id.into(),
                outcome,
                duration_ms: 1.0,
                paused_ms: 0.0,
                teardown_errors: vec![],
                steps: vec![],
            },
            chain: vec![],
        }
    }

    /// `SuiteFinished` of suite `s` with the tests of `events`.
    fn suite_finished(events: &[Event], setup_error: Option<&str>) -> Event {
        let tests = events
            .iter()
            .filter_map(|e| match e {
                Event::TestFinished { report, .. } => Some(report.clone()),
                _ => None,
            })
            .collect();
        Event::SuiteFinished {
            report: SuiteReport {
                suite: "s".into(),
                tests,
                setup_error: setup_error.map(Into::into),
                setup_chain: vec![],
                teardown_errors: vec![],
                drift: vec![],
                notes: vec![],
                duration_ms: 1.0,
                not_run: false,
            },
            setup_chain: vec![],
        }
    }

    /// The whole stream of one process that ran `id` to `outcome`.
    fn process(fp: &str, host: &str, id: &str, outcome: Outcome, run: RunOutcome) -> Vec<Event> {
        let f = finished(id, outcome);
        let sf = suite_finished(std::slice::from_ref(&f), None);
        vec![
            started(fp, host, &[id]),
            Event::SuiteStarted { suite: "s".into() },
            Event::TestStarted { id: id.into() },
            f,
            sf,
            Event::RunFinished {
                run: RunId(String::new()),
                outcome: run,
                ms: 1.0,
            },
        ]
    }

    /// Feeds `events` to `m` as connection `conn`; returns what it passed on.
    fn feed(m: &mut Merge, conn: usize, events: Vec<Event>) -> Vec<Event> {
        let at = Instant::now();
        events
            .into_iter()
            .flat_map(|e| m.on_event(conn, e, at))
            .collect()
    }

    /// The outcome of `RunFinished` among `events`.
    fn outcome(events: &[Event]) -> RunOutcome {
        events
            .iter()
            .find_map(|e| match e {
                Event::RunFinished { outcome, .. } => Some(outcome.clone()),
                _ => None,
            })
            .expect("no RunFinished")
    }

    /// The single merged report of suite `s` among `events`.
    fn report(events: &[Event]) -> &SuiteReport {
        let reports: Vec<&SuiteReport> = events
            .iter()
            .filter_map(|e| match e {
                Event::SuiteFinished { report, .. } if report.suite == "s" => Some(report),
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), 1, "{events:?}");
        reports[0]
    }

    /// Two passing processes make one passing run with one `RunStarted`,
    /// one `SuiteStarted`, one combined suite and one `RunFinished`.
    #[test]
    fn two_processes_make_one_run() {
        let mut m = Merge::default();
        let mut out = feed(
            &mut m,
            0,
            process("f", "h", "s::a", Outcome::Passed, RunOutcome::Passed),
        );
        out.extend(feed(
            &mut m,
            1,
            process("f", "h", "s::b", Outcome::Passed, RunOutcome::Passed),
        ));
        let (end, facts) = m.finish(Exit::default(), 5.0);
        out.extend(end);

        let count = |f: fn(&Event) -> bool| out.iter().filter(|e| f(e)).count();
        assert_eq!(count(|e| matches!(e, Event::RunStarted { .. })), 2);
        assert_eq!(count(|e| matches!(e, Event::SuiteStarted { .. })), 1);
        assert_eq!(count(|e| matches!(e, Event::RunFinished { .. })), 1);
        // The second `RunStarted` adds only its test, under the first identity.
        let Event::RunStarted { suites, run, .. } = out
            .iter()
            .filter(|e| matches!(e, Event::RunStarted { .. }))
            .nth(1)
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(run.0, "run-f");
        assert_eq!(suites[0].tests.len(), 1);
        let ids: Vec<&str> = report(&out).tests.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["s::a", "s::b"]);
        assert_eq!(outcome(&out), RunOutcome::Passed);
        assert_eq!(facts.fingerprint.as_deref(), Some("f"));
        assert_eq!(facts.host.as_deref(), Some("h"));
        assert!(facts.fingerprints.is_empty() && facts.hosts.is_empty());
        assert!(facts.dropped_exact && facts.connected);
    }

    /// A connection that closes without `RunFinished` crashed: its started
    /// test fails, its unstarted one is skipped, both with the message
    /// naming its tests, the run is crashed and the drops inexact.
    #[test]
    fn a_stream_without_run_finished_crashed() {
        let mut m = Merge::default();
        let mut out = feed(
            &mut m,
            0,
            process("f", "h", "s::a", Outcome::Passed, RunOutcome::Passed),
        );
        out.extend(feed(
            &mut m,
            1,
            vec![
                started("f", "h", &["s::b", "s::c"]),
                Event::TestStarted { id: "s::b".into() },
            ],
        ));
        out.extend(m.closed(1, false));
        let (end, facts) = m.finish(Exit::default(), 5.0);
        out.extend(end);

        let message = "test process exited without RunFinished (tests: s::b, s::c)";
        assert_eq!(
            outcome(&out),
            RunOutcome::Crashed {
                message: message.into()
            }
        );
        let r = report(&out);
        assert!(!r.not_run);
        assert!(matches!(&r.tests[1].outcome, Outcome::Failed { message: m, .. } if m == message));
        assert!(matches!(&r.tests[2].outcome, Outcome::Skipped { reason } if reason == message));
        assert_eq!(finished_ids(&out), ["s::a", "s::b", "s::c"]);
        assert!(!facts.dropped_exact);
    }

    /// A connection that sent nothing, such as one turned away for a wrong
    /// token, is no process of the run: it neither crashes nor connects it.
    #[test]
    fn a_connection_without_events_changes_nothing() {
        let mut m = Merge::default();
        assert!(m.closed(7, false).is_empty());
        let (out, facts) = m.finish(Exit::default(), 1.0);
        assert!(out.is_empty() && !facts.connected);

        let mut m = Merge::default();
        feed(
            &mut m,
            0,
            process("f", "h", "s::a", Outcome::Passed, RunOutcome::Passed),
        );
        m.closed(0, false);
        m.closed(1, false);
        let (out, _) = m.finish(Exit::default(), 1.0);
        assert_eq!(outcome(&out), RunOutcome::Passed);
    }

    /// A rerun of two ids runs cargo twice, one process each: the UI's run
    /// plans and finishes both. The test of an earlier failed build is
    /// gone once the rerun starts.
    #[test]
    fn a_two_id_rerun_counts_both_tests() {
        let mut app = crate::tui::app::App::new(
            apitest::runner::Selection::All,
            std::collections::HashMap::new(),
        );
        let t = Instant::now();
        app.run_started(t);
        let failed = Exit {
            failed: true,
            output: vec!["error[E0425]".into()],
            ..Exit::default()
        };
        for e in Merge::default().finish(failed, 1.0).0 {
            app.on_event(&e, t);
        }
        let build =
            |app: &crate::tui::app::App| app.tree.suites.iter().any(|s| s.name == BUILD_SUITE);
        assert!(build(&app));

        app.run_started(t);
        assert!(!build(&app));
        let mut m = Merge::default();
        for (conn, id) in [(0, "s::a"), (1, "s::b")] {
            let run = process("f", "h", id, Outcome::Passed, RunOutcome::Passed);
            for e in feed(&mut m, conn, run) {
                app.on_event(&e, t);
            }
            assert_eq!(app.run.planned, conn + 1);
        }
        for e in m.finish(Exit::default(), 1.0).0 {
            app.on_event(&e, t);
        }
        assert_eq!((app.run.planned, app.run.finished), (2, 2));
        assert_eq!(app.run.ended.map(|(_, o)| o), Some(RunOutcome::Passed));
    }

    /// Two crashes give one line each; a crash outranks a failure.
    #[test]
    fn several_crashes_give_a_line_each() {
        let mut m = Merge::default();
        feed(
            &mut m,
            0,
            process("f", "h", "s::a", Outcome::Passed, RunOutcome::Failed),
        );
        let panicked = RunOutcome::Crashed {
            message: "runner panicked".into(),
        };
        feed(
            &mut m,
            1,
            process("f", "h", "s::b", Outcome::Passed, panicked),
        );
        feed(&mut m, 2, vec![started("f", "h", &["s::c"])]);
        m.closed(2, false);
        let (out, _) = m.finish(Exit::default(), 5.0);
        let RunOutcome::Crashed { message } = outcome(&out) else {
            panic!("not crashed")
        };
        assert_eq!(
            message,
            "runner panicked (tests: s::b)\ntest process exited without RunFinished (tests: s::c)"
        );
    }

    /// When the person cancelled the run, a stream without `RunFinished`
    /// counts as cancelled and its unfinished tests as skipped.
    #[test]
    fn a_cut_stream_of_a_cancelled_run_is_cancelled() {
        let mut m = Merge::default();
        feed(
            &mut m,
            0,
            vec![
                started("f", "h", &["s::a"]),
                Event::TestStarted { id: "s::a".into() },
            ],
        );
        let out = m.closed(0, true);
        assert!(matches!(&out[0], Event::TestFinished { report, .. }
                if matches!(&report.outcome, Outcome::Skipped { reason } if reason == "cancelled")));
        let exit = Exit {
            cancelled: true,
            ..Exit::default()
        };
        let (out, _) = m.finish(exit, 5.0);
        assert_eq!(outcome(&out), RunOutcome::Cancelled);
    }

    /// Processes with different fingerprints or hosts leave both `None`
    /// and map each to the tests started under it.
    #[test]
    fn a_fingerprint_mismatch_is_recorded_per_test() {
        let mut m = Merge::default();
        feed(
            &mut m,
            0,
            process("f1", "h1", "s::a", Outcome::Passed, RunOutcome::Passed),
        );
        feed(
            &mut m,
            1,
            process("f2", "h1", "s::b", Outcome::Passed, RunOutcome::Passed),
        );
        feed(
            &mut m,
            2,
            process("f2", "h2", "s::c", Outcome::Passed, RunOutcome::Passed),
        );
        let (_, facts) = m.finish(Exit::default(), 5.0);
        assert_eq!(facts.fingerprint, None);
        assert_eq!(facts.fingerprints["f1"].tests, ["s::a"]);
        assert_eq!(facts.fingerprints["f2"].tests, ["s::b", "s::c"]);
        assert_eq!(
            facts.fingerprints["f2"].inputs,
            [("base_url".into(), "f2".into())]
        );
        assert_eq!(facts.host, None);
        assert_eq!(facts.hosts["h2"], ["s::c"]);
    }

    /// `Dropped` is the per-field sum of each stream's last one; one
    /// `Truncated` is passed on.
    #[test]
    fn dropped_sums_the_last_of_each_stream() {
        let mut m = Merge::default();
        let dropped = |requests, logs, lifecycle| Event::Dropped {
            requests,
            logs,
            lifecycle,
        };
        let mut out = feed(&mut m, 0, vec![dropped(1, 0, 0), dropped(3, 1, 0)]);
        out.extend(feed(
            &mut m,
            1,
            vec![dropped(2, 0, 5), Event::Truncated { lifecycle_bytes: 9 }],
        ));
        out.extend(feed(
            &mut m,
            2,
            vec![Event::Truncated { lifecycle_bytes: 7 }],
        ));
        let (end, _) = m.finish(Exit::default(), 1.0);
        let last = end
            .iter()
            .rev()
            .find(|e| matches!(e, Event::Dropped { .. }))
            .unwrap();
        assert!(matches!(
            last,
            Event::Dropped {
                requests: 5,
                logs: 1,
                lifecycle: 5
            }
        ));
        let truncated = out.iter().filter(|e| matches!(e, Event::Truncated { .. }));
        assert_eq!(truncated.count(), 1);
    }

    /// Setup errors of a suite get a line per process with its tests;
    /// cargo failing fails a run whose processes passed, and the setup
    /// error, not an extra `[cargo]::exit`, shows why.
    #[test]
    fn setup_errors_are_tagged_and_cargo_failing_fails() {
        let mut m = Merge::default();
        for (conn, id) in [(0, "s::a"), (1, "s::b")] {
            feed(
                &mut m,
                conn,
                vec![
                    started("f", "h", &[id]),
                    suite_finished(&[], Some("no db")),
                    Event::RunFinished {
                        run: RunId(String::new()),
                        outcome: RunOutcome::Passed,
                        ms: 1.0,
                    },
                ],
            );
        }
        let exit = Exit {
            failed: true,
            ..Exit::default()
        };
        let (out, _) = m.finish(exit, 1.0);
        assert_eq!(
            report(&out).setup_error.as_deref(),
            Some("no db (tests: s::a)\nno db (tests: s::b)")
        );
        assert_eq!(outcome(&out), RunOutcome::Failed);
        assert_eq!(finished_ids(&out), Vec::<String>::new());
    }

    /// Cargo failing while every merged test passed, as when another test
    /// binary's harness setup failed before it connected, adds a failed
    /// `[cargo]::exit` test with cargo's output in its logs and report.
    #[test]
    fn a_failed_cargo_without_a_red_test_shows_the_output() {
        let mut m = Merge::default();
        let mut out = feed(
            &mut m,
            0,
            process("f", "h", "s::a", Outcome::Passed, RunOutcome::Passed),
        );
        let exit = Exit {
            failed: true,
            output: vec!["apitest::[harness setup] FAILED".into()],
            ..Exit::default()
        };
        out.extend(m.finish(exit, 1.0).0);

        assert_eq!(outcome(&out), RunOutcome::Failed);
        assert_eq!(finished_ids(&out), ["s::a", "[cargo]::exit"]);
        assert!(out.iter().any(|e| matches!(e, Event::Log { scope, line }
            if scope == "[cargo]/exit" && line.contains("harness setup"))));
        let cargo = out.iter().find_map(|e| match e {
            Event::SuiteFinished { report, .. } if report.suite == BUILD_SUITE => Some(report),
            _ => None,
        });
        assert!(cargo.is_some_and(|r| !r.passed() && r.tests[0].id == "[cargo]::exit"));
        // The plan comes under the first process's identity.
        let mut planned = out.iter().filter_map(|e| match e {
            Event::RunStarted { run, suites, .. } => {
                Some((run.0.as_str(), suites[0].suite.as_str()))
            }
            _ => None,
        });
        assert_eq!(planned.next_back(), Some(("run-f", BUILD_SUITE)));
    }

    /// The merged events of two processes that both plan `s::a`, one of
    /// them also `s::b` and `t::c`, under nextest if `nextest`.
    fn collided(nextest: bool) -> Vec<Event> {
        let mut m = Merge {
            nextest,
            ..Merge::default()
        };
        let mut out = feed(
            &mut m,
            0,
            process("f", "h", "s::a", Outcome::Passed, RunOutcome::Passed),
        );
        let mut b = process("f", "h", "s::a", Outcome::Passed, RunOutcome::Failed);
        b[0] = started("f", "h", &["s::a", "s::b"]);
        // A test of another suite isn't named.
        if let Event::RunStarted { suites, .. } = &mut b[0] {
            let mut other = suites[0].clone();
            other.suite = "t".into();
            other.tests.truncate(1);
            other.tests[0].id = "t::c".into();
            suites.push(other);
        }
        out.extend(feed(&mut m, 1, b));
        out.extend(m.finish(Exit::default(), 1.0).0);
        out
    }

    /// The UI's tree shows a duplicate id as a failed test of `[cargo]`.
    #[test]
    fn a_duplicate_id_shows_in_the_tree() {
        let out = collided(false);
        let mut app = crate::tui::app::App::new(
            apitest::runner::Selection::All,
            std::collections::HashMap::new(),
        );
        let t = Instant::now();
        app.run_started(t);
        for e in &out {
            app.on_event(e, t);
        }
        let cargo = app.tree.suites.iter().find(|s| s.name == BUILD_SUITE);
        let test = cargo.and_then(|s| s.tests.iter().find(|t| t.name == "duplicate_ids"));
        assert!(
            test.is_some_and(|t| t.status == crate::tui::tree::Status::Failed),
            "{:?}",
            app.tree.suites
        );
    }

    /// Under `cargo test`, two processes that plan the same test id fail
    /// `[cargo]::duplicate_ids`, naming the id and both processes, even
    /// when the merged copy passed; under nextest, where every test runs
    /// in a process of its own, they don't.
    #[test]
    fn a_test_id_from_two_binaries_fails_under_cargo_test() {
        let out = collided(false);
        assert_eq!(
            finished_ids(&out),
            ["s::a", "s::a", "[cargo]::duplicate_ids"]
        );
        let message = out.iter().find_map(|e| match e {
            Event::TestFinished { report, .. } if report.id == "[cargo]::duplicate_ids" => {
                match &report.outcome {
                    Outcome::Failed { message, .. } => Some(message.clone()),
                    _ => None,
                }
            }
            _ => None,
        });
        assert_eq!(
            message.as_deref(),
            Some(
                "test id s::a is defined in 2 test binaries, whose processes planned (s: s::a) \
                 and (s: s::a, s::b); only one result is kept, so rename one"
            )
        );
        assert_eq!(outcome(&out), RunOutcome::Failed);

        let out = collided(true);
        assert_eq!(finished_ids(&out), ["s::a", "s::a"]);
    }

    /// A run whose processes all passed is failed by a duplicate id.
    #[test]
    fn a_duplicate_id_fails_a_passing_run() {
        let mut m = Merge::default();
        for conn in [0, 1] {
            feed(
                &mut m,
                conn,
                process("f", "h", "s::a", Outcome::Passed, RunOutcome::Passed),
            );
        }
        let (out, _) = m.finish(Exit::default(), 1.0);
        assert_eq!(outcome(&out), RunOutcome::Failed);
    }

    /// A failed build without any connection shows cargo's output as the
    /// logs of a failed test, and records nothing.
    #[test]
    fn a_failed_build_shows_the_output() {
        let exit = Exit {
            failed: true,
            output: vec!["error[E0425]: cannot find value `x`".into()],
            ..Exit::default()
        };
        let (out, facts) = Merge::default().finish(exit, 1.0);
        assert!(!facts.connected);
        assert!(out.iter().any(
            |e| matches!(e, Event::Log { scope, line } if scope == "[cargo]/build" && line.contains("E0425"))
        ));
        assert_eq!(outcome(&out), RunOutcome::Failed);
        assert_eq!(finished_ids(&out), ["[cargo]::build"]);
    }
}
