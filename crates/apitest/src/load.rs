//! Load testing: reuse functional tests as load scenarios.
//!
//! Each virtual user (VU) gets its own `vu` scope (so `Scope::Vu` fixtures, e.g. a
//! per-user login, run once per VU) and runs the scenario's test in a loop. Every
//! iteration is a fresh `test` scope with the usual setup/teardown.
//!
//! ```mermaid
//! flowchart LR
//!     plan[LoadPlan] --> pre[make_shared + drift check]
//!     pre --> setup[suite fixtures + before_all]
//!     setup --> sc[run_scenario per Scenario]
//!     sc --> vus[VUs via Executor]
//!     vus --> it[iterations: run_test]
//!     it --> m[Metrics]
//!     m --> rep[ScenarioReport + thresholds]
//!     sc --> td[after_all + suite unwind]
//! ```

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use hdrhistogram::Histogram;
use serde::Serialize;

use crate::context::{Ctx, Scope, Shared};
use crate::contract::DriftReport;
use crate::events::{Event, LoadSnapshot};
use crate::report::Outcome;
use crate::runner::{
    CANCELLED, RunConfig, RunFixtures, drift_or_note, make_shared, run_hooks, run_test,
    setup_fixtures, suite_setup,
};
use crate::suite::{HookKind, Suite, TestCase};

pub use crate::events::Stats;

/// How many distinct iteration error messages a scenario keeps as samples.
const MAX_SAMPLE_ERRORS: usize = 5;

/// How often the ramping executor re-evaluates its VU target.
const RAMP_TICK: Duration = Duration::from_millis(50);

/// How often a running scenario sends a [`Event::LoadTick`], with an event
/// sink set. Shorter in this crate's tests, so they stay fast.
const LOAD_TICK: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(1)
};

/// Converts a count or a microsecond latency to `f64` for statistics.
#[expect(
    clippy::cast_precision_loss,
    reason = "request counts and microsecond latencies (histogram max: one hour) stay far below 2^52, so the conversion is exact"
)]
fn as_f64(n: u64) -> f64 {
    n as f64
}

/// Latency (in microseconds) of `d`, clamped to the histogram's lowest bound of 1 µs.
fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX).max(1)
}

/// Latency and error counters for one scenario.
///
/// Shared by every VU of the scenario (and by the HTTP layer through the scenario
/// context), so all counters are atomics or behind a mutex. Latencies are recorded
/// in microseconds and reported in milliseconds.
pub struct Metrics {
    /// Latency histogram of single HTTP requests, in microseconds (1 µs to 1 h, 3 significant digits).
    http: Mutex<Histogram<u64>>,
    /// Number of HTTP requests sent.
    http_count: AtomicU64,
    /// Number of HTTP requests that failed (transport error or a 5xx status).
    http_failed: AtomicU64,
    /// Latency histogram of whole test iterations, in microseconds.
    iter: Mutex<Histogram<u64>>,
    /// Number of iterations run.
    iter_count: AtomicU64,
    /// Number of iterations that failed or whose cleanup failed.
    iter_failed: AtomicU64,
    /// Up to [`MAX_SAMPLE_ERRORS`] distinct iteration error messages, in first-seen order.
    errors: Mutex<Vec<String>>,
    /// Number of VUs whose VU fixtures failed to set up. Such a VU runs no
    /// iteration, so it is not counted as one.
    vu_setup_failed: AtomicU64,
    /// The error of the first failed VU setup; `None` while none failed.
    vu_setup_error: Mutex<Option<String>>,
}

impl Metrics {
    /// Empty counters with histograms tracking 1 µs to one hour at 3 significant digits.
    fn new() -> Self {
        let h = || Histogram::new_with_bounds(1, 3_600_000_000, 3).expect("histogram bounds");

        Metrics {
            http: Mutex::new(h()),
            http_count: AtomicU64::new(0),
            http_failed: AtomicU64::new(0),
            iter: Mutex::new(h()),
            iter_count: AtomicU64::new(0),
            iter_failed: AtomicU64::new(0),
            errors: Mutex::default(),
            vu_setup_failed: AtomicU64::new(0),
            vu_setup_error: Mutex::default(),
        }
    }

    /// Records a VU whose VU fixtures failed to set up with `err`.
    fn record_vu_setup_failure(&self, err: String) {
        self.vu_setup_failed.fetch_add(1, Ordering::Relaxed);
        self.vu_setup_error.lock().unwrap().get_or_insert(err);
    }

    /// One line on the failed VU setups with the first error; `None` if
    /// every VU set up.
    fn vu_setup_summary(&self) -> Option<String> {
        let first = self.vu_setup_error.lock().unwrap().clone()?;
        let n = self.vu_setup_failed.load(Ordering::Relaxed);
        let plural = if n == 1 { "" } else { "s" };

        Some(format!("{n} VU setup{plural} failed, first: {first}"))
    }

    /// Records one HTTP request that took `d`; `failed` marks transport errors and 5xx responses.
    ///
    /// Latencies above the histogram's one-hour bound are counted but not recorded.
    pub(crate) fn record_http(&self, d: Duration, failed: bool) {
        self.http_count.fetch_add(1, Ordering::Relaxed);
        if failed {
            self.http_failed.fetch_add(1, Ordering::Relaxed);
        }

        let _ = self.http.lock().unwrap().record(micros(d));
    }

    /// Records one iteration that took `d`; `err` is its error message, if it failed.
    ///
    /// Keeps the error as a sample if fewer than [`MAX_SAMPLE_ERRORS`] distinct ones
    /// were seen so far.
    fn record_iter(&self, d: Duration, err: Option<String>) {
        self.iter_count.fetch_add(1, Ordering::Relaxed);
        if let Some(e) = err {
            self.iter_failed.fetch_add(1, Ordering::Relaxed);
            let mut errs = self.errors.lock().unwrap();
            if errs.len() < MAX_SAMPLE_ERRORS && !errs.contains(&e) {
                errs.push(e);
            }
        }

        let _ = self.iter.lock().unwrap().record(micros(d));
    }

