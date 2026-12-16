//! Contract pinning against `OpenAPI` documents.
//!
//! * [`Contract::pinned`] loads a checked-in spec (YAML or JSON, `OpenAPI` 3.0/3.1).
//! * Every `cx.call(contract, operationId)` validates the request body and the
//!   response (status must be documented, body must match the schema).
//! * The operations, parameters, request fields and statuses a suite actually
//!   uses are recorded and can be written to `apitest.lock` ([`Lockfile`]).
//! * Before a suite runs, the service's *live* spec is diffed against the pinned
//!   one, restricted to the used surface ([`Contract::diff`]). Breaking findings
//!   fail the suite.
//! * Instead of (or besides) the live spec, the pin can be diffed against named
//!   comparison specs ([`DriftTarget`]: files or URLs per environment, e.g. `dev`,
//!   `qa`, `prod` or a local branch), so the check needs no running service.

mod drift;
mod lockfile;
mod target;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub use drift::{DriftReport, Finding, Severity};
pub use lockfile::{LockedContract, Lockfile};
pub use target::{ALL, DriftTarget, LIVE, SpecSource};

use crate::http::RequestOpts;

/// HTTP methods an `OpenAPI` path item can define operations for, in the
/// order they are read.
const HTTP_METHODS: [&str; 7] = ["get", "put", "post", "delete", "patch", "head", "options"];

/// How many schema violations [`Contract::check`] lists in one error.
const MAX_REPORTED_VIOLATIONS: usize = 5;

/// How strictly the live spec must match the pinned one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compat {
    /// Additive changes (new optional fields, new operations, new statuses) are fine.
    #[default]
    Tolerant,
    /// Any change to the used surface is breaking, including new response properties.
    Strict,
}

impl std::str::FromStr for Compat {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "tolerant" => Ok(Compat::Tolerant),
            "strict" => Ok(Compat::Strict),
            o => bail!("unknown compat mode '{o}' (tolerant|strict)"),
        }
    }
}

/// A parsed `OpenAPI` document reduced to what matters for testing.
///
/// All local `$ref`s are inlined and `OpenAPI` 3.0 `nullable` is rewritten to
/// JSON Schema, so every schema in here can be fed to a validator as is.
#[derive(Debug, Clone)]
pub struct Spec {
    /// `info.title`, empty when missing.
    pub title: String,
    /// `info.version`, `?` when missing.
    pub version: String,
    /// Lowercase hex SHA-256 of the raw document bytes. Empty for documents
    /// built with [`Spec::from_value`] by callers that have no bytes.
    pub sha256: String,
    /// The path of `servers[0].url` with its variables at their defaults and
    /// without a trailing slash, e.g. `/api`. Empty when the spec names no
    /// server or the server has no path. Operation paths are below it.
    pub server_path: String,
    /// Operations keyed by [`Operation::id`].
    pub operations: BTreeMap<String, Operation>,
}

/// One operation (method + path) of a [`Spec`].
#[derive(Debug, Clone)]
pub struct Operation {
    /// The `operationId`, or `METHOD /path` when the spec gives none.
    pub id: String,
    /// Uppercase HTTP method, e.g. `POST`.
    pub method: String,
    /// Path template as written in the spec, e.g. `/invoices/{id}`.
    pub path: String,
    /// Path-item and operation parameters merged; an operation parameter
    /// replaces a path-item one with the same name and location.
    pub params: Vec<Param>,
    /// The request body, `None` when the operation documents none.
    pub body: Option<Body>,
    /// Status key (`"201"`, `"4XX"`, `"default"`) → JSON body schema (None = no JSON body).
    pub responses: BTreeMap<String, Option<Value>>,
}

/// One documented parameter of an [`Operation`].
#[derive(Debug, Clone)]
pub struct Param {
    /// Parameter name as sent on the wire.
    pub name: String,
    /// The `in` value: `path`, `query`, `header` or `cookie` (`query` when missing).
    pub location: String,
    /// Whether the parameter must be sent. Path parameters default to required.
    pub required: bool,
    /// JSON Schema of the value, `{}` when the spec gives none.
    pub schema: Value,
}

/// The request body of an [`Operation`].
#[derive(Debug, Clone)]
pub struct Body {
    /// Whether a body must be sent.
    pub required: bool,
    /// JSON Schema of the first JSON media type, `{}` when there is none.
    pub schema: Value,
}

impl Spec {
    /// Reads and parses a spec file. The extension (`.yaml`, `.yml`, `.json`)
    /// selects the parser; anything else tries JSON, then YAML.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be read or parsed (see [`Spec::from_bytes`]).
    pub fn from_file(path: &Path) -> Result<Spec> {
        let raw =
            std::fs::read(path).with_context(|| format!("reading spec {}", path.display()))?;
        Spec::from_bytes(&raw, path.extension().and_then(|e| e.to_str()))
            .with_context(|| format!("parsing spec {}", path.display()))
    }

