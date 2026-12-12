//! `cargo test` / nextest integration via libtest-mimic.
//!
//! In `Cargo.toml`:
//!
//! ```toml
//! [[test]]
//! name = "api"
//! harness = false
//! ```
//!
//! In `tests/api.rs` (serve your app in-process with [`TestServer`](crate::TestServer)
//! and hand it to [`Plan::keep`] so it lives until the run ends):
//!
//! ```no_run
//! use apitest::prelude::*;
//!
//! fn main() {
//!     apitest::harness::main(|| async {
//!         let cfg = RunConfig::new("http://127.0.0.1:8080");
//!         let suite = Suite::new("health").test("responds", |cx| async move {
//!             cx.request("GET", "/health").send().await?.expect(200)?;
//!             Ok(())
//!         });
//!
//!         Ok(apitest::harness::Plan::new(cfg).suite(suite))
//!     })
//! }
//! ```
//!
//! Each test shows up under its id: `suite::test` for builder-style tests, the
//! module path (`billing::create_invoice`) for `#[apitest::test]` functions, so
//! rust-analyzer's "Run test" lands on exactly that test. Contract drift and suite
//! setup/teardown failures show up as `suite::[contract] name`, `suite::[setup]`
//! and `suite::[teardown]`. Filters (`cargo test create`) are applied *before*
//! running, so suite fixtures still run exactly once. Set `APITEST_JUNIT=path`
//! to also write a `JUnit` XML report (not under nextest, which has its own).
//! `APITEST_SELECT` (test ids, one per line) runs only those tests and
//! replaces the command line's test filter; `apitest tui --cargo` reruns a
//! selection with it in one `cargo test`.
//!
//! `APITEST_EVENTS=unix:<path>#<token>` (Unix) or
//! `APITEST_EVENTS=tcp:127.0.0.1:<port>#<token>` sends the run's
//! [events](crate::events) to a listener, such as `apitest tui --cargo`: the
//! process connects, sends the token (32 lowercase hex characters) as the
//! first line, then one event per line, `RunStarted` to `RunFinished`,
//! redacted and within the sink's budgets. Each process opens its own
//! connection. The harness removes the variable from its environment at
//! startup, so processes the tests start don't inherit it. If the listener
//! can't be reached, the process fails before any test runs; if it goes
//! away during the run, the process logs one line to stderr and runs on
//! without events. `--list` and `APITEST_PHASE` don't connect.
//!
//! ## nextest
//!
//! nextest runs every test in its own process (`--exact <id>`). The harness
//! detects this (`NEXTEST_RUN_ID`) and adapts:
//!
//! * suite and VU fixtures run per process (that's inherent to process-per-test);
//! * `serial` tests take an exclusive file lock shared by all apitest processes
//!   of the run, `parallel` tests a shared one, and every `resource` an exclusive
//!   one, so the concurrency rules still hold across processes;
//! * drift-check results are cached for the run, so the live spec is fetched and
//!   diffed once, not once per test;
//! * suite-level failures (drift, setup, teardown) are reported on the test
//!   itself, because nextest only runs the tests it listed;
//! * the run setup ([`Plan::setup`]) runs in the first test process and the
//!   others reuse it; the run teardown waits for the next run's start or
//!   `APITEST_PHASE=teardown`;
//! * run fixtures (`#[apitest::fixture(scope = "run")]`) run once per process,
//!   every one of the binary in each process, and are torn down when the
//!   process ends. Their values stay in memory: they are never written to the
//!   state directory, so a token returned by a run fixture is not either;
//! * tests that need a person are skipped (no prompts in nextest processes).
//!
//! Outside nextest the harness picks the interactive policy from
//! `APITEST_INTERACTIVE`, else asks only in a terminal outside CI (see
//! [`InteractivePolicy::resolve`]).

mod hooks;
mod stream;

use std::any::Any;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::future::Future;
use std::path::PathBuf;

use anyhow::Result;
use libtest_mimic::{Arguments, Failed, Trial};
use tokio::runtime::Runtime;

use crate::contract::DriftReport;
use crate::interactive::InteractivePolicy;
use crate::lifecycle::Stale;
use crate::report::{Outcome, SuiteReport, TestReport, junit_xml};
use crate::runner::{RunConfig, run_in_fixtures, skip_suite, update_lockfile};
use crate::suite::Suite;

/// What to run, plus resources (servers, temp dirs, ...) to keep alive meanwhile.
pub struct Plan {
    /// Settings for every suite of the plan.
    pub config: RunConfig,
    /// Suites, run one after another in this order.
    pub suites: Vec<Suite>,
    /// Values dropped only after all suites and `finally` checks finished.
    keep: Vec<Box<dyn Any + Send>>,
    /// Named checks run after all suites, in registration order.
    finally: Vec<(String, Finally)>,
    /// Steps once before and after the whole run.
    hooks: hooks::Hooks,
}

