//! JavaScript frontend (`QuickJS` via rquickjs).
//!
//! Scripts are synchronous like k6 scripts: `cx.http(...)` blocks the script
//! and returns the response. Each worker thread owns an independent `QuickJS`
//! runtime that evaluated the whole script ("init code runs per worker"). Under
//! load there is one worker per VU, so VUs run truly in parallel.
//!
//! ```js
//! const s = suite("billing");
//! s.requires(["API_USER", "API_PASS"]);  // skipped, not failed, while one is missing
//! s.contract("billing", "../specs/billing-1.0.yaml", { liveSpec: "/openapi.json" });
//! s.fixture("token", "suite",
//!   (cx) => cx.http("POST", "/auth/token", { form: { user: cx.env("API_USER"), pass: cx.env("API_PASS") } })
//!             .expect(200).body.access_token,
//!   (cx) => cx.http("POST", "/auth/revoke", { bearer: cx.get("token") }));
//! s.test("create invoice", { parallel: true }, (cx) => {
//!   const inv = cx.call("billing", "createInvoice", { json: { amount: 4200, currency: "EUR" } }).expect(201).body;
//!   cx.defer(() => cx.call("billing", "deleteInvoice", { path: { id: inv.id } }).expect(204));
//! });
//! ```

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use rquickjs::context::EvalOptions;
use rquickjs::convert::List;
use rquickjs::{Context, Ctx, Exception, Function, Object, Runtime, TypedArray};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::oneshot;

use super::{SyncCtx, apply_test_opts, resolve_relative};
use crate::context::Scope;
use crate::contract::{Compat, Contract};
use crate::prompt::PromptKind;
use crate::suite::{BoxFut, CtxFn, HookKind, Suite, TestOpts};

/// JS evaluated in every runtime before the user script.
///
/// It defines the `suite(..)` builder, which records definitions in `__suites`
/// and callbacks in `__fns` (their index is the callback id), the `cx` wrapper
/// around the native object from [`install_natives`], `__invoke` (the single
/// entry point Rust calls), and the `assert`/`assertEq`/`console` globals.
/// Closures passed to `cx.defer` live in `__dyn` under ids starting at `1e9`.
const PRELUDE: &str = r#"
"use strict";
const __fns = [];
const __dyn = new Map();
let __nextDyn = 1e9;
const __suites = [];
function __reg(f, what) {
  if (typeof f !== "function") throw new TypeError(`${what}: expected a function, got ${typeof f}`);
  __fns.push(f);
  return __fns.length - 1;
}
globalThis.suite = function (name) {
  const def = { name, contracts: [], fixtures: [], hooks: [], tests: [], requires: [] };
  __suites.push(def);
  const hook = (kind) => (f) => { def.hooks.push({ kind, id: __reg(f, kind) }); return api; };
  const api = {
    requires(vars) {
      if (!Array.isArray(vars) || vars.some((v) => typeof v !== "string" || v === ""))
        throw new TypeError("requires: expected an array of non-empty variable names");
      def.requires.push(...vars);
      return api;
    },
    contract(name, path, opts = {}) {
      def.contracts.push({ name, path, live_spec: opts.liveSpec ?? opts.live_spec ?? null, service: opts.service ?? null, mode: opts.mode ?? null });
      return api;
    },
    fixture(name, scope, setup, teardown) {
      def.fixtures.push({ name, scope, setup: __reg(setup, `fixture ${name}`),
        teardown: teardown === undefined ? null : __reg(teardown, `fixture ${name} teardown`) });
      return api;
    },
    test(name, a, b) {
      const [opts, body] = typeof a === "function" ? [{}, a] : [a ?? {}, b];
      const { setup, teardown, ...rest } = opts;
      def.tests.push({ name, id: __reg(body, `test ${name}`), opts: rest,
        setup: setup === undefined ? null : __reg(setup, `test ${name} setup`),
        teardown: teardown === undefined ? null : __reg(teardown, `test ${name} teardown`) });
      return api;
    },
    setup: hook("before_all"), teardown: hook("after_all"),
    beforeAll: hook("before_all"), afterAll: hook("after_all"),
    beforeEach: hook("before_each"), afterEach: hook("after_each"),
  };
  return api;
};
function __resp([json, bytes]) {
  const r = JSON.parse(json);
  // Not enumerable, so JSON.stringify (cx.set, assertEq, return values) skips it.
  Object.defineProperty(r, "bytes", { value: bytes, enumerable: false });
  r.verifyDigest = () => __verifyDigest(JSON.stringify(r.headers), __latin1(bytes));
  r.verifySignature = () => __verifySignature(JSON.stringify({ status: r.status, headers: r.headers, request: r.request }));
  r.expect = function (status, message) {
    if (r.status !== status) throw new Error(`${message == null ? "" : message + ": "}expected status ${status}, got ${r.status}: ${String(r.text).slice(0, 300)}`);
    return r;
  };
  return r;
}
// A named step: logged, timed and reported; returns what `f` returns.
function __step(n, name, f) {
  if (typeof f !== "function") throw new TypeError("step: expected a function");
  n.stepBegin(name);
  let r;
  try { r = f(); } catch (e) {
    const message = e?.message ?? e;
    n.stepEnd(String(message));
    throw new Error(`step '${name}' failed: ${message}`, { cause: e });
  }
  n.stepEnd(null);
  return r;
}
function __cx(n) {
  return {
    get: (k) => JSON.parse(n.get(k)),
    set: (k, v) => n.set(k, JSON.stringify(v === undefined ? null : v)),
    env: (k, dflt) => (dflt === undefined ? n.env(k) : n.envOpt(k) ?? (dflt === null ? null : String(dflt))),
    header: (k, v) => n.header(k, String(v)),
    log: (...a) => n.log(a.map((x) => (typeof x === "string" ? x : JSON.stringify(x))).join(" ")),
    vu: () => n.vu(),
    trace: () => JSON.parse(n.trace()),
    bearer: (t) => n.bearer(String(t)),
    basic: (u, p) => n.basic(String(u), String(p)),
    totp: (secret, opts) => n.totp(String(secret), JSON.stringify(opts ?? null)),
    totpUri: (uri) => n.totpUri(String(uri)),
    pause: (m, o) => { n.prompt("pause", String(m), JSON.stringify(o ?? {})); },
    confirm: (m, o) => { n.prompt("confirm", String(m), JSON.stringify(o ?? {})); },
    ask: (m, o) => n.prompt("ask", String(m), JSON.stringify(o ?? {})),
    askSecret: (m, o) => n.prompt("ask_secret", String(m), JSON.stringify(o ?? {})),
    step: (name, f) => __step(n, String(name), f),
    stepRetry: (name, f) => {
      for (let attempt = 1; ; attempt++) {
        try { return __step(n, attempt === 1 ? String(name) : `${name} (attempt ${attempt})`, f); } catch (e) {
          if (!n.retry(String(name), String(e?.message ?? e))) throw e;
        }
      }
    },
    auth: (a) => n.auth(JSON.stringify(a)),
    http: (m, p, o) => __resp(n.http(m, p, JSON.stringify(o ?? {}))),
    call: (c, op, o) => __resp(n.call(c, op, JSON.stringify(o ?? {}))),
    op: (c, op, o) => __resp(n.call(c, op, JSON.stringify(o ?? {}))),
    sleep: (ms) => __sleep(Number(ms)),
    defer: (f) => { if (typeof f !== "function") throw new TypeError("defer: expected a function"); const id = __nextDyn++; __dyn.set(id, f); n.defer(id); },
  };
}
globalThis.__invoke = function (id, n) {
  let f;
  if (id >= 1e9) { f = __dyn.get(id); __dyn.delete(id); } else { f = __fns[id]; }
  const r = f(__cx(n));
  return JSON.stringify(r === undefined ? null : r);
};
globalThis.assert = (c, m) => { if (!c) throw new Error(m ?? "assertion failed"); };
// Compares as JSON values: objects by their members in any order, arrays in order.
const __canon = (v) => JSON.stringify(v, (_, x) => (x && typeof x === "object" && !Array.isArray(x)
  ? Object.fromEntries(Object.entries(x).sort(([k], [l]) => (k < l ? -1 : k > l ? 1 : 0)))
  : x));