    /// Parses a spec from raw bytes and records their SHA-256. `ext_hint` is a
    /// file extension without the dot (`yaml`, `yml`, `json`); with no or an
    /// unknown hint, JSON is tried first, then YAML.
    ///
    /// # Errors
    ///
    /// Fails when the bytes are neither valid JSON nor YAML, or when the
    /// document has no `paths` object.
    pub fn from_bytes(raw: &[u8], ext_hint: Option<&str>) -> Result<Spec> {
        let doc: Value = match ext_hint {
            Some("yaml" | "yml") => serde_saphyr::from_slice(raw)?,
            Some("json") => serde_json::from_slice(raw)?,
            _ => serde_json::from_slice(raw).or_else(|_| serde_saphyr::from_slice(raw))?,
        };
        let sha256 = crate::digest::hex(&Sha256::digest(raw));

        Spec::from_value(&doc, sha256)
    }

    /// Builds a spec from an already parsed document. `sha256` is stored as
    /// given in [`Spec::sha256`].
    ///
    /// # Errors
    ///
    /// Fails when the document has no `paths` object.
    pub fn from_value(doc: &Value, sha256: String) -> Result<Spec> {
        let resolved = resolve(doc, doc, &mut vec![]);
        let info = resolved.get("info").cloned().unwrap_or(Value::Null);
        let paths = resolved
            .get("paths")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("spec has no `paths`"))?;

        let mut operations = BTreeMap::new();
        for (path, item) in paths {
            for op in path_operations(path, item) {
                operations.insert(op.id.clone(), op);
            }
        }

        Ok(Spec {
            title: str_field(&info, "title", ""),
            version: str_field(&info, "version", "?"),
            sha256,
            server_path: server_path(&resolved),
            operations,
        })
    }
}

impl Operation {
    /// Finds the response key that documents `status` (exact, then `2XX`, then `default`).
    #[must_use]
    pub fn response_key(&self, status: u16) -> Option<&str> {
        let exact = status.to_string();
        let range = format!("{}XX", status / 100);
        [exact.as_str(), range.as_str(), "default"]
            .into_iter()
            .find_map(|k| self.responses.get_key_value(k).map(|(k, _)| k.as_str()))
            .or_else(|| {
                self.responses
                    .keys()
                    .find(|k| k.eq_ignore_ascii_case(&range))
                    .map(String::as_str)
            })
    }
}

/// The path of the document's first server URL; see [`Spec::server_path`].
/// Scheme, host and port of the server are not used: they come from the
/// configured base URL.
fn server_path(doc: &Value) -> String {
    let Some(server) = doc.pointer("/servers/0") else {
        return String::new();
    };

    let mut url = str_field(server, "url", "");
    if let Some(vars) = server.get("variables").and_then(Value::as_object) {
        for (name, var) in vars {
            url = url.replace(&format!("{{{name}}}"), &str_field(var, "default", ""));
        }
    }

    // `scheme://host/path` and protocol-relative `//host/path` carry a host
    // before the path; any other URL (`/api`, `api`) is all path.
    let authority = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .or_else(|| url.strip_prefix("//"));
    let path = match authority {
        Some(rest) => rest.find('/').map_or("", |i| &rest[i..]),
        None => url.as_str(),
    };
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_matches('/');
    if path.is_empty() {
        String::new()
    } else {
        format!("/{path}")
    }
}

/// The base URL of calls through a spec with [`Spec::server_path`]
/// `server_path`: `base` followed by that path, unless `base` already ends
/// with it (a base URL that was given with the prefix must not get it twice).
pub(crate) fn call_base(base: &str, server_path: &str) -> String {
    let base = base.trim_end_matches('/');
    let after_scheme = base.split_once("://").map_or(base, |(_, rest)| rest);
    let base_path = after_scheme.find('/').map_or("", |i| &after_scheme[i..]);
    if base_path.ends_with(server_path) {
        base.to_string()
    } else {
        format!("{base}{server_path}")
    }
}

/// All operations of one (already `$ref`-resolved) path item, in
/// [`HTTP_METHODS`] order.
fn path_operations(path: &str, item: &Value) -> Vec<Operation> {
    let shared_params = array_field(item, "parameters");
    HTTP_METHODS
        .iter()
        .filter_map(|method| {
            item.get(method)
                .map(|op| parse_operation(path, method, op, &shared_params))
        })
        .collect()
}