/// A deferred async check registered with [`Plan::finally`].
type Finally =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send>;

impl Plan {
    /// An empty plan using `config` for every suite.
    #[must_use]
    pub fn new(config: RunConfig) -> Self {
        Plan {
            config,
            suites: vec![],
            keep: vec![],
            finally: vec![],
            hooks: hooks::Hooks::default(),
        }
    }

    /// Appends a suite.
    #[must_use]
    pub fn suite(mut self, s: Suite) -> Self {
        self.suites.push(s);
        self
    }

    /// Appends several suites.
    #[must_use]
    pub fn suites(mut self, s: impl IntoIterator<Item = Suite>) -> Self {
        self.suites.extend(s);
        self
    }

    /// Adds every suite registered with `#[apitest::test]`, `#[apitest::fixture]`
    /// and `#[apitest::suite]` in this test binary.
    ///
    /// # Errors
    ///
    /// Fails if two `#[apitest::suite]` declarations share a suite key, or a suite
    /// builder returns an error.
    #[cfg(feature = "macros")]
    pub fn registered(mut self) -> Result<Self> {
        self.suites.extend(crate::registry::collect()?);
        Ok(self)
    }

    /// A check that runs after all suites (and all their teardowns) finished, e.g.
    /// "the services contain no leftover test data". Reported as `apitest::[finally] <name>`.
    ///
    /// Skipped under nextest, where each process only runs part of the suites.
    #[must_use]
    pub fn finally<F, Fut>(mut self, name: &str, f: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.finally
            .push((name.to_string(), Box::new(move || Box::pin(f()))));
        self
    }

    /// A step that runs once before the first suite of the run, e.g. "create
    /// the users the actors log in as". Steps run in registration order; a
    /// failing one skips every test (reported as each suite's `[setup]`) and
    /// runs the teardown steps.
    ///
    /// The run is recorded in the state directory (see [`Plan::state_dir`]),
    /// so a run that is killed is cleaned up by the next start, as
    /// [`Plan::stale`] says. Steps must therefore be safe to repeat.
    ///
    /// Under nextest the first test process of a run sets up and the others
    /// reuse it. Not run when no test is selected.
    ///
    /// `APITEST_PHASE=setup cargo test --test <target>` only sets up and
    /// leaves the setup in place: later runs reuse it and don't tear it down.
    #[must_use]
    pub fn setup<F, Fut>(mut self, name: &str, f: F) -> Self
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.hooks
            .setup
            .push((name.to_string(), Box::new(move || Box::pin(f()))));
        self
    }

    /// A step that runs once after the last suite and the `finally` checks,
    /// last registered first. Every step runs even if one fails; failures
    /// are reported as `apitest::[teardown]`.
    ///
    /// It also runs when a start finds a run that was killed, so it must be
    /// safe to repeat and to run after a setup that got only half-way.
    ///
    /// Under nextest no test process knows it is the last one, so teardown
    /// runs at the start of the next run instead, or on its own with
    /// `APITEST_PHASE=teardown cargo test --test <target>`.
    #[must_use]
    pub fn teardown<F, Fut>(mut self, name: &str, f: F) -> Self
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.hooks
            .teardown
            .push((name.to_string(), Box::new(move || Box::pin(f()))));
        self
    }

    /// What a start does about a run that never reached its teardown.
    /// Default: [`Stale::Teardown`], run the teardown steps first.
    #[must_use]
    pub fn stale(mut self, policy: Stale) -> Self {
        self.hooks.stale = policy;
        self
    }

    /// Where the run records its setup. Default: `.apitest` in the package
    /// directory. The directory ignores itself in git.
    #[must_use]
    pub fn state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.hooks.dir = Some(dir.into());
        self
    }

    /// Keeps a value (e.g. a [`crate::TestServer`]) alive until all suites finished.
    #[must_use]
    pub fn keep(mut self, v: impl Any + Send) -> Self {
        self.keep.push(Box::new(v));
        self
    }
}

/// Whether the libtest filter and `--skip` arguments select the test `name`.
fn selected(args: &Arguments, name: &str) -> bool {
    let matches = |pat: &str| {
        if args.exact {
            name == pat
        } else {
            name.contains(pat)
        }
    };
    if args.skip.iter().any(|s| matches(s)) {
        return false;
    }

    match &args.filter {
        Some(f) => matches(f),
        None => true,
    }
}

