//! Interactive tests under each [`InteractivePolicy`]: held back as skipped or
//! failed, or run; a suite of only held-back tests sets nothing up.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use apitest::interactive::InteractivePolicy;
use apitest::report::junit_xml;
use apitest::suite::{Suite, TestOpts};
use apitest::{Outcome, RunConfig, SuiteReport, run_suite};

/// A run config with `policy`; no request is sent.
fn cfg(policy: InteractivePolicy) -> RunConfig {
    RunConfig {
        interactive: policy,
        check_drift: false,
        ..RunConfig::new("http://127.0.0.1:9")
    }
}

/// A suite with a plain and an interactive test, counting the bodies run.
fn mixed(ran: &Arc<AtomicUsize>) -> Suite {
    let (a, b) = (ran.clone(), ran.clone());
    Suite::new("mixed")
        .test_with("manual check", TestOpts::interactive(), move |_| {
            let ran = a.clone();
            async move {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .test("plain", move |_| {
            let ran = b.clone();
            async move {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
}

/// The outcome of test `name`.
fn outcome<'a>(report: &'a SuiteReport, name: &str) -> &'a Outcome {
    &report
        .tests
        .iter()
        .find(|t| t.name == name)
        .unwrap()
        .outcome
}

#[tokio::test]
async fn skip_reports_interactive_tests_as_skipped() {
    let ran = Arc::new(AtomicUsize::new(0));
    let report = run_suite(&mixed(&ran), &cfg(InteractivePolicy::Skip)).await;
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert_eq!(*outcome(&report, "plain"), Outcome::Passed);
    assert_eq!(
        *outcome(&report, "manual check"),
        Outcome::Skipped {
            reason: "interactive (non-interactive run)".into()
        }
    );
    let names: Vec<_> = report.tests.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["manual check", "plain"], "suite order is kept");
    assert!(report.passed());
    assert!(junit_xml(&[report]).contains("interactive (non-interactive run)"));
}

#[tokio::test]
async fn fail_fails_interactive_tests() {
    let ran = Arc::new(AtomicUsize::new(0));
    let report = run_suite(&mixed(&ran), &cfg(InteractivePolicy::Fail)).await;
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    let Outcome::Failed { message, .. } = outcome(&report, "manual check") else {
        panic!("{:?}", report.tests);
    };
    assert!(
        message.contains("interactive policy is `fail`"),
        "{message}"
    );
    assert!(!report.passed());
}

#[tokio::test]
async fn ask_runs_interactive_tests() {
    let ran = Arc::new(AtomicUsize::new(0));
    let report = run_suite(&mixed(&ran), &cfg(InteractivePolicy::Ask)).await;
    assert_eq!(ran.load(Ordering::SeqCst), 2);
    assert!(report.passed());
}

#[tokio::test]
async fn an_all_interactive_suite_sets_nothing_up() {
    let setups = Arc::new(AtomicUsize::new(0));
    let (a, b) = (setups.clone(), setups.clone());
    let suite = Suite::new("manual")
        .before_all(move |_| {
            let setups = a.clone();
            async move {
                setups.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .fixture("token", apitest::Scope::Run, move |_| {
            let setups = b.clone();
            async move {
                setups.fetch_add(1, Ordering::SeqCst);
                Ok("t")
            }
        })
        .test_with("look at the inbox", TestOpts::interactive(), |_| async {
            Ok(())
        });

    let report = run_suite(&suite, &cfg(InteractivePolicy::Skip)).await;
    assert_eq!(setups.load(Ordering::SeqCst), 0);
    assert!(!report.not_run);
    assert!(matches!(
        outcome(&report, "look at the inbox"),
        Outcome::Skipped { .. }
    ));
}

#[cfg(feature = "load")]
#[tokio::test]
async fn load_refuses_an_interactive_scenario() {
    use apitest::load::{Executor, LoadPlan, Scenario, run_load};

    let ran = Arc::new(AtomicUsize::new(0));
    let executor = Executor::Iterations {
        vus: 1,
        iterations: 1,
    };
    let plan = LoadPlan::new(mixed(&ran)).scenario(Scenario::new("manual check", executor));
    let report = run_load(&plan, &cfg(InteractivePolicy::Ask)).await;
    let error = report.setup_error.unwrap_or_default();
    assert!(error.contains("is interactive"), "{error}");
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}
