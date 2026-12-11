//! The run's timings for the right pane's timing views: the slowest steps
//! and requests, and latency percentiles per operation. Every number is a
//! duration the runner measured, as in the reports.

use std::collections::{BTreeMap, HashMap};

use hdrhistogram::Histogram;

use apitest::events::{Event, RequestEvent, StepId};

use crate::tui::baseline::{Counter, Key};

/// What the right pane of the Run tab shows; `t` cycles through them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum View {
    /// The selected test or suite.
    #[default]
    Detail,
    /// The selected test's steps, requests and phases on a time axis.
    Waterfall,
    /// The slowest steps and requests of the run.
    Slowest,
    /// Latency percentiles per operation.
    Percentiles,
}

impl View {
    /// The view after this one.
    pub(crate) fn next(self) -> Self {
        match self {
            View::Detail => View::Waterfall,
            View::Waterfall => View::Slowest,
            View::Slowest => View::Percentiles,
            View::Percentiles => View::Detail,
        }
    }
}

/// One timed step or request of the run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Timed {
    /// How long it took.
    pub(crate) ms: f64,
    /// `step` or `request`.
    pub(crate) kind: &'static str,
    /// The step's name, or `METHOD path-template`.
    pub(crate) name: String,
    /// The test it ran in, or the scope path outside a test; empty when
    /// unknown.
    pub(crate) owner: String,
    /// How many of the same kind and name ended before it in its owner.
    pub(crate) nth: usize,
}

/// Latency statistics of one operation, in ms.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Percentiles {
    /// `contract:operationId`, or `METHOD path-template`.
    pub(crate) key: String,
    /// Requests counted.
    pub(crate) count: u64,
    /// Median.
    pub(crate) p50: f64,
    /// 90th percentile.
    pub(crate) p90: f64,
    /// 99th percentile.
    pub(crate) p99: f64,
    /// Slowest.
    pub(crate) max: f64,
}

/// The timings of the current or last run, folded from its events.
#[derive(Debug, Default)]
pub(crate) struct Timings {
    /// Owner and name of each step that started, for its `StepFinished`.
    started: HashMap<StepId, (String, String)>,
    /// Finished steps and requests, in the order they ended.
    timed: Vec<Timed>,
    /// Request latencies in µs, by operation.
    ops: BTreeMap<String, Histogram<u64>>,
    /// Counts `owner`, kind and name, for [`Timed::nth`].
    nth: Counter,
}

impl Timings {
    /// Folds `event` in.
    pub(crate) fn on_event(&mut self, event: &Event) {
        match event {
            Event::StepStarted {
                test, step, name, ..
            } => {
                self.started.insert(*step, (test.clone(), name.clone()));
            }
            Event::StepFinished { step, ms, .. } => {
                if let Some((owner, name)) = self.started.remove(step) {
                    self.push(*ms, "step", name, owner);
                }
            }
            Event::Request(r) => self.request(r),
            _ => {}
        }
    }

    /// Counts request `r`.
    fn request(&mut self, r: &RequestEvent) {
        let name = format!("{} {}", r.method, r.path_template);
        let key = r.operation.clone().unwrap_or_else(|| name.clone());
        let h = self.ops.entry(key).or_insert_with(histogram);
        // Above the histogram's one-hour bound a latency is left out.
        let _ = h.record(micros(r.ms));
        self.push(r.ms, "request", name, r.test.clone().unwrap_or_default());
    }

    /// Adds a finished step or request.
    fn push(&mut self, ms: f64, kind: &'static str, name: String, owner: String) {
        let nth = self.nth.next(&format!("{owner}\n{kind}\n{name}"));
        self.timed.push(Timed {
            ms,
            kind,
            name,
            owner,
            nth,
        });
    }

    /// The baseline key of `t`.
    pub(crate) fn key(t: &Timed) -> Key {
        let (owner, name) = (t.owner.clone(), t.name.clone());
        match t.kind {
            "step" => Key::Step(owner, name, t.nth),
            _ => Key::Request(owner, name, t.nth),
        }
    }