    /// HTTP and iteration statistics, with rates computed over the wall-clock time `wall`.
    fn summary(&self, wall: Duration) -> (Stats, Stats) {
        let http = Stats::from_histogram(
            &self.http.lock().unwrap(),
            self.http_count.load(Ordering::Relaxed),
            self.http_failed.load(Ordering::Relaxed),
            wall,
        );
        let iterations = Stats::from_histogram(
            &self.iter.lock().unwrap(),
            self.iter_count.load(Ordering::Relaxed),
            self.iter_failed.load(Ordering::Relaxed),
            wall,
        );

        (http, iterations)
    }

    /// A copy of the sampled iteration error messages.
    fn sample_errors(&self) -> Vec<String> {
        self.errors.lock().unwrap().clone()
    }

    /// The counters so far of scenario `scenario`, which started `elapsed` ago.
    fn snapshot(&self, scenario: &str, elapsed: Duration) -> LoadSnapshot {
        let (http, iterations) = self.summary(elapsed);
        snapshot(scenario, elapsed, http, iterations, self.sample_errors())
    }
}

/// A [`LoadSnapshot`] of scenario `scenario` after `elapsed`, from its statistics.
fn snapshot(
    scenario: &str,
    elapsed: Duration,
    http: Stats,
    iterations: Stats,
    errors: Vec<String>,
) -> LoadSnapshot {
    LoadSnapshot {
        elapsed_ms: elapsed.as_secs_f64() * 1000.0,
        requests: http.count,
        failed_requests: http.failed,
        iterations: iterations.count,
        failed_iterations: iterations.failed,
        scenario: scenario.to_string(),
        http_stats: http,
        iteration_stats: iterations,
        errors,
        cancelled: false,
    }
}

impl Stats {
    /// Builds statistics from a microsecond histogram, `count` events of which
    /// `failed` failed, observed over the wall-clock time `wall`.
    fn from_histogram(h: &Histogram<u64>, count: u64, failed: u64, wall: Duration) -> Self {
        let ms = |micros: u64| as_f64(micros) / 1000.0;

        Stats {
            count,
            failed,
            error_rate: if count == 0 {
                0.0
            } else {
                as_f64(failed) / as_f64(count)
            },
            rate_per_s: as_f64(count) / wall.as_secs_f64().max(1e-9),
            mean_ms: h.mean() / 1000.0,
            p50_ms: ms(h.value_at_quantile(0.50)),
            p90_ms: ms(h.value_at_quantile(0.90)),
            p95_ms: ms(h.value_at_quantile(0.95)),
            p99_ms: ms(h.value_at_quantile(0.99)),
            max_ms: ms(h.max()),
        }
    }

    /// Looks up a metric by its threshold name (`p95`, `error_rate`, `rps`, ...).
    ///
    /// Latencies come back in milliseconds, rates per second, counts as plain numbers.
    /// `None` for unknown names.
    fn metric(&self, name: &str) -> Option<f64> {
        Some(match name {
            "count" => as_f64(self.count),
            "failed" => as_f64(self.failed),
            "error_rate" => self.error_rate,
            "rate" | "rps" => self.rate_per_s,
            "mean" | "avg" => self.mean_ms,
            "p50" | "med" => self.p50_ms,
            "p90" => self.p90_ms,
            "p95" => self.p95_ms,
            "p99" => self.p99_ms,
            "max" => self.max_ms,
            _ => return None,
        })
    }
}

/// One ramp stage: move linearly to `target` VUs over `duration`.
#[derive(Debug, Clone, Copy)]
pub struct Stage {
    /// Time the ramp from the previous stage's target to `target` takes.
    pub duration: Duration,
    /// VU count reached at the end of the stage.
    pub target: usize,
}

/// How a scenario schedules its virtual users.
#[derive(Debug, Clone)]
pub enum Executor {
    /// `vus` VUs loop for `duration`.
    ConstantVus {
        /// Number of concurrent VUs.
        vus: usize,
        /// How long the VUs keep starting new iterations.
        duration: Duration,
    },
    /// `vus` VUs share a total of `iterations`.
    Iterations {
        /// Number of concurrent VUs.
        vus: usize,
        /// Total iterations across all VUs.
        iterations: u64,
    },
    /// VU count follows the stages, starting from 0.
    RampingVus {
        /// Stages in execution order.
        stages: Vec<Stage>,
    },
}

impl Executor {
    /// Highest number of VUs this executor runs at once; `0` for a ramp
    /// without stages.
    #[must_use]
    pub fn max_vus(&self) -> usize {
        match self {
            Executor::ConstantVus { vus, .. } | Executor::Iterations { vus, .. } => *vus,
            Executor::RampingVus { stages } => stages.iter().map(|s| s.target).max().unwrap_or(0),
        }
    }
}

/// `metric op value`, e.g. `http.p95 < 300ms`, `iterations.error_rate <= 0.01`, `http.rps > 50`.
///
/// Time values are compared in milliseconds, percentages as fractions (`2%` is `0.02`).
#[derive(Debug, Clone, Serialize)]
pub struct Threshold {
    /// The expression as written, used in reports.
    pub expr: String,
    /// Normalized metric group: `http` or `iterations`.
    group: String,
    /// Metric name inside the group, as understood by [`Stats::metric`].
    metric: String,
    /// One of `<`, `<=`, `>`, `>=`, `==`.
    op: String,
    /// Right-hand side, normalized by [`parse_quantity`].
    value: f64,
}

impl Threshold {
    /// Parses a threshold expression such as `http.p95 < 300ms`.
    ///
    /// The group may be written `http`/`http_req` or `iter`/`iteration`/`iterations`.
    /// The metric name is only checked when the threshold is evaluated.
    ///
    /// # Errors
    ///
    /// Fails if the expression has no comparison operator, the left side is not
    /// `group.metric`, the group is unknown, or the right side is not a valid quantity
    /// (see [`parse_quantity`]).
    pub fn parse(expr: &str) -> Result<Threshold> {
        let (idx, op) = find_operator(expr)?;
        let (lhs, rhs) = (expr[..idx].trim(), expr[idx + op.len()..].trim());
        let (group, metric) = lhs.split_once('.').ok_or_else(|| {
            anyhow!("threshold metric '{lhs}' must look like http.p95 or iterations.error_rate")
        })?;
        let group = match group {
            "http" | "http_req" => "http",
            "iter" | "iteration" | "iterations" => "iterations",
            g => bail!("unknown metric group '{g}' (http | iterations)"),
        };
        let value = parse_quantity(rhs)?;

        Ok(Threshold {
            expr: expr.to_string(),
            group: group.into(),
            metric: metric.into(),
            op: op.into(),
            value,
        })
    }