globalThis.assertEq = (a, b, m) => {
  if (__canon(a) !== __canon(b)) {
    throw new Error(`${m ?? "assertEq failed"}: ${JSON.stringify(a)} !== ${JSON.stringify(b)}`);
  }
};
globalThis.unique = (prefix) => __unique(String(prefix));
globalThis.uniqueEmail = (prefix) => `${__unique(String(prefix))}@example.test`;
globalThis.sleep = (ms) => __sleep(Number(ms));
// Bytes cross into native code as a string of char codes 0-255: QuickJS gives
// native code no safe view of a Uint8Array.
const __latin1 = (b) => {
  let s = "";
  for (let i = 0; i < b.length; i += 8192) s += String.fromCharCode.apply(null, b.subarray(i, i + 8192));
  return s;
};
const __bytes = (x, what) => {
  if (typeof x === "string") return [x, false];
  if (x instanceof Uint8Array) return [__latin1(x), true];
  throw new TypeError(`${what} must be a string or a Uint8Array`);
};
globalThis.hash = (alg, data) => __hash(String(alg), ...__bytes(data, "hash: data"));
globalThis.hmac = (alg, key, data) => __hmac(String(alg), ...__bytes(key, "hmac: key"), ...__bytes(data, "hmac: data"));
globalThis.hex = (b) => __hex(...__bytes(b, "hex"));
globalThis.base64 = (b) => __base64(...__bytes(b, "base64"));
globalThis.base64url = (b) => __base64url(...__bytes(b, "base64url"));
globalThis.verify = (alg, key, data, sig) => {
  const [k, kb] = __bytes(key, "verify: key"), [d, db] = __bytes(data, "verify: data"), [s, sb] = __bytes(sig, "verify: signature");
  return __verify(String(alg), k, d, s, (kb ? 1 : 0) | (db ? 2 : 0) | (sb ? 4 : 0));
};
globalThis.sign = (alg, key, data) => __sign(String(alg), ...__bytes(key, "sign: key"), ...__bytes(data, "sign: data"));
globalThis.eventually = (f, opts) => {
  if (typeof f !== "function") throw new TypeError("eventually: expected a function");
  const unknown = Object.keys(opts ?? {}).find((k) => !["timeout_ms", "interval_ms", "timeoutMs", "intervalMs"].includes(k));
  if (unknown !== undefined) throw new TypeError(`eventually: unknown option '${unknown}' (timeout_ms, interval_ms)`);
  const timeout = opts?.timeout_ms ?? opts?.timeoutMs ?? 10000, fixed = opts?.interval_ms ?? opts?.intervalMs;
  const started = Date.now();
  let delay = fixed ?? 50;
  for (let attempts = 1; ; attempts++) {
    try { return f(); } catch (e) {
      const elapsed = Date.now() - started;
      if (elapsed + delay > timeout) {
        throw new Error(`still failing after ${attempts} attempts in ${(elapsed / 1000).toFixed(1)}s: ${e?.message ?? e}`, { cause: e });
      }
    }
    __sleep(delay);
    if (fixed === undefined) delay = Math.min(delay * 1.5, 1000);
  }
};
globalThis.console = { log: (...a) => __print(a.map((x) => (typeof x === "string" ? x : JSON.stringify(x))).join(" ")) };
"#;