/// Builds one [`Operation`] from its `OpenAPI` object. `shared_params` are the
/// path item's parameters, which the operation's own parameters override.
fn parse_operation(path: &str, method: &str, op: &Value, shared_params: &[Value]) -> Operation {
    let id = op.get("operationId").and_then(Value::as_str).map_or_else(
        || format!("{} {path}", method.to_uppercase()),
        str::to_string,
    );
    let own_params = array_field(op, "parameters");
    let body = op.get("requestBody").map(|rb| Body {
        required: rb.get("required").and_then(Value::as_bool).unwrap_or(false),
        schema: json_schema_of(rb).unwrap_or(json!({})),
    });
    let responses = op
        .get("responses")
        .and_then(Value::as_object)
        .map(|r| {
            r.iter()
                .map(|(k, v)| (k.clone(), json_schema_of(v)))
                .collect()
        })
        .unwrap_or_default();

    Operation {
        id,
        method: method.to_uppercase(),
        path: path.to_string(),
        params: merge_params(shared_params.iter().chain(&own_params)),
        body,
        responses,
    }
}

/// Parses parameters in order; a later parameter replaces an earlier one with
/// the same name and location.
fn merge_params<'a>(raw: impl Iterator<Item = &'a Value>) -> Vec<Param> {
    let mut params: Vec<Param> = vec![];
    for p in raw {
        let param = parse_param(p);
        params.retain(|q| !(q.name == param.name && q.location == param.location));
        params.push(param);
    }

    params
}

/// Builds a [`Param`] from its `OpenAPI` object, filling in the defaults
/// documented on its fields.
fn parse_param(p: &Value) -> Param {
    let location = str_field(p, "in", "query");
    Param {
        name: str_field(p, "name", ""),
        required: p
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(location == "path"),
        schema: p.get("schema").cloned().unwrap_or(json!({})),
        location,
    }
}

/// The string at `v[key]`, or `default` when it is missing or not a string.
fn str_field(v: &Value, key: &str, default: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_string()
}

/// A copy of the array at `v[key]`, or an empty vector.
fn array_field(v: &Value, key: &str) -> Vec<Value> {
    v.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The schema of the first JSON media type (`application/json…` or `…+json`)
/// in a request body or response object's `content`.
fn json_schema_of(v: &Value) -> Option<Value> {
    let content = v.get("content")?.as_object()?;
    content
        .iter()
        .find(|(ct, _)| ct.starts_with("application/json") || ct.ends_with("+json"))
        .and_then(|(_, m)| m.get("schema").cloned())
}

/// Inlines local `$ref`s and rewrites `OpenAPI` 3.0 `nullable` into JSON Schema.
///
/// `root` is the whole document `$ref` pointers resolve against. `open` holds
/// the `$ref`s being inlined right now: a `$ref` back to one of them (a
/// recursive schema) becomes `{}`, which accepts anything, so the result stays
/// finite. `example`/`examples` keys are dropped, since they are payloads, not
/// schema.
fn resolve<'a>(v: &'a Value, root: &'a Value, open: &mut Vec<&'a str>) -> Value {
    match v {
        Value::Object(o) => {
            if let Some(r) = o.get("$ref").and_then(Value::as_str)
                && let Some(ptr) = r.strip_prefix('#')
                && let Some(target) = root.pointer(ptr)
            {
                if open.contains(&r) {
                    return json!({});
                }

                open.push(r);
                let inlined = resolve(target, root, open);
                open.pop();
                return with_nullable_sibling(inlined, o);
            }

            let mut out: Map<String, Value> = o
                .iter()
                .filter(|(k, _)| *k != "example" && *k != "examples")
                .map(|(k, val)| (k.clone(), resolve(val, root, open)))
                .collect();
            rewrite_nullable(&mut out);
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| resolve(x, root, open)).collect()),
        other => other.clone(),
    }
}

/// Applies a `nullable: true` next to a `$ref` (in `reference`) to the
/// `inlined` target. Other siblings of a `$ref` are dropped, as `OpenAPI` 3.0
/// says.
fn with_nullable_sibling(inlined: Value, reference: &Map<String, Value>) -> Value {
    match inlined {
        Value::Object(mut target) if reference.get("nullable") == Some(&Value::Bool(true)) => {
            target.insert("nullable".into(), Value::Bool(true));
            rewrite_nullable(&mut target);
            Value::Object(target)
        }
        other => other,
    }
}