    /// Evaluates the threshold against the statistics of a scenario, such
    /// as those of a [`LoadSnapshot`] while it runs. An unknown metric
    /// fails with an `actual` of `NaN`, as in the report.
    #[must_use]
    pub fn check(&self, http: &Stats, iterations: &Stats) -> ThresholdResult {
        let (actual, passed) = self.eval(http, iterations).unwrap_or((f64::NAN, false));
        ThresholdResult {
            expr: self.expr.clone(),
            actual,
            passed,
        }
    }

    /// Evaluates the threshold; returns the actual metric value and whether it passed.
    ///
    /// `==` compares within `f64::EPSILON`.
    fn eval(&self, http: &Stats, iter: &Stats) -> Result<(f64, bool)> {
        let stats = if self.group == "http" { http } else { iter };
        let actual = stats.metric(&self.metric).ok_or_else(|| {
            anyhow!(
                "unknown metric '{}' in threshold '{}'",
                self.metric,
                self.expr
            )
        })?;
        let ok = match self.op.as_str() {
            "<" => actual < self.value,
            "<=" => actual <= self.value,
            ">" => actual > self.value,
            ">=" => actual >= self.value,
            _ => (actual - self.value).abs() < f64::EPSILON,
        };

        Ok((actual, ok))
    }
}

/// Finds the leftmost comparison operator in `expr`, preferring `<=` over `<` at the
/// same position. Returns its byte index and the operator.
fn find_operator(expr: &str) -> Result<(usize, &'static str)> {
    let ops = ["<=", ">=", "<", ">", "=="];

    ops.iter()
        .filter_map(|op| expr.find(op).map(|i| (i, *op)))
        .min_by_key(|(i, op)| (*i, std::cmp::Reverse(op.len())))
        .ok_or_else(|| anyhow!("threshold '{expr}' has no comparison operator"))
}

/// Parses `300ms`, `1.5s`, `2%`, `0.01`, `50`. Times are returned in ms.
///
/// Suffixes: `ms` (milliseconds), `s` (seconds), `m` (minutes), `%` (percent, returned
/// as a fraction). Without a suffix the number is returned unchanged.
///
/// # Errors
///
/// Fails if the part before the suffix is not a valid `f64`.
pub fn parse_quantity(s: &str) -> Result<f64> {
    let s = s.trim();
    let num = |t: &str| {
        t.trim()
            .parse::<f64>()
            .map_err(|_| anyhow!("invalid number '{t}'"))
    };

    Ok(if let Some(v) = s.strip_suffix("ms") {
        num(v)?
    } else if let Some(v) = s.strip_suffix('s') {
        num(v)? * 1000.0
    } else if let Some(v) = s.strip_suffix('m') {
        num(v)? * 60_000.0
    } else if let Some(v) = s.strip_suffix('%') {
        num(v)? / 100.0
    } else {
        num(s)?
    })
}

/// Parses `30s`, `500ms`, `2m` into a duration. A bare number counts as milliseconds.
///
/// # Errors
///
/// Fails if `s` is not a valid quantity (see [`parse_quantity`]), is a
/// percentage, or is negative, not finite, or too large for a [`Duration`].
pub fn parse_duration(s: &str) -> Result<Duration> {
    if s.trim().ends_with('%') {
        bail!("invalid duration '{s}': a percentage is not a time (expected e.g. 500ms, 30s, 2m)");
    }

    Duration::try_from_secs_f64(parse_quantity(s)? / 1000.0)
        .map_err(|_| anyhow!("invalid duration '{s}' (expected e.g. 500ms, 30s, 2m)"))
}

/// One load scenario: a functional test driven by an executor, plus pass criteria.
#[derive(Debug, Clone)]
pub struct Scenario {
    /// Name shown in reports; defaults to the test name.
    pub name: String,
    /// Name of the suite test every iteration runs.
    pub test: String,
    /// How VUs are scheduled.
    pub executor: Executor,
    /// Pass criteria specific to this scenario (in addition to [`LoadPlan::thresholds`]).
    pub thresholds: Vec<Threshold>,
}

impl Scenario {
    /// A scenario named after `test`, without thresholds.
    #[must_use]
    pub fn new(test: &str, executor: Executor) -> Self {
        Scenario {
            name: test.to_string(),
            test: test.to_string(),
            executor,
            thresholds: vec![],
        }
    }

    /// Adds a threshold, e.g. `.threshold("http.p95 < 300ms")?`.
    ///
    /// # Errors
    ///
    /// Fails if `expr` is not a valid threshold (see [`Threshold::parse`]).
    pub fn threshold(mut self, expr: &str) -> Result<Self> {
        self.thresholds.push(Threshold::parse(expr)?);
        Ok(self)
    }
}

/// A suite plus the scenarios to run against it.
pub struct LoadPlan {
    /// Suite providing the tests, fixtures and hooks.
    pub suite: Suite,
    /// Scenarios, run one after another in this order.
    pub scenarios: Vec<Scenario>,
    /// Thresholds applied to every scenario.
    pub thresholds: Vec<Threshold>,
}

impl LoadPlan {
    /// A plan without scenarios or thresholds.
    #[must_use]
    pub fn new(suite: Suite) -> Self {
        LoadPlan {
            suite,
            scenarios: vec![],
            thresholds: vec![],
        }
    }

    /// Appends a scenario.
    #[must_use]
    pub fn scenario(mut self, s: Scenario) -> Self {
        self.scenarios.push(s);
        self
    }

    /// Adds a threshold that applies to every scenario.
    ///
    /// # Errors
    ///
    /// Fails if `expr` is not a valid threshold (see [`Threshold::parse`]).
    pub fn threshold(mut self, expr: &str) -> Result<Self> {
        self.thresholds.push(Threshold::parse(expr)?);
        Ok(self)
    }
}

