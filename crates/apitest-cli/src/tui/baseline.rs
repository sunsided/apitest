//! Baselines: what the shown run's durations are compared with. By default
//! the median of the last 5 comparable full runs where the test, step or
//! request passed; with a pinned run, that run's durations. A delta shows
//! only past both regression thresholds.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use apitest::Outcome;
use apitest::config::Regression;
use apitest::events::RunOutcome;

use crate::tui::history::{Entry, Mode, RecordedSelection, RunFile, Runs};

/// How many runs the median of a default baseline takes at most.
const MEDIAN_OF: usize = 5;

/// One timed item of a run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    /// A test, by id.
    Test(String),
    /// A step: test id, step name, and which step of that name in the test
    /// it is (from 0, in the order they ended).
    Step(String, String, usize),
    /// A request: test id, `METHOD path-template`, and which request of
    /// that kind in the test it is (from 0, in the order they ended).
    Request(String, String, usize),
}

/// The baseline of one item.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    /// The median duration of the item in `runs` runs.
    Ms {
        /// The duration, in ms.
        ms: f64,
        /// How many runs it is based on.
        runs: usize,
    },
    /// The pinned run has the item, but it didn't pass there:
    /// `failed in #13`, `skipped in #13`.
    Not(String),
}

/// When a change counts: by more than `percent` of the baseline and by
/// more than `ms`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Thresholds {
    /// Relative change, in percent.
    pub(crate) percent: f64,
    /// Absolute change, in ms.
    pub(crate) ms: f64,
}

impl Default for Thresholds {
    /// 20 % and 20 ms.
    fn default() -> Self {
        Self::from(&Regression::default())
    }
}

impl From<&Regression> for Thresholds {
    /// `tui.regression` from `apitest.nova`, unset fields at 20 % and 20 ms.
    fn from(r: &Regression) -> Self {
        Self {
            percent: f64::from(r.percent.unwrap_or(20)),
            ms: f64::from(r.ms.unwrap_or(20)),
        }
    }
}

impl Thresholds {
    /// The change from `base` to `ms`, if it is past both thresholds.
    pub(crate) fn delta(&self, ms: f64, base: f64) -> Option<f64> {
        let d = ms - base;
        (d.abs() > base * self.percent / 100.0 && d.abs() > self.ms).then_some(d)
    }
}

/// What a full run covers: in process, the suite names the invocation
/// loads; under `--cargo`, the tests the session's last list step
/// compiled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Basis {
    /// How the runs ran.
    pub(crate) mode: Mode,
    /// Suite names in process, compiled test ids under cargo.
    pub(crate) set: BTreeSet<String>,
}

impl Basis {
    /// The in-process basis of the suites `names`.
    pub(crate) fn suites(names: BTreeSet<String>) -> Self {
        Self {
            mode: Mode::InProcess,
            set: names,
        }
    }

    /// Whether `run` ran in this mode over the same suites, or under
    /// cargo the same compiled tests.
    fn covers(&self, run: &RunFile) -> bool {
        let key = match self.mode {
            Mode::InProcess => &run.suites,
            Mode::Cargo => &run.compiled,
        };
        run.mode == self.mode && *key == self.set
    }
}

/// The run being compared: its file, once it has one, and what decides
/// which runs are comparable with it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shown<'a> {
    /// Its run file's name; `None` for a live run not written yet.
    pub(crate) name: Option<&'a str>,
    /// Its fingerprint.
    pub(crate) fingerprint: Option<&'a str>,
    /// What went into it, readable.
    pub(crate) inputs: &'a [(String, String)],
    /// Its host.
    pub(crate) host: Option<&'a str>,
    /// The rustflags variables it was built with, under `--cargo`.
    pub(crate) rustflags: &'a BTreeMap<String, String>,
}

/// What the shown run is compared with.
#[derive(Debug, Default)]
pub(crate) struct Baselines {
    /// For the header: `vs median of 5`, `vs #13 · max_parallel 8 → 4`,
    /// `no baseline · suite set changed`.
    pub(crate) label: String,
    /// The baseline of each item that has one.
    values: HashMap<Key, Value>,
}