/// Rewrites `nullable: true` into JSON Schema and drops the `nullable` key.
///
/// A `type` of one name `t` becomes `[t, "null"]`, and a list of types gets
/// `"null"` added, so the drift check still sees the types. Any other
/// schema, such as an `allOf`, becomes `{anyOf: [schema, {type: "null"}]}`.
fn rewrite_nullable(schema: &mut Map<String, Value>) {
    if schema.remove("nullable") != Some(Value::Bool(true)) {
        return;
    }

    match schema.get_mut("type") {
        Some(Value::String(t)) => {
            let t = std::mem::take(t);
            schema.insert("type".into(), json!([t, "null"]));
        }
        Some(Value::Array(types)) => {
            if !types.contains(&json!("null")) {
                types.push(json!("null"));
            }
        }
        _ => {
            let inner = std::mem::take(schema);
            schema.insert(
                "anyOf".into(),
                json!([Value::Object(inner), { "type": "null" }]),
            );
        }
    }
}

/// What a suite actually used from one operation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpUsage {
    /// The [`Operation::id`].
    pub op: String,
    /// Names of the path and query parameters the suite sent.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub params: BTreeSet<String>,
    /// Top-level keys of the JSON object bodies the suite sent.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub request_fields: BTreeSet<String>,
    /// HTTP statuses the service answered with.
    #[serde(default)]
    pub statuses: BTreeSet<u16>,
}

impl OpUsage {
    /// What a request to operation `id` uses: its path and query parameters
    /// and the top-level fields of its JSON body.
    pub(crate) fn of_request(id: &str, opts: &RequestOpts) -> Self {
        let mut used = OpUsage {
            op: id.into(),
            ..Default::default()
        };
        used.params.extend(opts.path.keys().cloned());
        used.params.extend(opts.query.keys().cloned());
        if let Some(Value::Object(o)) = &opts.json {
            used.request_fields.extend(o.keys().cloned());
        }

        used
    }

    /// That operation `id` answered with `status`.
    pub(crate) fn of_status(id: &str, status: u16) -> Self {
        OpUsage {
            op: id.into(),
            statuses: BTreeSet::from([status]),
            ..Default::default()
        }
    }
}

/// Where the service's *current* spec comes from.
#[derive(Debug, Clone)]
pub enum LiveSpec {
    /// Absolute URL, or a path relative to the run's base URL (e.g. `/openapi.json`).
    Url(String),
    /// An in-process document, e.g. `serde_json::to_value(ApiDoc::openapi())` with utoipa.
    Document(Value),
}

/// A pinned contract bound to a suite.
///
/// Usage recording and the validator cache sit behind mutexes, so one
/// contract can be shared by concurrently running tests.
pub struct Contract {
    /// Name used in messages, as the lockfile key and as the default service name.
    pub name: String,
    /// Path of the pinned spec file; empty for [`Contract::from_spec`].
    pub spec_path: PathBuf,
    /// The pinned spec every request and response is validated against.
    pub pinned: Spec,
    /// Where to get the live spec for drift detection; `None` skips it.
    pub live_spec: Option<LiveSpec>,
    /// Service whose base URL this contract's operations are sent to (see `RunConfig::services`).
    pub service: Option<String>,
    /// How strictly drift is judged.
    pub mode: Compat,
    /// Recorded usage keyed by [`Operation::id`].
    usage: Mutex<BTreeMap<String, OpUsage>>,
    /// Compiled validators keyed by `<op>#request` or `<op>#<status key>`, so
    /// each schema compiles once.
    validators: Mutex<HashMap<String, Arc<jsonschema::Validator>>>,
    /// Operation id and status of the 2xx responses that came with a JSON object or array the
    /// pinned spec has no schema for.
    unvalidated: Mutex<BTreeSet<(String, u16)>>,
}

impl std::fmt::Debug for Contract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Contract")
            .field("name", &self.name)
            .field("version", &self.pinned.version)
            .field("spec", &self.spec_path)
            .finish_non_exhaustive()
    }
}

impl Contract {
    /// Loads a pinned spec from disk.
    ///
    /// # Errors
    ///
    /// Fails when the spec cannot be read or parsed (see [`Spec::from_file`]).
    pub fn pinned(name: &str, spec: impl AsRef<Path>) -> Result<Contract> {
        let spec_path = spec.as_ref().to_path_buf();
        let pinned = Spec::from_file(&spec_path)?;
        Ok(Contract {
            spec_path,
            ..Contract::from_spec(name, pinned)
        })
    }

    /// Pins an already loaded spec. [`Contract::spec_path`] stays empty, so the
    /// contract cannot be recorded in a lockfile relative to its file.
    #[must_use]
    pub fn from_spec(name: &str, pinned: Spec) -> Contract {
        Contract {
            name: name.into(),
            spec_path: PathBuf::new(),
            pinned,
            live_spec: None,
            service: None,
            mode: Compat::Tolerant,
            usage: Mutex::default(),
            validators: Mutex::default(),
            unvalidated: Mutex::default(),
        }
    }

