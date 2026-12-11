//! Run events: what the runner does, while it does it.
//!
//! Set [`RunConfig::events`](crate::RunConfig::events) to an [`EventSink`] and read the stream from its
//! [`EventReceiver`]. Without a sink (the default) nothing is built or sent.
//!
//! ```mermaid
//! flowchart LR
//!     runner[runner, steps, requests, logs] -->|emit: redact, size| sink[EventSink]
//!     sink -->|one ordered queue| rx[EventReceiver]
//!     sink -->|over budget| dropped[counted in Dropped]
//! ```
//!
//! A stream starts with [`Event::RunStarted`] and is complete only if it
//! ends with [`Event::RunFinished`], which is sent on every path, a panic in
//! the runner included. Every string passes through the run's
//! [`Redactor`] before it is queued.
//!
//! The JSON form (`{"event": "test_started", ...}`) is versioned by
//! [`RunStarted::version`](Event::RunStarted): new variants and fields keep
//! [`VERSION`], so a reader ignores what it doesn't know. Unknown variants
//! read as [`Event::Unknown`], which is never emitted.

mod run;
mod sink;

use serde::{Deserialize, Serialize};

use crate::context::Scope;
use crate::contract::DriftReport;
use crate::redact::Redactor;
use crate::report::{SuiteReport, TestReport};
use crate::suite::{Concurrency, HookKind};

#[cfg(feature = "harness")]
pub(crate) use run::observe_blocking;
pub use run::observe_run;
pub(crate) use run::{current_step, in_step, scoped, step_finished, step_started};
pub use sink::{DEFAULT_BULK_BYTES, DEFAULT_LIFECYCLE_BYTES, EventReceiver, EventSink};

/// Writes events from `rx` to `out` as ndjson, one JSON object per line,
/// flushed after each, until [`Event::RunFinished`] or the end of the queue.
///
/// # Errors
///
/// Fails when serializing or writing an event fails; the events after it
/// are not written.
pub fn write_ndjson(mut rx: EventReceiver, mut out: impl std::io::Write) -> std::io::Result<()> {
    while let Some(event) = rx.blocking_recv() {
        let last = matches!(event, Event::RunFinished { .. });
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        out.write_all(&line)?;
        out.flush()?;
        if last {
            break;
        }
    }

    Ok(())
}

/// The event schema version in [`Event::RunStarted`]. It goes up only for
/// changes that break readers: a removed or renamed variant or field, or a
/// field whose meaning changed.
pub const VERSION: u32 = 1;

/// Identifies one run, unique on its host.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(pub String);

/// Identifies one step within its run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StepId(pub u64);

/// What a run will do in one suite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuitePlan {
    /// Suite name.
    pub suite: String,
    /// The selected tests, in declaration order.
    pub tests: Vec<TestPlan>,
}

/// One selected test of a [`SuitePlan`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestPlan {
    /// Harness id, as in [`TestReport::id`].
    pub id: String,
    /// Test name inside its suite.
    pub name: String,
    /// Whether the test may overlap with others.
    pub concurrency: Concurrency,
    /// Named resources the test locks.
    pub resources: Vec<String>,
}

/// What a [`Event::ScopeStarted`] or [`Event::ScopeFinished`] is about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScopeEvent {
    /// A fixture's setup.
    Fixture {
        /// Fixture name.
        name: String,
        /// The scope it lives in.
        scope: Scope,
    },
    /// A lifecycle hook.
    Hook {
        /// Which hook.
        hook: HookKind,
    },
    /// The test's own setup.
    TestSetup,
    /// The test's own teardown.
    TestTeardown,
}

/// Whether a request was checked against its contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", content = "message", rename_all = "snake_case")]
pub enum Validation {
    /// Not a contract call, or not sampled ([`crate::RunConfig::validate_every`]).
    NotValidated,
    /// Request and response matched the contract.
    Ok,
    /// The response broke the contract.
    Violation(String),
}

/// Headers and bodies of a request, already redacted.
///
/// Reserved for a capture mode; the runner does not fill it yet.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Capture {
    /// Request headers as sent.
    pub request_headers: Vec<(String, String)>,
    /// Response headers as received.
    pub response_headers: Vec<(String, String)>,
    /// Request body, if captured.
    pub request_body: Option<String>,
    /// Response body, if captured.
    pub response_body: Option<String>,
}

