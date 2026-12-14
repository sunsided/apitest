//! Python bindings for apitest (`apitest._native`).
//!
//! Python callbacks run on tokio's blocking pool and take the GIL only while
//! Python code runs; HTTP calls release it, so parallel tests and load VUs
//! overlap on I/O. Values cross the boundary as JSON.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use pyo3::exceptions::{PyAssertionError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyTraceback};

use apitest::contract::{Compat, Contract};
use apitest::http::Response;
use apitest::interactive::InteractivePolicy;
use apitest::load::{Executor, LoadPlan, Scenario, Stage, Threshold, parse_duration, run_load};
use apitest::prompt::PromptKind;
use apitest::report::junit_xml;
use apitest::script::{SyncCtx, blocking_fn};
use apitest::suite::{CtxFn, HookKind, Suite, TestOpts};
use apitest::{RunConfig, Scope, run_suite};
use serde_json::Value;

/// Raises a core error as a Python `RuntimeError`, keeping its cause chain.
fn rt_err(e: &anyhow::Error) -> PyErr {
    PyRuntimeError::new_err(format!("{e:#}"))
}

/// Converts a Python object to JSON via `json.dumps`; `None` becomes `null`.
fn to_json(py: Python<'_>, v: &Bound<'_, PyAny>) -> PyResult<Value> {
    if v.is_none() {
        return Ok(Value::Null);
    }

    let s: String = py.import("json")?.call_method1("dumps", (v,))?.extract()?;
    serde_json::from_str(&s).map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Converts JSON to a Python object via `json.loads`.
fn from_json<'py>(py: Python<'py>, v: &Value) -> PyResult<Bound<'py, PyAny>> {
    py.import("json")?.call_method1("loads", (v.to_string(),))
}