    /// The `n` slowest steps and requests, slowest first.
    pub(crate) fn slowest(&self, n: usize) -> Vec<&Timed> {
        let mut all: Vec<&Timed> = self.timed.iter().collect();
        all.sort_by(|a, b| b.ms.total_cmp(&a.ms));
        all.truncate(n);
        all
    }

    /// Percentiles of every operation, the slowest p99 first.
    pub(crate) fn percentiles(&self) -> Vec<Percentiles> {
        let mut rows: Vec<Percentiles> = self
            .ops
            .iter()
            .map(|(key, h)| Percentiles {
                key: key.clone(),
                count: h.len(),
                p50: ms(h.value_at_quantile(0.50)),
                p90: ms(h.value_at_quantile(0.90)),
                p99: ms(h.value_at_quantile(0.99)),
                max: ms(h.max()),
            })
            .collect();
        rows.sort_by(|a, b| b.p99.total_cmp(&a.p99));
        rows
    }
}

/// A latency histogram as `load` keeps one: 1 µs to one hour, three
/// significant digits.
fn histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, 3_600_000_000, 3).expect("histogram bounds")
}

/// `micros` µs in ms, without a cap.
#[expect(
    clippy::cast_precision_loss,
    reason = "µs latencies stay far below 2^52, so the conversion is exact"
)]
fn ms(micros: u64) -> f64 {
    micros as f64 / 1000.0
}

/// `ms` in whole µs, at least 1 µs, the histogram's lowest bound.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a saturating float-to-int cast is wanted: negative or NaN becomes 0, then 1 µs"
)]
fn micros(ms: f64) -> u64 {
    ((ms * 1000.0).round() as u64).max(1)
}

#[cfg(test)]
mod tests {
    use apitest::events::Validation;

    use super::*;

    /// A request of `test` to `path` that took `ms`, of `operation`.
    fn request(path: &str, operation: Option<&str>, ms: f64) -> Event {
        Event::Request(RequestEvent {
            test: Some("s::t".into()),
            step: None,
            method: "GET".into(),
            path_template: path.into(),
            operation: operation.map(Into::into),
            status: Some(200),
            ms,
            at_ms: Some(0.0),
            trace_id: None,
            validation: Validation::NotValidated,
            capture: None,
        })
    }

    #[test]
    fn t_cycles_through_the_views_and_back() {
        let mut v = View::default();
        let mut seen = vec![];
        for _ in 0..4 {
            v = v.next();
            seen.push(v);
        }
        assert_eq!(
            seen,
            [
                View::Waterfall,
                View::Slowest,
                View::Percentiles,
                View::Detail
            ]
        );
    }

    /// Requests group by operation, else by method and path template; a
    /// step without its `StepStarted` is not counted.
    #[test]
    fn requests_group_by_operation_or_template() {
        let mut t = Timings::default();
        for e in [
            request("/invoices/{id}", None, 10.0),
            request("/invoices/{id}", None, 30.0),
            request("/invoices", Some("billing:list"), 5.0),
            Event::StepFinished {
                test: "s::t".into(),
                step: StepId(7),
                ms: 99.0,
                at_ms: None,
                error: None,
            },
        ] {
            t.on_event(&e);
        }

        let rows = t.percentiles();
        let keys: Vec<(&str, u64)> = rows.iter().map(|r| (r.key.as_str(), r.count)).collect();
        assert_eq!(keys, [("GET /invoices/{id}", 2), ("billing:list", 1)]);
        assert!((rows[0].max - 30.0).abs() < 0.1, "{rows:?}");
        assert!((rows[0].p50 - 10.0).abs() < 0.1, "{rows:?}");

        let slow: Vec<f64> = t.slowest(2).iter().map(|s| s.ms).collect();
        assert_eq!(slow, [30.0, 10.0]);
    }

    #[test]
    fn micros_clamp_to_the_lowest_bound() {
        assert_eq!(micros(0.0), 1);
        assert_eq!(micros(-3.0), 1);
        assert_eq!(micros(1.5), 1500);
    }

    /// Beyond `u32::MAX` µs (about 71.6 min) nothing is clamped.
    #[test]
    fn ms_has_no_cap() {
        assert_eq!(ms(5_000_000_000), 5_000_000.0);
        assert_eq!(ms(1500), 1.5);
    }
}
