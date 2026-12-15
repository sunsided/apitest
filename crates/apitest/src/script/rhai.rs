//! Rhai frontend.
//!
//! Contract calls are `cx.op(contract, operationId, opts)` here (`x.call(..)` is
//! reserved by Rhai for calling function pointers).
//!
//! ```rhai
//! let s = suite("billing");
//! s.requires(["API_USER", "API_PASS"]);   // skipped, not failed, while one is missing
//! s.contract("billing", "../specs/billing-1.0.yaml", #{ live_spec: "/openapi.json" });
//!
//! s.fixture("token", "suite", |cx| {
//!     let r = cx.http("POST", "/auth/token", #{ form: #{ user: cx.env("API_USER"), pass: cx.env("API_PASS") } });
//!     r.expect(200).body.access_token
//! }, |cx| {
//!     cx.http("POST", "/auth/revoke", #{ bearer: cx.get("token") });
//! });
//!
//! s.test("create invoice", #{ parallel: true }, |cx| {
//!     let inv = cx.op("billing", "createInvoice", #{ json: #{ amount: 4200, currency: "EUR" } }).expect(201).body;
//!     cx.defer(|cx| cx.op("billing", "deleteInvoice", #{ path: #{ id: inv.id } }).expect(204));
//! });
//!
//! s   // the script evaluates to a suite (or an array of suites)
//! ```

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use rhai::module_resolvers::FileModuleResolver;
use rhai::{
    AST, Array, Blob, Dynamic, Engine, EvalAltResult, FnPtr, Map, NativeCallContext, Position,
};
use serde_json::Value;

use super::{SyncCtx, blocking_fn, resolve_relative};
use crate::context::Scope;
use crate::contract::{Compat, Contract};
use crate::http::Response;
use crate::prompt::PromptKind;
use crate::suite::{HookKind, Suite, TestOpts};

/// Result type of native functions registered with Rhai.
type RResult<T> = std::result::Result<T, Box<EvalAltResult>>;

/// Engine plus compiled script, shared by every callback of the loaded suites.
///
/// Callbacks are function pointers into `ast`, so both must outlive the suites;
/// [`convert`] hands an `Arc` to [`Suite::keep_alive`] for that.
struct Runtime {
    /// Engine with the apitest API registered (see [`build_engine`]).
    engine: Engine,
    /// The compiled suite file; holds the closures the suites call back into.
    ast: AST,
}

/// Compile-time proof that the runtime and `cx` can cross onto the blocking pool.
const _: () = {
    /// Accepts only `Send + Sync` types.
    const fn is_send_sync<T: Send + Sync>() {}
    is_send_sync::<Runtime>();
    is_send_sync::<RCx>();
};

/// The `cx` object passed to Rhai callbacks.
#[derive(Clone)]
struct RCx {
    /// Blocking context of the running test, fixture or hook.
    sync: SyncCtx,
    /// Runtime used to call closures handed to `cx.defer(..)`.
    rt: Arc<Runtime>,
}

/// A test registered with `s.test(..)`, before conversion.
#[derive(Clone, Default)]
struct RTestDef {
    /// Test name as shown in reports.
    name: String,
    /// Test body; always `Some` for tests registered from scripts.
    body: Option<FnPtr>,
    /// Raw options map, including the `setup`/`teardown` closures.
    opts: Map,
}

/// Suite definition built by the script.
#[derive(Clone, Default)]
struct RSuite {
    /// Suite name as shown in reports.
    name: String,
    /// `(name, spec path relative to the script, options)` per pinned contract.
    contracts: Vec<(String, String, Map)>,
    /// `(name, scope, setup, teardown)` per fixture.
    fixtures: Vec<(String, String, FnPtr, Option<FnPtr>)>,
    /// Lifecycle hooks in registration order.
    hooks: Vec<(HookKind, FnPtr)>,
    /// Tests in registration order.
    tests: Vec<RTestDef>,
    /// Variables the suite needs (`s.requires([..])`).
    requires: Vec<String>,
}

/// Turns any displayable error into a Rhai runtime error, keeping the cause chain.
#[expect(
    clippy::unnecessary_box_returns,
    reason = "Rhai native functions must fail with Box<EvalAltResult>; boxing here keeps `map_err(err)` usable"
)]
fn err<E: std::fmt::Display>(e: E) -> Box<EvalAltResult> {
    format!("{e:#}").into()
}

/// Converts a JSON value into a Rhai value.
fn to_dyn(v: &Value) -> RResult<Dynamic> {
    rhai::serde::to_dynamic(v)
}

