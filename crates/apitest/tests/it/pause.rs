//! `cx.pause`, `cx.confirm`, `cx.ask` and `cx.ask_secret` driven by a
//! scripted prompter: each verdict, paused time and the deadline it extends,
//! timeouts, redaction, secret answers, the script frontends, the Gherkin
//! steps and the retry prompt of `step_retry`.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use apitest::events::{Event, EventSink, RunOutcome, observe_run};
use apitest::interactive::InteractivePolicy;
use apitest::prompt::{Prompt, PromptKind, Prompter, Verdict};
use apitest::suite::{BoxFut, Suite, TestOpts};
use apitest::{Outcome, RunConfig, SuiteReport, TestReport, run_suite};

/// Answers with scripted verdicts after `delay`, then reports end of input;
/// remembers every prompt.
#[derive(Debug, Default)]
struct Scripted {
    /// Verdicts still to give, in order.
    answers: Mutex<VecDeque<Verdict>>,
    /// How long the "person" takes.
    delay: Duration,
    /// The prompts shown so far.
    seen: Arc<Mutex<Vec<Prompt>>>,
}

impl Prompter for Scripted {
    fn ask(&self, prompt: Prompt) -> BoxFut<Verdict> {
        self.seen.lock().unwrap().push(prompt);
        let answer = self.answers.lock().unwrap().pop_front();
        let delay = self.delay;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            answer.ok_or_else(|| anyhow::anyhow!("no answer: end of input"))
        })
    }
}

/// A run that asks `answers` after `delay` each; returns the config and
/// the prompts it will see.
fn cfg(answers: Vec<Verdict>, delay: Duration) -> (RunConfig, Arc<Mutex<Vec<Prompt>>>) {
    let seen = Arc::default();
    let prompter = Scripted {
        answers: Mutex::new(answers.into()),
        delay,
        seen: Arc::clone(&seen),
    };
    let cfg = RunConfig {
        interactive: InteractivePolicy::Ask,
        check_drift: false,
        quiet: true,
        ..RunConfig::new("http://127.0.0.1:9")
    }
    .prompter(prompter);
    (cfg, seen)
}

/// A suite whose interactive test pauses with `message`, with a cleanup
/// counted in `cleaned`.
fn pausing(message: &'static str, cleaned: &Arc<AtomicUsize>, opts: TestOpts) -> Suite {
    let cleaned = cleaned.clone();
    Suite::new("people").test_with("check", opts, move |cx| {
        let cleaned = cleaned.clone();
        async move {
            cx.defer("count", move |_| async move {
                cleaned.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            apitest::dsl::step("finalize", cx.pause(message)).await
        }
    })
}

/// The only test of `report`.
fn only(report: &SuiteReport) -> &TestReport {
    assert_eq!(report.tests.len(), 1, "{report:?}");
    &report.tests[0]
}

#[tokio::test]
async fn continue_passes_and_records_the_pause() {
    let cleaned = Arc::new(AtomicUsize::new(0));
    let (cfg, seen) = cfg(vec![Verdict::Continue], Duration::from_millis(50));
    let suite = pausing("check the inbox", &cleaned, TestOpts::interactive());
    let report = run_suite(&suite, &cfg).await;
    let t = only(&report);
    assert_eq!(t.outcome, Outcome::Passed);
    assert!(t.paused_ms >= 50.0, "{}", t.paused_ms);
    let pause = t
        .steps
        .iter()
        .find(|s| s.name == "pause: check the inbox")
        .unwrap();
    assert_eq!(pause.verdict.as_deref(), Some("continue"));

    let prompt = &seen.lock().unwrap()[0];
    assert_eq!(prompt.step.as_deref(), Some("finalize"));
    assert_eq!(prompt.test, "people::check");
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fail_skip_and_abort_end_the_test_and_cleanups_run() {
    let cases = [
        (
            Verdict::Fail(Some("no mail".into())),
            "failed at a pause: no mail",
        ),
        (Verdict::Abort, "the run was aborted at a pause"),
        (Verdict::Skip, "skipped at a pause"),
    ];
    for (verdict, expected) in cases {
        let cleaned = Arc::new(AtomicUsize::new(0));
        let (cfg, _) = cfg(vec![verdict.clone()], Duration::ZERO);
        let report = run_suite(&pausing("look", &cleaned, TestOpts::interactive()), &cfg).await;
        let outcome = format!("{:?}", only(&report).outcome);
        assert!(outcome.contains(expected), "{verdict:?}: {outcome}");
        assert_eq!(cleaned.load(Ordering::SeqCst), 1, "{verdict:?}");
    }
}

/// An abort fails the paused test and cancels the run: the next test is
/// skipped as `cancelled`, the cleanup still runs, the run fails and its
/// events end with a cancelled `RunFinished`.
#[tokio::test]
async fn abort_cancels_the_run() {
    let cleaned = Arc::new(AtomicUsize::new(0));
    let (sink, mut rx) = EventSink::new();
    let (cfg, _) = cfg(vec![Verdict::Abort], Duration::ZERO);
    let cfg = cfg.events(sink);
    let suite = pausing("look", &cleaned, TestOpts::interactive()).test("later", |_| async {
        panic!("an aborted run starts no further test")
    });
    let report = observe_run(std::slice::from_ref(&suite), &cfg, {
        let (suite, cfg) = (suite.clone(), cfg.clone());
        async move {
            let report = Box::pin(run_suite(&suite, &cfg)).await;
            let passed = report.passed();
            (report, passed)
        }
    })
    .await;

    assert!(cfg.cancel.cut_short());
    let [first, later] = &report.tests[..] else {
        panic!("{report:?}");
    };
    assert!(
        matches!(&first.outcome, Outcome::Failed { message, .. } if message.contains("aborted at a pause")),
        "{first:?}"
    );
    let cancelled = Outcome::Skipped {
        reason: "cancelled".into(),
    };
    assert_eq!(later.outcome, cancelled);
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    assert!(!report.passed());
    let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv()).collect();
    assert!(
        matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: RunOutcome::Cancelled,
                ..
            })
        ),
        "{events:?}"
    );
}

