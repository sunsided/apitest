//! Shared plumbing for the scripting frontends (Rhai, JS), the Gherkin frontend's
//! loader dispatch and the Python bindings.
//!
//! Script code is synchronous. [`SyncCtx`] wraps a [`Ctx`] and blocks on the async
//! core, so it must be used from a non-runtime thread (`spawn_blocking` or a
//! dedicated worker thread). Every value crossing the boundary is JSON.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use tokio::runtime::Handle;

use crate::context::Ctx;
use crate::http::Response;
use crate::suite::{BoxFut, CtxFn, Suite};

#[cfg(feature = "js")]
pub mod js;
#[cfg(feature = "rhai")]
pub mod rhai;

thread_local! {
    /// The stop flag of the script callback running on this thread, if any.
    static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    /// The context of the script callback running on this thread, for helpers
    /// without a `cx`: `hmac` registers its key with the run's redactor, and
    /// `verify_signature` reads the run's signing keys, and `print` output goes
    /// to the run's event sink. A [`SyncCtx`], so a helper can also wait for
    /// async work of the run (the JWKS fetch of `verify_signature`).
    static CALLBACK: RefCell<Option<SyncCtx>> = const { RefCell::new(None) };
    /// The script steps open on this thread, innermost last (see
    /// [`SyncCtx::step_begin`]).
    static STEPS: RefCell<Vec<OpenStep>> = const { RefCell::new(Vec::new()) };
}

/// A script step that has begun and not yet ended.
struct OpenStep {
    /// The step's name, as prompts inside it show it.
    name: String,
    /// Its event ids, when the run has an event sink.
    ids: crate::dsl::StepIds,
    /// When it began.
    started: Instant,
}

/// `fut` inside the innermost script step open on this thread, if any, so
/// that steps, requests and prompts in it see the step as theirs.
fn in_open_step<F: std::future::Future>(fut: F) -> impl std::future::Future<Output = F::Output> {
    let step = STEPS.with(|s| s.borrow().last().map(|o| (o.name.clone(), o.ids)));
    async move {
        let Some((name, ids)) = step else {
            return fut.await;
        };

        let fut = crate::prompt::in_step(name, fut);
        match ids {
            Some((id, _)) => crate::events::in_step(id, fut).await,
            None => fut.await,
        }
    }
}

/// Sets its flag when dropped.
///
/// Held by the async side of a script callback: the runner drops that future
/// when the callback times out, which tells the blocking side to stop.
pub(crate) struct CancelOnDrop(pub(crate) Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Runs `f` with `flag` as this thread's stop flag (see [`cancelled`]) and
/// `cx` as the callback's context: [`hmac()`] registers keys with its run's
/// redactor, [`verify_signature()`] reads its signing keys, and its event sink
/// gets `print()` output. Starts without open steps, and drops those `f`
/// left open (a script stopped inside one), so they don't leak into the next
/// callback on this thread.
pub(crate) fn with_cancel<T>(flag: Arc<AtomicBool>, cx: SyncCtx, f: impl FnOnce() -> T) -> T {
    let previous = CANCEL.with(|c| c.replace(Some(flag)));
    let previous_cx = CALLBACK.with(|c| c.replace(Some(cx)));
    let previous_steps = STEPS.take();
    let out = f();
    CANCEL.with(|c| *c.borrow_mut() = previous);
    CALLBACK.with(|c| *c.borrow_mut() = previous_cx);
    STEPS.set(previous_steps);
    out
}

/// The context of the script callback running on this thread, if any.
fn callback_cx() -> Option<SyncCtx> {
    CALLBACK.with(|c| c.borrow().clone())
}

/// Script `print`, `debug` and `console.log` output, `line` tagged with
/// the engine: a `Log` event when the callback's run has an event sink,
/// otherwise a masked line on stderr.
#[cfg(any(feature = "rhai", feature = "js"))]
pub(crate) fn print(line: &str) {
    let sent = CALLBACK.with(|c| match c.borrow().as_ref() {
        Some(sync) if sync.cx.config().events.is_some() => {
            sync.cx.log_event(line.to_string());
            true
        }
        _ => false,
    });
    if !sent {
        eprintln!("{}", crate::redact::console(&format!("  {line}")));
    }
}

/// Whether the script callback running on this thread was given up on (it
/// timed out), so it must stop instead of sending more requests.
pub(crate) fn cancelled() -> bool {
    CANCEL.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
    })
}

