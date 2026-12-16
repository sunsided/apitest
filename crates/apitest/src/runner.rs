//! Functional runner: drift check, scoped setup/teardown, serial/parallel scheduling.
//!
//! ```mermaid
//! flowchart TD
//!     shared[make_shared] --> drift[check_drift]
//!     drift -->|breaking + check_drift| skip[skip all tests]
//!     drift --> suite[suite fixtures + before_all]
//!     suite --> vu[vu fixtures]
//!     vu --> sched[schedule: serial barriers, parallel tasks]
//!     sched --> td[vu unwind, after_all, suite unwind]
//!     suite -->|failed| td
//!     td --> lock[update lockfile, once per passed run]
//! ```

mod cancel;
mod drift;
mod lock;
mod run_fixtures;
mod selection;
mod vars;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinSet;

use crate::context::{Ctx, Scope, Shared, guarded, guarded_value};
use crate::events::{Event, ScopeEvent, observe_run, scoped};
pub use drift::check_drift;
pub(crate) use drift::drift_failure;
pub use lock::update_lockfile;
use lock::update_lockfile_into;

use crate::contract::{Contract, DriftReport, DriftTarget};
use crate::interactive::InteractivePolicy;
use crate::report::{Outcome, StepReport, SuiteReport, TestReport};
use crate::suite::{Concurrency, HookKind, Suite, TestCase};

pub(crate) use cancel::CANCELLED;
pub use cancel::Cancel;
use cancel::Cancelled;
pub use run_fixtures::RunFixtures;
pub use selection::Selection;
pub use vars::{Requires, UNTRUSTED_COMMAND, VarSource};

/// Run-wide settings.
#[derive(Debug, Clone)]
pub struct RunConfig {
    /// Prefix for relative request paths, e.g. `http://127.0.0.1:8080`.
    pub base_url: String,
    /// Named services (`hub`, `app`, `mail`, ...) → base URL. Contracts and actors
    /// bound to a service send their requests there.
    pub services: BTreeMap<String, String>,
    /// Variables visible through `cx.env(..)` and `${NAME}` (`--var`). They win
    /// over every other source; see [`RunConfig::lookup`] for the order.
    pub vars: BTreeMap<String, String>,
    /// Variables read from `.env` files ([`RunConfig::env_file`]). The process
    /// environment wins over them.
    pub env_file_vars: BTreeMap<String, String>,
    /// The `.env` files that set each name of [`RunConfig::env_file_vars`],
    /// in the order they were read; the last one gives the value.
    pub env_file_origins: BTreeMap<String, Vec<PathBuf>>,
    /// Defaults (`vars:` in `apitest.nova`), used when no other source has the name.
    pub var_defaults: BTreeMap<String, String>,
    /// Values of `vars:` commands (see
    /// [`ProjectConfig::var_commands`](crate::config::ProjectConfig::var_commands)),
    /// at the level of [`RunConfig::var_defaults`]. Secrets: kept out of the
    /// run's fingerprint and the history.
    pub command_vars: BTreeMap<String, String>,
    /// `vars:` commands that were not run, with why: not trusted (yet,
    /// [`UNTRUSTED_COMMAND`]), or not
    /// runnable. The variable counts as missing, with that reason.
    pub skipped_commands: BTreeMap<String, String>,
    /// Variables the project needs (`requires:` in `apitest.nova`), checked
    /// with the others before a run ([`RunConfig::check_variables`]).
    pub requires: Requires,
    /// Variables each suite needs, by suite name (`requires:` of a `suites:`
    /// entry), on top of those its file declares. A suite whose variables are
    /// missing is skipped, not failed ([`RunConfig::suite_unmet`]).
    pub suite_requires: BTreeMap<String, Requires>,
    /// Masks secrets and patterns in logs, errors and reports. Clones share it.
    pub redactor: crate::redact::Redactor,
    /// Timeout for a test body, unless the test sets its own (default: 30 s).
    pub test_timeout: Duration,
    /// Timeout for each fixture setup, hook and cleanup.
    pub hook_timeout: Duration,
    /// Validate every n-th contract call (1 = all). Load runs raise this to keep the client cheap.
    pub validate_every: u64,
    /// Path of `apitest.lock.nova`. `None` disables lockfile use entirely.
    pub lockfile: Option<PathBuf>,
    /// Merge this run's contract usage into the lockfile afterwards, if the
    /// run passed (see [`update_lockfile`]).
    pub update_lock: bool,
    /// Fail the suite before running tests if a compared spec broke the used surface.
    pub check_drift: bool,
    /// Named comparison specs (`dev`, `qa`, `prod`, `branch`, ...), each with a file
    /// or URL per contract, to diff the pins against instead of or besides the live
    /// spec. The names `live` and `all` are reserved.
    pub drift_targets: BTreeMap<String, DriftTarget>,
    /// Which targets the drift check compares against, in order: `live` (each
    /// contract's own live spec), names from [`RunConfig::drift_targets`], or `all`
    /// (live plus every named target). Empty means `["live"]`.
    pub drift_against: Vec<String>,
    /// Only run tests whose name contains one of these substrings (empty = all).
    /// Kept for `--only`; setting it together with [`RunConfig::select`] fails
    /// the run (see [`RunConfig::selection`]).
    pub only: Vec<String>,
    /// Which tests the run runs; [`Selection::Exact`] picks tests by harness id.
    pub select: Selection,
    /// Upper bound for concurrently running `parallel` tests.
    pub max_parallel: usize,
    /// Suppress `cx.log` output.
    pub quiet: bool,
    /// Default `User-Agent` of every request. Overridable per suite
    /// ([`Suite::user_agent`]), scope (`cx.default_header`), actor and request.
    pub user_agent: String,
    /// Trace-context propagation (W3C `traceparent` by default).
    pub tracing: crate::trace::TracingConfig,
    /// How each service logs in (`Actor::login`, `Auth::Login`). Unlisted services use
    /// the default flow: operation `login`, `{username, password}`, token at `/token`.
    pub auth: BTreeMap<String, crate::auth::LoginFlow>,
    /// Named actors (`actor("hub_admin")`, `{ as: "hub_admin" }` in scripts).
    pub actors: BTreeMap<String, crate::auth::ActorConfig>,
    /// Directory for caching drift-check results across processes of one run
    /// (set automatically by the harness under nextest, where every test is a process).
    pub drift_cache: Option<PathBuf>,
    /// Keys response signatures are verified with, by `keyid`
    /// (`signing_keys:` in `apitest.nova`). `${NAME}` in a key is resolved,
    /// and an HMAC secret registered with [`RunConfig::redactor`], when the
    /// keys are used ([`crate::Ctx::signing_keys`]).
    pub signing_keys: crate::signature::SigningKeys,
    /// URLs of JSON Web Key Sets (`signing_jwks:` in `apitest.nova`) whose keys
    /// verify signatures by `kid` after [`RunConfig::signing_keys`]; fetched
    /// once per run when first needed. `${NAME}` is resolved.
    pub signing_jwks: Vec<String>,
    /// What the run does with tests that need a person. Defaults to `Skip`, so
    /// a run never blocks; the CLI, the harness and Python resolve it with
    /// [`InteractivePolicy::from_process`](crate::interactive::InteractivePolicy::from_process).
    pub interactive: crate::interactive::InteractivePolicy,
    /// Receives run events as they happen (see [`crate::events`]). `None`
    /// (the default) costs nothing.
    pub events: Option<crate::events::EventSink>,
    /// Asks a person at `cx.pause`, `cx.confirm`, `cx.ask` and
    /// `cx.ask_secret` (default: the plain
    /// terminal, [`crate::prompt::TerminalPrompter`]). A UI plugs in its own.
    pub prompter: Arc<dyn crate::prompt::Prompter>,
    /// Cancels the run when [`Cancel::cancel`] is called on it or a clone.
    pub cancel: Cancel,
    /// How long running tests (their fixtures, `before_each` hooks, setup and
    /// body) may go on after the run was cancelled before they are dropped
    /// (default: 5 s). Cleanups are not dropped; `hook_timeout` bounds them.
    pub cancel_grace: Duration,
}