/// A prompter that gives up because the run was cancelled, as the TUI
/// does when watch mode cancels it, ends the test as `cancelled` at once:
/// the cleanup runs and the run counts as cut short.
#[tokio::test]
async fn a_prompt_given_up_on_a_cancel_skips_the_test() {
    /// Cancels the run, then gives up.
    #[derive(Debug)]
    struct Closing(apitest::Cancel);

    impl Prompter for Closing {
        fn ask(&self, _: Prompt) -> BoxFut<Verdict> {
            self.0.cancel();
            Box::pin(async { anyhow::bail!("the prompt was closed") })
        }
    }

    let cleaned = Arc::new(AtomicUsize::new(0));
    let (cfg, _) = cfg(vec![], Duration::ZERO);
    let cfg = RunConfig {
        cancel_grace: Duration::from_secs(60),
        ..cfg
    };
    let cfg = cfg.clone().prompter(Closing(cfg.cancel.clone()));
    let report = run_suite(&pausing("look", &cleaned, TestOpts::interactive()), &cfg).await;
    let t = only(&report);
    let cancelled = Outcome::Skipped {
        reason: "cancelled".into(),
    };
    assert_eq!(t.outcome, cancelled);
    assert_eq!(t.steps[0].verdict.as_deref(), Some("cancelled"));
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    assert!(cfg.cancel.cut_short());
}

#[tokio::test]
async fn a_caught_skip_still_skips() {
    let (cfg, _) = cfg(vec![Verdict::Skip], Duration::ZERO);
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        let _ = cx.pause("look").await;
        Ok(())
    });
    let report = run_suite(&suite, &cfg).await;
    assert!(matches!(only(&report).outcome, Outcome::Skipped { .. }));
    assert!(report.passed());
}

#[tokio::test]
async fn confirm_no_fails_with_the_note() {
    let (cfg, _) = cfg(
        vec![Verdict::Fail(Some("total wrong".into()))],
        Duration::ZERO,
    );
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        cx.confirm("invoice ok?").await
    });
    let report = run_suite(&suite, &cfg).await;
    let Outcome::Failed { message, .. } = &only(&report).outcome else {
        panic!("{report:?}");
    };
    assert!(message.contains("answered no: total wrong"), "{message}");
}

#[tokio::test]
async fn paused_time_extends_the_deadline() {
    let cleaned = Arc::new(AtomicUsize::new(0));
    let (cfg, _) = cfg(vec![Verdict::Continue], Duration::from_millis(400));
    let opts = TestOpts::interactive().timeout(Duration::from_millis(200));
    let report = run_suite(&pausing("slow person", &cleaned, opts), &cfg).await;
    let t = only(&report);
    assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
    assert!(t.paused_ms >= 400.0, "{}", t.paused_ms);
}

#[tokio::test]
async fn a_pause_timeout_fails_the_test() {
    let (cfg, _) = cfg(vec![], Duration::from_secs(30));
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        let kind = apitest::prompt::PromptKind::Pause;
        cx.prompt(kind, "anyone?".into(), Some(Duration::from_millis(100)))
            .await
            .map(drop)
    });
    let report = run_suite(&suite, &cfg).await;
    let t = only(&report);
    assert!(format!("{:?}", t.outcome).contains("no answer"), "{t:?}");
    assert_eq!(t.steps[0].verdict.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn prompts_are_redacted() {
    let (cfg, seen) = cfg(vec![Verdict::Continue], Duration::ZERO);
    cfg.redactor.secret("hunter2-token");
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        cx.pause("type hunter2-token into the form").await
    });
    let report = run_suite(&suite, &cfg).await;
    assert_eq!(only(&report).outcome, Outcome::Passed);
    let shown = &seen.lock().unwrap()[0].message;
    assert_eq!(shown, "type *** into the form");
    assert!(!format!("{report:?}").contains("hunter2-token"));
}