/// Outcome of one threshold after a scenario finished.
#[derive(Debug, Clone, Serialize)]
pub struct ThresholdResult {
    /// The expression as written.
    pub expr: String,
    /// Measured value (ms for latencies); `NaN` if the metric name was unknown.
    pub actual: f64,
    /// Whether the threshold held. Always `false` for unknown metrics.
    pub passed: bool,
}

/// Results of one scenario.
#[derive(Debug, Clone, Serialize)]
pub struct ScenarioReport {
    /// Scenario name.
    pub name: String,
    /// Name of the test the scenario ran.
    pub test: String,
    /// Wall-clock duration in milliseconds, including VU setup and teardown.
    pub duration_ms: f64,
    /// Statistics of single HTTP requests.
    pub http: Stats,
    /// Statistics of whole test iterations.
    pub iterations: Stats,
    /// Up to five distinct iteration error messages.
    pub sample_errors: Vec<String>,
    /// Results of the plan-wide thresholds followed by the scenario's own.
    pub thresholds: Vec<ThresholdResult>,
}

/// Results of a whole load run.
#[derive(Debug, Clone, Serialize)]
pub struct LoadReport {
    /// Suite name.
    pub suite: String,
    /// Drift-check results, one per contract and selected drift target it has a spec for.
    pub drift: Vec<DriftReport>,
    /// Why the run stopped before or between scenarios, if it did.
    pub setup_error: Option<String>,
    /// What the run did not check, e.g. the drift when the contract check
    /// failed with [`RunConfig::check_drift`] off. A note never fails the
    /// run. Not serialized when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Why no scenario ran: a variable the suite needs is missing
    /// ([`RunConfig::suite_unmet`]). Such a run did not pass. Not serialized
    /// when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// Failures of cleanups, VU tasks, VU setups and `after_all` hooks.
    pub teardown_errors: Vec<String>,
    /// One report per scenario that ran, in plan order.
    pub scenarios: Vec<ScenarioReport>,
    /// Whether [`RunConfig::cancel`] stopped the scenarios early; the
    /// statistics then cover only what ran. Not serialized when `false`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

impl LoadReport {
    /// Masks secrets and redaction patterns in every text of the report.
    /// [`run_load`] does this before it returns.
    pub fn redact(&mut self, r: &crate::redact::Redactor) {
        r.redact_in_place(&mut self.suite);
        self.drift.iter_mut().for_each(|d| d.redact(r));
        let texts = self.setup_error.iter_mut().chain(&mut self.skipped);
        for e in texts.chain(&mut self.notes) {
            r.redact_in_place(e);
        }

        self.teardown_errors
            .iter_mut()
            .for_each(|e| r.redact_in_place(e));
        for s in &mut self.scenarios {
            r.redact_in_place(&mut s.name);
            r.redact_in_place(&mut s.test);
            s.sample_errors
                .iter_mut()
                .for_each(|e| r.redact_in_place(e));
            s.thresholds
                .iter_mut()
                .for_each(|t| r.redact_in_place(&mut t.expr));
        }
    }

    /// `true` if the scenarios ran, setup and teardown succeeded and every
    /// threshold held. A [cancelled](Self::cancelled) run can pass on what it
    /// measured; a [skipped](Self::skipped) one measured nothing and does not.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.skipped.is_none()
            && self.setup_error.is_none()
            && self.teardown_errors.is_empty()
            && self
                .scenarios
                .iter()
                .all(|s| s.thresholds.iter().all(|t| t.passed))
    }

    /// Human-readable summary: drift, per-scenario statistics, thresholds,
    /// and the verdict `PASSED`, `FAILED`, `CANCELLED` or `SKIPPED`.
    #[must_use]
    pub fn render(&self) -> String {
        use std::fmt::Write;

        let mut s = String::new();
        let _ = writeln!(s, "load {}", self.suite);
        for d in &self.drift {
            let verdict = if d.is_breaking() {
                "BREAKING"
            } else {
                "compatible"
            };
            let _ = writeln!(
                s,
                "  contract {}: pinned v{} vs {} v{} → {verdict}",
                d.contract, d.pinned_version, d.target, d.live_version,
            );
        }

        for n in &self.notes {
            let _ = writeln!(s, "  ! {n}");
        }

        if let Some(e) = &self.setup_error {
            let _ = writeln!(s, "  ✗ setup failed: {e}");
        }

        if let Some(reason) = &self.skipped {
            let _ = writeln!(s, "  - skipped: {reason}");
        }

        for sc in &self.scenarios {
            render_scenario(&mut s, sc);
        }

        for e in &self.teardown_errors {
            let _ = writeln!(s, "  ✗ teardown: {e}");
        }

        let verdict = match (self.cancelled, self.passed()) {
            _ if self.skipped.is_some() => "SKIPPED",
            (true, _) => "CANCELLED",
            (false, true) => "PASSED",
            (false, false) => "FAILED",
        };
        let _ = writeln!(s, "  {verdict}");
        s
    }
}

/// Appends a scenario's header, statistics, error samples and thresholds to `s`.
fn render_scenario(s: &mut String, sc: &ScenarioReport) {
    use std::fmt::Write;

    let _ = writeln!(
        s,
        "  scenario {} (test '{}', {:.1}s)",
        sc.name,
        sc.test,
        sc.duration_ms / 1000.0
    );
    for (label, st) in [("http", &sc.http), ("iterations", &sc.iterations)] {
        let _ = writeln!(
            s,
            "    {label:<10} n={:<7} failed={:<5} rate={:>8.1}/s  avg={:>7.2}ms p50={:>7.2}ms p90={:>7.2}ms p95={:>7.2}ms p99={:>7.2}ms max={:>7.2}ms",
            st.count,
            st.failed,
            st.rate_per_s,
            st.mean_ms,
            st.p50_ms,
            st.p90_ms,
            st.p95_ms,
            st.p99_ms,
            st.max_ms
        );
    }

    for e in &sc.sample_errors {
        let _ = writeln!(s, "    error sample: {e}");
    }

    for t in &sc.thresholds {
        let _ = writeln!(
            s,
            "    {} {}  (actual {:.3})",
            if t.passed { "✓" } else { "✗" },
            t.expr,
            t.actual
        );
    }
}