impl Default for RunConfig {
    fn default() -> Self {
        RunConfig {
            base_url: "http://127.0.0.1:8080".into(),
            services: BTreeMap::new(),
            vars: BTreeMap::new(),
            env_file_vars: BTreeMap::new(),
            env_file_origins: BTreeMap::new(),
            var_defaults: BTreeMap::new(),
            command_vars: BTreeMap::new(),
            skipped_commands: BTreeMap::new(),
            requires: Requires::default(),
            suite_requires: BTreeMap::new(),
            redactor: crate::redact::Redactor::default(),
            test_timeout: Duration::from_secs(30),
            hook_timeout: Duration::from_secs(30),
            validate_every: 1,
            lockfile: None,
            update_lock: false,
            check_drift: true,
            drift_targets: BTreeMap::new(),
            drift_against: vec![],
            only: vec![],
            select: Selection::All,
            max_parallel: std::thread::available_parallelism().map_or(4, std::num::NonZero::get),
            quiet: false,
            drift_cache: None,
            user_agent: default_user_agent(),
            tracing: crate::trace::TracingConfig::default(),
            auth: BTreeMap::new(),
            actors: BTreeMap::new(),
            signing_keys: BTreeMap::new(),
            signing_jwks: vec![],
            interactive: crate::interactive::InteractivePolicy::Skip,
            events: None,
            prompter: Arc::new(crate::prompt::TerminalPrompter),
            cancel: Cancel::default(),
            cancel_grace: Duration::from_secs(5),
        }
    }
}

/// `apitest/<version>`.
#[must_use]
pub fn default_user_agent() -> String {
    concat!("apitest/", env!("CARGO_PKG_VERSION")).to_string()
}

impl RunConfig {
    /// Asks a person through `prompter` instead of the terminal.
    #[must_use]
    pub fn prompter(mut self, prompter: impl crate::prompt::Prompter + 'static) -> Self {
        self.prompter = Arc::new(prompter);
        self
    }

    /// Overrides the default `User-Agent` for the whole run.
    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    /// How `service` turns username + password into a token.
    #[must_use]
    pub fn login_flow(mut self, service: impl Into<String>, flow: crate::auth::LoginFlow) -> Self {
        self.auth.insert(service.into(), flow);
        self
    }

    /// A named actor, e.g. `.actor("hub_admin", "hub", Auth::login("hub", "${HUB_ADMIN_EMAIL}", "${HUB_ADMIN_PASSWORD}"))`.
    #[must_use]
    pub fn actor(
        mut self,
        name: impl Into<String>,
        service: &str,
        auth: crate::auth::Auth,
    ) -> Self {
        self.actors.insert(
            name.into(),
            crate::auth::ActorConfig {
                service: Some(service.into()),
                auth,
                ..Default::default()
            },
        );
        self
    }

    /// Replaces the tracing configuration (e.g. `TracingConfig::disabled()`).
    #[must_use]
    pub fn tracing(mut self, t: crate::trace::TracingConfig) -> Self {
        self.tracing = t;
        self
    }

    /// Defaults for everything except the base URL of relative request paths.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        RunConfig {
            base_url: base_url.into(),
            ..Default::default()
        }
    }

    /// Adds JSON Web Key Set URLs to [`RunConfig::signing_jwks`].
    #[must_use]
    pub fn signing_jwks(mut self, urls: impl IntoIterator<Item = String>) -> Self {
        self.signing_jwks.extend(urls);
        self
    }

    /// Registers a named service, e.g. `.service("hub", hub_server.base_url())`.
    #[must_use]
    pub fn service(mut self, name: impl Into<String>, base_url: impl Into<String>) -> Self {
        self.services.insert(name.into(), base_url.into());
        self
    }

    /// Whether `url` is on the origin (scheme, host and port) of the base URL
    /// or of a configured service. Only such requests carry the default
    /// headers of a scope; a URL that does not parse is on no origin.
    #[must_use]
    pub fn is_service_origin(&self, url: &str) -> bool {
        let origin = |u: &str| reqwest::Url::parse(u).ok().map(|u| u.origin());
        let Some(target) = origin(url) else {
            return false;
        };

        std::iter::once(&self.base_url)
            .chain(self.services.values())
            .any(|own| origin(own).as_ref() == Some(&target))
    }

    /// Base URL for a service name. `None`, and any name while no services are
    /// configured at all (single-service setups), use `base_url`.
    ///
    /// # Errors
    ///
    /// Fails if services are configured but `service` names none of them.
    pub fn service_url(&self, service: Option<&str>) -> Result<&str> {
        match service {
            None => Ok(&self.base_url),
            Some(_) if self.services.is_empty() => Ok(&self.base_url),
            Some(name) => self.services.get(name).map(String::as_str).ok_or_else(|| {
                let known: Vec<&str> = self.services.keys().map(String::as_str).collect();
                anyhow!(
                    "unknown service '{name}' (configured: {})",
                    if known.is_empty() {
                        "none".into()
                    } else {
                        known.join(", ")
                    }
                )
            }),
        }
    }

    /// Base URL used for a contract: its explicit service, else a service named like
    /// the contract, else `base_url`.
    ///
    /// # Errors
    ///
    /// Fails if the contract names a service that is not configured (see
    /// [`RunConfig::service_url`]).
    pub fn contract_url(&self, c: &Contract) -> Result<&str> {
        match &c.service {
            Some(s) => self.service_url(Some(s)),
            None => Ok(self
                .services
                .get(&c.name)
                .map_or(self.base_url.as_str(), String::as_str)),
        }
    }

    /// An explicit variable, like `--var k=v`; it wins over every other source
    /// (see [`RunConfig::lookup`]).
    #[must_use]
    pub fn var(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.vars.insert(k.into(), v.into());
        self
    }

    /// Uses the lockfile at `path` for drift checks (and updates, see [`RunConfig::update_lock`]).
    #[must_use]
    pub fn lockfile(mut self, path: impl Into<PathBuf>) -> Self {
        self.lockfile = Some(path.into());
        self
    }

    /// Whether to merge this run's contract usage into the lockfile
    /// afterwards, if the run passed (see [`update_lockfile`]).
    #[must_use]
    pub fn update_lock(mut self, yes: bool) -> Self {
        self.update_lock = yes;
        self
    }

    /// Whether to suppress `cx.log` output.
    #[must_use]
    pub fn quiet(mut self, yes: bool) -> Self {
        self.quiet = yes;
        self
    }

    /// Sends the run's events to `sink`.
    #[must_use]
    pub fn events(mut self, sink: crate::events::EventSink) -> Self {
        self.events = Some(sink);
        self
    }

    /// Sends the event `event` builds, if a sink is set; otherwise nothing
    /// is built.
    pub(crate) fn emit(&self, event: impl FnOnce() -> Event) {
        if let Some(sink) = &self.events {
            sink.emit(event(), &self.redactor);
        }
    }

    /// Milliseconds from the run's start to `at`, the `at_ms` of an event
    /// with a duration; `None` without a sink.
    pub(crate) fn since_run(&self, at: Instant) -> Option<f64> {
        self.events.as_ref().map(|s| s.offset_ms(at))
    }
}

