//! Context-free helpers: functions that find the running context on their own
//! ([`crate::context::current`]), so tests never pass `cx` around.

use std::future::{Future, IntoFuture};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use super::Actor;
use crate::context::{Ctx, current};
use crate::http::{Request, Response};
use crate::prompt::PromptKind;
use crate::report::StepReport;

/// A named actor from the configuration; see [`Actor::from_config`].
///
/// # Errors
///
/// See [`Actor::from_config`].
pub fn actor(name: &str) -> Result<Actor> {
    Actor::from_config(name)
}

/// The trace of the current test (see [`crate::trace`]).
///
/// # Errors
///
/// Fails outside a running fixture, hook, test or cleanup.
pub fn current_trace() -> Result<crate::trace::TraceContext> {
    Ok(current()?.trace())
}

/// The current context (for the rare case you need it explicitly).
///
/// # Errors
///
/// Fails outside a running fixture, hook, test or cleanup.
pub fn cx() -> Result<Ctx> {
    current()
}

/// A `--var` / `RunConfig::vars` value, else the environment variable.
///
/// # Errors
///
/// Fails outside a running fixture, hook, test or cleanup, or when the variable
/// is set neither as a run variable nor in the environment.
pub fn env(key: &str) -> Result<String> {
    current()?.env(key)
}

/// Registers a prepared request as a cleanup of the current scope. It runs when
/// the scope ends (LIFO), whether the test passed or not.
///
/// ```no_run
/// # use apitest::prelude::*;
/// # fn demo(patient: Actor) -> Result<()> {
/// undo(patient.call("deletePatient").expect(204))?;
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Fails outside a running fixture, hook, test or cleanup.
pub fn undo(req: Request<'static>) -> Result<()> {
    current()?.undo(req);
    Ok(())
}

/// Registers an arbitrary async cleanup of the current scope.
///
/// # Errors
///
/// Fails outside a running fixture, hook, test or cleanup.
pub fn defer<F, Fut>(label: impl Into<String>, f: F) -> Result<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    current()?.defer(label, move |_cx| f());
    Ok(())
}

/// Runs a named step: it is logged, timed, listed in the report (with ✓/✗ for
/// failed tests and in `JUnit` `system-out`), and its name is added to the error.
/// Accepts any future or request: `step("…", async { … })`, `step("…", req.expect(201))`.
///
/// Outside a running context the step still runs, it is just not logged or reported.
///
/// # Errors
///
/// Returns the error of `work`, with the step name added as context.
pub fn step<T, F>(name: impl Into<String>, work: F) -> impl Future<Output = Result<T>>
where
    F: IntoFuture<Output = Result<T>>,
{
    // Convert eagerly: the returned future then only holds concrete types, which
    // keeps it `Send` (rustc cannot always prove that through generic `IntoFuture`s).
    let name = name.into();
    let work = work.into_future();

    async move {
        let cx = current().ok();
        let ids = cx.as_ref().and_then(|cx| step_begun(cx, &name));
        let started = Instant::now();
        let work = crate::prompt::in_step(name.clone(), work);
        let result = match ids {
            Some((id, _)) => crate::events::in_step(id, work).await,
            None => work.await,
        };
        if let Some(cx) = &cx {
            let error = result.as_ref().err().map(|e| format!("{e:#}"));
            step_ended(cx, &name, ids, started, error);
        }

        result.with_context(|| format!("step '{name}' failed"))
    }
}

/// The step ids of a step `name` and its parent, as [`crate::events::step_started`].
pub(crate) type StepIds = Option<(crate::events::StepId, Option<crate::events::StepId>)>;

/// Logs the start of step `name` in `cx` and sends its `StepStarted`
/// event; returns its ids when the run has an event sink.
pub(crate) fn step_begun(cx: &Ctx, name: &str) -> StepIds {
    cx.log(format!("▸ {name}"));
    crate::events::step_started(cx, name)
}

/// Sends `StepFinished` for step `name`, begun `started` with `ids`, and
/// records it in `cx` with its `error`, if it failed.
pub(crate) fn step_ended(
    cx: &Ctx,
    name: &str,
    ids: StepIds,
    started: Instant,
    error: Option<String>,
) {
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    if let Some((id, _)) = ids {
        crate::events::step_finished(cx, id, started, duration_ms, error.clone());
    }

    cx.record_step(StepReport {
        name: name.to_string(),
        duration_ms,
        error,
        id: ids.map(|(id, _)| id),
        parent: ids.and_then(|(_, parent)| parent),
        verdict: None,
    });
}