#[tokio::test]
async fn an_undeclared_pause_fails_in_a_run_that_does_not_ask() {
    let (mut cfg, seen) = cfg(vec![], Duration::ZERO);
    cfg.interactive = InteractivePolicy::Skip;
    let suite = Suite::new("people").test("check", |cx| async move { cx.pause("look").await });
    let report = run_suite(&suite, &cfg).await;
    let outcome = format!("{:?}", only(&report).outcome);
    assert!(outcome.contains("mark the test interactive"), "{outcome}");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn scripts_pause_and_confirm() {
    let (cfg, seen) = cfg(vec![Verdict::Continue, Verdict::Fail(None)], Duration::ZERO);
    let src = r#"
        let s = suite("people");
        s.test("check", #{ interactive: true }, |cx| {
            cx.pause("look at the screen", #{ timeout_ms: 5000 });
            cx.confirm("all fine?");
        });
        s
    "#;
    let suites = apitest::script::rhai::load_str(src, Path::new(".")).unwrap();
    let report = run_suite(&suites[0], &cfg).await;
    let outcome = format!("{:?}", only(&report).outcome);
    assert!(outcome.contains("answered no"), "{outcome}");
    assert_eq!(seen.lock().unwrap().len(), 2);

    let (cfg, _) = cfg_with(vec![Verdict::Continue]);
    let js = r#"
        const s = suite("people");
        s.test("check", { interactive: true }, (cx) => cx.pause("look", { timeoutMs: 5000 }));
    "#;
    let suites = apitest::script::js::load_str(js, Path::new("."), 1).unwrap();
    let report = run_suite(&suites[0], &cfg).await;
    assert_eq!(only(&report).outcome, Outcome::Passed);
}

/// [`cfg`] without a delay.
fn cfg_with(answers: Vec<Verdict>) -> (RunConfig, Arc<Mutex<Vec<Prompt>>>) {
    cfg(answers, Duration::ZERO)
}

#[tokio::test]
async fn paused_time_extends_a_script_deadline() {
    let (cfg, _) = cfg(vec![Verdict::Continue], Duration::from_millis(400));
    let src = r#"
        let s = suite("people");
        s.test("check", #{ interactive: true, timeout_ms: 200 }, |cx| {
            cx.pause("slow person");
        });
        s
    "#;
    let suites = apitest::script::rhai::load_str(src, Path::new(".")).unwrap();
    let report = run_suite(&suites[0], &cfg).await;
    let t = only(&report);
    assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
    assert!(t.paused_ms >= 400.0, "{}", t.paused_ms);
}

#[tokio::test]
async fn end_of_input_fails_even_when_caught() {
    let (cfg, _) = cfg(vec![], Duration::ZERO);
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        let _ = cx.pause("anyone?").await;
        Ok(())
    });
    let report = run_suite(&suite, &cfg).await;
    let outcome = format!("{:?}", only(&report).outcome);
    assert!(outcome.contains("end of input"), "{outcome}");
    assert_eq!(only(&report).steps[0].verdict.as_deref(), Some("error"));
}

#[tokio::test]
async fn notes_and_last_responses_are_redacted() {
    let (cfg, seen) = cfg(
        vec![Verdict::Fail(Some("saw hunter2-token in the mail".into()))],
        Duration::ZERO,
    );
    cfg.redactor.secret("hunter2-token");
    let server = apitest::TestServer::axum(axum::Router::new().route(
        "/echo",
        axum::routing::get(|| async { "body with hunter2-token" }),
    ))
    .await
    .unwrap();
    let cfg = RunConfig {
        base_url: server.base_url(),
        ..cfg
    };
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        cx.request("GET", "/echo").send().await?;
        cx.pause("look").await
    });
    let report = run_suite(&suite, &cfg).await;
    let t = only(&report);
    let last = seen.lock().unwrap()[0].last_response.clone().unwrap();
    assert!(
        last.contains("body with ***") && !last.contains("hunter2"),
        "{last}"
    );
    assert_eq!(
        t.steps.last().unwrap().verdict.as_deref(),
        Some("fail: saw *** in the mail")
    );
    let outcome = format!("{:?}", t.outcome);
    assert!(outcome.contains("saw *** in the mail"), "{outcome}");
    assert!(!format!("{report:?}").contains("hunter2"));
}

/// Two pauses at once in one test both get asked, one after the other,
/// and both are recorded.
#[tokio::test]
async fn concurrent_pauses_take_turns() {
    let (cfg, seen) = cfg_with(vec![Verdict::Continue, Verdict::Continue]);
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        let (a, b) = tokio::join!(cx.pause("first"), cx.pause("second"));
        a.and(b)
    });
    let report = run_suite(&suite, &cfg).await;
    let t = only(&report);
    assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
    assert_eq!(seen.lock().unwrap().len(), 2);
    let pauses = t.steps.iter().filter(|s| s.name.starts_with("pause: "));
    assert_eq!(pauses.count(), 2, "{t:?}");
}

/// Two pauses at once keep the frame paused until the second ends: the
/// deadline moves past both and the paused time spans both waits.
#[tokio::test]
async fn concurrent_pauses_extend_the_deadline_until_the_last_ends() {
    let (cfg, _) = cfg(
        vec![Verdict::Continue, Verdict::Continue],
        Duration::from_millis(300),
    );
    let opts = TestOpts::interactive().timeout(Duration::from_millis(200));
    let suite = Suite::new("people").test_with("check", opts, |cx| async move {
        let (a, b) = tokio::join!(cx.pause("first"), cx.pause("second"));
        a.and(b)
    });
    let report = run_suite(&suite, &cfg).await;
    let t = only(&report);
    assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
    // The second waits for the first's turn, then for its own answer.
    assert!(t.paused_ms >= 600.0, "{}", t.paused_ms);
}

/// A long last response is cut, and the cut is marked.
#[tokio::test]
async fn long_last_responses_are_cut() {
    let (cfg, seen) = cfg_with(vec![Verdict::Continue]);
    let server = apitest::TestServer::axum(
        axum::Router::new().route("/long", axum::routing::get(|| async { "x".repeat(3000) })),
    )
    .await
    .unwrap();
    let cfg = RunConfig {
        base_url: server.base_url(),
        ..cfg
    };
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        cx.request("GET", "/long").send().await?;
        cx.pause("look").await
    });
    let report = run_suite(&suite, &cfg).await;
    assert_eq!(only(&report).outcome, Outcome::Passed);
    let last = seen.lock().unwrap()[0].last_response.clone().unwrap();
    assert!(last.ends_with(&format!("{}…", "x".repeat(2000))), "{last}");
}

