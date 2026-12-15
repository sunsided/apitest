//! Run results, console output and standard report formats (`JUnit` XML, JSON,
//! HTML, Markdown).
//!
//! Everything here is plain text: [`SuiteReport::render`], [`junit_xml`] and the
//! JSON form (via `serde`) are read by CI systems, IDEs and `cargo test`, so they
//! carry no colours, box drawing or miette glyphs. Terminal output with miette
//! diagnostics is `SuiteReport::render_terminal` (feature `diagnostics`).
//! [`html_report`] and [`markdown_report`] are for people, in a browser or on a
//! pull request; they escape every value and show only what the redacted
//! reports hold.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::contract::{DriftReport, Severity};
use crate::redact::Redactor;

mod html;
mod markdown;

pub use html::html_report;
pub use markdown::markdown_report;

/// How a test ended. Serialized as `{"status": "passed" | "failed" | "skipped", ...}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Outcome {
    /// The body (and its setup) succeeded. Cleanup failures are tracked separately.
    Passed,
    /// Setup, the body or a `before_each` hook failed.
    Failed {
        /// The error with its causes, joined by `": "` (anyhow's `{:#}`), possibly
        /// spanning several lines.
        message: String,
        /// The error and its causes, outermost first, for terminal rendering.
        ///
        /// Not serialized. Empty when the failure didn't come from an error value,
        /// and ignored unless it joins (with `": "`) to `message`; build both with
        /// [`Outcome::failed`]. Events carry it next to the report
        /// ([`crate::events::Event::TestFinished`]).
        #[serde(skip)]
        chain: Vec<String>,
    },
    /// The test never ran, e.g. because suite setup or the drift check failed.
    Skipped {
        /// Why the test was skipped.
        reason: String,
    },
}

impl Outcome {
    /// A failure from an error, keeping its cause chain for terminal rendering.
    #[must_use]
    pub fn failed(e: &anyhow::Error) -> Self {
        // The message is built from the chain, so the two can't disagree.
        let chain = error_chain(e);
        Outcome::Failed {
            message: chain.join(": "),
            chain,
        }
    }
}

/// The messages of `e` and its causes, outermost first.
fn error_chain(e: &anyhow::Error) -> Vec<String> {
    e.chain().map(ToString::to_string).collect()
}

/// A named step inside a test (see [`crate::dsl::step`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepReport {
    /// Step name as given in the test.
    pub name: String,
    /// Wall-clock duration of the step in milliseconds.
    pub duration_ms: f64,
    /// `None` if the step succeeded.
    pub error: Option<String>,
    /// The step's id in the run's events; only set while an event sink is
    /// active ([`crate::RunConfig::events`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<crate::events::StepId>,
    /// The id of the step this one ran in; only set while an event sink is
    /// active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<crate::events::StepId>,
    /// How a person answered, for a `pause:`, `confirm:`, `ask:` or
    /// `ask_secret:` step: `continue`, `answer: <text>` (an ask, redacted),
    /// `provided` (an `ask_secret`, whose answer is never recorded),
    /// `fail: <note>`, `skip`, `abort`, `timeout` or `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
}

/// Whether `ms` is zero, so `paused_ms` stays out of JSON for tests that
/// never paused.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(ms: &f64) -> bool {
    *ms == 0.0
}

/// Result of one functional test.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestReport {
    /// Test name inside its suite.
    pub name: String,
    /// Harness id (see [`crate::suite::TestCase::id`]).
    pub id: String,
    /// How the test ended.
    pub outcome: Outcome,
    /// Wall-clock duration in milliseconds, including setup and cleanup.
    pub duration_ms: f64,
    /// Time spent waiting for a person at pauses, in milliseconds; part of
    /// `duration_ms`. Left out of JSON when zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub paused_ms: f64,
    /// Cleanup failures. A test with failed cleanups counts as failed.
    pub teardown_errors: Vec<String>,
    /// Steps in execution order (outer steps after their inner ones).
    pub steps: Vec<StepReport>,
}

impl TestReport {
    /// Masks secrets and redaction patterns in every text of the report.
    pub fn redact(&mut self, r: &Redactor) {
        r.redact_in_place(&mut self.name);
        r.redact_in_place(&mut self.id);
        match &mut self.outcome {
            Outcome::Passed => {}
            Outcome::Failed { message, chain } => {
                r.redact_in_place(message);
                for c in chain {
                    r.redact_in_place(c);
                }
            }
            Outcome::Skipped { reason } => r.redact_in_place(reason),
        }

        self.teardown_errors
            .iter_mut()
            .for_each(|e| r.redact_in_place(e));
        for st in &mut self.steps {
            r.redact_in_place(&mut st.name);
            if let Some(e) = &mut st.error {
                r.redact_in_place(e);
            }

            if let Some(v) = &mut st.verdict {
                r.redact_in_place(v);
            }
        }
    }