/// Runs a load plan. Contract validation is sampled (see [`RunConfig::validate_every`]).
///
/// Never fails: problems end up in [`LoadReport::setup_error`] and
/// [`LoadReport::teardown_errors`]. `after_all` hooks and suite cleanups run whenever
/// the suite scope was created, even if setup failed. Secrets and redaction
/// patterns ([`RunConfig::redactor`]) are masked in the report. A suite that
/// misses a variable it needs runs nothing and is [`LoadReport::skipped`].
pub async fn run_load(plan: &LoadPlan, cfg: &RunConfig) -> LoadReport {
    let mut report = run_load_unmasked(plan, cfg).await;
    report.redact(&cfg.redactor);
    report
}

/// [`run_load`] before masking.
async fn run_load_unmasked(plan: &LoadPlan, cfg: &RunConfig) -> LoadReport {
    let suite = Arc::new(plan.suite.clone());
    let mut report = LoadReport {
        suite: suite.name.clone(),
        drift: vec![],
        notes: vec![],
        setup_error: None,
        skipped: cfg.suite_unmet(&suite),
        teardown_errors: vec![],
        scenarios: vec![],
        cancelled: false,
    };
    if report.skipped.is_some() {
        return report;
    }

    if let Some(error) = interactive_scenario(plan) {
        report.setup_error = Some(error);
        return report;
    }

    let shared = match preflight(&suite, cfg, &mut report).await {
        Ok(shared) => shared,
        Err(e) => {
            report.setup_error = Some(e);
            return report;
        }
    };

    let run = match RunFixtures::setup(std::slice::from_ref(&*suite), cfg).await {
        Ok(run) => run,
        Err(e) => {
            report.setup_error = Some(format!("{e:#}"));
            return report;
        }
    };

    run_with_fixtures(plan, &suite, shared, &run, &mut report).await;
    report.teardown_errors.extend(run.teardown().await);
    report
}

/// Sets up the suite on a run frame that holds the values of `run`, runs
/// the scenarios, then runs the `after_all` hooks and the suite's cleanups.
async fn run_with_fixtures(
    plan: &LoadPlan,
    suite: &Arc<Suite>,
    shared: Arc<Shared>,
    run: &RunFixtures,
    report: &mut LoadReport,
) {
    let root = Ctx::root(shared);
    let scx = root.child(Scope::Suite, suite.name.clone());
    for (n, v) in &suite.headers {
        scx.default_header(n.clone(), v.clone());
    }

    let setup = match run.apply(&root) {
        Ok(()) => suite_setup(suite, &scx).await,
        Err(e) => Err(e),
    };
    match setup {
        Err(e) => report.setup_error = Some(format!("{e:#}")),
        Ok(()) => run_scenarios(plan, suite, &scx, report).await,
    }
    // Before the teardowns, and not `is_cancelled`: a cancel that came after
    // the last iteration cut nothing short.
    report.cancelled = scx.config().cancel.cut_short();

    report
        .teardown_errors
        .extend(run_hooks(suite, &scx, HookKind::AfterAll).await);
    report.teardown_errors.extend(scx.unwind().await);
}

/// The error for the first scenario whose test is interactive: a load run
/// cannot pause for a person, so it refuses to start.
fn interactive_scenario(plan: &LoadPlan) -> Option<String> {
    plan.scenarios.iter().find_map(|sc| {
        let test = plan.suite.tests.iter().find(|t| t.name == sc.test)?;
        test.opts.interactive.then(|| {
            format!(
                "scenario '{}': test '{}' is interactive; load runs cannot pause for a person",
                sc.name, sc.test
            )
        })
    })
}

/// Builds the shared run state and checks contract drift, storing the drift
/// results in `report`, or a note if the check failed while it is off.
///
/// Returns the setup error message if the client cannot be built, or (with
/// [`RunConfig::check_drift`]) the drift check fails or a contract drifted
/// incompatibly.
async fn preflight(
    suite: &Suite,
    cfg: &RunConfig,
    report: &mut LoadReport,
) -> Result<Arc<Shared>, String> {
    let shared = make_shared(suite, cfg).map_err(|e| format!("{e:#}"))?;
    match drift_or_note(suite, cfg)
        .await
        .map_err(|e| format!("{e:#}"))?
    {
        Ok(drift) => report.drift = drift,
        Err(note) => {
            report.notes.push(note);
            return Ok(shared);
        }
    }

    if cfg.check_drift
        && let Some(error) = crate::runner::drift_failure(&report.drift)
    {
        return Err(error);
    }

    Ok(shared)
}

/// Runs the plan's scenarios in order; stops at the first scenario naming an
/// unknown test, and once the run is cancelled (which cuts the run short).
async fn run_scenarios(plan: &LoadPlan, suite: &Arc<Suite>, scx: &Ctx, report: &mut LoadReport) {
    for scenario in &plan.scenarios {
        if scx.config().cancel.is_cancelled() {
            scx.config().cancel.mark_cut_short();
            break;
        }

        let Some(idx) = suite.tests.iter().position(|t| t.name == scenario.test) else {
            report.setup_error = Some(format!(
                "scenario '{}': no test named '{}'",
                scenario.name, scenario.test
            ));
            break;
        };
        let thresholds: Vec<&Threshold> =
            plan.thresholds.iter().chain(&scenario.thresholds).collect();
        let (sr, errs) = run_scenario(suite, scx, scenario, idx, &thresholds).await;
        report.teardown_errors.extend(errs);
        report.scenarios.push(sr);
    }
}

/// A running VU task and its stop flag.
struct VuHandle {
    /// Set to ask the VU to finish its current iteration and exit.
    stop: Arc<AtomicBool>,
    /// The VU's task; resolves to its cleanup errors.
    task: tokio::task::JoinHandle<Vec<String>>,
}

impl VuHandle {
    /// `true` until the VU was asked to stop or ended by itself, e.g.
    /// because its VU setup failed.
    fn is_active(&self) -> bool {
        !self.stop.load(Ordering::Relaxed) && !self.task.is_finished()
    }