/// Converts a Python exception into a core error, appending the formatted traceback.
fn py_to_anyhow(py: Python<'_>, e: &PyErr) -> anyhow::Error {
    let tb = e
        .traceback(py)
        .and_then(|tb: Bound<'_, PyTraceback>| tb.format().ok())
        .unwrap_or_default();
    if tb.is_empty() {
        anyhow::anyhow!("{e}")
    } else {
        anyhow::anyhow!("{e}\n{}", tb.trim_end())
    }
}

/// Calls `f()` with the GIL; its exception travels inside the error.
fn call(f: &Py<PyAny>) -> anyhow::Result<Py<PyAny>> {
    Python::attach(|py| f.call0(py)).map_err(anyhow::Error::new)
}

/// The Python exception inside `e` as it was raised, else `e` as a
/// `RuntimeError`.
fn py_err(e: &anyhow::Error) -> PyErr {
    e.downcast_ref::<PyErr>().map_or_else(
        || rt_err(e),
        |inner| Python::attach(|py| inner.clone_ref(py)),
    )
}

/// Wraps a Python callable `f(cx) -> value` into a core callback.
fn py_value_fn(f: Py<PyAny>) -> CtxFn<Value> {
    let f = Arc::new(f);
    blocking_fn(move |sync: SyncCtx| {
        Python::attach(|py| {
            let cx = Py::new(py, PyCtx { sync })?;
            let out = f.call1(py, (cx,))?;
            to_json(py, out.bind(py)).map_err(|e| {
                PyValueError::new_err(format!("fixture values must be JSON-serializable: {e}"))
            })
        })
        .map_err(|e| Python::attach(|py| py_to_anyhow(py, &e)))
    })
}

/// Wraps a Python callable `f(cx)` whose return value is ignored (tests, hooks, cleanups).
fn py_unit_fn(f: Py<PyAny>) -> CtxFn<()> {
    let f = Arc::new(f);
    blocking_fn(move |sync: SyncCtx| {
        Python::attach(|py| {
            let cx = Py::new(py, PyCtx { sync })?;
            f.call1(py, (cx,)).map(|_| ())
        })
        .map_err(|e| Python::attach(|py| py_to_anyhow(py, &e)))
    })
}

impl PyCtx {
    /// `pause` / `confirm` / `ask` / `ask_secret` without the GIL, so other
    /// Python threads go on. Returns the typed answer of an ask.
    fn prompt(
        &self,
        py: Python<'_>,
        kind: PromptKind,
        message: &str,
        timeout_ms: Option<u64>,
    ) -> PyResult<String> {
        let opts = timeout_ms.map_or(Value::Null, |ms| serde_json::json!({ "timeout_ms": ms }));
        py.detach(|| self.sync.prompt(kind, message, &opts))
            .map_err(|e| rt_err(&e))
    }
}

/// Response of `cx.http(...)` / `cx.call(...)`.
#[pyclass(name = "Response", frozen)]
struct PyResponse {
    /// The core response as a JSON object (`status`, `headers`, `body`, `text`,
    /// `elapsed_ms`, `request`, `trace`).
    raw: Value,
    /// The core response, for its body bytes and digest check.
    response: Response,
}

impl From<Response> for PyResponse {
    fn from(response: Response) -> Self {
        PyResponse {
            raw: response.to_value(),
            response,
        }
    }
}

#[pymethods]
impl PyResponse {
    /// HTTP status code (0 if the response carried none).
    #[getter]
    fn status(&self) -> u16 {
        self.raw["status"]
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(0)
    }

    /// The body as text, regardless of content type.
    #[getter]
    fn text(&self) -> String {
        self.raw["text"].as_str().unwrap_or_default().to_string()
    }

    /// Time from sending the request to receiving the full body, in milliseconds.
    #[getter]
    fn elapsed_ms(&self) -> f64 {
        self.raw["elapsed_ms"].as_f64().unwrap_or(0.0)
    }

    /// Response headers as a dict.
    #[getter]
    fn headers<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        from_json(py, &self.raw["headers"])
    }

    /// Parsed JSON body (or the text if the body was not JSON).
    #[getter]
    fn body<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        from_json(py, &self.raw["body"])
    }

    /// The body exactly as received.
    #[getter]
    fn bytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.response.bytes)
    }

    /// Recomputes the `Content-Digest`, `Repr-Digest`, `Digest` or
    /// `Content-MD5` the response carries over its body bytes; raises
    /// `AssertionError` on a mismatch or when there is no digest to check.
    fn verify_digest(&self) -> PyResult<()> {
        self.response
            .verify_digest()
            .map_err(|e| PyAssertionError::new_err(format!("{e:#}")))
    }

    /// Verifies the response's HTTP message signatures (RFC 9421) with the
    /// run's `signing_keys` and `signing_jwks`; raises `AssertionError` with
    /// the reason. The GIL is released while a JWKS is fetched.
    fn verify_signature(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| apitest::script::verify_signature(&self.response))
            .map_err(|e| PyAssertionError::new_err(format!("{e:#}")))
    }

    /// Same as the `body` property, as a method for `requests`-style code.
    fn json<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.body(py)
    }

    /// The request as sent: `{"method", "url", "headers"}` (incl. traceparent, User-Agent).
    #[getter]
    fn request<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        from_json(py, &self.raw["request"])
    }

    /// The span this request was sent as (`trace_id`, `span_id`, `sampled`), or None.
    #[getter]
    fn trace<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        from_json(py, &self.raw["trace"])
    }

    /// Raises unless the status matches; returns the response for chaining.
    ///
    /// The `AssertionError` message includes the first 300 characters of the
    /// body, led by `message` if one is given.
    #[pyo3(signature = (status, message=None))]
    fn expect(slf: Py<Self>, status: u16, message: Option<&str>) -> PyResult<Py<Self>> {
        let me = slf.get();
        if me.status() != status {
            let text: String = me.text().chars().take(300).collect();
            let prefix = message.map(|m| format!("{m}: ")).unwrap_or_default();
            return Err(PyAssertionError::new_err(format!(
                "{prefix}expected status {status}, got {}: {text}",
                me.status()
            )));
        }

        Ok(slf)
    }

    /// `<Response 200>`.
    fn __repr__(&self) -> String {
        format!("<Response {}>", self.status())
    }
}

/// The context passed to fixtures, hooks and tests.
#[pyclass(name = "Ctx", frozen)]
struct PyCtx {
    /// Blocking context of the running test, fixture or hook.
    sync: SyncCtx,
}

/// Merges the request options dict and keyword arguments into one JSON object;
/// keyword arguments win on conflicts.
fn opts_value(
    py: Python<'_>,
    opts: Option<&Bound<'_, PyDict>>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Value> {
    let mut v = match opts {
        Some(o) => to_json(py, o.as_any())?,
        None => Value::Object(serde_json::Map::default()),
    };
    if let (Some(k), Value::Object(map)) = (kwargs, &mut v)
        && let Value::Object(extra) = to_json(py, k.as_any())?
    {
        map.extend(extra);
    }

    Ok(v)
}