    /// Where to fetch the service's current spec from before the suite runs
    /// (an absolute URL, or a reference resolved against the service's base URL
    /// like a link: `/openapi.json` is relative to its origin, `openapi.json`
    /// to its path).
    #[must_use]
    pub fn live_spec(mut self, url: impl Into<String>) -> Self {
        self.live_spec = Some(LiveSpec::Url(url.into()));
        self
    }

    /// Uses an in-process `OpenAPI` document as the live spec. With utoipa:
    /// `.live_document(serde_json::to_value(ApiDoc::openapi())?)`.
    #[must_use]
    pub fn live_document(mut self, doc: Value) -> Self {
        self.live_spec = Some(LiveSpec::Document(doc));
        self
    }

    /// Sends this contract's operations to a named service (default: the service named
    /// like the contract, if configured, else the base URL).
    #[must_use]
    pub fn service(mut self, name: impl Into<String>) -> Self {
        self.service = Some(name.into());
        self
    }

    /// Sets how strictly drift is judged; see [`Compat`].
    #[must_use]
    pub fn mode(mut self, mode: Compat) -> Self {
        self.mode = mode;
        self
    }

    /// Looks up a pinned operation by id.
    ///
    /// # Errors
    ///
    /// Fails when the pinned spec has no operation `id`; the message names the
    /// contract, its version and spec file.
    pub fn operation(&self, id: &str) -> Result<&Operation> {
        self.pinned.operations.get(id).ok_or_else(|| {
            anyhow!(
                "operation '{id}' is not in pinned contract '{}' v{} ({})",
                self.name,
                self.pinned.version,
                self.spec_path.display()
            )
        })
    }

    /// A snapshot of the usage recorded so far, sorted by operation id.
    ///
    /// # Panics
    ///
    /// Panics when the usage lock is poisoned, i.e. a thread panicked while
    /// recording usage.
    #[must_use]
    pub fn usage(&self) -> Vec<OpUsage> {
        self.usage.lock().unwrap().values().cloned().collect()
    }

    /// The 2xx responses that came with a JSON object or array the pinned spec gives no schema
    /// for (often only an `example`), as operation id and status. Their bodies
    /// were not validated.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned, i.e. a thread panicked while
    /// validating a response.
    #[must_use]
    pub fn unvalidated(&self) -> Vec<(String, u16)> {
        self.unvalidated.lock().unwrap().iter().cloned().collect()
    }

    /// Adds `used` to the usage recorded for its operation.
    pub(crate) fn record(&self, used: OpUsage) {
        let mut usage = self.usage.lock().unwrap();
        let e = usage_entry(&mut usage, &used.op);
        e.params.extend(used.params);
        e.request_fields.extend(used.request_fields);
        e.statuses.extend(used.statuses);
    }

    /// The compiled validator for `schema`, cached under `key`.
    fn validator(&self, key: String, schema: &Value) -> Result<Arc<jsonschema::Validator>> {
        let mut cache = self.validators.lock().unwrap();
        if let Some(v) = cache.get(&key) {
            return Ok(v.clone());
        }

        let v = Arc::new(
            jsonschema::validator_for(schema)
                .map_err(|e| anyhow!("invalid schema in contract {key}: {e}"))?,
        );
        cache.insert(key, v.clone());
        Ok(v)
    }

    /// Validates `instance` against `schema` (cached under `key`). `what`
    /// describes the instance in the error, which lists up to
    /// [`MAX_REPORTED_VIOLATIONS`] violations with their JSON paths. With
    /// `mask`, the violations name the broken rule but not the value, which
    /// may be a secret (an API key in a header or query parameter).
    fn check(
        &self,
        key: String,
        what: &str,
        schema: &Value,
        instance: &Value,
        mask: bool,
    ) -> Result<()> {
        let v = self.validator(key, schema)?;
        let errors: Vec<String> = v
            .iter_errors(instance)
            .take(MAX_REPORTED_VIOLATIONS)
            .map(|e| {
                let p = e.instance_path().to_string();
                let p = if p.is_empty() { "<root>".into() } else { p };
                if mask {
                    format!("  - {p}: {}", e.masked())
                } else {
                    format!("  - {p}: {e}")
                }
            })
            .collect();
        if errors.is_empty() {
            return Ok(());
        }

        bail!(
            "contract violation: {what} does not match pinned '{}' v{}:\n{}",
            self.name,
            self.pinned.version,
            errors.join("\n")
        )
    }

    /// Validates a request body against operation `id`'s pinned request
    /// schema. Operations without a documented body accept anything.
    pub(crate) fn validate_request(&self, id: &str, body: &Value) -> Result<()> {
        let op = self.operation(id)?;
        match &op.body {
            Some(b) => self.check(
                format!("{id}#request"),
                &format!("request body of {id}"),
                &b.schema,
                body,
                false,
            ),
            None => Ok(()),
        }
    }