/// Converts a Rhai value into JSON; `()` becomes `null`.
fn from_dyn(d: &Dynamic) -> RResult<Value> {
    if d.is_unit() {
        return Ok(Value::Null);
    }

    // JSON has no byte strings: a Blob (`r.bytes`, a `hash()` result), alone
    // or inside a map or array, becomes an array of byte values.
    rhai::serde::from_dynamic(d).or_else(|_| rhai::serde::from_dynamic(&blobs_as_arrays(d)))
}

/// `d` with every Blob in it, at any depth, replaced by an array of its bytes.
fn blobs_as_arrays(d: &Dynamic) -> Dynamic {
    if d.is_blob() {
        let bytes = d.clone().cast::<Blob>();
        return bytes
            .into_iter()
            .map(|b| Dynamic::from_int(b.into()))
            .collect::<Array>()
            .into();
    }
    if let Some(map) = d.clone().try_cast::<Map>() {
        return map
            .iter()
            .map(|(k, v)| (k.clone(), blobs_as_arrays(v)))
            .collect::<Map>()
            .into();
    }
    if let Some(array) = d.clone().try_cast::<Array>() {
        return array.iter().map(blobs_as_arrays).collect::<Array>().into();
    }

    d.clone()
}

/// Builds an engine with the suite, `cx` and assertion APIs registered.
///
/// `print` and `debug` go to stderr, prefixed with `[rhai]`, with secrets
/// masked (see [`crate::redact::console`]), or to the run's event sink.
///
/// `import` paths resolve against `base_dir`, the suite file's directory, in
/// the file itself, in its closures and in the modules it imports.
fn build_engine(base_dir: &Path) -> Engine {
    let mut engine = Engine::new();
    engine.set_module_resolver(FileModuleResolver::new_with_path(base_dir));
    engine.set_max_expr_depths(128, 64);
    // A callback the runner gave up on (timeout) is terminated, loops included.
    engine.on_progress(|_| super::cancelled().then(|| "timed out".into()));
    engine.on_print(|s| super::print(&format!("[rhai] {s}")));
    engine.on_debug(|s, _source, pos| super::print(&format!("[rhai debug {pos}] {s}")));

    register_suite_api(&mut engine);
    register_hook_api(&mut engine);
    register_ctx_state_api(&mut engine);
    register_prompt_api(&mut engine);
    register_step_api(&mut engine);
    register_ctx_request_api(&mut engine);
    register_assertion_api(&mut engine);
    register_data_api(&mut engine);
    register_wait_api(&mut engine);
    register_digest_api(&mut engine);
    engine
}

/// Registers `suite(..)` and the `requires`, `contract`, `fixture` and `test` builders.
fn register_suite_api(engine: &mut Engine) {
    engine
        .register_type_with_name::<RSuite>("Suite")
        .register_fn("suite", |name: &str| RSuite {
            name: name.into(),
            ..Default::default()
        })
        .register_fn("requires", |s: &mut RSuite, vars: Array| -> RResult<()> {
            for v in vars {
                let name = v
                    .into_string()
                    .map_err(|t| err(format!("requires: expected variable names, got {t}")))?;
                if name.is_empty() {
                    return Err(err("requires: a variable name is empty"));
                }

                s.requires.push(name);
            }

            Ok(())
        })
        .register_fn("contract", |s: &mut RSuite, name: &str, path: &str| {
            s.contracts.push((name.into(), path.into(), Map::new()));
        })
        .register_fn(
            "contract",
            |s: &mut RSuite, name: &str, path: &str, opts: Map| {
                s.contracts.push((name.into(), path.into(), opts));
            },
        )
        .register_fn(
            "fixture",
            |s: &mut RSuite, name: &str, scope: &str, f: FnPtr| {
                s.fixtures.push((name.into(), scope.into(), f, None));
            },
        )
        .register_fn(
            "fixture",
            |s: &mut RSuite, name: &str, scope: &str, f: FnPtr, td: FnPtr| {
                s.fixtures.push((name.into(), scope.into(), f, Some(td)));
            },
        )
        .register_fn("test", |s: &mut RSuite, name: &str, f: FnPtr| {
            s.tests.push(RTestDef {
                name: name.into(),
                body: Some(f),
                opts: Map::new(),
            });
        })
        .register_fn("test", |s: &mut RSuite, name: &str, opts: Map, f: FnPtr| {
            s.tests.push(RTestDef {
                name: name.into(),
                body: Some(f),
                opts,
            });
        });
}