/// One callback invocation sent to a worker thread.
struct Job {
    /// Index into the prelude's `__fns`, or a `cx.defer` id (`>= 1e9`) into `__dyn`.
    id: u64,
    /// Context the callback receives as `cx`.
    sync: SyncCtx,
    /// Receives the callback's JSON result, or the error it threw.
    reply: oneshot::Sender<Result<Value>>,
    /// Set when the runner gave up on the callback (timeout).
    stop: Arc<AtomicBool>,
}

/// A pool of `QuickJS` runtimes that all evaluated the same script.
struct Pool {
    /// Job queue per worker; index `w` feeds the thread named `apitest-js-{w}`.
    senders: Vec<mpsc::Sender<Job>>,
    /// Jobs queued or running per worker, used to pick the least busy one.
    in_flight: Vec<AtomicUsize>,
}

impl Pool {
    /// Picks the least busy worker (ties → the VU's "home" worker).
    fn pick(&self, vu: Option<usize>) -> usize {
        let n = self.senders.len();
        let home = vu.unwrap_or(0) % n;
        (0..n)
            .map(|k| (home + k) % n)
            .min_by_key(|&w| self.in_flight[w].load(Ordering::Relaxed))
            .unwrap_or(0)
    }
}

/// Counts a job on its worker until dropped, also when the job's future is
/// dropped on a timeout.
struct InFlight<'a>(&'a AtomicUsize);

impl<'a> InFlight<'a> {
    /// Counts one more job on `counter`.
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        InFlight(counter)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Async dispatch of function `id` to a worker (fixed, or picked per call).
fn dispatch(pool: &Arc<Pool>, id: u64, fixed: Option<usize>) -> CtxFn<Value> {
    let pool = pool.clone();
    Arc::new(move |cx| -> BoxFut<Value> {
        let pool = pool.clone();
        Box::pin(async move {
            let w = fixed.unwrap_or_else(|| pool.pick(cx.vu()));
            let (tx, rx) = oneshot::channel();
            let _in_flight = InFlight::enter(&pool.in_flight[w]);
            let stop = Arc::new(AtomicBool::new(false));
            let _stop_on_drop = super::CancelOnDrop(stop.clone());
            let sent = pool.senders[w].send(Job {
                id,
                sync: SyncCtx::new(cx),
                reply: tx,
                stop,
            });
            match sent {
                Ok(()) => rx
                    .await
                    .map_err(|_| anyhow!("JS worker {w} stopped"))
                    .and_then(|r| r),
                Err(_) => Err(anyhow!("JS worker {w} is gone")),
            }
        })
    })
}

/// Drops the JSON result of `f`, for hooks, teardowns and test bodies.
fn unit(f: CtxFn<Value>) -> CtxFn<()> {
    Arc::new(move |cx| -> BoxFut<()> {
        let fut = f(cx);
        Box::pin(async move { fut.await.map(|_| ()) })
    })
}

/// Converts a `QuickJS` error into an [`anyhow::Error`].
///
/// For a thrown exception this takes the pending exception from `ctx` and keeps
/// its message and stack; thrown non-`Error` values are reported as JSON.
fn js_error(ctx: &Ctx<'_>, e: &rquickjs::Error) -> anyhow::Error {
    if matches!(e, rquickjs::Error::Exception) {
        let v = ctx.catch();
        if let Some(ex) = v.as_exception() {
            let msg = ex.message().unwrap_or_default();
            let stack = suite_frames(&ex.stack().unwrap_or_default());
            return if stack.is_empty() {
                anyhow!("{msg}")
            } else {
                anyhow!("{msg}\n{stack}")
            };
        }

        let s: Option<String> = ctx
            .json_stringify(v)
            .ok()
            .flatten()
            .and_then(|s| s.to_string().ok());
        return anyhow!("uncaught: {}", s.unwrap_or_else(|| "<value>".into()));
    }

    anyhow!("{e}")
}

/// The file name the prelude is evaluated under; frames in it are apitest's
/// own and are left out of reported stacks.
const PRELUDE_NAME: &str = "apitest:prelude";

/// The frames of a `QuickJS` stack that lie in the suite file: frames of the
/// prelude and of native functions are dropped, so the first line is the
/// suite's own call site and not the helper that carried the call.
fn suite_frames(stack: &str) -> String {
    stack
        .lines()
        .filter(|frame| {
            // Judge the location only (`at f (file:1:2)` or `at file:1:2`), so
            // a suite path or function name that mentions the prelude stays.
            let frame = frame.trim();
            let location = frame
                .strip_suffix(')')
                .and_then(|f| f.rsplit_once(" ("))
                .map_or_else(|| frame.strip_prefix("at ").unwrap_or(frame), |(_, l)| l);
            location != "native" && !location.starts_with(PRELUDE_NAME)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Evaluation options that name the evaluated source `name` in stack frames.
fn named(name: &str) -> EvalOptions {
    let mut options = EvalOptions::default();
    options.filename = Some(name.to_string());
    options
}

/// Throws `e` (with its cause chain) as a JS exception from a native function.
fn throw(ctx: &Ctx<'_>, e: &anyhow::Error) -> rquickjs::Error {
    Exception::throw_message(ctx, &format!("{e:#}"))
}

/// Parses a JSON string handed over by the prelude, throwing on malformed input.
fn parse_json(ctx: &Ctx<'_>, json: &str) -> rquickjs::Result<Value> {
    serde_json::from_str(json).map_err(|e| throw(ctx, &e.into()))
}

/// Fills the native object `n` that the prelude's `__cx(n)` wraps into `cx`.
///
/// Values cross as JSON strings. `worker` is the index of the calling worker,
/// so deferred closures run on the runtime that owns them.
///
/// # Errors
///
/// Fails when `QuickJS` cannot allocate a function or set a property.
fn install_natives<'js>(
    ctx: &Ctx<'js>,
    n: &Object<'js>,
    sync: &SyncCtx,
    pool: &Weak<Pool>,
    worker: usize,
) -> rquickjs::Result<()> {
    install_state_natives(ctx, n, sync)?;
    install_scope_natives(ctx, n, sync)?;
    install_request_natives(ctx, n, sync)?;
    install_defer_native(ctx, n, sync, pool, worker)
}

/// Installs the scope-value and variable accessors: `get`, `set`, `env`, `envOpt`.
fn install_state_natives<'js>(
    ctx: &Ctx<'js>,
    n: &Object<'js>,
    sync: &SyncCtx,
) -> rquickjs::Result<()> {
    let s = sync.clone();
    n.set(
        "get",
        Function::new(ctx.clone(), move |k: String| -> String {
            s.get(&k).to_string()
        })?,
    )?;

    let s = sync.clone();
    n.set(
        "set",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, k: String, v: String| -> rquickjs::Result<()> {
                let v = parse_json(&ctx, &v)?;
                s.set(&k, v).map_err(|e| throw(&ctx, &e))
            },
        )?,
    )?;

    let s = sync.clone();
    n.set(
        "env",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, k: String| -> rquickjs::Result<String> {
                s.env(&k).map_err(|e| throw(&ctx, &e))
            },
        )?,
    )?;