    /// Checks what a call sends for operation `id`'s documented path, query
    /// and header parameters: a required one must be there, and a given value
    /// must match the parameter's schema. Cookie parameters are not checked,
    /// nor are the header parameters [`UNCHECKED_HEADERS`], neither for
    /// presence nor for their value.
    pub(crate) fn validate_params(
        &self,
        id: &str,
        path: &Map<String, Value>,
        query: &Map<String, Value>,
        headers: &[(String, String)],
    ) -> Result<()> {
        for p in &self.operation(id)?.params {
            let given = match p.location.as_str() {
                "path" => path.get(&p.name).cloned(),
                "query" => query.get(&p.name).cloned(),
                "header"
                    if !UNCHECKED_HEADERS
                        .iter()
                        .any(|h| p.name.eq_ignore_ascii_case(h)) =>
                {
                    headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&p.name))
                        .map(|(_, v)| Value::String(v.clone()))
                }
                _ => continue,
            };
            match given {
                Some(value) => self.check_param(id, p, &value)?,
                None if p.required => bail!(
                    "contract violation: missing required {} parameter '{}' for {id} (pinned '{}' v{})",
                    p.location,
                    p.name,
                    self.name,
                    self.pinned.version
                ),
                None => {}
            }
        }

        Ok(())
    }

    /// Validates one parameter value against its schema. A parameter travels
    /// as text, so a value passes if either its JSON form or its text form
    /// does (`"5"` for an integer, `5` for a string).
    fn check_param(&self, id: &str, p: &Param, value: &Value) -> Result<()> {
        // shortcut: array and object parameters are skipped, their wire form depends on
        // `style`/`explode`; check them once the request side serialises those styles.
        if value.is_array() || value.is_object() || is_compound(&p.schema) {
            return Ok(());
        }

        let key = format!("{id}#{}:{}", p.location, p.name);
        let other = match value {
            Value::String(s) => serde_json::from_str(s)
                .ok()
                .filter(|v: &Value| !v.is_string()),
            v => Some(Value::String(v.to_string())),
        };
        if other.is_some_and(|o| {
            self.validator(key.clone(), &p.schema)
                .is_ok_and(|v| v.is_valid(&o))
        }) {
            return Ok(());
        }

        let what = format!("{} parameter '{}' of {id}", p.location, p.name);
        self.check(key, &what, &p.schema, value, true)
    }

    /// Validates a response: `status` must be documented for operation `id`,
    /// and `body` must match its JSON schema if it has one.
    ///
    /// # Errors
    ///
    /// Fails on an unknown operation, an undocumented status, or a body that
    /// breaks the schema; the error names what and where.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned, i.e. a thread panicked while
    /// validating a response.
    pub fn validate_response(&self, id: &str, status: u16, body: &Value) -> Result<()> {
        let op = self.operation(id)?;
        let Some(key) = op.response_key(status) else {
            let documented: Vec<&str> = op.responses.keys().map(String::as_str).collect();
            bail!(
                "contract violation: {id} returned status {status}, which pinned '{}' v{} does not document (documented: {})",
                self.name,
                self.pinned.version,
                documented.join(", ")
            );
        };

        if let Some(schema) = op.responses.get(key).cloned().flatten() {
            return self.check(
                format!("{id}#{key}"),
                &format!("response {status} of {id}"),
                &schema,
                body,
                false,
            );
        }

        // Error responses rarely carry a schema; only a JSON success body
        // nobody checked is a gap worth reporting. Text that is not JSON (an
        // HTML page, CSV) could not be held against a schema anyway.
        if (200..300).contains(&status) && (body.is_object() || body.is_array()) {
            let mut unvalidated = self.unvalidated.lock().unwrap();
            unvalidated.insert((id.to_string(), status));
        }

        Ok(())
    }
}

/// Header parameters a spec may list but that `OpenAPI` tells tools to ignore
/// (they are described by the security schemes and media types instead).
const UNCHECKED_HEADERS: [&str; 3] = ["Accept", "Content-Type", "Authorization"];

/// Whether `schema` has the type `array` or `object`, alone or in a type list.
fn is_compound(schema: &Value) -> bool {
    let compound = |t: &Value| matches!(t.as_str(), Some("array" | "object"));
    match schema.get("type") {
        Some(Value::Array(types)) => types.iter().any(compound),
        Some(t) => compound(t),
        None => false,
    }
}

