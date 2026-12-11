//! The Load tab's state: the tests a load run can start, the profile it
//! runs with, and the ticks and report of the current or last load run.

use std::time::{Duration, Instant};

use apitest::events::{Event, LoadSnapshot};
use apitest::load::{Executor, LoadReport, Threshold, ThresholdResult};
use apitest::redact::Redactor;
use apitest::suite::Suite;

/// How the Load tab's runs run, as `apitest load`'s profile flags say.
#[derive(Debug, Clone)]
pub(crate) struct LoadProfile {
    /// How the virtual users are scheduled.
    pub executor: Executor,
    /// The pass criteria every load run is checked against.
    pub thresholds: Vec<Threshold>,
    /// Validate every n-th contract call.
    pub validate_every: u64,
}

impl Default for LoadProfile {
    /// `apitest load`'s defaults: 10 VUs for 10 s, no thresholds, every
    /// 100th contract call validated.
    fn default() -> Self {
        Self {
            executor: Executor::ConstantVus {
                vus: 10,
                duration: Duration::from_secs(10),
            },
            thresholds: vec![],
            validate_every: 100,
        }
    }
}

impl LoadProfile {
    /// `10 VUs for 10 s`, `4 VUs, 200 iterations` or `ramping VUs: 3 stages, up to 20`.
    pub(crate) fn describe(&self) -> String {
        match &self.executor {
            Executor::ConstantVus { vus, duration } => {
                format!("{vus} VUs for {:.1} s", duration.as_secs_f64())
            }
            Executor::Iterations { vus, iterations } => {
                format!("{vus} VUs, {iterations} iterations")
            }
            Executor::RampingVus { stages } => {
                let top = stages.iter().map(|s| s.target).max().unwrap_or(0);
                format!("ramping VUs: {} stages, up to {top}", stages.len())
            }
        }
    }
}

/// A test the Load tab can start as a scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scenario {
    /// Its suite's name.
    pub(crate) suite: String,
    /// The test's name.
    pub(crate) test: String,
    /// `suite::test`, masked, as shown.
    pub(crate) label: String,
    /// Whether the test is interactive, which a load run refuses.
    pub(crate) interactive: bool,
}

/// The current or last load run.
#[derive(Debug)]
pub(crate) struct LoadRun {
    /// The scenario's label.
    pub(crate) label: String,
    /// When it started.
    pub(crate) started: Instant,
    /// When it ended, once it did.
    pub(crate) ended: Option<Instant>,
    /// Its ticks so far, in order.
    pub(crate) ticks: Vec<LoadSnapshot>,
    /// Whether `x` asked it to stop.
    pub(crate) stopping: bool,
    /// How it ended: its report, or the message of the panic that ended it.
    pub(crate) end: Option<Result<LoadReport, String>>,
}

/// The Load tab.
#[derive(Debug, Default)]
pub(crate) struct LoadTab {
    /// Every test of the loaded suites, in suite order.
    pub(crate) scenarios: Vec<Scenario>,
    /// The selected row of `scenarios`.
    pub(crate) row: usize,
    /// How load runs run.
    pub(crate) profile: LoadProfile,
    /// The current or last load run.
    pub(crate) run: Option<LoadRun>,
}

impl LoadTab {
    /// Lists the tests of `suites`, their names masked by `redactor`; the
    /// selection stays on its row where it can.
    pub(crate) fn list(&mut self, suites: &[Suite], redactor: &Redactor) {
        self.scenarios = suites
            .iter()
            .flat_map(|s| {
                s.tests.iter().map(|t| Scenario {
                    suite: s.name.clone(),
                    test: t.name.clone(),
                    label: redactor.redact(&format!("{}::{}", s.name, t.name)),
                    interactive: t.opts.interactive,
                })
            })
            .collect();
        self.row = self.row.min(self.scenarios.len().saturating_sub(1));
    }

    /// Moves the selection by `by` rows, within the list.
    pub(crate) fn select(&mut self, by: isize) {
        let last = self.scenarios.len().saturating_sub(1);
        self.row = self.row.saturating_add_signed(by).min(last);
    }

    /// The selected test, if there is one.
    pub(crate) fn selected(&self) -> Option<&Scenario> {
        self.scenarios.get(self.row)
    }