/// Registers the suite lifecycle hooks; `setup`/`teardown` alias `before_all`/`after_all`.
fn register_hook_api(engine: &mut Engine) {
    engine
        .register_fn("setup", |s: &mut RSuite, f: FnPtr| {
            s.hooks.push((HookKind::BeforeAll, f));
        })
        .register_fn("teardown", |s: &mut RSuite, f: FnPtr| {
            s.hooks.push((HookKind::AfterAll, f));
        })
        .register_fn("before_all", |s: &mut RSuite, f: FnPtr| {
            s.hooks.push((HookKind::BeforeAll, f));
        })
        .register_fn("after_all", |s: &mut RSuite, f: FnPtr| {
            s.hooks.push((HookKind::AfterAll, f));
        })
        .register_fn("before_each", |s: &mut RSuite, f: FnPtr| {
            s.hooks.push((HookKind::BeforeEach, f));
        })
        .register_fn("after_each", |s: &mut RSuite, f: FnPtr| {
            s.hooks.push((HookKind::AfterEach, f));
        });
}

/// Registers `cx.pause(msg[, opts])`, `cx.confirm(question[, opts])`, and
/// `cx.ask(question[, opts])` / `cx.ask_secret(question[, opts])`, which
/// return the typed answer.
fn register_prompt_api(engine: &mut Engine) {
    for (name, kind) in [
        ("pause", PromptKind::Pause),
        ("confirm", PromptKind::Confirm),
    ] {
        engine
            .register_fn(name, move |cx: &mut RCx, msg: &str| -> RResult<()> {
                cx.sync
                    .prompt(kind, msg, &Value::Null)
                    .map(drop)
                    .map_err(err)
            })
            .register_fn(
                name,
                move |cx: &mut RCx, msg: &str, opts: Map| -> RResult<()> {
                    let opts = from_dyn(&Dynamic::from_map(opts))?;
                    cx.sync.prompt(kind, msg, &opts).map(drop).map_err(err)
                },
            );
    }
    for (name, kind) in [
        ("ask", PromptKind::Ask),
        ("ask_secret", PromptKind::AskSecret),
    ] {
        engine
            .register_fn(name, move |cx: &mut RCx, msg: &str| -> RResult<String> {
                cx.sync.prompt(kind, msg, &Value::Null).map_err(err)
            })
            .register_fn(
                name,
                move |cx: &mut RCx, msg: &str, opts: Map| -> RResult<String> {
                    let opts = from_dyn(&Dynamic::from_map(opts))?;
                    cx.sync.prompt(kind, msg, &opts).map_err(err)
                },
            );
    }
}

/// Registers `step(name, || ..)` and `step_retry(name, || ..)`, which return
/// the closure's value. Free functions, like `eventually`: a method of a
/// `cx` that the closure captures would hold it locked while the closure
/// uses it.
fn register_step_api(engine: &mut Engine) {
    engine
        .register_fn(
            "step",
            |ctx: NativeCallContext, name: &str, f: FnPtr| -> RResult<Dynamic> {
                running(&ctx)?.step(name, || call(&ctx, &f)).map_err(err)
            },
        )
        .register_fn(
            "step_retry",
            |ctx: NativeCallContext, name: &str, f: FnPtr| -> RResult<Dynamic> {
                running(&ctx)?
                    .step_retry(name, || call(&ctx, &f))
                    .map_err(err)
            },
        );
}

/// The context of the running callback.
fn running(ctx: &NativeCallContext) -> RResult<super::SyncCtx> {
    super::callback_cx()
        .ok_or_else(|| format!("{}: only inside a test, hook or fixture", ctx.fn_name()).into())
}

/// Calls the closure `f` without arguments, its error as a core error.
fn call(ctx: &NativeCallContext, f: &FnPtr) -> Result<Dynamic> {
    f.call_within_context(ctx, ()).map_err(|e| anyhow!("{e}"))
}