/// The error a script gets from a request made after its callback timed out.
fn ensure_running() -> Result<()> {
    if cancelled() {
        bail!("stopped: this callback timed out");
    }

    Ok(())
}

/// `hash(alg, data)` of the script frontends: [`crate::digest::hash`] with
/// the algorithm named as scripts name it (`sha-256`, `SHA256`, …).
///
/// # Errors
///
/// Fails on an unknown algorithm name.
///
/// # Cryptography note
///
/// Recomputes what a service under test hashes, with the algorithm the
/// script names; there is no default, since it has to match the service.
/// MD5 and SHA-1 exist for legacy headers only. SHA-256 and SHA-512 keep a
/// sufficient margin against Grover's algorithm (which halves their
/// security level), so they stay adequate once quantum computers arrive.
pub fn hash(algorithm: &str, data: &[u8]) -> Result<Vec<u8>> {
    Ok(crate::digest::hash(algorithm.parse()?, data))
}

/// `hmac(alg, key, data)` of the script frontends: [`crate::digest::hmac`]
/// with a named algorithm. A key that is text of at least
/// [`crate::redact::MIN_SECRET_LEN`] characters is registered with the run's
/// redactor first, when called from a script callback.
///
/// # Errors
///
/// Fails on an unknown algorithm name.
///
/// # Cryptography note
///
/// HMAC with the hash the service under test uses, to check or reproduce
/// its signatures; the key is the service's shared secret, so it is masked
/// in logs and reports. HMAC-SHA-256 and HMAC-SHA-512 keep a sufficient
/// margin against Grover's algorithm; HMAC-MD5 and HMAC-SHA-1 are only for
/// services that still use them.
pub fn hmac(algorithm: &str, key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let algorithm = algorithm.parse()?;
    if let Ok(text) = std::str::from_utf8(key)
        && let Some(sync) = callback_cx()
    {
        sync.cx.config().redactor.secret(text);
    }

    Ok(crate::digest::hmac(algorithm, key, data))
}

/// `sign(alg, key, data)` of the script frontends: [`crate::signature::sign`]
/// with the algorithm named as `signing_keys:` names it (`ml-dsa-65`,
/// `ed25519`, `ecdsa-p256-sha256`, …).
///
/// `key` is text (`key_is_text`): a PEM or base64 PKCS#8 private key, or for
/// ML-DSA the base64 32-byte seed, registered with the run's redactor first
/// when called from a script callback. Otherwise it is the raw bytes: PKCS#8
/// DER, or the ML-DSA seed.
///
/// # Errors
///
/// Fails on an unknown algorithm name, `hmac-sha256`, and a key that is not
/// one for the algorithm.
///
/// # Cryptography note
///
/// Signs as the suite's own client, e.g. an `OAuth2` `private_key_jwt` client
/// assertion or a `DPoP` proof; the key is a test credential, masked when it
/// is text. ML-DSA (FIPS 204) is post-quantum; Ed25519, ECDSA and RSA are
/// broken by Shor's algorithm and serve services that still use them.
pub fn sign(algorithm: &str, key: &[u8], key_is_text: bool, data: &[u8]) -> Result<Vec<u8>> {
    let algorithm: crate::signature::KeyAlgorithm = algorithm.parse()?;
    if !key_is_text {
        return crate::signature::sign(algorithm, key, data);
    }

    let text = String::from_utf8_lossy(key);
    if let Some(sync) = callback_cx() {
        sync.cx.config().redactor.secret(&text);
    }
    let der = crate::signature::decode_key(algorithm, &text)?;
    crate::signature::sign(algorithm, &der, data)
}