/// Runs `work()` as a [`step`] that a person can run again after it failed.
/// In a run that asks ([`InteractivePolicy::Ask`]), a failure shows its
/// error at a prompt: retry calls `work` again as the step
/// `<name> (attempt <n>)`; fail lets the step fail with its own error and
/// the person's note; skip and abort end the test as at a pause. The time at
/// the prompt counts as paused. Each attempt is a step record, each prompt a
/// step `retry: <error>` with its verdict.
///
/// In any other run, under `apitest load` and outside a running context it
/// is [`step`] with a closure: a failure fails the step at once.
///
/// ```no_run
/// # use apitest::prelude::*;
/// # async fn demo(mailbox: &Actor) -> Result<()> {
/// let mails = step_retry("refund mail arrived", || async move {
///     mailbox.get("/messages").expect(200).await
/// })
/// .await?;
/// # Ok(())
/// # }
/// ```
///
/// [`InteractivePolicy::Ask`]: crate::interactive::InteractivePolicy::Ask
///
/// # Errors
///
/// Returns the error of the last attempt, as [`step`] does, with the
/// person's verdict added when they did not retry.
pub async fn step_retry<T, F, W>(name: impl Into<String>, mut work: F) -> Result<T>
where
    F: FnMut() -> W,
    W: IntoFuture<Output = Result<T>>,
{
    let name = name.into();
    let cx = current().ok().filter(Ctx::asks);
    let mut attempt = 1;
    loop {
        let error = match step(attempt_name(&name, attempt), work()).await {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        let Some(cx) = &cx else {
            return Err(error);
        };

        let asked = cx.prompt(PromptKind::Retry, format!("{error:#}"), None);
        if let Err(verdict) = crate::prompt::in_step(name.clone(), asked).await {
            return Err(error.context(format!("{verdict:#}")));
        }

        attempt += 1;
    }
}

/// The step name of the `attempt`th run of step `name`: the name itself
/// for the first.
pub(crate) fn attempt_name(name: &str, attempt: u32) -> String {
    if attempt == 1 {
        name.to_string()
    } else {
        format!("{name} (attempt {attempt})")
    }
}

/// Backoff state for [`eventually!`](crate::eventually): 50 ms growing by 1.5×
/// per attempt up to 1 s, until `timeout` has elapsed.
#[doc(hidden)]
pub struct Retry {
    /// When the first attempt started; the timeout counts from here.
    started: Instant,
    /// Total time budget for all attempts.
    timeout: Duration,
    /// Sleep before the next attempt. Never above 1 s.
    delay: Duration,
    /// Failed attempts so far, reported in the final error.
    attempts: u32,
}

impl Retry {
    /// Starts the clock for a retry loop with the given total budget.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Retry {
            started: Instant::now(),
            timeout,
            delay: Duration::from_millis(50),
            attempts: 0,
        }
    }

    /// Waits before the next attempt, or returns the final error once the time is up.
    ///
    /// # Errors
    ///
    /// Returns `err` (with the attempt count and elapsed time as context) when the
    /// next delay would exceed the timeout.
    pub async fn wait(&mut self, err: anyhow::Error) -> Result<()> {
        self.attempts += 1;
        if self.started.elapsed() + self.delay > self.timeout {
            return Err(err.context(format!(
                "still failing after {} attempts in {:.1}s",
                self.attempts,
                self.started.elapsed().as_secs_f64()
            )));
        }

        tokio::time::sleep(self.delay).await;
        self.delay = self.delay.mul_f32(1.5).min(Duration::from_secs(1));
        Ok(())
    }
}