/// Entry point for a `harness = false` test target. Never returns.
///
/// Builds a multi-threaded tokio runtime, awaits `setup` for the [`Plan`], runs the
/// selected tests and exits the process with libtest's exit code. A failing `setup`
/// is reported as the single test `apitest::[harness setup]`.
///
/// # Panics
///
/// Panics if the tokio runtime cannot be built.
pub fn main<F, Fut>(setup: F) -> !
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Plan>>,
{
    // First, while the process has no other thread: see `stream::take`.
    let events = stream::take().unwrap_or_else(|e| startup_failed(&e));
    let mut args = Arguments::from_args();
    let select = select(std::env::var(SELECT).ok().as_deref(), &mut args);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let mut plan = match rt
        .block_on(setup())
        .and_then(unique_names)
        .and_then(with_interactive_policy)
    {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("{e:#}");
            let trial = Trial::test("apitest::[harness setup]", move || Err(Failed::from(msg)));
            libtest_mimic::run(&args, vec![trial]).exit();
        }
    };

    if args.list {
        libtest_mimic::run(&args, listed_trials(&plan.suites)).exit();
    }

    let hooks = std::mem::take(&mut plan.hooks);
    if let Ok(phase) = std::env::var("APITEST_PHASE") {
        run_phase(&rt, &hooks, &phase);
    }

    // After `--list`, a phase and a failed setup: none of them is a run.
    let writer = events.map(|t| events_to(&t, &mut plan.config));

    let nextest_run = std::env::var("NEXTEST_RUN_ID").ok();
    let suites = filtered_suites(&plan.suites, &args, select.as_ref());

    // Under nextest, hold cross-process locks for the whole process run.
    let _locks = match &nextest_run {
        Some(run_id) if !suites.is_empty() => nextest_locks(run_id, &suites, &mut plan.config),
        _ => None,
    };

    let finally = std::mem::take(&mut plan.finally);
    let (reports, checks) = crate::events::observe_blocking(&suites, &plan.config, || {
        let (reports, checks) = execute(
            &rt,
            (&plan.suites, &suites),
            &plan.config,
            &hooks,
            finally,
            nextest_run.as_deref(),
        );
        let passed =
            reports.iter().all(SuiteReport::passed) && checks.iter().all(|(_, r)| r.is_ok());
        ((reports, checks), passed)
    });
    drop(plan.keep);
    rt.shutdown_background();
    // The stream ends with `RunFinished` before the process exits.
    drop(writer);

    write_junit_if_requested(&reports, nextest_run.is_some());
    let trials = if nextest_run.is_some() {
        folded_trials(reports)
    } else {
        standard_trials(reports, checks)
    };

    libtest_mimic::run(&args, trials).exit()
}

/// Connects to the `APITEST_EVENTS` listener `target` and sets its sink on
/// `config`; ends the process if that fails.
fn events_to(target: &stream::Target, config: &mut RunConfig) -> stream::Writer {
    let (sink, writer) = stream::connect(target).unwrap_or_else(|e| startup_failed(&e));
    config.events = Some(sink);
    writer
}

/// Reports `e` and ends the process before any test ran.
fn startup_failed(e: &anyhow::Error) -> ! {
    eprintln!("apitest: {e:#}");
    std::process::exit(1)
}

/// `plan`, unless two of its suites share a name. Suites are known by name
/// alone (reports, `JUnit`, harness ids `suite::test`), so two of one name,
/// say a [`Plan::suite`] added next to a registered suite of the same
/// module, would be mixed up.
///
/// # Errors
///
/// Names every name suites share (see [`crate::runner::run_suites`]).
fn unique_names(plan: Plan) -> Result<Plan> {
    crate::runner::unique_names(&plan.suites)?;
    Ok(plan)
}

/// `plan` with its run's [`InteractivePolicy`] resolved from the process:
/// `Skip` under nextest, else `APITEST_INTERACTIVE`, then detection. This
/// replaces a policy set on the plan's [`RunConfig`].
fn with_interactive_policy(mut plan: Plan) -> Result<Plan> {
    plan.config.interactive = if std::env::var_os("NEXTEST_RUN_ID").is_some() {
        InteractivePolicy::Skip
    } else {
        InteractivePolicy::from_process(None, None)?
    };
    Ok(plan)
}

/// One no-op trial per test, for `--list`.
fn listed_trials(suites: &[Suite]) -> Vec<Trial> {
    suites
        .iter()
        .flat_map(|s| {
            s.tests
                .iter()
                .map(move |t| Trial::test(s.test_id(t), || Ok(())))
        })
        .collect()
}

/// The variable that limits a run to a list of test ids, one per line.
const SELECT: &str = "APITEST_SELECT";

/// The ids of `value`, the value of [`SELECT`], if it is set. They replace
/// the command line's filter, which `apitest tui --cargo` sets to one of
/// them so that test binaries without apitest run next to nothing.
fn select(value: Option<&str>, args: &mut Arguments) -> Option<BTreeSet<String>> {
    let ids = value?.lines().map(String::from).collect();
    args.filter = None;
    Some(ids)
}