impl Baselines {
    /// The baselines of `shown` among `runs`, whose full runs cover
    /// `basis`: the pinned run if there is a readable one, else the
    /// median of the comparable full runs before `shown`.
    pub(crate) fn of(runs: &Runs, basis: &Basis, shown: &Shown) -> Self {
        let pinned = runs.pinned.as_deref().and_then(|p| runs.get(p));
        if let Some(entry @ Entry { run: Ok(run), .. }) = pinned {
            return Self::pinned(entry, run, basis, shown);
        }

        let earlier: Vec<&RunFile> = runs
            .entries
            .iter()
            .filter(|e| shown.name.is_none_or(|n| e.name.as_str() < n))
            .filter_map(|e| e.run.as_ref().ok())
            .collect();
        let candidates: Vec<&RunFile> = earlier
            .iter()
            .rev()
            .copied()
            .filter(|r| comparable(r, basis, shown))
            .collect();
        if candidates.is_empty() {
            return Self {
                label: format!("no baseline · {}", why_none(&earlier, basis, shown)),
                values: HashMap::new(),
            };
        }

        let mut label = format!("vs median of {}", candidates.len().min(MEDIAN_OF));
        if candidates
            .iter()
            .any(|r| r.rustflags_env != *shown.rustflags)
        {
            label.push_str(" · rustflags differ");
        }
        Self {
            label,
            values: medians(&candidates),
        }
    }

    /// The durations of the pinned run `run` in `entry`; none if it is the
    /// shown run itself. The label names what differs, including why the
    /// pin can't be a baseline for the suites `basis` (pinned by another
    /// configuration sharing the directory).
    fn pinned(entry: &Entry, run: &RunFile, basis: &Basis, shown: &Shown) -> Self {
        let n = entry.number;
        if shown.name == Some(entry.name.as_str()) {
            return Self {
                label: format!("pinned #{n} is this run"),
                values: HashMap::new(),
            };
        }

        let mut label = format!("vs #{n}");
        if run.fingerprint.as_deref() != shown.fingerprint {
            label.push_str(" · ");
            label.push_str(&difference(&run.fingerprint_inputs, shown.inputs));
        }

        if let Some(host) = &run.host
            && Some(host.as_str()) != shown.host
        {
            label = format!("{label} · host {host}");
        }

        if run.rustflags_env != *shown.rustflags {
            label.push_str(" · rustflags differ");
        }

        if let Some(why) = unusable(run, basis) {
            label = format!("{label} · {why}");
        }

        let values = items(run)
            .map(|(key, ms, failed)| {
                let value = match failed {
                    None => Value::Ms { ms, runs: 1 },
                    Some(how) => Value::Not(format!("{how} in #{n}")),
                };
                (key, value)
            })
            .collect();
        Self { label, values }
    }

    /// The baseline of `key`.
    pub(crate) fn get(&self, key: &Key) -> Option<&Value> {
        self.values.get(key)
    }
}

/// Why `run` can't be a baseline in itself, if it can't: how it ended, a
/// cut-short stream, mixed fingerprints or hosts, another mode, no
/// compiled tests, or not being a full run of `basis`. `b` refuses to pin
/// such a run with this reason.
pub(crate) fn unusable(run: &RunFile, basis: &Basis) -> Option<String> {
    let why = match (&run.outcome, &run.selection) {
        (RunOutcome::Cancelled, _) => "it was cancelled",
        (RunOutcome::Crashed { .. }, _) => "it crashed",
        _ if run.truncated => "its event stream was truncated",
        _ if run.fingerprint.is_none() => "its processes had different fingerprints",
        _ if run.host.is_none() => "its processes ran on different hosts",
        _ if run.mode != basis.mode && run.mode == Mode::Cargo => "it ran under cargo",
        _ if run.mode != basis.mode => "it didn't run under cargo",
        _ if run.mode == Mode::Cargo && run.compiled.is_empty() => "no tests compiled",
        (_, RecordedSelection::Matching(_)) => "not a full run: --only",
        (_, RecordedSelection::Exact(_)) => "not a full run: selected tests only",
        (_, RecordedSelection::External { filter, .. }) => {
            let filter = filter.as_deref().unwrap_or("narrowed outside the TUI");
            return Some(format!("not a full run: {filter}"));
        }
        _ if !basis.covers(run) && basis.mode == Mode::Cargo => {
            "not a full run: the compiled tests differ"
        }
        _ if !basis.covers(run) => "not a full run: the suite set differs",
        (_, RecordedSelection::All) => return None,
    };
    Some(why.into())
}

/// Whether `run` is a candidate for `shown`'s default baseline: usable,
/// with the same fingerprint and host.
fn comparable(run: &RunFile, basis: &Basis, shown: &Shown) -> bool {
    unusable(run, basis).is_none()
        && run.fingerprint.as_deref() == shown.fingerprint
        && run.host.as_deref() == shown.host
}