    /// `✓ step [12 ms]` lines, for failure messages.
    #[must_use]
    pub fn step_trail(&self) -> String {
        self.steps
            .iter()
            .map(|st| {
                format!(
                    "  {} {} [{:.0} ms]",
                    if st.error.is_none() { "✓" } else { "✗" },
                    st.name,
                    st.duration_ms
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `true` if the test passed and all its cleanups succeeded.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.outcome == Outcome::Passed && self.teardown_errors.is_empty()
    }
}

/// Result of one suite run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuiteReport {
    /// Suite name.
    pub suite: String,
    /// One report per selected test, in declaration order.
    pub tests: Vec<TestReport>,
    /// Suite-level setup failure (drift, suite fixture, `before_all`).
    pub setup_error: Option<String>,
    /// Cause chain of `setup_error`, outermost first, for terminal rendering.
    ///
    /// Not serialized; empty when the failure didn't come from an error value.
    /// Set both with [`SuiteReport::set_setup_error`]. Events carry it next
    /// to the report ([`crate::events::Event::SuiteFinished`]).
    #[serde(skip)]
    pub setup_chain: Vec<String>,
    /// Suite-level teardown failures (`after_all`, suite/vu cleanups).
    pub teardown_errors: Vec<String>,
    /// Drift-check results, one per contract and selected drift target it has a spec for.
    pub drift: Vec<DriftReport>,
    /// What the run did not check, e.g. a contract without a live spec. A
    /// note never fails the suite.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Wall-clock duration of the whole suite in milliseconds.
    pub duration_ms: f64,
    /// `true` if no test was selected, so nothing of the suite ran: no drift
    /// check, no fixtures, no hooks. Such a suite counts as passed, since a
    /// filter that leaves it out is not a failure. A suite that a cancelled
    /// run did not start is not `not_run`: tests were selected, and each
    /// reports `Skipped { reason: "cancelled" }`, as a failed suite setup
    /// reports its tests skipped.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_run: bool,
}

impl SuiteReport {
    /// Masks secrets and redaction patterns in every text of the report.
    /// [`crate::run_suite`] does this before it returns.
    pub fn redact(&mut self, r: &Redactor) {
        r.redact_in_place(&mut self.suite);
        self.tests.iter_mut().for_each(|t| t.redact(r));
        if let Some(e) = &mut self.setup_error {
            r.redact_in_place(e);
        }

        self.setup_chain
            .iter_mut()
            .chain(&mut self.teardown_errors)
            .chain(&mut self.notes)
            .for_each(|e| r.redact_in_place(e));
        self.drift.iter_mut().for_each(|d| d.redact(r));
    }

    /// Records a suite-level setup failure together with its cause chain.
    pub fn set_setup_error(&mut self, e: &anyhow::Error) {
        self.setup_chain = error_chain(e);
        self.setup_error = Some(self.setup_chain.join(": "));
    }

    /// `true` if suite setup and teardown succeeded and every test passed or
    /// was skipped. Tests skipped for a failed setup fail the suite through
    /// [`SuiteReport::setup_error`]; interactive tests skipped by the run's
    /// policy do not.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.setup_error.is_none()
            && self.teardown_errors.is_empty()
            && self
                .tests
                .iter()
                .all(|t| t.passed() || matches!(t.outcome, Outcome::Skipped { .. }))
    }

    /// Panics with a readable summary unless everything passed. Handy in `#[tokio::test]`.
    ///
    /// # Panics
    ///
    /// Panics with [`SuiteReport::render`] as the message if [`SuiteReport::passed`]
    /// is `false`.
    #[track_caller]
    pub fn assert_passed(&self) {
        assert!(
            self.passed(),
            "suite '{}' failed:\n{}",
            self.suite,
            self.render()
        );
    }

    /// `(passed, failed, skipped)` test counts. Passed tests with failed cleanups
    /// count as failed.
    #[must_use]
    pub fn counts(&self) -> (usize, usize, usize) {
        let mut c = (0, 0, 0);
        for t in &self.tests {
            match (&t.outcome, t.teardown_errors.is_empty()) {
                (Outcome::Passed, true) => c.0 += 1,
                (Outcome::Skipped { .. }, _) => c.2 += 1,
                _ => c.1 += 1,
            }
        }

        c
    }

    /// Plain-text summary, for logs, panics and anything that isn't a terminal.
    #[must_use]
    pub fn render(&self) -> String {
        self.render_with(false, &|message, _chain| message.to_string())
    }

    /// Summary for a terminal: like [`render`](Self::render), but failures are
    /// miette diagnostics with their cause chains.
    ///
    /// `color` adds ANSI colours, to the diagnostics and to the pass, fail and
    /// skip marks; see [`crate::diagnostic::use_color`].
    #[cfg(feature = "diagnostics")]
    #[must_use]
    pub fn render_terminal(&self, color: bool) -> String {
        self.render_with(color, &|message, chain| {
            // A chain that disagrees with the message would show different text
            // than render() and JUnit, so fall back to the message alone.
            let chain = if chain.join(": ") == message {
                chain
            } else {
                &[]
            };
            crate::diagnostic::render_chain(message, chain, color)
                .trim_end()
                .to_string()
        })
    }

    /// The summary behind [`render`](Self::render) and `render_terminal`.
    ///
    /// `error(message, chain)` formats one failure; its lines get indented here.
    /// `color` colours the status marks and verdicts.
    fn render_with(&self, color: bool, error: &dyn Fn(&str, &[String]) -> String) -> String {
        let bad = paint(color, Tone::Bad, "✗");
        let mut s = String::new();
        let _ = writeln!(s, "suite {}", self.suite);
        for d in &self.drift {
            render_drift(&mut s, d, color);
        }

        for n in &self.notes {
            let _ = writeln!(s, "  {} {n}", paint(color, Tone::Note, "!"));
        }

        if let Some(e) = &self.setup_error {
            let rendered = error(e, &self.setup_chain);
            // Plain text stays on the status line; a diagnostic goes indented below it.
            if rendered == *e {
                let _ = writeln!(s, "  {bad} setup failed: {e}");
            } else {
                let _ = writeln!(s, "  {bad} setup failed\n{}", indent(&rendered, "      "));
            }
        }

        for t in &self.tests {
            render_test(&mut s, t, color, error);
        }

        for e in &self.teardown_errors {
            let _ = writeln!(s, "  {bad} teardown: {e}");
        }

        if self.not_run {
            let mark = paint(color, Tone::Note, "-");
            let _ = writeln!(s, "  {mark} no test selected, suite not run");
            return s;
        }

        let (p, f, sk) = self.counts();
        let verdict = if self.passed() {
            paint(color, Tone::Good, "PASSED")
        } else {
            paint(color, Tone::Bad, "FAILED")
        };
        let _ = writeln!(
            s,
            "  {verdict} — {p} passed, {f} failed, {sk} skipped in {:.0} ms",
            self.duration_ms
        );
        s
    }
}

/// How many of the slowest tests a [`RunSummary`] keeps.
pub const SLOWEST: usize = 5;

/// One of the slowest tests of a run, for [`RunSummary::slowest`].
#[derive(Debug, Clone, PartialEq)]
pub struct SlowTest {
    /// Suite the test belongs to.
    pub suite: String,
    /// Test name inside its suite.
    pub name: String,
    /// Active time in milliseconds: `duration_ms - paused_ms`.
    pub ms: f64,
}

/// Figures of a whole run across its suites, for the summary `apitest run`
/// prints after the last suite.
///
/// Times are active times, `duration_ms - paused_ms`, so a test that waited
/// for a person neither tops the slowest list nor skews the average; the
/// waiting is in [`paused_ms`](Self::paused_ms). Skipped tests never ran, so
/// they count in [`skipped`](Self::skipped) but in no time.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    /// Tests that passed, cleanups included.
    pub passed: usize,
    /// Tests that failed, or passed with a failed cleanup.
    pub failed: usize,
    /// Tests that never ran.
    pub skipped: usize,
    /// Sum of the active times of the tests that ran, in milliseconds. More
    /// than the wall time when tests run in parallel.
    pub test_ms: f64,
    /// Time the tests spent waiting for a person, in milliseconds, skipped
    /// tests included: a person can skip a test at its pause.
    pub paused_ms: f64,
    /// Mean active time per test that ran, in milliseconds; `None` if no
    /// test ran.
    pub mean_ms: Option<f64>,
    /// Population standard deviation of the active times, in milliseconds:
    /// the tests that ran are the whole set, not a sample of it. `None`
    /// with fewer than two tests, where a spread says nothing.
    pub std_dev_ms: Option<f64>,
    /// Up to [`SLOWEST`] tests by active time, slowest first. Ties keep run
    /// order.
    pub slowest: Vec<SlowTest>,
}