/// Registers the `Ctx` type and its scope, variable, logging and auth methods.
fn register_ctx_state_api(engine: &mut Engine) {
    engine
        .register_type_with_name::<RCx>("Ctx")
        .register_fn("get", |cx: &mut RCx, k: &str| to_dyn(&cx.sync.get(k)))
        .register_fn("set", |cx: &mut RCx, k: &str, v: Dynamic| -> RResult<()> {
            cx.sync.set(k, from_dyn(&v)?).map_err(err)
        })
        .register_fn("env", |cx: &mut RCx, k: &str| -> RResult<String> {
            cx.sync.env(k).map_err(err)
        })
        .register_fn("env", |cx: &mut RCx, k: &str, default: &str| -> String {
            cx.sync.env_opt(k).unwrap_or_else(|| default.to_string())
        })
        .register_fn("header", |cx: &mut RCx, k: &str, v: &str| {
            cx.sync.header(k, v);
        })
        .register_fn("log", |cx: &mut RCx, m: Dynamic| {
            cx.sync.log(&m.to_string());
        })
        .register_fn("trace", |cx: &mut RCx| to_dyn(&cx.sync.trace()))
        .register_fn("bearer", |cx: &mut RCx, t: &str| cx.sync.bearer(t))
        .register_fn("basic", |cx: &mut RCx, u: &str, p: &str| {
            cx.sync.basic(u, p);
        })
        .register_fn("auth", |cx: &mut RCx, a: Map| -> RResult<()> {
            cx.sync.auth(from_dyn(&Dynamic::from_map(a))?).map_err(err)
        })
        .register_fn("totp", |cx: &mut RCx, secret: &str| -> RResult<String> {
            cx.sync.totp(secret, Value::Null).map_err(err)
        })
        .register_fn(
            "totp",
            |cx: &mut RCx, secret: &str, opts: Map| -> RResult<String> {
                let opts = from_dyn(&Dynamic::from_map(opts))?;
                cx.sync.totp(secret, opts).map_err(err)
            },
        )
        .register_fn("totp_uri", |cx: &mut RCx, uri: &str| -> RResult<String> {
            cx.sync.totp_uri(uri).map_err(err)
        })
        .register_fn("vu", |cx: &mut RCx| {
            cx.sync
                .vu()
                .map_or(-1, |v| i64::try_from(v).unwrap_or(i64::MAX))
        });
}

/// A response as scripts see it: the map of [`Response::to_value`] with the
/// body bytes as a `Blob` under `bytes`.
fn response(r: &Response) -> RResult<Dynamic> {
    let mut map: Map = rhai::serde::to_dynamic(r.to_value())?.cast();
    map.insert("bytes".into(), Dynamic::from_blob(r.bytes.to_vec()));
    Ok(map.into())
}

/// The bytes of a `hash`/`hmac` argument: a string as UTF-8, or a `Blob`.
fn bytes_arg(what: &str, d: Dynamic) -> RResult<Vec<u8>> {
    if d.is_blob() {
        return Ok(d.cast::<Blob>());
    }

    d.into_immutable_string()
        .map(|s| s.as_bytes().to_vec())
        .map_err(|t| format!("{what} must be a string or a blob, not {t}").into())
}

/// Registers `hash`, `hmac`, `sign`, `verify`, `hex`, `base64`, `base64url`,
/// `response.verify_digest()` and `response.verify_signature()`.
fn register_digest_api(engine: &mut Engine) {
    engine
        .register_fn("hash", |alg: &str, data: Dynamic| -> RResult<Blob> {
            let data = bytes_arg("hash: data", data)?;
            super::hash(alg, &data).map_err(|e| format!("hash: {e:#}").into())
        })
        .register_fn(
            "hmac",
            |alg: &str, key: Dynamic, data: Dynamic| -> RResult<Blob> {
                let (key, data) = (bytes_arg("hmac: key", key)?, bytes_arg("hmac: data", data)?);
                super::hmac(alg, &key, &data).map_err(|e| format!("hmac: {e:#}").into())
            },
        )
        .register_fn(
            "sign",
            |alg: &str, key: Dynamic, data: Dynamic| -> RResult<Blob> {
                let key_is_text = !key.is_blob();
                let (key, data) = (bytes_arg("sign: key", key)?, bytes_arg("sign: data", data)?);
                super::sign(alg, &key, key_is_text, &data)
                    .map_err(|e| format!("sign: {e:#}").into())
            },
        )
        .register_fn(
            "verify",
            |alg: &str, key: Dynamic, data: Dynamic, sig: Dynamic| -> RResult<bool> {
                let (key_is_text, sig_is_text) = (!key.is_blob(), !sig.is_blob());
                let key = bytes_arg("verify: key", key)?;
                let data = bytes_arg("verify: data", data)?;
                let sig = bytes_arg("verify: signature", sig)?;
                super::verify(alg, &key, key_is_text, &data, &sig, sig_is_text)
                    .map_err(|e| format!("verify: {e:#}").into())
            },
        )
        .register_fn("hex", |b: Blob| crate::digest::hex(&b))
        .register_fn("base64", |b: Blob| crate::digest::base64(&b))
        .register_fn("base64url", |b: Blob| crate::digest::base64url(&b))
        .register_fn("base64url", |s: &str| {
            crate::digest::base64url(s.as_bytes())
        })
        .register_fn("verify_digest", |r: &mut Map| -> RResult<()> {
            let headers = r
                .get("headers")
                .map(from_dyn)
                .transpose()?
                .unwrap_or_default();
            let bytes = r
                .get("bytes")
                .and_then(|b| b.clone().try_cast::<Blob>())
                .unwrap_or_default();
            super::verify_digest(&headers, &bytes).map_err(err)
        })
        .register_fn("verify_signature", |r: &mut Map| -> RResult<()> {
            let parts: Map = ["status", "headers", "request"]
                .into_iter()
                .filter_map(|k| r.get(k).map(|v| (k.into(), v.clone())))
                .collect();
            let response = super::signed_parts(&from_dyn(&parts.into())?).map_err(err)?;
            super::verify_signature(&response).map_err(err)
        });
}