/// Why none of the runs `earlier` (oldest first) is a candidate: no tests
/// compiled, there are none, the suite set changed, none is a full run, or
/// the newest full run's fingerprint or host differs (and what differs).
fn why_none(earlier: &[&RunFile], basis: &Basis, shown: &Shown) -> String {
    if basis.mode == Mode::Cargo && basis.set.is_empty() {
        return "no tests compiled".into();
    }

    if earlier.is_empty() {
        return "no earlier runs".into();
    }

    if !earlier.iter().any(|r| basis.covers(r)) {
        return match basis.mode {
            Mode::InProcess => "suite set changed",
            Mode::Cargo => "compiled tests changed",
        }
        .into();
    }

    let Some(full) = earlier.iter().rev().find(|r| unusable(r, basis).is_none()) else {
        return "no earlier full run".into();
    };
    if full.fingerprint.as_deref() != shown.fingerprint {
        return difference(&full.fingerprint_inputs, shown.inputs);
    }

    format!("host {}", full.host.as_deref().unwrap_or("?"))
}

/// The first fingerprint input that differs from `before` to `now`:
/// `max_parallel 8 → 4`, `—` for one that is missing.
fn difference(before: &[(String, String)], now: &[(String, String)]) -> String {
    let (old, new): (BTreeMap<_, _>, BTreeMap<_, _>) = (
        before.iter().map(|(k, v)| (k, v)).collect(),
        now.iter().map(|(k, v)| (k, v)).collect(),
    );
    let changed = old
        .keys()
        .chain(new.keys())
        .find(|k| old.get(*k) != new.get(*k));
    match changed {
        Some(k) => {
            let (was, is) = (old.get(*k), new.get(*k));
            let side = |v: Option<&&String>| v.map_or("—".to_string(), |v| (*v).clone());
            format!("{k} {} → {}", side(was), side(is))
        }
        None => "fingerprint changed".into(),
    }
}

/// The median durations of every item in `candidates` (newest first),
/// each over its last [`MEDIAN_OF`] runs where it passed.
fn medians(candidates: &[&RunFile]) -> HashMap<Key, Value> {
    let mut seen: HashMap<Key, Vec<f64>> = HashMap::new();
    for run in candidates {
        for (key, ms, failed) in items(run) {
            let durations = seen.entry(key).or_default();
            if failed.is_none() && durations.len() < MEDIAN_OF {
                durations.push(ms);
            }
        }
    }

    seen.into_iter()
        .filter(|(_, d)| !d.is_empty())
        .map(|(key, d)| {
            let value = Value::Ms {
                ms: median(d.clone()),
                runs: d.len(),
            };
            (key, value)
        })
        .collect()
}

/// The median of `values`, not empty.
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        f64::midpoint(values[mid - 1], values[mid])
    }
}