/// Bad prompt options fail the script's test before anyone is asked.
#[tokio::test]
async fn scripts_refuse_bad_prompt_options() {
    let (cfg, seen) = cfg_with(vec![]);
    let src = r#"
        let s = suite("people");
        s.test("check", #{ interactive: true }, |cx| cx.confirm("ok?", #{ soon: 1 }));
        s
    "#;
    let suites = apitest::script::rhai::load_str(src, Path::new(".")).unwrap();
    let outcome = format!("{:?}", only(&run_suite(&suites[0], &cfg).await).outcome);
    assert!(
        outcome.contains("confirm: unknown option 'soon'"),
        "{outcome}"
    );

    let js = r#"
        const s = suite("people");
        s.test("check", { interactive: true }, (cx) => cx.confirm("ok?", { timeout_ms: "soon" }));
    "#;
    let suites = apitest::script::js::load_str(js, Path::new("."), 1).unwrap();
    let outcome = format!("{:?}", only(&run_suite(&suites[0], &cfg).await).outcome);
    assert!(outcome.contains("`timeout_ms` must be"), "{outcome}");
    assert!(seen.lock().unwrap().is_empty());
}

/// Cancelling the run stops a script waiting at a pause; the test is
/// cancelled rather than left waiting for the person.
#[tokio::test]
async fn a_cancel_stops_a_script_at_a_pause() {
    let (cfg, _) = cfg(vec![Verdict::Continue], Duration::from_secs(30));
    let cfg = RunConfig {
        cancel_grace: Duration::from_millis(100),
        ..cfg
    };
    let src = r#"
        let s = suite("people");
        s.test("check", #{ interactive: true }, |cx| cx.pause("look"));
        s
    "#;
    let suites = apitest::script::rhai::load_str(src, Path::new(".")).unwrap();
    let cancel = cfg.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    let run = run_suite(&suites[0], &cfg);
    let report = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the cancel stops the pause");
    let outcome = format!("{:?}", only(&report).outcome);
    assert!(outcome.contains("cancelled"), "{outcome}");
}

/// A load run never asks: a pause in a load test fails the iteration.
#[tokio::test]
async fn load_iterations_cannot_pause() {
    use apitest::load::{Executor, LoadPlan, Scenario, run_load};

    let (cfg, seen) = cfg_with(vec![Verdict::Continue]);
    let suite = Suite::new("people").test("pauses", |cx| async move { cx.pause("look").await });
    let executor = Executor::Iterations {
        vus: 1,
        iterations: 1,
    };
    let plan = LoadPlan::new(suite).scenario(Scenario::new("pauses", executor));
    let report = run_load(&plan, &cfg).await;
    let errors = report.scenarios[0].sample_errors.join("\n");
    assert!(errors.contains("load runs cannot pause"), "{report:?}");
    assert!(seen.lock().unwrap().is_empty());
}

/// `cx.ask` returns the typed text as is and records it redacted.
#[tokio::test]
async fn ask_returns_the_answer_and_records_it_redacted() {
    let (cfg, seen) = cfg_with(vec![Verdict::Answer("otp hunter2-token".into())]);
    cfg.redactor.secret("hunter2-token");
    let suite = Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
        let answer = cx.ask("code for hunter2-token?").await?;
        anyhow::ensure!(answer == "otp hunter2-token", "got {answer}");
        Ok(())
    });
    let report = run_suite(&suite, &cfg).await;
    let t = only(&report);
    assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
    assert_eq!(seen.lock().unwrap()[0].message, "code for ***?");
    assert_eq!(t.steps[0].name, "ask: code for ***?");
    assert_eq!(t.steps[0].verdict.as_deref(), Some("answer: otp ***"));
    assert!(!format!("{report:?}").contains("hunter2"));
}

/// An `ask_secret` answer, long or too short to mask, appears in no report,
/// `JUnit` file or event; it is recorded as `provided`, and the long one is
/// registered as a secret of the run. Each prompt is sent as a step.
#[tokio::test]
async fn secret_answers_appear_nowhere() {
    let (long, short) = ("Zebra-Quokka-77", "q7Z");
    let (sink, mut rx) = EventSink::new();
    let (cfg, _) = cfg_with(vec![
        Verdict::Answer(long.into()),
        Verdict::Answer(short.into()),
    ]);
    let cfg = cfg.events(sink);
    let suite =
        Suite::new("people").test_with("check", TestOpts::interactive(), move |cx| async move {
            let password = cx.ask_secret("password?").await?;
            let pin = cx.ask_secret("pin?").await?;
            anyhow::ensure!(password == long && pin == short, "wrong answers");
            Ok(())
        });
    let report = observe_run(std::slice::from_ref(&suite), &cfg, {
        let (suite, cfg) = (suite.clone(), cfg.clone());
        async move {
            let report = Box::pin(run_suite(&suite, &cfg)).await;
            let passed = report.passed();
            (report, passed)
        }
    })
    .await;

    let t = only(&report);
    assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
    let verdicts: Vec<_> = t
        .steps
        .iter()
        .filter_map(|s| s.verdict.as_deref())
        .collect();
    assert_eq!(verdicts, ["provided", "provided"]);
    let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv()).collect();
    let started: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::StepStarted { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(started, ["ask_secret: password?", "ask_secret: pin?"]);
    let finished = events
        .iter()
        .filter(|e| matches!(e, Event::StepFinished { error: None, .. }))
        .count();
    assert_eq!(finished, 2);
    assert!(t.steps.iter().all(|s| s.id.is_some()), "{t:?}");
    let written = [
        serde_json::to_string(&report).unwrap(),
        apitest::report::junit_xml(std::slice::from_ref(&report)),
        serde_json::to_string(&events).unwrap(),
        format!("{report:?}{events:?}"),
    ];
    for text in written {
        assert!(!text.contains(long) && !text.contains(short), "{text}");
    }
    assert_eq!(cfg.redactor.redact(long), "***");
}