/// Builds the state shared by every context of one run: HTTP client, effective
/// config (with the suite's tracing override applied), resolved trace parent and
/// the suite's contracts by name.
///
/// # Errors
///
/// Redirects are followed only within the origin (scheme, host and port) of
/// the request, at most 10 times. A redirect to another origin is returned as
/// the response instead: following it would send an actor's API-key or
/// configured headers, which the HTTP client only strips for `Authorization`
/// and cookies, to that host. That includes an `http` to `https` upgrade of
/// the same host; configure the `https` URL instead. [`crate::dsl::visit`]
/// follows links across origins.
///
/// # Errors
///
/// Fails if the HTTP client cannot be built, a variable the configured actors
/// use does not resolve (see [`RunConfig::check_variables`]) or the trace
/// parent is malformed.
///
/// # Cryptography note
///
/// TLS comes from rustls with the aws-lc-rs provider, built with
/// `prefer-post-quantum`: the client offers the hybrid X25519MLKEM768 key
/// exchange first (ML-KEM-768, FIPS 203, combined with X25519) and falls back
/// to X25519 and the NIST curves for servers without it.
///
/// - The hybrid stays at least as strong as X25519 alone, so it costs nothing
///   against a server that is attacked classically; the price is a larger
///   `ClientHello` (about 1.2 KB more).
/// - Post-quantum: Shor's algorithm breaks X25519 and ECDHE, so recorded
///   traffic of a plain X25519 session could be decrypted later. ML-KEM-768
///   is a NIST post-quantum KEM (security category 3) and protects the session
///   keys of servers that accept the hybrid. Server certificates are still
///   classical signatures; that only matters for live impersonation, not for
///   recorded traffic.
pub(crate) fn make_shared(suite: &Suite, cfg: &RunConfig) -> Result<Arc<Shared>> {
    // The User-Agent is set per request (it is overridable at several levels).
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(same_origin_redirect))
        .build()
        .context("building HTTP client")?;

    cfg.redactor.activate();
    cfg.check_variables()?;
    let mut config = cfg.clone();
    if let Some(t) = &suite.tracing {
        config.tracing = t.clone();
    }

    let trace_parent = config.tracing.resolved_parent()?;
    let contracts = suite
        .contracts
        .iter()
        .map(|c| (c.name.clone(), c.clone()))
        .collect();

    Ok(Arc::new(Shared {
        http,
        config,
        trace_parent,
        contracts,
        validate_counter: AtomicU64::default(),
        jwks: tokio::sync::OnceCell::new(),
    }))
}

impl Ctx {
    /// A run-scope context outside any suite: no contracts, no fixtures, nothing
    /// deferred.
    ///
    /// For one-off requests such as the CLI's `apitest call`. Requests sent
    /// through it still get the run's User-Agent, tracing, services, vars and
    /// named actors from `cfg`.
    ///
    /// Like in a suite, redirects are followed only within the origin (scheme,
    /// host and port) of the request, at most 10 times; a redirect to another
    /// origin is returned as the response.
    ///
    /// # Errors
    ///
    /// Fails if the HTTP client cannot be built or the configured trace parent is
    /// malformed.
    pub fn standalone(cfg: &RunConfig) -> Result<Ctx> {
        Ok(Ctx::root(make_shared(&Suite::new("standalone"), cfg)?))
    }
}

/// Redirect policy of every run's HTTP client; the decision is [`redirect_decision`].
fn same_origin_redirect(attempt: reqwest::redirect::Attempt<'_>) -> reqwest::redirect::Action {
    match redirect_decision(attempt.previous(), attempt.url()) {
        Ok(true) => attempt.follow(),
        Ok(false) => attempt.stop(),
        Err(e) => attempt.error(e),
    }
}

/// Whether to follow a redirect to `next`: `Ok(true)` while it stays on the
/// origin (scheme, host and port) of the first request and at most 10 were
/// followed, `Ok(false)` to return the 3xx instead.
///
/// `previous` is every URL requested so far, the first request's URL first
/// (reqwest pushes the current URL before asking the policy). An `http` to
/// `https` upgrade on the same host is a different origin, so it is not
/// followed: reqwest drops `Authorization` on a scheme change but keeps an
/// API-key header, so a followed upgrade would authenticate some actors and
/// not others.
///
/// # Errors
///
/// Fails after 10 redirects, and when `previous` is empty, so a change in
/// reqwest can't silently disable redirects or the origin check.
fn redirect_decision(previous: &[reqwest::Url], next: &reqwest::Url) -> Result<bool, &'static str> {
    let Some(first) = previous.first() else {
        return Err("redirect without the URL of the original request");
    };

    if first.origin() != next.origin() {
        return Ok(false);
    }

    if previous.len() > 10 {
        return Err("too many redirects");
    }

    Ok(true)
}

/// Runs fixtures of `scope` in declaration order, registering their teardowns.
///
/// # Errors
///
/// Fails at the first fixture whose setup fails or times out, or whose value cannot
/// be stored in the scope. Teardowns of the fixtures set up before stay registered.
pub(crate) async fn setup_fixtures(suite: &Suite, cx: &Ctx, scope: Scope) -> Result<()> {
    let timeout = cx.config().hook_timeout;
    for f in suite.fixtures_for(scope) {
        let kind = || ScopeEvent::Fixture {
            name: f.name.clone(),
            scope,
        };
        let mut setup = (f.setup)(cx.clone());
        if scope == Scope::Test {
            setup = Box::pin(cancellable(cx.config(), setup));
        }

        let value = scoped(cx, kind, guarded_value(cx, setup, timeout))
            .await
            .with_context(|| format!("fixture '{}' ({scope}) setup", f.name))?;
        cx.set(f.name.clone(), value)?;
        if let Some(td) = f.teardown.clone() {
            cx.defer_boxed(
                format!("fixture '{}' teardown", f.name),
                Box::new(move |cx| td(cx)),
            );
        }
    }

    Ok(())
}

/// Runs the suite's hooks of `kind` and returns their errors as `Kind: message`.
///
/// Setup hooks (`BeforeAll`, `BeforeEach`) stop at the first failure; teardown
/// hooks all run.
pub(crate) async fn run_hooks(suite: &Suite, cx: &Ctx, kind: HookKind) -> Vec<String> {
    let mut errors = vec![];
    for h in suite.hooks(kind) {
        let work = guarded(cx, h(cx.clone()), cx.config().hook_timeout);
        if let Err(e) = scoped(cx, || ScopeEvent::Hook { hook: kind }, work).await {
            errors.push(format!("{kind:?}: {e:#}"));
            if matches!(kind, HookKind::BeforeAll | HookKind::BeforeEach) {
                break; // a failed setup hook stops the remaining setup hooks
            }
        }
    }

    errors
}