/// The usage entry of operation `id`, created empty on first use.
fn usage_entry<'a>(usage: &'a mut BTreeMap<String, OpUsage>, id: &str) -> &'a mut OpUsage {
    usage.entry(id.to_string()).or_insert_with(|| OpUsage {
        op: id.into(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    /// A contract around `doc`, for validation tests.
    fn contract_of(doc: &Value) -> Contract {
        Contract::from_spec("api", Spec::from_value(doc, String::new()).unwrap())
    }

    #[test]
    fn parameters_are_checked_for_presence_and_schema() {
        let c = contract_of(&json!({
            "info": { "version": "1" },
            "paths": { "/events/{id}": { "get": { "operationId": "getEvents", "responses": {}, "parameters": [
                { "name": "id", "in": "path", "schema": { "type": "integer" } },
                { "name": "start", "in": "query", "required": true, "schema": { "type": "string" } },
                { "name": "dir", "in": "query", "schema": { "$ref": "#/components/schemas/Dir" } },
                { "name": "tags", "in": "query", "schema": { "type": "array" } },
                { "name": "labels", "in": "query", "schema": { "type": ["array", "null"] } },
                { "name": "X-Tenant", "in": "header", "required": true },
                { "name": "Authorization", "in": "header", "required": true }
            ] } } },
            "components": { "schemas": { "Dir": { "enum": ["forward", "backward"] } } }
        }));
        let map = |v: Value| v.as_object().unwrap().clone();
        let tenant = [("x-tenant".to_string(), "t1".to_string())];
        let check = |path: Value, query: Value, headers: &[(String, String)]| {
            c.validate_params("getEvents", &map(path), &map(query), headers)
                .map_err(|e| e.to_string())
        };

        // Text and JSON forms both pass; the array parameters are not judged.
        let ok = json!({ "start": 5, "dir": "forward", "tags": "a,b", "labels": "x" });
        assert_eq!(check(json!({ "id": "7" }), ok, &tenant), Ok(()));

        let e = check(json!({ "id": 7 }), json!({}), &tenant).unwrap_err();
        assert!(
            e.contains("missing required query parameter 'start' for getEvents"),
            "{e}"
        );
        let e = check(json!({ "id": 7 }), json!({ "start": "a" }), &[]).unwrap_err();
        assert!(
            e.contains("missing required header parameter 'X-Tenant'"),
            "{e}"
        );
        let e = check(json!({ "id": "x" }), json!({ "start": "a" }), &tenant).unwrap_err();
        assert!(e.contains("path parameter 'id' of getEvents"), "{e}");
        let e = check(
            json!({ "id": 7 }),
            json!({ "start": "a", "dir": "next" }),
            &tenant,
        )
        .unwrap_err();
        assert!(
            e.contains("query parameter 'dir' of getEvents") && e.contains("forward"),
            "{e}"
        );
    }

    #[test]
    fn parameter_violations_do_not_quote_the_value() {
        let c = contract_of(&json!({
            "info": { "version": "1" },
            "paths": { "/me": { "get": { "operationId": "getMe", "responses": {}, "parameters": [
                { "name": "X-Api-Key", "in": "header", "schema": { "type": "string", "pattern": "^[a-f0-9]{32}$" } }
            ] } } }
        }));
        let headers = [("x-api-key".to_string(), "sk_live_s3cr3tvalue".to_string())];

        let e = c
            .validate_params("getMe", &Map::new(), &Map::new(), &headers)
            .unwrap_err()
            .to_string();

        assert!(!e.contains("sk_live_s3cr3tvalue"), "{e}");
        assert!(
            e.contains("header parameter 'X-Api-Key' of getMe")
                && e.contains("does not match \"^[a-f0-9]{32}$\""),
            "{e}"
        );
    }

    #[test]
    fn the_first_server_gives_the_path_prefix() {
        let prefix = |servers: Value| {
            let doc = json!({ "paths": {}, "servers": servers });
            Spec::from_value(&doc, String::new()).unwrap().server_path
        };

        let port = json!({ "port": { "default": "8081" }, "base": { "default": "v2" } });
        assert_eq!(
            prefix(json!([{ "url": "http://localhost:{port}/api/{base}/", "variables": port }])),
            "/api/v2"
        );
        assert_eq!(
            prefix(json!([{ "url": "/api" }, { "url": "/other" }])),
            "/api"
        );
        assert_eq!(prefix(json!([{ "url": "api" }])), "/api");
        assert_eq!(prefix(json!([{ "url": "//api.example.com/v1" }])), "/v1");
        assert_eq!(prefix(json!([{ "url": "//api.example.com" }])), "");
        // Relative to where the spec is served: the variable is a path segment.
        let version = json!({ "version": { "default": "v2" } });
        assert_eq!(
            prefix(json!([{ "url": "{version}/api", "variables": version }])),
            "/v2/api"
        );
        assert_eq!(prefix(json!([{ "url": "https://h.test" }])), "");
        assert_eq!(prefix(json!([{ "url": "/" }])), "");
        assert_eq!(prefix(json!([])), "");
    }

    #[test]
    fn the_prefix_is_added_to_the_base_url_once() {
        assert_eq!(
            call_base("http://h.test:8081", "/api"),
            "http://h.test:8081/api"
        );
        assert_eq!(
            call_base("http://h.test:8081/", "/api"),
            "http://h.test:8081/api"
        );
        assert_eq!(
            call_base("http://h.test:8081/api", "/api"),
            "http://h.test:8081/api"
        );
        assert_eq!(
            call_base("http://h.test/gw", "/api"),
            "http://h.test/gw/api"
        );
        assert_eq!(call_base("http://h.test/gw/", ""), "http://h.test/gw");
        // A host that happens to end like the prefix is not a prefix.
        assert_eq!(call_base("http://my/api", "/api"), "http://my/api");
        assert_eq!(
            call_base("http://x.test/api", "/x.test/api"),
            "http://x.test/api/x.test/api"
        );
    }

    #[test]
    fn a_success_body_without_a_schema_is_remembered_once() {
        let doc = json!({
            "info": { "version": "1" },
            "paths": { "/e": { "post": { "operationId": "createEvent", "responses": {
                "200": { "content": { "application/json": { "example": { "id": 1 } } } },
                "204": { "description": "nothing" },
                "404": { "description": "gone" }
            } } } }
        });
        let c = Contract::from_spec("api", Spec::from_value(&doc, String::new()).unwrap());

        for (status, body) in [(200, json!({ "id": 1 })), (200, json!({ "id": 2 }))] {
            c.validate_response("createEvent", status, &body).unwrap();
        }
        c.validate_response("createEvent", 204, &json!("<html/>"))
            .unwrap();
        c.validate_response("createEvent", 204, &Value::Null)
            .unwrap();
        c.validate_response("createEvent", 404, &json!("gone"))
            .unwrap();

        assert_eq!(c.unvalidated(), [("createEvent".to_string(), 200)]);
    }

    /// `nullable` next to `allOf` or a `$ref` lets `null` through, as next
    /// to a plain `type`.
    #[test]
    fn nullable_allof_ref_accepts_null() {
        let user = json!({ "$ref": "#/components/schemas/User" });
        let doc = json!({
            "info": { "version": "1" },
            "paths": { "/u": { "get": { "operationId": "getU", "responses": {
                "200": { "content": { "application/json": { "schema": { "type": "object", "properties": {
                    "composed": { "allOf": [user], "nullable": true },
                    "referenced": { "$ref": "#/components/schemas/User", "nullable": true },
                    "either": { "type": ["string", "integer"], "nullable": true },
                    "already": { "type": ["string", "null"], "nullable": true }
                } } } } }
            } } } },
            "components": { "schemas": { "User": {
                "type": "object", "properties": { "id": { "type": "integer" } }, "required": ["id"]
            } } }
        });
        let c = contract_of(&doc);

        let nulls =
            json!({ "composed": null, "referenced": null, "either": null, "already": null });
        c.validate_response("getU", 200, &nulls).unwrap();
        let users = json!({ "composed": { "id": 1 }, "referenced": { "id": 2 }, "either": 3 });
        c.validate_response("getU", 200, &users).unwrap();
        let bad = json!({ "composed": { "id": "x" } });
        assert!(c.validate_response("getU", 200, &bad).is_err());
    }

    /// [`crate::digest::hex`] writes what the old `{:02x}` fold wrote, so
    /// pinned hashes and cache keys stay the same.
    #[test]
    fn spec_hashes_are_lowercase_hex() {
        let spec = Spec::from_bytes(br#"{"paths":{}}"#, Some("json")).unwrap();
        let old = Sha256::digest(br#"{"paths":{}}"#)
            .iter()
            .fold(String::new(), |mut hex, b| {
                write!(hex, "{b:02x}").expect("writing into a String does not fail");
                hex
            });
        assert_eq!(spec.sha256, old);
    }

    #[test]
    fn a_schema_that_refers_to_itself_twice_stays_small() {
        // Inlined level by level this would double 32 times.
        let doc = json!({
            "info": { "version": "1" },
            "paths": { "/t": { "get": { "operationId": "getT", "responses": { "200": {
                "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Tree" } } }
            } } } } },
            "components": { "schemas": { "Tree": { "type": "object", "properties": {
                "left": { "$ref": "#/components/schemas/Tree" },
                "right": { "$ref": "#/components/schemas/Tree" }
            } } } }
        });

        let spec = Spec::from_value(&doc, String::new()).unwrap();
        let schema = spec.operations["getT"].responses["200"].clone().unwrap();
        assert_eq!(
            schema,
            json!({ "type": "object", "properties": { "left": {}, "right": {} } })
        );
    }
}