/// Registers `cx.http`, `cx.op` and `cx.defer`.
fn register_ctx_request_api(engine: &mut Engine) {
    engine
        .register_fn(
            "http",
            |cx: &mut RCx, m: &str, p: &str| -> RResult<Dynamic> {
                response(&cx.sync.http(m, p, Value::Null).map_err(err)?)
            },
        )
        .register_fn(
            "http",
            |cx: &mut RCx, m: &str, p: &str, o: Map| -> RResult<Dynamic> {
                let opts = from_dyn(&Dynamic::from_map(o))?;
                response(&cx.sync.http(m, p, opts).map_err(err)?)
            },
        )
        .register_fn(
            "op",
            |cx: &mut RCx, c: &str, op: &str| -> RResult<Dynamic> {
                response(&cx.sync.call(c, op, Value::Null).map_err(err)?)
            },
        )
        .register_fn(
            "op",
            |cx: &mut RCx, c: &str, op: &str, o: Map| -> RResult<Dynamic> {
                let opts = from_dyn(&Dynamic::from_map(o))?;
                response(&cx.sync.call(c, op, opts).map_err(err)?)
            },
        )
        .register_fn("sleep", |_: &mut RCx, ms: i64| sleep_ms(ms))
        .register_fn("defer", |cx: &mut RCx, f: FnPtr| {
            let rt = cx.rt.clone();
            let call = blocking_fn(move |sync| invoke_unit(&rt, &f, sync));
            cx.sync
                .cx
                .defer_boxed("rhai defer", Box::new(move |c| call(c)));
        });
}

/// `response.expect(status)`: the response if its status matches, else an
/// error with the start of the body, led by `message` if there is one.
fn expect_status(r: &Map, status: i64, message: Option<&str>) -> RResult<Map> {
    let got = r.get("status").and_then(|s| s.as_int().ok()).unwrap_or(-1);
    if got == status {
        return Ok(r.clone());
    }

    let text = r
        .get("text")
        .map(std::string::ToString::to_string)
        .unwrap_or_default();
    let prefix = message.map(|m| format!("{m}: ")).unwrap_or_default();
    Err(format!(
        "{prefix}expected status {status}, got {got}: {}",
        truncate(&text, 300)
    )
    .into())
}

/// `assert_eq(a, b)`: fails unless both are the same JSON value, with
/// `message` in place of the default lead. Numbers compare by value, so
/// `10.0` equals `10` (see [`crate::dsl::json_eq`]).
fn assert_same(a: &Dynamic, b: &Dynamic, message: Option<&str>) -> RResult<()> {
    let (x, y) = (from_dyn(a)?, from_dyn(b)?);
    if crate::dsl::json_eq(&x, &y) {
        Ok(())
    } else {
        let lead = message.unwrap_or("assert_eq failed");
        Err(format!("{lead}: {x} != {y}").into())
    }
}

/// Registers `response.expect(status)`, `assert`, `assert_eq` (each with an
/// optional trailing message) and `fail`.
fn register_assertion_api(engine: &mut Engine) {
    engine
        .register_fn("expect", |r: &mut Map, status: i64| -> RResult<Map> {
            expect_status(r, status, None)
        })
        .register_fn(
            "expect",
            |r: &mut Map, status: i64, message: &str| -> RResult<Map> {
                expect_status(r, status, Some(message))
            },
        )
        .register_fn("assert", |c: bool| -> RResult<()> {
            if c {
                Ok(())
            } else {
                Err("assertion failed".into())
            }
        })
        .register_fn("assert", |c: bool, msg: &str| -> RResult<()> {
            if c {
                Ok(())
            } else {
                Err(format!("assertion failed: {msg}").into())
            }
        })
        .register_fn("assert_eq", |a: Dynamic, b: Dynamic| -> RResult<()> {
            assert_same(&a, &b, None)
        })
        .register_fn(
            "assert_eq",
            |a: Dynamic, b: Dynamic, message: &str| -> RResult<()> {
                assert_same(&a, &b, Some(message))
            },
        )
        .register_fn("fail", |msg: &str| -> RResult<()> {
            Err(msg.to_string().into())
        });
}

