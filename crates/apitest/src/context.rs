//! Scope chain, fixture values, deferred teardown and the test-facing [`Ctx`].
//!
//! Every context points at one frame; frames link to their parent, forming a
//! chain from the innermost scope up to the run:
//!
//! ```mermaid
//! flowchart BT
//!     T[test frame] --> V[vu frame] --> S[suite frame] --> R[run frame]
//! ```
//!
//! Lookups (values, default headers, scope auth) walk this chain from the inside
//! out. Each frame owns its cleanups, which run LIFO when its scope ends.
//!
//! All per-frame state sits behind `std::sync::Mutex`es that are only held for
//! short, non-panicking critical sections. Methods documented with `# Panics`
//! panic only if such a mutex was poisoned anyway.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contract::{Contract, OpUsage};
use crate::runner::RunConfig;
use crate::suite::BoxFut;

/// Lifetime of a fixture value or a deferred cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// The whole run (all suites).
    Run,
    /// One suite. Set up once, shared by all tests and all virtual users.
    Suite,
    /// One virtual user. In functional runs there is exactly one VU.
    Vu,
    /// One test execution (one iteration under load).
    Test,
}

impl FromStr for Scope {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "run" => Scope::Run,
            "suite" => Scope::Suite,
            "vu" => Scope::Vu,
            "test" | "iteration" => Scope::Test,
            other => bail!("unknown scope '{other}' (expected suite, vu or test)"),
        })
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Scope::Run => "run",
            Scope::Suite => "suite",
            Scope::Vu => "vu",
            Scope::Test => "test",
        })
    }
}

/// A cleanup action, run when its scope ends.
pub type DeferFn = Box<dyn FnOnce(Ctx) -> BoxFut<()> + Send>;

/// A registered cleanup and the label it is reported under if it fails.
struct Deferred {
    /// Shown in cleanup error messages, e.g. `undo hub:deleteUser {id=7}`.
    label: String,
    /// The cleanup itself.
    f: DeferFn,
}

/// One link of the scope chain: what a single scope owns.
pub(crate) struct Frame {
    /// Which kind of scope this frame is.
    scope: Scope,
    /// Suite name, `vu-<n>`, test name, or `run` for the root.
    name: String,
    /// Virtual user index, inherited from the parent unless this is a VU frame.
    vu: Option<usize>,
    /// The test's harness id; only set on test frames.
    test_id: Option<String>,
    /// The enclosing frame; `None` only for the run frame.
    parent: Option<Arc<Frame>>,
    /// Fixture values and [`Ctx::set`] values stored in this scope.
    values: Mutex<HashMap<String, Value>>,
    /// Default headers of this scope, unique by name (case-insensitively).
    headers: Mutex<Vec<(String, String)>>,
    /// Cleanups in registration order; popped from the end (LIFO).
    teardown: Mutex<Vec<Deferred>>,
    /// Steps recorded by [`crate::dsl::step`]; only filled on test and run frames.
    steps: Mutex<Vec<crate::report::StepReport>>,
    /// The trace of this scope, created on first use.
    trace: Mutex<Option<crate::trace::TraceContext>>,
    /// Scope-wide credentials set with [`Ctx::auth`].
    auth: Mutex<Option<crate::auth::Auth>>,
    /// What requests used of their contracts, held back until the test or
    /// the suite they belong to succeeded (see [`Ctx::record_usage`]); only
    /// filled on test and suite frames.
    usage: Mutex<Vec<(Arc<Contract>, OpUsage)>>,
    /// Time paused in this scope, how a person ended it, and its last response.
    pause: crate::prompt::PauseState,
    /// Load-test metrics sink, inherited by child frames.
    #[cfg(feature = "load")]
    metrics: Option<Arc<crate::load::Metrics>>,
}