    let s = sync.clone();
    n.set(
        "envOpt",
        Function::new(ctx.clone(), move |k: String| -> Option<String> {
            s.env_opt(&k)
        })?,
    )
}

/// Installs the scope-wide settings and diagnostics: `header`, `log`, `vu`,
/// `trace`, `bearer`, `basic`, `auth`.
fn install_scope_natives<'js>(
    ctx: &Ctx<'js>,
    n: &Object<'js>,
    sync: &SyncCtx,
) -> rquickjs::Result<()> {
    let s = sync.clone();
    n.set(
        "header",
        Function::new(ctx.clone(), move |k: String, v: String| s.header(&k, &v))?,
    )?;

    let s = sync.clone();
    n.set(
        "log",
        Function::new(ctx.clone(), move |m: String| s.log(&m))?,
    )?;

    let s = sync.clone();
    n.set(
        "vu",
        Function::new(ctx.clone(), move || -> i32 {
            s.vu().map_or(-1, |v| i32::try_from(v).unwrap_or(i32::MAX))
        })?,
    )?;

    let s = sync.clone();
    n.set(
        "trace",
        Function::new(ctx.clone(), move || -> String { s.trace().to_string() })?,
    )?;

    let s = sync.clone();
    n.set(
        "bearer",
        Function::new(ctx.clone(), move |t: String| s.bearer(&t))?,
    )?;

    let s = sync.clone();
    n.set(
        "basic",
        Function::new(ctx.clone(), move |u: String, p: String| s.basic(&u, &p))?,
    )?;

    install_totp_natives(ctx, n, sync)?;
    install_prompt_native(ctx, n, sync)?;
    install_step_natives(ctx, n, sync)?;

    let s = sync.clone();
    n.set(
        "auth",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, a: String| -> rquickjs::Result<()> {
                let v = parse_json(&ctx, &a)?;
                s.auth(v).map_err(|e| throw(&ctx, &e))
            },
        )?,
    )
}

/// Installs `prompt(kind, message, opts)` behind `pause`, `confirm`, `ask`
/// and `askSecret`; `kind` is the [`PromptKind`]'s name, the result the
/// typed answer of an ask.
fn install_prompt_native<'js>(
    ctx: &Ctx<'js>,
    n: &Object<'js>,
    sync: &SyncCtx,
) -> rquickjs::Result<()> {
    let s = sync.clone();
    n.set(
        "prompt",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, kind: String, m: String, o: String| -> rquickjs::Result<String> {
                let kind = match kind.as_str() {
                    "pause" => PromptKind::Pause,
                    "confirm" => PromptKind::Confirm,
                    "ask" => PromptKind::Ask,
                    "ask_secret" => PromptKind::AskSecret,
                    other => return Err(throw(&ctx, &anyhow::anyhow!("no prompt kind {other}"))),
                };
                let opts = parse_json(&ctx, &o)?;
                s.prompt(kind, &m, &opts).map_err(|e| throw(&ctx, &e))
            },
        )?,
    )
}

/// Installs `stepBegin(name)`, `stepEnd(error | null)` and
/// `retry(name, error)` behind `cx.step` and `cx.stepRetry`; `retry` says
/// whether a person wants the failed step run again.
fn install_step_natives<'js>(
    ctx: &Ctx<'js>,
    n: &Object<'js>,
    sync: &SyncCtx,
) -> rquickjs::Result<()> {
    let s = sync.clone();
    n.set(
        "stepBegin",
        Function::new(ctx.clone(), move |name: String| s.step_begin(&name))?,
    )?;

    let s = sync.clone();
    n.set(
        "stepEnd",
        Function::new(ctx.clone(), move |error: Option<String>| s.step_end(error))?,
    )?;

    let s = sync.clone();
    n.set(
        "retry",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String, error: String| -> rquickjs::Result<bool> {
                s.retry(&name, &error).map_err(|e| throw(&ctx, &e))
            },
        )?,
    )
}