/// Retries an expression until it succeeds (default: up to 10 s, backoff 50 ms → 1 s).
/// The expression is an async block body: it may use `.await` and `?`, and its
/// last expression is the `Result` to check. Evaluates to that `Result`.
///
/// ```no_run
/// # use apitest::prelude::*;
/// # use std::time::Duration;
/// # #[derive(serde::Deserialize)]
/// # struct Mail { body: String }
/// # #[derive(serde::Deserialize)]
/// # struct Job { done: bool }
/// # async fn demo(mailbox: Actor, api: Actor, email: String, id: String) -> Result<()> {
/// let mail: Mail = eventually!(mailbox.get("/messages").query("to", &email).expect(200).await?.get("/0"))?;
/// let job: Job = eventually!(within: Duration::from_secs(60), {
///     let job: Job = api.call("getJob").path("id", &id).expect(200).await?.get("")?;
///     anyhow::ensure!(job.done, "job still running");
///     Ok(job)
/// })?;
/// # Ok(())
/// # }
/// ```
///
/// A macro rather than a function taking a closure: the retried block is inlined
/// into the test's own future, so borrowing locals just works and the test stays `Send`.
#[macro_export]
macro_rules! eventually {
    (within: $timeout:expr, $($body:tt)+) => {{
        let mut __retry = $crate::dsl::Retry::new($timeout);
        loop {
            let __attempt: $crate::__private_anyhow::Result<_> = async { $($body)+ }.await;
            match __attempt {
                ::core::result::Result::Ok(v) => break ::core::result::Result::Ok(v),
                ::core::result::Result::Err(e) => {
                    if let ::core::result::Result::Err(e) = __retry.wait(e).await {
                        break ::core::result::Result::Err(e);
                    }
                }
            }
        }
    }};
    ($($body:tt)+) => {
        $crate::eventually!(within: ::std::time::Duration::from_secs(10), $($body)+)
    };
}

/// Where a redirect response points, as an absolute URL. `None` for any other
/// response, and for a `Location` that is missing or not a URL.
///
/// # Errors
///
/// Fails when the redirect leaves `http(s)`, or goes from `https` to `http`:
/// following those would fetch something other than a web page, or send the
/// visit in the clear.
fn redirect_target(resp: &Response) -> Result<Option<String>> {
    if !matches!(resp.status, 301..=303 | 307 | 308) {
        return Ok(None);
    }

    let (Ok(from), Some(location)) = (
        reqwest::Url::parse(&resp.request.url),
        resp.header("location"),
    ) else {
        return Ok(None);
    };
    let Ok(to) = from.join(location) else {
        return Ok(None);
    };

    match (from.scheme(), to.scheme()) {
        ("https", "http") => bail!("redirect from https to http is not followed"),
        (_, "http" | "https") => Ok(Some(to.to_string())),
        (_, other) => bail!("redirect to a '{other}:' URL is not followed"),
    }
}

/// `GET` an absolute URL, e.g. a link from an e-mail, following redirects.
///
/// Unlike other requests this also follows redirects to another origin (a mail
/// link that sends the browser on to the app), at most 10 of them. Those hops
/// carry nothing of the scope: neither its credentials (`cx.bearer(..)`,
/// `cx.auth(..)`) nor its default headers, which may hold a key. A redirect
/// from `https` to `http`, or to a URL that is not `http(s)`, is an error.
///
/// # Errors
///
/// Fails outside a running context, when the request cannot be sent, on a
/// redirect it does not follow (see above), or when the response status is
/// 4xx/5xx (the error shows the first 300 characters of the body).
pub async fn visit(url: &str) -> Result<Response> {
    let mut resp = Actor::anywhere().get(url).await?;
    // A context of the same run without any scope: no auth, no default headers.
    let bare = Ctx::root(current()?.shared.clone());
    for _ in 0..10 {
        let Some(next) = redirect_target(&resp)? else {
            break;
        };

        resp = bare.request("GET", &next).await?;
    }

    if resp.status >= 400 {
        bail!(
            "visiting {url} returned {}: {}",
            resp.status,
            resp.text.chars().take(300).collect::<String>()
        );
    }

    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A response to a request for `url` with `status` and a `Location` header.
    fn redirect(url: &str, status: u16, location: &str) -> Response {
        Response {
            status,
            headers: [("location".to_string(), location.to_string())].into(),
            body: serde_json::Value::Null,
            text: String::new(),
            bytes: bytes::Bytes::new(),
            elapsed_ms: 0.0,
            operation: None,
            request: crate::http::SentRequest {
                url: url.into(),
                ..Default::default()
            },
            trace: None,
        }
    }

    #[test]
    fn redirect_targets_are_absolute_http_urls() {
        let target = |url, status, location| redirect_target(&redirect(url, status, location));

        assert_eq!(
            target("http://a.test/x/y", 302, "/z").unwrap().as_deref(),
            Some("http://a.test/z")
        );
        assert_eq!(
            target("http://a.test/x", 307, "https://b.test/")
                .unwrap()
                .as_deref(),
            Some("https://b.test/")
        );
        assert_eq!(target("http://a.test/x", 200, "/z").unwrap(), None);
        assert!(target("https://a.test/x", 302, "http://a.test/x").is_err());
        assert!(target("https://a.test/x", 302, "file:///etc/passwd").is_err());
    }
}
