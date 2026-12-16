//! Cancelling a run: the running test is dropped after the grace period,
//! whether in its body, setup, `before_each` hook or fixture, later tests
//! are skipped, every cleanup still runs, and the event stream ends with a
//! cancelled `RunFinished`, unless the cancel came after the last test.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use apitest::context::{Ctx, Scope};
use apitest::events::{Event, EventSink, RunOutcome, observe_run};
use apitest::suite::{Suite, TestOpts};
use apitest::{Outcome, RunConfig, SuiteReport, run_suite};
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

/// Where [`hanging`] puts the work that hangs.
#[derive(Debug, Clone, Copy)]
enum Phase {
    /// The test's own setup step.
    Setup,
    /// A `before_each` hook.
    BeforeEach,
    /// A test-scoped fixture's setup.
    Fixture,
}

/// Registers a cleanup that sets `cleaned`, signals `started` and then
/// sleeps for a minute.
async fn hang(cx: Ctx, started: Arc<Notify>, cleaned: Arc<AtomicBool>) {
    cx.defer("undo", move |_| async move {
        cleaned.store(true, Ordering::SeqCst);
        Ok(())
    });
    started.notify_one();
    tokio::time::sleep(Duration::from_secs(60)).await;
}

/// A suite with one test whose `phase` hangs (see [`hang`]) and whose body
/// must never run.
fn hanging(phase: Phase, started: &Arc<Notify>, cleaned: &Arc<AtomicBool>) -> Suite {
    let (started, cleaned) = (started.clone(), cleaned.clone());
    let work = move |cx: Ctx| hang(cx, started.clone(), cleaned.clone());
    let body = |_| async { panic!("a cancelled setup does not run the body") };
    match phase {
        Phase::Setup => Suite::new("cancel").test_with(
            "hangs",
            TestOpts::serial().setup(move |cx| {
                let w = work(cx);
                async move {
                    w.await;
                    Ok(())
                }
            }),
            body,
        ),
        Phase::BeforeEach => Suite::new("cancel")
            .before_each(move |cx| {
                let w = work(cx);
                async move {
                    w.await;
                    Ok(())
                }
            })
            .test("hangs", body),
        Phase::Fixture => Suite::new("cancel")
            .fixture("slow", Scope::Test, move |cx| {
                let w = work(cx);
                async move {
                    w.await;
                    Ok(1)
                }
            })
            .test("hangs", body),
    }
}

/// Runs `suite` with hook and test timeouts of a minute and a grace of
/// 100 ms, cancelling it once `started` is signalled. Returns the report
/// and how long the run took.
async fn run_cancelled(suite: &Suite, started: &Arc<Notify>) -> (SuiteReport, Duration) {
    let cfg = RunConfig {
        check_drift: false,
        test_timeout: Duration::from_secs(60),
        hook_timeout: Duration::from_secs(60),
        cancel_grace: Duration::from_millis(100),
        ..RunConfig::new("http://127.0.0.1:9")
    }
    .quiet(true);
    let (cancel, signal) = (cfg.cancel.clone(), Arc::clone(started));
    tokio::spawn(async move {
        signal.notified().await;
        cancel.cancel();
    });

    let begun = Instant::now();
    let report = run_suite(suite, &cfg).await;
    (report, begun.elapsed())
}

/// A cancel drops a test's setup step, `before_each` hook or test fixture
/// after the grace, not after `hook_timeout`, reports the test cancelled and
/// still runs the cleanup registered before the hang.
#[tokio::test]
async fn a_cancel_drops_a_hanging_setup_after_the_grace() {
    for phase in [Phase::Setup, Phase::BeforeEach, Phase::Fixture] {
        let started = Arc::new(Notify::new());
        let cleaned = Arc::default();
        let (report, took) = run_cancelled(&hanging(phase, &started, &cleaned), &started).await;

        assert!(took < Duration::from_secs(30), "{phase:?}: took {took:?}");
        assert!(cleaned.load(Ordering::SeqCst), "{phase:?}: cleanup ran");
        assert_eq!(report.tests.len(), 1, "{phase:?}");
        assert_eq!(
            report.tests[0].outcome,
            Outcome::Skipped {
                reason: "cancelled".into()
            },
            "{phase:?}"
        );
    }
}

/// A cancel that comes after the run's work ended leaves a passed run
/// passed.
#[tokio::test]
async fn a_cancel_after_the_last_test_keeps_the_run_passed() {
    let (sink, mut rx) = EventSink::new();
    let cfg = RunConfig::default().events(sink);
    let cancel = cfg.cancel.clone();
    let run = async move {
        cancel.cancel();
        ((), true)
    };
    observe_run(&[], &cfg, run).await;

    let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv()).collect();
    assert!(matches!(
        events.last(),
        Some(Event::RunFinished {
            outcome: RunOutcome::Passed,
            ..
        })
    ));
}

/// A cancel that comes after the last iteration of a load run, while a VU
/// fixture tears down, cut nothing short: the run is not cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_after_the_last_load_iteration_changes_nothing() {
    use apitest::load::{Executor, LoadPlan, Scenario, run_load};

    let cfg = RunConfig::default().quiet(true);
    let cancel = cfg.cancel.clone();
    let suite = Suite::new("s")
        .fixture_with_teardown(
            "login",
            Scope::Vu,
            |_cx| async { Ok(1) },
            move |_cx| {
                let cancel = cancel.clone();
                async move {
                    cancel.cancel();
                    Ok(())
                }
            },
        )
        .test("t", |_cx| async { Ok(()) });
    let executor = Executor::Iterations {
        vus: 1,
        iterations: 1,
    };
    let plan = LoadPlan::new(suite).scenario(Scenario::new("t", executor));

    let report = run_load(&plan, &cfg).await;

    assert_eq!(report.scenarios[0].iterations.count, 1);
    assert!(!report.cancelled, "{}", report.render());
    assert!(!cfg.cancel.cut_short());
}