/// Installs `totp` (options as a JSON string) and `totpUri`.
fn install_totp_natives<'js>(
    ctx: &Ctx<'js>,
    n: &Object<'js>,
    sync: &SyncCtx,
) -> rquickjs::Result<()> {
    let s = sync.clone();
    n.set(
        "totp",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, secret: String, opts: String| -> rquickjs::Result<String> {
                let opts = parse_json(&ctx, &opts)?;
                s.totp(&secret, opts).map_err(|e| throw(&ctx, &e))
            },
        )?,
    )?;

    let s = sync.clone();
    n.set(
        "totpUri",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, uri: String| -> rquickjs::Result<String> {
                s.totp_uri(&uri).map_err(|e| throw(&ctx, &e))
            },
        )?,
    )
}

/// A response as it crosses to the prelude: its JSON value and its body bytes.
type Response<'js> = List<(String, TypedArray<'js, u8>)>;

/// `r` as the prelude's `__resp` takes it.
fn response<'js>(ctx: &Ctx<'js>, r: &crate::http::Response) -> rquickjs::Result<Response<'js>> {
    let bytes = TypedArray::new_copy(ctx.clone(), &r.bytes)?;
    Ok(List((r.to_value().to_string(), bytes)))
}

/// The bytes of a `hash`/`hmac`/`hex`/`base64` argument from the prelude's
/// `__bytes`: a string as UTF-8, or (`is_bytes`) a `Uint8Array` as a string
/// of char codes 0 to 255.
fn arg_bytes(s: &str, is_bytes: bool) -> Vec<u8> {
    if is_bytes {
        s.chars().filter_map(|c| u8::try_from(c).ok()).collect()
    } else {
        s.as_bytes().to_vec()
    }
}

/// Installs the natives behind the prelude's `hash`, `hmac`, `hex`, `base64`
/// and `base64url`, then those of [`install_sign_global`].
fn install_digest_globals<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
    let g = ctx.globals();
    g.set(
        "__hash",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             alg: String,
             data: String,
             is_bytes: bool|
             -> rquickjs::Result<TypedArray<'js, u8>> {
                let sum = super::hash(&alg, &arg_bytes(&data, is_bytes))
                    .map_err(|e| throw(&ctx, &e.context("hash")))?;
                TypedArray::<u8>::new(ctx, sum)
            },
        )?,
    )?;
    g.set(
        "__hmac",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             alg: String,
             key: String,
             key_bytes: bool,
             data: String,
             data_bytes: bool|
             -> rquickjs::Result<TypedArray<'js, u8>> {
                let key = arg_bytes(&key, key_bytes);
                let mac = super::hmac(&alg, &key, &arg_bytes(&data, data_bytes))
                    .map_err(|e| throw(&ctx, &e.context("hmac")))?;
                TypedArray::<u8>::new(ctx, mac)
            },
        )?,
    )?;
    g.set(
        "__hex",
        Function::new(ctx.clone(), |b: String, is_bytes: bool| {
            crate::digest::hex(&arg_bytes(&b, is_bytes))
        })?,
    )?;
    g.set(
        "__base64",
        Function::new(ctx.clone(), |b: String, is_bytes: bool| {
            crate::digest::base64(&arg_bytes(&b, is_bytes))
        })?,
    )?;
    g.set(
        "__base64url",
        Function::new(ctx.clone(), |b: String, is_bytes: bool| {
            crate::digest::base64url(&arg_bytes(&b, is_bytes))
        })?,
    )?;
    install_sign_global(ctx)
}

/// Installs the natives behind the prelude's `sign` and `verify`.
fn install_sign_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
    ctx.globals().set(
        "__verify",
        Function::new(
            ctx.clone(),
            // Which arguments are bytes, as bits (key 1, data 2, signature 4):
            // natives take at most seven arguments.
            |ctx: Ctx<'js>,
             alg: String,
             key: String,
             data: String,
             sig: String,
             bytes: u8|
             -> rquickjs::Result<bool> {
                let (key_bytes, data_bytes, sig_bytes) =
                    (bytes & 1 != 0, bytes & 2 != 0, bytes & 4 != 0);
                super::verify(
                    &alg,
                    &arg_bytes(&key, key_bytes),
                    !key_bytes,
                    &arg_bytes(&data, data_bytes),
                    &arg_bytes(&sig, sig_bytes),
                    !sig_bytes,
                )
                .map_err(|e| throw(&ctx, &e.context("verify")))
            },
        )?,
    )?;
    ctx.globals().set(
        "__sign",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             alg: String,
             key: String,
             key_bytes: bool,
             data: String,
             data_bytes: bool|
             -> rquickjs::Result<TypedArray<'js, u8>> {
                let key = arg_bytes(&key, key_bytes);
                let sig = super::sign(&alg, &key, !key_bytes, &arg_bytes(&data, data_bytes))
                    .map_err(|e| throw(&ctx, &e.context("sign")))?;
                TypedArray::<u8>::new(ctx, sig)
            },
        )?,
    )
}

/// Installs the natives behind the prelude's `response.verifyDigest()` and
/// `response.verifySignature()`.
fn install_verify_globals(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    let g = ctx.globals();
    g.set(
        "__verifyDigest",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'_>, headers: String, bytes: String| {
                let headers = parse_json(&ctx, &headers)?;
                super::verify_digest(&headers, &arg_bytes(&bytes, true))
                    .map_err(|e| throw(&ctx, &e))
            },
        )?,
    )?;
    g.set(
        "__verifySignature",
        Function::new(ctx.clone(), |ctx: Ctx<'_>, parts: String| {
            let parts = parse_json(&ctx, &parts)?;
            super::signed_parts(&parts)
                .and_then(|r| super::verify_signature(&r))
                .map_err(|e| throw(&ctx, &e))
        })?,
    )
}