/// Copies of the suites holding only the selected tests, those of `select`
/// if given; suites left empty are dropped.
fn filtered_suites(
    suites: &[Suite],
    args: &Arguments,
    select: Option<&BTreeSet<String>>,
) -> Vec<Suite> {
    let mut out = vec![];
    for s in suites {
        let mut s = s.clone();
        let ids: Vec<String> = s.tests.iter().map(|t| s.test_id(t)).collect();
        let mut keep = ids
            .iter()
            .map(|id| selected(args, id) && select.is_none_or(|s| s.contains(id)));
        s.tests.retain(|_| keep.next().unwrap_or(false));
        if !s.tests.is_empty() {
            out.push(s);
        }
    }

    out
}

/// Points the drift cache at the run's shared directory and takes the cross-process
/// locks the selected tests need.
///
/// `APITEST_NEXTEST_LOCKS=0` disables the locks. Lock failures are reported on
/// stderr and the run continues without them.
fn nextest_locks(run_id: &str, suites: &[Suite], config: &mut RunConfig) -> Option<xlock::Held> {
    let dir = std::env::temp_dir().join(format!("apitest-{run_id}"));
    config.drift_cache = Some(dir.join("drift"));
    if std::env::var("APITEST_NEXTEST_LOCKS").as_deref() == Ok("0") {
        eprintln!("apitest: cross-process locks disabled (APITEST_NEXTEST_LOCKS=0)");
        return None;
    }

    let tests = suites.iter().flat_map(|s| s.tests.iter());
    let exclusive = tests
        .clone()
        .any(|t| t.opts.concurrency == crate::suite::Concurrency::Serial);
    let resources: Vec<String> = tests
        .flat_map(|t| t.opts.resources.iter().cloned())
        .collect();

    xlock::acquire(&dir, exclusive, &resources)
        .inspect_err(|e| {
            eprintln!(
                "apitest: could not take nextest locks in {}: {e}",
                dir.display()
            );
        })
        .ok()
}

/// `APITEST_PHASE`: runs only the run setup or the run teardown and exits, 0
/// when it worked.
fn run_phase(rt: &Runtime, hooks: &hooks::Hooks, phase: &str) -> ! {
    match rt.block_on(hooks.phase(phase)) {
        Ok(()) => {
            eprintln!("apitest: run {phase} done");
            std::process::exit(0)
        }
        Err(e) => {
            eprintln!("apitest: run {phase} failed: {e:#}");
            std::process::exit(1)
        }
    }
}

/// Runs the run setup, the run fixtures, the selected suites in order, the
/// `finally` checks, the run fixtures' teardowns and the run teardown, through
/// the library's run loop ([`run_in_fixtures`]), then writes the lockfile
/// ([`lock_after_run`]), all before the last suite is finished. Returns the
/// suite reports, the last one carrying the run fixtures' teardown failures
/// and a failed lockfile write, and the named results of the checks and the
/// run teardown.
///
/// `suites` is every suite of the plan and the selected ones: run fixtures
/// come from all of them, since under nextest the selected test's suite is
/// rarely the one that declares them.
///
/// A failed run setup or run fixture skips every suite. The `finally` checks
/// still run after a failed run fixture, since the run setup they rely on is
/// in place; only a failed run setup skips them. Under nextest
/// (`nextest_run`) every process runs only part of the suites, so "after
/// everything" has no meaning there: no `finally` checks and no teardown, and
/// run fixtures are torn down at the end of each process.
fn execute(
    rt: &Runtime,
    (all, suites): (&[Suite], &[Suite]),
    config: &RunConfig,
    hooks: &hooks::Hooks,
    finally: Vec<(String, Finally)>,
    nextest_run: Option<&str>,
) -> (Vec<SuiteReport>, Vec<(String, Result<()>)>) {
    rt.block_on(async {
        let begun = if suites.is_empty() {
            Ok(None)
        } else {
            hooks.begin(nextest_run).await
        };
        let run_finally = async || {
            let mut checks = vec![];
            if nextest_run.is_none() && !suites.is_empty() {
                for (name, f) in finally {
                    checks.push((format!("apitest::[finally] {name}"), f().await));
                }
            }

            checks
        };
        // A failed run fixture teardown and a failed lockfile write land on
        // the last report, so they reach the event stream and, under nextest,
        // the folded trials. The run teardown comes first: the lockfile write
        // needs its outcome.
        let mut held = None;
        let (mut reports, mut checks, ended) = match begun {
            Ok(h) => {
                held = h;
                let end_and_lock =
                    async |reports: &mut [SuiteReport], checks: &mut Vec<(String, Result<()>)>| {
                        if let Some(h) = held.take() {
                            checks.push(("apitest::[teardown]".to_string(), hooks.end(h).await));
                        }

                        lock_after_run((all, suites), config, reports, checks);
                    };
                let (reports, setup, checks) =
                    run_in_fixtures((all, suites), config, run_finally, end_and_lock, |_| {}).await;
                (reports, checks, setup.is_ok())
            }
            Err(e) => {
                let reports = suites.iter().map(|s| skip_suite(s, config, &e)).collect();
                (reports, vec![], false)
            }
        };

        // A failed run setup or run fixture skipped `end_and_lock`.
        if !ended {
            if let Some(h) = held {
                checks.push(("apitest::[teardown]".to_string(), hooks.end(h).await));
            }

            lock_after_run((all, suites), config, &mut reports, &checks);
        }

        (reports, checks)
    })
}