#[pymethods]
impl PyCtx {
    /// A fixture or value from this scope or a parent scope (None if missing).
    fn get<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        from_json(py, &self.sync.get(key))
    }

    /// Stores a JSON-serializable value in the current scope.
    fn set(&self, py: Python<'_>, key: &str, value: &Bound<'_, PyAny>) -> PyResult<()> {
        self.sync
            .set(key, to_json(py, value)?)
            .map_err(|e| rt_err(&e))
    }

    /// A variable (`--var`, the environment, `.env` files, then `vars:`); raises if unset and
    /// no `default` is given.
    #[pyo3(signature = (key, default=None))]
    fn env(&self, key: &str, default: Option<String>) -> PyResult<String> {
        match (self.sync.env_opt(key), default) {
            (Some(v), _) => Ok(v),
            (None, Some(d)) => Ok(d),
            (None, None) => self.sync.env(key).map_err(|e| rt_err(&e)),
        }
    }

    /// Default header for every request from this scope and below that goes
    /// to a configured service or the base URL. Requests to other hosts do
    /// not carry it.
    fn header(&self, name: &str, value: &str) {
        self.sync.header(name, value);
    }

    /// Appends a line to the current test's log.
    fn log(&self, msg: &str) {
        self.sync.log(msg);
    }

    /// Virtual-user index under load; 0 in functional runs.
    fn vu(&self) -> Option<usize> {
        self.sync.vu()
    }

    /// The current test's trace context (`trace_id`, `sampled`, ...).
    fn trace<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        from_json(py, &self.sync.trace())
    }

    /// `Authorization: Bearer <token>` for the rest of this scope.
    fn bearer(&self, token: &str) {
        self.sync.bearer(token);
    }

    /// HTTP Basic credentials for the rest of this scope.
    fn basic(&self, username: &str, password: &str) {
        self.sync.basic(username, password);
    }

    /// The current TOTP code for the base32 `secret` (6 digits, 30 s, SHA-1
    /// unless said otherwise; `time` is Unix seconds, default now). The secret
    /// is registered with the run's redactor.
    #[pyo3(signature = (secret, *, digits=None, period=None, algorithm=None, time=None))]
    fn totp(
        &self,
        secret: &str,
        digits: Option<u32>,
        period: Option<u64>,
        algorithm: Option<&str>,
        time: Option<u64>,
    ) -> PyResult<String> {
        let mut opts = serde_json::Map::new();
        let given = [
            ("digits", digits.map(Value::from)),
            ("period", period.map(Value::from)),
            ("algorithm", algorithm.map(Value::from)),
            ("time", time.map(Value::from)),
        ];
        for (key, value) in given {
            if let Some(value) = value {
                opts.insert(key.into(), value);
            }
        }

        self.sync
            .totp(secret, Value::Object(opts))
            .map_err(|e| rt_err(&e))
    }

    /// Waits until a person continues after reading `message`; for tests
    /// marked `interactive=True`. Raises when the person fails, skips or
    /// aborts (which also cancels the run), or without an answer within
    /// `timeout_ms`.
    #[pyo3(signature = (message, *, timeout_ms=None))]
    fn pause(&self, py: Python<'_>, message: &str, timeout_ms: Option<u64>) -> PyResult<()> {
        self.prompt(py, PromptKind::Pause, message, timeout_ms)
            .map(drop)
    }

    /// Asks a person `question`; no raises with their note.
    #[pyo3(signature = (question, *, timeout_ms=None))]
    fn confirm(&self, py: Python<'_>, question: &str, timeout_ms: Option<u64>) -> PyResult<()> {
        self.prompt(py, PromptKind::Confirm, question, timeout_ms)
            .map(drop)
    }

    /// Asks a person `question` and returns the text they typed; at the
    /// terminal an empty line shows the keys to skip, fail or abort. The
    /// answer is recorded, redacted. Raises like `pause`.
    #[pyo3(signature = (question, *, timeout_ms=None))]
    fn ask(&self, py: Python<'_>, question: &str, timeout_ms: Option<u64>) -> PyResult<String> {
        self.prompt(py, PromptKind::Ask, question, timeout_ms)
    }

    /// Like `ask`, but read without echo. The answer is masked as a secret
    /// in the run's output and recorded only as "provided"; a value under 4
    /// characters is not masked where the test itself writes it. Raises
    /// like `pause`.
    #[pyo3(signature = (question, *, timeout_ms=None))]
    fn ask_secret(
        &self,
        py: Python<'_>,
        question: &str,
        timeout_ms: Option<u64>,
    ) -> PyResult<String> {
        self.prompt(py, PromptKind::AskSecret, question, timeout_ms)
    }

    /// Runs `work()` as a named step: logged, timed and listed in the report,
    /// nested inside the step that runs it. Returns what `work` returns and
    /// re-raises its exception.
    fn step(&self, py: Python<'_>, name: &str, work: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let (sync, work) = (self.sync.clone(), work.unbind());
        py.detach(|| sync.step(name, || call(&work)))
            .map_err(|e| py_err(&e))
    }

    /// Like `step`, but when `work` raises in a run that asks, a person can
    /// run it again (as `name (attempt n)`), fail it with a note, skip the
    /// test or abort the run. In other runs it is `step`.
    fn step_retry(
        &self,
        py: Python<'_>,
        name: &str,
        work: Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let (sync, work) = (self.sync.clone(), work.unbind());
        py.detach(|| sync.step_retry(name, || call(&work)))
            .map_err(|e| py_err(&e))
    }

    /// The current TOTP code for an `otpauth://totp/...` enrollment URI.
    fn totp_uri(&self, uri: &str) -> PyResult<String> {
        self.sync.totp_uri(uri).map_err(|e| rt_err(&e))
    }

    /// Any credentials for this scope, e.g. `{"type": "login", "service": "hub", "username": ..., "password": ...}`.
    fn auth(&self, py: Python<'_>, auth: &Bound<'_, PyAny>) -> PyResult<()> {
        self.sync.auth(to_json(py, auth)?).map_err(|e| rt_err(&e))
    }

    /// Slash-separated path of the current scope (`suite/test`).
    #[getter]
    fn path(&self) -> String {
        self.sync.cx.path()
    }

    /// Raw request. Options: path, query, headers, json, form, body, bearer.
    #[pyo3(signature = (method, path, opts=None, **kwargs))]
    fn http(
        &self,
        py: Python<'_>,
        method: &str,
        path: &str,
        opts: Option<&Bound<'_, PyDict>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<PyResponse> {
        let o = opts_value(py, opts, kwargs)?;
        let sync = self.sync.clone();
        let (m, p) = (method.to_string(), path.to_string());
        py.detach(move || sync.http(&m, &p, o))
            .map(PyResponse::from)
            .map_err(|e| rt_err(&e))
    }

    /// Contract call by operationId, validated against the pinned spec.
    #[pyo3(signature = (contract, operation, opts=None, **kwargs))]
    fn call(
        &self,
        py: Python<'_>,
        contract: &str,
        operation: &str,
        opts: Option<&Bound<'_, PyDict>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<PyResponse> {
        let o = opts_value(py, opts, kwargs)?;
        let sync = self.sync.clone();
        let (c, op) = (contract.to_string(), operation.to_string());
        py.detach(move || sync.call(&c, &op, o))
            .map(PyResponse::from)
            .map_err(|e| rt_err(&e))
    }

    /// Alias of `call`, matching the Rhai frontend.
    #[pyo3(signature = (contract, operation, opts=None, **kwargs))]
    fn op(
        &self,
        py: Python<'_>,
        contract: &str,
        operation: &str,
        opts: Option<&Bound<'_, PyDict>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<PyResponse> {
        self.call(py, contract, operation, opts, kwargs)
    }

    /// Registers `f(cx)` to run when the current scope ends (LIFO), whatever happened.
    fn defer(&self, f: Py<PyAny>) {
        let call = py_unit_fn(f);
        self.sync
            .cx
            .defer_boxed("python defer", Box::new(move |c| call(c)));
    }
}

