//! A fixed run for the tests: suite `billing` with a passed, a failed, a
//! running and a queued test, at fixed times.

use std::time::{Duration, Instant};

use apitest::Outcome;
use apitest::events::{Event, RequestEvent, RunId, StepId, SuitePlan, TestPlan, Validation};
use apitest::report::TestReport;
use apitest::runner::Selection;
use apitest::suite::Concurrency;

use crate::tui::app::App;

/// The tests of the sample suite.
pub(crate) const TESTS: [&str; 4] = ["list_invoices", "create_invoice", "void_invoice", "refund"];

/// The harness id of sample test `name`.
pub(crate) fn id(name: &str) -> String {
    format!("billing::{name}")
}

/// An app that started the sample run at `t0` and received its events up
/// to 2.5 s in.
pub(crate) fn app(t0: Instant) -> App {
    let mut app = App::new(Selection::All, std::collections::HashMap::new());
    app.run_started(t0);
    for (ms, e) in events() {
        app.on_event(&e, t0 + Duration::from_millis(ms));
    }

    app
}

/// The sample events, each with its time in ms since the run started.
pub(crate) fn events() -> Vec<(u64, Event)> {
    vec![
        (0, run_started()),
        (0, Event::TestStarted { id: id(TESTS[0]) }),
        (10, step(1, None, "list")),
        (
            192,
            request(TESTS[0], 1, "GET", "/invoices", 200, 12.0, 180.0),
        ),
        (200, step_done(1, 10.0, 190.0, None)),
        (212, finished(TESTS[0], 212.0, Outcome::Passed)),
        (300, Event::TestStarted { id: id(TESTS[1]) }),
        (310, step(2, None, "create draft")),
        (550, step_done(2, 310.0, 240.0, None)),
        (560, step(3, None, "finalize")),
        (570, step(4, Some(3), "post")),
        (
            2000,
            request(
                TESTS[1],
                4,
                "POST",
                "/invoices/{id}/finalize",
                500,
                575.0,
                1430.0,
            ),
        ),
        (
            2010,
            step_done(4, 570.0, 1440.0, Some("expected 201, got 500")),
        ),
        (
            2050,
            step_done(3, 560.0, 1490.0, Some("expected 201, got 500")),
        ),
        (2220, failed(TESTS[1])),
        (2250, Event::TestStarted { id: id(TESTS[2]) }),
        (
            2260,
            Event::Log {
                scope: format!("billing/{}", TESTS[2]),
                line: "voiding 42".into(),
            },
        ),
    ]
}

/// `RunStarted` with the sample suite.
fn run_started() -> Event {
    Event::RunStarted {
        version: 1,
        run: RunId("r".into()),
        fingerprint: String::new(),
        fingerprint_inputs: vec![],
        host: "h".into(),
        suites: vec![SuitePlan {
            suite: "billing".into(),
            tests: TESTS
                .iter()
                .map(|n| TestPlan {
                    id: id(n),
                    name: (*n).into(),
                    concurrency: Concurrency::Serial,
                    resources: vec![],
                })
                .collect(),
        }],
    }
}

/// `StepStarted` of `step` in `create_invoice` or `list_invoices`.
fn step(step: u64, parent: Option<u64>, name: &str) -> Event {
    Event::StepStarted {
        test: id(if step == 1 { TESTS[0] } else { TESTS[1] }),
        step: StepId(step),
        parent: parent.map(StepId),
        name: name.into(),
    }
}

/// `StepFinished` of `step`, begun `at` ms into the run.
fn step_done(step: u64, at: f64, ms: f64, error: Option<&str>) -> Event {
    Event::StepFinished {
        test: id(if step == 1 { TESTS[0] } else { TESTS[1] }),
        step: StepId(step),
        ms,
        at_ms: Some(at),
        error: error.map(Into::into),
    }
}

/// A request of `test` in `step`, sent `at` ms into the run.
fn request(
    test: &str,
    step: u64,
    method: &str,
    path: &str,
    status: u16,
    at: f64,
    ms: f64,
) -> Event {
    Event::Request(RequestEvent {
        test: Some(id(test)),
        step: Some(StepId(step)),
        method: method.into(),
        path_template: path.into(),
        operation: None,
        status: Some(status),
        ms,
        at_ms: Some(at),
        trace_id: None,
        validation: Validation::NotValidated,
        capture: None,
    })
}

/// `TestFinished` of `test`.
fn finished(test: &str, ms: f64, outcome: Outcome) -> Event {
    Event::TestFinished {
        report: TestReport {
            name: test.into(),
            id: id(test),
            outcome,
            duration_ms: ms,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![],
        },
        chain: vec![],
    }
}

/// `TestFinished` of `test`, failed with a two-link chain.
fn failed(test: &str) -> Event {
    let chain = vec![
        "step 'finalize' failed".to_string(),
        "expected 201, got 500".to_string(),
    ];
    let Event::TestFinished { mut report, .. } = finished(test, 1920.0, Outcome::Passed) else {
        unreachable!("finished builds TestFinished")
    };
    report.outcome = Outcome::Failed {
        message: chain.join(": "),
        chain: vec![],
    };
    Event::TestFinished { report, chain }
}