/// Executes one test inside a fresh test scope. Returns the body result
/// (replaced by how a person ended the test at a pause, if they did), cleanup
/// errors, the recorded steps and the time paused in milliseconds.
///
/// The test's own teardown runs only if its fixtures succeeded and its setup was
/// attempted (or it has none); `after_each` hooks run whenever fixtures succeeded.
pub(crate) async fn run_test(
    suite: &Suite,
    parent: &Ctx,
    test: &TestCase,
) -> (
    std::result::Result<(), Outcome>,
    Vec<String>,
    Vec<StepReport>,
    f64,
) {
    let cx = parent.child_test(test.name.clone(), suite.test_id(test));
    let cfg = cx.config().clone();

    let mut result = setup_fixtures(suite, &cx, Scope::Test).await;
    let fixtures_ok = result.is_ok();
    if fixtures_ok {
        result = before_each(suite, &cx).await;
    }

    let mut setup_attempted = false;
    if result.is_ok()
        && let Some(setup) = &test.opts.setup
    {
        setup_attempted = true;
        let work = guarded(&cx, cancellable(&cfg, setup(cx.clone())), cfg.hook_timeout);
        result = scoped(&cx, || ScopeEvent::TestSetup, work)
            .await
            .context("test setup");
    }

    if result.is_ok() {
        let timeout = test.opts.timeout.unwrap_or(cfg.test_timeout);
        result = guarded(&cx, cancellable(&cfg, (test.body)(cx.clone())), timeout).await;
    }

    let mut teardown_errors = vec![];
    if fixtures_ok {
        let run_teardown = setup_attempted || test.opts.setup.is_none();
        teardown_errors.extend(test_cleanup(suite, &cx, test, run_teardown, &cfg).await);
    }

    teardown_errors.extend(cx.unwind().await);
    // A failed cleanup fails the test, so its calls don't count either.
    if result.is_ok() && teardown_errors.is_empty() {
        cx.commit_usage();
    }

    let paused_ms = cx.pause_state().paused().as_secs_f64() * 1000.0;
    let result = match (cx.pause_state().ended(), result) {
        (Some(outcome), _) => Err(outcome),
        (None, r) => r.map_err(|e| {
            if e.is::<Cancelled>() {
                Outcome::Skipped {
                    reason: CANCELLED.into(),
                }
            } else {
                Outcome::failed(&e)
            }
        }),
    };
    (result, teardown_errors, cx.take_steps(), paused_ms)
}

/// Runs the `before_each` hooks in `cx` until one fails. Unlike
/// [`run_hooks`], a hook that a cancelled run dropped keeps [`Cancelled`] as
/// its error, so the test reports `cancelled` rather than failing.
async fn before_each(suite: &Suite, cx: &Ctx) -> Result<()> {
    let cfg = cx.config();
    for h in suite.hooks(HookKind::BeforeEach) {
        let work = guarded(cx, cancellable(cfg, h(cx.clone())), cfg.hook_timeout);
        scoped(
            cx,
            || ScopeEvent::Hook {
                hook: HookKind::BeforeEach,
            },
            work,
        )
        .await
        .map_err(|e| {
            if e.is::<Cancelled>() {
                e
            } else {
                anyhow!("BeforeEach: {e:#}")
            }
        })?;
    }

    Ok(())
}

/// `work` of a test (a fixture setup, hook, setup or body), unless the run
/// is cancelled: then it is not started, or, if it runs, dropped after
/// [`RunConfig::cancel_grace`] with a [`Cancelled`] error. Dropping it sets
/// the stop flag of a script callback in it. Both mark the run as cut short
/// ([`crate::Cancel::cut_short`]).
///
/// Wrap the future handed to [`guarded`], not the `guarded` call: dropping
/// that would leave its task running.
fn cancellable<T, F>(cfg: &RunConfig, work: F) -> impl Future<Output = Result<T>> + Send + 'static
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    let (cancel, grace) = (cfg.cancel.clone(), cfg.cancel_grace);
    async move {
        if cancel.is_cancelled() {
            cancel.mark_cut_short();
            return Err(Cancelled.into());
        }

        tokio::select! {
            biased;
            r = work => r,
            () = async { cancel.cancelled().await; tokio::time::sleep(grace).await } => {
                cancel.mark_cut_short();
                Err(Cancelled.into())
            }
        }
    }
}

/// Runs the test's own teardown (if `run_teardown`), then the `after_each` hooks.
async fn test_cleanup(
    suite: &Suite,
    cx: &Ctx,
    test: &TestCase,
    run_teardown: bool,
    cfg: &RunConfig,
) -> Vec<String> {
    let mut errors = vec![];
    if run_teardown
        && let Some(td) = &test.opts.teardown
        && let Err(e) = scoped(
            cx,
            || ScopeEvent::TestTeardown,
            guarded(cx, td(cx.clone()), cfg.hook_timeout),
        )
        .await
    {
        errors.push(format!("test teardown: {e:#}"));
    }

    errors.extend(run_hooks(suite, cx, HookKind::AfterEach).await);
    errors
}

/// Runs the test at `index` in the VU scope `vu` and turns the result into a report.
async fn run_one(suite: Arc<Suite>, vu: Ctx, index: usize) -> TestReport {
    let test = &suite.tests[index];
    let cfg = vu.config();
    if cfg.cancel.is_cancelled() {
        return cancelled_reports(&suite, &[index], cfg).remove(0);
    }

    cfg.emit(|| Event::TestStarted {
        id: suite.test_id(test),
    });
    let started = Instant::now();
    let (result, teardown_errors, steps, paused_ms) = run_test(&suite, &vu, test).await;

    let report = TestReport {
        name: test.name.clone(),
        id: suite.test_id(test),
        steps,
        outcome: result.err().unwrap_or(Outcome::Passed),
        duration_ms: elapsed_ms(started),
        paused_ms,
        teardown_errors,
    };
    cfg.emit(|| Event::TestFinished {
        chain: match &report.outcome {
            Outcome::Failed { chain, .. } => chain.clone(),
            _ => vec![],
        },
        report: report.clone(),
    });

    report
}

/// `Skipped { reason: "cancelled" }` reports for the selected tests, each
/// sent as `TestFinished`.
fn cancelled_reports(suite: &Suite, selected: &[usize], cfg: &RunConfig) -> Vec<TestReport> {
    cfg.cancel.mark_cut_short();
    let reports = skipped_reports(suite, selected, CANCELLED);
    for report in &reports {
        cfg.emit(|| Event::TestFinished {
            report: report.clone(),
            chain: vec![],
        });
    }

    reports
}