/// One HTTP request, sent from a test, fixture, hook or cleanup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestEvent {
    /// Id of the test that sent it, if a test did.
    pub test: Option<String>,
    /// The innermost step it was sent in.
    pub step: Option<StepId>,
    /// HTTP method.
    pub method: String,
    /// Path before `{id}` substitution, or the URL as given.
    pub path_template: String,
    /// `contract:operationId` for contract calls.
    pub operation: Option<String>,
    /// Response status; `None` for a transport error.
    pub status: Option<u16>,
    /// Time until the whole body arrived, as in [`crate::Response::elapsed_ms`].
    pub ms: f64,
    /// When it was sent, in ms since `RunStarted`; `None` from a stream
    /// written before the field existed.
    #[serde(default)]
    pub at_ms: Option<f64>,
    /// Trace id the request was sent with.
    pub trace_id: Option<String>,
    /// Contract validation result.
    pub validation: Validation,
    /// Headers and bodies, if captured.
    pub capture: Option<Capture>,
}

/// Load-test aggregates of one scenario so far, sent about once a second
/// while it runs and once more when it ended.
///
/// The counters and statistics are cumulative since the scenario started.
/// The last tick of a scenario carries the same statistics as its
/// [`ScenarioReport`](crate::load::ScenarioReport). A consumer gets the
/// throughput of one interval from the difference of two ticks' counts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoadSnapshot {
    /// Time since the scenario started.
    pub elapsed_ms: f64,
    /// HTTP requests sent so far.
    pub requests: u64,
    /// Requests that failed so far (transport error or 5xx).
    pub failed_requests: u64,
    /// Iterations run so far.
    pub iterations: u64,
    /// Iterations that failed so far.
    pub failed_iterations: u64,
    /// The scenario's name; empty from a stream written before the field
    /// existed.
    #[serde(default)]
    pub scenario: String,
    /// Statistics of the HTTP requests so far; all zero from a stream
    /// written before the field existed.
    #[serde(default)]
    pub http_stats: Stats,
    /// Statistics of the iterations so far; all zero from a stream written
    /// before the field existed.
    #[serde(default)]
    pub iteration_stats: Stats,
    /// Up to five distinct iteration error messages so far.
    #[serde(default)]
    pub errors: Vec<String>,
    /// Set on a scenario's last tick when the run's [`Cancel`](crate::Cancel)
    /// stopped it; `false` on every other tick and from a stream written
    /// before the field existed. Not serialized when `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

/// Summary statistics of one metric group of a load scenario (HTTP
/// requests or iterations), as in a [`LoadSnapshot`] and the load report.
///
/// All latencies are in milliseconds, derived from a microsecond histogram.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// Number of recorded events.
    pub count: u64,
    /// Number of failed events (`failed <= count`).
    pub failed: u64,
    /// `failed / count` as a fraction in `0.0..=1.0`; `0.0` when nothing was recorded.
    pub error_rate: f64,
    /// Events per second of scenario wall-clock time.
    pub rate_per_s: f64,
    /// Mean latency in milliseconds.
    pub mean_ms: f64,
    /// Median latency in milliseconds.
    pub p50_ms: f64,
    /// 90th percentile latency in milliseconds.
    pub p90_ms: f64,
    /// 95th percentile latency in milliseconds.
    pub p95_ms: f64,
    /// 99th percentile latency in milliseconds.
    pub p99_ms: f64,
    /// Highest recorded latency in milliseconds.
    pub max_ms: f64,
}

/// How a run ended. Serialized as `{"status": "passed"}`, ...,
/// `{"status": "crashed", "message": "..."}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RunOutcome {
    /// Every suite passed.
    Passed,
    /// A test, setup, drift check or teardown failed.
    Failed,
    /// The run was stopped: its [`Cancel`](crate::Cancel) kept a test from
    /// running or dropped one ([`Cancel::cut_short`](crate::Cancel::cut_short)).
    Cancelled,
    /// The runner panicked; a suite may have no `SuiteFinished`.
    Crashed {
        /// The panic message.
        message: String,
    },
}

