//! Cancelling a run: the running test is dropped after the grace period,
//! later tests are skipped, every cleanup still runs, and the event stream
//! ends with a cancelled `RunFinished`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use apitest::events::{Event, EventSink, RunOutcome};
use apitest::suite::Suite;
use apitest::{Outcome, RunConfig, run_suite};
use tokio::sync::Notify;

/// A suite whose first test registers a cleanup, signals `started` and then
/// sleeps far longer than the test waits; `cleaned` and `after_all` record
/// what ran afterwards.
fn suite(started: &Arc<Notify>, cleaned: &Arc<AtomicBool>, after_all: &Arc<AtomicBool>) -> Suite {
    let (started, cleaned, after_all) = (started.clone(), cleaned.clone(), after_all.clone());
    Suite::new("cancel")
        .after_all(move |_| {
            let after_all = after_all.clone();
            async move {
                after_all.store(true, Ordering::SeqCst);
                Ok(())
            }
        })
        .test("long", move |cx| {
            let (started, cleaned) = (started.clone(), cleaned.clone());
            async move {
                cx.defer("undo", move |_| async move {
                    cleaned.store(true, Ordering::SeqCst);
                    Ok(())
                });
                started.notify_one();
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(())
            }
        })
        .test("later", |_| async {
            panic!("a cancelled run starts no test")
        })
}

#[tokio::test]
async fn a_cancelled_run_skips_its_tests_and_still_cleans_up() {
    let (sink, mut rx) = EventSink::new();
    let cfg = RunConfig {
        check_drift: false,
        test_timeout: Duration::from_secs(60),
        cancel_grace: Duration::from_millis(100),
        ..RunConfig::new("http://127.0.0.1:9")
    }
    .quiet(true)
    .events(sink);
    let started = Arc::new(Notify::new());
    let (cleaned, after_all) = (Arc::default(), Arc::default());

    let (cancel, signal) = (cfg.cancel.clone(), Arc::clone(&started));
    tokio::spawn(async move {
        signal.notified().await;
        cancel.cancel();
    });
    let begun = Instant::now();
    let report = run_suite(&suite(&started, &cleaned, &after_all), &cfg).await;

    assert!(
        begun.elapsed() < Duration::from_secs(30),
        "the grace, not the timeout, ended the body"
    );
    assert!(cleaned.load(Ordering::SeqCst), "the test's cleanup ran");
    assert!(after_all.load(Ordering::SeqCst), "the suite's teardown ran");
    let cancelled = Outcome::Skipped {
        reason: "cancelled".into(),
    };
    for t in &report.tests {
        assert_eq!(t.outcome, cancelled, "{}", t.name);
    }
    assert_eq!(report.tests.len(), 2);

    let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv()).collect();
    let finished = events
        .iter()
        .filter(|e| matches!(e, Event::TestFinished { .. }))
        .count();
    assert_eq!(finished, 2, "every selected test gets a TestFinished");
    assert!(events.iter().any(|e| matches!(
        e,
        Event::CleanupFinished { label, error: None, .. } if label == "undo"
    )));
    assert!(matches!(
        events.last(),
        Some(Event::RunFinished {
            outcome: RunOutcome::Cancelled,
            ..
        })
    ));
}
