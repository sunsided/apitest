//! The run event stream: order, nesting, timings, budgets, outcomes and
//! redaction, collected from a sink against the demo billing service.

use std::collections::BTreeMap;

use apitest::events::{
    Event, EventReceiver, EventSink, RunOutcome, ScopeEvent, StepId, Validation, observe_run,
};
use apitest::prelude::*;
use apitest::report::SuiteReport;

use crate::demo;
use crate::scenarios::rust_suite;

/// A secret the redactor knows, used where events could leak it.
const SECRET: &str = "s3cr3t-in-events";

/// Starts the billing service in version 1.0.
async fn server() -> TestServer {
    TestServer::axum(demo::app(demo::Variant::V1_0))
        .await
        .unwrap()
}

/// A quiet run config against `srv` with the demo credentials, sending its
/// events to `sink`.
fn cfg(srv: &TestServer, sink: EventSink) -> RunConfig {
    RunConfig::new(srv.base_url())
        .var("API_USER", "demo")
        .var("API_PASS", "secret")
        .quiet(true)
        .events(sink)
}

/// Every queued event, which must end with `RunFinished`.
fn drain(rx: &mut EventReceiver) -> Vec<Event> {
    let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv()).collect();
    assert!(
        matches!(events.last(), Some(Event::RunFinished { .. })),
        "the stream ends with RunFinished: {events:#?}"
    );
    events
}

/// Index of the first event matching `f`.
fn position(events: &[Event], f: impl Fn(&Event) -> bool) -> usize {
    events.iter().position(f).expect("event present")
}

/// Checks that the timings and reports in `events` are the ones of the final `report`.
fn timings_match(events: &[Event], report: &SuiteReport) {
    let step_ms: BTreeMap<StepId, f64> = events
        .iter()
        .filter_map(|e| match e {
            Event::StepFinished { step, ms, .. } => Some((*step, *ms)),
            _ => None,
        })
        .collect();
    for t in &report.tests {
        let finished = events.iter().find_map(|e| match e {
            Event::TestFinished { report: r, .. } if r.id == t.id => Some(r),
            _ => None,
        });
        assert_eq!(finished.unwrap().duration_ms, t.duration_ms, "{}", t.id);
        for st in &t.steps {
            assert_eq!(step_ms[&st.id.unwrap()], st.duration_ms, "{}", st.name);
        }
    }
    let Some(Event::SuiteFinished { report: last, .. }) = events
        .iter()
        .rev()
        .find(|e| matches!(e, Event::SuiteFinished { .. }))
    else {
        panic!("no SuiteFinished")
    };
    assert_eq!(
        serde_json::to_value(last).unwrap(),
        serde_json::to_value(report).unwrap()
    );
}

/// Checks that every step starts before its requests and ends after them,
/// in the stream and on the clock, and returns how many requests were sent
/// in a step.
fn requests_in_steps(events: &[Event]) -> usize {
    let mut requests = 0;
    for (i, e) in events.iter().enumerate() {
        if let Event::Request(r) = e
            && let Some(s) = r.step
        {
            requests += 1;
            let started = position(
                events,
                |e| matches!(e, Event::StepStarted { step, .. } if *step == s),
            );
            let finished = position(
                events,
                |e| matches!(e, Event::StepFinished { step, .. } if *step == s),
            );
            assert!(
                started < i && i < finished,
                "request {i} outside step {s:?}"
            );
            let Event::StepFinished { at_ms, ms, .. } = &events[finished] else {
                unreachable!("found as StepFinished")
            };
            assert!(within(r.at_ms, r.ms, *at_ms, *ms), "request {i} times");
        }
    }

    requests
}

/// Whether the span of `at` and `ms` lies within that of `outer_at` and
/// `outer_ms`, give or take float rounding; both must have a start.
fn within(at: Option<f64>, ms: f64, outer_at: Option<f64>, outer_ms: f64) -> bool {
    let (at, outer_at) = (at.unwrap(), outer_at.unwrap());
    outer_at <= at + 1e-6 && at + ms <= outer_at + outer_ms + 1e-6
}

/// Checks on the clock that step `inner` ran within step `outer`, and the
/// test's cleanup after `outer`.
fn nested_in_time(events: &[Event], inner: StepId, outer: StepId) {
    let span = |id| {
        events.iter().find_map(|e| match e {
            Event::StepFinished {
                step, at_ms, ms, ..
            } if *step == id => Some((*at_ms, *ms)),
            _ => None,
        })
    };
    let ((inner_at, inner_ms), (outer_at, outer_ms)) = (span(inner).unwrap(), span(outer).unwrap());
    assert!(within(inner_at, inner_ms, outer_at, outer_ms));
    let cleanup_at = events.iter().find_map(|e| match e {
        Event::CleanupFinished { at_ms, .. } => *at_ms,
        _ => None,
    });
    assert!(cleanup_at.unwrap() >= outer_at.unwrap() + outer_ms);
}