/// One thing that happened during a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The first event of a run.
    RunStarted {
        /// The event schema version, [`VERSION`].
        version: u32,
        /// This run.
        run: RunId,
        /// SHA-256 over what changes what the run measures (hex).
        fingerprint: String,
        /// What went into `fingerprint`, readable; secret values masked.
        fingerprint_inputs: Vec<(String, String)>,
        /// The host the run runs on.
        host: String,
        /// The selected tests of every suite.
        suites: Vec<SuitePlan>,
    },
    /// A suite begins.
    SuiteStarted {
        /// Suite name.
        suite: String,
    },
    /// The suite's contracts were compared with their targets.
    DriftChecked {
        /// Suite name.
        suite: String,
        /// One report per contract and target.
        reports: Vec<DriftReport>,
    },
    /// A fixture, hook, test setup or test teardown begins.
    ScopeStarted {
        /// Scope path, as in [`crate::Ctx::path`].
        path: String,
        /// What runs.
        kind: ScopeEvent,
    },
    /// A fixture, hook, test setup or test teardown ended.
    ScopeFinished {
        /// Scope path, as in [`crate::Ctx::path`].
        path: String,
        /// What ran.
        kind: ScopeEvent,
        /// How long it took.
        ms: f64,
        /// When it began, in ms since `RunStarted`; `None` from a stream
        /// written before the field existed.
        #[serde(default)]
        at_ms: Option<f64>,
        /// Its error, if it failed.
        error: Option<String>,
    },
    /// A parallel test waits for its resource locks and a concurrency slot.
    TestWaiting {
        /// Test id.
        id: String,
        /// The resources, then `max_parallel` for the slot.
        on: Vec<String>,
    },
    /// A test begins; its duration counts from here.
    TestStarted {
        /// Test id.
        id: String,
    },
    /// A step begins, before its work.
    StepStarted {
        /// Id of the test, or the scope path outside a test.
        test: String,
        /// This step.
        step: StepId,
        /// The step it runs in.
        parent: Option<StepId>,
        /// Step name.
        name: String,
    },
    /// A step ended.
    StepFinished {
        /// Id of the test, or the scope path outside a test.
        test: String,
        /// This step.
        step: StepId,
        /// How long it took, as in [`crate::report::StepReport::duration_ms`].
        ms: f64,
        /// When it began, in ms since `RunStarted`; `None` from a stream
        /// written before the field existed.
        #[serde(default)]
        at_ms: Option<f64>,
        /// Its error, if it failed.
        error: Option<String>,
    },
    /// An HTTP request completed or failed.
    Request(RequestEvent),
    /// A `cx.log` line, or script `print` output.
    Log {
        /// Scope path, as in [`crate::Ctx::path`].
        scope: String,
        /// The line.
        line: String,
    },
    /// A cleanup ran.
    CleanupFinished {
        /// Scope path of the cleanup.
        scope: String,
        /// The cleanup's label.
        label: String,
        /// How long it took.
        ms: f64,
        /// When it began, in ms since `RunStarted`; `None` from a stream
        /// written before the field existed.
        #[serde(default)]
        at_ms: Option<f64>,
        /// Its error, if it failed.
        error: Option<String>,
    },
    /// A test ended.
    TestFinished {
        /// Its report.
        report: TestReport,
        /// The failure's cause chain, which the report does not serialize.
        chain: Vec<String>,
    },
    /// A suite ended.
    SuiteFinished {
        /// Its report.
        report: SuiteReport,
        /// The setup error's cause chain, which the report does not serialize.
        setup_chain: Vec<String>,
    },
    /// Load-test aggregates of a scenario, about once a second during a
    /// load run and once more when the scenario ended.
    LoadTick(LoadSnapshot),
    /// Events the sink did not queue so far, cumulative since `RunStarted`.
    Dropped {
        /// `Request` events over the bulk budget.
        requests: u64,
        /// `Log` events over the bulk budget.
        logs: u64,
        /// Other events after the lifecycle limit.
        lifecycle: u64,
    },
    /// The last event of a complete stream.
    RunFinished {
        /// This run.
        run: RunId,
        /// How it ended.
        outcome: RunOutcome,
        /// How long it took.
        ms: f64,
    },
    /// The lifecycle limit was reached: from here on only the final
    /// `Dropped` and `RunFinished` are sent.
    Truncated {
        /// Lifecycle bytes queued when the limit was reached.
        lifecycle_bytes: u64,
    },
    /// A variant this version doesn't know; only when reading, never emitted.
    #[serde(other)]
    Unknown,
}