/// Installs the blocking request functions `http` and `call`; both return the
/// response as `[JSON string, Uint8Array of the body]` for the prelude's
/// `__resp`.
fn install_request_natives<'js>(
    ctx: &Ctx<'js>,
    n: &Object<'js>,
    sync: &SyncCtx,
) -> rquickjs::Result<()> {
    let s = sync.clone();
    n.set(
        "http",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  m: String,
                  p: String,
                  o: String|
                  -> rquickjs::Result<Response<'js>> {
                let o = parse_json(&ctx, &o)?;
                s.http(&m, &p, o)
                    .map_err(|e| throw(&ctx, &e))
                    .and_then(|r| response(&ctx, &r))
            },
        )?,
    )?;

    let s = sync.clone();
    n.set(
        "call",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  c: String,
                  op: String,
                  o: String|
                  -> rquickjs::Result<Response<'js>> {
                let o = parse_json(&ctx, &o)?;
                s.call(&c, &op, o)
                    .map_err(|e| throw(&ctx, &e))
                    .and_then(|r| response(&ctx, &r))
            },
        )?,
    )
}

/// Installs `defer(id)`, which registers the closure stored under `id` in
/// `__dyn` as a cleanup of the current scope, pinned to `worker`.
fn install_defer_native<'js>(
    ctx: &Ctx<'js>,
    n: &Object<'js>,
    sync: &SyncCtx,
    pool: &Weak<Pool>,
    worker: usize,
) -> rquickjs::Result<()> {
    let s = sync.clone();
    let weak = pool.clone();
    n.set(
        "defer",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, id: f64| -> rquickjs::Result<()> {
                let pool = weak
                    .upgrade()
                    .ok_or_else(|| throw(&ctx, &anyhow!("JS pool is shutting down")))?;
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "JS numbers are f64; defer ids are non-negative integers below 2^53 issued by the prelude"
                )]
                let id = id as u64;

                // The closure lives in *this* runtime, so the cleanup must run on this worker.
                let f = unit(dispatch(&pool, id, Some(worker)));
                s.cx.defer_boxed("js defer", Box::new(move |c| f(c)));
                Ok(())
            },
        )?,
    )
}

/// Body of worker thread `idx`: builds a runtime, evaluates the prelude and
/// `src` (named `name` in stack frames), reports the result on `init`, then serves jobs from `rx` until the
/// pool drops its sender.
///
/// Only worker 0 reports the suite definitions; the others report `None` so the
/// loader parses them once.
fn worker_main(
    idx: usize,
    src: &str,
    name: &str,
    pool: &Weak<Pool>,
    rx: &mpsc::Receiver<Job>,
    init: &mpsc::Sender<Result<Option<String>>>,
) {
    let setup = || -> Result<(Runtime, Context)> {
        let rt = Runtime::new()?;
        let ctx = Context::full(&rt)?;
        Ok((rt, ctx))
    };
    let (rt, context) = match setup() {
        Ok(v) => v,
        Err(e) => {
            let _ = init.send(Err(e));
            return;
        }
    };

    let defs = evaluate_script(&context, src, name);
    let ok = defs.is_ok();
    let _ = init.send(defs.map(|d| (idx == 0).then_some(d)));
    if !ok {
        return;
    }

    // A callback the runner gave up on (timeout) is interrupted, loops included.
    rt.set_interrupt_handler(Some(Box::new(super::cancelled)));
    while let Ok(job) = rx.recv() {
        // Given up on while it waited in the queue: nobody reads the reply.
        if job.stop.load(Ordering::Relaxed) {
            continue;
        }

        let result = super::with_cancel(job.stop.clone(), job.sync.clone(), || {
            run_job(&context, &job, pool, idx)
        });
        let _ = job.reply.send(result);
    }
}

/// Evaluates the prelude and the user script, returning the suite definitions
/// as a JSON string. Stack frames of the script carry `name` as their file.
fn evaluate_script(context: &Context, src: &str, name: &str) -> Result<String> {
    context.with(|ctx| -> Result<String> {
        ctx.globals()
            .set(
                "__print",
                Function::new(ctx.clone(), |m: String| {
                    super::print(&format!("[js] {m}"));
                })?,
            )
            .map_err(|e| js_error(&ctx, &e))?;
        ctx.globals()
            .set(
                "__unique",
                Function::new(ctx.clone(), |prefix: String| crate::dsl::unique(&prefix))?,
            )
            .map_err(|e| js_error(&ctx, &e))?;
        ctx.globals()
            .set(
                "__sleep",
                Function::new(ctx.clone(), |ctx: Ctx<'_>, ms: f64| {
                    // Scripts run on their own worker threads, so blocking is fine;
                    // NaN and negative values do not wait.
                    super::sleep(Duration::try_from_secs_f64(ms / 1000.0).unwrap_or_default())
                        .map_err(|e| throw(&ctx, &e))
                })?,
            )
            .map_err(|e| js_error(&ctx, &e))?;
        install_digest_globals(&ctx).map_err(|e| js_error(&ctx, &e))?;
        install_verify_globals(&ctx).map_err(|e| js_error(&ctx, &e))?;
        ctx.eval_with_options::<(), _>(PRELUDE, named(PRELUDE_NAME))
            .map_err(|e| js_error(&ctx, &e))
            .context("prelude")?;
        ctx.eval_with_options::<(), _>(src.as_bytes().to_vec(), named(name))
            .map_err(|e| js_error(&ctx, &e))?;
        ctx.eval::<String, _>("JSON.stringify(__suites)")
            .map_err(|e| js_error(&ctx, &e))
    })
}