/// Writes the run's usage to the lockfile ([`update_lockfile`]), after the
/// `finally` checks and the teardowns: a failed one of those `checks` fails
/// the run, so it leaves the lockfile alone too. The run is partial when the
/// selected `suites` hold fewer tests than `all`, as every process under
/// nextest does. A refusal goes to stderr, a failed write to the teardown
/// errors of the last report.
fn lock_after_run(
    (all, suites): (&[Suite], &[Suite]),
    config: &RunConfig,
    reports: &mut [SuiteReport],
    checks: &[(String, Result<()>)],
) {
    let failed = checks.iter().filter(|(_, r)| r.is_err()).count();
    let outcome = if failed > 0 && config.update_lock && config.lockfile.is_some() {
        let checks = if failed == 1 { "check" } else { "checks" };
        Ok(Some(format!("{failed} run {checks} failed")))
    } else {
        let count = |s: &[Suite]| s.iter().map(|s| s.tests.len()).sum::<usize>();
        update_lockfile(config, suites, reports, count(suites) < count(all))
    };

    match outcome {
        Ok(None) => {}
        Ok(Some(reason)) => eprintln!("apitest: lockfile not updated: {reason}"),
        Err(e) => {
            if let Some(last) = reports.last_mut() {
                last.teardown_errors.push(format!("{e:#}"));
            }
        }
    }
}

/// Writes a `JUnit` report to `$APITEST_JUNIT`, if set. Failures go to stderr.
///
/// Not under nextest: there every test is a process, and each would replace
/// the file with a report of its one test.
fn write_junit_if_requested(reports: &[SuiteReport], nextest: bool) {
    let Ok(path) = std::env::var("APITEST_JUNIT") else {
        return;
    };

    if nextest {
        eprintln!(
            "apitest: APITEST_JUNIT is ignored under nextest; use nextest's own JUnit output"
        );
        return;
    }

    if let Some(dir) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }

    if let Err(e) = std::fs::write(&path, junit_xml(reports)) {
        eprintln!("apitest: writing {path}: {e}");
    }
}

/// Trials for a regular `cargo test` run: suite-level pseudo-tests, one trial per
/// test, then the `finally` checks and the run teardown.
fn standard_trials(reports: Vec<SuiteReport>, checks: Vec<(String, Result<()>)>) -> Vec<Trial> {
    let mut trials = vec![];
    for r in reports {
        trials.extend(r.drift.iter().map(|d| contract_trial(&r.suite, d)));
        if let Some(e) = r.setup_error.clone() {
            trials.push(Trial::test(format!("{}::[setup]", r.suite), move || {
                Err(Failed::from(e))
            }));
        }

        if !r.teardown_errors.is_empty() {
            let e = r.teardown_errors.join("\n");
            trials.push(Trial::test(format!("{}::[teardown]", r.suite), move || {
                Err(Failed::from(e))
            }));
        }

        trials.extend(r.tests.into_iter().map(test_trial));
    }

    trials.extend(checks.into_iter().map(|(name, r)| {
        let r = r.map_err(|e| Failed::from(format!("{e:#}")));
        Trial::test(name, move || r)
    }));
    trials
}