impl Event {
    /// Whether this is a bulk event (`Request`, `Log`), which the sink
    /// drops instead of queuing once the bulk budget is used up.
    fn is_bulk(&self) -> bool {
        matches!(self, Event::Request(_) | Event::Log { .. })
    }

    /// Masks secrets and redaction patterns in every string of the event.
    fn redact(&mut self, r: &Redactor) {
        match self {
            Event::DriftChecked { reports, .. } => {
                for d in reports {
                    d.redact(r);
                }
            }
            Event::Request(req) => req.redact(r),
            Event::TestFinished { report, .. } => report.redact(r),
            Event::SuiteFinished { report, .. } => report.redact(r),
            _ => {}
        }

        for text in self.texts() {
            r.redact_in_place(text);
        }
    }

    /// The event's own strings, besides those in reports and requests.
    fn texts(&mut self) -> Vec<&mut String> {
        match self {
            Event::RunStarted {
                fingerprint_inputs,
                host,
                suites,
                ..
            } => {
                let mut texts = vec![host];
                texts.extend(fingerprint_inputs.iter_mut().map(|(_, v)| v));
                for s in suites {
                    texts.push(&mut s.suite);
                    for t in &mut s.tests {
                        texts.extend([&mut t.id, &mut t.name]);
                        texts.extend(&mut t.resources);
                    }
                }
                texts
            }
            Event::SuiteStarted { suite } | Event::DriftChecked { suite, .. } => vec![suite],
            Event::TestStarted { id } => vec![id],
            Event::ScopeStarted { path, kind } => scope_texts(path, kind, None),
            Event::ScopeFinished {
                path, kind, error, ..
            } => scope_texts(path, kind, error.as_mut()),
            Event::TestWaiting { id, on } => std::iter::once(id).chain(on).collect(),
            Event::StepStarted { test, name, .. } => vec![test, name],
            Event::StepFinished { test, error, .. } => std::iter::once(test).chain(error).collect(),
            Event::Log { scope, line } => vec![scope, line],
            Event::CleanupFinished {
                scope,
                label,
                error,
                ..
            } => [scope, label].into_iter().chain(error).collect(),
            Event::TestFinished { chain, .. } => chain.iter_mut().collect(),
            Event::SuiteFinished { setup_chain, .. } => setup_chain.iter_mut().collect(),
            Event::RunFinished {
                outcome: RunOutcome::Crashed { message },
                ..
            } => vec![message],
            Event::LoadTick(s) => std::iter::once(&mut s.scenario)
                .chain(&mut s.errors)
                .collect(),
            _ => vec![],
        }
    }
}

/// The strings of a scope event.
fn scope_texts<'a>(
    path: &'a mut String,
    kind: &'a mut ScopeEvent,
    error: Option<&'a mut String>,
) -> Vec<&'a mut String> {
    let mut texts = vec![path];
    if let ScopeEvent::Fixture { name, .. } = kind {
        texts.push(name);
    }

    texts.extend(error);
    texts
}

impl RequestEvent {
    /// Masks secrets and redaction patterns in every string of the request.
    fn redact(&mut self, r: &Redactor) {
        let m = |s: &mut String| r.redact_in_place(s);
        self.test.iter_mut().for_each(m);
        m(&mut self.method);
        m(&mut self.path_template);
        self.operation.iter_mut().for_each(m);
        self.trace_id.iter_mut().for_each(m);
        if let Validation::Violation(v) = &mut self.validation {
            m(v);
        }

        if let Some(c) = &mut self.capture {
            for (n, v) in c.request_headers.iter_mut().chain(&mut c.response_headers) {
                m(n);
                m(v);
            }

            c.request_body
                .iter_mut()
                .chain(&mut c.response_body)
                .for_each(m);
        }
    }
}