/// `verify(alg, key, data, signature)` of the script frontends:
/// [`crate::signature::verify`] with the algorithm named as `signing_keys:`
/// names it.
///
/// A text `key` is a PEM or base64 public key; for `hmac-sha256` it is the
/// secret as UTF-8, as `hmac()` takes it, and is registered with the run's
/// redactor. Otherwise it is DER or the raw secret. A text `signature` is
/// base64 or base64url, as in a JWS; otherwise it is the raw bytes.
///
/// # Errors
///
/// Fails on an unknown algorithm name and on a key or signature text that is
/// not base64. A signature that does not verify is `Ok(false)`.
///
/// # Cryptography note
///
/// Checks what a service under test signed, e.g. an access token or ID token
/// from an `OAuth2` authorization server; see [`crate::signature`].
pub fn verify(
    algorithm: &str,
    key: &[u8],
    key_is_text: bool,
    data: &[u8],
    signature: &[u8],
    signature_is_text: bool,
) -> Result<bool> {
    let algorithm: crate::signature::KeyAlgorithm = algorithm.parse()?;
    let hmac = algorithm == crate::signature::KeyAlgorithm::HmacSha256;
    if hmac
        && key_is_text
        && let Some(sync) = callback_cx()
    {
        sync.cx
            .config()
            .redactor
            .secret(&String::from_utf8_lossy(key));
    }
    let key = if key_is_text && !hmac {
        crate::signature::decode_key(algorithm, &String::from_utf8_lossy(key))?
    } else {
        key.to_vec()
    };
    let signature = if signature_is_text {
        crate::signature::decode_base64(&String::from_utf8_lossy(signature))
            .ok_or_else(|| anyhow::anyhow!("the signature is not base64 or base64url"))?
    } else {
        signature.to_vec()
    };
    Ok(crate::signature::verify(algorithm, &key, data, &signature))
}

/// `r.verify_digest()` of the script frontends: [`crate::digest::verify`]
/// over the `headers` object of a response value and its body `bytes`.
///
/// # Errors
///
/// Like [`crate::http::Response::verify_digest`].
pub fn verify_digest(headers: &Value, bytes: &[u8]) -> Result<()> {
    let headers = headers
        .as_object()
        .map(|h| {
            h.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                .collect()
        })
        .unwrap_or_default();
    crate::digest::verify(&headers, bytes)
}

/// `r.verify_signature()` of the script frontends:
/// [`Response::verify_signature_with_run_keys`] for the callback running on
/// this thread: `signing_keys:`, then the JWKS of `signing_jwks:`, which this
/// waits for when it is the first to need them.
///
/// # Errors
///
/// Fails outside a fixture, hook, test or cleanup, and like
/// [`Response::verify_signature_with_run_keys`].
pub fn verify_signature(response: &Response) -> Result<()> {
    let sync = callback_cx().ok_or_else(|| {
        anyhow::anyhow!("verify_signature works inside a fixture, hook, test or cleanup only")
    })?;
    sync.block_on(response.verify_signature_in(&sync.cx))
}

/// The parts of a response value ([`Response::to_value`]) a signature can
/// cover, as a [`Response`]: status, headers and the request.
///
/// # Errors
///
/// Fails when the value has no readable status or request.
#[cfg(any(feature = "rhai", feature = "js"))]
pub(crate) fn signed_parts(value: &Value) -> Result<Response> {
    let status = value["status"]
        .as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .ok_or_else(|| anyhow::anyhow!("verify_signature: the response has no status"))?;
    let headers = value["headers"]
        .as_object()
        .map(|h| {
            h.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                .collect()
        })
        .unwrap_or_default();
    let request = serde_json::from_value(value["request"].clone())
        .map_err(|e| anyhow::anyhow!("verify_signature: the response's request: {e}"))?;
    Ok(Response {
        status,
        headers,
        body: Value::Null,
        text: String::new(),
        bytes: bytes::Bytes::new(),
        elapsed_ms: 0.0,
        operation: None,
        request,
        trace: None,
    })
}

/// How long [`sleep`] blocks at a time before it looks at the stop flag again.
const SLEEP_SLICE: Duration = Duration::from_millis(50);