/// Every test, step and request of `run` with its duration, and how it
/// didn't pass (`failed`, `skipped`), if it didn't.
fn items(run: &RunFile) -> impl Iterator<Item = (Key, f64, Option<&'static str>)> + '_ {
    let tests = run.reports.iter().flat_map(|s| &s.tests).flat_map(|t| {
        let failed = match t.outcome {
            Outcome::Skipped { .. } => Some("skipped"),
            _ if !t.passed() => Some("failed"),
            _ => None,
        };
        let mut nth = Counter::default();
        let steps = t.steps.iter().map(move |s| {
            let key = Key::Step(t.id.clone(), s.name.clone(), nth.next(&s.name));
            (key, s.duration_ms, s.error.as_ref().map(|_| "failed"))
        });
        std::iter::once((Key::Test(t.id.clone()), t.duration_ms, failed)).chain(steps)
    });

    let mut nth = Counter::default();
    let requests = run.requests.iter().map(move |r| {
        let test = r.test.clone().unwrap_or_default();
        let what = format!("{} {}", r.method, r.path_template);
        let n = nth.next(&format!("{test}\n{what}"));
        let ok = r.status.is_some_and(|c| c < 400);
        (Key::Request(test, what, n), r.ms, (!ok).then_some("failed"))
    });
    tests.chain(requests)
}

/// Counts occurrences of names, to tell repeated steps and requests apart.
#[derive(Debug, Default)]
pub(crate) struct Counter(HashMap<String, usize>);

impl Counter {
    /// How many times `name` came before this one.
    pub(crate) fn next(&mut self, name: &str) -> usize {
        let n = self.0.entry(name.to_string()).or_default();
        *n += 1;
        *n - 1
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use apitest::events::{RequestEvent, Validation};
    use apitest::report::{StepReport, SuiteReport, TestReport};

    use super::*;
    use crate::tui::history::tests::run_file;

    /// The suite set of the test runs.
    pub(crate) fn basis() -> Basis {
        Basis::suites(BTreeSet::from(["s".to_string()]))
    }

    /// A passed full run of suite `s` on `fp`: test `s::t` took `ms`, with
    /// step `a` and one request `GET /x`.
    pub(crate) fn run(fp: &str, ms: f64) -> RunFile {
        let mut f = run_file(RunOutcome::Passed);
        f.fingerprint = Some(fp.into());
        f.fingerprint_inputs = vec![("max_parallel".into(), fp.into())];
        f.host = Some("h".into());
        f.suites = basis().set;
        f.reports = vec![SuiteReport {
            suite: "s".into(),
            tests: vec![TestReport {
                name: "t".into(),
                id: "s::t".into(),
                outcome: Outcome::Passed,
                duration_ms: ms,
                paused_ms: 0.0,
                teardown_errors: vec![],
                steps: vec![StepReport {
                    name: "a".into(),
                    duration_ms: ms / 2.0,
                    error: None,
                    id: None,
                    parent: None,
                    verdict: None,
                }],
            }],
            setup_error: None,
            setup_chain: vec![],
            teardown_errors: vec![],
            drift: vec![],
            notes: vec![],
            duration_ms: ms,
            not_run: false,
        }];
        f.requests = vec![RequestEvent {
            test: Some("s::t".into()),
            step: None,
            method: "GET".into(),
            path_template: "/x".into(),
            operation: None,
            status: Some(200),
            ms: ms / 4.0,
            at_ms: None,
            trace_id: None,
            validation: Validation::NotValidated,
            capture: None,
        }];
        f
    }

    /// `files` as listed runs, numbered from 1, named in order.
    pub(crate) fn runs(files: Vec<RunFile>) -> Runs {
        let mut runs = Runs::default();
        runs.entries = files
            .into_iter()
            .zip(1..)
            .map(|(f, n)| Entry {
                name: format!("{n:03}"),
                number: n,
                run: Ok(f),
            })
            .collect();
        runs
    }

    /// The live run on fingerprint `fp` and host `h`, not written yet.
    fn live(inputs: &[(String, String)]) -> Shown<'_> {
        Shown {
            name: None,
            fingerprint: Some(&inputs[0].1),
            inputs,
            host: Some("h"),
            rustflags: &NO_RUSTFLAGS,
        }
    }

    /// No rustflags variables set.
    static NO_RUSTFLAGS: BTreeMap<String, String> = BTreeMap::new();

    /// The inputs of a run on fingerprint `fp`.
    fn inputs(fp: &str) -> Vec<(String, String)> {
        vec![("max_parallel".into(), fp.into())]
    }

    /// The test's baseline in `b`.
    fn test(b: &Baselines) -> Option<&Value> {
        b.get(&Key::Test("s::t".into()))
    }

    #[test]
    fn thresholds_need_both_and_are_strict() {
        let t = Thresholds::default();
        assert_eq!(t.delta(120.0, 100.0), None, "exactly 20 % and 20 ms");
        assert_eq!(t.delta(150.0, 100.0), Some(50.0));
        assert_eq!(t.delta(50.0, 100.0), Some(-50.0));
        assert_eq!(t.delta(5.0, 3.0), None, "67 % but 2 ms");
        assert_eq!(t.delta(1025.0, 1000.0), None, "25 ms but 2.5 %");
        assert_eq!(t.delta(1201.0, 1000.0), Some(201.0));

        let t = Thresholds::from(&Regression {
            percent: Some(5),
            ms: None,
        });
        assert_eq!(
            t,
            Thresholds {
                percent: 5.0,
                ms: 20.0
            }
        );
        assert_eq!(t.delta(1060.0, 1000.0), Some(60.0));
    }

    /// The median of the last 5 passed runs; older, failed and
    /// incomparable runs don't count, and each value says how many runs.
    #[test]
    fn the_default_is_the_median_of_the_last_five() {
        let mut files: Vec<RunFile> = [900.0, 100.0, 200.0, 300.0, 400.0, 500.0]
            .into_iter()
            .map(|ms| run("4", ms))
            .collect();
        let mut failed = run("4", 9000.0);
        failed.reports[0].tests[0].outcome = Outcome::Failed {
            message: "x".into(),
            chain: vec![],
        };
        failed.reports[0].tests[0].steps[0].error = Some("x".into());
        failed.requests[0].status = Some(500);
        files.push(failed);
        files.push(run("8", 9000.0));

        let now = inputs("4");
        let b = Baselines::of(&runs(files), &basis(), &live(&now));
        assert_eq!(b.label, "vs median of 5");
        assert_eq!(test(&b), Some(&Value::Ms { ms: 300.0, runs: 5 }));
        let step = Key::Step("s::t".into(), "a".into(), 0);
        assert_eq!(b.get(&step), Some(&Value::Ms { ms: 150.0, runs: 5 }));
        let request = Key::Request("s::t".into(), "GET /x".into(), 0);
        assert_eq!(b.get(&request), Some(&Value::Ms { ms: 75.0, runs: 5 }));

        let b = Baselines::of(
            &runs(vec![run("4", 10.0), run("4", 30.0)]),
            &basis(),
            &live(&now),
        );
        assert_eq!(b.label, "vs median of 2");
        assert_eq!(test(&b), Some(&Value::Ms { ms: 20.0, runs: 2 }));
    }

    /// The shown run and later ones are never its own baseline.
    #[test]
    fn only_runs_before_the_shown_one_count() {
        let all = runs(vec![run("4", 10.0), run("4", 30.0), run("4", 50.0)]);
        let now = inputs("4");
        let shown = Shown {
            name: Some("002"),
            ..live(&now)
        };
        let b = Baselines::of(&all, &basis(), &shown);
        assert_eq!(test(&b), Some(&Value::Ms { ms: 10.0, runs: 1 }));
    }

    #[test]
    fn unusable_runs_say_why() {
        let reason = |f: &dyn Fn(&mut RunFile)| {
            let mut r = run("4", 1.0);
            f(&mut r);
            unusable(&r, &basis()).unwrap_or_default()
        };
        assert_eq!(reason(&|_| {}), "");
        assert_eq!(
            reason(&|r| r.outcome = RunOutcome::Cancelled),
            "it was cancelled"
        );
        let crashed = |r: &mut RunFile| {
            r.outcome = RunOutcome::Crashed {
                message: "x".into(),
            };
        };
        assert_eq!(reason(&crashed), "it crashed");
        assert_eq!(
            reason(&|r| r.truncated = true),
            "its event stream was truncated"
        );
        assert_eq!(
            reason(&|r| r.fingerprint = None),
            "its processes had different fingerprints"
        );
        assert_eq!(
            reason(&|r| r.host = None),
            "its processes ran on different hosts"
        );
        assert_eq!(reason(&|r| r.mode = Mode::Cargo), "it ran under cargo");
        assert_eq!(
            reason(&|r| r.selection = RecordedSelection::Matching(vec![])),
            "not a full run: --only"
        );
        assert_eq!(
            reason(&|r| r.selection = RecordedSelection::Exact(BTreeSet::new())),
            "not a full run: selected tests only"
        );
        let tagged = |r: &mut RunFile| {
            r.selection = RecordedSelection::External {
                filter: Some("--tags @a".into()),
                partition: None,
            };
        };
        assert_eq!(reason(&tagged), "not a full run: --tags @a");
        let external = |r: &mut RunFile| {
            r.selection = RecordedSelection::External {
                filter: None,
                partition: None,
            };
        };
        assert_eq!(
            reason(&external),
            "not a full run: narrowed outside the TUI"
        );
        assert_eq!(
            reason(&|r| r.suites = BTreeSet::new()),
            "not a full run: the suite set differs"
        );
    }

    /// Under `--cargo`, a full run is one of the same compiled tests, and
    /// a candidate built with other rustflags says so.
    #[test]
    fn cargo_runs_compare_by_their_compiled_tests() {
        let compiled = BTreeSet::from(["p::api::s::t".to_string()]);
        let cargo = Basis {
            mode: Mode::Cargo,
            set: compiled.clone(),
        };
        let built = |f: &dyn Fn(&mut RunFile)| {
            let mut r = run("4", 1.0);
            r.mode = Mode::Cargo;
            r.compiled.clone_from(&compiled);
            f(&mut r);
            r
        };
        let reason = |f: &dyn Fn(&mut RunFile)| unusable(&built(f), &cargo).unwrap_or_default();
        assert_eq!(reason(&|_| {}), "");
        assert_eq!(reason(&|r| r.compiled.clear()), "no tests compiled");
        assert_eq!(
            reason(&|r| r.compiled = BTreeSet::from(["x".to_string()])),
            "not a full run: the compiled tests differ"
        );
        assert_eq!(
            reason(&|r| r.mode = Mode::InProcess),
            "it didn't run under cargo"
        );

        let now = inputs("4");
        let label = |files: Vec<RunFile>, basis: &Basis| {
            Baselines::of(&runs(files), basis, &live(&now)).label
        };
        assert_eq!(label(vec![built(&|_| {})], &cargo), "vs median of 1");
        let other = built(&|r| r.compiled = BTreeSet::from(["x".to_string()]));
        assert_eq!(
            label(vec![other], &cargo),
            "no baseline · compiled tests changed"
        );
        let flagged = built(&|r| {
            r.rustflags_env = BTreeMap::from([("RUSTFLAGS".into(), "-Ctarget-cpu=native".into())]);
        });
        assert_eq!(
            label(vec![flagged], &cargo),
            "vs median of 1 · rustflags differ"
        );
        let unlisted = Basis {
            mode: Mode::Cargo,
            set: BTreeSet::new(),
        };
        assert_eq!(
            label(vec![built(&|_| {})], &unlisted),
            "no baseline · no tests compiled"
        );
    }

    /// With no candidate the label says why, most basic reason first.
    #[test]
    fn no_baseline_says_why() {
        let now = inputs("4");
        let label = |files: Vec<RunFile>| Baselines::of(&runs(files), &basis(), &live(&now)).label;
        assert_eq!(label(vec![]), "no baseline · no earlier runs");

        let mut other = run("4", 1.0);
        other.suites = BTreeSet::from(["renamed".to_string()]);
        assert_eq!(label(vec![other]), "no baseline · suite set changed");

        let mut partial = run("4", 1.0);
        partial.selection = RecordedSelection::Exact(BTreeSet::new());
        assert_eq!(label(vec![partial]), "no baseline · no earlier full run");
        assert_eq!(
            label(vec![run("8", 1.0)]),
            "no baseline · max_parallel 8 → 4"
        );

        let mut elsewhere = run("4", 1.0);
        elsewhere.host = Some("ci-3".into());
        assert_eq!(label(vec![elsewhere]), "no baseline · host ci-3");
    }

    /// A pin wins over the median, even with another fingerprint and host,
    /// and the label names the difference; what didn't pass in it has no
    /// value but says so. Pinning the shown run compares nothing.
    #[test]
    fn a_pinned_run_is_the_baseline() {
        let mut pinned = run("8", 100.0);
        pinned.host = Some("ci-3".into());
        pinned.reports[0].tests[0].outcome = Outcome::Skipped { reason: "x".into() };
        let mut all = runs(vec![run("4", 10.0), pinned]);
        all.pinned = Some("002".into());
        let now = inputs("4");
        let b = Baselines::of(&all, &basis(), &live(&now));
        assert_eq!(b.label, "vs #2 · max_parallel 8 → 4 · host ci-3");
        assert_eq!(test(&b), Some(&Value::Not("skipped in #2".into())));
        let step = Key::Step("s::t".into(), "a".into(), 0);
        assert_eq!(b.get(&step), Some(&Value::Ms { ms: 50.0, runs: 1 }));

        let shown = Shown {
            name: Some("002"),
            ..live(&now)
        };
        let b = Baselines::of(&all, &basis(), &shown);
        assert_eq!(b.label, "pinned #2 is this run");
        assert_eq!(test(&b), None);

        // A pin another suite set wrote still compares, and says so.
        let other = Basis::suites(BTreeSet::from(["x".to_string()]));
        let b = Baselines::of(&all, &other, &live(&now));
        assert!(
            b.label
                .ends_with(" · not a full run: the suite set differs"),
            "{}",
            b.label
        );

        // A pin naming an unreadable or pruned file is ignored.
        all.entries[1].run = Err("x".into());
        assert_eq!(
            Baselines::of(&all, &basis(), &live(&now)).label,
            "vs median of 1"
        );
    }

    #[test]
    fn differences_name_the_first_changed_input() {
        let a = vec![("a".to_string(), "1".to_string())];
        let b = vec![("b".to_string(), "2".to_string())];
        assert_eq!(difference(&a, &b), "a 1 → —");
        assert_eq!(difference(&[], &b), "b — → 2");
        assert_eq!(difference(&a, &a), "fingerprint changed");
        assert_eq!(median(vec![3.0, 1.0, 2.0]), 2.0);
    }
}
