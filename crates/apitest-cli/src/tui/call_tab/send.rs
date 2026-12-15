//! Sending the Call tab's request: the checks of `apitest call`, one
//! request in a suite-less context, and only masked text back.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use serde_json::{Map, Value};

use apitest::Ctx;
use apitest::call::{actor, path_query, summary, target};
use apitest::contract::Contract;
use apitest::http::{RequestOpts, Response};
use apitest::runner::RunConfig;

/// How long a call may take, a login included, as `apitest call`'s default.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(30);

/// What the configuration is called in messages: the TUI doesn't know
/// which file it came from.
const SOURCE: &str = "apitest.nova";

/// A request as the form describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Request {
    /// The service from `services:`.
    pub(crate) service: String,
    /// The actor to send as; `None` sends no configured credentials.
    pub(crate) actor: Option<String>,
    /// The contract and operation whose response schema checks the
    /// response; `None` for a request without one.
    pub(crate) op: Option<(String, String)>,
    /// The HTTP method.
    pub(crate) method: String,
    /// The path on the service, starting with `/`.
    pub(crate) path: String,
    /// The query pairs.
    pub(crate) query: Vec<(String, String)>,
    /// The headers.
    pub(crate) headers: Vec<(String, String)>,
    /// The JSON body, as text; empty for none.
    pub(crate) body: String,
}

/// A call's response, masked.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sent {
    /// The status code.
    pub(crate) status: u16,
    /// From sending until the whole body arrived, in milliseconds.
    pub(crate) ms: f64,
    /// The request and response lines, credentials hidden.
    pub(crate) lines: Vec<String>,
    /// The body: JSON, or the text as a string.
    pub(crate) body: Value,
    /// The check against the operation's response schema: `Ok` with the
    /// operation, `Err` with what is wrong; `None` without an operation.
    pub(crate) validation: Option<Result<String, String>>,
}

/// How a call ended: its response, or the error, masked.
pub(crate) type Outcome = Result<Sent, String>;

/// Sends `req` under `cfg` and masks what comes back with `cfg`'s
/// redactor. `contracts` are the loaded ones, for the validation.
pub(crate) async fn send(cfg: RunConfig, contracts: Vec<Arc<Contract>>, req: Request) -> Outcome {
    let redactor = cfg.redactor.clone();
    let mask = |e: anyhow::Error| redactor.redact(&format!("{e:#}"));
    let (cfg, resp) = respond(cfg, &req).await.map_err(mask)?;
    Ok(masked(&resp, &cfg, &req, &contracts))
}

/// Checks `req` as `apitest call` does, registers the credentials typed
/// for it, and sends it, giving up after [`TIMEOUT`].
///
/// # Errors
///
/// Fails on a refused request, a body that is not JSON, a failed login, a
/// connection error or the timeout.
async fn respond(mut cfg: RunConfig, req: &Request) -> Result<(RunConfig, Response)> {
    // Registered first: a refused request's error must not show a query secret.
    let mut query = req.query.clone();
    query.extend(path_query(&req.path));
    summary::register_secrets(&cfg.redactor, &req.headers, &query);
    target::check_request(&req.method, &req.path)?;
    target::check_service(&cfg, &req.service, SOURCE)?;
    if let Some(name) = &req.actor {
        actor::check(&cfg, name, &req.service, &req.headers, SOURCE)?;
    }

    // Only the actor this call uses must resolve, as in `apitest call`.
    cfg.actors
        .retain(|name, _| req.actor.as_ref() == Some(name));
    let opts = opts(req)?;
    let cx = Ctx::standalone(&cfg)?;
    let send = cx.request(&req.method, &req.path).opts(opts).send();
    let resp = tokio::time::timeout(TIMEOUT, send)
        .await
        .map_err(|_| anyhow!("no response within {} s", TIMEOUT.as_secs()))??;
    Ok((cfg, resp))
}

/// The request options of `req`.
///
/// # Errors
///
/// Fails when the body is not JSON.
fn opts(req: &Request) -> Result<RequestOpts> {
    let pairs = |p: &[(String, String)]| -> Map<String, Value> {
        p.iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect()
    };
    let json = match req.body.trim() {
        "" => None,
        text => Some(serde_json::from_str(text).context("the body is not valid JSON")?),
    };
    Ok(RequestOpts {
        service: Some(req.service.clone()),
        as_actor: req.actor.clone(),
        headers: pairs(&req.headers),
        query: pairs(&req.query),
        json,
        ..RequestOpts::default()
    })
}

/// `resp` as the tab shows it: every text through the redactor, the body
/// parsed again from its masked text, and checked against the operation.
fn masked(resp: &Response, cfg: &RunConfig, req: &Request, contracts: &[Arc<Contract>]) -> Sent {
    let r = &cfg.redactor;
    let lines = summary::summary(resp, cfg, req.actor.as_deref(), &req.query);
    let text = r.redact(&resp.text);
    let body = match &resp.body {
        Value::String(_) | Value::Null => Value::String(text),
        _ => serde_json::from_str(&text).unwrap_or(Value::String(text)),
    };
    let validation = req.op.as_ref().map(|(c, op)| {
        let id = format!("{c}:{op}");
        // A contract of its own: the loaded one records what runs validate.
        let contract = contracts.iter().find(|k| k.name == *c);
        let contract = contract.map(|k| Contract::from_spec(&k.name, k.pinned.clone()));
        let checked = contract.map(|k| k.validate_response(op, resp.status, &resp.body));
        match checked {
            Some(Ok(())) => Ok(r.redact(&id)),
            Some(Err(e)) => Err(r.redact(&format!("{e:#}"))),
            None => Err(r.redact(&format!("contract {c} is not loaded"))),
        }
    });
    Sent {
        status: resp.status,
        ms: resp.elapsed_ms,
        lines: lines.lines().map(|l| r.redact(l)).collect(),
        body,
        validation,
    }
}