/// Runs one callback through the prelude's `__invoke` with a fresh `cx`.
fn run_job(context: &Context, job: &Job, pool: &Weak<Pool>, worker: usize) -> Result<Value> {
    context.with(|ctx| -> Result<Value> {
        let n = Object::new(ctx.clone()).map_err(|e| js_error(&ctx, &e))?;
        install_natives(&ctx, &n, &job.sync, pool, worker).map_err(|e| js_error(&ctx, &e))?;
        let invoke: Function = ctx
            .globals()
            .get("__invoke")
            .map_err(|e| js_error(&ctx, &e))?;
        #[expect(
            clippy::cast_precision_loss,
            reason = "callback ids are prelude indices or defer ids, all below 2^53 and exact in f64"
        )]
        let id = job.id as f64;

        let out: String = invoke.call((id, n)).map_err(|e| js_error(&ctx, &e))?;
        serde_json::from_str(&out).context("JS callback returned a non-JSON value")
    })
}

/// A contract pinned with `s.contract(..)`.
#[derive(Deserialize)]
struct JsContract {
    /// Name used in `cx.call(name, ..)`.
    name: String,
    /// Spec path, relative to the script's directory unless absolute.
    path: String,
    /// URL or path of the live spec to compare against, if any.
    live_spec: Option<String>,
    /// Service the contract's operations are sent to, if not the default.
    service: Option<String>,
    /// Compatibility mode, parsed as [`Compat`].
    mode: Option<String>,
}

/// A fixture registered with `s.fixture(..)`.
#[derive(Deserialize)]
struct JsFixture {
    /// Name the fixture's value is stored under.
    name: String,
    /// Fixture scope, parsed as [`Scope`].
    scope: String,
    /// Callback id of the setup function.
    setup: u64,
    /// Callback id of the teardown function, if any.
    teardown: Option<u64>,
}

/// A lifecycle hook (`beforeAll`, `afterEach`, ...).
#[derive(Deserialize)]
struct JsHook {
    /// Hook kind in snake case, parsed as [`HookKind`].
    kind: String,
    /// Callback id of the hook function.
    id: u64,
}

/// A test registered with `s.test(..)`.
#[derive(Deserialize)]
struct JsTest {
    /// Test name as shown in reports.
    name: String,
    /// Callback id of the test body.
    id: u64,
    /// Remaining options, applied with [`apply_test_opts`].
    #[serde(default)]
    opts: Value,
    /// Callback id of the per-test setup, if any.
    setup: Option<u64>,
    /// Callback id of the per-test teardown, if any.
    teardown: Option<u64>,
}

/// One `suite(..)` definition as serialized by the prelude.
#[derive(Deserialize)]
struct JsSuite {
    /// Suite name as shown in reports.
    name: String,
    /// Pinned contracts in registration order.
    contracts: Vec<JsContract>,
    /// Fixtures in registration order.
    fixtures: Vec<JsFixture>,
    /// Hooks in registration order.
    hooks: Vec<JsHook>,
    /// Tests in registration order.
    tests: Vec<JsTest>,
    /// Variables the suite needs (`s.requires([..])`).
    #[serde(default)]
    requires: Vec<String>,
}

/// Loads a `.js` suite file with `workers` independent runtimes.
///
/// # Errors
///
/// Fails when the file cannot be read, plus every error of [`load_str`].
pub fn load(path: &Path, workers: usize) -> Result<Vec<Suite>> {
    let src =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let name = path.display().to_string();
    load_named(
        &src,
        &name,
        path.parent().unwrap_or(Path::new(".")),
        workers,
    )
    .with_context(|| format!("loading {name}"))
}

/// Evaluates JS source in `workers` runtimes (at least one); relative contract
/// paths resolve against `base`. Stack frames name the source `inline.js`.
///
/// # Errors
///
/// Fails when a worker thread cannot be spawned, the script throws or does not
/// parse in any worker, it defines no suites, or a suite is invalid (unreadable
/// contract, unknown fixture scope, hook kind or contract mode, bad test options).
pub fn load_str(src: &str, base: &Path, workers: usize) -> Result<Vec<Suite>> {
    load_named(src, "inline.js", base, workers)
}

/// [`load_str`] for source that stack frames name `name`, the suite file's path.
fn load_named(src: &str, name: &str, base: &Path, workers: usize) -> Result<Vec<Suite>> {
    let (pool, defs) = start_pool(src, name, workers.max(1))?;
    let defs: Vec<JsSuite> = serde_json::from_str(&defs)?;
    if defs.is_empty() {
        anyhow::bail!("script defined no suites (call `suite(\"name\")`)");
    }

    defs.into_iter().map(|d| convert(d, &pool, base)).collect()
}

/// Spawns `workers` worker threads that each evaluate `src`, waits until all of
/// them finished init, and returns the pool with worker 0's suite definitions.
fn start_pool(src: &str, name: &str, workers: usize) -> Result<(Arc<Pool>, String)> {
    let mut receivers = vec![];
    let mut senders = vec![];
    for _ in 0..workers {
        let (tx, rx) = mpsc::channel::<Job>();
        senders.push(tx);
        receivers.push(rx);
    }

    let pool = Arc::new(Pool {
        senders,
        in_flight: (0..workers).map(|_| AtomicUsize::new(0)).collect(),
    });
    let (init_tx, init_rx) = mpsc::channel();
    for (idx, rx) in receivers.into_iter().enumerate() {
        let (src, name) = (src.to_string(), name.to_string());
        let (weak, init) = (Arc::downgrade(&pool), init_tx.clone());
        std::thread::Builder::new()
            .name(format!("apitest-js-{idx}"))
            .spawn(move || worker_main(idx, &src, &name, &weak, &rx, &init))?;
    }

    drop(init_tx);
    let mut defs = None;
    for _ in 0..workers {
        match init_rx.recv() {
            Ok(Ok(Some(d))) => defs = Some(d),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(anyhow!("JS worker died during init")),
        }
    }

    let defs = defs.ok_or_else(|| anyhow!("no suite definitions"))?;
    Ok((pool, defs))
}

