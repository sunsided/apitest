//! Run boundaries, scope and step events, and the run's fingerprint.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use sha2::{Digest, Sha256};

use super::{
    Event, EventSink, RunId, RunOutcome, ScopeEvent, StepId, SuitePlan, TestPlan, VERSION,
};
use crate::context::Ctx;
use crate::redact::MASK;
use crate::runner::{RunConfig, select_tests};
use crate::suite::Suite;

tokio::task_local! {
    /// The innermost step running on this task, while a sink is set.
    static STEP: StepId;
}

/// Runs `run` as one observed run of `suites`: with a sink set
/// ([`RunConfig::events`]), [`Event::RunStarted`] comes first and
/// [`Event::RunFinished`] last, on every path. `run` yields its result and
/// whether the run passed.
///
/// [`run_suite`](crate::run_suite) and [`run_suites`](crate::run_suites)
/// go through this; a caller that drives the suites itself (with
/// [`run_suite_in`](crate::runner::run_suite_in)) wraps its run in it. Don't
/// nest it: each call is a run of its own.
///
/// Without a sink, `run` is simply awaited. With one, it runs on a task of
/// its own, so a panic in it still ends the stream, with
/// [`RunOutcome::Crashed`].
///
/// # Panics
///
/// Re-raises a panic of `run` after `RunFinished` was queued, so the caller
/// sees the same panic as without a sink. Panics if the task was cancelled,
/// which only happens when the runtime shuts down.
pub async fn observe_run<T, F>(suites: &[Suite], cfg: &RunConfig, run: F) -> T
where
    F: Future<Output = (T, bool)> + Send + 'static,
    T: Send + 'static,
{
    let Some(sink) = &cfg.events else {
        return run.await.0;
    };

    let (id, started) = begin_run(sink, suites, cfg);
    let ran = match tokio::spawn(run).await {
        Ok(out) => Ok(out),
        Err(e) if e.is_panic() => Err(e.into_panic()),
        Err(e) => panic!("the run task ended without a result: {e}"),
    };
    end_run(sink, cfg, id, started, ran)
}

/// [`observe_run`] for a blocking `run`, such as the harness's, which drives
/// its own runtime. A panic in `run` is caught, ends the stream with
/// [`RunOutcome::Crashed`] and is then re-raised.
#[cfg(feature = "harness")]
pub(crate) fn observe_blocking<T>(
    suites: &[Suite],
    cfg: &RunConfig,
    run: impl FnOnce() -> (T, bool),
) -> T {
    let Some(sink) = &cfg.events else {
        return run().0;
    };

    let (id, started) = begin_run(sink, suites, cfg);
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    end_run(sink, cfg, id, started, ran)
}

/// Queues `RunStarted` and returns the run's id and start.
fn begin_run(sink: &EventSink, suites: &[Suite], cfg: &RunConfig) -> (RunId, Instant) {
    let id = run_id();
    sink.emit(run_started(id.clone(), suites, cfg), &cfg.redactor);
    (id, Instant::now())
}

/// Queues the end of the run that `ran` and returns its result, or
/// re-raises its panic.
fn end_run<T>(
    sink: &EventSink,
    cfg: &RunConfig,
    id: RunId,
    started: Instant,
    ran: std::thread::Result<(T, bool)>,
) -> T {
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    match ran {
        Ok((out, passed)) => {
            // Not `is_cancelled`: a cancel that came after the run's last test
            // ended does not turn a passed run into a cancelled one.
            let outcome = if cfg.cancel.cut_short() {
                RunOutcome::Cancelled
            } else if passed {
                RunOutcome::Passed
            } else {
                RunOutcome::Failed
            };
            sink.finish(id, outcome, ms, &cfg.redactor);
            out
        }
        Err(payload) => {
            let message = crate::context::panic_message(&*payload)
                .unwrap_or_else(|| "panic with a non-string payload".into());
            sink.finish(id, RunOutcome::Crashed { message }, ms, &cfg.redactor);
            std::panic::resume_unwind(payload)
        }
    }
}