    /// Whether a load run is in progress.
    pub(crate) fn running(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.end.is_none())
    }

    /// A load run of the selected test started `at`.
    pub(crate) fn started(&mut self, at: Instant) {
        let label = self.selected().map(|s| s.label.clone()).unwrap_or_default();
        self.run = Some(LoadRun {
            label,
            started: at,
            ended: None,
            ticks: vec![],
            stopping: false,
            end: None,
        });
    }

    /// `x` asked the load run to stop.
    pub(crate) fn stopping(&mut self) {
        if let Some(r) = &mut self.run {
            r.stopping = true;
        }
    }

    /// Folds an event of the load run in; only its ticks matter.
    pub(crate) fn on_event(&mut self, event: &Event) {
        if let (Event::LoadTick(s), Some(r)) = (event, &mut self.run) {
            r.ticks.push(s.clone());
        }
    }

    /// The load run ended `at` with `end`.
    pub(crate) fn done(&mut self, end: Result<LoadReport, String>, at: Instant) {
        if let Some(r) = &mut self.run {
            r.end = Some(end);
            r.ended = Some(at);
        }
    }

    /// The latest tick of the load run, if one arrived.
    pub(crate) fn last(&self) -> Option<&LoadSnapshot> {
        self.run.as_ref().and_then(|r| r.ticks.last())
    }

    /// Requests per second in each interval between ticks.
    pub(crate) fn throughput(&self) -> Vec<u64> {
        self.per_interval(|s| s.requests)
    }

    /// The p95 latency of HTTP requests so far at each tick, in µs.
    pub(crate) fn latency(&self) -> Vec<u64> {
        let ticks = self.run.iter().flat_map(|r| &r.ticks);
        ticks.map(|s| whole(s.http_stats.p95_ms * 1000.0)).collect()
    }

    /// `count` per second in each interval between ticks, from 0 at the start.
    fn per_interval(&self, count: impl Fn(&LoadSnapshot) -> u64) -> Vec<u64> {
        let Some(r) = &self.run else {
            return vec![];
        };

        let mut before = (0, 0.0);
        r.ticks
            .iter()
            .map(|s| {
                let (n, ms) = (count(s), s.elapsed_ms);
                let per_s = as_f64(n.saturating_sub(before.0)) * 1000.0 / (ms - before.1).max(1.0);
                before = (n, ms);
                whole(per_s)
            })
            .collect()
    }

    /// The thresholds and how they stand: from the report once the run
    /// ended, until then from the latest tick.
    pub(crate) fn thresholds(&self) -> Vec<ThresholdResult> {
        if let Some(Some(Ok(report))) = self.run.as_ref().map(|r| &r.end) {
            return report
                .scenarios
                .first()
                .map(|s| s.thresholds.clone())
                .unwrap_or_default();
        }

        let Some(s) = self.last() else {
            return vec![];
        };
        let check = |t: &Threshold| t.check(&s.http_stats, &s.iteration_stats);
        self.profile.thresholds.iter().map(check).collect()
    }
}

/// `n` as a float, for rates.
#[expect(
    clippy::cast_precision_loss,
    reason = "request counts stay far below 2^52, so the conversion is exact"
)]
fn as_f64(n: u64) -> f64 {
    n as f64
}

/// `x` rounded to a whole number, for the sparklines; negative values are 0.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rates and microsecond latencies are non-negative and far below u64::MAX"
)]
fn whole(x: f64) -> u64 {
    x.round().max(0.0) as u64
}

#[cfg(test)]
mod tests {
    use apitest::load::Stage;
    use apitest::suite::TestOpts;

    use super::*;

    /// A tick after `ms` with `requests` sent and a p95 of `p95` ms.
    fn tick(ms: f64, requests: u64, p95: f64) -> Event {
        let mut s = LoadSnapshot {
            elapsed_ms: ms,
            requests,
            ..LoadSnapshot::default()
        };
        s.http_stats.p95_ms = p95;
        s.http_stats.count = requests;
        Event::LoadTick(s)
    }

    /// Throughput is per interval, latency as of each tick, and the
    /// thresholds are checked against the latest tick until a report
    /// replaces them.
    #[test]
    fn series_and_thresholds_follow_the_ticks() {
        let mut tab = LoadTab::default();
        tab.profile.thresholds = vec![Threshold::parse("http.count > 15").unwrap()];
        assert!(tab.thresholds().is_empty());
        tab.started(Instant::now());
        for e in [
            tick(1000.0, 10, 2.0),
            tick(2000.0, 30, 2.5),
            tick(2500.0, 35, 3.0),
        ] {
            tab.on_event(&e);
        }

        tab.on_event(&Event::Unknown);
        assert_eq!(tab.throughput(), [10, 20, 10]);
        assert_eq!(tab.latency(), [2000, 2500, 3000]);
        let t = tab.thresholds();
        assert!(t[0].passed && (t[0].actual - 35.0).abs() < 1e-9, "{t:?}");

        tab.done(Err("boom".into()), Instant::now());
        assert!(!tab.running());
        assert_eq!(tab.thresholds()[0].expr, "http.count > 15");
    }

    /// The list masks names and keeps the selection in it; each executor
    /// describes itself.
    #[test]
    fn the_list_and_the_profile() {
        let r = Redactor::default();
        r.secret("hush");
        let suite = Suite::new("s")
            .test("a hush", |_cx| async { Ok(()) })
            .test_with("b", TestOpts::interactive(), |_cx| async { Ok(()) });
        let mut tab = LoadTab::default();
        tab.list(&[suite], &r);
        assert_eq!(tab.scenarios[0].label, "s::a ***");
        assert!(tab.scenarios[1].interactive);
        tab.select(5);
        assert_eq!(tab.row, 1);
        tab.select(-3);
        assert_eq!(tab.selected().unwrap().test, "a hush");
        tab.list(&[], &r);
        assert!(tab.selected().is_none());

        let mut p = LoadProfile::default();
        assert_eq!(p.describe(), "10 VUs for 10.0 s");
        p.executor = Executor::Iterations {
            vus: 4,
            iterations: 200,
        };
        assert_eq!(p.describe(), "4 VUs, 200 iterations");
        let stage = |target| Stage {
            duration: Duration::from_secs(1),
            target,
        };
        p.executor = Executor::RampingVus {
            stages: vec![stage(5), stage(20), stage(0)],
        };
        assert_eq!(p.describe(), "ramping VUs: 3 stages, up to 20");
    }
}