/// A suite under construction. Use the decorator API in `apitest` instead of this directly.
#[pyclass(name = "Suite", frozen)]
struct PySuite {
    /// The suite being built; cloned for each run so it can be run repeatedly.
    inner: Mutex<Suite>,
}

/// Parses a fixture scope name, raising `ValueError` on unknown names.
fn parse_scope(s: &str) -> PyResult<Scope> {
    s.parse()
        .map_err(|e: anyhow::Error| PyValueError::new_err(e.to_string()))
}

/// Serializes a report to a dict and adds the overall verdict as `passed`.
fn report_dict<'py, T: serde::Serialize>(
    py: Python<'py>,
    r: &T,
    passed: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let mut v = serde_json::to_value(r).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    if let Value::Object(m) = &mut v {
        m.insert("passed".into(), Value::Bool(passed));
    }

    from_json(py, &v)
}

/// A fresh multi-threaded runtime for one `run`/`load` call.
fn runtime() -> PyResult<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

/// A run configuration for `base_url` with the `vars` dict and the
/// `signing_keys` dict (keyid -> `{"alg", "key"}`) applied and the
/// interactive policy resolved (`interactive` is `"ask"`, `"skip"`, `"fail"` or
/// `None` for `APITEST_INTERACTIVE`, then detection).
///
/// Non-string variable values are stored as their JSON text.
fn base_config(
    py: Python<'_>,
    base_url: String,
    vars: Option<&Bound<'_, PyDict>>,
    interactive: Option<&str>,
    signing_keys: Option<&Bound<'_, PyDict>>,
) -> PyResult<RunConfig> {
    let mut cfg = RunConfig::new(base_url);
    if let Some(keys) = signing_keys {
        cfg.signing_keys = serde_json::from_value(to_json(py, keys.as_any())?)
            .map_err(|e| PyValueError::new_err(format!("signing_keys: {e}")))?;
    }

    let flag = interactive
        .map(str::parse::<InteractivePolicy>)
        .transpose()
        .map_err(|e| PyValueError::new_err(format!("interactive: {e}")))?;
    cfg.interactive = InteractivePolicy::from_process(flag, None)
        .map_err(|e| PyValueError::new_err(format!("{e:#}")))?;

    if let Some(v) = vars
        && let Value::Object(m) = to_json(py, v.as_any())?
    {
        for (k, v) in m {
            cfg.vars
                .insert(k, v.as_str().map_or_else(|| v.to_string(), str::to_string));
        }
    }

    Ok(cfg)
}