/// Milliseconds since `started`.
fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Runs a suite functionally and returns its report, with secrets and
/// redaction patterns ([`RunConfig::redactor`]) masked.
///
/// Never fails: setup problems skip the selected tests and land in
/// [`SuiteReport::setup_error`]; teardown problems in [`SuiteReport::teardown_errors`].
/// Suite teardown runs whenever the suite scope was created. A variable the
/// configured actors use that does not resolve is a setup problem: no test runs.
///
/// The call is a run of its own: the suite's run fixtures ([`Scope::Run`]) are
/// set up before it and torn down after it. To share them between suites, use
/// [`run_suites`] or [`RunFixtures`] with [`run_suite_in`].
///
/// With an event sink set ([`RunConfig::events`]), the call is one observed
/// run (see [`observe_run`]).
pub async fn run_suite(suite: &Suite, cfg: &RunConfig) -> SuiteReport {
    let (owned, c) = (suite.clone(), cfg.clone());
    observe_run(std::slice::from_ref(suite), cfg, async move {
        let report = run_one_suite(&owned, &c).await;
        let passed = report.passed();
        (report, passed)
    })
    .await
}

/// [`run_suite`] inside its observed run.
async fn run_one_suite(suite: &Suite, cfg: &RunConfig) -> SuiteReport {
    let run = if selects_tests(suite, cfg) {
        RunFixtures::setup(std::slice::from_ref(suite), cfg).await
    } else {
        Ok(RunFixtures::none())
    };
    let run = match run {
        Ok(run) => run,
        Err(e) => return skip_suite(suite, cfg, &e),
    };

    let mut report = run_suite_unmasked(suite, cfg, &run).await;
    report.teardown_errors.extend(run.teardown().await);
    update_lockfile_into(
        cfg,
        std::slice::from_ref(suite),
        std::slice::from_mut(&mut report),
    );
    finish_suite(report, cfg)
}

/// [`run_suite`] as part of a larger run whose run fixtures are set up in
/// `run`: their values are on the suite's run frame, where `cx.get(name)` and
/// fixture parameters find them. The suite's own run fixtures are not set up
/// again.
///
/// With an event sink set, the suite's events are sent, but no run
/// boundaries: wrap the whole run in [`observe_run`] for those. Nor does it
/// write the lockfile: call [`update_lockfile`] after the last suite.
pub async fn run_suite_in(suite: &Suite, cfg: &RunConfig, run: &RunFixtures) -> SuiteReport {
    let report = run_suite_unmasked(suite, cfg, run).await;
    finish_suite(report, cfg)
}

/// Masks `report` and sends it as `SuiteFinished`.
fn finish_suite(mut report: SuiteReport, cfg: &RunConfig) -> SuiteReport {
    report.redact(&cfg.redactor);
    cfg.emit(|| Event::SuiteFinished {
        setup_chain: report.setup_chain.clone(),
        report: report.clone(),
    });

    report
}

/// After the tests of a suite, whatever became of them: runs the `after_all`
/// hooks and the suite's cleanups and hands over the usage the suite held
/// back. The lockfile is written once for the whole run ([`update_lockfile`]).
async fn suite_teardown(suite: &Suite, scx: &Ctx, report: &mut SuiteReport) {
    report
        .teardown_errors
        .extend(run_hooks(suite, scx, HookKind::AfterAll).await);
    report.teardown_errors.extend(scx.unwind().await);

    // What fixtures, hooks and suite-level cleanups called counts only if
    // none of them failed; a failed test does not take that away.
    if report.setup_error.is_none() && report.teardown_errors.is_empty() {
        scx.commit_usage();
    }

    for c in &suite.contracts {
        report
            .notes
            .extend(c.unvalidated().into_iter().map(|(op, status)| {
                format!(
                    "contract {}: response {status} of {op} has no schema; body not validated",
                    c.name
                )
            }));
    }
}

/// [`run_suite_in`] before masking: the selected tests run, and the
/// interactive tests the run's policy holds back are reported next to them.
async fn run_suite_unmasked(suite: &Suite, cfg: &RunConfig, run: &RunFixtures) -> SuiteReport {
    let mut report = run_selected(suite, cfg, run).await;
    add_held_back(suite, cfg, &mut report);
    report
}

/// Runs the tests [`select_tests`] picks, with the suite's drift check,
/// fixtures and hooks. Nothing of the suite runs when it picks none.
async fn run_selected(suite: &Suite, cfg: &RunConfig, run: &RunFixtures) -> SuiteReport {
    let started = Instant::now();
    cfg.emit(|| Event::SuiteStarted {
        suite: suite.name.clone(),
    });
    let suite = Arc::new(suite.clone());
    let selected = select_tests(&suite, cfg);
    let mut report = SuiteReport {
        suite: suite.name.clone(),
        tests: vec![],
        setup_error: None,
        setup_chain: vec![],
        teardown_errors: vec![],
        drift: vec![],
        notes: vec![],
        duration_ms: 0.0,
        not_run: false,
    };

    // Nothing to run: no drift check, no fixtures or hooks and their side
    // effects, no lockfile update.
    if selected.is_empty() {
        report.not_run = true;
        return report;
    }

    if let Some(tests) = not_started(&suite, cfg, &selected) {
        report.tests = tests;
        return report;
    }

    let shared = match make_shared(&suite, cfg) {
        Ok(s) => s,
        Err(e) => {
            report.set_setup_error(&e);
            report.tests = setup_skips(&suite, &selected, &report, cfg, "runner setup failed");
            return report;
        }
    };

    if let Err((error, reason)) = drift_gate(&suite, cfg, &mut report).await {
        report.set_setup_error(&error);
        report.tests = skipped_reports(&suite, &selected, reason);
        report.duration_ms = elapsed_ms(started);
        return report;
    }

    let root = Ctx::root(shared);
    let scx = root.child(Scope::Suite, suite.name.clone());
    for (n, v) in &suite.headers {
        scx.default_header(n.clone(), v.clone());
    }

    let setup = match run.apply(&root) {
        Ok(()) => suite_setup(&suite, &scx).await,
        Err(e) => Err(e),
    };
    match setup {
        Err(e) => {
            report.set_setup_error(&e);
            report.tests = setup_skips(&suite, &selected, &report, cfg, "suite setup failed");
        }
        Ok(()) => run_tests_in_vu(&suite, &scx, &selected, cfg, &mut report).await,
    }

    suite_teardown(&suite, &scx, &mut report).await;
    report.duration_ms = elapsed_ms(started);
    report
}

/// The reports of the `selected` tests of a suite that must not start: the
/// run was cancelled, or a variable it needs is missing (each test skipped
/// with the names and the hint, see [`RunConfig::suite_unmet`]).
fn not_started(suite: &Suite, cfg: &RunConfig, selected: &[usize]) -> Option<Vec<TestReport>> {
    if cfg.cancel.is_cancelled() {
        return Some(cancelled_reports(suite, selected, cfg));
    }

    let reason = cfg.suite_unmet(suite)?;
    Some(skipped_reports(suite, selected, &reason))
}

/// Whether test `i` is in the run's [`RunConfig::selection`]. A conflicting
/// selection selects every test, so the run setup that rejects it
/// (`RunFixtures::setup`) skips them all with its error.
fn selected(suite: &Suite, cfg: &RunConfig, i: usize) -> bool {
    cfg.selection()
        .unwrap_or_default()
        .selects(suite, &suite.tests[i])
}

/// The [`Outcome::Skipped`] reason of an interactive test the run's policy
/// skips. The harness recognises it: under nextest such a skip passes.
pub(crate) const INTERACTIVE_SKIP: &str = "interactive (non-interactive run)";

/// Whether the run's [`InteractivePolicy`] keeps test `i` from running.
fn held_back(suite: &Suite, cfg: &RunConfig, i: usize) -> bool {
    suite.tests[i].opts.interactive && cfg.interactive != InteractivePolicy::Ask
}