/// Skip, fail and abort end an ask as they end a pause.
#[tokio::test]
async fn an_ask_can_be_skipped_or_failed() {
    for (verdict, expected) in [
        (Verdict::Skip, "skipped at a pause"),
        (
            Verdict::Fail(Some("no sms".into())),
            "failed at a pause: no sms",
        ),
        (Verdict::Abort, "the run was aborted at a pause"),
    ] {
        let (cfg, _) = cfg_with(vec![verdict.clone()]);
        let suite =
            Suite::new("people").test_with("check", TestOpts::interactive(), |cx| async move {
                let _ = cx.ask_secret("pin?").await;
                Ok(())
            });
        let outcome = format!("{:?}", only(&run_suite(&suite, &cfg).await).outcome);
        assert!(outcome.contains(expected), "{verdict:?}: {outcome}");
    }
}

/// A run that does not ask fails an ask like a pause, without asking.
#[tokio::test]
async fn an_ask_fails_in_a_run_that_does_not_ask() {
    let (mut cfg, seen) = cfg_with(vec![]);
    cfg.interactive = InteractivePolicy::Fail;
    let suite = Suite::new("people").test("check", |cx| async move {
        cx.ask_secret("pin?").await.map(drop)
    });
    let outcome = format!("{:?}", only(&run_suite(&suite, &cfg).await).outcome);
    assert!(
        outcome.contains("cx.ask_secret needs a person")
            && outcome.contains("mark the test interactive"),
        "{outcome}"
    );
    assert!(seen.lock().unwrap().is_empty());
}

/// Rhai's `cx.ask` / `cx.ask_secret` and JavaScript's `cx.ask` /
/// `cx.askSecret` return the answers; options work as for a pause.
#[tokio::test]
async fn scripts_ask() {
    let answers = || {
        vec![
            Verdict::Answer("c-42".into()),
            Verdict::Answer("Zebra-Quokka-77".into()),
        ]
    };
    let (cfg, seen) = cfg_with(answers());
    let src = r#"
        let s = suite("people");
        s.test("check", #{ interactive: true }, |cx| {
            let code = cx.ask("code?");
            let pin = cx.ask_secret("pin?", #{ timeout_ms: 5000 });
            assert_eq(code + "/" + pin, "c-42/Zebra-Quokka-77");
        });
        s
    "#;
    let suites = apitest::script::rhai::load_str(src, Path::new(".")).unwrap();
    let report = run_suite(&suites[0], &cfg).await;
    assert_eq!(only(&report).outcome, Outcome::Passed, "{report:?}");
    let kinds: Vec<_> = seen.lock().unwrap().iter().map(|p| p.kind).collect();
    assert_eq!(kinds, [PromptKind::Ask, PromptKind::AskSecret]);

    let js = r#"
        const s = suite("people");
        s.test("check", { interactive: true }, (cx) => {
            const code = cx.ask("code?", { timeoutMs: 5000 });
            const pin = cx.askSecret("pin?");
            assertEq(`${code}/${pin}`, "c-42/Zebra-Quokka-77");
            assertEq(cx.pause("look"), undefined);
        });
    "#;
    let mut js_answers = answers();
    js_answers.push(Verdict::Continue);
    let (cfg, seen) = cfg_with(js_answers);
    let suites = apitest::script::js::load_str(js, Path::new("."), 1).unwrap();
    let report = run_suite(&suites[0], &cfg).await;
    assert_eq!(only(&report).outcome, Outcome::Passed, "{report:?}");
    let kinds: Vec<_> = seen.lock().unwrap().iter().map(|p| p.kind).collect();
    assert_eq!(
        kinds,
        [PromptKind::Ask, PromptKind::AskSecret, PromptKind::Pause]
    );
}

/// The Gherkin steps `I pause: "…"`, `a person confirms "…"`, `I ask "…" as
/// "…"` and `I ask secretly "…" as "…"`.
#[cfg(feature = "cucumber")]
mod gherkin {
    use super::*;
    use apitest::cucumber::{FeatureOptions, Steps, load_str};