    /// Asks the VU to stop after its current iteration.
    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Everything a VU of one scenario needs; cloned into each VU task.
#[derive(Clone)]
struct VuShared {
    /// The suite the test belongs to.
    suite: Arc<Suite>,
    /// Scenario scope; each VU creates its `vu` scope below it.
    scenario: Ctx,
    /// Index of the scenario's test in [`Suite::tests`].
    test_idx: usize,
    /// Remaining iterations shared by all VUs (`Iterations` executor only).
    budget: Option<Arc<AtomicU64>>,
    /// The scenario's counters.
    metrics: Arc<Metrics>,
}

impl VuShared {
    /// Starts VU number `id`; it stops by itself at `deadline`, if given.
    fn spawn(&self, id: usize, deadline: Option<Instant>) -> VuHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(vu_loop(self.clone(), id, stop.clone(), deadline));

        VuHandle { stop, task }
    }
}

/// Runs one scenario and returns its report plus cleanup errors. With an
/// event sink set, it sends a [`Event::LoadTick`] every [`LOAD_TICK`] and a
/// last one with the report's statistics, marked if the cancel stopped it.
async fn run_scenario(
    suite: &Arc<Suite>,
    scx: &Ctx,
    sc: &Scenario,
    test_idx: usize,
    thresholds: &[&Threshold],
) -> (ScenarioReport, Vec<String>) {
    let metrics = Arc::new(Metrics::new());
    let scenario_cx = scx.child_metrics(&sc.name, metrics.clone());
    let started = Instant::now();
    let budget = match &sc.executor {
        Executor::Iterations { iterations, .. } => Some(Arc::new(AtomicU64::new(*iterations))),
        _ => None,
    };
    let shared = VuShared {
        suite: suite.clone(),
        scenario: scenario_cx.clone(),
        test_idx,
        budget,
        metrics: metrics.clone(),
    };

    let ticker = scx.config().events.is_some().then(|| {
        tokio::spawn(tick(
            scx.config().clone(),
            Arc::downgrade(&metrics),
            sc.name.clone(),
            started,
        ))
    });

    let (vus, mut teardown_errors) = start_vus(&sc.executor, &shared).await;
    teardown_errors.extend(join_vus(vus).await);
    if let Some(failed) = metrics.vu_setup_summary() {
        teardown_errors.push(format!("scenario '{}': {failed}", sc.name));
    }

    teardown_errors.extend(scenario_cx.unwind().await);

    if let Some(ticker) = ticker {
        ticker.abort();
        // Awaited, so no tick of it can follow the last one.
        let _ = ticker.await;
    }

    let wall = started.elapsed();
    let (http, iterations) = metrics.summary(wall);
    let cancelled = scx.config().cancel.cut_short();
    scx.config().emit(|| {
        let errors = metrics.sample_errors();
        let mut last = snapshot(&sc.name, wall, http.clone(), iterations.clone(), errors);
        last.cancelled = cancelled;
        Event::LoadTick(last)
    });
    let thresholds = evaluate_thresholds(thresholds, &http, &iterations);
    let report = ScenarioReport {
        name: sc.name.clone(),
        test: sc.test.clone(),
        duration_ms: wall.as_secs_f64() * 1000.0,
        http,
        iterations,
        sample_errors: metrics.sample_errors(),
        thresholds,
    };

    (report, teardown_errors)
}

/// Sends a [`Event::LoadTick`] of `metrics` every [`LOAD_TICK`] after
/// `started`, until aborted, or until the scenario and its VUs are gone
/// (a dropped [`run_load`] does not abort it).
async fn tick(cfg: RunConfig, metrics: Weak<Metrics>, scenario: String, started: Instant) {
    let start = tokio::time::Instant::from_std(started) + LOAD_TICK;
    let mut every = tokio::time::interval_at(start, LOAD_TICK);
    loop {
        every.tick().await;
        let Some(metrics) = metrics.upgrade() else {
            return;
        };
        cfg.emit(|| Event::LoadTick(metrics.snapshot(&scenario, started.elapsed())));
    }
}

/// Starts the VUs as the executor prescribes.
///
/// For `RampingVus` this returns only after the last stage, with every VU asked to stop.
/// Also returns the cleanup errors of the VUs that already ended and were joined.
async fn start_vus(executor: &Executor, shared: &VuShared) -> (Vec<VuHandle>, Vec<String>) {
    match executor {
        Executor::ConstantVus { vus, duration } => {
            let deadline = Instant::now() + *duration;
            let vus = (0..*vus).map(|i| shared.spawn(i, Some(deadline)));
            (vus.collect(), vec![])
        }
        Executor::Iterations { vus, .. } => {
            ((0..*vus).map(|i| shared.spawn(i, None)).collect(), vec![])
        }
        Executor::RampingVus { stages } => ramp(stages, shared).await,
    }
}

/// Drives the ramping executor through `stages`, then asks every VU to stop.
/// A cancelled run ends the ramp at once, which cuts the run short.
///
/// Returns the VUs still held and the cleanup errors of the VUs that ended
/// during the ramp and were joined.
async fn ramp(stages: &[Stage], shared: &VuShared) -> (Vec<VuHandle>, Vec<String>) {
    let mut vus = vec![];
    let mut errors = vec![];
    let mut next_id = 0usize;
    let mut from = 0usize;
    for stage in stages {
        let cancel = &shared.scenario.config().cancel;
        if cancel.is_cancelled() {
            cancel.mark_cut_short();
            break;
        }

        ramp_stage(stage, from, (&mut vus, &mut errors), &mut next_id, shared).await;
        from = stage.target;
    }

    for v in &vus {
        v.stop();
    }

    (vus, errors)
}