impl From<&[SuiteReport]> for RunSummary {
    fn from(suites: &[SuiteReport]) -> Self {
        let (mut passed, mut failed, mut skipped) = (0, 0, 0);
        for s in suites {
            let (p, f, sk) = s.counts();
            (passed, failed, skipped) = (passed + p, failed + f, skipped + sk);
        }

        let ran: Vec<(&SuiteReport, &TestReport)> = suites
            .iter()
            .flat_map(|s| s.tests.iter().map(move |t| (s, t)))
            .filter(|(_, t)| !matches!(t.outcome, Outcome::Skipped { .. }))
            .collect();
        let active = |t: &TestReport| (t.duration_ms - t.paused_ms).max(0.0);
        let times: Vec<f64> = ran.iter().map(|(_, t)| active(t)).collect();
        let (mean_ms, std_dev_ms) = mean_and_std_dev(&times);

        let mut slowest: Vec<SlowTest> = ran
            .iter()
            .map(|(s, t)| SlowTest {
                suite: s.suite.clone(),
                name: t.name.clone(),
                ms: active(t),
            })
            .collect();
        // Stable, so ties keep run order.
        slowest.sort_by(|a, b| b.ms.total_cmp(&a.ms));
        slowest.truncate(SLOWEST);

        RunSummary {
            passed,
            failed,
            skipped,
            // `+ 0.0`: an empty f64 sum is -0.0, which prints as `-0 ms`.
            test_ms: times.iter().sum::<f64>() + 0.0,
            // Over all tests: a person can answer a pause with `skip`.
            paused_ms: suites
                .iter()
                .flat_map(|s| &s.tests)
                .map(|t| t.paused_ms)
                .sum::<f64>()
                + 0.0,
            mean_ms,
            std_dev_ms,
            slowest,
        }
    }
}