    /// Compiles one `@interactive` scenario of `steps` with the built-in steps
    /// and `the value "a" is "b"`, which checks an interpolated value.
    fn scenario(steps: &str) -> Suite {
        let src = format!("Feature: people\n  @interactive\n  Scenario: check\n{steps}");
        let library = Steps::builtin()
            .step(r#"the value "([^"]*)" is "([^"]*)""#, |w, a| async move {
                let got = w.interpolate(a.get(1)?)?;
                anyhow::ensure!(got == a.get(2)?, "got {got}");
                Ok(())
            })
            .unwrap();
        load_str(
            &src,
            Path::new("people.feature"),
            &FeatureOptions::default(),
            Arc::new(library),
        )
        .unwrap()
    }

    /// Continue passes a pause step, recorded under the Gherkin step it ran
    /// in; skip and fail end the scenario that way.
    #[tokio::test]
    async fn pause_continues_skips_or_fails() {
        let (cfg, seen) = cfg_with(vec![Verdict::Continue]);
        let suite = scenario("    Then I pause: \"check the inbox\"\n");
        let report = run_suite(&suite, &cfg).await;
        let t = only(&report);
        assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
        let pause = t
            .steps
            .iter()
            .find(|s| s.name == "pause: check the inbox")
            .unwrap();
        assert_eq!(pause.verdict.as_deref(), Some("continue"));
        let step = seen.lock().unwrap()[0].step.clone();
        assert_eq!(step.as_deref(), Some("Then I pause: \"check the inbox\""));

        for (verdict, expected) in [
            (Verdict::Skip, "skipped at a pause"),
            (
                Verdict::Fail(Some("no mail".into())),
                "failed at a pause: no mail",
            ),
        ] {
            let (cfg, _) = cfg_with(vec![verdict.clone()]);
            let outcome = format!("{:?}", only(&run_suite(&suite, &cfg).await).outcome);
            assert!(outcome.contains(expected), "{verdict:?}: {outcome}");
        }
    }

    /// Yes passes a confirm step, no fails it with the person's note.
    #[tokio::test]
    async fn confirm_passes_or_fails() {
        let suite = scenario("    Then a person confirms \"invoice ok?\"\n");
        let (cfg, seen) = cfg_with(vec![Verdict::Continue]);
        assert_eq!(
            only(&run_suite(&suite, &cfg).await).outcome,
            Outcome::Passed
        );
        assert_eq!(seen.lock().unwrap()[0].kind, PromptKind::Confirm);

        let (cfg, _) = cfg_with(vec![Verdict::Fail(Some("wrong total".into()))]);
        let outcome = format!("{:?}", only(&run_suite(&suite, &cfg).await).outcome);
        assert!(outcome.contains("wrong total"), "{outcome}");
    }

    /// An ask's answer is remembered for `{{name}}` in later steps.
    #[tokio::test]
    async fn an_answer_reaches_later_steps() {
        let (cfg, seen) = cfg_with(vec![Verdict::Answer("c-42".into())]);
        let suite = scenario(
            "    Given I ask \"code\" as \"otp\"\n    Then the value \"{{otp}}\" is \"c-42\"\n",
        );
        let report = run_suite(&suite, &cfg).await;
        let t = only(&report);
        assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
        assert_eq!(seen.lock().unwrap()[0].kind, PromptKind::Ask);
        let ask = t.steps.iter().find(|s| s.name == "ask: code").unwrap();
        assert_eq!(ask.verdict.as_deref(), Some("answer: c-42"));
    }

    /// A secret answer reaches later steps but no report, `JUnit` file or
    /// event; it is recorded as `provided` and masked from then on, also in
    /// a later question it is interpolated into. The feature never holds the
    /// secret itself, so only its registration can mask it.
    #[tokio::test]
    async fn a_secret_answer_appears_nowhere() {
        let secret = "Zebra-Quokka-77";
        let (sink, mut rx) = EventSink::new();
        let (cfg, seen) = cfg_with(vec![Verdict::Answer(secret.into()), Verdict::Continue]);
        let cfg = cfg.events(sink);
        let suite = scenario(
            "    Given I ask secretly \"password\" as \"pw\"\n    Then I pause: \"type {{pw}} at the reader\"\n",
        );
        let report = observe_run(std::slice::from_ref(&suite), &cfg, {
            let (suite, cfg) = (suite.clone(), cfg.clone());
            async move {
                let report = Box::pin(run_suite(&suite, &cfg)).await;
                let passed = report.passed();
                (report, passed)
            }
        })
        .await;

        let t = only(&report);
        assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
        let (kind, message) = {
            let seen = seen.lock().unwrap();
            (seen[0].kind, seen[1].message.clone())
        };
        assert_eq!(kind, PromptKind::AskSecret);
        // The answer reached the later step, masked in its question.
        assert_eq!(message, "type *** at the reader");
        assert!(
            t.steps
                .iter()
                .any(|s| s.name == "pause: type *** at the reader")
        );
        assert_eq!(cfg.redactor.redact(secret), "***");
        let ask = t.steps.iter().find(|s| s.name == "ask_secret: password");
        assert_eq!(ask.unwrap().verdict.as_deref(), Some("provided"));
        let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv()).collect();
        let written = [
            serde_json::to_string(&report).unwrap(),
            apitest::report::junit_xml(std::slice::from_ref(&report)),
            serde_json::to_string(&events).unwrap(),
        ];
        for text in written {
            assert!(!text.contains(secret), "{text}");
        }
    }

    /// Without `@interactive`, a pause step fails in a run that does not ask,
    /// as `cx.pause` does, without asking.
    #[tokio::test]
    async fn an_undeclared_pause_step_fails_in_a_run_that_does_not_ask() {
        let (mut cfg, seen) = cfg_with(vec![]);
        cfg.interactive = InteractivePolicy::Skip;
        let src = "Feature: people\n  Scenario: check\n    Then I pause: \"look\"\n";
        let suite = load_str(
            src,
            Path::new("people.feature"),
            &FeatureOptions::default(),
            Arc::new(Steps::builtin()),
        )
        .unwrap();
        let outcome = format!("{:?}", only(&run_suite(&suite, &cfg).await).outcome);
        assert!(outcome.contains("mark the test interactive"), "{outcome}");
        assert!(seen.lock().unwrap().is_empty());
    }
}

/// `step_retry`: a failed step asks whether to run it again.
mod retry {
    use super::*;
    use apitest::dsl::step_retry;