/// Indices of the tests that run: those in the run's [`RunConfig::selection`], less
/// the interactive ones the run's policy holds back.
pub(crate) fn select_tests(suite: &Suite, cfg: &RunConfig) -> Vec<usize> {
    (0..suite.tests.len())
        .filter(|&i| selected(suite, cfg, i) && !held_back(suite, cfg, i))
        .collect()
}

/// Adds a report for every selected interactive test that
/// the run's policy holds back: skipped under `skip`, failed under `fail`.
/// Reports stay in the suite's test order.
fn add_held_back(suite: &Suite, cfg: &RunConfig, report: &mut SuiteReport) {
    let outcome = match cfg.interactive {
        InteractivePolicy::Ask => return,
        InteractivePolicy::Skip => Outcome::Skipped {
            reason: INTERACTIVE_SKIP.into(),
        },
        InteractivePolicy::Fail => Outcome::Failed {
            message: "the test needs a person, and the run's interactive policy is `fail`".into(),
            chain: vec![],
        },
    };
    let held: Vec<usize> = (0..suite.tests.len())
        .filter(|&i| selected(suite, cfg, i) && held_back(suite, cfg, i))
        .collect();
    if held.is_empty() {
        return;
    }

    report.not_run = false;
    report
        .tests
        .extend(held.iter().map(|&i| test_report(suite, i, outcome.clone())));
    report
        .tests
        .sort_by_key(|t| suite.tests.iter().position(|c| c.name == t.name));
}

/// Whether the run would run any test of `suite` (see [`RunConfig::selection`]);
/// interactive tests the run's policy holds back do not count.
#[must_use]
pub fn selects_tests(suite: &Suite, cfg: &RunConfig) -> bool {
    !select_tests(suite, cfg).is_empty()
}

/// The report of a suite that never started because the run's own setup
/// failed with `error`: the error as its setup failure, every selected test
/// skipped. Nothing of the suite runs.
#[must_use]
///
/// With an event sink set, it sends `SuiteStarted` and `SuiteFinished`.
pub fn skip_suite(suite: &Suite, cfg: &RunConfig, error: &anyhow::Error) -> SuiteReport {
    skip_unstarted(suite, cfg, "run setup failed", |report| {
        report.set_setup_error(error);
    })
}

/// The report of a suite that never started because the run's setup needs a
/// person and the run does not ask: every selected test skipped with
/// `reason`, which is also the suite's note. Unlike [`skip_suite`], the
/// suite passes, as a suite of interactive tests only does under `skip`.
///
/// With an event sink set, it sends `SuiteStarted` and `SuiteFinished`.
#[must_use]
pub fn skip_suite_unasked(suite: &Suite, cfg: &RunConfig, reason: &str) -> SuiteReport {
    skip_unstarted(suite, cfg, reason, |report| {
        report.notes.push(reason.to_string());
    })
}

/// The report of a suite that never started: the selected tests skipped
/// with `reason`, the held-back ones as the policy says, changed by `mark`.
fn skip_unstarted(
    suite: &Suite,
    cfg: &RunConfig,
    reason: &str,
    mark: impl FnOnce(&mut SuiteReport),
) -> SuiteReport {
    cfg.emit(|| Event::SuiteStarted {
        suite: suite.name.clone(),
    });
    let mut report = SuiteReport {
        suite: suite.name.clone(),
        tests: skipped_reports(suite, &select_tests(suite, cfg), reason),
        setup_error: None,
        setup_chain: vec![],
        teardown_errors: vec![],
        drift: vec![],
        notes: vec![],
        duration_ms: 0.0,
        not_run: false,
    };
    mark(&mut report);
    add_held_back(suite, cfg, &mut report);
    finish_suite(report, cfg)
}

/// `Skipped` reports for the selected tests of a suite whose setup failed,
/// with the reason `what` (`suite setup failed`), `: ` and the first line of
/// [`SuiteReport::setup_error`], so every report names the cause. The full
/// error stays on the suite.
///
/// The error is masked with the run's redactor before its first line is
/// taken, so no secret in it reaches a reason, not even one spanning a line
/// break whose first half alone would no longer match it.
/// [`SuiteReport::redact`] masks the reasons again later.
fn setup_skips(
    suite: &Suite,
    selected: &[usize],
    report: &SuiteReport,
    cfg: &RunConfig,
    what: &str,
) -> Vec<TestReport> {
    let masked = report
        .setup_error
        .as_deref()
        .map(|e| cfg.redactor.redact(e));
    let reason = match masked.as_deref().and_then(|e| e.lines().next()) {
        Some(first) if !first.trim().is_empty() => format!("{what}: {first}"),
        _ => what.into(),
    };
    skipped_reports(suite, selected, &reason)
}

/// `Skipped` reports with `reason` for the selected tests.
fn skipped_reports(suite: &Suite, selected: &[usize], reason: &str) -> Vec<TestReport> {
    selected
        .iter()
        .map(|&i| {
            let reason = reason.into();
            test_report(suite, i, Outcome::Skipped { reason })
        })
        .collect()
}

/// The report of test `i`, which did not run, with `outcome`.
fn test_report(suite: &Suite, i: usize, outcome: Outcome) -> TestReport {
    TestReport {
        name: suite.tests[i].name.clone(),
        id: suite.test_id(&suite.tests[i]),
        steps: vec![],
        outcome,
        duration_ms: 0.0,
        paused_ms: 0.0,
        teardown_errors: vec![],
    }
}

/// One note per contract of `suite` that none of the selected drift targets
/// has a spec for, so its drift went unchecked without a word otherwise.
fn unchecked_contracts(suite: &Suite, cfg: &RunConfig, drift: &[DriftReport]) -> Vec<String> {
    let targets = cfg.selected_drift_targets().unwrap_or_default();
    let missing = if targets == [crate::contract::LIVE] {
        "no live spec".to_string()
    } else {
        format!("no spec in {}", targets.join(", "))
    };

    suite
        .contracts
        .iter()
        .filter(|c| drift.iter().all(|d| d.contract != c.name))
        .map(|c| {
            format!(
                "contract {}: pinned v{}, {missing} (drift check skipped)",
                c.name, c.pinned.version
            )
        })
        .collect()
}

/// Checks contract drift, storing the results in `report` together with a
/// note for every contract that had nothing to compare with.
///
/// Returns the setup error and the skip reason if, with
/// [`RunConfig::check_drift`], the check failed or a contract drifted
/// incompatibly. Without it a failed check is only noted.
async fn drift_gate(
    suite: &Suite,
    cfg: &RunConfig,
    report: &mut SuiteReport,
) -> Result<(), (anyhow::Error, &'static str)> {
    let checked = drift_or_note(suite, cfg)
        .await
        .map_err(|e| (e, "contract check failed"))?;
    match checked {
        Ok(drift) => {
            cfg.emit(|| Event::DriftChecked {
                suite: suite.name.clone(),
                reports: drift.clone(),
            });
            report.drift = drift;
        }
        Err(note) => {
            report.notes.push(note);
            return Ok(());
        }
    }

    report
        .notes
        .extend(unchecked_contracts(suite, cfg, &report.drift));
    if cfg.check_drift
        && let Some(error) = drift_failure(&report.drift)
    {
        return Err((anyhow!(error), "contract drift"));
    }

    Ok(())
}