/// Registers the test-data helpers Rhai has no means for itself: `unique`,
/// `unique_email`, `re_capture`, `now`, `today` and `date_add`.
fn register_data_api(engine: &mut Engine) {
    engine
        .register_fn("unique", crate::dsl::unique)
        .register_fn("unique_email", crate::dsl::unique_email)
        .register_fn("now", crate::dsl::now)
        .register_fn("today", crate::dsl::today)
        .register_fn(
            "re_capture",
            |text: &str, pattern: &str| -> RResult<Dynamic> {
                let found = crate::dsl::capture(text, pattern).map_err(|e| e.to_string())?;
                Ok(found.map_or(Dynamic::UNIT, Dynamic::from))
            },
        )
        .register_fn("date_add", |when: &str, by: Map| -> RResult<String> {
            let mut seconds = 0;
            for (unit, amount) in &by {
                let Some(each) = crate::dsl::unit_seconds(unit) else {
                    return Err(format!(
                        "date_add: unknown unit '{unit}' (days, hours, minutes, seconds)"
                    )
                    .into());
                };
                let amount = amount
                    .as_int()
                    .map_err(|t| format!("date_add: {unit} must be a whole number, not {t}"))?;
                seconds = amount
                    .checked_mul(each)
                    .and_then(|s| s.checked_add(seconds))
                    .ok_or("date_add: the amount is too large")?;
            }

            crate::dsl::date_add(when, seconds).map_err(|e| format!("date_add: {e:#}").into())
        });
}

/// Blocks the script for `ms` milliseconds; a negative value does not wait.
/// Scripts run on their own blocking threads, so this holds up nothing else.
/// Fails once the callback is cancelled (see [`super::sleep`]).
fn sleep_ms(ms: i64) -> RResult<()> {
    super::sleep(Duration::from_millis(u64::try_from(ms).unwrap_or(0)))
        .map_err(|e| format!("{e:#}").into())
}

/// Registers `sleep(ms)` and `eventually([opts,] || ..)`.
fn register_wait_api(engine: &mut Engine) {
    engine
        .register_fn("sleep", sleep_ms)
        .register_fn("eventually", |ctx: NativeCallContext, f: FnPtr| {
            eventually(&ctx, &Map::new(), &f)
        })
        .register_fn(
            "eventually",
            |ctx: NativeCallContext, opts: Map, f: FnPtr| eventually(&ctx, &opts, &f),
        );
}

/// Calls `f` until it returns without an error and passes its value on. Like
/// [`eventually!`](crate::eventually): up to 10 s, waiting 50 ms growing by
/// 1.5× to 1 s between attempts. `opts.timeout_ms` changes the limit,
/// `opts.interval_ms` waits a fixed time instead. When the time is up, the
/// last error is returned with the number of attempts. A cancelled callback
/// stops at once instead of retrying.
fn eventually(ctx: &NativeCallContext, opts: &Map, f: &FnPtr) -> RResult<Dynamic> {
    let millis = |key: &str| -> RResult<Option<Duration>> {
        match opts.get(key) {
            None => Ok(None),
            Some(v) => match v.as_int().map(u64::try_from) {
                Ok(Ok(ms)) => Ok(Some(Duration::from_millis(ms))),
                _ => {
                    Err(format!("eventually: {key} must be a whole number of milliseconds").into())
                }
            },
        }
    };
    if let Some(unknown) = opts
        .keys()
        .find(|k| !["timeout_ms", "interval_ms"].contains(&k.as_str()))
    {
        return Err(
            format!("eventually: unknown option '{unknown}' (timeout_ms, interval_ms)").into(),
        );
    }

    let timeout = millis("timeout_ms")?.unwrap_or(Duration::from_secs(10));
    let fixed = millis("interval_ms")?;
    let mut delay = fixed.unwrap_or(Duration::from_millis(50));
    let started = Instant::now();
    let mut attempts = 0;
    loop {
        let error = match f.call_within_context::<Dynamic>(ctx, ()) {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        attempts += 1;
        if started.elapsed() + delay > timeout {
            return Err(format!(
                "still failing after {attempts} attempts in {:.1}s: {error}",
                started.elapsed().as_secs_f64()
            )
            .into());
        }

        super::sleep(delay).map_err(|e| format!("{e:#}"))?;
        if fixed.is_none() {
            delay = delay.mul_f32(1.5).min(Duration::from_secs(1));
        }
    }
}

/// The first `n` characters of `s` (not bytes, so multi-byte text never splits).
fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Calls a fixture setup closure with a fresh `cx` and returns its value as JSON.
fn invoke(rt: &Arc<Runtime>, f: &FnPtr, sync: SyncCtx) -> Result<Value> {
    let cx = RCx {
        sync,
        rt: rt.clone(),
    };
    let out: Dynamic = f
        .call(&rt.engine, &rt.ast, (cx,))
        .map_err(|e| anyhow!("{e}"))?;

    from_dyn(&out).map_err(|e| anyhow!("callback returned a value that is not JSON-like: {e}"))
}

/// Loads a `.rhai` file and returns the suite(s) it evaluates to.
///
/// Relative contract paths resolve against the file's directory.
///
/// # Errors
///
/// Fails when the file cannot be read, plus every error of [`load_str`].
pub fn load(path: &Path) -> Result<Vec<Suite>> {
    let src =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    load_source(&src, path.parent().unwrap_or(Path::new(".")), Some(path))
}

/// `message` with its place: `file:line:column: message` for a suite file,
/// else `what: message (line .., position ..)`.
fn located(
    file: Option<&Path>,
    what: &str,
    message: &dyn std::fmt::Display,
    at: Position,
) -> String {
    match (file, at.line()) {
        (Some(f), Some(line)) => {
            let column = at.position().unwrap_or(1);
            format!("{}:{line}:{column}: {message}", f.display())
        }
        (Some(f), None) => format!("{}: {message}", f.display()),
        (None, Some(_)) => format!("{what}: {message} ({at})"),
        (None, None) => format!("{what}: {message}"),
    }
}

/// A hint for the most common way to break a suite file: code added after
/// the bare `s` it ends with. Rhai then misses a `;` where the new code
/// starts. Empty when the error is something else.
fn trailing_suite_hint(src: &str, error: &rhai::ParseErrorType, at: Position) -> &'static str {
    let missing_semicolon =
        matches!(error, rhai::ParseErrorType::MissingToken(token, _) if token == ";");
    let Some(line) = at.line().filter(|_| missing_semicolon) else {
        return "";
    };

    let above = src.lines().take(line - 1).map(str::trim);
    let last = above.filter(|l| !l.is_empty()).last().unwrap_or_default();
    let bare_name = !last.is_empty() && last.chars().all(|c| c.is_alphanumeric() || c == '_');
    if bare_name {
        "\n  hint: did you add code after the suite's final expression? The file must end with the suite"
    } else {
        ""
    }
}