/// Blocks this thread for `duration` in slices of about 50 ms, the `sleep` and
/// `eventually` waits of the script frontends. A callback the runner gave up
/// on stops waiting within one slice, so its thread is free for the next test
/// and the cleanups pinned to it.
///
/// # Errors
///
/// Fails with `stopped: this callback timed out` as soon as the script
/// callback running on this thread is cancelled.
pub fn sleep(duration: Duration) -> Result<()> {
    let started = Instant::now();
    loop {
        ensure_running()?;
        let left = duration.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Ok(());
        }

        std::thread::sleep(left.min(SLEEP_SLICE));
    }
}

/// Blocking facade over [`Ctx`] for script engines.
#[derive(Clone)]
pub struct SyncCtx {
    /// The async context this facade forwards to; scripts share its scope and values.
    pub cx: Ctx,
    /// Handle of the runtime that owns `cx`, captured at construction so blocking
    /// calls from worker threads can drive futures on it.
    rt: Handle,
}

impl SyncCtx {
    /// Wraps `cx` for use from a blocking thread.
    ///
    /// # Panics
    ///
    /// Panics when called outside a tokio runtime, because it captures the
    /// current runtime handle.
    #[must_use]
    pub fn new(cx: Ctx) -> Self {
        SyncCtx {
            cx,
            rt: Handle::current(),
        }
    }