/// Moves the active VU count linearly from `from` to `stage.target`, re-checking every
/// [`RAMP_TICK`] until the stage's duration elapsed or the run is cancelled.
/// A VU that ended by itself (its VU setup failed) is joined, its cleanup
/// errors go to `errors`, and a new VU replaces it.
async fn ramp_stage(
    stage: &Stage,
    from: usize,
    (vus, errors): (&mut Vec<VuHandle>, &mut Vec<String>),
    next_id: &mut usize,
    shared: &VuShared,
) {
    let stage_start = Instant::now();
    loop {
        errors.extend(reap_finished(vus).await);
        let frac =
            (stage_start.elapsed().as_secs_f64() / stage.duration.as_secs_f64().max(1e-9)).min(1.0);
        adjust_vus(vus, ramp_target(from, stage.target, frac), next_id, shared);
        if frac >= 1.0 {
            break;
        }

        let cancel = &shared.scenario.config().cancel;
        if cancel.is_cancelled() {
            cancel.mark_cut_short();
            break;
        }

        tokio::time::sleep(RAMP_TICK).await;
    }
}

/// VU count at fraction `frac` (`0.0..=1.0`) of the way from `from` to `to`, rounded.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "VU counts are tiny and the interpolated value lies between `from` and `to`, so it is non-negative and fits in usize"
)]
fn ramp_target(from: usize, to: usize, frac: f64) -> usize {
    (from as f64 + (to as f64 - from as f64) * frac).round() as usize
}

/// Spawns new VUs or stops the most recently started active ones until exactly
/// `target` VUs are active.
fn adjust_vus(vus: &mut Vec<VuHandle>, target: usize, next_id: &mut usize, shared: &VuShared) {
    let active = vus.iter().filter(|v| v.is_active()).count();
    if active < target {
        for _ in active..target {
            vus.push(shared.spawn(*next_id, None));
            *next_id += 1;
        }
    } else if active > target {
        for v in vus
            .iter()
            .rev()
            .filter(|v| v.is_active())
            .take(active - target)
        {
            v.stop();
        }
    }
}

/// Removes the VUs that ended by themselves from `vus` and returns their
/// cleanup errors, so a ramp that replaces failed VUs keeps no finished tasks.
async fn reap_finished(vus: &mut Vec<VuHandle>) -> Vec<String> {
    let (done, running) = std::mem::take(vus)
        .into_iter()
        .partition(|v| v.task.is_finished());
    *vus = running;

    join_vus(done).await
}

/// Waits for all VUs and collects their cleanup errors (and panics, as `vu task: ...`).
async fn join_vus(vus: Vec<VuHandle>) -> Vec<String> {
    let mut errors = vec![];
    for v in vus {
        match v.task.await {
            Ok(errs) => errors.extend(errs),
            Err(e) => errors.push(format!("vu task: {e}")),
        }
    }

    errors
}

/// Evaluates every threshold; unknown metrics fail with an `actual` of `NaN`.
fn evaluate_thresholds(
    thresholds: &[&Threshold],
    http: &Stats,
    iterations: &Stats,
) -> Vec<ThresholdResult> {
    thresholds
        .iter()
        .map(|t| t.check(http, iterations))
        .collect()
}

/// Body of one VU: sets up `vu` fixtures, then runs iterations until stopped.
///
/// Stops when asked to, at `deadline`, when the shared iteration budget runs
/// out, or when the run is cancelled; a cancel that keeps the VU from work
/// it had left cuts the run short. A failed VU setup is no iteration: it is
/// counted on its own ([`Metrics::record_vu_setup_failure`]). An iteration
/// or VU setup that the cancel dropped is not recorded: it says nothing about
/// the service. Returns the VU scope's cleanup errors.
async fn vu_loop(
    shared: VuShared,
    id: usize,
    stop: Arc<AtomicBool>,
    deadline: Option<Instant>,
) -> Vec<String> {
    let cancel = shared.scenario.config().cancel.clone();
    if cancel.is_cancelled() {
        cancel.mark_cut_short();
        return vec![];
    }

    let vu = shared.scenario.child_vu(id);
    let mut errors = vec![];
    if let Err(e) = setup_fixtures(&shared.suite, &vu, Scope::Vu).await {
        if cancel.is_cancelled() {
            cancel.mark_cut_short();
        } else {
            shared.metrics.record_vu_setup_failure(format!("{e:#}"));
        }

        errors.extend(vu.unwind().await);
        return errors;
    }

    let test: &TestCase = &shared.suite.tests[shared.test_idx];
    while may_start_iteration(&stop, deadline, shared.budget.as_deref()) {
        if cancel.is_cancelled() {
            cancel.mark_cut_short();
            break;
        }

        let started = Instant::now();
        let (result, cleanup, _steps, _paused) = run_test(&shared.suite, &vu, test).await;
        if matches!(&result, Err(Outcome::Skipped { reason }) if reason == CANCELLED) {
            // Not an iteration result, but a failed cleanup must still show.
            errors.extend(cleanup);
            continue;
        }

        let err = match (result, cleanup.is_empty()) {
            (Err(Outcome::Failed { message, .. }), _) => Some(message),
            (Err(Outcome::Skipped { reason }), _) => Some(reason),
            (Ok(()), false) => Some(cleanup.join("; ")),
            _ => None,
        };
        shared.metrics.record_iter(started.elapsed(), err);
    }

    errors.extend(vu.unwind().await);
    errors
}