/// Executor for `Suite.load`: `stages` wins over `iterations`, which wins over
/// a constant-VU `duration`.
fn load_executor(
    vus: usize,
    duration: &str,
    iterations: Option<u64>,
    stages: Option<Vec<(String, usize)>>,
) -> anyhow::Result<Executor> {
    if let Some(st) = stages {
        let stages = st
            .into_iter()
            .map(|(d, target)| {
                Ok(Stage {
                    duration: parse_duration(&d)?,
                    target,
                })
            })
            .collect::<anyhow::Result<_>>()?;
        return Ok(Executor::RampingVus { stages });
    }

    if let Some(n) = iterations {
        return Ok(Executor::Iterations { vus, iterations: n });
    }

    Ok(Executor::ConstantVus {
        vus,
        duration: parse_duration(duration)?,
    })
}

#[pymethods]
impl PySuite {
    /// An empty suite called `name`.
    #[new]
    fn new(name: &str) -> Self {
        PySuite {
            inner: Mutex::new(Suite::new(name)),
        }
    }

    /// The suite name.
    #[getter]
    fn name(&self) -> String {
        self.inner.lock().unwrap().name.clone()
    }

    /// Test names in registration order.
    #[getter]
    fn tests(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap()
            .tests
            .iter()
            .map(|t| t.name.clone())
            .collect()
    }

    /// Declares variables the suite needs; while one is missing or empty, its
    /// tests are skipped.
    fn requires(&self, names: Vec<String>) -> PyResult<()> {
        if names.iter().any(String::is_empty) {
            return Err(PyValueError::new_err("requires: a variable name is empty"));
        }

        self.inner.lock().unwrap().requires.extend(names);
        Ok(())
    }