    /// Drives `f` to completion on the captured runtime, blocking this thread.
    ///
    /// # Panics
    ///
    /// Panics when called from an async task of the runtime itself; use it only
    /// from `spawn_blocking` or a dedicated worker thread.
    pub fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self.rt.block_on(in_open_step(f))
    }

    /// Begins script step `name` inside the innermost open one, as
    /// [`step`](crate::dsl::step) does: it is logged and timed, and steps,
    /// requests and prompts belong to it until [`SyncCtx::step_end`].
    pub fn step_begin(&self, name: &str) {
        let ids = self.block_on(async { crate::dsl::step_begun(&self.cx, name) });
        STEPS.with(|s| {
            s.borrow_mut().push(OpenStep {
                name: name.to_string(),
                ids,
                started: Instant::now(),
            });
        });
    }

    /// Ends the innermost open script step and records it, failed with
    /// `error` if there is one. Does nothing when no step is open.
    pub fn step_end(&self, error: Option<String>) {
        if let Some(open) = STEPS.with(|s| s.borrow_mut().pop()) {
            crate::dsl::step_ended(&self.cx, &open.name, open.ids, open.started, error);
        }
    }

    /// Runs `work` as script step `name`, as [`step`](crate::dsl::step).
    ///
    /// # Errors
    ///
    /// Returns the error of `work`, with the step name added as context.
    pub fn step<T>(&self, name: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.step_begin(name);
        let result = work();
        self.step_end(result.as_ref().err().map(|e| format!("{e:#}")));
        result.with_context(|| format!("step '{name}' failed"))
    }

    /// Runs `work` as script step `name` that a person can run again after
    /// it failed, as [`step_retry`](crate::dsl::step_retry).
    ///
    /// # Errors
    ///
    /// Returns the error of the last attempt, with the person's verdict
    /// added when they did not retry.
    pub fn step_retry<T>(&self, name: &str, mut work: impl FnMut() -> Result<T>) -> Result<T> {
        let mut attempt = 1;
        loop {
            let error = match self.step(&crate::dsl::attempt_name(name, attempt), &mut work) {
                Ok(value) => return Ok(value),
                Err(e) => e,
            };
            if !self.retry(name, &format!("{error:#}"))? {
                return Err(error);
            }

            attempt += 1;
        }
    }

    /// After step `name` failed with `error`: whether a person wants it run
    /// again. `false` in a run that does not ask, which shows no prompt.
    ///
    /// # Errors
    ///
    /// Fails, with `error` after the person's verdict, when they fail, skip
    /// or abort, or when the prompt fails.
    pub fn retry(&self, name: &str, error: &str) -> Result<bool> {
        if !self.cx.asks() {
            return Ok(false);
        }

        // The prompt names the step it asks about, which has ended by now.
        STEPS.with(|s| {
            s.borrow_mut().push(OpenStep {
                name: name.to_string(),
                ids: None,
                started: Instant::now(),
            });
        });
        let asked = self.ask(crate::prompt::PromptKind::Retry, error, None);
        STEPS.with(|s| s.borrow_mut().pop());
        asked
            .map(|_| true)
            .map_err(|verdict| anyhow::anyhow!("{verdict:#}: {error}"))
    }

    /// `cx.pause` / `cx.confirm` / `cx.ask` / `cx.ask_secret` of the scripts
    /// ([`Ctx::prompt`]), with options `{ timeout_ms }` (`timeoutMs` is an
    /// alias). Returns the typed answer of an ask, an empty string
    /// otherwise. The prompt runs on the runtime; this thread only waits for
    /// it and gives up as soon as the callback is stopped, so it never reads
    /// stdin itself.
    ///
    /// # Errors
    ///
    /// Fails like [`Ctx::prompt`], on an unknown option or a `timeout_ms`
    /// that is not a non-negative integer, and when the callback is stopped.
    pub fn prompt(
        &self,
        kind: crate::prompt::PromptKind,
        message: &str,
        opts: &Value,
    ) -> Result<String> {
        let mut timeout = None;
        for (key, value) in opts.as_object().into_iter().flatten() {
            match key.as_str() {
                "timeout_ms" | "timeoutMs" => {
                    let ms = value.as_u64().ok_or_else(|| {
                        anyhow::anyhow!("`timeout_ms` must be a positive integer")
                    })?;
                    timeout = Some(Duration::from_millis(ms));
                }
                other => bail!("{kind}: unknown option '{other}' (timeout_ms)"),
            }
        }

        self.ask(kind, message, timeout)
    }

    /// Asks a person through [`Ctx::prompt`], on the runtime, inside the
    /// innermost open script step. This thread only waits for the answer and
    /// gives up as soon as the callback is stopped.
    fn ask(
        &self,
        kind: crate::prompt::PromptKind,
        message: &str,
        timeout: Option<Duration>,
    ) -> Result<String> {
        let (cx, message) = (self.cx.clone(), message.to_string());
        let task = self.rt.spawn(in_open_step(async move {
            cx.prompt(kind, message, timeout).await
        }));
        loop {
            if cancelled() {
                task.abort();
            }

            ensure_running()?;
            if task.is_finished() {
                return self.rt.block_on(task)?;
            }

            std::thread::sleep(SLEEP_SLICE);
        }
    }

    /// Looks `key` up through the scope chain; a missing key reads as JSON `null`.
    #[must_use]
    pub fn get(&self, key: &str) -> Value {
        self.cx.get(key).unwrap_or(Value::Null)
    }

    /// Stores `value` under `key` in the current scope.
    ///
    /// # Errors
    ///
    /// Fails when the value cannot be represented as JSON.
    pub fn set(&self, key: &str, value: Value) -> Result<()> {
        self.cx.set(key, value)
    }

    /// Reads a `--var` override or, failing that, a process environment variable.
    ///
    /// # Errors
    ///
    /// Fails when the variable is set in neither place.
    pub fn env(&self, key: &str) -> Result<String> {
        self.cx.env(key)
    }

    /// Like [`SyncCtx::env`], but yields `None` for an unset variable.
    #[must_use]
    pub fn env_opt(&self, key: &str) -> Option<String> {
        self.cx.env_opt(key)
    }

    /// Adds a default header to every request from the current scope and its
    /// children that goes to a configured service or the base URL. Requests
    /// to other hosts do not carry it.
    pub fn header(&self, name: &str, value: &str) {
        self.cx.default_header(name, value);
    }

    /// Appends `msg` to the current test's log.
    pub fn log(&self, msg: &str) {
        self.cx.log(msg);
    }

    /// Virtual-user index under load; `Some(0)` in functional runs.
    #[must_use]
    pub fn vu(&self) -> Option<usize> {
        self.cx.vu()
    }

    /// The current test's trace context as a value (`trace_id`, `sampled`, ...).
    #[must_use]
    pub fn trace(&self) -> Value {
        serde_json::to_value(self.cx.trace()).unwrap_or(Value::Null)
    }

    /// `Authorization: Bearer <token>` for the rest of the current scope.
    pub fn bearer(&self, token: &str) {
        self.cx.bearer(token);
    }

    /// The current TOTP code for the base32 `secret`; `opts` holds
    /// [`crate::totp::Options`] (`null` for the defaults). The secret is
    /// registered with the run's redactor. The code is not: it is short, and
    /// worthless once used.
    ///
    /// # Errors
    ///
    /// Fails when `opts` has an unknown or malformed option, and like
    /// [`crate::totp::code`].
    pub fn totp(&self, secret: &str, opts: Value) -> Result<String> {
        self.cx.config().redactor.secret(secret);
        let options = if opts.is_null() {
            crate::totp::Options::default()
        } else {
            serde_json::from_value(opts)
                .map_err(|e| anyhow::anyhow!("invalid TOTP options: {e}"))?
        };
        crate::totp::code(secret, &options)
    }

    /// The current TOTP code for an `otpauth://totp/…` enrollment URI, whose
    /// secret is registered with the run's redactor.
    ///
    /// # Errors
    ///
    /// Like [`crate::totp::from_uri`] and [`crate::totp::code`].
    pub fn totp_uri(&self, uri: &str) -> Result<String> {
        let (secret, options) = crate::totp::from_uri(uri)?;
        self.cx.config().redactor.secret(&secret);
        crate::totp::code(&secret, &options)
    }

    /// HTTP Basic credentials for the rest of the current scope.
    pub fn basic(&self, username: &str, password: &str) {
        self.cx.basic(username, password);
    }

    /// Scope auth from a value (`{ type: "login", service, username, password }`, ...).
    ///
    /// # Errors
    ///
    /// Fails when `auth` does not deserialize into an [`crate::auth::Auth`].
    pub fn auth(&self, auth: Value) -> Result<()> {
        self.cx
            .auth(serde_json::from_value(auth).map_err(|e| anyhow::anyhow!("invalid auth: {e}"))?);
        Ok(())
    }

    /// Raw request; returns the response, which scripts receive as a value
    /// ([`Response::to_value`]) plus its body bytes.
    ///
    /// A `null` `opts` means "no options".
    ///
    /// # Errors
    ///
    /// Fails on invalid options, transport errors and failed response checks.
    pub fn http(&self, method: &str, path: &str, opts: Value) -> Result<Response> {
        ensure_running()?;
        let opts = if opts.is_null() {
            Value::Object(serde_json::Map::default())
        } else {
            opts
        };

        self.block_on(self.cx.request_value(method, path, opts))
    }

    /// Contract call by operationId; returns the response like [`Self::http`].
    ///
    /// A `null` `opts` means "no options".
    ///
    /// # Errors
    ///
    /// Fails on an unknown contract or operation, invalid options, transport
    /// errors and responses that break the contract.
    pub fn call(&self, contract: &str, op: &str, opts: Value) -> Result<Response> {
        ensure_running()?;
        let opts = if opts.is_null() {
            Value::Object(serde_json::Map::default())
        } else {
            opts
        };

        self.block_on(self.cx.call_value(contract, op, opts))
    }
}