    /// A suite whose interactive test runs step `send` with `step_retry`: it
    /// fails with `boom` until `passes_from` attempts were made (never for
    /// 0), counted in `attempts`, with a cleanup counted in `cleaned`.
    fn retrying(
        passes_from: usize,
        attempts: &Arc<AtomicUsize>,
        cleaned: &Arc<AtomicUsize>,
    ) -> Suite {
        retrying_with(passes_from, attempts, cleaned, TestOpts::interactive())
    }

    /// [`retrying`] with the test options `opts`.
    fn retrying_with(
        passes_from: usize,
        attempts: &Arc<AtomicUsize>,
        cleaned: &Arc<AtomicUsize>,
        opts: TestOpts,
    ) -> Suite {
        let (attempts, cleaned) = (attempts.clone(), cleaned.clone());
        Suite::new("people").test_with("check", opts, move |cx| {
            let (attempts, cleaned) = (attempts.clone(), cleaned.clone());
            async move {
                cx.defer("count", move |_| async move {
                    cleaned.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
                let attempts = &attempts;
                step_retry("send", || async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    anyhow::ensure!(
                        passes_from != 0 && n >= passes_from,
                        "boom with hunter2-token"
                    );
                    Ok(n)
                })
                .await
                .map(drop)
            }
        })
    }

    /// The names and verdicts of the steps of `t`, and whether each failed.
    fn trail(t: &TestReport) -> Vec<(String, Option<String>, bool)> {
        t.steps
            .iter()
            .map(|s| (s.name.clone(), s.verdict.clone(), s.error.is_some()))
            .collect()
    }

    /// Retry runs the step again; its second attempt passes. Every attempt
    /// and the prompt are step records, the prompt names the step, shows
    /// the redacted error, and its time counts as paused.
    #[tokio::test]
    async fn retry_then_pass() {
        let (attempts, cleaned) = (Arc::default(), Arc::default());
        let (cfg, seen) = cfg(vec![Verdict::Continue], Duration::from_millis(50));
        cfg.redactor.secret("hunter2-token");
        let report = run_suite(&retrying(2, &attempts, &cleaned), &cfg).await;
        let t = only(&report);
        assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
        assert!(t.paused_ms >= 50.0, "{}", t.paused_ms);
        let retry = "retry: step 'send' failed: boom with ***".to_string();
        assert_eq!(
            trail(t),
            [
                ("send".into(), None, true),
                (retry, Some("retry".into()), false),
                ("send (attempt 2)".into(), None, false),
            ]
        );

        let prompt = &seen.lock().unwrap()[0];
        assert_eq!(prompt.kind, PromptKind::Retry);
        assert_eq!(prompt.step.as_deref(), Some("send"));
        assert_eq!(prompt.message, "step 'send' failed: boom with ***");
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    }

    /// After a retry fails too, fail ends the step with its own error and
    /// the person's note; so does an answer the prompter cannot give.
    #[tokio::test]
    async fn retry_then_fail() {
        for (answers, note) in [
            (
                vec![Verdict::Continue, Verdict::Fail(Some("still down".into()))],
                "not retried: still down",
            ),
            (vec![Verdict::Continue], "end of input"),
        ] {
            let (attempts, cleaned) = (Arc::default(), Arc::default());
            let (cfg, seen) = cfg_with(answers);
            let report = run_suite(&retrying(0, &attempts, &cleaned), &cfg).await;
            let t = only(&report);
            let Outcome::Failed { message, .. } = &t.outcome else {
                panic!("{t:?}");
            };
            assert!(message.contains(note), "{message}");
            assert!(
                message.contains("step 'send (attempt 2)' failed: boom"),
                "{message}"
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 2);
            assert_eq!(seen.lock().unwrap().len(), 2);
            assert_eq!(t.steps.len(), 4, "{t:?}");
            assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        }
    }

    /// Skip at the retry prompt skips the test, abort fails it and cancels
    /// the run; the step is not run again and cleanups run.
    #[tokio::test]
    async fn skip_and_abort_end_the_test() {
        for (verdict, label) in [(Verdict::Skip, "skip"), (Verdict::Abort, "abort")] {
            let (attempts, cleaned) = (Arc::default(), Arc::default());
            let (cfg, _) = cfg_with(vec![verdict]);
            let report = run_suite(&retrying(2, &attempts, &cleaned), &cfg).await;
            let t = only(&report);
            if label == "skip" {
                assert!(matches!(t.outcome, Outcome::Skipped { .. }), "{t:?}");
            } else {
                let outcome = format!("{:?}", t.outcome);
                assert!(outcome.contains("aborted at a pause"), "{outcome}");
                assert!(cfg.cancel.is_cancelled());
            }
            assert_eq!(t.steps[1].verdict.as_deref(), Some(label));
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        }
    }

    /// The time at the retry prompt moves the test's deadline.
    #[tokio::test]
    async fn the_retry_prompt_extends_the_deadline() {
        let (attempts, cleaned) = (Arc::default(), Arc::default());
        let (cfg, _) = cfg(vec![Verdict::Continue], Duration::from_millis(400));
        let opts = TestOpts::interactive().timeout(Duration::from_millis(200));
        let suite = retrying_with(2, &attempts, &cleaned, opts);
        let report = run_suite(&suite, &cfg).await;
        assert_eq!(only(&report).outcome, Outcome::Passed, "{report:?}");
    }

    /// In a run that does not ask, the step fails at once, without a prompt.
    #[tokio::test]
    async fn a_run_that_does_not_ask_fails_the_step() {
        for policy in [InteractivePolicy::Skip, InteractivePolicy::Fail] {
            let attempts = Arc::new(AtomicUsize::new(0));
            let (mut cfg, seen) = cfg_with(vec![Verdict::Continue]);
            cfg.interactive = policy;
            let suite = Suite::new("people").test("check", {
                let attempts = Arc::clone(&attempts);
                move |_| {
                    let attempts = attempts.clone();
                    async move {
                        step_retry("send", || async {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            anyhow::bail!("boom")
                        })
                        .await
                    }
                }
            });
            let report = run_suite(&suite, &cfg).await;
            let outcome = format!("{:?}", only(&report).outcome);
            assert!(outcome.contains("step 'send' failed: boom"), "{outcome}");
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            assert!(seen.lock().unwrap().is_empty());
        }
    }

    /// Rhai and JavaScript steps: named, nested, with their value and
    /// error; `step_retry` asks after a failure, names the step at the
    /// prompt and records every attempt.
    #[tokio::test]
    async fn script_steps() {
        let rhai = r#"
            let s = suite("people");
            s.test("check", #{ interactive: true }, |cx| {
                let n = step("outer", || {
                    step("inner", || 1) + 1
                });
                assert_eq(n, 2);
                let tries = [];
                let got = step_retry("send", || {
                    tries.push(1);
                    if tries.len() < 2 { throw "boom"; }
                    cx.pause("inside");
                    tries.len()
                });
                assert_eq(got, 2);
            });
            s
        "#;
        let js = r#"
            const s = suite("people");
            s.test("check", { interactive: true }, (cx) => {
                const n = cx.step("outer", () => cx.step("inner", () => 1) + 1);
                assertEq(n, 2);
                let tries = 0;
                const got = cx.stepRetry("send", () => {
                    tries++;
                    if (tries < 2) throw new Error("boom");
                    cx.pause("inside");
                    return tries;
                });
                assertEq(got, 2);
            });
        "#;
        let load = |js_src: bool| {
            if js_src {
                apitest::script::js::load_str(js, Path::new("."), 1).unwrap()
            } else {
                apitest::script::rhai::load_str(rhai, Path::new(".")).unwrap()
            }
        };
        for js_src in [false, true] {
            let (cfg, seen) = cfg_with(vec![Verdict::Continue, Verdict::Continue]);
            let report = run_suite(&load(js_src)[0], &cfg).await;
            assert_script_trail(only(&report), &seen.lock().unwrap());
        }
    }