impl RunSummary {
    /// The summary as text: a headline with the counts and `wall_ms`, the
    /// run's wall time, then the mean ± standard deviation and the slowest
    /// tests. `brief` keeps the headline only (`--quiet`); `color` colours
    /// the counts like the marks of [`SuiteReport::render_terminal`].
    #[must_use]
    pub fn render(&self, wall_ms: f64, brief: bool, color: bool) -> String {
        let total = self.passed + self.failed + self.skipped;
        let count = |n: usize, tone: Tone, what: &str| {
            let text = format!("{n} {what}");
            if n == 0 {
                text
            } else {
                paint(color, tone, &text)
            }
        };
        let mut s = format!(
            "Summary: {total} tests ({}, {}, {}) in {}",
            count(self.passed, Tone::Good, "passed"),
            count(self.failed, Tone::Bad, "failed"),
            count(self.skipped, Tone::Note, "skipped"),
            duration(wall_ms)
        );
        let mut extra = vec![];
        // Compared as printed: the two floats are never exactly equal.
        if duration(self.test_ms) != duration(wall_ms) {
            extra.push(format!("tests {}", duration(self.test_ms)));
        }

        if self.paused_ms > 0.0 {
            extra.push(format!("paused {}", duration(self.paused_ms)));
        }

        if !extra.is_empty() {
            let _ = write!(s, " ({})", extra.join(", "));
        }

        s.push('\n');
        if brief {
            return s;
        }

        if let Some(per_test) = self.per_test() {
            let _ = writeln!(s, "  per test: {per_test}");
        }

        if !self.slowest.is_empty() {
            s.push_str("  slowest:\n");
        }

        for (i, t) in self.slowest.iter().enumerate() {
            let _ = writeln!(
                s,
                "    {}. {:>8}  {}::{}",
                i + 1,
                duration(t.ms),
                t.suite,
                t.name
            );
        }

        s
    }

    /// The mean time per test with its standard deviation, `490 ms ± 154 ms`;
    /// `None` if no test ran.
    fn per_test(&self) -> Option<String> {
        let spread = self
            .std_dev_ms
            .map(|sd| format!(" ± {}", duration(sd)))
            .unwrap_or_default();
        self.mean_ms
            .map(|mean| format!("{}{spread}", duration(mean)))
    }
}

/// The mean and population standard deviation of `xs`: `(None, None)` when
/// empty, no standard deviation for a single value.
fn mean_and_std_dev(xs: &[f64]) -> (Option<f64>, Option<f64>) {
    if xs.is_empty() {
        return (None, None);
    }

    #[expect(clippy::cast_precision_loss, reason = "test counts are far below 2^52")]
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    if xs.len() < 2 {
        return (Some(mean), None);
    }

    let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
    (Some(mean), Some(var.sqrt()))
}