/// Wraps a blocking callback into an async [`CtxFn`] that runs on the blocking pool.
///
/// A blocking thread cannot be aborted. When the runner gives up on the
/// callback (timeout), requests it makes from then on fail (and a Rhai script
/// is terminated), so it ends instead of going on behind the cleanups.
///
/// The blocking thread also carries the callback's [`Ctx`] (see
/// [`with_cancel`]), so helpers that take no `cx` reach the run: [`hmac()`]
/// registers its key with the run's redactor, and [`verify_signature()`] reads
/// the run's signing keys.
pub fn blocking_fn<T, F>(f: F) -> CtxFn<T>
where
    T: Send + 'static,
    F: Fn(SyncCtx) -> Result<T> + Send + Sync + 'static,
{
    let f = Arc::new(f);
    Arc::new(move |cx: Ctx| -> BoxFut<T> {
        let f = f.clone();
        Box::pin(async move {
            let sync = SyncCtx::new(cx);
            let stop = Arc::new(AtomicBool::new(false));
            let _stop_on_drop = CancelOnDrop(stop.clone());
            let callback = sync.clone();
            tokio::task::spawn_blocking(move || with_cancel(stop, callback, || f(sync))).await?
        })
    })
}

/// Options for loading script suites.
#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// Number of independent JS runtimes (one per VU under load).
    pub js_workers: usize,
    /// Cucumber tag expression for `.feature` files (`@smoke and not @slow`).
    /// Other frontends ignore it.
    pub tags: Option<String>,
}