/// State shared by every context of one run.
pub(crate) struct Shared {
    /// HTTP client for all requests of the run (connection pooling).
    pub(crate) http: reqwest::Client,
    /// The run configuration.
    pub(crate) config: RunConfig,
    /// Contracts by name.
    pub(crate) contracts: HashMap<String, Arc<Contract>>,
    /// Counts contract calls to sample validation (`RunConfig::validate_every`).
    pub(crate) validate_counter: AtomicU64,
    /// The run's parent trace (from `TRACEPARENT` or config), resolved once.
    pub(crate) trace_parent: Option<(crate::trace::Traceparent, Option<String>)>,
    /// The JWKS of `signing_jwks:`, fetched when a signature first needs them,
    /// or why they could not be.
    pub(crate) jwks:
        tokio::sync::OnceCell<std::result::Result<Vec<crate::signature::jwks::KeySet>, String>>,
}

/// The handle tests, hooks and fixtures receive.
///
/// Cheap to clone. Each context points at one frame of the scope chain; values
/// and default headers are looked up from the innermost frame outwards.
#[derive(Clone)]
pub struct Ctx {
    /// Run-wide state, the same for every context of the run.
    pub(crate) shared: Arc<Shared>,
    /// The innermost frame this context sees.
    frame: Arc<Frame>,
}

impl Ctx {
    /// The run-scope context every other context descends from.
    pub(crate) fn root(shared: Arc<Shared>) -> Self {
        Ctx {
            shared,
            frame: Arc::new(Frame {
                scope: Scope::Run,
                name: "run".into(),
                vu: None,
                test_id: None,
                parent: None,
                values: Mutex::default(),
                headers: Mutex::default(),
                teardown: Mutex::default(),
                steps: Mutex::default(),
                trace: Mutex::default(),
                auth: Mutex::default(),
                usage: Mutex::default(),
                pause: crate::prompt::PauseState::default(),
                #[cfg(feature = "load")]
                metrics: None,
            }),
        }
    }

    /// Opens a child scope.
    pub(crate) fn child(&self, scope: Scope, name: impl Into<String>) -> Self {
        self.child_frame(scope, name.into(), None)
    }

    /// Opens the scope of the test with harness id `id`.
    pub(crate) fn child_test(&self, name: impl Into<String>, id: String) -> Self {
        let mut cx = self.child_frame(Scope::Test, name.into(), None);
        Arc::get_mut(&mut cx.frame).expect("fresh frame").test_id = Some(id);
        cx
    }

    /// Harness id of the test this context runs in, if any.
    pub(crate) fn test_id(&self) -> Option<String> {
        self.frames().find_map(|frame| frame.test_id.clone())
    }

    /// Opens a virtual-user scope.
    pub(crate) fn child_vu(&self, vu: usize) -> Self {
        self.child_frame(Scope::Vu, format!("vu-{vu}"), Some(vu))
    }

    /// Opens a scope whose HTTP traffic and iterations are recorded into `metrics`.
    #[cfg(feature = "load")]
    pub(crate) fn child_metrics(&self, name: &str, metrics: Arc<crate::load::Metrics>) -> Self {
        let mut cx = self.child_frame(Scope::Suite, name.to_string(), None);
        Arc::get_mut(&mut cx.frame).expect("fresh frame").metrics = Some(metrics);
        cx
    }

    /// A context on a new frame below this one; `vu` overrides the inherited VU index.
    fn child_frame(&self, scope: Scope, name: String, vu: Option<usize>) -> Self {
        Ctx {
            shared: self.shared.clone(),
            frame: Arc::new(Frame {
                scope,
                name,
                vu: vu.or(self.frame.vu),
                test_id: None,
                parent: Some(self.frame.clone()),
                values: Mutex::default(),
                headers: Mutex::default(),
                teardown: Mutex::default(),
                steps: Mutex::default(),
                trace: Mutex::default(),
                auth: Mutex::default(),
                usage: Mutex::default(),
                pause: crate::prompt::PauseState::default(),
                #[cfg(feature = "load")]
                metrics: self.frame.metrics.clone(),
            }),
        }
    }