    /// `t` passed with the step records of [`script_steps`], and its
    /// prompts named the step they ran in.
    fn assert_script_trail(t: &TestReport, seen: &[Prompt]) {
        assert_eq!(t.outcome, Outcome::Passed, "{t:?}");
        let names = trail(t);
        assert_eq!(names[0], ("inner".into(), None, false), "{names:?}");
        assert_eq!(names[1], ("outer".into(), None, false), "{names:?}");
        assert_eq!(names[2].0, "send", "{names:?}");
        assert!(names[2].2, "{names:?}");
        assert!(names[3].0.starts_with("retry: "), "{names:?}");
        assert!(names[3].0.contains("boom"), "{names:?}");
        assert_eq!(names[3].1.as_deref(), Some("retry"));
        assert_eq!(names[4].0, "pause: inside", "{names:?}");
        assert_eq!(
            names[5],
            ("send (attempt 2)".into(), None, false),
            "{names:?}"
        );
        assert_eq!(seen[0].kind, PromptKind::Retry);
        assert_eq!(seen[0].step.as_deref(), Some("send"));
        assert_eq!(seen[1].step.as_deref(), Some("send (attempt 2)"));
    }

    /// At a script's retry prompt, fail ends the step with its error and the
    /// note; a run that does not ask fails at the first error, unasked.
    #[tokio::test]
    async fn script_steps_fail() {
        let rhai = r#"
            let s = suite("people");
            s.test("check", |cx| { step_retry("send", || { throw "boom"; }); });
            s
        "#;
        let js = r#"
            const s = suite("people");
            s.test("check", (cx) => { cx.stepRetry("send", () => { throw new Error("boom"); }); });
        "#;
        for js_src in [false, true] {
            let load = || {
                if js_src {
                    apitest::script::js::load_str(js, Path::new("."), 1).unwrap()
                } else {
                    apitest::script::rhai::load_str(rhai, Path::new(".")).unwrap()
                }
            };
            let (cfg, seen) = cfg_with(vec![Verdict::Fail(Some("down".into()))]);
            let report = run_suite(&load()[0], &cfg).await;
            let outcome = format!("{:?}", only(&report).outcome);
            assert!(outcome.contains("not retried: down"), "{outcome}");
            assert!(outcome.contains("boom"), "{outcome}");
            assert_eq!(seen.lock().unwrap().len(), 1);

            let (mut cfg, seen) = cfg_with(vec![]);
            cfg.interactive = InteractivePolicy::Skip;
            let report = run_suite(&load()[0], &cfg).await;
            let t = only(&report);
            assert!(format!("{:?}", t.outcome).contains("boom"), "{t:?}");
            assert_eq!(t.steps.len(), 1, "{t:?}");
            assert!(seen.lock().unwrap().is_empty());
        }
    }

    /// Outside a running context `step_retry` is a plain step.
    #[tokio::test]
    async fn outside_a_run_it_is_a_step() {
        assert_eq!(step_retry("x", || async { Ok(7) }).await.unwrap(), 7);
        let e = step_retry("x", || async { anyhow::bail!("boom") }).await as anyhow::Result<()>;
        assert_eq!(format!("{:#}", e.unwrap_err()), "step 'x' failed: boom");
    }
}