/// Checks the contract drift of `suite`: `Ok(Ok(drift))` with the results,
/// or `Ok(Err(note))` when the check failed with [`RunConfig::check_drift`]
/// off. Functional and load runs share this rule.
///
/// # Errors
///
/// Fails when the check failed with [`RunConfig::check_drift`] on.
pub(crate) async fn drift_or_note(
    suite: &Suite,
    cfg: &RunConfig,
) -> Result<std::result::Result<Vec<DriftReport>, String>> {
    match check_drift(&suite.contracts, cfg).await {
        Ok(drift) => Ok(Ok(drift)),
        // The check is off, so a spec that cannot be had must not stop the
        // tests either: they may well run against a service that hides it.
        Err(e) if !cfg.check_drift => Ok(Err(format!(
            "drift not checked, the contract check failed: {e:#}"
        ))),
        Err(e) => Err(e.context("contract check")),
    }
}

/// Runs suite fixtures, then the `before_all` hooks; returns the joined errors on failure.
pub(crate) async fn suite_setup(suite: &Suite, scx: &Ctx) -> Result<()> {
    setup_fixtures(suite, scx, Scope::Suite).await?;
    let errs = run_hooks(suite, scx, HookKind::BeforeAll).await;
    if !errs.is_empty() {
        return Err(anyhow!(errs.join("; ")));
    }

    Ok(())
}

/// Sets up the single functional VU scope, runs the selected tests in it and
/// unwinds it again, recording everything in `report`.
async fn run_tests_in_vu(
    suite: &Arc<Suite>,
    scx: &Ctx,
    selected: &[usize],
    cfg: &RunConfig,
    report: &mut SuiteReport,
) {
    let vu = scx.child_vu(0);
    match setup_fixtures(suite, &vu, Scope::Vu).await {
        Err(e) => {
            report.set_setup_error(&e);
            report.tests = setup_skips(suite, selected, report, cfg, "vu setup failed");
        }
        Ok(()) => report.tests = schedule(suite, &vu, selected, cfg.max_parallel).await,
    }

    report.teardown_errors.extend(vu.unwind().await);
}

/// Waits for all running parallel tests and stores their reports by test index.
///
/// A task that panicked or was aborted gets a failed report; `tasks` maps
/// each task to its test index.
async fn drain(
    suite: &Suite,
    running: &mut JoinSet<(usize, TestReport)>,
    tasks: &HashMap<tokio::task::Id, usize>,
    results: &mut BTreeMap<usize, TestReport>,
) {
    while let Some(r) = running.join_next_with_id().await {
        match r {
            Ok((_, (i, rep))) => {
                results.insert(i, rep);
            }
            Err(e) => {
                if let Some(&i) = tasks.get(&e.id()) {
                    results.insert(i, lost_report(suite, i, e));
                }
            }
        }
    }
}

/// The failed report of the test at `index`, whose task ended with `e`
/// before it returned a report.
fn lost_report(suite: &Suite, index: usize, e: tokio::task::JoinError) -> TestReport {
    let test = &suite.tests[index];
    let error = if e.is_panic() {
        let payload = e.into_panic();
        let message = crate::context::panic_message(&*payload);
        anyhow!(
            "test task panicked: {}",
            message.as_deref().unwrap_or("<non-string panic>")
        )
    } else {
        anyhow!("test task ended without a report: {e}")
    };

    TestReport {
        name: test.name.clone(),
        id: suite.test_id(test),
        steps: vec![],
        outcome: Outcome::failed(&error),
        duration_ms: 0.0,
        paused_ms: 0.0,
        teardown_errors: vec![],
    }
}

/// Serial tests act as barriers; parallel tests overlap, bounded by a semaphore and named resource locks.
///
/// Reports come back in selection order.
async fn schedule(
    suite: &Arc<Suite>,
    vu: &Ctx,
    selected: &[usize],
    max_parallel: usize,
) -> Vec<TestReport> {
    let sem = Arc::new(Semaphore::new(max_parallel.max(1)));
    let mut locks: HashMap<String, Arc<AsyncMutex<()>>> = HashMap::new();
    let mut results: BTreeMap<usize, TestReport> = BTreeMap::new();
    let mut running: JoinSet<(usize, TestReport)> = JoinSet::new();
    let mut tasks = HashMap::new();

    for &i in selected {
        let test = &suite.tests[i];
        match test.opts.concurrency {
            Concurrency::Serial => {
                drain(suite, &mut running, &tasks, &mut results).await;
                results.insert(i, run_one(suite.clone(), vu.clone(), i).await);
            }
            Concurrency::Parallel => {
                let res_locks = resource_locks(&mut locks, &test.opts.resources);
                let (sem, suite, vu) = (sem.clone(), suite.clone(), vu.clone());
                let task = running.spawn(async move {
                    vu.config().emit(|| waiting(&suite, i));
                    // Resources first (sorted → no lock-order deadlocks), then a concurrency slot.
                    let mut guards = vec![];
                    for l in res_locks {
                        guards.push(l.lock_owned().await);
                    }

                    let _permit = sem.acquire_owned().await.expect("semaphore closed");
                    (i, run_one(suite, vu, i).await)
                });
                tasks.insert(task.id(), i);
            }
        }
    }

    drain(suite, &mut running, &tasks, &mut results).await;
    results.into_values().collect()
}

/// `TestWaiting` for the parallel test at `index`: its resources, sorted
/// and deduplicated like their locks, then the concurrency slot.
fn waiting(suite: &Suite, index: usize) -> Event {
    let test = &suite.tests[index];
    let mut on = test.opts.resources.clone();
    on.sort();
    on.dedup();
    on.push("max_parallel".into());

    Event::TestWaiting {
        id: suite.test_id(test),
        on,
    }
}