/// `ms` for people: `287 ms` below a second, `2.10 s` above.
fn duration(ms: f64) -> String {
    // 999.6 ms would print as `1000 ms`.
    if ms < 999.5 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

/// What a status mark says, which decides its colour.
#[derive(Clone, Copy)]
enum Tone {
    /// Passed or compatible: green.
    Good,
    /// Failed or breaking: red.
    Bad,
    /// Skipped or a warning: yellow.
    Note,
}

/// `text` in the ANSI colour of `tone` if `color` is set, otherwise as it is.
fn paint(color: bool, tone: Tone, text: &str) -> String {
    let code = match tone {
        Tone::Good => 32,
        Tone::Bad => 31,
        Tone::Note => 33,
    };
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// Appends a contract's drift verdict and all its findings to `s`.
fn render_drift(s: &mut String, d: &DriftReport, color: bool) {
    let verdict = if d.is_breaking() {
        paint(color, Tone::Bad, "BREAKING")
    } else {
        paint(color, Tone::Good, "compatible")
    };
    let _ = writeln!(
        s,
        "  contract {}: pinned v{} vs {} v{} ({}) → {verdict}  [{}]",
        d.contract, d.pinned_version, d.target, d.live_version, d.source, d.scope
    );
    for f in &d.findings {
        let tag = match f.severity {
            Severity::Breaking => paint(color, Tone::Bad, "✗ breaking"),
            Severity::Warning => paint(color, Tone::Note, "! warning "),
            Severity::Info => "· info    ".to_string(),
        };
        let _ = writeln!(
            s,
            "    {tag} {} @ {}: {}",
            f.operation, f.location, f.message
        );
    }
}

/// Appends a test's status line, and for failures its steps, error and cleanup errors.
///
/// `error(message, chain)` formats the failure, as in [`SuiteReport::render_with`].
fn render_test(
    s: &mut String,
    t: &TestReport,
    color: bool,
    error: &dyn Fn(&str, &[String]) -> String,
) {
    let (good, bad) = (paint(color, Tone::Good, "✓"), paint(color, Tone::Bad, "✗"));
    let (mark, inline, failure) = match &t.outcome {
        Outcome::Passed if t.teardown_errors.is_empty() => (good.clone(), String::new(), None),
        Outcome::Passed => (bad.clone(), " (cleanup failed)".into(), None),
        Outcome::Failed { message, chain } => (bad.clone(), String::new(), Some((message, chain))),
        Outcome::Skipped { reason } => (
            paint(color, Tone::Note, "-"),
            format!(" (skipped: {reason})"),
            None,
        ),
    };
    let _ = writeln!(s, "  {mark} {} [{:.0} ms]{inline}", t.name, t.duration_ms);
    // For failures, the steps tell the story before the error.
    if !t.passed() {
        for st in &t.steps {
            let m = if st.error.is_none() { &good } else { &bad };
            let _ = writeln!(s, "      {m} {} [{:.0} ms]", st.name, st.duration_ms);
        }
    }

    if let Some((message, chain)) = failure {
        let _ = writeln!(s, "{}", indent(&error(message, chain), "      "));
    }

    for e in &t.teardown_errors {
        let _ = writeln!(s, "      cleanup: {e}");
    }
}

/// The `<testcase>` elements of one suite plus their per-kind counts.
struct SuiteCases<'a> {
    /// The suite the cases belong to.
    suite: &'a SuiteReport,
    /// Rendered `<testcase>` elements, each ending in a newline.
    cases: Vec<String>,
    /// Cases containing a `<failure>`.
    failures: usize,
    /// Cases containing an `<error>`.
    errors: usize,
    /// Cases containing a `<skipped>`.
    skipped: usize,
}

impl<'a> SuiteCases<'a> {
    /// Renders all cases of `suite`: drift checks, setup, tests, teardown.
    fn new(suite: &'a SuiteReport) -> Self {
        let mut cases: Vec<String> = suite
            .drift
            .iter()
            .map(|d| contract_case(&suite.suite, d, drift_failed(suite)))
            .collect();
        if let Some(e) = &suite.setup_error {
            cases.push(format!(
                "    <testcase classname=\"{0}\" name=\"[setup]\" time=\"0\">\n      <error type=\"SetupError\" message=\"suite setup failed\">{1}</error>\n    </testcase>\n",
                esc(&suite.suite),
                esc(e)
            ));
        }

        cases.extend(suite.tests.iter().map(|t| test_case(&suite.suite, t)));
        if !suite.teardown_errors.is_empty() {
            cases.push(format!(
                "    <testcase classname=\"{0}\" name=\"[teardown]\" time=\"0\">\n      <error type=\"TeardownError\" message=\"suite teardown failed\">{1}</error>\n    </testcase>\n",
                esc(&suite.suite),
                esc(&suite.teardown_errors.join("\n"))
            ));
        }

        let count = |tag: &str| cases.iter().filter(|c| c.contains(tag)).count();
        let (failures, errors, skipped) = (count("<failure"), count("<error"), count("<skipped"));

        SuiteCases {
            suite,
            cases,
            failures,
            errors,
            skipped,
        }
    }
}

/// Renders suites as a `JUnit` XML document (`<testsuites>`), the de-facto standard
/// understood by GitHub Actions, GitLab, Jenkins, Azure DevOps, IDEs, ...
///
/// Contract drift checks appear as `[contract] <name>` test cases (`<name> @ <target>`
/// for named drift targets), suite-level setup and teardown failures as `[setup]` / `[teardown]` cases, so they show
/// up in CI dashboards like any other failure.
#[must_use]
pub fn junit_xml(suites: &[SuiteReport]) -> String {
    let all: Vec<SuiteCases> = suites.iter().map(SuiteCases::new).collect();
    let total = |f: fn(&SuiteCases) -> usize| all.iter().map(f).sum::<usize>();

    let mut x = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        x,
        "<testsuites name=\"apitest\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"{}\" time=\"{:.3}\">",
        total(|c| c.cases.len()),
        total(|c| c.failures),
        total(|c| c.errors),
        total(|c| c.skipped),
        suites.iter().map(|s| s.duration_ms).sum::<f64>() / 1000.0
    );
    for c in &all {
        let _ = writeln!(
            x,
            "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"{}\" time=\"{:.3}\">",
            esc(&c.suite.suite),
            c.cases.len(),
            c.failures,
            c.errors,
            c.skipped,
            c.suite.duration_ms / 1000.0
        );
        for case in &c.cases {
            x.push_str(case);
        }

        x.push_str("  </testsuite>\n");
    }

    x.push_str("</testsuites>\n");
    x
}