    /// The scope this context belongs to.
    #[must_use]
    pub fn scope(&self) -> Scope {
        self.frame.scope
    }

    /// Name of the current frame (suite name, `vu-3`, test name, ...).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.frame.name
    }

    /// Path like `billing/vu-0/create invoice`.
    #[must_use]
    pub fn path(&self) -> String {
        let mut parts: Vec<&str> = self
            .frames()
            .filter(|frame| frame.scope != Scope::Run)
            .map(|frame| frame.name.as_str())
            .collect();
        parts.reverse();
        parts.join("/")
    }

    /// This context's frame followed by all its ancestors, ending at the run frame.
    fn frames(&self) -> impl Iterator<Item = &Arc<Frame>> {
        std::iter::successors(Some(&self.frame), |frame| frame.parent.as_ref())
    }

    /// Virtual user index, if running inside a VU (always `Some(0)` in functional runs).
    #[must_use]
    pub fn vu(&self) -> Option<usize> {
        self.frame.vu
    }

    /// The load-test metrics sink of this scope, if it runs under a load plan.
    #[cfg(feature = "load")]
    pub(crate) fn metrics(&self) -> Option<&Arc<crate::load::Metrics>> {
        self.frame.metrics.as_ref()
    }

    /// The run configuration.
    #[must_use]
    pub fn config(&self) -> &RunConfig {
        &self.shared.config
    }

    /// The trace requests from this scope are part of (see [`crate::trace`]).
    ///
    /// With the default [`crate::trace::TraceScope::Test`] this is the same for every
    /// request of one test, and different between tests. With `TraceScope::Request`
    /// every request starts its own trace; use `resp.trace` there.
    ///
    /// # Panics
    ///
    /// Panics if the frame's trace mutex is poisoned.
    #[must_use]
    pub fn trace(&self) -> crate::trace::TraceContext {
        use crate::trace::{TraceContext, TraceScope};
        let cfg = &self.shared.config.tracing;
        if cfg.scope == TraceScope::Request {
            return TraceContext::fresh(cfg, self.shared.trace_parent.as_ref());
        }

        let want = match cfg.scope {
            TraceScope::Run => Scope::Run,
            TraceScope::Suite => Scope::Suite,
            _ => Scope::Test,
        };

        // The nearest frame of the wanted scope; else the nearest suite; else the root.
        let chain: Vec<&Arc<Frame>> = self.frames().collect();
        let target = chain
            .iter()
            .find(|fr| fr.scope == want)
            .or_else(|| chain.iter().find(|fr| fr.scope == Scope::Suite))
            .or(chain.last())
            .expect("frame chain is never empty");
        target
            .trace
            .lock()
            .unwrap()
            .get_or_insert_with(|| TraceContext::fresh(cfg, self.shared.trace_parent.as_ref()))
            .clone()
    }

    /// Authenticates every request from this scope and its children that has no
    /// auth of its own (actors and explicit headers win).
    ///
    /// # Panics
    ///
    /// Panics if the frame's auth mutex is poisoned.
    pub fn auth(&self, auth: crate::auth::Auth) {
        *self.frame.auth.lock().unwrap() = Some(auth);
    }

    /// `Authorization: Bearer <token>` for this scope.
    pub fn bearer(&self, token: impl Into<String>) {
        self.auth(crate::auth::Auth::bearer(token));
    }

    /// HTTP Basic auth for this scope.
    pub fn basic(&self, username: impl Into<String>, password: impl Into<String>) {
        self.auth(crate::auth::Auth::basic(username, password));
    }

    /// The nearest scope auth, if any.
    ///
    /// # Panics
    ///
    /// Panics if a frame's auth mutex is poisoned.
    #[must_use]
    pub fn scope_auth(&self) -> Option<crate::auth::Auth> {
        self.frames()
            .find_map(|frame| frame.auth.lock().unwrap().clone())
    }

    /// Name of the nearest frame of `scope` (suite name, test name, ...).
    #[must_use]
    pub fn name_of(&self, scope: Scope) -> Option<String> {
        self.frames()
            .find(|frame| frame.scope == scope)
            .map(|frame| frame.name.clone())
    }

    /// Looks up a value (usually a fixture) in this scope or any parent scope.
    ///
    /// # Panics
    ///
    /// Panics if a frame's value mutex is poisoned.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Value> {
        self.frames()
            .find_map(|frame| frame.values.lock().unwrap().get(key).cloned())
    }

    /// Typed variant of [`Ctx::get`]; errors if the value is missing.
    ///
    /// # Errors
    ///
    /// Fails when no visible scope holds `key`, or when its value does not
    /// deserialize into `T`.
    pub fn get_as<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        let v = self
            .get(key)
            .ok_or_else(|| anyhow!("no value '{key}' visible from {}", self.path()))?;
        serde_json::from_value(v).map_err(|e| anyhow!("value '{key}' has unexpected shape: {e}"))
    }

    /// Stores a value in the *current* scope.
    ///
    /// # Errors
    ///
    /// Fails when `value` cannot be serialized to JSON.
    ///
    /// # Panics
    ///
    /// Panics if the frame's value mutex is poisoned.
    pub fn set(&self, key: impl Into<String>, value: impl Serialize) -> Result<()> {
        let v = serde_json::to_value(value)?;
        self.frame.values.lock().unwrap().insert(key.into(), v);
        Ok(())
    }

    /// Reads a variable: `--var`, then the process environment, then `.env`
    /// files, then `vars:` (see [`RunConfig::lookup`]).
    ///
    /// # Errors
    ///
    /// Fails when the variable is set in none of them, or the environment holds
    /// it with a value that is not valid UTF-8.
    pub fn env(&self, key: &str) -> Result<String> {
        self.shared.config.try_lookup(key)?.ok_or_else(|| {
            anyhow!(
                "variable '{key}' is not set (pass --var {key}=..., export it, or add it to .env.local, .env or `vars:`)"
            )
        })
    }

    /// The run's signing keys ([`RunConfig::signing_keys`]) with `${NAME}` in
    /// each key resolved like [`Ctx::env`]. `hmac-sha256` secrets are
    /// registered with the run's redactor; public keys are not secret.
    ///
    /// # Errors
    ///
    /// Fails when no keys are configured, or when a key refers to a variable
    /// that is not set; the message names the `keyid`, never the key.
    ///
    /// [`RunConfig::signing_keys`]: crate::RunConfig::signing_keys
    pub fn signing_keys(&self) -> Result<crate::signature::SigningKeys> {
        let configured = &self.shared.config.signing_keys;
        if configured.is_empty() {
            bail!("no signing keys configured (signing_keys: in apitest.nova)");
        }

        configured
            .iter()
            .map(|(keyid, key)| {
                let resolved = crate::auth::interpolate(&key.key, self)
                    .with_context(|| format!("signing_keys.{keyid}.key"))?;
                if key.alg == crate::signature::KeyAlgorithm::HmacSha256 {
                    self.shared.config.redactor.secret(&resolved);
                }
                let key = crate::signature::SigningKey {
                    alg: key.alg,
                    key: resolved,
                };
                Ok((keyid.clone(), key))
            })
            .collect()
    }

    /// The keys signatures are verified with in this run: the resolved
    /// `signing_keys:`, then the JWKS of `signing_jwks:`, fetched once per run
    /// when first needed (a failed fetch is not repeated).
    ///
    /// # Errors
    ///
    /// Fails when neither source is configured, when a variable is not set,
    /// and when a JWKS cannot be fetched or read; the message names its URL
    /// without the query.
    pub(crate) async fn run_signing_keys(&self) -> Result<crate::signature::jwks::RunKeys> {
        let config = &self.shared.config;
        if config.signing_keys.is_empty() && config.signing_jwks.is_empty() {
            bail!("no signing keys configured (signing_keys: or signing_jwks: in apitest.nova)");
        }

        let inline = if config.signing_keys.is_empty() {
            crate::signature::SigningKeys::new()
        } else {
            self.signing_keys()?
        };
        let sets = self
            .shared
            .jwks
            .get_or_init(|| async { self.fetch_jwks().await.map_err(|e| format!("{e:#}")) })
            .await
            .clone()
            .map_err(|e| anyhow!(e))?;
        Ok(crate::signature::jwks::RunKeys { inline, sets })
    }

    /// Fetches and parses every JWKS of `signing_jwks:`, registering `oct`
    /// secrets with the run's redactor.
    async fn fetch_jwks(&self) -> Result<Vec<crate::signature::jwks::KeySet>> {
        let mut sets = vec![];
        for (i, template) in self.shared.config.signing_jwks.iter().enumerate() {
            let url = crate::auth::interpolate(template, self)
                .with_context(|| format!("signing_jwks[{i}]"))?;
            let shown = crate::http::without_query(&url);
            let response = self
                .shared
                .http
                .get(&url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|e| anyhow!("fetching the JWKS at {shown}: {}", e.without_url()))?;
            let body = response
                .bytes()
                .await
                .map_err(|e| anyhow!("fetching the JWKS at {shown}: {}", e.without_url()))?;
            let set = crate::signature::jwks::parse(&shown, &body)?;
            for key in set.keys.values().flatten() {
                if key.alg == crate::signature::KeyAlgorithm::HmacSha256 {
                    self.shared.config.redactor.secret(&key.key);
                }
            }
            sets.push(set);
        }

        Ok(sets)
    }

    /// Like [`Ctx::env`] but optional. A non-UTF-8 environment value reads as
    /// `None` here.
    #[must_use]
    pub fn env_opt(&self, key: &str) -> Option<String> {
        self.shared.config.lookup(key)
    }

    /// Adds a header to every request made from this scope and its children,
    /// as long as it goes to the origin of a configured service or the base
    /// URL. A request to any other host (an absolute URL, a link from a mail)
    /// is sent without it, since such a header often holds a key or tenant id.
    ///
    /// # Panics
    ///
    /// Panics if the frame's header mutex is poisoned.
    pub fn default_header(&self, name: impl Into<String>, value: impl Into<String>) {
        let (name, value) = (name.into(), value.into());
        let mut h = self.frame.headers.lock().unwrap();
        h.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
        h.push((name, value));
    }

    /// All default headers visible from this scope (inner scopes win).
    pub(crate) fn default_headers(&self) -> Vec<(String, String)> {
        let chain: Vec<&Arc<Frame>> = self.frames().collect();
        let mut out: Vec<(String, String)> = vec![];
        for frame in chain.iter().rev() {
            for (n, v) in frame.headers.lock().unwrap().iter() {
                out.retain(|(o, _)| !o.eq_ignore_ascii_case(n));
                out.push((n.clone(), v.clone()));
            }
        }
        out
    }

    /// Registers a cleanup action for the current scope.
    ///
    /// Cleanups run in reverse registration order when the scope ends,
    /// whether it ended successfully or not.
    pub fn defer<F, Fut>(&self, label: impl Into<String>, f: F)
    where
        F: FnOnce(Ctx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.defer_boxed(label, Box::new(move |cx| Box::pin(f(cx))));
    }

    /// Type-erased [`Ctx::defer`], used by the scripting frontends.
    ///
    /// # Panics
    ///
    /// Panics if the frame's teardown mutex is poisoned.
    pub fn defer_boxed(&self, label: impl Into<String>, f: DeferFn) {
        self.frame.teardown.lock().unwrap().push(Deferred {
            label: label.into(),
            f,
        });
    }

    /// Looks up a contract registered on the suite.
    ///
    /// # Errors
    ///
    /// Fails when no contract of that name is registered.
    pub fn contract(&self, name: &str) -> Result<Arc<Contract>> {
        self.shared
            .contracts
            .get(name)
            .cloned()
            .ok_or_else(|| anyhow!("no contract named '{name}' is registered on this suite"))
    }

    /// Prints a log line tagged with the current scope path, with secrets and
    /// redaction patterns masked. With an event sink set
    /// ([`RunConfig::events`]) it becomes a `Log` event instead.
    pub fn log(&self, msg: impl fmt::Display) {
        if self.shared.config.quiet {
            return;
        }

        if self.shared.config.events.is_some() {
            self.log_event(msg.to_string());
        } else {
            let line = format!("  [{}] {msg}", self.path());
            eprintln!("{}", self.shared.config.redactor.redact(&line));
        }
    }

    /// Sends `line` as a `Log` event of this scope.
    pub(crate) fn log_event(&self, line: String) {
        self.shared.config.emit(|| crate::events::Event::Log {
            scope: self.path(),
            line,
        });
    }

    /// Runs all cleanups of this scope (LIFO). Returns one message per failed cleanup.
    pub(crate) async fn unwind(&self) -> Vec<String> {
        let timeout = self.shared.config.hook_timeout;
        let mut errors = vec![];
        loop {
            // Pop one at a time: cleanups may themselves register cleanups.
            let next = self.frame.teardown.lock().unwrap().pop();
            let Some(d) = next else { break };
            let cx = self.clone();
            let started = std::time::Instant::now();
            let result = guarded(&cx, (d.f)(cx.clone()), timeout).await;
            self.shared
                .config
                .emit(|| crate::events::Event::CleanupFinished {
                    scope: self.path(),
                    label: d.label.clone(),
                    ms: started.elapsed().as_secs_f64() * 1000.0,
                    at_ms: self.shared.config.since_run(started),
                    error: result.as_ref().err().map(|e| format!("{e:#}")),
                });
            if let Err(e) = result {
                errors.push(format!("cleanup '{}' in {}: {e:#}", d.label, self.path()));
            }
        }

        errors
    }
}