/// `RunStarted` for a run of `suites` under `cfg`.
fn run_started(run: RunId, suites: &[Suite], cfg: &RunConfig) -> Event {
    let fingerprint_inputs = fingerprint_inputs(suites, cfg);
    Event::RunStarted {
        version: VERSION,
        run,
        fingerprint: fingerprint(&fingerprint_inputs),
        fingerprint_inputs,
        host: host(),
        suites: suites.iter().map(|s| plan(s, cfg)).collect(),
    }
}

/// The selected tests of `suite`.
fn plan(suite: &Suite, cfg: &RunConfig) -> SuitePlan {
    let tests = select_tests(suite, cfg)
        .into_iter()
        .map(|i| {
            let t = &suite.tests[i];
            TestPlan {
                id: suite.test_id(t),
                name: t.name.clone(),
                concurrency: t.opts.concurrency,
                resources: t.opts.resources.clone(),
            }
        })
        .collect();

    SuitePlan {
        suite: suite.name.clone(),
        tests,
    }
}

/// What changes what a run measures, as readable `(name, value)` pairs:
/// endpoints, pinned spec hashes, timeouts, parallelism, sampling, tracing
/// and every variable. A variable whose value the redactor masks counts by
/// its name only; any other value is redacted, so the hash covers exactly
/// what the readable pairs show and no secret.
fn fingerprint_inputs(suites: &[Suite], cfg: &RunConfig) -> Vec<(String, String)> {
    let mut inputs = vec![("base_url".to_string(), cfg.base_url.clone())];
    inputs.extend(
        cfg.services
            .iter()
            .map(|(n, u)| (format!("service.{n}"), u.clone())),
    );

    let pins: BTreeMap<String, String> = suites
        .iter()
        .flat_map(|s| &s.contracts)
        .map(|c| (format!("contract.{}", c.name), c.pinned.sha256.clone()))
        .collect();
    inputs.extend(pins);
    inputs.extend([
        ("test_timeout".into(), format!("{:?}", cfg.test_timeout)),
        ("hook_timeout".into(), format!("{:?}", cfg.hook_timeout)),
        ("max_parallel".into(), cfg.max_parallel.to_string()),
        ("validate_every".into(), cfg.validate_every.to_string()),
        ("tracing".into(), cfg.tracing.enabled.to_string()),
    ]);

    let names: BTreeSet<&String> = cfg
        .vars
        .keys()
        .chain(cfg.env_file_vars.keys())
        .chain(cfg.var_defaults.keys())
        .collect();
    for name in names {
        let value = cfg.lookup(name).unwrap_or_default();
        let shown = if cfg.redactor.redact(&value) == value {
            value
        } else {
            MASK.to_string()
        };
        inputs.push((format!("var.{name}"), shown));
    }

    for (_, v) in &mut inputs {
        cfg.redactor.redact_in_place(v);
    }

    inputs
}