/// The `suite::[contract] name` trial (`name @ target` for a named drift
/// target): fails with all findings if the drift is breaking.
fn contract_trial(suite: &str, d: &DriftReport) -> Trial {
    let msg = d
        .findings
        .iter()
        .map(|f| {
            format!(
                "{:?} {} @ {}: {}",
                f.severity, f.operation, f.location, f.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let breaking = d.is_breaking();

    Trial::test(format!("{suite}::[contract] {}", d.label()), move || {
        if breaking {
            Err(Failed::from(msg))
        } else {
            Ok(())
        }
    })
}

/// The trial of one test: ignored if skipped, failed with steps, error and cleanup
/// errors otherwise.
fn test_trial(t: TestReport) -> Trial {
    if let Some(e) = test_failure(&t) {
        return Trial::test(t.id, move || Err(Failed::from(e)));
    }

    let skipped = matches!(t.outcome, Outcome::Skipped { .. });
    Trial::test(t.id, || Ok(())).with_ignored_flag(skipped)
}

/// The libtest failure message of one test, `None` if it passed or was skipped.
///
/// Plain text on purpose: libtest, nextest and IDEs show and parse it. Terminal
/// rendering with miette is only for the CLI (`SuiteReport::render_terminal`).
fn test_failure(t: &TestReport) -> Option<String> {
    match &t.outcome {
        Outcome::Skipped { .. } => None,
        Outcome::Passed if t.teardown_errors.is_empty() => None,
        Outcome::Passed => Some(format!("cleanup failed:\n{}", t.teardown_errors.join("\n"))),
        Outcome::Failed { message, .. } => {
            let mut e = if t.steps.is_empty() {
                message.clone()
            } else {
                format!("steps:\n{}\n\n{message}", t.step_trail())
            };
            if !t.teardown_errors.is_empty() {
                let _ = write!(
                    e,
                    "\ncleanup also failed:\n{}",
                    t.teardown_errors.join("\n")
                );
            }

            Some(e)
        }
    }
}

/// One trial per test, with suite-level problems folded into each test's result.
fn folded_trials(reports: Vec<SuiteReport>) -> Vec<Trial> {
    let mut trials = vec![];
    for r in reports {
        let suite_problems = suite_problems(&r);
        for t in r.tests {
            trials.push(folded_test_trial(t, &suite_problems));
        }
    }

    trials
}

/// Suite-level problems (breaking drift, setup and teardown failures) as messages.
fn suite_problems(r: &SuiteReport) -> Vec<String> {
    let mut problems = vec![];
    for d in r.drift.iter().filter(|d| d.is_breaking()) {
        let findings: Vec<String> = d
            .findings
            .iter()
            .filter(|f| f.severity == crate::contract::Severity::Breaking)
            .map(|f| format!("  {} @ {}: {}", f.operation, f.location, f.message))
            .collect();
        problems.push(format!(
            "contract '{}': {} v{} is incompatible with pinned v{}:\n{}",
            d.contract,
            d.target,
            d.live_version,
            d.pinned_version,
            findings.join("\n")
        ));
    }

    if let Some(e) = &r.setup_error {
        problems.push(format!("suite setup failed: {e}"));
    }

    for e in &r.teardown_errors {
        problems.push(format!("suite teardown failed: {e}"));
    }

    problems
}

/// The trial of one test under nextest: its own failure first, then the suite's
/// problems, then its cleanup errors. A skip only fails the trial when the suite
/// had no problems to explain it and it is not an interactive test the run
/// skips on purpose (nextest fixes the ignored flag when it lists the tests,
/// so the skip can only pass).
fn folded_test_trial(t: TestReport, suite_problems: &[String]) -> Trial {
    let mut problems = suite_problems.to_vec();
    let trail = t.step_trail();
    match t.outcome {
        Outcome::Failed { message, .. } if !t.steps.is_empty() => {
            problems.insert(0, format!("steps:\n{trail}\n\n{message}"));
        }
        Outcome::Failed { message, .. } => problems.insert(0, message),
        Outcome::Skipped { reason }
            if suite_problems.is_empty() && reason != crate::runner::INTERACTIVE_SKIP =>
        {
            problems.push(format!("skipped: {reason}"));
        }
        _ => {}
    }

    problems.extend(
        t.teardown_errors
            .iter()
            .map(|e| format!("cleanup failed: {e}")),
    );

    Trial::test(t.id, move || {
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Failed::from(problems.join("\n")))
        }
    })
}

/// Cross-process locks for nextest's process-per-test model.
///
/// Advisory file locks in the run's temp directory: `serial.lock` (exclusive for
/// serial tests, shared otherwise) and one exclusive `resource-<name>.lock` per
/// resource, taken in sorted order so processes cannot deadlock.
mod xlock {
    use std::fs::{File, OpenOptions};
    use std::path::Path;

    /// Held locks; dropping the files releases them.
    pub struct Held {
        /// The locked files, only kept open for their locks.
        _files: Vec<File>,
    }

    /// Opens (creating if needed) a lock file without truncating it.
    fn open(path: &Path) -> std::io::Result<File> {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
    }

    /// Blocks until the global lock (exclusive if `exclusive`) and every resource lock
    /// are held. Resource names are sanitized to ASCII alphanumerics and `_`.
    ///
    /// # Errors
    ///
    /// Fails if `dir` or a lock file cannot be created or a lock cannot be taken.
    pub fn acquire(dir: &Path, exclusive: bool, resources: &[String]) -> std::io::Result<Held> {
        std::fs::create_dir_all(dir)?;
        let mut held = vec![];
        let global = open(&dir.join("serial.lock"))?;
        if exclusive {
            global.lock()?;
        } else {
            global.lock_shared()?;
        }

        held.push(global);
        let mut res: Vec<&String> = resources.iter().collect();
        res.sort();
        res.dedup();
        for r in res {
            let safe: String = r
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let f = open(&dir.join(format!("resource-{safe}.lock")))?;
            f.lock()?;
            held.push(f);
        }

        Ok(Held { _files: held })
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context as _, anyhow};

    use super::{lock_after_run, test_failure};
    use crate::contract::{Contract, LockedContract, Lockfile, OpUsage};
    use crate::report::{Outcome, StepReport, SuiteReport, TestReport};
    use crate::runner::RunConfig;
    use crate::suite::Suite;

    /// libtest messages keep the joined chain and carry no miette glyphs or colours.
    #[test]
    fn failure_messages_are_plain_text() {
        let e = Err::<(), _>(anyhow!("status 401"))
            .context("login as 'mallory' failed")
            .context("step 'sign in' failed")
            .unwrap_err();
        let t = TestReport {
            name: "t".into(),
            id: "s::t".into(),
            outcome: Outcome::failed(&e),
            duration_ms: 1.0,
            paused_ms: 0.0,
            teardown_errors: vec!["defer 'x': gone".into()],
            steps: vec![StepReport {
                name: "sign in".into(),
                duration_ms: 1.0,
                error: Some("login as 'mallory' failed: status 401".into()),
                id: None,
                parent: None,
                verdict: None,
            }],
        };

        let msg = test_failure(&t).unwrap();
        assert_eq!(
            msg,
            "steps:\n  ✗ sign in [1 ms]\n\n\
             step 'sign in' failed: login as 'mallory' failed: status 401\n\
             cleanup also failed:\ndefer 'x': gone"
        );
        for glyph in ["×", "─▶", "\x1b["] {
            assert!(!msg.contains(glyph), "{msg}");
        }
    }

    /// `APITEST_SELECT` limits the run to its ids and replaces the filter.
    #[test]
    fn apitest_select_filters() {
        let suite = Suite::new("s")
            .test("a", |_| async { Ok(()) })
            .test("b", |_| async { Ok(()) })
            .test("c", |_| async { Ok(()) });
        let mut args = libtest_mimic::Arguments::from_iter(["t", "--exact", "s::a"]);
        let select = super::select(Some("s::a\ns::c\nother::x"), &mut args);
        let kept = super::filtered_suites(std::slice::from_ref(&suite), &args, select.as_ref());
        let names: Vec<&str> = kept[0].tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "c"]);

        let mut args = libtest_mimic::Arguments::from_iter(["t", "--exact", "s::a"]);
        assert!(super::select(None, &mut args).is_none());
        let kept = super::filtered_suites(&[suite], &args, None);
        assert_eq!(kept[0].tests.len(), 1);
    }

    /// A plan with two suites of one name fails before anything runs.
    #[test]
    fn a_plan_with_two_suites_of_one_name_is_rejected() {
        let plan = |names: &[&str]| {
            super::Plan::new(crate::runner::RunConfig::default())
                .suites(names.iter().map(|&n| Suite::new(n)))
        };

        assert!(super::unique_names(plan(&["billing", "health"])).is_ok());
        let e = super::unique_names(plan(&["billing", "health", "billing"]))
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("more than one suite is named 'billing'"), "{e}");
    }

    /// A failed run fixture skips the suites but not the `finally` checks.
    #[test]
    fn finally_runs_after_a_failed_run_fixture() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let suite = crate::suite::Suite::new("s")
            .fixture("broken", crate::context::Scope::Run, |_| async {
                Err::<(), _>(anyhow!("no token today"))
            })
            .test("t", |_| async { Ok(()) });
        let finally: Vec<(String, super::Finally)> = vec![(
            "still checked".into(),
            Box::new(|| Box::pin(async { Ok(()) })),
        )];
        let config = crate::runner::RunConfig::default().quiet(true);
        let suites = [suite];
        let (reports, checks) = super::execute(
            &rt,
            (&suites, &suites),
            &config,
            &super::hooks::Hooks::default(),
            finally,
            None,
        );

        assert!(matches!(
            reports[0].tests[0].outcome,
            Outcome::Skipped { .. }
        ));
        assert!(
            reports[0]
                .setup_error
                .as_deref()
                .is_some_and(|e| e.contains("no token today"))
        );
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].0, "apitest::[finally] still checked");
    }

    /// A failed run fixture teardown lands on the last suite's report, after
    /// the `finally` checks, and not as a check of its own.
    #[test]
    fn a_failed_run_fixture_teardown_fails_the_last_suite() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let order = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let (o1, o2) = (order.clone(), order.clone());
        let suites = [
            Suite::new("a")
                .fixture_with_teardown(
                    "db",
                    crate::context::Scope::Run,
                    |_| async { Ok(1) },
                    move |_| {
                        o1.lock().unwrap().push("teardown");
                        async { Err(anyhow!("db gone")) }
                    },
                )
                .test("t", |_| async { Ok(()) }),
            Suite::new("b").test("t", |_| async { Ok(()) }),
        ];
        let finally: Vec<(String, super::Finally)> = vec![(
            "checked".into(),
            Box::new(move || {
                o2.lock().unwrap().push("finally");
                Box::pin(async { Ok(()) })
            }),
        )];
        let config = crate::runner::RunConfig::default().quiet(true);
        let (reports, checks) = super::execute(
            &rt,
            (&suites, &suites),
            &config,
            &super::hooks::Hooks::default(),
            finally,
            None,
        );

        assert_eq!(reports[0].teardown_errors, Vec::<String>::new());
        let errors = reports[1].teardown_errors.join("\n");
        assert!(errors.contains("db gone"), "{errors}");
        let names: Vec<&str> = checks.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["apitest::[finally] checked"]);
        assert_eq!(*order.lock().unwrap(), ["finally", "teardown"]);
        assert!(!reports[1].passed());
    }

    /// A failed lockfile write lands on the last suite's one `SuiteFinished`,
    /// so `cargo apitest run` and `apitest tui --cargo` see it too.
    #[test]
    fn a_failed_lockfile_write_reaches_the_last_suite_finished() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        // A directory where `Lockfile::save` writes its temporary file: the
        // write fails on every platform, while the lockfile itself, which the
        // suite setup reads, is just missing.
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("apitest-harness-lock-dir-{pid}"));
        let path = dir.join("apitest.lock");
        std::fs::create_dir_all(dir.join(format!("apitest.tmp{pid}"))).unwrap();
        let spec = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../demo/specs/billing-1.0.yaml");
        let suites = [
            Suite::new("a").test("t", |_| async { Ok(()) }),
            Suite::new("b")
                .contract(Contract::pinned("billing", &spec).unwrap())
                .test("t", |_| async { Ok(()) }),
        ];
        let (sink, mut rx) = crate::events::EventSink::new();
        let config = RunConfig::default()
            .quiet(true)
            .lockfile(&path)
            .update_lock(true)
            .events(sink);
        let (reports, _) = super::execute(
            &rt,
            (&suites, &suites),
            &config,
            &super::hooks::Hooks::default(),
            vec![],
            None,
        );
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(!reports[1].passed());
        let finished: Vec<SuiteReport> = std::iter::from_fn(|| rx.try_recv())
            .filter_map(|e| match e {
                crate::events::Event::SuiteFinished { report, .. } if report.suite == "b" => {
                    Some(report)
                }
                _ => None,
            })
            .collect();
        assert_eq!(finished.len(), 1);
        let errors = finished[0].teardown_errors.join("\n");
        assert!(errors.contains("updating"), "{errors}");
    }

    /// A passed report of `suite` with its tests run.
    fn passed(suite: &Suite) -> SuiteReport {
        SuiteReport {
            suite: suite.name.clone(),
            tests: vec![],
            setup_error: None,
            setup_chain: vec![],
            teardown_errors: vec![],
            drift: vec![],
            notes: vec![],
            duration_ms: 0.0,
            not_run: false,
        }
    }

    /// After a spec change, a harness run of fewer tests than the plan has
    /// (every process under nextest) keeps the recorded usage; a run of the
    /// whole plan starts it over, unless a run check failed.
    #[test]
    fn a_filtered_run_keeps_the_recorded_usage() {
        let dir = std::env::temp_dir().join(format!("apitest-harness-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("apitest.lock.nova");
        let spec = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../demo/specs/billing-1.0.yaml");
        let all = [Suite::new("s")
            .contract(Contract::pinned("billing", &spec).unwrap())
            .test("one", |_cx| async { Ok(()) })
            .test("two", |_cx| async { Ok(()) })];
        let mut one = all[0].clone();
        one.tests.truncate(1);
        let config = RunConfig::default().lockfile(&path).update_lock(true);
        let used = |filtered: &[Suite]| {
            let mut lock = Lockfile::default();
            lock.contract.insert(
                "billing".into(),
                LockedContract {
                    spec: "spec.yaml".into(),
                    version: "1.0.0".into(),
                    sha256: "0".repeat(64),
                    used: vec![OpUsage {
                        op: "createInvoice".into(),
                        ..OpUsage::default()
                    }],
                },
            );
            lock.save(&path).unwrap();
            lock_after_run((&all, filtered), &config, &mut [passed(&filtered[0])], &[]);
            let lock = Lockfile::load(&path).unwrap().unwrap();
            assert_ne!(lock.contract["billing"].sha256, "0".repeat(64));
            lock.contract["billing"].used.len()
        };

        assert_eq!(used(std::slice::from_ref(&one)), 1);
        assert_eq!(used(&all), 0);

        // A failed `finally` check or run teardown fails the run: no write.
        let before = std::fs::read_to_string(&path).unwrap();
        let failed = [("apitest::[finally] x".to_string(), Err(anyhow!("down")))];
        lock_after_run((&all, &all), &config, &mut [passed(&all[0])], &failed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