impl Default for LoadOptions {
    fn default() -> Self {
        LoadOptions {
            js_workers: 1,
            tags: None,
        }
    }
}

/// Loads suites from a script file, picking the frontend by extension.
///
/// `.rhai` goes to the Rhai frontend, `.js`/`.mjs` to the JS frontend and
/// `.feature` to the Gherkin frontend, each only when its feature is enabled.
///
/// # Errors
///
/// Fails when the file has no extension, no enabled frontend handles it, or the
/// frontend fails to read or evaluate the script.
#[cfg_attr(
    not(any(feature = "js", feature = "cucumber")),
    expect(
        unused_variables,
        reason = "`opts` only configures the JS and Gherkin frontends"
    )
)]
pub fn load_suites(path: &Path, opts: &LoadOptions) -> Result<Vec<Suite>> {
    match path.extension().and_then(|e| e.to_str()) {
        #[cfg(feature = "rhai")]
        Some("rhai") => rhai::load(path),
        #[cfg(feature = "js")]
        Some("js" | "mjs") => js::load(path, opts.js_workers),
        #[cfg(feature = "cucumber")]
        Some("feature") => crate::cucumber::load(
            path,
            &crate::cucumber::FeatureOptions {
                tags: opts.tags.clone(),
            },
        ),
        Some(ext) => bail!(
            "no frontend for '.{ext}' files (enabled: {})",
            enabled_frontends()
        ),
        None => bail!("cannot tell the script language of {}", path.display()),
    }
}

/// Whether [`load_suites`] has a frontend in this build for `path`'s
/// extension (`.rhai`, `.js`/`.mjs`, `.feature`).
#[must_use]
pub fn is_suite_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    (cfg!(feature = "rhai") && ext == "rhai")
        || (cfg!(feature = "js") && matches!(ext, "js" | "mjs"))
        || (cfg!(feature = "cucumber") && ext == "feature")
}

/// Human-readable list of the script extensions compiled into this build.
#[must_use]
pub fn enabled_frontends() -> String {
    let on: Vec<&str> = [
        (cfg!(feature = "rhai"), ".rhai"),
        (cfg!(feature = "js"), ".js"),
        (cfg!(feature = "cucumber"), ".feature"),
    ]
    .into_iter()
    .filter_map(|(on, ext)| on.then_some(ext))
    .collect();
    if on.is_empty() {
        "none".into()
    } else {
        on.join(", ")
    }
}

