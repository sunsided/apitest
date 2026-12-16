//! Behavioural tests of the runner: contract drift, guaranteed cleanup,
//! scheduling, lockfile, reports and load.

/// The billing suite written in Rust, plus the paths to its specs and script versions.
#[path = "../support/rust_suite.rs"]
pub(crate) mod rust_suite;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use apitest::contract::{Lockfile, Severity};
use apitest::load::{Executor, LoadPlan, Scenario, run_load};
use apitest::prelude::*;
use apitest::report::{Outcome, junit_xml};
use apitest::runner::check_drift;
use apitest::script::{LoadOptions, load_suites};

use crate::demo;

/// Starts the billing service in the given version.
async fn server(v: demo::Variant) -> TestServer {
    TestServer::axum(demo::app(v)).await.unwrap()
}

/// A quiet run config against `srv` with the demo credentials as variables.
fn cfg(srv: &TestServer) -> RunConfig {
    RunConfig::new(srv.base_url())
        .var("API_USER", "demo")
        .var("API_PASS", "secret")
        .quiet(true)
}

/// The service's leftover counters (`{"tokens": n, "invoices": n}`).
async fn stats(srv: &TestServer) -> Value {
    reqwest::get(format!("{}/_stats", srv.base_url()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Against the pinned version the suite passes and leaves no tokens or invoices behind.
#[tokio::test(flavor = "multi_thread")]
async fn passes_and_cleans_up_against_pinned_version() {
    let srv = server(demo::Variant::V1_0).await;
    let report = run_suite(&rust_suite::billing_suite().unwrap(), &cfg(&srv)).await;
    report.assert_passed();
    assert_eq!(
        stats(&srv).await,
        json!({ "tokens": 0, "invoices": 0 }),
        "teardown must leave nothing behind"
    );
}

/// A compatible 1.1 passes; its additions are reported as informational drift.
#[tokio::test(flavor = "multi_thread")]
async fn compatible_minor_version_passes() {
    let srv = server(demo::Variant::V1_1).await;
    let report = run_suite(&rust_suite::billing_suite().unwrap(), &cfg(&srv)).await;
    report.assert_passed();
    let drift = &report.drift[0];
    assert_eq!(drift.live_version, "1.1.0");
    assert!(!drift.is_breaking());
    assert!(
        drift
            .findings
            .iter()
            .any(|f| f.location.contains("due_date") && f.severity == Severity::Info)
    );
}

/// A breaking 2.0 fails the suite during setup with the breaking findings listed,
/// skips every test and therefore creates nothing.
#[tokio::test(flavor = "multi_thread")]
async fn breaking_major_version_fails_loudly_before_any_test_runs() {
    let srv = server(demo::Variant::V2_0).await;
    let report = run_suite(&rust_suite::billing_suite().unwrap(), &cfg(&srv)).await;
    assert!(!report.passed());
    assert!(
        report
            .setup_error
            .as_deref()
            .unwrap()
            .contains("incompatible")
    );
    assert!(
        report
            .tests
            .iter()
            .all(|t| matches!(t.outcome, Outcome::Skipped { .. }))
    );
    let breaking: Vec<_> = report.drift[0]
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Breaking)
        .map(|f| format!("{} @ {}: {}", f.operation, f.location, f.message))
        .collect();
    println!("{}", report.render());
    assert!(
        breaking
            .iter()
            .any(|f| f.contains("createInvoice @ request.amount_cents")),
        "{breaking:#?}"
    );
    assert!(
        breaking
            .iter()
            .any(|f| f.contains("response 201.amount: property removed")),
        "{breaking:#?}"
    );
    assert!(
        breaking
            .iter()
            .any(|f| f.contains("response 200.id: type changed")),
        "{breaking:#?}"
    );
    // No test ran, so nothing was created.
    assert_eq!(stats(&srv).await, json!({ "tokens": 0, "invoices": 0 }));
}

/// With the drift check off, validating responses against the pinned contract still
/// catches the 2.0 payload, and cleanup still runs.
#[tokio::test(flavor = "multi_thread")]
async fn runtime_validation_catches_drift_when_drift_check_is_off() {
    let srv = server(demo::Variant::V2_0).await;
    let mut c = cfg(&srv);
    c.check_drift = false;
    let suite = rust_suite::billing_suite().unwrap().test(
        "v2 payload against v1 contract",
        |cx| async move {
            // Create with the v2 field name via a raw request, then read it through the pinned contract.
            let raw = cx
                .request("POST", "/invoices")
                .json(json!({ "amount_cents": 5, "currency": "EUR" }))
                .send()
                .await?
                .expect(201)?;
            let id = raw.pointer("/id").cloned().unwrap();
            let cleanup_id = id.clone();
            cx.defer("delete", move |cx| async move {
                cx.request("DELETE", "/invoices/{id}")
                    .path("id", cleanup_id)
                    .send()
                    .await?
                    .expect(204)?;
                Ok(())
            });
            cx.call("billing", "getInvoice")?
                .path("id", id)
                .send()
                .await?;
            Ok(())
        },
    );
    let report = run_suite(&suite, &c).await;
    let t = report
        .tests
        .iter()
        .find(|t| t.name == "v2 payload against v1 contract")
        .unwrap();
    let Outcome::Failed { message, .. } = &t.outcome else {
        panic!("expected failure, got {:?}", t.outcome)
    };
    println!("{message}");
    assert!(
        message.contains("contract violation: response 200 of getInvoice"),
        "{message}"
    );
    assert!(message.contains("/id"), "{message}");
    assert_eq!(stats(&srv).await, json!({ "tokens": 0, "invoices": 0 }));
}

/// A cleanup registered inside a fixture's setup runs when that setup fails
/// afterwards, at suite, VU and test scope, although the fixture's own
/// teardown is never registered.
#[tokio::test(flavor = "multi_thread")]
async fn cleanups_of_a_failing_fixture_setup_still_run() {
    for scope in [Scope::Suite, Scope::Vu, Scope::Test] {
        let cleaned = Arc::new(AtomicUsize::new(0));
        let torn_down = Arc::new(AtomicUsize::new(0));
        let (c, t) = (cleaned.clone(), torn_down.clone());
        let suite = Suite::new("half-built")
            .fixture_with_teardown(
                "account",
                scope,
                move |cx| {
                    let c = c.clone();
                    async move {
                        cx.defer("delete account", move |_| async move {
                            c.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        });
                        Err::<(), _>(anyhow!("confirmation failed"))
                    }
                },
                move |_| {
                    let t = t.clone();
                    async move {
                        t.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
            )
            .test("needs the account", |_| async move { Ok(()) });

        let report = run_suite(&suite, &RunConfig::new("http://127.0.0.1:9").quiet(true)).await;

        assert!(!report.passed(), "{scope}");
        assert_eq!(
            cleaned.load(Ordering::SeqCst),
            1,
            "{scope}: deferred cleanup"
        );
        assert_eq!(
            torn_down.load(Ordering::SeqCst),
            0,
            "{scope}: fixture teardown"
        );
    }
}

/// Creates an invoice and defers its deletion, the cleanup the failing tests rely on.
async fn create_invoice_with_cleanup(cx: Ctx) -> Result<()> {
    let inv = cx
        .call("billing", "createInvoice")?
        .json(json!({ "amount": 7, "currency": "EUR" }))
        .send()
        .await?
        .expect(201)?;
    let id = inv.pointer("/id").cloned().unwrap();
    cx.defer("delete", move |cx| async move {
        cx.call("billing", "deleteInvoice")?
            .path("id", id)
            .send()
            .await?
            .expect(204)?;
        Ok(())
    });

    anyhow::Ok(())
}

/// Suite fixture: logs in as `demo` and installs the token as the default header.
async fn log_in(cx: Ctx) -> Result<String> {
    let t = cx
        .call("billing", "issueToken")?
        .form(&[("user", "demo"), ("pass", "secret")])
        .send()
        .await?
        .expect(200)?;
    let tok = t
        .pointer("/access_token")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();

    cx.default_header("Authorization", format!("Bearer {tok}"));
    Ok(tok)
}

/// Teardown of [`log_in`]: revokes the suite's token.
async fn revoke_token(cx: Ctx) -> Result<()> {
    cx.call("billing", "revokeToken")?
        .send()
        .await?
        .expect(204)?;
    Ok(())
}

/// A suite whose three tests each create an invoice and then fail, panic or time out.
fn failing_suite() -> Suite {
    Suite::new("cleanup")
        .pinned("billing", rust_suite::specs_dir().join("billing-1.0.yaml"))
        .unwrap()
        .fixture_with_teardown("token", Scope::Suite, log_in, revoke_token)
        .test("fails", |cx| async move {
            create_invoice_with_cleanup(cx).await?;
            bail!("boom")
        })
        .test("panics", |cx| async move {
            create_invoice_with_cleanup(cx).await?;
            panic!("kaboom")
        })
        .test_with(
            "times out",
            TestOpts::serial().timeout(Duration::from_millis(200)),
            |cx| async move {
                create_invoice_with_cleanup(cx).await?;
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(())
            },
        )
}

/// Deferred cleanups and fixture teardowns run whether a test fails, panics or times out,
/// and none of them reports an error.
#[tokio::test(flavor = "multi_thread")]
async fn cleanups_run_after_failures_panics_and_timeouts() {
    let srv = server(demo::Variant::V1_0).await;
    let report = run_suite(&failing_suite(), &cfg(&srv)).await;
    let msgs: Vec<String> = report
        .tests
        .iter()
        .map(|t| match &t.outcome {
            Outcome::Failed { message, .. } => message.clone(),
            o => format!("{o:?}"),
        })
        .collect();

    assert!(msgs[0].contains("boom"));
    assert!(msgs[1].contains("panicked: kaboom"));
    assert!(msgs[2].contains("timed out"));
    assert!(
        report.tests.iter().all(|t| t.teardown_errors.is_empty()),
        "{}",
        report.render()
    );
    assert_eq!(stats(&srv).await, json!({ "tokens": 0, "invoices": 0 }));
}

/// Shared counters the scheduling tests update while they run.
#[derive(Clone, Default)]
struct Gauges {
    /// Parallel tests running right now.
    running: Arc<AtomicUsize>,
    /// Highest value [`Gauges::running`] reached.
    max_seen: Arc<AtomicUsize>,
    /// What the serial test saw in [`Gauges::running`]; must stay 0.
    serial_saw_others: Arc<AtomicUsize>,
    /// Resource-sharing tests running right now.
    shared: Arc<AtomicUsize>,
    /// How often a resource-sharing test found another one running; must stay 0.
    overlap: Arc<AtomicUsize>,
}

/// Adds four parallel tests that each stay running for 150 ms and record the overlap.
fn with_parallel_tests(mut suite: Suite, g: &Gauges) -> Suite {
    for i in 0..4 {
        let (r, m) = (g.running.clone(), g.max_seen.clone());
        suite = suite.test_with(&format!("parallel {i}"), TestOpts::parallel(), move |_| {
            let (r, m) = (r.clone(), m.clone());
            async move {
                let now = r.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(150)).await;
                r.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }
        });
    }

    suite
}

/// Adds a serial test that records how many parallel tests were running alongside it.
fn with_serial_test(suite: Suite, g: &Gauges) -> Suite {
    let (r, s) = (g.running.clone(), g.serial_saw_others.clone());
    suite.test_with("serial", TestOpts::serial(), move |_| {
        let (r, s) = (r.clone(), s.clone());
        async move {
            s.store(r.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(())
        }
    })
}

/// Adds two parallel tests sharing the `db` resource that count any overlap.
fn with_resource_tests(mut suite: Suite, g: &Gauges) -> Suite {
    for i in 0..2 {
        let (sh, ov) = (g.shared.clone(), g.overlap.clone());
        suite = suite.test_with(
            &format!("db {i}"),
            TestOpts::parallel().resource("db"),
            move |_| {
                let (sh, ov) = (sh.clone(), ov.clone());
                async move {
                    if sh.fetch_add(1, Ordering::SeqCst) > 0 {
                        ov.fetch_add(1, Ordering::SeqCst);
                    }

                    tokio::time::sleep(Duration::from_millis(100)).await;
                    sh.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        );
    }

    suite
}

/// Parallel tests overlap, a serial test runs alone, tests sharing a resource are
/// serialized, and the report keeps declaration order.
#[tokio::test(flavor = "multi_thread")]
async fn serial_tests_run_alone_and_parallel_tests_overlap() {
    let g = Gauges::default();
    let suite = with_parallel_tests(Suite::new("sched"), &g);
    let suite = with_serial_test(suite, &g);
    // Two parallel tests sharing a resource must not overlap.
    let suite = with_resource_tests(suite, &g);
    let mut c = RunConfig::new("http://127.0.0.1:9");
    c.max_parallel = 8;

    let report = run_suite(&suite, &c).await;
    report.assert_passed();

    // The gauges prove the schedule; no wall-clock bound, which fails on a
    // loaded machine without saying anything about scheduling.
    assert_eq!(
        g.max_seen.load(Ordering::SeqCst),
        4,
        "parallel tests should overlap"
    );
    assert_eq!(
        g.serial_saw_others.load(Ordering::SeqCst),
        0,
        "serial test must run alone"
    );
    assert_eq!(
        g.overlap.load(Ordering::SeqCst),
        0,
        "resource lock must serialize"
    );
    // Report order follows declaration order, not completion order.
    assert_eq!(report.tests[4].name, "serial");
}

/// A contract nothing is compared with says so, and with the drift check off
/// a live spec that cannot be fetched is noted instead of stopping the tests.
#[tokio::test(flavor = "multi_thread")]
async fn unchecked_drift_is_noted_and_never_blocks_a_disabled_check() {
    let srv = server(demo::Variant::V1_0).await;
    let pinned = || Contract::pinned("billing", rust_suite::specs_dir().join("billing-1.0.yaml"));
    let suite = |c: Contract| {
        Suite::new("s")
            .contract(c)
            .test("runs", |_cx| async { Ok(()) })
    };

    let report = run_suite(&suite(pinned().unwrap()), &cfg(&srv)).await;
    report.assert_passed();
    assert_eq!(
        report.notes,
        ["contract billing: pinned v1.0.0, no live spec (drift check skipped)"]
    );
    assert!(
        report.render().contains("no live spec"),
        "{}",
        report.render()
    );

    // Nothing listens there.
    let unreachable = || {
        pinned()
            .unwrap()
            .live_spec("http://127.0.0.1:1/openapi.json")
    };
    let report = run_suite(&suite(unreachable()), &cfg(&srv)).await;
    assert!(report.setup_error.is_some(), "{}", report.render());

    let mut off = cfg(&srv);
    off.check_drift = false;
    let report = run_suite(&suite(unreachable()), &off).await;
    report.assert_passed();
    assert!(
        report.notes[0].starts_with("drift not checked, the contract check failed"),
        "{:?}",
        report.notes
    );
}

/// A run that failed leaves the lockfile as it was, whether a test, a suite
/// fixture or a cleanup on the suite's scope failed: it shows what went
/// wrong, not what the suite depends on. The last report says why.
#[tokio::test(flavor = "multi_thread")]
async fn lockfile_is_not_updated_by_a_failed_run() {
    let dir = std::env::temp_dir().join(format!("apitest-lock-failed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lock = dir.join("apitest.lock.nova");
    let _ = std::fs::remove_file(&lock);

    let srv = server(demo::Variant::V1_0).await;
    let c = cfg(&srv).lockfile(&lock).update_lock(true);
    run_suite(&rust_suite::billing_suite().unwrap(), &c)
        .await
        .assert_passed();
    let before = std::fs::read_to_string(&lock).unwrap();

    let pay = |cx: Ctx| async move {
        cx.call("billing", "payInvoice")?
            .path("id", 999_999)
            .send()
            .await?
            .expect(200)?;
        Ok(())
    };
    let failed_test = rust_suite::billing_suite()
        .unwrap()
        .test("pays an invoice that is not there", pay);
    let pinned = || Contract::pinned("billing", rust_suite::specs_dir().join("billing-1.0.yaml"));
    let broken_fixture = Suite::new("fixture")
        .contract(pinned().unwrap())
        .fixture("paid", Scope::Suite, pay)
        .test("never runs", |_cx| async { Ok(()) });
    let broken_cleanup = Suite::new("cleanup")
        .contract(pinned().unwrap())
        .fixture("unpaid", Scope::Suite, move |cx| async move {
            cx.defer("pay", pay);
            Ok(())
        })
        .test("runs", |_cx| async { Ok(()) });
    for (suite, why) in [
        (failed_test, "1 test failed"),
        (broken_fixture, "1 suite setup failed"),
        (broken_cleanup, "1 suite teardown failed"),
    ] {
        let report = run_suite(&suite, &c).await;
        assert!(!report.passed(), "{}", report.render());
        assert!(
            report
                .notes
                .contains(&format!("lockfile not updated: {why}")),
            "{:?}",
            report.notes
        );
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), before);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The lockfile records the operations, fields and statuses the suite used, and later
/// drift checks only cover that surface.
#[tokio::test(flavor = "multi_thread")]
async fn lockfile_records_used_surface_and_narrows_drift_checks() {
    let dir = std::env::temp_dir().join(format!("apitest-lock-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lock = dir.join("apitest.lock.nova");
    let _ = std::fs::remove_file(&lock);

    let srv = server(demo::Variant::V1_0).await;
    let c = cfg(&srv).lockfile(&lock).update_lock(true);
    run_suite(&rust_suite::billing_suite().unwrap(), &c)
        .await
        .assert_passed();

    let text = std::fs::read_to_string(&lock).unwrap();
    println!("{text}");
    let parsed = Lockfile::load(&lock).unwrap().unwrap();
    let used = &parsed.contract["billing"].used;
    let create = used.iter().find(|u| u.op == "createInvoice").unwrap();
    assert!(create.request_fields.contains("amount"));
    assert!(create.statuses.contains(&201));
    assert!(used.iter().all(|u| u.op != "payInvoice"));

    // With the lockfile, only used operations are checked against the live spec.
    let srv11 = server(demo::Variant::V1_1).await;
    let report = run_suite(
        &rust_suite::billing_suite().unwrap(),
        &cfg(&srv11).lockfile(&lock),
    )
    .await;
    report.assert_passed();
    assert!(
        report.drift[0].scope.contains("from lockfile"),
        "{}",
        report.drift[0].scope
    );
}

/// A live document handed over in-process is diffed like a fetched one.
#[tokio::test(flavor = "multi_thread")]
async fn utoipa_style_in_process_live_document() {
    let srv = server(demo::Variant::V1_0).await;
    // With utoipa this would be `serde_json::to_value(ApiDoc::openapi())?`.
    let doc: Value = serde_saphyr::from_str(
        &std::fs::read_to_string(rust_suite::specs_dir().join("billing-2.0.yaml")).unwrap(),
    )
    .unwrap();
    let mut suite = rust_suite::billing_suite().unwrap();
    let pinned =
        Contract::pinned("billing", rust_suite::specs_dir().join("billing-1.0.yaml")).unwrap();
    suite.contracts = vec![Arc::new(pinned.live_document(doc))];
    let report = run_suite(&suite, &cfg(&srv)).await;
    assert!(report.drift[0].is_breaking());
    assert_eq!(report.drift[0].source, "in-process document");
}

/// Each selected drift target gets its own report; a breaking named target fails
/// the suite, and a target without a spec for the contract is skipped.
#[tokio::test(flavor = "multi_thread")]
async fn named_drift_targets_are_checked_and_reported_separately() {
    let srv = server(demo::Variant::V1_0).await;
    let specs = rust_suite::specs_dir();
    let c = cfg(&srv)
        .drift_target(
            "qa",
            DriftTarget::new().file("billing", specs.join("billing-1.1.yaml")),
        )
        .drift_target(
            "prod",
            DriftTarget::new().file("billing", specs.join("billing-2.0.yaml")),
        )
        // No spec for billing, only for a contract this suite lacks: skipped.
        .drift_target(
            "hub",
            DriftTarget::new().file("hub", specs.join("billing-2.0.yaml")),
        )
        .drift_against(["all"]);
    let report = run_suite(&rust_suite::billing_suite().unwrap(), &c).await;

    let seen: Vec<_> = report
        .drift
        .iter()
        .map(|d| (d.target.as_str(), d.live_version.as_str(), d.is_breaking()))
        .collect();
    assert_eq!(
        seen,
        [
            ("live", "1.0.0", false),
            ("prod", "2.0.0", true),
            ("qa", "1.1.0", false)
        ]
    );
    let err = report.setup_error.as_deref().unwrap();
    assert!(
        err.contains("compared spec(s) are incompatible with pinned contract(s): billing @ prod"),
        "{err}"
    );
    assert!(
        report
            .tests
            .iter()
            .all(|t| matches!(t.outcome, Outcome::Skipped { .. }))
    );

    let xml = junit_xml(&[report]);
    assert!(xml.contains(r#"name="[contract] billing""#));
    assert!(xml.contains(r#"name="[contract] billing @ prod""#));
    assert!(xml.contains(r#"message="prod spec v2.0.0 is incompatible"#));
}

/// Selecting only a file target fetches nothing, so no service is needed.
#[tokio::test(flavor = "multi_thread")]
async fn file_drift_target_needs_no_running_service() {
    // Nothing listens here.
    let c = RunConfig::new("http://127.0.0.1:9")
        .drift_target(
            "prod",
            DriftTarget::new().file("billing", rust_suite::specs_dir().join("billing-1.1.yaml")),
        )
        .drift_against(["prod"]);
    let suite = rust_suite::billing_suite().unwrap();

    let drift = check_drift(&suite.contracts, &c).await.unwrap();
    assert_eq!(drift.len(), 1);
    assert_eq!(drift[0].target, "prod");
    assert!(!drift[0].is_breaking());
    assert!(drift[0].source.ends_with("billing-1.1.yaml"));

    // The live target, by contrast, does need the service.
    let err = check_drift(&suite.contracts, &c.clone().drift_against(["live"]))
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("loading the 'live' spec of contract 'billing'"),
        "{err:#}"
    );
}

/// The `JUnit` report contains the contract failure and the skipped tests.
#[tokio::test(flavor = "multi_thread")]
async fn junit_report_is_well_formed_enough() {
    let srv = server(demo::Variant::V2_0).await;
    let report = run_suite(&rust_suite::billing_suite().unwrap(), &cfg(&srv)).await;
    let xml = junit_xml(&[report]);
    assert!(xml.starts_with("<?xml"));
    assert!(xml.contains(r#"name="[contract] billing""#));
    assert!(xml.contains(r#"<failure type="ContractDrift""#));
    assert!(xml.contains("<skipped"));
}

/// The Rhai and JS versions of the suite pass and clean up like the Rust one.
#[tokio::test(flavor = "multi_thread")]
async fn script_suites_pass_and_clean_up() {
    for file in ["billing.rhai", "billing.js"] {
        let srv = server(demo::Variant::V1_0).await;
        let suites = load_suites(
            &rust_suite::suites_dir().join(file),
            &LoadOptions {
                js_workers: 2,
                ..Default::default()
            },
        )
        .unwrap();
        for s in &suites {
            run_suite(s, &cfg(&srv)).await.assert_passed();
        }
        assert_eq!(
            stats(&srv).await,
            json!({ "tokens": 0, "invoices": 0 }),
            "{file}"
        );
    }
}

/// Load scenarios reuse functional tests, meet their thresholds and still clean up.
#[tokio::test(flavor = "multi_thread")]
async fn load_reuses_functional_tests() {
    let srv = server(demo::Variant::V1_0).await;
    let plan = LoadPlan::new(rust_suite::billing_suite().unwrap())
        .scenario(
            Scenario::new(
                "create and fetch invoice",
                Executor::ConstantVus {
                    vus: 4,
                    duration: Duration::from_millis(800),
                },
            )
            .threshold("iterations.error_rate == 0")
            .unwrap()
            .threshold("http.p95 < 500ms")
            .unwrap(),
        )
        .scenario(Scenario::new(
            "unknown invoice is 404",
            Executor::Iterations {
                vus: 2,
                iterations: 20,
            },
        ));
    let mut c = cfg(&srv);
    c.validate_every = 10;
    let report = run_load(&plan, &c).await;
    println!("{}", report.render());
    assert!(report.passed(), "{}", report.render());
    assert!(report.scenarios[0].iterations.count > 10);
    assert_eq!(report.scenarios[1].iterations.count, 20);
    assert_eq!(stats(&srv).await, json!({ "tokens": 0, "invoices": 0 }));
}

/// A ramping JS load run gives each virtual user its own runtime and login, and cleans up.
#[tokio::test(flavor = "multi_thread")]
async fn js_load_with_one_runtime_per_vu_and_vu_scoped_login() {
    let srv = server(demo::Variant::V1_0).await;
    let suite = load_suites(
        &rust_suite::suites_dir().join("billing.js"),
        &LoadOptions {
            js_workers: 4,
            ..Default::default()
        },
    )
    .unwrap()
    .remove(0);
    let plan = LoadPlan::new(suite).scenario(
        Scenario::new(
            "create and fetch invoice",
            Executor::RampingVus {
                stages: vec![
                    Stage {
                        duration: Duration::from_millis(300),
                        target: 4,
                    },
                    Stage {
                        duration: Duration::from_millis(300),
                        target: 0,
                    },
                ],
            },
        )
        .threshold("iterations.error_rate < 1%")
        .unwrap(),
    );
    let report = run_load(&plan, &cfg(&srv)).await;
    println!("{}", report.render());
    assert!(report.passed(), "{}", report.render());
    assert_eq!(stats(&srv).await, json!({ "tokens": 0, "invoices": 0 }));
}

/// A suite in which the filter selects no test runs nothing of its own: no
/// hooks, no drift check against its (unreachable) live spec.
#[tokio::test]
async fn a_suite_without_selected_tests_does_not_run() {
    let hooks = Arc::new(AtomicUsize::new(0));
    let (before, after) = (hooks.clone(), hooks.clone());
    let suite = Suite::new("idle")
        .before_all(move |_cx| {
            before.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        })
        .after_all(move |_cx| {
            after.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        })
        .test("works", |_cx| async { Ok(()) });
    let mut c = RunConfig::new("http://127.0.0.1:1").quiet(true);
    c.only = vec!["something else".into()];

    let report = run_suite(&suite, &c).await;

    assert_eq!(hooks.load(Ordering::SeqCst), 0);
    assert!(report.not_run && report.passed() && report.tests.is_empty());
    assert_eq!(serde_json::to_value(&report).unwrap()["not_run"], true);
    assert!(
        report.render().contains("no test selected"),
        "{}",
        report.render()
    );
    assert!(!report.render().contains("PASSED"), "{}", report.render());

    c.only = vec![];
    let report = run_suite(&suite, &c).await;
    assert_eq!(hooks.load(Ordering::SeqCst), 2);
    assert!(!report.not_run);
    assert!(
        serde_json::to_value(&report)
            .unwrap()
            .get("not_run")
            .is_none()
    );
    assert!(report.render().contains("PASSED"), "{}", report.render());
}

/// An exact selection runs only the named harness ids, not every test whose
/// name contains one; setting it together with `only` fails the run setup
/// instead of picking one of them.
#[tokio::test]
async fn exact_selection_runs_only_the_named_tests() {
    let suite = Suite::new("invoices")
        .test("create", |_cx| async { Ok(()) })
        .test("create_invoice_twice", |_cx| async { Ok(()) });
    let mut c = RunConfig::new("http://127.0.0.1:1").quiet(true);
    c.select = apitest::Selection::Exact(["invoices::create".to_string()].into());

    let report = run_suite(&suite, &c).await;
    let names: Vec<_> = report.tests.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["create"]);
    assert!(report.passed(), "{}", report.render());

    c.only = vec!["create".into()];
    let report = run_suite(&suite, &c).await;
    assert_eq!(report.tests.len(), 2);
    assert!(
        report
            .tests
            .iter()
            .all(|t| matches!(t.outcome, Outcome::Skipped { .. }))
    );
    let error = report.setup_error.as_deref().unwrap_or_default();
    assert!(error.contains("`only` and `select`"), "{error}");
}

/// JavaScript `assertEq` compares JSON values: object members in any order,
/// array elements in order, and the failure shows both sides as JSON.
#[tokio::test(flavor = "multi_thread")]
async fn js_assert_eq_ignores_member_order() {
    let js = r#"
        const s = suite("js");
        s.test("same", () => {
            assertEq({ id: 1, name: "a", tags: [{ x: 1, y: 2 }] }, { tags: [{ y: 2, x: 1 }], name: "a", id: 1 });
        });
        s.test("array order", () => { assertEq([1, 2], [2, 1], "order"); });
        s.test("missing member", () => { assertEq({ id: 1 }, { id: 1, name: "a" }); });
    "#;
    let suites = apitest::script::js::load_str(js, std::path::Path::new("."), 1).unwrap();
    // These tests send no request; nothing listens on the discard port.
    let report = run_suite(
        &suites[0],
        &RunConfig::new("http://127.0.0.1:9").quiet(true),
    )
    .await;

    assert!(
        matches!(report.tests[0].outcome, Outcome::Passed),
        "{:?}",
        report.tests[0].outcome
    );
    for (i, expected) in [
        (1, "order: [1,2] !== [2,1]"),
        (2, r#"assertEq failed: {"id":1} !== {"id":1,"name":"a"}"#),
    ] {
        let Outcome::Failed { message, .. } = &report.tests[i].outcome else {
            panic!("test {i} should fail: {:?}", report.tests[i].outcome)
        };
        assert!(message.contains(expected), "{message}");
    }
}

/// `expect` and the equality assertion take a message that leads the failure,
/// in Rhai and in JavaScript alike.
#[tokio::test(flavor = "multi_thread")]
async fn script_assertions_take_a_message() {
    let srv = server(demo::Variant::V1_0).await;
    let js = r#"
        const s = suite("js");
        s.test("status", (cx) => { cx.http("GET", "/_stats").expect(401, "must be refused"); });
        s.test("equality", () => { assertEq(1, 2, "ids differ"); });
        s.test("no message", (cx) => { cx.http("GET", "/_stats").expect(401); });
    "#;
    let rhai = r#"
        let s = suite("rhai");
        s.test("status", |cx| { cx.http("GET", "/_stats").expect(401, "must be refused"); });
        s.test("equality", |cx| { assert_eq(1, 2, "ids differ"); });
        s.test("no message", |cx| { cx.http("GET", "/_stats").expect(401); });
        s
    "#;
    let here = std::path::Path::new(".");
    let mut suites = apitest::script::js::load_str(js, here, 1).unwrap();
    suites.extend(apitest::script::rhai::load_str(rhai, here).unwrap());

    for s in &suites {
        let report = run_suite(s, &cfg(&srv)).await;
        let message = |i: usize| match &report.tests[i].outcome {
            Outcome::Failed { message, .. } => message.clone(),
            other => panic!("{}: {other:?}", s.name),
        };
        assert!(
            message(0).contains("must be refused: expected status 401, got 200"),
            "{}: {}",
            s.name,
            message(0)
        );
        assert!(
            message(1).contains("ids differ: 1 !"),
            "{}: {}",
            s.name,
            message(1)
        );
        assert!(
            message(2).contains("expected status 401, got 200") && !message(2).contains("refused"),
            "{}: {}",
            s.name,
            message(2)
        );
    }
}

/// The test-data helpers of the script frontends: unique values everywhere,
/// and in Rhai also the regex capture and the dates it has no means for.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_have_test_data_helpers() {
    let js = r#"
        const s = suite("js");
        s.test("unique", () => {
            const [a, b] = [unique("user"), unique("user")];
            assert(a !== b && a.startsWith("user-"), a);
            assert(uniqueEmail("u").endsWith("@example.test"));
        });
    "#;
    let rhai = r#"
        let s = suite("rhai");
        s.test("unique", |cx| {
            let a = unique("user");
            assert(a != unique("user") && a.starts_with("user-"), a);
            assert(unique_email("u").ends_with("@example.test"));
        });
        s.test("capture", |cx| {
            let mail = "Open https://app.test/confirm?token=aB3-x_9&lang=en now";
            assert_eq(re_capture(mail, "token=([\\w-]+)"), "aB3-x_9");
            assert_eq(re_capture(mail, "https://\\S+"), "https://app.test/confirm?token=aB3-x_9&lang=en");
            assert(re_capture(mail, "code=(\\d+)") == ());
        });
        s.test("dates", |cx| {
            // Midnight may fall between the calls.
            let before = today();
            let n = now();
            assert(n.starts_with(before) || n.starts_with(today()), n);
            assert_eq(date_add(n, #{ days: 1, hours: -24 }), n);
            assert_eq(date_add("2024-02-28", #{ days: 2 }), "2024-03-01");
            assert_eq(date_add("2026-12-31T23:00:00Z", #{ hours: 1, minutes: 30 }), "2027-01-01T00:30:00Z");
        });
        s.test("bad unit", |cx| { date_add(today(), #{ weeks: 1 }); });
        s.test("bad pattern", |cx| { re_capture("x", "("); });
        s
    "#;
    let here = std::path::Path::new(".");
    let mut suites = apitest::script::js::load_str(js, here, 1).unwrap();
    suites.extend(apitest::script::rhai::load_str(rhai, here).unwrap());

    let c = RunConfig::default().quiet(true);
    let js = run_suite(&suites[0], &c).await;
    js.assert_passed();
    let rhai = run_suite(&suites[1], &c).await;
    assert_eq!(rhai.counts(), (3, 2, 0), "{}", rhai.render());
    assert!(
        rhai.render().contains("unknown unit 'weeks'"),
        "{}",
        rhai.render()
    );
    assert!(
        rhai.render().contains("invalid pattern"),
        "{}",
        rhai.render()
    );
}

/// A script that loops past its timeout is stopped: the test fails as timed
/// out and the next one still gets the (single) JS worker.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_times_out_is_stopped() {
    let js = r#"
        const s = suite("js");
        s.test("spins", { timeout_ms: 200 }, () => { while (true) {} });
        s.test("after", () => {});
    "#;
    let rhai = r#"
        let s = suite("rhai");
        s.test("spins", #{ timeout_ms: 200 }, |cx| { loop {} });
        s.test("after", |cx| {});
        s
    "#;
    let here = std::path::Path::new(".");
    let mut suites = apitest::script::js::load_str(js, here, 1).unwrap();
    suites.extend(apitest::script::rhai::load_str(rhai, here).unwrap());

    let c = RunConfig::default().quiet(true);
    for s in &suites {
        let started = Instant::now();
        let report = run_suite(s, &c).await;
        assert!(started.elapsed() < Duration::from_secs(10), "{}", s.name);
        assert!(
            matches!(&report.tests[0].outcome, Outcome::Failed { message, .. } if message.contains("timed out")),
            "{}: {:?}",
            s.name,
            report.tests[0].outcome
        );
        assert_eq!(report.tests[1].outcome, Outcome::Passed, "{}", s.name);
    }
}

/// `sleep` and `eventually` stop when their test times out: the test ends
/// near its timeout, and the cleanup it deferred runs on the freed worker
/// instead of timing out behind the sleep.
#[tokio::test(flavor = "multi_thread")]
async fn sleep_and_eventually_stop_when_the_test_times_out() {
    let js = r#"
        const s = suite("js");
        s.test("sleeps", { timeout_ms: 300 }, (cx) => {
          cx.defer(() => { throw new Error("cleanup ran"); });
          sleep(60000);
        });
        s.test("retries", { timeout_ms: 300 }, (cx) => {
          cx.defer(() => { throw new Error("cleanup ran"); });
          eventually(() => { throw new Error("never"); }, { timeoutMs: 60000, intervalMs: 1000 });
        });
    "#;
    let rhai = r#"
        let s = suite("rhai");
        s.test("sleeps", #{ timeout_ms: 300 }, |cx| {
          cx.defer(|cx| { throw "cleanup ran"; });
          sleep(60000);
        });
        s.test("retries", #{ timeout_ms: 300 }, |cx| {
          cx.defer(|cx| { throw "cleanup ran"; });
          eventually(#{ timeout_ms: 60000, interval_ms: 1000 }, || { throw "never"; });
        });
        s
    "#;
    let here = std::path::Path::new(".");
    let mut suites = apitest::script::js::load_str(js, here, 1).unwrap();
    suites.extend(apitest::script::rhai::load_str(rhai, here).unwrap());

    let c = RunConfig::default().quiet(true);
    for s in &suites {
        let started = Instant::now();
        let report = run_suite(s, &c).await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{}: {:?}",
            s.name,
            started.elapsed()
        );
        for t in &report.tests {
            assert!(
                matches!(&t.outcome, Outcome::Failed { message, .. } if message.contains("timed out")),
                "{}/{}: {:?}",
                s.name,
                t.name,
                t.outcome
            );
            assert!(
                matches!(t.teardown_errors.as_slice(), [e] if e.contains("cleanup ran")),
                "{}/{}: {:?}",
                s.name,
                t.name,
                t.teardown_errors
            );
        }
    }
}

/// A redirect to another host is not followed, so an API key stays with the
/// service it was meant for. `visit` follows it, without the scope's credentials.
#[tokio::test(flavor = "multi_thread")]
async fn redirects_to_another_host_carry_no_credentials() {
    use axum::http::{HeaderMap, StatusCode, header::LOCATION};
    use axum::routing::get;

    let other = TestServer::axum(axum::Router::new().route(
        "/landed",
        get(|h: HeaderMap| async move {
            axum::Json(json!({
                "key": h.contains_key("x-api-key"),
                "auth": h.contains_key("authorization"),
                "scope": h.contains_key("x-scope-key"),
            }))
        }),
    ))
    .await
    .unwrap();
    let target = format!("{}/landed", other.base_url());
    let srv = TestServer::axum(axum::Router::new().route(
        "/go",
        get(move || {
            let target = target.clone();
            async move { (StatusCode::FOUND, [(LOCATION, target)]) }
        }),
    ))
    .await
    .unwrap();

    let go = format!("{}/go", srv.base_url());
    let suite = Suite::new("redirects").test("stay home", move |cx| {
        let go = go.clone();
        async move {
            cx.request("GET", "/go")
                .header("X-Api-Key", "k-123456")
                .await?
                .expect(302)?;

            cx.bearer("scope-token");
            cx.default_header("X-Scope-Key", "k-654321");
            visit(&go)
                .await?
                .expect(200)?
                .expect_json(&json!({ "key": false, "auth": false, "scope": false }))?;
            Ok(())
        }
    });

    run_suite(&suite, &RunConfig::new(srv.base_url()).quiet(true))
        .await
        .assert_passed();
}

/// A server for the digest tests: RFC 9530's example body with its right
/// `Content-Digest` at `/doc`, with a wrong one at `/bad`, and three bytes that
/// are not UTF-8 at `/bin`.
async fn digest_server() -> TestServer {
    use axum::routing::get;

    const DOC: &str = r#"{"hello": "world"}"#;
    let sha256 = "sha-256=:X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=:";
    let wrong = "sha-256=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:";
    TestServer::axum(
        axum::Router::new()
            .route(
                "/doc",
                get(move || async move { ([("content-digest", sha256)], DOC) }),
            )
            .route(
                "/bad",
                get(move || async move { ([("content-digest", wrong)], DOC) }),
            )
            .route("/bin", get(|| async { vec![0_u8, 255, 128] })),
    )
    .await
    .unwrap()
}

/// The JavaScript half of [`scripts_hash_the_body_bytes_and_verify_digests`].
const DIGEST_JS: &str = r#"
        const s = suite("js");
        s.test("bytes", (cx) => {
            const r = cx.http("GET", "/doc").expect(200);
            assert(r.bytes instanceof Uint8Array && r.bytes.length === 18);
            assertEq(base64(hash("sha-256", r.bytes)), "X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=");
            assertEq(base64(hash("SHA256", r.text)), base64(hash("sha-256", r.bytes)));
            r.verifyDigest();
            assert(!JSON.stringify(r).includes("bytes"));
            cx.set("r", r);
            const b = cx.http("GET", "/bin").bytes;
            assertEq(Array.from(b), [0, 255, 128]);
            assertEq(hex(b), "00ff80");
            assertEq(base64(b), "AP+A");
            const rfc4231 = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
            assertEq(hex(hmac("sha-256", "Jefe", "what do ya want for nothing?")), rfc4231);
            assertEq(hex(hmac("sha-256", new Uint8Array([74, 101, 102, 101]), "what do ya want for nothing?")), rfc4231);
        });
        s.test("mismatch", (cx) => { cx.http("GET", "/bad").verifyDigest(); });
        s.test("unknown", () => { hash("md6", "x"); });
        s.test("leak", () => { hmac("sha-256", "hmac-key-12345", "x"); throw new Error("key was hmac-key-12345"); });
    "#;

/// The Rhai half of [`scripts_hash_the_body_bytes_and_verify_digests`].
const DIGEST_RHAI: &str = r#"
        let s = suite("rhai");
        s.test("bytes", |cx| {
            let r = cx.http("GET", "/doc").expect(200);
            assert(type_of(r.bytes) == "blob" && r.bytes.len() == 18);
            assert_eq(base64(hash("sha-256", r.bytes)), "X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=");
            assert_eq(base64(hash("SHA256", r.text)), base64(hash("sha-256", r.bytes)));
            r.verify_digest();
            cx.set("r", r);
            let b = cx.http("GET", "/bin").bytes;
            assert_eq(hex(b), "00ff80");
            assert_eq(base64(b), "AP+A");
            let rfc4231 = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
            assert_eq(hex(hmac("sha-256", "Jefe", "what do ya want for nothing?")), rfc4231);
            assert_eq(hex(hmac("sha-256", "Jefe".to_blob(), "what do ya want for nothing?")), rfc4231);
        });
        s.test("mismatch", |cx| { cx.http("GET", "/bad").verify_digest(); });
        s.test("unknown", |cx| { hash("md6", "x"); });
        s.test("leak", |cx| { hmac("sha-256", "hmac-key-12345", "x"); throw "key was hmac-key-12345"; });
        s
    "#;

/// Scripts see the body bytes natively and hash, HMAC and encode them, check
/// a response's digest, and get HMAC keys masked.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_hash_the_body_bytes_and_verify_digests() {
    let srv = digest_server().await;
    let here = std::path::Path::new(".");
    let mut suites = apitest::script::js::load_str(DIGEST_JS, here, 1).unwrap();
    suites.extend(apitest::script::rhai::load_str(DIGEST_RHAI, here).unwrap());

    let c = RunConfig::new(srv.base_url()).quiet(true);
    for s in &suites {
        let report = run_suite(s, &c).await;
        let failure = |i: usize| match &report.tests[i].outcome {
            Outcome::Failed { message, .. } => message.clone(),
            o => panic!("{}: test {i} did not fail: {o:?}", s.name),
        };
        assert_eq!(
            report.tests[0].outcome,
            Outcome::Passed,
            "{}",
            report.render()
        );
        assert!(
            failure(1).contains("Content-Digest sha-256 mismatch"),
            "{}",
            failure(1)
        );
        assert!(
            failure(2).contains("unknown hash algorithm 'md6'"),
            "{}",
            failure(2)
        );
        assert!(
            failure(3).contains("key was ***") && !failure(3).contains("hmac-key-12345"),
            "{}",
            failure(3)
        );
    }
}

/// The shared secret [`signing_server`] signs with.
const SIGNING_SECRET: &[u8] = b"a-shared-signing-secret";

/// A server that signs its responses (RFC 9421, hmac-sha256) over the status
/// and the request's method and query: correctly at `/signed`, with another
/// key at `/forged`, and with a `keyid` it publishes nowhere at `/other-kid`.
/// `/jwks.json` publishes the key as an `oct` JWK and counts its fetches.
async fn signing_server() -> (TestServer, Arc<AtomicUsize>) {
    use apitest::digest::{Algorithm, base64, hmac};
    use axum::http::{Method, Uri};
    use axum::routing::get;

    let handler = |key: &'static [u8], keyid: &'static str| {
        move |method: Method, uri: Uri| async move {
            let params = format!(
                r#"("@status" "@method";req "@query";req);created=1700000000;keyid="{keyid}";alg="hmac-sha256""#
            );
            let query = uri.query().unwrap_or_default();
            let base = format!(
                "\"@status\": 200\n\"@method\";req: {method}\n\"@query\";req: ?{query}\n\"@signature-params\": {params}"
            );
            let signature = base64(&hmac(Algorithm::Sha256, key, base.as_bytes()));
            [
                ("signature-input", format!("sig1={params}")),
                ("signature", format!("sig1=:{signature}:")),
            ]
        }
    };
    let fetches = Arc::new(AtomicUsize::new(0));
    let counter = fetches.clone();
    let jwks = move || {
        counter.fetch_add(1, Ordering::SeqCst);
        let k = data_encoding::BASE64URL_NOPAD.encode(SIGNING_SECRET);
        async move { axum::Json(json!({ "keys": [{ "kty": "oct", "kid": "k", "k": k }] })) }
    };
    let srv = TestServer::axum(
        axum::Router::new()
            .route("/signed", get(handler(SIGNING_SECRET, "k")))
            .route("/forged", get(handler(b"another-key", "k")))
            .route("/other-kid", get(handler(SIGNING_SECRET, "nobody")))
            .route("/jwks.json", get(jwks)),
    )
    .await
    .unwrap();
    (srv, fetches)
}

/// The JavaScript half of [`responses_verify_signatures_with_the_run_keys`].
const SIGNATURE_JS: &str = r#"
    const s = suite("js");
    s.test("signed", (cx) => {
        const r = cx.http("GET", "/signed", { query: { a: 1, b: "two words", c: "${SECRET}?" } });
        r.verifySignature();
        assertEq(r.request.query, "a=1&b=two+words&c=%24%7BSECRET%7D%3F");
    });
    s.test("forged", (cx) => { cx.http("GET", "/forged", { query: { a: 1 } }).verifySignature(); });
    s.test("masked", (cx) => {
        cx.http("GET", "/signed").verifySignature();
        throw new Error(`secret ${cx.env("SIG_SECRET")}`);
    });
"#;

/// The Rhai half of [`responses_verify_signatures_with_the_run_keys`].
const SIGNATURE_RHAI: &str = r#"
    let s = suite("rhai");
    s.test("signed", |cx| {
        let r = cx.http("GET", "/signed", #{ query: #{ a: 1, b: "two words", c: "${SECRET}?" } });
        r.verify_signature();
        assert_eq(r.request.query, "a=1&b=two+words&c=%24%7BSECRET%7D%3F");
    });
    s.test("forged", |cx| { cx.http("GET", "/forged", #{ query: #{ a: 1 } }).verify_signature(); });
    s.test("masked", |cx| {
        cx.http("GET", "/signed").verify_signature();
        throw `secret ${cx.env("SIG_SECRET")}`;
    });
    s
"#;

/// Response signatures verify with the keys of the run (`signing_keys:`),
/// whose `${VAR}` is resolved and whose HMAC secret is masked, in Rust,
/// JavaScript and Rhai; the signature base covers the query as sent.
#[tokio::test(flavor = "multi_thread")]
async fn responses_verify_signatures_with_the_run_keys() {
    let (srv, _) = signing_server().await;
    let mut c = RunConfig::new(srv.base_url())
        .var("SIG_SECRET", apitest::digest::base64(SIGNING_SECRET))
        .quiet(true);
    c.signing_keys = serde_json::from_value(json!({
        "k": { "alg": "hmac-sha256", "key": "${SIG_SECRET}" }
    }))
    .unwrap();

    let rust = Suite::new("rust")
        .test("signed", |cx| async move {
            cx.request("GET", "/signed")
                .query("a", 1)
                .await?
                .verify_signature_with_run_keys()
                .await
        })
        .test("forged", |cx| async move {
            cx.request("GET", "/forged")
                .query("a", 1)
                .await?
                .verify_signature_with_run_keys()
                .await
        })
        .test("masked", |cx| async move {
            cx.request("GET", "/signed")
                .await?
                .verify_signature_with_run_keys()
                .await?;
            bail!("secret {}", cx.env("SIG_SECRET")?)
        });
    let here = std::path::Path::new(".");
    let mut suites = vec![rust];
    suites.extend(apitest::script::js::load_str(SIGNATURE_JS, here, 1).unwrap());
    suites.extend(apitest::script::rhai::load_str(SIGNATURE_RHAI, here).unwrap());

    for s in &suites {
        let report = run_suite(s, &c).await;
        let failure = |i: usize| match &report.tests[i].outcome {
            Outcome::Failed { message, .. } => message.clone(),
            o => panic!("{}: test {i} did not fail: {o:?}", s.name),
        };
        assert_eq!(
            report.tests[0].outcome,
            Outcome::Passed,
            "{}",
            report.render()
        );
        assert!(
            failure(1).contains("is invalid over:") && failure(1).contains("\"@query\";req: ?a=1"),
            "{}",
            failure(1)
        );
        assert!(
            failure(2).contains("secret ***")
                && !failure(2).contains(&apitest::digest::base64(SIGNING_SECRET)),
            "{}",
            failure(2)
        );
    }
}

/// Signing keys come from a JWKS (`signing_jwks:`), fetched once per run when
/// a signature first needs it: a `kid` it lacks is reported with its URL, an
/// `oct` secret from it is masked, and a failed fetch names the URL without
/// its query.
#[tokio::test(flavor = "multi_thread")]
async fn signing_keys_come_from_a_jwks_fetched_once() {
    let (srv, fetches) = signing_server().await;
    let jwks_url = format!("{}/jwks.json", srv.base_url());
    let mut c = RunConfig::new(srv.base_url()).quiet(true);
    c.signing_jwks = vec![jwks_url.clone()];
    let js = r#"
        const s = suite("jwks");
        s.test("before", () => {});
        s.test("signed", (cx) => { cx.http("GET", "/signed").verifySignature(); });
        s.test("again", (cx) => { cx.http("GET", "/signed", { query: { a: 1 } }).verifySignature(); });
        s.test("other kid", (cx) => { cx.http("GET", "/other-kid").verifySignature(); });
        // The fetch registered the oct secret with the run's redactor.
        s.test("masked", () => { throw new Error(`secret ${base64("a-shared-signing-secret")}`); });
    "#;
    let suite = &apitest::script::js::load_str(js, std::path::Path::new("."), 1).unwrap()[0];
    let report = run_suite(suite, &c).await;
    let outcome = |i: usize| format!("{:?}", report.tests[i].outcome);
    assert_eq!(
        report.tests[1].outcome,
        Outcome::Passed,
        "{}",
        report.render()
    );
    assert_eq!(
        report.tests[2].outcome,
        Outcome::Passed,
        "{}",
        report.render()
    );
    assert!(
        outcome(3).contains(&format!(
            "unknown keyid 'nobody': not in the JWKS at {jwks_url}"
        )),
        "{}",
        outcome(3)
    );
    assert!(outcome(4).contains("secret ***"), "{}", outcome(4));
    assert_eq!(fetches.load(Ordering::SeqCst), 1);

    let rust = Suite::new("rust").test("signed", |cx| async move {
        cx.request("GET", "/signed")
            .await?
            .verify_signature_with_run_keys()
            .await
    });
    run_suite(&rust, &c).await.assert_passed();

    let mut missing = RunConfig::new(srv.base_url()).quiet(true);
    missing.signing_jwks = vec![format!(
        "{}/missing.json?token=s3cr3t-token",
        srv.base_url()
    )];
    let report = run_suite(&rust, &missing).await;
    let e = format!("{:?}", report.tests[0].outcome);
    assert!(
        e.contains(&format!(
            "fetching the JWKS at {}/missing.json",
            srv.base_url()
        )) && e.contains("404")
            && !e.contains("s3cr3t-token"),
        "{e}"
    );
}

/// A fresh directory under the system temp dir for Rhai suite files, unique to `name`.
fn rhai_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("apitest-rhai-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    dir
}

/// Rhai imports resolve against the suite file's directory, whatever the
/// working directory, and a top-level import, also one followed by a comment,
/// is usable inside test closures and inside imported modules.
#[tokio::test(flavor = "multi_thread")]
async fn rhai_imports_resolve_next_to_the_suite_and_reach_closures() {
    let dir = rhai_dir("imports");
    std::fs::write(dir.join("lib/base.rhai"), "fn one() { 1 }").unwrap();
    std::fs::write(
        dir.join("lib/util.rhai"),
        r#"import "lib/base" as base; fn two() { base::one() + 1 }"#,
    )
    .unwrap();
    let file = dir.join("t.rhai");
    std::fs::write(
        &file,
        r#"import "lib/util" as u;
import "lib/base" as c; // a trailing comment
let s = suite("imports");
let top = u::two();
s.test("module in a closure", |cx| {
    assert_eq(u::two(), 2, "top-level import");
    assert_eq(c::one(), 1, "top-level import with a trailing comment");
    assert_eq(top, 2, "captured");
    import "lib/base" as b;
    assert_eq(b::one(), 1, "import inside the closure");
});
s
"#,
    )
    .unwrap();

    let suites = apitest::script::rhai::load(&file).unwrap();
    let c = RunConfig::new("http://127.0.0.1:9").quiet(true);
    run_suite(&suites[0], &c).await.assert_passed();
}

/// Rhai load errors name the file and position, and code after the final
/// suite expression gets a hint.
#[test]
fn rhai_load_errors_name_the_file() {
    let dir = rhai_dir("errors");
    let load = |name: &str, src: &str| {
        let file = dir.join(name);
        std::fs::write(&file, src).unwrap();
        let e = apitest::script::rhai::load(&file)
            .err()
            .expect("load error");
        (format!("{e:#}"), file.display().to_string())
    };

    let (e, file) = load("reserved.rhai", "let s = suite(\"x\");\nlet case = 1;\ns\n");
    assert!(e.starts_with(&format!("{file}:2:5: ")), "{e}");
    assert!(e.contains("reserved") && !e.contains("hint"), "{e}");

    let (e, file) = load(
        "trailing.rhai",
        "let s = suite(\"x\");\ns\n\ns.test(\"late\", |cx| {});\n",
    );
    assert!(e.starts_with(&format!("{file}:4:1: ")), "{e}");
    assert!(
        e.contains("hint: did you add code after the suite's final expression?"),
        "{e}"
    );

    let (e, file) = load("runtime.rhai", "let s = suite(\"x\");\nnope();\ns\n");
    assert!(e.starts_with(&format!("{file}:2:1: ")), "{e}");

    let (e, file) = load("missing.rhai", "import \"lib/nope\" as n;\nsuite(\"x\")\n");
    assert!(
        e.starts_with(&format!("{file}:1:")) && e.contains("lib/nope"),
        "{e}"
    );
}

/// The `service` contract option of the script frontends reaches the contract.
#[test]
fn script_contracts_take_a_service() {
    // Forward slashes: the path is written into script string literals,
    // where a Windows backslash would start an escape sequence.
    let spec = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../demo/specs/billing-1.0.yaml"
    )
    .replace('\\', "/");
    let rhai = format!(
        r#"let s = suite("r"); s.contract("billing", "{spec}", #{{ service: "pay" }}); s.contract("other", "{spec}"); s"#
    );
    let js = format!(
        r#"const s = suite("j"); s.contract("billing", "{spec}", {{ service: "pay" }}); s.contract("other", "{spec}"); s"#
    );
    let dir = std::path::Path::new(".");
    let mut suites = apitest::script::rhai::load_str(&rhai, dir).unwrap();
    suites.extend(apitest::script::js::load_str(&js, dir, 1).unwrap());

    assert_eq!(suites.len(), 2);
    for s in suites {
        assert_eq!(s.contracts[0].service.as_deref(), Some("pay"), "{}", s.name);
        assert_eq!(s.contracts[1].service, None, "{}", s.name);
    }
}

/// `eventually` retries a failing block in Rhai and JavaScript, returns its
/// value, and reports the last error once the time is up.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_retry_with_eventually() {
    let rhai = r#"
        let s = suite("r");
        s.test("retries", |cx| {
            let n = 0;
            let v = eventually(#{ interval_ms: 1 }, || { n += 1; if n < 3 { throw "not yet"; } n });
            assert_eq(v, 3, "value");
            cx.sleep(1);
            sleep(1);
        });
        s.test("gives up", |cx| {
            eventually(#{ timeout_ms: 30, interval_ms: 5 }, || { throw "flag still off"; });
        });
        s
    "#;
    let js = r#"
        const s = suite("j");
        s.test("retries", (cx) => {
            let n = 0;
            const v = eventually(() => { n += 1; if (n < 3) throw new Error("not yet"); return n; }, { intervalMs: 1 });
            assertEq(v, 3, "value");
            cx.sleep(1);
            sleep(1);
        });
        s.test("gives up", (cx) => {
            eventually(() => { throw new Error("flag still off"); }, { timeoutMs: 30, intervalMs: 5 });
        });
        s
    "#;
    let dir = std::path::Path::new(".");
    let mut suites = apitest::script::rhai::load_str(rhai, dir).unwrap();
    suites.extend(apitest::script::js::load_str(js, dir, 1).unwrap());
    let c = RunConfig::new("http://127.0.0.1:9").quiet(true);

    for s in suites {
        let report = run_suite(&s, &c).await;
        assert!(
            matches!(report.tests[0].outcome, Outcome::Passed),
            "{report:?}"
        );
        let Outcome::Failed { message, .. } = &report.tests[1].outcome else {
            panic!(
                "{}: expected a failure, got {:?}",
                s.name, report.tests[1].outcome
            )
        };
        assert!(message.contains("still failing after"), "{message}");
        assert!(message.contains("flag still off"), "{message}");
    }
}

/// `run_suites` refuses suites that share a name before anything runs: the
/// error names every shared name, no event is sent and no fixture is set up.
#[tokio::test]
async fn run_suites_rejects_suites_of_one_name() {
    let setups = Arc::new(AtomicUsize::new(0));
    let suite = |name: &str| {
        let s = setups.clone();
        Suite::new(name)
            .fixture("token", Scope::Run, move |_| {
                s.fetch_add(1, Ordering::SeqCst);
                async { Ok("t") }
            })
            .test("t", |_cx| async { Ok(()) })
    };
    let (sink, mut rx) = apitest::events::EventSink::new();
    let cfg = RunConfig::default().quiet(true).events(sink);

    let suites = [suite("a"), suite("b"), suite("a"), suite("b"), suite("c")];
    let e = apitest::run_suites(&suites, &cfg)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("more than one suite is named 'a', 'b';"), "{e}");
    assert!(rx.try_recv().is_none());
    assert_eq!(setups.load(Ordering::SeqCst), 0);
}

/// A run fixture is set up once for all suites of `run_suites`, every suite
/// sees its value on the run frame, and its teardown runs once after the last
/// suite. `run_suite` on its own is a run of its own.
#[tokio::test(flavor = "multi_thread")]
async fn run_fixtures_are_set_up_once_per_run() {
    let setups = Arc::new(AtomicUsize::new(0));
    let teardowns = Arc::new(AtomicUsize::new(0));
    let (s, t) = (setups.clone(), teardowns.clone());
    let declaring = Suite::new("declaring")
        .fixture_with_teardown(
            "run_token",
            Scope::Run,
            move |_| {
                let n = s.fetch_add(1, Ordering::SeqCst) + 1;
                async move { Ok(format!("token-{n}")) }
            },
            move |_| {
                t.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .test("sees it", |cx| async move {
            ensure!(cx.get("run_token") == Some(json!("token-1")));
            Ok(())
        });
    let other = Suite::new("other").test("sees it too", |cx| async move {
        ensure!(cx.get("run_token") == Some(json!("token-1")));
        Ok(())
    });
    let cfg = RunConfig::default().quiet(true);

    for report in apitest::run_suites(&[declaring.clone(), other], &cfg)
        .await
        .unwrap()
    {
        report.assert_passed();
    }
    assert_eq!(setups.load(Ordering::SeqCst), 1);
    assert_eq!(teardowns.load(Ordering::SeqCst), 1);

    // A run of its own sets the fixture up again, so the value is token-2.
    assert!(!run_suite(&declaring, &cfg).await.passed());
    assert_eq!(
        (
            setups.load(Ordering::SeqCst),
            teardowns.load(Ordering::SeqCst)
        ),
        (2, 2)
    );
}

/// A suite fixture that reads an unset variable skips the suite's tests with
/// a reason naming the variable, in the console summary, JSON and `JUnit` XML.
#[tokio::test(flavor = "multi_thread")]
async fn tests_skipped_by_a_failed_suite_setup_name_the_cause() {
    let suite = Suite::new("unset")
        .fixture("token", Scope::Suite, |cx: Ctx| async move {
            cx.env("APITEST_176_UNSET")?;
            Ok(())
        })
        .test("first", |_cx| async { Ok(()) })
        .test("second", |_cx| async { Ok(()) });
    let cfg = RunConfig::new("http://127.0.0.1:1").quiet(true);
    let report = run_suite(&suite, &cfg).await;
    assert!(!report.passed(), "{}", report.render());

    let console = report.render();
    for name in ["first", "second"] {
        let line = console
            .lines()
            .find(|l| l.contains(&format!("- {name} ")))
            .unwrap_or_else(|| panic!("no line of {name} in\n{console}"));
        assert!(
            line.contains("(skipped: suite setup failed: ")
                && line.contains("variable 'APITEST_176_UNSET' is not set"),
            "{line}"
        );
    }
    // The full error once, under the suite header.
    assert_eq!(console.matches("✗ setup failed").count(), 1, "{console}");

    let json = serde_json::to_value(&report).unwrap();
    let reason = json["tests"][0]["outcome"]["reason"]
        .as_str()
        .unwrap_or_else(|| panic!("no skip reason in {json}"));
    assert!(reason.contains("'APITEST_176_UNSET'"), "{reason}");

    let xml = junit_xml(std::slice::from_ref(&report));
    assert!(
        xml.contains("<skipped message=\"suite setup failed: ")
            && xml.matches("APITEST_176_UNSET").count() >= 3,
        "{xml}"
    );
}

/// A secret in a failed suite setup is masked in the reason of the tests it
/// skipped, also one that spans a line break, where the reason's first line
/// would hold only part of it.
#[tokio::test(flavor = "multi_thread")]
async fn setup_skip_reasons_mask_secrets() {
    let leaky = Suite::new("leaky")
        .fixture("login", Scope::Suite, |_cx: Ctx| async move {
            Err::<(), _>(anyhow::anyhow!(
                "login rejected token tok-176-secret\nsecond line"
            ))
        })
        .test("only", |_cx| async { Ok(()) });
    let cfg = RunConfig::new("http://127.0.0.1:1").quiet(true);
    cfg.redactor.secret("tok-176-secret");
    let report = run_suite(&leaky, &cfg).await;
    let Outcome::Skipped { reason } = &report.tests[0].outcome else {
        panic!("{}", report.render());
    };
    assert!(
        reason.starts_with("suite setup failed: ") && reason.ends_with("login rejected token ***"),
        "{reason}"
    );
    assert!(!reason.contains("tok-176-secret"), "{reason}");
    assert!(!reason.contains("second line"), "{reason}");
    let setup = report.setup_error.as_deref().unwrap();
    assert!(
        !setup.contains("tok-176-secret") && setup.contains("second line"),
        "{setup}"
    );
    // A secret spanning a line break: cutting the error at its first line
    // must not leave the secret's first half in clear.
    let split = Suite::new("split")
        .fixture("login", Scope::Suite, |_cx: Ctx| async move {
            Err::<(), _>(anyhow::anyhow!(
                "token pw-176-first\npw-176-second rejected"
            ))
        })
        .test("only", |_cx| async { Ok(()) });
    let cfg = RunConfig::new("http://127.0.0.1:1").quiet(true);
    cfg.redactor.secret("pw-176-first\npw-176-second");
    let report = run_suite(&split, &cfg).await;
    let json = serde_json::to_string(&report).unwrap();
    let xml = junit_xml(std::slice::from_ref(&report));
    for out in [report.render(), json, xml] {
        assert!(
            !out.contains("pw-176-first") && !out.contains("pw-176-second"),
            "{out}"
        );
    }
    let Outcome::Skipped { reason } = &report.tests[0].outcome else {
        panic!("{}", report.render());
    };
    assert!(reason.ends_with("token *** rejected"), "{reason}");
}

/// A runner setup that fails before the suite's own (an unset variable in
/// the configuration) names the cause in the skipped tests' reason, too.
#[tokio::test(flavor = "multi_thread")]
async fn tests_skipped_by_a_failed_runner_setup_name_the_cause() {
    let suite = Suite::new("jwks").test("only", |_cx| async { Ok(()) });
    let mut cfg = RunConfig::new("http://127.0.0.1:1").quiet(true);
    cfg.signing_jwks.push("${APITEST_176_JWKS}".into());
    let report = run_suite(&suite, &cfg).await;
    let Outcome::Skipped { reason } = &report.tests[0].outcome else {
        panic!("{}", report.render());
    };
    // The first line names the problem; the variables follow on the suite.
    assert!(
        reason.starts_with("runner setup failed: unresolved variables"),
        "{reason}"
    );
    let setup = report.setup_error.as_deref().unwrap_or_default();
    assert!(setup.contains("APITEST_176_JWKS"), "{setup}");
}

/// A Rust suite that declares a variable it misses is skipped with the
/// project's hint, in a functional run and as a load scenario (which then
/// does not pass); a suite without declarations runs, and so does the first
/// once the variable is set.
#[tokio::test]
async fn a_suite_that_misses_a_declared_variable_is_skipped() {
    let ran = Arc::new(AtomicUsize::new(0));
    let counted = |name: &str| {
        let ran = ran.clone();
        Suite::new(name).test("counts", move |_cx| {
            let ran = ran.clone();
            async move {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
    };
    let needs = counted("needs").requires(["RUST_TOKEN_APITEST"]);
    let mut c = RunConfig::new("http://127.0.0.1:9").quiet(true);
    c.requires.hint = Some("run task test".into());

    let reports = apitest::runner::run_suites(&[needs.clone(), counted("plain")], &c)
        .await
        .unwrap();
    let reason = "missing required variables: RUST_TOKEN_APITEST; hint: run task test";
    assert!(
        matches!(&reports[0].tests[0].outcome, Outcome::Skipped { reason: r } if r == reason),
        "{:?}",
        reports[0].tests[0].outcome
    );
    assert!(matches!(reports[1].tests[0].outcome, Outcome::Passed));
    assert_eq!(ran.load(Ordering::SeqCst), 1);

    let plan = |s: Suite| {
        LoadPlan::new(s).scenario(Scenario::new(
            "counts",
            Executor::Iterations {
                vus: 1,
                iterations: 1,
            },
        ))
    };
    let load = run_load(&plan(needs.clone()), &c).await;
    assert_eq!(load.skipped.as_deref(), Some(reason));
    assert!(!load.passed() && load.scenarios.is_empty());
    assert!(load.render().ends_with("SKIPPED\n"), "{}", load.render());
    assert_eq!(ran.load(Ordering::SeqCst), 1);

    let c = c.var("RUST_TOKEN_APITEST", "r-12345678");
    let load = run_load(&plan(needs), &c).await;
    assert!(load.passed(), "{}", load.render());
    assert_eq!(ran.load(Ordering::SeqCst), 2);
}

/// Rhai's `s.requires` takes variable names, none of them empty.
#[test]
fn rhai_requires_takes_non_empty_names() {
    let load = |arg: &str| {
        let src = format!("let s = suite(\"s\"); s.requires({arg}); s");
        apitest::script::rhai::load_str(&src, std::path::Path::new("."))
    };
    assert_eq!(load(r#"["A", "B"]"#).unwrap()[0].requires, ["A", "B"]);
    for (bad, why) in [(r#"[""]"#, "is empty"), ("[1]", "expected variable names")] {
        let e = format!("{:#}", load(bad).err().unwrap());
        assert!(e.contains(why), "{e}");
    }
}

/// RFC 8032 7.1 test 1 as a PKCS#8 private key, base64.
const ED25519_PKCS8: &str = "MC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g";
/// RFC 8032 7.1 test 1: the public key as SPKI, base64.
const ED25519_SPKI: &str = "MCowBQYDK2VwAyEA11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=";
/// RFC 8032 7.1 test 1: the signature over the empty message.
const ED25519_SIG: &str = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";

/// The JavaScript half of [`scripts_sign_with_private_keys`].
const SIGN_JS: &str = r#"
        const s = suite("js");
        s.test("sign", () => {
            assertEq(hex(sign("ed25519", "ED25519_PKCS8", "")), "ED25519_SIG");
            const header = base64url(JSON.stringify({ alg: "ML-DSA-65", typ: "JWT" }));
            const payload = base64url(JSON.stringify({ iss: "client", aud: "https://as.test/token" }));
            const sig = sign("ml-dsa-65", "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=", header + "." + payload);
            assertEq(sig.length, 3309);
            const jwt = header + "." + payload + "." + base64url(sig);
            assert(/^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/.test(jwt));
            assertEq(base64url(new Uint8Array([251, 255])), "-_8");
            assert(verify("ml-dsa-65", "MLDSA65_PUB", header + "." + payload, jwt.split(".")[2]));
            assert(!verify("ml-dsa-65", "MLDSA65_PUB", header + ".x", jwt.split(".")[2]));
            assert(verify("ed25519", "ED25519_SPKI", "", sign("ed25519", "ED25519_PKCS8", "")));
            assert(verify("hmac-sha256", "Jefe", "what do ya want for nothing?", base64(hmac("sha-256", "Jefe", "what do ya want for nothing?"))));
        });
        s.test("hmac", () => { sign("hmac-sha256", "c2VjcmV0", "x"); });
        s.test("leak", () => { sign("ed25519", "ED25519_PKCS8", "x"); throw new Error("key was ED25519_PKCS8"); });
    "#;

/// The Rhai half of [`scripts_sign_with_private_keys`].
const SIGN_RHAI: &str = r#"
        let s = suite("rhai");
        s.test("sign", |cx| {
            assert_eq(hex(sign("ed25519", "ED25519_PKCS8", "")), "ED25519_SIG");
            let header = base64url(`{"alg":"ML-DSA-65","typ":"JWT"}`);
            let payload = base64url(`{"iss":"client"}`);
            let sig = sign("ml-dsa-65", "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=", header + "." + payload);
            assert_eq(sig.len(), 3309);
            assert_eq(base64url(sig).len(), 4412);
            let seed = blob(32, 7);
            assert_eq(sign("ml-dsa-44", seed, "x").len(), 2420);
            let token = header + "." + payload + "." + base64url(sig);
            let parts = token.split(".");
            assert(verify("ml-dsa-65", "MLDSA65_PUB", parts[0] + "." + parts[1], parts[2]));
            assert(!verify("ml-dsa-65", "MLDSA65_PUB", parts[0] + ".x", parts[2]));
            assert(verify("ed25519", "ED25519_SPKI", "", sign("ed25519", "ED25519_PKCS8", "")));
        });
        s.test("hmac", |cx| { sign("hmac-sha256", "c2VjcmV0", "x"); });
        s.test("leak", |cx| { sign("ed25519", "ED25519_PKCS8", "x"); throw "key was ED25519_PKCS8"; });
        s
    "#;

/// Scripts sign with ML-DSA and the classical algorithms, from a text key
/// or raw bytes, build a JWS from the parts and verify it; HMAC is refused
/// for signing with a pointer to `hmac`, and a text key is masked once used.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_sign_with_private_keys() {
    use aws_lc_rs::signature::KeyPair as _;
    let pair = aws_lc_rs::signature::PqdsaKeyPair::from_seed(
        &aws_lc_rs::signature::ML_DSA_65_SIGNING,
        &[7; 32],
    )
    .unwrap();
    let mldsa65_pub = apitest::digest::base64(pair.public_key().as_ref());
    let fill = |s: &str| {
        s.replace("ED25519_PKCS8", ED25519_PKCS8)
            .replace("ED25519_SIG", ED25519_SIG)
            .replace("ED25519_SPKI", ED25519_SPKI)
            .replace("MLDSA65_PUB", &mldsa65_pub)
    };
    let here = std::path::Path::new(".");
    let mut suites = apitest::script::js::load_str(&fill(SIGN_JS), here, 1).unwrap();
    suites.extend(apitest::script::rhai::load_str(&fill(SIGN_RHAI), here).unwrap());

    let c = RunConfig::new("http://127.0.0.1:9").quiet(true);
    for s in &suites {
        let report = run_suite(s, &c).await;
        let failure = |i: usize| match &report.tests[i].outcome {
            Outcome::Failed { message, .. } => message.clone(),
            o => panic!("{}: test {i} did not fail: {o:?}", s.name),
        };
        assert_eq!(
            report.tests[0].outcome,
            Outcome::Passed,
            "{}",
            report.render()
        );
        assert!(
            failure(1).contains("use hmac"),
            "{}: {}",
            s.name,
            failure(1)
        );
        let leak = failure(2);
        assert!(leak.contains("key was ***"), "{}: {leak}", s.name);
        assert!(!leak.contains(ED25519_PKCS8), "{}: {leak}", s.name);
    }
}

/// A load run sets up the suite's run fixtures like a functional run: the
/// test sees their values, and their teardown runs once at the end.
#[tokio::test(flavor = "multi_thread")]
async fn load_sees_run_fixtures_and_tears_them_down() {
    let torn_down = Arc::new(AtomicUsize::new(0));
    let counter = torn_down.clone();
    let suite = Suite::new("s")
        .fixture_with_teardown(
            "token",
            Scope::Run,
            |_cx| async { Ok("t-1") },
            move |_cx| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .test("t", |cx| async move {
            ensure!(cx.get_as::<String>("token")? == "t-1");
            Ok(())
        });
    let executor = Executor::Iterations {
        vus: 2,
        iterations: 4,
    };
    let plan = LoadPlan::new(suite).scenario(Scenario::new("t", executor));

    let report = run_load(&plan, &RunConfig::default().quiet(true)).await;

    assert!(report.passed(), "{}", report.render());
    let sc = &report.scenarios[0];
    assert_eq!(
        (sc.iterations.count, sc.iterations.failed),
        (4, 0),
        "{:?}",
        sc.sample_errors
    );
    assert_eq!(torn_down.load(Ordering::SeqCst), 1);
}

/// With the drift check off, a live spec that cannot be fetched does not
/// stop a load run, like it does not stop a functional run.
#[tokio::test(flavor = "multi_thread")]
async fn load_ignores_a_failed_drift_check_when_the_check_is_off() {
    let contract = Contract::pinned("billing", rust_suite::specs_dir().join("billing-1.0.yaml"))
        .unwrap()
        // Nothing listens there.
        .live_spec("http://127.0.0.1:1/openapi.json");
    let suite = Suite::new("s")
        .contract(contract)
        .test("t", |_cx| async { Ok(()) });
    let executor = Executor::Iterations {
        vus: 1,
        iterations: 1,
    };
    let plan = LoadPlan::new(suite).scenario(Scenario::new("t", executor));
    let mut cfg = RunConfig::default().quiet(true);

    let report = run_load(&plan, &cfg).await;
    assert!(report.setup_error.is_some(), "{}", report.render());

    cfg.check_drift = false;
    let report = run_load(&plan, &cfg).await;
    assert!(report.passed(), "{}", report.render());
    assert!(
        report.notes[0].starts_with("drift not checked, the contract check failed"),
        "{:?}",
        report.notes
    );
    assert!(
        report.render().contains("  ! drift not checked"),
        "{}",
        report.render()
    );
}

/// A run fixture that fails is the load run's setup error: no scenario runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_fixture_stops_a_load_run() {
    let suite = Suite::new("s")
        .fixture("token", Scope::Run, |_cx| async {
            Err::<(), _>(anyhow::anyhow!("no token"))
        })
        .test("t", |_cx| async { panic!("no scenario runs") });
    let executor = Executor::Iterations {
        vus: 1,
        iterations: 1,
    };
    let plan = LoadPlan::new(suite).scenario(Scenario::new("t", executor));

    let report = run_load(&plan, &RunConfig::default().quiet(true)).await;

    let error = report.setup_error.as_deref().unwrap_or_default();
    assert!(error.contains("no token"), "{}", report.render());
    assert!(report.scenarios.is_empty(), "{}", report.render());
}

/// A VU setup that fails because the run was cancelled is no setup failure:
/// the run is just cut short.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_a_vu_setup_cuts_the_ramp_short() {
    let cfg = RunConfig::default().quiet(true);
    let cancel = cfg.cancel.clone();
    let suite = Suite::new("s")
        .fixture("login", Scope::Vu, move |_cx| {
            cancel.cancel();
            async { Err::<(), _>(anyhow::anyhow!("cancelled while logging in")) }
        })
        .test("t", |_cx| async { Ok(()) });
    let stage = || Stage {
        duration: Duration::from_millis(20),
        target: 1,
    };
    let stages = vec![stage(), stage()];
    let plan = LoadPlan::new(suite).scenario(Scenario::new("t", Executor::RampingVus { stages }));

    let report = run_load(&plan, &cfg).await;

    assert!(report.cancelled, "{}", report.render());
    assert!(
        report
            .teardown_errors
            .iter()
            .all(|e| !e.contains("VU setup")),
        "{:?}",
        report.teardown_errors
    );
}

/// A suite whose VU fixture fails the first time only; `setups` counts
/// every attempt.
fn flaky_vu_suite(setups: &Arc<AtomicUsize>) -> Suite {
    let setups = setups.clone();
    Suite::new("s")
        .fixture("login", Scope::Vu, move |_cx| {
            let n = setups.fetch_add(1, Ordering::SeqCst);
            async move {
                ensure!(n > 0, "login refused");
                Ok(n)
            }
        })
        .test("t", |_cx| async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            Ok(())
        })
}

/// A failed VU setup is no iteration: the iteration budget holds exactly,
/// but the failure still fails the run and shows in the report.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_vu_setup_does_not_count_as_an_iteration() {
    let setups = Arc::new(AtomicUsize::new(0));
    let executor = Executor::Iterations {
        vus: 4,
        iterations: 100,
    };
    let plan = LoadPlan::new(flaky_vu_suite(&setups)).scenario(Scenario::new("t", executor));

    let report = run_load(&plan, &RunConfig::default().quiet(true)).await;

    let sc = &report.scenarios[0];
    assert_eq!(sc.iterations.count, 100, "{}", report.render());
    assert_eq!(sc.iterations.failed, 0, "{}", report.render());
    assert!(!report.passed(), "{}", report.render());
    assert!(
        report
            .teardown_errors
            .iter()
            .any(|e| e.contains("1 VU setup failed") && e.contains("login refused")),
        "{:?}",
        report.teardown_errors
    );
}

/// The ramping executor replaces a VU whose setup failed.
#[tokio::test(flavor = "multi_thread")]
async fn the_ramp_replaces_a_vu_whose_setup_failed() {
    let setups = Arc::new(AtomicUsize::new(0));
    let stages = vec![
        Stage {
            duration: Duration::from_millis(50),
            target: 2,
        },
        Stage {
            duration: Duration::from_millis(400),
            target: 2,
        },
    ];
    let plan = LoadPlan::new(flaky_vu_suite(&setups))
        .scenario(Scenario::new("t", Executor::RampingVus { stages }));

    let report = run_load(&plan, &RunConfig::default().quiet(true)).await;

    assert!(setups.load(Ordering::SeqCst) >= 3, "{}", report.render());
}