/// A suite with nested steps, a request in the inner one, a log line, a
/// cleanup and a failing test, with [`SECRET`] in names, paths and errors.
fn nested_suite() -> Suite {
    Suite::new("nested")
        .test("nests", |cx| async move {
            step("outer", async {
                step(format!("inner {SECRET}"), async {
                    cx.log(format!("token {SECRET}"));
                    cx.request("GET", &format!("/invoices/999?q={SECRET}"))
                        .expect(404)
                        .await?;
                    Ok(())
                })
                .await
            })
            .await?;
            cx.defer(format!("undo {SECRET}"), |_| async { Ok(()) });
            Ok(())
        })
        .test("fails", |_| async move {
            step("doomed", async { bail!("refused with {SECRET}") }).await
        })
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stream_follows_the_run_and_matches_the_report() {
    let srv = server().await;
    let (sink, mut rx) = EventSink::new();
    let report = run_suite(&rust_suite::billing_suite().unwrap(), &cfg(&srv, sink)).await;
    report.assert_passed();
    let events = drain(&mut rx);

    let Event::RunStarted {
        version, suites, ..
    } = &events[0]
    else {
        panic!("first event: {:?}", events[0])
    };
    assert_eq!(*version, apitest::events::VERSION);
    assert_eq!(suites[0].tests.len(), report.tests.len());
    assert!(matches!(
        events.last(),
        Some(Event::RunFinished {
            outcome: RunOutcome::Passed,
            ..
        })
    ));
    assert!(matches!(
        events[events.len() - 2],
        Event::Dropped {
            requests: 0,
            logs: 0,
            lifecycle: 0
        }
    ));

    requests_in_steps(&events);
    let seen = |f: fn(&Event) -> bool| events.iter().any(f);
    assert!(seen(
        |e| matches!(e, Event::DriftChecked { reports, .. } if !reports.is_empty())
    ));
    assert!(seen(
        |e| matches!(e, Event::ScopeFinished { kind: ScopeEvent::Fixture { name, .. }, error: None, .. } if name == "token")
    ));
    assert!(seen(
        |e| matches!(e, Event::TestWaiting { on, .. } if on.last().is_some_and(|o| o == "max_parallel"))
    ));
    assert!(seen(
        |e| matches!(e, Event::Request(r) if r.validation == Validation::Ok)
    ));

    timings_match(&events, &report);

    // Every event reads back as itself; none is `Unknown`.
    for e in &events {
        let json = serde_json::to_string(e).unwrap();
        let back: Event = serde_json::from_str(&json).unwrap();
        assert!(!matches!(back, Event::Unknown), "{json}");
        assert_eq!(serde_json::to_string(&back).unwrap(), json);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn steps_nest_and_secrets_stay_out() {
    let srv = server().await;
    let (sink, mut rx) = EventSink::new();
    let cfg = cfg(&srv, sink).quiet(false);
    cfg.redactor.secret(SECRET);
    let report = run_suite(&nested_suite(), &cfg).await;
    let events = drain(&mut rx);

    assert_eq!(requests_in_steps(&events), 1);
    timings_match(&events, &report);
    let steps = &report.tests[0].steps;
    let (inner, outer) = (&steps[0], &steps[1]);
    assert_eq!(inner.parent, outer.id);
    assert!(outer.parent.is_none());
    nested_in_time(&events, inner.id.unwrap(), outer.id.unwrap());
    let request = events.iter().find_map(|e| match e {
        Event::Request(r) => Some(r),
        _ => None,
    });
    let request = request.unwrap();
    assert_eq!(request.step, inner.id);
    assert_eq!(request.test.as_deref(), Some("nested::nests"));
    assert_eq!(request.status, Some(404));
    assert_eq!(request.validation, Validation::NotValidated);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Log { line, .. } if line == "token ***"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::CleanupFinished { error: None, .. }))
    );
    assert!(matches!(
        events.last(),
        Some(Event::RunFinished {
            outcome: RunOutcome::Failed,
            ..
        })
    ));

    // The failure's cause chain travels next to the report.
    let chain = events.iter().find_map(|e| match e {
        Event::TestFinished { report, chain } if report.name == "fails" => Some(chain),
        _ => None,
    });
    assert_eq!(chain.unwrap().len(), 2);

    let ndjson: String = events
        .iter()
        .map(|e| serde_json::to_string(e).unwrap() + "\n")
        .collect();
    assert!(!ndjson.contains(SECRET), "{ndjson}");
    assert!(
        ndjson.contains("inner ***") && ndjson.contains("q=***"),
        "{ndjson}"
    );
    assert!(
        ndjson.contains("undo ***") && ndjson.contains("refused with ***"),
        "{ndjson}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_json_report_gains_step_ids_only_with_a_sink() {
    let srv = server().await;
    let plain = run_suite(&nested_suite(), &RunConfig::new(srv.base_url()).quiet(true)).await;
    let json = serde_json::to_value(&plain).unwrap();
    let step = json["tests"][0]["steps"][0].as_object().unwrap();
    assert!(
        !step.contains_key("id") && !step.contains_key("parent"),
        "{step:?}"
    );

    let (sink, _rx) = EventSink::new();
    let observed = run_suite(&nested_suite(), &cfg(&srv, sink)).await;
    let json = serde_json::to_string(&observed).unwrap();
    assert!(json.contains("\"parent\""), "{json}");
    let back: SuiteReport = serde_json::from_str(&json).unwrap();
    assert_eq!(
        back.tests[0].steps[0].parent,
        observed.tests[0].steps[0].parent
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_events_past_the_budget_are_dropped_and_counted() {
    let srv = server().await;
    let (sink, mut rx) = EventSink::with_limits(512, apitest::events::DEFAULT_LIFECYCLE_BYTES);
    let suite = Suite::new("chatty").test("logs", |cx| async move {
        for i in 0..100 {
            cx.log(format!("line {i}"));
        }
        Ok(())
    });
    let report = run_suite(&suite, &cfg(&srv, sink).quiet(false)).await;
    report.assert_passed();
    let events = drain(&mut rx);

    let logs = events
        .iter()
        .filter(|e| matches!(e, Event::Log { .. }))
        .count();
    assert!(logs > 0 && logs < 100, "{logs} logs queued");
    let Event::Dropped {
        logs: dropped,
        lifecycle: 0,
        ..
    } = events[events.len() - 2]
    else {
        panic!("final Dropped: {:?}", events[events.len() - 2])
    };
    assert_eq!(dropped + u64::try_from(logs).unwrap(), 100);
    assert!(!events.iter().any(|e| matches!(e, Event::Truncated { .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_lifecycle_limit_truncates_the_stream_but_not_the_run() {
    let srv = server().await;
    let (sink, mut rx) = EventSink::with_limits(apitest::events::DEFAULT_BULK_BYTES, 4096);
    let report = run_suite(&rust_suite::billing_suite().unwrap(), &cfg(&srv, sink)).await;
    report.assert_passed();
    let events = drain(&mut rx);

    let at = position(&events, |e| matches!(e, Event::Truncated { .. }));
    let tail = &events[at + 1..];
    assert_eq!(
        tail.len(),
        2,
        "only the final Dropped and RunFinished follow: {tail:#?}"
    );
    let Event::Dropped { lifecycle, .. } = tail[0] else {
        panic!("{:?}", tail[0])
    };
    assert!(lifecycle > 0);
    assert!(matches!(
        tail[1],
        Event::RunFinished {
            outcome: RunOutcome::Passed,
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_panic_ends_the_stream_as_crashed_and_is_raised_again() {
    let (sink, mut rx) = EventSink::new();
    let cfg = RunConfig::default().events(sink);
    let fail = true;
    let task = tokio::spawn(async move {
        let run = async move {
            assert!(!fail, "boom");
            ((), true)
        };
        observe_run(&[], &cfg, run).await;
    });
    assert!(task.await.unwrap_err().is_panic());

    let events = drain(&mut rx);
    assert!(matches!(events[0], Event::RunStarted { .. }));
    assert!(matches!(
        events.last(),
        Some(Event::RunFinished { outcome: RunOutcome::Crashed { message }, .. }) if message == "boom"
    ));
}

/// A stream written before events had start offsets still reads, without
/// them.
#[test]
fn events_without_a_start_offset_still_read() {
    let step: Event = serde_json::from_str(
        r#"{"event":"step_finished","test":"t","step":1,"ms":2.0,"error":null}"#,
    )
    .unwrap();
    assert!(matches!(step, Event::StepFinished { at_ms: None, .. }));
}

/// A `load_tick` written before ticks carried the scenario, its statistics
/// and errors still reads, with those empty.
#[test]
fn load_ticks_without_statistics_still_read() {
    let tick: Event = serde_json::from_str(
        r#"{"event":"load_tick","elapsed_ms":1000.0,"requests":5,"failed_requests":1,"iterations":2,"failed_iterations":0}"#,
    )
    .unwrap();
    let Event::LoadTick(s) = tick else {
        panic!("not a tick: {tick:?}")
    };
    assert_eq!(s.requests, 5);
    assert!(s.scenario.is_empty() && s.errors.is_empty());
    assert_eq!(s.http_stats, apitest::events::Stats::default());
}