/// Resolves a path named in a script against the script's directory `base`.
///
/// Absolute paths are returned unchanged.
#[cfg(any(feature = "rhai", feature = "js", feature = "cucumber"))]
pub(crate) fn resolve_relative(base: &Path, p: &str) -> std::path::PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// Applies language-neutral test options `{ parallel, serial, resources, timeout_ms, tags, interactive }`.
///
/// A non-object `v` is ignored. `timeoutMs` and `resource` are accepted as aliases.
///
/// # Errors
///
/// Fails on an unknown key, a `parallel`, `serial` or `interactive` that is
/// not a boolean, a `resources` value that is neither a string nor a list of
/// strings, `tags` that are not a list of strings, a `timeout_ms` that is not
/// a non-negative integer, or a test that is both `parallel` and `serial`, or
/// both `parallel` and `interactive`.
#[cfg(any(feature = "rhai", feature = "js"))]
pub(crate) fn apply_test_opts(opts: &mut crate::suite::TestOpts, v: &Value) -> Result<()> {
    use crate::suite::Concurrency;
    let Some(o) = v.as_object() else {
        return Ok(());
    };

    let (mut parallel, mut serial) = (false, false);
    for (k, val) in o {
        match k.as_str() {
            "parallel" => parallel = bool_opt(k, val)?,
            "serial" => serial = bool_opt(k, val)?,
            "resources" | "resource" => match val {
                Value::String(s) => opts.resources.push(s.clone()),
                Value::Array(a) => opts.resources.extend(strings_opt("resources", a)?),
                _ => bail!("`resources` must be a string or a list of strings"),
            },
            "timeout_ms" | "timeoutMs" => {
                let ms = val
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("`timeout_ms` must be a positive integer"))?;
                opts.timeout = Some(std::time::Duration::from_millis(ms));
            }
            "tags" => match val {
                Value::Array(a) => opts.tags.extend(strings_opt("tags", a)?),
                _ => bail!("`tags` must be a list of strings, not {val}"),
            },
            "interactive" => opts.interactive = bool_opt(k, val)?,
            other => bail!(
                "unknown test option '{other}' (parallel, serial, resources, timeout_ms, tags, interactive, setup, teardown)"
            ),
        }
    }

    if parallel && serial {
        bail!("a test is either `parallel` or `serial`, not both");
    }

    if parallel {
        opts.concurrency = Concurrency::Parallel;
    } else if serial {
        opts.concurrency = Concurrency::Serial;
    }

    if opts.interactive && opts.concurrency == Concurrency::Parallel {
        bail!("an interactive test cannot be `parallel`");
    }

    Ok(())
}

/// The test option `key` as a boolean.
///
/// # Errors
///
/// Fails when `val` is not a boolean.
#[cfg(any(feature = "rhai", feature = "js"))]
fn bool_opt(key: &str, val: &Value) -> Result<bool> {
    val.as_bool()
        .ok_or_else(|| anyhow::anyhow!("`{key}` must be true or false, not {val}"))
}

/// The list test option `key` as strings.
///
/// # Errors
///
/// Fails when an entry is not a string.
#[cfg(any(feature = "rhai", feature = "js"))]
fn strings_opt(key: &str, list: &[Value]) -> Result<Vec<String>> {
    list.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("`{key}` must be a list of strings, not {v}"))
        })
        .collect()
}

#[cfg(all(test, any(feature = "rhai", feature = "js")))]
mod tests {
    use serde_json::json;

    use super::apply_test_opts;
    use crate::suite::TestOpts;

    #[test]
    fn interactive_option() {
        let mut opts = TestOpts::default();
        apply_test_opts(&mut opts, &json!({ "interactive": true, "serial": true })).unwrap();
        assert!(opts.interactive);

        let err = apply_test_opts(
            &mut TestOpts::default(),
            &json!({ "interactive": true, "parallel": true }),
        )
        .unwrap_err();
        assert!(err.to_string().contains("parallel"), "{err}");
    }

    /// Options of the wrong type are errors, not silently ignored.
    #[test]
    fn wrong_option_types_are_errors() {
        for (bad, says) in [
            (json!({ "tags": "smoke" }), "tags"),
            (json!({ "tags": ["smoke", 1] }), "tags"),
            (json!({ "parallel": "yes" }), "parallel"),
            (json!({ "serial": 1 }), "serial"),
            (json!({ "interactive": "no" }), "interactive"),
            (json!({ "resources": ["db", 1] }), "resources"),
            (json!({ "parallel": true, "serial": true }), "either"),
        ] {
            let err = apply_test_opts(&mut TestOpts::default(), &bad)
                .expect_err(&bad.to_string())
                .to_string();
            assert!(err.contains(says), "{bad}: {err}");
        }

        let mut opts = TestOpts::default();
        apply_test_opts(
            &mut opts,
            &json!({ "parallel": false, "serial": true, "tags": ["a"], "resources": ["db"] }),
        )
        .unwrap();
        assert_eq!(opts.tags, ["a"]);
        assert_eq!(opts.resources, ["db"]);
    }
}