tokio::task_local! {
    /// The context of the fixture, hook, test or cleanup running on this task.
    static CURRENT: Ctx;
}

/// The context of the fixture, hook, test or cleanup currently running on this task.
///
/// This is what lets [`crate::dsl::Actor`]s, [`crate::dsl::step`], [`crate::dsl::undo`]
/// etc. work without passing `cx` around. Tasks you `tokio::spawn` yourself do not
/// inherit it; pass `cx` explicitly there.
///
/// # Errors
///
/// Fails when called outside a fixture, hook, test or cleanup (or on a task
/// spawned from one).
pub fn current() -> Result<Ctx> {
    CURRENT.try_with(Ctx::clone).map_err(|_| {
        anyhow!("no apitest context on this task (are you inside a fixture, hook, test or cleanup? tasks you spawn yourself need an explicit `cx`)")
    })
}

impl Ctx {
    /// Runs `fut` with this context installed as [`current()`].
    pub fn enter<F: Future>(&self, fut: F) -> tokio::task::futures::TaskLocalFuture<Ctx, F> {
        CURRENT.scope(self.clone(), fut)
    }

    /// Records a finished step on the innermost test scope.
    ///
    /// Outside a test (fixtures, suite hooks) the step lands on the run frame.
    pub(crate) fn record_step(&self, step: crate::report::StepReport) {
        if let Some(frame) = self
            .frames()
            .find(|frame| frame.scope == Scope::Test || frame.parent.is_none())
        {
            frame.steps.lock().unwrap().push(step);
        }
    }