/// Whether the drift check failed `suite`: its setup error is the one
/// [`crate::runner::drift_failure`] makes of its drift. With the drift check
/// off, breaking drift leaves no setup error, or a different one.
fn drift_failed(suite: &SuiteReport) -> bool {
    suite.setup_error.is_some() && suite.setup_error == crate::runner::drift_failure(&suite.drift)
}

/// The `[contract] <name>` case: a `<failure>` listing breaking findings if the
/// drift is breaking and `failed` the suite, other findings (all of them when
/// it did not fail the suite) as `<system-out>`.
fn contract_case(suite: &str, d: &DriftReport, failed: bool) -> String {
    let mut c = format!(
        "    <testcase classname=\"{}\" name=\"[contract] {}\" time=\"0\">\n",
        esc(suite),
        esc(&d.label())
    );
    let fails = failed && d.is_breaking();
    if fails {
        let body: Vec<String> = d
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Breaking)
            .map(|f| format!("{} @ {}: {}", f.operation, f.location, f.message))
            .collect();
        let _ = writeln!(
            c,
            "      <failure type=\"ContractDrift\" message=\"{} spec v{} is incompatible with pinned v{}\">{}</failure>",
            esc(&d.target),
            esc(&d.live_version),
            esc(&d.pinned_version),
            esc(&body.join("\n"))
        );
    }

    let other: Vec<String> = d
        .findings
        .iter()
        .filter(|f| !fails || f.severity != Severity::Breaking)
        .map(|f| {
            format!(
                "{:?} {} @ {}: {}",
                f.severity, f.operation, f.location, f.message
            )
        })
        .collect();
    if !other.is_empty() {
        let _ = writeln!(
            c,
            "      <system-out>{}</system-out>",
            esc(&other.join("\n"))
        );
    }

    c.push_str("    </testcase>\n");
    c
}

/// The case of one test: steps as `<system-out>`, then its outcome, then cleanup errors
/// (an `<error>` for otherwise passed tests, `<system-err>` otherwise).
fn test_case(suite: &str, t: &TestReport) -> String {
    let mut c = format!(
        "    <testcase classname=\"{}\" name=\"{}\" time=\"{:.3}\">\n",
        esc(suite),
        esc(&t.name),
        t.duration_ms / 1000.0
    );
    if !t.steps.is_empty() {
        let lines: Vec<String> = t
            .steps
            .iter()
            .map(|st| match &st.error {
                None => format!("✓ {} ({:.0} ms)", st.name, st.duration_ms),
                Some(e) => format!("✗ {} ({:.0} ms): {e}", st.name, st.duration_ms),
            })
            .collect();
        let _ = writeln!(
            c,
            "      <system-out>{}</system-out>",
            esc(&lines.join("\n"))
        );
    }

    match &t.outcome {
        Outcome::Passed => {}
        Outcome::Failed { message, .. } => {
            let first = message.lines().next().unwrap_or_default();
            let _ = writeln!(
                c,
                "      <failure type=\"TestFailure\" message=\"{}\">{}</failure>",
                esc(first),
                esc(message)
            );
        }
        Outcome::Skipped { reason } => {
            let _ = writeln!(c, "      <skipped message=\"{}\"/>", esc(reason));
        }
    }

    if !t.teardown_errors.is_empty() {
        let errors = esc(&t.teardown_errors.join("\n"));
        if t.outcome == Outcome::Passed {
            let _ = writeln!(
                c,
                "      <error type=\"TeardownError\" message=\"cleanup failed\">{errors}</error>"
            );
        } else {
            let _ = writeln!(c, "      <system-err>{errors}</system-err>");
        }
    }

    c.push_str("    </testcase>\n");
    c
}