/// Whether a VU may start another iteration; takes one unit from `budget` if so.
///
/// The budget is only touched when neither `stop` nor `deadline` ended the VU.
fn may_start_iteration(
    stop: &AtomicBool,
    deadline: Option<Instant>,
    budget: Option<&AtomicU64>,
) -> bool {
    if stop.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d) {
        return false;
    }

    budget.is_none_or(|b| {
        b.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::events::{EventReceiver, EventSink};

    /// A secret the redactor knows, put into iteration errors.
    const SECRET: &str = "tick-s3cr3t";

    /// The `LoadTick`s queued in `rx`, in order.
    fn ticks(rx: &mut EventReceiver) -> Vec<LoadSnapshot> {
        std::iter::from_fn(|| rx.try_recv())
            .filter_map(|e| match e {
                Event::LoadTick(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    /// A service with a `/ok` that answers 200 and a `/fail` that answers 500.
    #[cfg(feature = "axum")]
    async fn server() -> crate::TestServer {
        use axum::http::StatusCode;
        use axum::routing::get;

        let app = axum::Router::new()
            .route("/ok", get(|| async { "ok" }))
            .route("/fail", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }));
        crate::TestServer::axum(app).await.unwrap()
    }

    /// Ticks arrive while a scenario runs, never go back, and the last one
    /// carries exactly the report's statistics and errors, masked.
    #[cfg(feature = "axum")]
    #[tokio::test(flavor = "multi_thread")]
    async fn ticks_arrive_and_add_up_to_the_report() {
        let srv = server().await;
        let n = Arc::new(AtomicUsize::new(0));
        let suite = Suite::new("s").test("t", move |cx| {
            let i = n.fetch_add(1, Ordering::SeqCst);
            async move {
                cx.request("GET", "/ok").expect(200).await?;
                if i.is_multiple_of(4) {
                    cx.request("GET", "/fail").expect(500).await?;
                }

                tokio::time::sleep(Duration::from_millis(5)).await;
                anyhow::ensure!(!i.is_multiple_of(5), "bad {SECRET}");
                Ok(())
            }
        });
        let executor = Executor::ConstantVus {
            vus: 2,
            duration: Duration::from_millis(400),
        };
        let plan = LoadPlan::new(suite).scenario(Scenario::new("t", executor));
        let (sink, mut rx) = EventSink::new();
        let cfg = RunConfig::new(srv.base_url()).quiet(true).events(sink);
        cfg.redactor.secret(SECRET);
        let report = run_load(&plan, &cfg).await;
        let ticks = ticks(&mut rx);

        assert!(ticks.len() >= 3, "{ticks:#?}");
        for pair in ticks.windows(2) {
            assert!(pair[0].elapsed_ms <= pair[1].elapsed_ms);
            assert!(pair[0].requests <= pair[1].requests);
            assert!(pair[0].iterations <= pair[1].iterations);
        }

        let sc = &report.scenarios[0];
        let last = ticks.last().unwrap();
        assert!(sc.http.failed > 0 && sc.iterations.failed > 0, "{sc:#?}");
        assert_eq!(last.scenario, "t");
        assert_eq!(last.http_stats, sc.http);
        assert_eq!(last.iteration_stats, sc.iterations);
        assert_eq!(last.errors, sc.sample_errors);
        assert_eq!(last.elapsed_ms, sc.duration_ms);
        assert_eq!(
            (last.requests, last.failed_requests),
            (sc.http.count, sc.http.failed)
        );
        assert_eq!(
            (last.iterations, last.failed_iterations),
            (sc.iterations.count, sc.iterations.failed)
        );

        let json = serde_json::to_string(&ticks).unwrap();
        assert!(!json.contains(SECRET) && json.contains("bad ***"), "{json}");
    }

    /// A suite whose test `t` never ends on its own and whose cleanup
    /// fails, with a VU fixture whose teardown counts in `torn_down`.
    fn slow_suite(torn_down: &Arc<AtomicUsize>) -> Suite {
        let torn_down = torn_down.clone();
        Suite::new("s")
            .fixture_with_teardown(
                "login",
                Scope::Vu,
                |_cx| async { Ok(1) },
                move |_cx| {
                    let torn_down = torn_down.clone();
                    async move {
                        torn_down.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
            )
            .test("t", |cx| async move {
                cx.defer("undo", |_| async { anyhow::bail!("undo failed") });
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(())
            })
    }

    /// A cancel ends a long constant or ramping scenario at once: the
    /// iterations it dropped don't count as failed, but their failed
    /// cleanups show, every VU's teardown runs, and later scenarios don't
    /// start.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancel_stops_the_scenario_and_its_cleanups_run() {
        let long = Duration::from_secs(60);
        let executors = [
            Executor::ConstantVus {
                vus: 2,
                duration: long,
            },
            Executor::RampingVus {
                stages: vec![
                    Stage {
                        duration: Duration::from_millis(100),
                        target: 2,
                    },
                    Stage {
                        duration: long,
                        target: 2,
                    },
                ],
            },
        ];
        for executor in executors {
            let torn_down = Arc::new(AtomicUsize::new(0));
            let plan = LoadPlan::new(slow_suite(&torn_down))
                .scenario(Scenario::new("t", executor.clone()))
                .scenario(Scenario::new("t", executor.clone()));
            let mut cfg = RunConfig::default().quiet(true);
            cfg.cancel_grace = Duration::ZERO;
            let cancel = cfg.cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                cancel.cancel();
            });

            let started = Instant::now();
            let report = run_load(&plan, &cfg).await;
            assert!(started.elapsed() < Duration::from_secs(10), "{executor:?}");
            assert_eq!(report.scenarios.len(), 1, "{executor:?}");
            let sc = &report.scenarios[0];
            // Both iterations were dropped, so none counts.
            assert_eq!(sc.iterations.count, 0, "{:?}", sc.sample_errors);
            assert_eq!(torn_down.load(Ordering::SeqCst), 2, "{executor:?}");
            let undone = report
                .teardown_errors
                .iter()
                .filter(|e| e.contains("undo failed"));
            assert_eq!(undone.count(), 2, "{:?}", report.teardown_errors);
            assert!(report.cancelled, "{executor:?}");
            assert!(report.render().ends_with("  CANCELLED\n"), "{executor:?}");
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(json["cancelled"], true);
        }
    }

    /// A VU that starts after the cancel sets nothing up and records nothing.
    #[tokio::test]
    async fn a_vu_started_after_the_cancel_does_nothing() {
        let torn_down = Arc::new(AtomicUsize::new(0));
        let plan = LoadPlan::new(slow_suite(&torn_down));
        let cfg = RunConfig::default().quiet(true);
        cfg.cancel.cancel();
        let suite = Arc::new(plan.suite.clone());
        let shared = make_shared(&suite, &cfg).unwrap();
        let metrics = Arc::new(Metrics::new());
        let vu = VuShared {
            suite,
            scenario: Ctx::root(shared).child_metrics("t", metrics.clone()),
            test_idx: 0,
            budget: None,
            metrics: metrics.clone(),
        };

        assert_eq!(vu_loop(vu, 0, Arc::default(), None).await, [""; 0]);
        assert_eq!(metrics.iter_count.load(Ordering::Relaxed), 0);
        assert_eq!(torn_down.load(Ordering::SeqCst), 0);
    }
}