/// SHA-256 over `inputs`, in lowercase hex.
///
/// # Cryptography note
///
/// The hash only tells runs with the same measuring conditions apart; it
/// protects nothing. Secret values never go in (they are masked in
/// `inputs` first), so the hash can't be used to guess a short password.
/// SHA-256 keeps a sufficient margin against Grover's algorithm, which
/// halves its collision and preimage security, so it stays adequate once
/// quantum computers arrive.
fn fingerprint(inputs: &[(String, String)]) -> String {
    let mut h = Sha256::new();
    for (k, v) in inputs {
        h.update(k.as_bytes());
        h.update([0]);
        h.update(v.as_bytes());
        h.update(b"\n");
    }

    h.finalize().iter().fold(String::new(), |mut hex, b| {
        // Writing into a `String` cannot fail.
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// The host name, from the environment or the kernel, else `unknown`.
// shortcut: no portable hostname call without a new dependency; macOS
// without `HOSTNAME` reads `unknown`. Upgrade when a consumer needs it there.
fn host() -> String {
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|v| std::env::var(v).ok())
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

/// A new run id: start time in milliseconds, process id and a counter.
fn run_id() -> RunId {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    RunId(format!("{ms}-{}-{n}", std::process::id()))
}

/// Runs `work` between `ScopeStarted` and `ScopeFinished` events for the
/// scope `kind` builds, when a sink is set.
pub(crate) async fn scoped<T>(
    cx: &Ctx,
    kind: impl FnOnce() -> ScopeEvent,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let cfg = cx.config();
    if cfg.events.is_none() {
        return work.await;
    }

    let (path, kind) = (cx.path(), kind());
    cfg.emit(|| Event::ScopeStarted {
        path: path.clone(),
        kind: kind.clone(),
    });
    let started = Instant::now();
    let result = work.await;
    cfg.emit(|| Event::ScopeFinished {
        path,
        kind,
        ms: started.elapsed().as_secs_f64() * 1000.0,
        at_ms: cfg.since_run(started),
        error: result.as_ref().err().map(|e| format!("{e:#}")),
    });

    result
}

/// With a sink set, sends `StepStarted` for a step `name` in `cx` and
/// returns its id and its parent, the step it runs in.
pub(crate) fn step_started(cx: &Ctx, name: &str) -> Option<(StepId, Option<StepId>)> {
    let sink = cx.config().events.as_ref()?;
    let (step, parent) = (sink.next_step(), current_step());
    cx.config().emit(|| Event::StepStarted {
        test: step_owner(cx),
        step,
        parent,
        name: name.to_string(),
    });

    Some((step, parent))
}

/// Sends `StepFinished` for `step` in `cx`, which began `started` and
/// took `ms`.
pub(crate) fn step_finished(
    cx: &Ctx,
    step: StepId,
    started: Instant,
    ms: f64,
    error: Option<String>,
) {
    let cfg = cx.config();
    cfg.emit(|| Event::StepFinished {
        test: step_owner(cx),
        step,
        ms,
        at_ms: cfg.since_run(started),
        error,
    });
}

/// The test id of `cx`, or its scope path outside a test.
fn step_owner(cx: &Ctx) -> String {
    cx.test_id().unwrap_or_else(|| cx.path())
}

/// Runs `work` as step `id`: steps and requests inside it see it as theirs.
pub(crate) async fn in_step<F: Future>(id: StepId, work: F) -> F::Output {
    STEP.scope(id, work).await
}

/// The innermost step running on this task, if a sink is set.
pub(crate) fn current_step() -> Option<StepId> {
    STEP.try_with(|s| *s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fingerprint inputs and hash of a run of no suites under `cfg`.
    fn of(cfg: &RunConfig) -> (Vec<(String, String)>, String) {
        let inputs = fingerprint_inputs(&[], cfg);
        let hash = fingerprint(&inputs);
        (inputs, hash)
    }

    /// A secret variable goes in by its name only, so changing it keeps the
    /// fingerprint; a plain one goes in as `name=value` and changes it.
    #[test]
    fn secrets_count_by_name_only() {
        let cfg = |password: &str, user: &str| {
            let cfg = RunConfig::new("http://api.test")
                .var("PASSWORD", password)
                .var("USER", user);
            cfg.redactor.secret(password);
            cfg
        };
        let (inputs, hash) = of(&cfg("hunter22", "ann"));
        assert!(inputs.contains(&("var.PASSWORD".into(), MASK.into())));
        assert!(inputs.contains(&("var.USER".into(), "ann".into())));
        assert!(!format!("{inputs:?}").contains("hunter22"));

        assert_eq!(of(&cfg("correct-horse", "ann")).1, hash);
        assert_ne!(of(&cfg("hunter22", "bob")).1, hash);
        assert_eq!(hash.len(), 64);
    }

    /// A secret inside another input, here the base URL, is masked before
    /// hashing: the hash matches what the readable inputs show.
    #[test]
    fn secrets_in_other_inputs_are_masked_before_hashing() {
        let cfg = |token: &str| {
            let cfg = RunConfig::new(format!("http://api.test/?t={token}"));
            cfg.redactor.secret(token);
            cfg
        };
        let (inputs, hash) = of(&cfg("s3cr3t-1"));
        assert_eq!(
            inputs[0],
            ("base_url".into(), format!("http://api.test/?t={MASK}"))
        );
        assert_eq!(of(&cfg("s3cr3t-2")).1, hash);
    }
}