    /// Records what a request used of contract `c`. It is held back until
    /// [`Ctx::commit_usage`]: what a failed test or a failed suite fixture
    /// called shows what went wrong, not what the suite depends on, and must
    /// not reach the lockfile.
    ///
    /// A request inside a test waits on the test's frame. Any other request
    /// of a suite (fixtures, hooks, and cleanups on the suite or VU scope)
    /// waits on the suite's frame. Outside a suite it counts at once.
    pub(crate) fn record_usage(&self, c: &Arc<Contract>, used: OpUsage) {
        let mut frame = Some(&self.frame);
        while let Some(f) = frame {
            if matches!(f.scope, Scope::Test | Scope::Suite) {
                f.usage.lock().unwrap().push((c.clone(), used));
                return;
            }

            frame = f.parent.as_ref();
        }

        c.record(used);
    }

    /// Hands the usage held back on this context's own frame to its
    /// contracts. Called for a test that passed, and for a suite whose setup
    /// and teardown succeeded.
    pub(crate) fn commit_usage(&self) {
        for (c, used) in std::mem::take(&mut *self.frame.usage.lock().unwrap()) {
            c.record(used);
        }
    }

    /// The pause bookkeeping of this context's own frame.
    pub(crate) fn pause_state(&self) -> &crate::prompt::PauseState {
        &self.frame.pause
    }