    /// Pins the spec at `path` as contract `name`; `live_spec` is compared
    /// against it before the run, under `mode` (`tolerant` or `strict`).
    /// `service` names the service the operations are sent to.
    #[pyo3(signature = (name, path, live_spec=None, mode=None, service=None))]
    fn contract(
        &self,
        name: &str,
        path: &str,
        live_spec: Option<String>,
        mode: Option<&str>,
        service: Option<String>,
    ) -> PyResult<()> {
        let mut c = Contract::pinned(name, path).map_err(|e| rt_err(&e))?;
        if let Some(s) = service {
            c = c.service(s);
        }

        if let Some(u) = live_spec {
            c = c.live_spec(u);
        }

        if let Some(m) = mode {
            c = c.mode(m.parse::<Compat>().map_err(|e| rt_err(&e))?);
        }

        self.inner.lock().unwrap().add_contract(c);
        Ok(())
    }

    /// Registers fixture `name` in `scope` (`suite`, `test`, ...); `setup(cx)`
    /// returns its value and `teardown(cx)` runs when the scope ends.
    #[pyo3(signature = (name, scope, setup, teardown=None))]
    fn add_fixture(
        &self,
        name: &str,
        scope: &str,
        setup: Py<PyAny>,
        teardown: Option<Py<PyAny>>,
    ) -> PyResult<()> {
        let scope = parse_scope(scope)?;
        self.inner.lock().unwrap().add_fixture(
            name,
            scope,
            py_value_fn(setup),
            teardown.map(py_unit_fn),
        );
        Ok(())
    }

    /// kind: `before_all` | `after_all` | `before_each` | `after_each`
    fn add_hook(&self, kind: &str, f: Py<PyAny>) -> PyResult<()> {
        let kind: HookKind = kind.parse().map_err(|e| rt_err(&e))?;
        self.inner.lock().unwrap().add_hook(kind, py_unit_fn(f));
        Ok(())
    }

    /// Registers test `name` with `body(cx)` and its options.
    #[pyo3(signature = (name, body, parallel=false, resources=None, timeout_ms=None, setup=None, teardown=None, tags=None, interactive=false))]
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the Python keyword arguments of Suite.add_test"
    )]
    fn add_test(
        &self,
        name: &str,
        body: Py<PyAny>,
        parallel: bool,
        resources: Option<Vec<String>>,
        timeout_ms: Option<u64>,
        setup: Option<Py<PyAny>>,
        teardown: Option<Py<PyAny>>,
        tags: Option<Vec<String>>,
        interactive: bool,
    ) -> PyResult<()> {
        if parallel && interactive {
            return Err(PyValueError::new_err(
                "an interactive test cannot be parallel",
            ));
        }

        let mut opts = if parallel {
            TestOpts::parallel()
        } else {
            TestOpts::serial()
        };
        opts.resources = resources.unwrap_or_default();
        opts.timeout = timeout_ms.map(Duration::from_millis);
        opts.setup = setup.map(py_unit_fn);
        opts.teardown = teardown.map(py_unit_fn);
        opts.tags = tags.unwrap_or_default();
        opts.interactive = interactive;

        self.inner
            .lock()
            .unwrap()
            .add_test(name, opts, py_unit_fn(body));
        Ok(())
    }

    /// Runs the suite and returns the report as a dict (`report["passed"]`).
    #[pyo3(signature = (base_url, vars=None, lockfile=None, update_lock=false, check_drift=true, only=None, max_parallel=None, junit=None, quiet=false, interactive=None, signing_keys=None, signing_jwks=None))]
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the Python keyword arguments of Suite.run"
    )]
    fn run<'py>(
        &self,
        py: Python<'py>,
        base_url: String,
        vars: Option<&Bound<'py, PyDict>>,
        lockfile: Option<String>,
        update_lock: bool,
        check_drift: bool,
        only: Option<Vec<String>>,
        max_parallel: Option<usize>,
        junit: Option<String>,
        quiet: bool,
        interactive: Option<&str>,
        signing_keys: Option<&Bound<'py, PyDict>>,
        signing_jwks: Option<Vec<String>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let mut cfg = base_config(py, base_url, vars, interactive, signing_keys)?
            .signing_jwks(signing_jwks.unwrap_or_default())
            .quiet(quiet)
            .update_lock(update_lock);
        cfg.check_drift = check_drift;
        if let Some(l) = lockfile {
            cfg = cfg.lockfile(l);
        }

        if let Some(n) = max_parallel {
            cfg.max_parallel = n;
        }

        cfg.only = only.unwrap_or_default();

        let suite = self.inner.lock().unwrap().clone();
        let rt = runtime()?;
        let report = py.detach(move || rt.block_on(run_suite(&suite, &cfg)));
        if let Some(path) = junit {
            std::fs::write(&path, junit_xml(std::slice::from_ref(&report)))
                .map_err(|e| PyRuntimeError::new_err(format!("writing {path}: {e}")))?;
        }

        if !quiet {
            pyo3::types::PyModule::import(py, "sys")?
                .getattr("stderr")?
                .call_method1("write", (report.render(),))?;
        }

        report_dict(py, &report, report.passed())
    }

    /// Runs one test as a load scenario.
    /// Either `duration` ("10s"), `iterations` (shared budget) or `stages` ([("10s", 20), ("5s", 0)]).
    #[pyo3(signature = (test, base_url, vus=10, duration="10s", iterations=None, stages=None, thresholds=None, vars=None, validate_every=100, interactive=None, signing_keys=None, signing_jwks=None))]
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the Python keyword arguments of Suite.load"
    )]
    fn load<'py>(
        &self,
        py: Python<'py>,
        test: &str,
        base_url: String,
        vus: usize,
        duration: &str,
        iterations: Option<u64>,
        stages: Option<Vec<(String, usize)>>,
        thresholds: Option<Vec<String>>,
        vars: Option<&Bound<'py, PyDict>>,
        validate_every: u64,
        interactive: Option<&str>,
        signing_keys: Option<&Bound<'py, PyDict>>,
        signing_jwks: Option<Vec<String>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let mut cfg = base_config(py, base_url, vars, interactive, signing_keys)?
            .signing_jwks(signing_jwks.unwrap_or_default())
            .quiet(true);
        cfg.validate_every = validate_every;

        let executor = load_executor(vus, duration, iterations, stages).map_err(|e| rt_err(&e))?;
        let mut sc = Scenario::new(test, executor);
        for t in thresholds.unwrap_or_default() {
            sc.thresholds
                .push(Threshold::parse(&t).map_err(|e| rt_err(&e))?);
        }

        let plan = LoadPlan::new(self.inner.lock().unwrap().clone()).scenario(sc);
        let rt = runtime()?;
        let report = py.detach(move || rt.block_on(run_load(&plan, &cfg)));
        report_dict(py, &report, report.passed())
    }
}