/// The locks of `resources`, sorted and deduplicated, created in `locks` on first use.
fn resource_locks(
    locks: &mut HashMap<String, Arc<AsyncMutex<()>>>,
    resources: &[String],
) -> Vec<Arc<AsyncMutex<()>>> {
    let mut res = resources.to_vec();
    res.sort();
    res.dedup();

    res.iter()
        .map(|r| {
            locks
                .entry(r.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        })
        .collect()
}

/// Runs several suites one after another, as one run: their run fixtures
/// are set up once before the first suite and torn down after the last one,
/// whose report also carries the teardown failures.
///
/// With an event sink set ([`RunConfig::events`]), the call is one observed
/// run (see [`observe_run`]). The reports are in the order of `suites`.
///
/// # Errors
///
/// Fails when two suites share a name, before anything runs: no event is
/// sent and no fixture is set up. Suites are told apart by name (in reports,
/// events, history and the TUI tree), so two of one name would be mixed up.
/// The error names every shared name.
pub async fn run_suites(suites: &[Suite], cfg: &RunConfig) -> Result<Vec<SuiteReport>> {
    unique_names(suites)?;
    let (owned, c) = (suites.to_vec(), cfg.clone());
    Ok(observe_run(suites, cfg, async move {
        let reports = run_all_suites(&owned, &c).await;
        let passed = reports.iter().all(SuiteReport::passed);
        (reports, passed)
    })
    .await)
}

/// Fails when two of `suites` share a name, see [`run_suites`].
///
/// # Errors
///
/// Names every name more than one suite has, sorted.
pub(crate) fn unique_names(suites: &[Suite]) -> Result<()> {
    let mut seen = HashSet::new();
    let shared: BTreeSet<&str> = suites
        .iter()
        .map(|s| s.name.as_str())
        .filter(|n| !seen.insert(*n))
        .collect();
    if shared.is_empty() {
        return Ok(());
    }

    let names: Vec<String> = shared.iter().map(|n| format!("'{n}'")).collect();
    Err(anyhow!(
        "more than one suite is named {}; suites are told apart by name, so rename one",
        names.join(", ")
    ))
}

/// [`run_suites`] inside its observed run. The last suite's `SuiteFinished`
/// waits for the run fixtures' teardown and the lockfile write, whose
/// failures its report carries.
async fn run_all_suites(suites: &[Suite], cfg: &RunConfig) -> Vec<SuiteReport> {
    let lock = async |reports: &mut [SuiteReport], (): &mut ()| {
        update_lockfile_into(cfg, suites, reports);
    };
    run_in_fixtures((suites, suites), cfg, async || (), lock, |_| {})
        .await
        .0
}

/// Runs `suites` as one run, as [`run_suites`] does, but without its observed
/// run (wrap the call in [`observe_run`] for that) and without writing the
/// lockfile (call [`update_lockfile`] after it). Calls `on_report` with each
/// suite's report as it is finished, masked, in the order of `suites`.
///
/// The run fixtures are set up before the first suite and torn down after the
/// last one, whose report carries the teardown failures, so they fail the
/// run's reports and its exit code. A run that selects no test sets up none.
///
/// Returns the reports and the outcome of the run fixtures' setup; when it
/// failed, every suite is skipped with its error.
pub async fn run_suites_reporting(
    suites: &[Suite],
    cfg: &RunConfig,
    on_report: impl FnMut(&SuiteReport),
) -> (Vec<SuiteReport>, Result<()>) {
    let (reports, setup, ()) = run_in_fixtures(
        (suites, suites),
        cfg,
        async || (),
        async |_, ()| {},
        on_report,
    )
    .await;
    (reports, setup)
}

/// The one loop of a run: sets up the run fixtures declared in `all`, runs
/// `suites`, then `before_teardown` (the harness's `finally` checks), tears
/// the run fixtures down into the last suite's teardown errors, hands the
/// reports and what `before_teardown` returned to `after_teardown` (the run
/// teardown and the lockfile write) and finishes the last suite, so its
/// `SuiteFinished` carries what those added. `on_report` sees every report
/// once it is finished.
///
/// A failed setup skips every suite and is returned; `before_teardown` still
/// runs then, `after_teardown` does not. The fixtures are set up only if the
/// run selects a test of `suites`.
pub(crate) async fn run_in_fixtures<T>(
    (all, suites): (&[Suite], &[Suite]),
    cfg: &RunConfig,
    before_teardown: impl AsyncFnOnce() -> T,
    after_teardown: impl AsyncFnOnce(&mut [SuiteReport], &mut T),
    mut on_report: impl FnMut(&SuiteReport),
) -> (Vec<SuiteReport>, Result<()>, T) {
    let run = if suites.iter().any(|s| selects_tests(s, cfg)) {
        RunFixtures::setup(all, cfg).await
    } else {
        Ok(RunFixtures::none())
    };
    let run = match run {
        Ok(run) => run,
        Err(e) => {
            let reports = suites
                .iter()
                .map(|s| skip_suite(s, cfg, &e))
                .inspect(|r| on_report(r))
                .collect();
            return (reports, Err(e), before_teardown().await);
        }
    };

    let mut out = vec![];
    for (i, s) in suites.iter().enumerate() {
        let report = run_suite_unmasked(s, cfg, &run).await;
        out.push(if i + 1 < suites.len() {
            let report = finish_suite(report, cfg);
            on_report(&report);
            report
        } else {
            report
        });
    }

    let mut then = before_teardown().await;
    let errors = run.teardown().await;
    if let Some(last) = out.last_mut() {
        last.teardown_errors.extend(errors);
    }

    after_teardown(&mut out, &mut then).await;
    if let Some(last) = out.pop() {
        let last = finish_suite(last, cfg);
        on_report(&last);
        out.push(last);
    }

    (out, Ok(()), then)
}

#[cfg(test)]
mod tests {
    use reqwest::Url;

    use super::*;

    /// A parallel test task that panics outside [`guarded`] still leaves a
    /// failed report, so the suite does not pass without it.
    #[tokio::test]
    async fn drain_reports_a_panicked_test_task_as_failed() {
        let suite = Suite::new("s").test("t", |_cx| async { Ok(()) });
        let mut running: JoinSet<(usize, TestReport)> = JoinSet::new();
        let task = running.spawn(async { panic!("lost lock") });
        let tasks = HashMap::from([(task.id(), 0)]);
        let mut results = BTreeMap::new();

        drain(&suite, &mut running, &tasks, &mut results).await;

        assert_eq!(results.len(), 1, "the panicked test is missing");
        let report = &results[&0];
        assert_eq!(report.name, "t");
        assert!(
            matches!(&report.outcome, Outcome::Failed { message, .. } if message.contains("panicked: lost lock")),
            "{:?}",
            report.outcome
        );
    }

    /// Parses a test URL.
    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn redirects_stay_on_the_first_origin() {
        let first = [url("http://hub.test/a")];
        assert_eq!(
            redirect_decision(&first, &url("http://hub.test/b")),
            Ok(true)
        );
        assert_eq!(
            redirect_decision(&first, &url("http://hub.test:80/b")),
            Ok(true)
        );
        assert_eq!(
            redirect_decision(&first, &url("http://hub.test:81/b")),
            Ok(false)
        );
        assert_eq!(
            redirect_decision(&first, &url("http://other.test/b")),
            Ok(false)
        );
        assert_eq!(
            redirect_decision(&first, &url("https://hub.test/b")),
            Ok(false),
            "no upgrade"
        );

        let https = [url("https://hub.test/a")];
        assert_eq!(
            redirect_decision(&https, &url("http://hub.test/b")),
            Ok(false),
            "no downgrade"
        );
    }

    #[test]
    fn the_origin_is_the_first_request_not_the_last_hop() {
        // Were the last hop the reference, a second hop could leave the origin.
        let chain = [url("http://hub.test/a"), url("http://hub.test/b")];
        assert_eq!(
            redirect_decision(&chain, &url("http://hub.test/c")),
            Ok(true)
        );
        assert_eq!(
            redirect_decision(&chain, &url("http://other.test/c")),
            Ok(false)
        );
    }

    #[test]
    fn ten_redirects_are_followed_not_eleven() {
        let mut chain = vec![url("http://hub.test/0")];
        for i in 1..=10 {
            assert_eq!(
                redirect_decision(&chain, &url(&format!("http://hub.test/{i}"))),
                Ok(true)
            );
            chain.push(url(&format!("http://hub.test/{i}")));
        }

        assert_eq!(
            redirect_decision(&chain, &url("http://hub.test/11")),
            Err("too many redirects")
        );
    }

    #[test]
    fn an_empty_history_is_an_error_not_a_silent_stop() {
        assert!(redirect_decision(&[], &url("http://hub.test/")).is_err());
    }
}