/// Makes the modules a suite file imports at its top level (`import "lib/x"
/// as x;`) known to the whole engine. Rhai runs the file's closures later and
/// outside the file's scope, where its imports are gone; a module registered
/// with the engine is visible there too.
///
/// A module that does not load is skipped: evaluating the file reports it,
/// with its position.
fn share_top_level_imports(engine: &mut Engine, src: &str) {
    // shortcut: finds imports by text (one per line, unindented, literal path, with an
    // alias, optionally followed by a comment); read them from the AST instead if other
    // forms need to reach closures.
    let imports: Vec<(&str, &str)> = src
        .lines()
        .filter_map(|l| {
            let (stmt, rest) = l.strip_prefix("import \"")?.split_once(';')?;
            let rest = rest.trim();
            (rest.is_empty() || rest.starts_with("//") || rest.starts_with("/*"))
                .then_some(stmt)?
                .split_once("\" as ")
        })
        .collect();
    for (path, alias) in imports {
        let resolved = engine
            .module_resolver()
            .resolve(engine, None, path, Position::NONE);
        if let Ok(module) = resolved {
            engine.register_static_module(alias.trim(), module);
        }
    }
}

/// Evaluates Rhai source; relative contract paths resolve against `base_dir`.
///
/// # Errors
///
/// Fails when the source does not compile, raises a runtime error, evaluates to
/// something other than a suite or an array of suites, or a suite is invalid
/// (unreadable contract, unknown fixture scope or contract mode, bad test options).
pub fn load_str(src: &str, base_dir: &Path) -> Result<Vec<Suite>> {
    load_source(src, base_dir, None)
}

/// [`load_str`] for the source of `file`, which is named in compile and
/// runtime errors as `file:line:column: message`.
fn load_source(src: &str, base_dir: &Path, file: Option<&Path>) -> Result<Vec<Suite>> {
    let mut engine = build_engine(base_dir);
    let ast = engine.compile(src).map_err(|e| {
        let hint = trailing_suite_hint(src, &e.0, e.1);
        anyhow!("{}{hint}", located(file, "rhai compile error", &e.0, e.1))
    })?;
    share_top_level_imports(&mut engine, src);
    let out: Dynamic = engine.eval_ast(&ast).map_err(|mut e| {
        let at = e.position();
        e.clear_position();
        anyhow!("{}", located(file, "rhai error", &e, at))
    })?;
    let defs = suite_defs(out)?;

    let rt = Arc::new(Runtime { engine, ast });
    defs.into_iter()
        .map(|d| convert(d, &rt, base_dir))
        .collect()
}