/// A value unique across this run and concurrent runs: `prefix-<run>-<n>`.
#[pyfunction]
fn unique(prefix: &str) -> String {
    apitest::dsl::unique(prefix)
}

/// A unique e-mail address on the reserved `.test` TLD.
#[pyfunction]
fn unique_email(prefix: &str) -> String {
    apitest::dsl::unique_email(prefix)
}

/// A `hash`/`hmac` argument: text (hashed as UTF-8) or bytes.
#[derive(FromPyObject)]
enum Data {
    /// A `str`, as UTF-8.
    Text(String),
    /// `bytes`, `bytearray` or another buffer.
    Bytes(Vec<u8>),
}

impl Data {
    /// The bytes to hash.
    fn into_bytes(self) -> Vec<u8> {
        match self {
            Data::Text(s) => s.into_bytes(),
            Data::Bytes(b) => b,
        }
    }
}

/// `apitest.hash(alg, data)`: the hash of `data` with the named algorithm
/// (`md5`, `sha-1`, `sha-256`, `sha-512`), as bytes.
///
/// # Cryptography note
///
/// See [`apitest::script::hash`]: recomputes what the service under test
/// hashes; SHA-256 and SHA-512 keep a sufficient margin against Grover's
/// algorithm, MD5 and SHA-1 are for legacy headers only.
#[pyfunction]
fn hash<'py>(py: Python<'py>, alg: &str, data: Data) -> PyResult<Bound<'py, PyBytes>> {
    let sum = apitest::script::hash(alg, &data.into_bytes()).map_err(|e| rt_err(&e))?;
    Ok(PyBytes::new(py, &sum))
}

/// `apitest.hmac(alg, key, data)`: the HMAC of `data` under `key`, as bytes.
/// A text key is registered with the run's redactor.
///
/// # Cryptography note
///
/// See [`apitest::script::hmac`]: the key is the service's shared secret and
/// is masked; HMAC-SHA-256/512 keep a sufficient margin against Grover's
/// algorithm.
#[pyfunction]
fn hmac<'py>(py: Python<'py>, alg: &str, key: Data, data: Data) -> PyResult<Bound<'py, PyBytes>> {
    let mac = apitest::script::hmac(alg, &key.into_bytes(), &data.into_bytes())
        .map_err(|e| rt_err(&e))?;
    Ok(PyBytes::new(py, &mac))
}