    /// The pause bookkeeping of this context's frame and all its ancestors.
    pub(crate) fn pause_states(&self) -> impl Iterator<Item = &crate::prompt::PauseState> {
        self.frames().map(|frame| &frame.pause)
    }

    /// Removes and returns the steps recorded on this context's own frame.
    pub(crate) fn take_steps(&self) -> Vec<crate::report::StepReport> {
        std::mem::take(&mut *self.frame.steps.lock().unwrap())
    }
}

/// Runs a future on its own task with a timeout, turning panics into errors.
/// `cx` becomes the task's [`current()`] context.
pub(crate) async fn guarded<F>(cx: &Ctx, fut: F, timeout: Duration) -> Result<()>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    guarded_value(cx, fut, timeout).await
}

/// How long [`guarded_value`] waits for an aborted task to stop. A task
/// stops at its next `.await`; one that blocks its thread longer is left
/// behind.
const ABORT_GRACE: Duration = Duration::from_secs(1);

/// [`guarded`] for futures that produce a value (fixture setups).
///
/// On timeout the task is aborted, so it stops at its next `.await`; the
/// call waits up to [`ABORT_GRACE`] for that, so the cleanups after it do
/// not run beside it. Time the scope spends paused for a person
/// ([`crate::prompt`]) moves the timeout back.
pub(crate) async fn guarded_value<T, F>(cx: &Ctx, fut: F, timeout: Duration) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    let mut handle = tokio::spawn(cx.enter(fut));
    match crate::prompt::within(cx, timeout, &mut handle)
        .await
        .ok_or(())
    {
        Err(()) => {
            handle.abort();
            // The result is the abort or a late outcome; the timeout stands either way.
            let _ = tokio::time::timeout(ABORT_GRACE, handle).await;
            Err(anyhow!("timed out after {timeout:?}"))
        }
        Ok(Err(join)) if join.is_panic() => Err(anyhow!(
            "panicked: {}",
            panic_message(&*join.into_panic()).unwrap_or_else(|| "<non-string panic>".into())
        )),
        Ok(Err(join)) => Err(anyhow!("task failed: {join}")),
        Ok(Ok(r)) => r,
    }
}

/// The message of a panic payload, if it is a `&str` or `String`.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> Option<String> {
    payload
        .downcast_ref::<&str>()
        .map(std::string::ToString::to_string)
        .or_else(|| payload.downcast_ref::<String>().cloned())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::runner::{RunConfig, make_shared};
    use crate::suite::Suite;

    /// A body that blocks its thread past the timeout has stopped when
    /// [`guarded`] returns, so the cleanups after it do not run beside it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_timed_out_body_has_stopped_when_guarded_returns() {
        let shared = make_shared(&Suite::new("s"), &RunConfig::default().quiet(true)).unwrap();
        let cx = Ctx::root(shared);
        let in_body = Arc::new(AtomicBool::new(false));
        let flag = in_body.clone();
        let body = async move {
            flag.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            flag.store(false, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        };

        let err = guarded(&cx, body, Duration::from_millis(50))
            .await
            .unwrap_err();

        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(!in_body.load(Ordering::SeqCst), "the body still runs");
    }
}