/// Prefixes every non-empty line of `text` with `by`.
fn indent(text: &str, by: &str) -> String {
    text.lines()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("{by}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Escapes `s` for XML text and attribute values, dropping the characters
/// XML 1.0 forbids: control characters below U+0020 except tab, newline and
/// carriage return, and the noncharacters U+FFFE and U+FFFF.
fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            // XML 1.0 forbids most control characters.
            c if (c as u32) < 0x20 && !matches!(c, '\n' | '\r' | '\t') => {}
            '\u{FFFE}' | '\u{FFFF}' => {}
            c => o.push(c),
        }
    }

    o
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test report of `ms` wall time, `paused` of it waiting for a person.
    pub(super) fn test(name: &str, outcome: Outcome, ms: f64, paused: f64) -> TestReport {
        TestReport {
            name: name.into(),
            id: name.into(),
            outcome,
            duration_ms: ms,
            paused_ms: paused,
            teardown_errors: vec![],
            steps: vec![],
        }
    }

    /// A passed test of `ms`.
    pub(super) fn ok(name: &str, ms: f64) -> TestReport {
        test(name, Outcome::Passed, ms, 0.0)
    }

    /// A suite report holding `tests`.
    pub(super) fn suite(name: &str, tests: Vec<TestReport>) -> SuiteReport {
        SuiteReport {
            suite: name.into(),
            tests,
            setup_error: None,
            setup_chain: vec![],
            teardown_errors: vec![],
            drift: vec![],
            notes: vec![],
            duration_ms: 0.0,
            not_run: false,
        }
    }

    /// A drift report of contract `billing` against the live spec with one
    /// breaking finding and one warning.
    pub(super) fn breaking_drift() -> DriftReport {
        let finding = |severity, message: &str| crate::contract::Finding {
            severity,
            operation: "getInvoice".into(),
            location: "response 200.total".into(),
            message: message.into(),
        };
        DriftReport {
            contract: "billing".into(),
            target: crate::contract::LIVE.into(),
            pinned_version: "1".into(),
            live_version: "2".into(),
            source: "live".into(),
            scope: "all".into(),
            findings: vec![
                finding(Severity::Breaking, "property removed"),
                finding(Severity::Warning, "format changed"),
            ],
        }
    }

    /// Breaking drift is a `<failure>` only when it failed the suite; with
    /// the drift check off it is reported as output, and the suite passes.
    #[test]
    fn breaking_drift_fails_junit_only_when_it_failed_the_suite() {
        let mut unchecked = suite("a", vec![ok("t", 1.0)]);
        unchecked.drift.push(breaking_drift());
        let xml = junit_xml(std::slice::from_ref(&unchecked));
        assert!(!xml.contains("<failure"), "{xml}");
        assert!(
            xml.contains("getInvoice @ response 200.total: property removed"),
            "{xml}"
        );

        let mut failed = unchecked.clone();
        failed.set_setup_error(&anyhow::anyhow!(
            crate::runner::drift_failure(&failed.drift).unwrap()
        ));
        let xml = junit_xml(&[failed]);
        assert!(xml.contains("<failure type=\"ContractDrift\""), "{xml}");

        let mut other = unchecked;
        other.set_setup_error(&anyhow::anyhow!("fixture db failed"));
        let xml = junit_xml(&[other]);
        assert!(!xml.contains("ContractDrift"), "{xml}");
    }

    /// The noncharacters U+FFFE and U+FFFF are not XML 1.0 and are dropped.
    #[test]
    fn xml_escape_drops_noncharacters() {
        assert_eq!(esc("a\u{FFFE}b\u{FFFF}c\u{1}<"), "abc&lt;");
    }

    /// The summary of `suites`.
    fn summary(suites: &[SuiteReport]) -> RunSummary {
        RunSummary::from(suites)
    }

    /// Without tests there is no mean, no spread and nothing slow.
    #[test]
    fn no_tests_have_no_figures() {
        let s = summary(&[suite("a", vec![])]);
        assert_eq!((s.mean_ms, s.std_dev_ms), (None, None));
        assert_eq!(s.slowest, []);
        assert_eq!(
            s.render(0.0, false, false),
            "Summary: 0 tests (0 passed, 0 failed, 0 skipped) in 0 ms\n"
        );
    }

    /// One test has a mean but no standard deviation, and prints no `±`.
    #[test]
    fn one_test_has_no_spread() {
        let s = summary(&[suite("a", vec![ok("t", 40.0)])]);
        assert_eq!((s.mean_ms, s.std_dev_ms), (Some(40.0), None));
        assert!(s.render(40.0, false, false).contains("  per test: 40 ms\n"));
    }

    /// The population standard deviation divides by n, not n - 1.
    #[test]
    fn mean_and_population_std_dev() {
        let times = [2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0];
        let tests = times.iter().map(|&ms| ok("t", ms)).collect();
        let s = summary(&[suite("a", tests)]);
        assert_eq!((s.mean_ms, s.std_dev_ms), (Some(5.0), Some(2.0)));
        assert_eq!(s.test_ms, 40.0);
    }

    /// Skipped tests count, but in no time; failed tests and tests with a
    /// failed cleanup ran, so their time counts.
    #[test]
    fn skipped_tests_have_no_time() {
        let mut dirty = ok("dirty", 30.0);
        dirty.teardown_errors.push("cleanup".into());
        let s = summary(&[
            suite(
                "a",
                vec![
                    ok("ok", 10.0),
                    test(
                        "bad",
                        Outcome::Failed {
                            message: "x".into(),
                            chain: vec![],
                        },
                        20.0,
                        0.0,
                    ),
                ],
            ),
            suite(
                "b",
                vec![
                    dirty,
                    test("skip", Outcome::Skipped { reason: "r".into() }, 900.0, 0.0),
                ],
            ),
        ]);
        assert_eq!((s.passed, s.failed, s.skipped), (1, 2, 1));
        assert_eq!(s.mean_ms, Some(20.0));
        assert!(s.slowest.iter().all(|t| t.name != "skip"));
    }

    /// A test waiting for a person ranks by its active time; the wait is
    /// reported apart, also for a test the person skipped at its pause.
    #[test]
    fn paused_time_is_subtracted() {
        let s = summary(&[suite(
            "a",
            vec![
                test("asks", Outcome::Passed, 40_050.0, 40_000.0),
                ok("slow", 300.0),
                test(
                    "skipped at its pause",
                    Outcome::Skipped { reason: "r".into() },
                    1_010.0,
                    1_000.0,
                ),
            ],
        )]);
        assert_eq!(s.slowest[0].name, "slow");
        assert_eq!(s.slowest[1].ms, 50.0);
        assert_eq!((s.test_ms, s.paused_ms), (350.0, 41_000.0));
        assert!(
            s.render(42_000.0, true, false)
                .ends_with("in 42.00 s (tests 350 ms, paused 41.00 s)\n")
        );
    }

    /// At most five tests, slowest first, ties in run order; fewer tests
    /// list them all.
    #[test]
    fn slowest_five_with_ties_in_run_order() {
        let few = summary(&[suite("a", vec![ok("x", 1.0), ok("y", 2.0)])]);
        assert_eq!(
            few.slowest
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["y", "x"]
        );

        let ms = [5.0, 7.0, 7.0, 1.0, 3.0, 7.0, 2.0];
        let names = ["a", "b", "c", "d", "e", "f", "g"];
        let tests = names.iter().zip(ms).map(|(n, ms)| ok(n, ms)).collect();
        let s = summary(&[suite("s", tests)]);
        let order: Vec<_> = s.slowest.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(order, ["b", "c", "f", "a", "e"]);
    }

    /// The full summary: headline, mean ± spread and the numbered slowest
    /// tests; `brief` keeps the headline, `color` paints the counts.
    #[test]
    fn renders_headline_spread_and_slowest() {
        let s = summary(&[
            suite("billing", vec![ok("refund", 2_100.0), ok("create", 100.0)]),
            suite(
                "signup",
                vec![test(
                    "skip",
                    Outcome::Skipped { reason: "r".into() },
                    0.0,
                    0.0,
                )],
            ),
        ]);
        assert_eq!(
            s.render(2_200.0, false, false),
            "Summary: 3 tests (2 passed, 0 failed, 1 skipped) in 2.20 s\n\
             \x20 per test: 1.10 s ± 1.00 s\n\
             \x20 slowest:\n\
             \x20   1.   2.10 s  billing::refund\n\
             \x20   2.   100 ms  billing::create\n"
        );
        assert_eq!(s.render(2_200.0, true, false).lines().count(), 1);

        let colored = s.render(2_200.0, true, true);
        assert!(
            colored.contains("\x1b[32m2 passed\x1b[0m, 0 failed, \x1b[33m1 skipped\x1b[0m"),
            "{colored}"
        );
    }

    /// Durations switch from milliseconds to seconds where `ms` would
    /// print four digits.
    #[test]
    fn durations_switch_to_seconds() {
        assert_eq!(duration(999.4), "999 ms");
        assert_eq!(duration(999.6), "1.00 s");
        assert_eq!(duration(12_400.0), "12.40 s");
    }
}