/// `apitest.sign(alg, key, data)`: the signature of `data` under a private
/// key, as bytes. `alg` is a `signing_keys:` name (`ml-dsa-65`, `ed25519`,
/// …); a `str` key is PEM or base64 PKCS#8 (or the base64 ML-DSA seed) and
/// is registered with the run's redactor, `bytes` are DER or the raw seed.
///
/// # Cryptography note
///
/// See [`apitest::script::sign`]: signs as the suite's own client (an `OAuth2`
/// client assertion, a `DPoP` proof); ML-DSA is post-quantum.
#[pyfunction]
fn sign<'py>(py: Python<'py>, alg: &str, key: Data, data: Data) -> PyResult<Bound<'py, PyBytes>> {
    let key_is_text = matches!(key, Data::Text(_));
    let sig = apitest::script::sign(alg, &key.into_bytes(), key_is_text, &data.into_bytes())
        .map_err(|e| rt_err(&e))?;
    Ok(PyBytes::new(py, &sig))
}

/// `apitest.verify(alg, key, data, signature)`: whether `signature` is valid
/// for `data`. A `str` key is a PEM or base64 public key, or for
/// `hmac-sha256` the secret as UTF-8 (then masked); a `str` signature is
/// base64 or base64url, as in a JWS. `bytes` are taken as they are.
///
/// # Cryptography note
///
/// See [`apitest::script::verify`]: checks what the service under test
/// signed, through the same verifiers as response signatures.
#[pyfunction]
fn verify(alg: &str, key: Data, data: Data, signature: Data) -> PyResult<bool> {
    let key_is_text = matches!(key, Data::Text(_));
    let sig_is_text = matches!(signature, Data::Text(_));
    apitest::script::verify(
        alg,
        &key.into_bytes(),
        key_is_text,
        &data.into_bytes(),
        &signature.into_bytes(),
        sig_is_text,
    )
    .map_err(|e| rt_err(&e))
}

/// `apitest.base64url(data)`: base64url without padding, as in JWS and JWT.
#[pyfunction]
fn base64url(data: Data) -> String {
    apitest::digest::base64url(&data.into_bytes())
}

/// `apitest.hex(data)`: lowercase hex.
#[pyfunction]
fn hex(data: Data) -> String {
    apitest::digest::hex(&data.into_bytes())
}

/// `apitest.base64(data)`: base64 with padding.
#[pyfunction]
fn base64(data: Data) -> String {
    apitest::digest::base64(&data.into_bytes())
}

/// `apitest.sleep(seconds)`: waits like `time.sleep`, but raises
/// `RuntimeError` as soon as the test, fixture or hook it runs in timed out,
/// so a cancelled callback does not keep its thread. NaN and negative values
/// do not wait.
#[pyfunction]
fn sleep(py: Python<'_>, seconds: f64) -> PyResult<()> {
    let duration = Duration::try_from_secs_f64(seconds).unwrap_or_default();
    py.detach(|| apitest::script::sleep(duration))
        .map_err(|e| rt_err(&e))
}

/// The `apitest._native` extension module.
#[pymodule]
#[pyo3(name = "_native")]
fn native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PySuite>()?;
    m.add_class::<PyCtx>()?;
    m.add_class::<PyResponse>()?;
    m.add_function(wrap_pyfunction!(unique, m)?)?;
    m.add_function(wrap_pyfunction!(unique_email, m)?)?;
    m.add_function(wrap_pyfunction!(hash, m)?)?;
    m.add_function(wrap_pyfunction!(hmac, m)?)?;
    m.add_function(wrap_pyfunction!(hex, m)?)?;
    m.add_function(wrap_pyfunction!(base64, m)?)?;
    m.add_function(wrap_pyfunction!(base64url, m)?)?;
    m.add_function(wrap_pyfunction!(sign, m)?)?;
    m.add_function(wrap_pyfunction!(verify, m)?)?;
    m.add_function(wrap_pyfunction!(sleep, m)?)?;
    Ok(())
}