/// Unpacks the script's result: a single suite or an array of suites.
fn suite_defs(out: Dynamic) -> Result<Vec<RSuite>> {
    if out.is::<RSuite>() {
        return Ok(vec![out.cast::<RSuite>()]);
    }

    if !out.is_array() {
        bail!(
            "a .rhai suite file must evaluate to a suite (end the script with `s`) or an array of suites"
        );
    }

    out.cast::<Array>()
        .into_iter()
        .map(|d| {
            d.try_cast::<RSuite>()
                .ok_or_else(|| anyhow!("array element is not a suite"))
        })
        .collect()
}

/// Calls a closure with a fresh `cx`, discarding its return value.
fn invoke_unit(rt: &Arc<Runtime>, f: &FnPtr, sync: SyncCtx) -> Result<()> {
    let cx = RCx {
        sync,
        rt: rt.clone(),
    };

    f.call::<Dynamic>(&rt.engine, &rt.ast, (cx,))
        .map(|_| ())
        .map_err(|e| anyhow!("{e}"))
}

/// Wraps a closure as a unit-returning [`crate::suite::CtxFn`] on the blocking pool.
fn callback(rt: &Arc<Runtime>, f: FnPtr) -> crate::suite::CtxFn<()> {
    let rt = rt.clone();
    blocking_fn(move |sync| invoke_unit(&rt, &f, sync))
}

/// Turns a script-side suite definition into a runnable [`Suite`].
///
/// The suite keeps `rt` alive for as long as it exists.
fn convert(d: RSuite, rt: &Arc<Runtime>, base: &Path) -> Result<Suite> {
    let mut s = Suite::new(&d.name).requires(d.requires);
    for (name, path, opts) in d.contracts {
        s.add_contract(convert_contract(&name, &path, &opts, base)?);
    }

    for (name, scope, setup, teardown) in d.fixtures {
        let rt2 = rt.clone();
        let setup = blocking_fn(move |sync| invoke(&rt2, &setup, sync));
        s.add_fixture(
            &name,
            scope.parse::<Scope>()?,
            setup,
            teardown.map(|t| callback(rt, t)),
        );
    }

    for (kind, f) in d.hooks {
        s.add_hook(kind, callback(rt, f));
    }

    for t in d.tests {
        let opts = convert_test_opts(&t.name, t.opts, rt)?;
        let body = t
            .body
            .ok_or_else(|| anyhow!("test '{}' has no body", t.name))?;
        s.add_test(&t.name, opts, callback(rt, body));
    }

    s.keep_alive(rt.clone());
    Ok(s)
}

/// Pins a contract from `path` (relative to `base`) with the optional
/// `live_spec` URL, target `service` and compatibility `mode` from `opts`.
fn convert_contract(name: &str, path: &str, opts: &Map, base: &Path) -> Result<Contract> {
    let mut c = Contract::pinned(name, resolve_relative(base, path))?;
    if let Some(u) = opts
        .get("live_spec")
        .and_then(|v| v.clone().into_string().ok())
    {
        c = c.live_spec(u);
    }

    if let Some(s) = opts
        .get("service")
        .and_then(|v| v.clone().into_string().ok())
    {
        c = c.service(s);
    }

    if let Some(m) = opts.get("mode").and_then(|v| v.clone().into_string().ok()) {
        c = c.mode(m.parse::<Compat>()?);
    }

    Ok(c)
}

/// Builds [`TestOpts`] from the options map of test `name`: the `setup`/`teardown`
/// closures become callbacks, everything else goes through
/// [`super::apply_test_opts`].
fn convert_test_opts(name: &str, mut o: Map, rt: &Arc<Runtime>) -> Result<TestOpts> {
    let mut opts = TestOpts::default();
    if let Some(f) = o.remove("setup").and_then(rhai::Dynamic::try_cast::<FnPtr>) {
        opts.setup = Some(callback(rt, f));
    }

    if let Some(f) = o
        .remove("teardown")
        .and_then(rhai::Dynamic::try_cast::<FnPtr>)
    {
        opts.teardown = Some(callback(rt, f));
    }

    let rest =
        from_dyn(&Dynamic::from_map(o)).map_err(|e| anyhow!("test '{name}' options: {e}"))?;
    super::apply_test_opts(&mut opts, &rest).with_context(|| format!("test '{name}' options"))?;
    Ok(opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `assert_eq` takes `10.0` and `10` as the same number, like the other frontends.
    #[test]
    fn assert_eq_compares_numbers_by_value() {
        assert_same(&Dynamic::from(10.0_f64), &Dynamic::from(10_i64), None).unwrap();
        assert!(assert_same(&Dynamic::from(10.5_f64), &Dynamic::from(10_i64), None).is_err());
    }
}