/// Turns one serialized suite into a runnable [`Suite`] whose callbacks
/// dispatch into `pool`; the suite keeps the pool alive.
fn convert(d: JsSuite, pool: &Arc<Pool>, base: &Path) -> Result<Suite> {
    let mut s = Suite::new(&d.name).requires(d.requires);
    for c in d.contracts {
        let mut contract = Contract::pinned(&c.name, resolve_relative(base, &c.path))?;
        if let Some(u) = c.live_spec {
            contract = contract.live_spec(u);
        }

        if let Some(s) = c.service {
            contract = contract.service(s);
        }

        if let Some(m) = c.mode {
            contract = contract.mode(m.parse::<Compat>()?);
        }

        s.add_contract(contract);
    }

    for f in d.fixtures {
        s.add_fixture(
            &f.name,
            f.scope.parse::<Scope>()?,
            dispatch(pool, f.setup, None),
            f.teardown.map(|t| unit(dispatch(pool, t, None))),
        );
    }

    for h in d.hooks {
        s.add_hook(
            h.kind.parse::<HookKind>()?,
            unit(dispatch(pool, h.id, None)),
        );
    }

    for t in d.tests {
        let mut opts = TestOpts::default();
        apply_test_opts(&mut opts, &t.opts)
            .with_context(|| format!("test '{}' options", t.name))?;
        opts.setup = t.setup.map(|id| unit(dispatch(pool, id, None)));
        opts.teardown = t.teardown.map(|id| unit(dispatch(pool, id, None)));
        s.add_test(&t.name, opts, unit(dispatch(pool, t.id, None)));
    }

    s.keep_alive(pool.clone());
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `requires` takes non-empty names only.
    #[test]
    fn requires_rejects_empty_names() {
        let ok = load_str(r#"suite("s").requires(["A", "B"]);"#, Path::new("."), 1).unwrap();
        assert_eq!(ok[0].requires, ["A", "B"]);
        for bad in [r#"[""]"#, r#""A""#, "[1]"] {
            let src = format!(r#"suite("s").requires({bad});"#);
            let e = format!("{:#}", load_str(&src, Path::new("."), 1).err().unwrap());
            assert!(e.contains("non-empty variable names"), "{e}");
        }
    }

    /// Runs the JS suite file `src` and returns the outcome of each test.
    async fn outcomes(src: &str) -> Vec<(String, crate::Outcome)> {
        let cfg = crate::RunConfig::new("http://127.0.0.1:9").quiet(true);
        let suites = load_str(src, Path::new("."), 1).unwrap();
        let report = crate::run_suite(&suites[0], &cfg).await;
        report
            .tests
            .into_iter()
            .map(|t| (t.name, t.outcome))
            .collect()
    }

    /// `cx.env(k, null)` returns `null` for an unset variable, not `"null"`.
    #[tokio::test]
    async fn env_with_a_null_default_returns_null() {
        let src = r#"
            const s = suite("s");
            s.test("null", (cx) => assertEq(cx.env("APITEST_JS_SURELY_UNSET", null), null));
            s.test("string", (cx) => assertEq(cx.env("APITEST_JS_SURELY_UNSET", 5), "5"));
            s.test("missing", (cx) => cx.env("APITEST_JS_SURELY_UNSET"));
        "#;
        let got = outcomes(src).await;
        assert_eq!(got[0].1, crate::Outcome::Passed, "{got:?}");
        assert_eq!(got[1].1, crate::Outcome::Passed, "{got:?}");
        assert_ne!(got[2].1, crate::Outcome::Passed, "{got:?}");
    }

    /// `eventually` takes the Rhai option names too and rejects unknown ones.
    #[tokio::test]
    async fn eventually_options_are_checked() {
        let src = r#"
            const s = suite("s");
            s.test("snake", () => assertEq(eventually(() => 1, { timeout_ms: 50, interval_ms: 10 }), 1));
            s.test("camel", () => assertEq(eventually(() => 1, { timeoutMs: 50, intervalMs: 10 }), 1));
            s.test("typo", () => eventually(() => 1, { bogus_ms: 5 }));
        "#;
        let got = outcomes(src).await;
        assert_eq!(got[0].1, crate::Outcome::Passed, "{got:?}");
        assert_eq!(got[1].1, crate::Outcome::Passed, "{got:?}");
        let typo = format!("{:?}", got[2].1);
        assert!(typo.contains("unknown option 'bogus_ms'"), "{typo}");
    }

    #[test]
    fn suite_frames_drop_prelude_and_native_frames_by_location() {
        let stack = [
            "    at fetchProfile (/s/frames.js:3:12)",
            "    at http (apitest:prelude:103:24)",
            "    at apitest:prelude:52:28",
            "    at JSON.parse (native)",
            "    at apitest_prelude_helper (/s/apitest:prelude-tests/a.js:1:1)",
            "    at /s/frames.js:6:3",
        ]
        .join("\n");
        assert_eq!(
            suite_frames(&stack),
            [
                "    at fetchProfile (/s/frames.js:3:12)",
                "    at apitest_prelude_helper (/s/apitest:prelude-tests/a.js:1:1)",
                "    at /s/frames.js:6:3",
            ]
            .join("\n")
        );
    }
}
