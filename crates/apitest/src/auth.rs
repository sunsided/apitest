//! Authentication as data.
//!
//! ```no_run
//! # use apitest::prelude::*;
//! # fn demo(cx: &Ctx, token: &str, key: &str, token_url: &str, id: &str, secret: &str) -> Result<()> {
//! let static_token = Actor::on("hub").bearer(token);
//! let basic = Actor::on("hub").basic("user", "pw");
//! let any_header = Actor::on("hub").api_key("X-Api-Key", key);
//! let lazy_login = Actor::on("hub").login("admin@hub.test", "secret"); // via the service's LoginFlow
//! let oauth = Actor::on("reports").client_credentials(ClientCredentials::new(token_url, id, secret));
//! let named = actor("hub_admin")?; // from apitest.nova / RunConfig
//! cx.bearer(token); // everything in this scope
//! # Ok(())
//! # }
//! ```
//!
//! Dynamic credentials (`login`, `client_credentials`) are resolved when a request
//! is sent, cached per service + identity for the run (one login, even with many
//! parallel requests), refreshed before they expire, and re-acquired once if the
//! service answers `401` (e.g. because a test revoked the token).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::context::Ctx;
use crate::digest::{base64, hex};
use crate::http::{Request, Response};
use crate::redact::Redactor;

/// How an actor authenticates.
///
/// String fields may contain `${NAME}` placeholders; they are resolved from run
/// variables or the environment when a request is sent (see [`interpolate`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Auth {
    /// No credentials of its own: the request falls back to the scope's auth, or
    /// goes out unauthenticated.
    #[default]
    None,
    /// `Authorization: Bearer <token>`.
    Bearer {
        /// The token, without the `Bearer ` prefix.
        token: String,
    },
    /// `Authorization: Basic base64(username:password)`.
    Basic {
        /// User name; must not contain `:`.
        username: String,
        /// Password, sent base64-encoded (not encrypted).
        password: String,
    },
    /// Any header, e.g. `X-Api-Key: …`.
    Header {
        /// Header name, sent as given.
        name: String,
        /// Header value, sent as given.
        value: String,
    },
    /// Username/password exchanged for a token via the service's [`LoginFlow`].
    Login {
        /// Service to log in on; `None` means the actor's service.
        service: Option<String>,
        /// Substituted for `{username}` in the login body.
        username: String,
        /// Substituted for `{password}` in the login body.
        password: String,
    },
    /// OAuth 2.0 client-credentials grant.
    ClientCredentials(ClientCredentials),
}

impl Auth {
    /// `Authorization: Bearer <token>`.
    #[must_use]
    pub fn bearer(token: impl Into<String>) -> Auth {
        Auth::Bearer {
            token: token.into(),
        }
    }

    /// HTTP Basic auth.
    #[must_use]
    pub fn basic(username: impl Into<String>, password: impl Into<String>) -> Auth {
        Auth::Basic {
            username: username.into(),
            password: password.into(),
        }
    }

    /// The credential as an arbitrary header (`X-Api-Key`, ...).
    #[must_use]
    pub fn header(name: impl Into<String>, value: impl Into<String>) -> Auth {
        Auth::Header {
            name: name.into(),
            value: value.into(),
        }
    }

    /// A lazy login on `service` through its [`LoginFlow`].
    #[must_use]
    pub fn login(service: &str, username: impl Into<String>, password: impl Into<String>) -> Auth {
        Auth::Login {
            service: Some(service.into()),
            username: username.into(),
            password: password.into(),
        }
    }

    /// Every string field that may hold `${NAME}`: its path under `auth.`, its
    /// template, and whether it holds a secret (and must be masked in output).
    pub(crate) fn template_fields(&self) -> Vec<TemplateField<'_>> {
        match self {
            Auth::None => vec![],
            Auth::Bearer { token } => vec![TemplateField::new("auth.token", token, true)],
            Auth::Basic { username, password }
            | Auth::Login {
                username, password, ..
            } => vec![
                TemplateField::new("auth.username", username, false),
                TemplateField::new("auth.password", password, true),
            ],
            Auth::Header { value, .. } => vec![TemplateField::new("auth.value", value, true)],
            Auth::ClientCredentials(c) => c.template_fields(),
        }
    }

    /// Whether the header comes from a request to another endpoint (login or
    /// token), so it is cached and may need re-acquiring after a `401`.
    pub(crate) fn is_dynamic(&self) -> bool {
        matches!(self, Auth::Login { .. } | Auth::ClientCredentials(_))
    }

    /// Replaces `${NAME}` in all string fields with variables / environment values.
    ///
    /// Header names and the login service are taken literally.
    pub(crate) fn interpolated(&self, cx: &Ctx) -> Result<Auth> {
        let i = |s: &String| interpolate(s, cx);
        Ok(match self {
            Auth::None => Auth::None,
            Auth::Bearer { token } => Auth::Bearer { token: i(token)? },
            Auth::Basic { username, password } => Auth::Basic {
                username: i(username)?,
                password: i(password)?,
            },
            Auth::Header { name, value } => Auth::Header {
                name: name.clone(),
                value: i(value)?,
            },
            Auth::Login {
                service,
                username,
                password,
            } => Auth::Login {
                service: service.clone(),
                username: i(username)?,
                password: i(password)?,
            },
            Auth::ClientCredentials(c) => Auth::ClientCredentials(ClientCredentials {
                token_url: i(&c.token_url)?,
                client_id: i(&c.client_id)?,
                client_secret: i(&c.client_secret)?,
                scope: c.scope.as_ref().map(i).transpose()?,
                audience: c.audience.as_ref().map(i).transpose()?,
                basic_auth: c.basic_auth,
            }),
        })
    }
}

/// OAuth 2.0 client credentials (RFC 6749 §4.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientCredentials {
    /// Absolute URL of the token endpoint (not resolved against a service).
    pub token_url: String,
    /// OAuth client id.
    pub client_id: String,
    /// OAuth client secret. Cache keys contain only a hash of it.
    pub client_secret: String,
    /// Space-separated scopes to request; omitted from the request when `None`.
    #[serde(default)]
    pub scope: Option<String>,
    /// `audience` parameter some providers require; omitted when `None`.
    #[serde(default)]
    pub audience: Option<String>,
    /// Send the client credentials as HTTP Basic instead of form fields.
    #[serde(default)]
    pub basic_auth: bool,
}

impl ClientCredentials {
    /// Credentials sent as form fields, without scope or audience.
    #[must_use]
    pub fn new(
        token_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        ClientCredentials {
            token_url: token_url.into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            scope: None,
            audience: None,
            basic_auth: false,
        }
    }

    /// Requests these (space-separated) scopes.
    #[must_use]
    pub fn scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    /// Requests a token for this audience.
    #[must_use]
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    /// The string fields that may hold `${NAME}` (see [`Auth::template_fields`]).
    fn template_fields(&self) -> Vec<TemplateField<'_>> {
        let mut fields = vec![
            TemplateField::new("auth.token_url", &self.token_url, false),
            TemplateField::new("auth.client_id", &self.client_id, false),
            TemplateField::new("auth.client_secret", &self.client_secret, true),
        ];
        fields.extend(
            self.scope
                .as_ref()
                .map(|s| TemplateField::new("auth.scope", s, false)),
        );
        fields.extend(
            self.audience
                .as_ref()
                .map(|a| TemplateField::new("auth.audience", a, false)),
        );

        fields
    }
}

/// How a service turns username + password into a token (`auth:` in `apitest.nova`).
///
/// Default: `POST` the contract operation `login` with
/// `{"username": "{username}", "password": "{password}"}`, take the token from
/// `/token` (or `/access_token`), send it as `Authorization: Bearer <token>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoginFlow {
    /// operationId on the service's contract …
    pub operation: Option<String>,
    /// … or a raw path (`POST`) if there is no contract.
    pub path: Option<String>,
    /// Request body; `{username}` and `{password}` in strings are replaced.
    pub body: Value,
    /// Send the body as `application/x-www-form-urlencoded` instead of JSON.
    pub form: bool,
    /// JSON pointer to the token in the response; `/access_token` is the fallback.
    pub token: String,
    /// JSON pointer to the lifetime in seconds, if the service reports one.
    /// `/expires_in` is the fallback; without either the token is reused for the run.
    pub expires_in: Option<String>,
    /// Header to put the token in.
    pub header: String,
    /// Scheme written before the token (`Bearer`); `None` sends the raw token.
    pub scheme: Option<String>,
    /// Second sign-in step, taken when the login response carries a challenge.
    pub mfa: Option<Mfa>,
}

impl Default for LoginFlow {
    fn default() -> Self {
        LoginFlow {
            operation: Some("login".into()),
            path: None,
            body: json!({ "username": "{username}", "password": "{password}" }),
            form: false,
            token: "/token".into(),
            expires_in: None,
            header: "Authorization".into(),
            scheme: Some("Bearer".into()),
            mfa: None,
        }
    }
}

/// The second factor of a [`LoginFlow`] (`mfa:` in `apitest.nova`).
///
/// A login response that has a value at [`challenge_id`](Mfa::challenge_id),
/// whatever its status, is a challenge: the current TOTP code is posted to
/// [`path`](Mfa::path), and the token is read from that response. Without it,
/// the login response is used as is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mfa {
    /// The kind of second factor.
    #[serde(rename = "type")]
    pub kind: MfaKind,
    /// Base32 TOTP secret; may contain `${NAME}` placeholders.
    pub secret: String,
    /// Raw `POST` path of the challenge endpoint on the login service.
    pub path: String,
    /// Request body; `{challenge_id}` and `{code}` in strings are replaced.
    #[serde(default = "Mfa::default_body")]
    pub body: Value,
    /// JSON pointer to the challenge id in the login response.
    pub challenge_id: String,
    /// JSON pointer to the token in the challenge response; `/access_token` is the fallback.
    #[serde(default = "Mfa::default_token")]
    pub token: String,
}

/// The kinds of second factor a [`LoginFlow`] can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MfaKind {
    /// A time-based one-time password (RFC 6238, 6 digits, 30 s, SHA-1).
    Totp,
}

impl Mfa {
    /// A TOTP challenge: the code for `secret` goes to `path` as
    /// `{"challenge_id": .., "code": ..}`, the token comes from `/token`.
    #[must_use]
    pub fn totp(secret: impl Into<String>, path: &str, challenge_id: &str) -> Self {
        Mfa {
            kind: MfaKind::Totp,
            secret: secret.into(),
            path: path.into(),
            body: Mfa::default_body(),
            challenge_id: challenge_id.into(),
            token: Mfa::default_token(),
        }
    }

    /// `{"challenge_id": "{challenge_id}", "code": "{code}"}`.
    fn default_body() -> Value {
        json!({ "challenge_id": "{challenge_id}", "code": "{code}" })
    }

    /// `/token`.
    fn default_token() -> String {
        "/token".into()
    }
}

impl LoginFlow {
    /// Login through a contract operation.
    #[must_use]
    pub fn operation(op: &str) -> Self {
        LoginFlow {
            operation: Some(op.into()),
            ..Default::default()
        }
    }

    /// Login through a raw `POST` path.
    #[must_use]
    pub fn path(path: &str) -> Self {
        LoginFlow {
            operation: None,
            path: Some(path.into()),
            ..Default::default()
        }
    }

    /// Body template; `"{username}"` / `"{password}"` are substituted.
    #[must_use]
    pub fn body(mut self, body: Value) -> Self {
        self.body = body;
        self
    }

    /// Sends the body as form fields instead of JSON (non-string values as JSON text).
    #[must_use]
    pub fn form(mut self) -> Self {
        self.form = true;
        self
    }

    /// Reads the token from this JSON pointer instead of `/token`.
    #[must_use]
    pub fn token_at(mut self, pointer: &str) -> Self {
        self.token = pointer.into();
        self
    }

    /// Reads the token lifetime (seconds) from this JSON pointer.
    #[must_use]
    pub fn expires_at(mut self, pointer: &str) -> Self {
        self.expires_in = Some(pointer.into());
        self
    }

    /// Answers a second-factor challenge after the login.
    #[must_use]
    pub fn mfa(mut self, mfa: Mfa) -> Self {
        self.mfa = Some(mfa);
        self
    }
}

/// A named actor from the configuration (`actors:` in `apitest.nova`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActorConfig {
    /// Service the actor calls; also the login service when `auth` names none.
    pub service: Option<String>,
    /// Credentials for every request of the actor.
    pub auth: Auth,
    /// Extra headers; values may contain `${NAME}` placeholders.
    pub headers: BTreeMap<String, String>,
    /// `User-Agent` for the actor's requests (taken literally).
    pub user_agent: Option<String>,
    /// A request that creates the actor's account, sent once when its first
    /// login fails; the login is then tried once more.
    pub ensure: Option<Ensure>,
}

/// The request of [`ActorConfig::ensure`]. `${NAME}` in the path, header
/// values and every string of the body is resolved like other templates.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ensure {
    /// Named actor to send it as; without one it goes unauthenticated to the
    /// ensured actor's service.
    #[serde(rename = "as")]
    pub as_actor: Option<String>,
    /// HTTP method.
    pub method: String,
    /// Path on the service of `as` (or of the ensured actor without `as`).
    pub path: String,
    /// JSON body. Wins over `form` and `body`.
    pub json: Option<Value>,
    /// Form body, used when `json` is `None`.
    pub form: Option<serde_json::Map<String, Value>>,
    /// Raw body text, used when neither `json` nor `form` is set.
    pub body: Option<String>,
    /// Request headers.
    pub headers: BTreeMap<String, String>,
}

impl ActorConfig {
    /// Every string field that may hold `${NAME}` (see [`Auth::template_fields`]).
    /// Header values count as secret: they usually carry keys or tokens.
    pub(crate) fn template_fields(&self) -> Vec<TemplateField<'_>> {
        let mut fields = self.auth.template_fields();
        fields.extend(
            self.headers.iter().map(|(name, template)| {
                TemplateField::new(format!("headers.{name}"), template, true)
            }),
        );

        fields
    }
}

/// A string field of an [`Auth`] or [`ActorConfig`] that may hold `${NAME}`.
pub(crate) struct TemplateField<'a> {
    /// Where the field is, e.g. `auth.password` or `headers.X-Api-Key`.
    pub(crate) path: String,
    /// The field's value before interpolation.
    pub(crate) template: &'a str,
    /// Whether the resolved value is a secret that must be masked in output.
    pub(crate) secret: bool,
}

impl<'a> TemplateField<'a> {
    /// A field at `path` holding `template`.
    pub(crate) fn new(path: impl Into<String>, template: &'a str, secret: bool) -> Self {
        TemplateField {
            path: path.into(),
            template,
            secret,
        }
    }
}

/// `${NAME}` → `cx.env("NAME")`; `$${` escapes a literal `${`.
///
/// # Errors
///
/// Fails when a `${` has no closing `}` or names no variable, or when a
/// referenced variable is not set in any source (see [`Ctx::env`]). The error
/// never quotes the template: it may hold a secret.
pub fn interpolate(s: &str, cx: &Ctx) -> Result<String> {
    interpolate_with(s, |name| cx.env(name))
}

/// The variable names `s` refers to with `${NAME}`, in order, with repeats.
///
/// # Errors
///
/// Fails like [`interpolate`] on a malformed template.
pub(crate) fn references(s: &str) -> Result<Vec<String>> {
    let mut names = vec![];
    interpolate_with(s, |name| {
        names.push(name.to_string());
        Ok(String::new())
    })?;

    Ok(names)
}

/// `${NAME}` → `lookup("NAME")`; `$${` escapes a literal `${`.
///
/// # Errors
///
/// Fails when a `${` has no closing `}` or names no variable, or when `lookup`
/// fails.
pub(crate) fn interpolate_with(
    s: &str,
    mut lookup: impl FnMut(&str) -> Result<String>,
) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        if rest[..i].ends_with('$') {
            out.push_str(&rest[..i - 1]);
            out.push_str("${");
            rest = &rest[i + 2..];
            continue;
        }

        out.push_str(&rest[..i]);
        let at = s.len() - rest.len() + i;
        let end = rest[i..]
            .find('}')
            .ok_or_else(|| anyhow!("unterminated ${{ at byte {at}"))?;
        let name = &rest[i + 2..i + end];
        if name.is_empty() {
            bail!("empty variable name `${{}}` at byte {at}");
        }

        out.push_str(&lookup(name)?);
        rest = &rest[i + end + 1..];
    }

    out.push_str(rest);
    Ok(out)
}

/// An acquired credential header and when to stop reusing it.
#[derive(Clone)]
struct Cached {
    /// Header name and value to send.
    header: (String, String),
    /// Refresh deadline; `None` means the credential is reused for the whole run.
    expires: Option<Instant>,
}

/// One cache entry. Its async mutex is held while acquiring, so concurrent
/// requests for the same identity wait for a single login.
type Slot = Arc<tokio::sync::Mutex<Option<Cached>>>;

/// Process-wide credential cache, keyed by endpoint + identity (secrets hashed).
fn cache() -> &'static Mutex<HashMap<String, Slot>> {
    static C: OnceLock<Mutex<HashMap<String, Slot>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// First 8 bytes of SHA-256 as 16 hex digits: keeps secrets out of cache keys.
pub(crate) fn digest(s: &str) -> String {
    use sha2::{Digest, Sha256};
    hex(&Sha256::digest(s.as_bytes())[..8])
}

/// The header an [`Auth`] produces for a request. Dynamic credentials are cached;
/// `stale` is a header value the service just answered `401` to, which must not
/// be handed out again: it forces a new login / token unless another request
/// already got one.
///
/// Every secret involved is registered with the run's
/// [`Redactor`](crate::redact::Redactor) as soon as it is known: the variables
/// behind secret fields before interpolation can fail, the resolved secrets, and
/// the header value. The header is registered after the credential cache, which
/// outlives runs, so a run that gets a cached token still masks it.
pub(crate) async fn resolve(
    cx: &Ctx,
    auth: &Auth,
    stale: Option<&str>,
) -> Result<Option<(String, String)>> {
    let redactor = &cx.config().redactor;
    register_secret_variables(cx, auth);
    let auth = auth.interpolated(cx)?;
    for f in auth.template_fields().iter().filter(|f| f.secret) {
        redactor.secret(f.template);
    }

    let header = resolve_header(cx, &auth, stale).await?;
    if let Some((_, value)) = &header {
        redactor.header_value(value);
    }

    Ok(header)
}

/// Registers the values of the variables that `auth`'s secret fields refer to.
fn register_secret_variables(cx: &Ctx, auth: &Auth) {
    for f in auth.template_fields().iter().filter(|f| f.secret) {
        for name in references(f.template).unwrap_or_default() {
            if let Some(v) = cx.env_opt(&name) {
                cx.config().redactor.secret(&v);
            }
        }
    }
}

/// Interpolates a secret template. The values of the variables it refers to
/// are registered with the redactor first, so they stay masked even when
/// interpolation fails, and the resolved secret after.
fn resolve_secret(cx: &Ctx, template: &str) -> Result<String> {
    let redactor = &cx.config().redactor;
    for name in references(template).unwrap_or_default() {
        if let Some(v) = cx.env_opt(&name) {
            redactor.secret(&v);
        }
    }

    let value = interpolate(template, cx)?;
    redactor.secret(&value);
    Ok(value)
}

/// The header an interpolated [`Auth`] produces (see [`resolve`]).
async fn resolve_header(
    cx: &Ctx,
    auth: &Auth,
    stale: Option<&str>,
) -> Result<Option<(String, String)>> {
    match auth {
        Auth::None => Ok(None),
        Auth::Bearer { token } => Ok(Some(("Authorization".into(), format!("Bearer {token}")))),
        Auth::Basic { username, password } => Ok(Some(basic_header(username, password))),
        Auth::Header { name, value } => Ok(Some((name.clone(), value.clone()))),
        Auth::Login {
            service,
            username,
            password,
        } => resolve_login(cx, service.as_deref(), username, password, stale)
            .await
            .map(Some),
        Auth::ClientCredentials(c) => resolve_client_credentials(cx, c, stale).await.map(Some),
    }
}

/// `Authorization: Basic base64(username:password)`.
fn basic_header(username: &str, password: &str) -> (String, String) {
    (
        "Authorization".into(),
        format!(
            "Basic {}",
            base64(format!("{username}:{password}").as_bytes())
        ),
    )
}

/// A login header from the cache, or from a fresh login through the service's flow.
async fn resolve_login(
    cx: &Ctx,
    service: Option<&str>,
    username: &str,
    password: &str,
    stale: Option<&str>,
) -> Result<(String, String)> {
    let service = service.ok_or_else(|| {
        anyhow!("login as '{username}': no service (use Actor::on(service).login(..))")
    })?;
    let mut flow = cx.config().auth.get(service).cloned().unwrap_or_default();
    if let Some(mfa) = &mut flow.mfa {
        mfa.secret = resolve_secret(cx, &mfa.secret)
            .with_context(|| format!("the `mfa.secret` of the login flow for '{service}'"))?;
    }

    let base = cx
        .config()
        .service_url(Some(service))
        .unwrap_or(&cx.config().base_url)
        .to_string();
    let key = format!(
        "login|{base}|{service}|{username}|{}|{}",
        digest(password),
        digest(&serde_json::to_string(&flow)?)
    );

    cached(&key, stale, || async {
        let first = login(cx, service, &flow, username, password).await;
        // Only a first login: a re-login after a `401` had an account before.
        let (Err(error), None) = (&first, stale) else {
            return first;
        };
        let Some((actor, ensure)) = ensure_for(cx, service, username) else {
            return first;
        };
        let once = format!("{key}|{actor}");
        if ensured().lock().unwrap().contains(&once) {
            return first;
        }

        if let Err(e) = run_ensure(cx, actor, service, ensure).await {
            return Err(EnsureFailed(format!(
                "ensure for actor '{actor}' on '{service}' failed: {e:#}\n\
                 (sent because the login failed: {error:#})"
            ))
            .into());
        }

        // Only a successful `ensure` counts: a failed one is sent again next time.
        ensured().lock().unwrap().insert(once);
        login(cx, service, &flow, username, password).await
    })
    .await
    .map_err(|e| {
        if e.is::<EnsureFailed>() {
            e
        } else {
            e.context(format!("login as '{username}' on '{service}' failed"))
        }
    })
}

/// A failed `ensure` request, reported under its own label rather than as a
/// login failure.
#[derive(Debug)]
struct EnsureFailed(String);

impl std::fmt::Display for EnsureFailed {
    /// The message as built in [`resolve_login`].
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EnsureFailed {}

/// Logins whose `ensure` request succeeded in this process, by login cache
/// key and actor name.
fn ensured() -> &'static Mutex<std::collections::HashSet<String>> {
    static E: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    E.get_or_init(Default::default)
}

/// The configured actor with an `ensure` that logs in as `username` on `service`.
fn ensure_for<'c>(cx: &'c Ctx, service: &str, username: &str) -> Option<(&'c str, &'c Ensure)> {
    cx.config().actors.iter().find_map(|(name, c)| {
        let Auth::Login {
            service: login_service,
            username: template,
            ..
        } = &c.auth
        else {
            return None;
        };
        let ensure = c.ensure.as_ref()?;
        let same_service = login_service.as_ref().or(c.service.as_ref())? == service;
        (same_service && interpolate(template, cx).ok()? == username)
            .then_some((name.as_str(), ensure))
    })
}

/// Sends the `ensure` request of `actor`, whose login is on `service`, and
/// requires a 2xx answer.
async fn run_ensure(cx: &Ctx, actor: &str, service: &str, ensure: &Ensure) -> Result<()> {
    if ensure.as_actor.as_deref() == Some(actor) {
        bail!("`ensure` of actor '{actor}' is sent as '{actor}', who cannot sign in yet");
    }

    let headers = ensure
        .headers
        .iter()
        .map(|(k, v)| {
            // Like actor headers: values usually carry keys or tokens.
            let value = resolve_secret(cx, v)?;
            cx.config().redactor.header_value(&value);
            Ok((k.clone(), Value::String(value)))
        })
        .collect::<Result<_>>()?;
    let form = match &ensure.form {
        Some(f) => Some(interpolate_json(&Value::Object(f.clone()), cx)?),
        None => None,
    };
    let opts = crate::http::RequestOpts {
        headers,
        json: ensure
            .json
            .as_ref()
            .map(|v| interpolate_json(v, cx))
            .transpose()?,
        form: form.and_then(|f| f.as_object().cloned()),
        body: ensure
            .body
            .as_deref()
            .map(|b| interpolate(b, cx))
            .transpose()?,
        as_actor: ensure.as_actor.clone(),
        service: ensure.as_actor.is_none().then(|| service.to_string()),
        // Without `as`, no scope auth of the test that triggered the login either.
        auth: ensure.as_actor.is_none().then_some(Auth::None),
        ..Default::default()
    };
    let path = interpolate(&ensure.path, cx)?;
    let resp = Request::raw(Some(cx.clone()), &ensure.method, &path)
        .opts(opts)
        .await?;
    ensure_success(resp, &cx.config().redactor).map(drop)
}

/// `value` with `${NAME}` resolved in every string.
fn interpolate_json(value: &Value, cx: &Ctx) -> Result<Value> {
    Ok(match value {
        Value::String(s) => Value::String(interpolate(s, cx)?),
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|v| interpolate_json(v, cx))
                .collect::<Result<_>>()?,
        ),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| Ok((k.clone(), interpolate_json(v, cx)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// Cache key of a client-credentials token: everything that decides which
/// token the endpoint issues, with the secret hashed.
fn client_credentials_key(c: &ClientCredentials) -> String {
    format!(
        "cc|{}|{}|{}|{}|{}|{}",
        c.token_url,
        c.client_id,
        c.scope.as_deref().unwrap_or(""),
        c.audience.as_deref().unwrap_or(""),
        c.basic_auth,
        digest(&c.client_secret)
    )
}

/// A client-credentials header from the cache, or from a fresh token request.
async fn resolve_client_credentials(
    cx: &Ctx,
    c: &ClientCredentials,
    stale: Option<&str>,
) -> Result<(String, String)> {
    cached(&client_credentials_key(c), stale, || {
        client_credentials(cx, c)
    })
    .await
    .with_context(|| {
        format!(
            "client-credentials token for '{}' from {} failed",
            c.client_id, c.token_url
        )
    })
}

/// The cached header for `key` while it is fresh and not the `stale` value,
/// otherwise the header from `acquire`, which then replaces the cache entry.
///
/// Many requests may get a `401` for the same dead token at once. The first
/// one acquires a new header; the others find a value other than their `stale`
/// one in the cache and reuse it instead of logging in again.
async fn cached<F, Fut>(key: &str, stale: Option<&str>, acquire: F) -> Result<(String, String)>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Cached>>,
{
    let slot = cache()
        .lock()
        .unwrap()
        .entry(key.to_string())
        .or_default()
        .clone();

    // Single-flight: concurrent requests for the same identity wait for one login.
    let mut guard = slot.lock().await;
    if let Some(c) = guard.as_ref()
        && c.expires.is_none_or(|e| Instant::now() < e)
        && stale != Some(c.header.1.as_str())
    {
        return Ok(c.header.clone());
    }

    let fresh = acquire().await?;
    let header = fresh.header.clone();
    *guard = Some(fresh);
    Ok(header)
}

/// Refresh a bit before expiry: 30 s, or a third of the lifetime for short-lived tokens.
fn expiry(seconds: Option<u64>) -> Option<Instant> {
    seconds.map(|s| {
        let margin = (s / 3).min(30);
        Instant::now() + Duration::from_secs(s.saturating_sub(margin))
    })
}

/// Replaces each `(placeholder, value)` in every string of a JSON template. A
/// string that is exactly a placeholder becomes the value itself (a numeric
/// challenge id stays a number); elsewhere strings are spliced in as text,
/// other values as JSON text.
fn substitute(v: &Value, vars: &[(&str, &Value)]) -> Value {
    match v {
        Value::String(s) => {
            if let Some((_, value)) = vars.iter().find(|(p, _)| p == s) {
                return (*value).clone();
            }

            Value::String(vars.iter().fold(s.clone(), |s, (p, value)| {
                s.replace(
                    p,
                    &value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_string),
                )
            }))
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute(x, vars)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), substitute(x, vars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Sends `req` with `body` as JSON, or as form fields when `form` is set.
async fn send(req: Request<'static>, body: Value, form: bool) -> Result<Response> {
    let req = if form {
        let fields = form_fields(&body);
        let refs: Vec<(&str, &str)> = fields
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        req.form(&refs)
    } else {
        req.json(body)
    };

    req.await
}

/// Logs in through `flow`, answers its second-factor challenge if the service
/// asks for one, and extracts the token header and its expiry.
async fn login(
    cx: &Ctx,
    service: &str,
    flow: &LoginFlow,
    username: &str,
    password: &str,
) -> Result<Cached> {
    let (username, password) = (json!(username), json!(password));
    let body = substitute(
        &flow.body,
        &[("{username}", &username), ("{password}", &password)],
    );
    let resp = send(login_request(cx, service, flow)?, body, flow.form).await?;

    let challenge = flow.mfa.as_ref().and_then(|mfa| {
        // Read like the token pointer: a leading `/` may be left out.
        let id = resp
            .get::<Value>(&mfa.challenge_id)
            .ok()
            .filter(|v| !v.is_null());
        id.map(|id| (mfa, id))
    });
    let (resp, token_at) = match challenge {
        Some((mfa, id)) => (
            answer_challenge(cx, service, flow, mfa, &id).await?,
            &mfa.token,
        ),
        None => (ensure_success(resp, &cx.config().redactor)?, &flow.token),
    };

    let token: String = resp
        .get(token_at)
        .or_else(|_| resp.get("/access_token"))
        // Not the cause: it quotes the body, which holds the token under another name.
        .map_err(|_| anyhow!("no string token at '{token_at}' in the login response"))?;
    let lifetime = flow
        .expires_in
        .as_deref()
        .and_then(|p| resp.get::<u64>(p).ok())
        .or_else(|| resp.get::<u64>("/expires_in").ok());
    let value = match &flow.scheme {
        Some(s) => format!("{s} {token}"),
        None => token,
    };

    Ok(Cached {
        header: (flow.header.clone(), value),
        expires: expiry(lifetime),
    })
}

/// Posts a fresh TOTP code for challenge `id` to the challenge endpoint and
/// returns its successful response.
async fn answer_challenge(
    cx: &Ctx,
    service: &str,
    flow: &LoginFlow,
    mfa: &Mfa,
    id: &Value,
) -> Result<Response> {
    let MfaKind::Totp = mfa.kind;
    let code = json!(fresh_totp(&mfa.secret).await?);
    let body = substitute(&mfa.body, &[("{challenge_id}", id), ("{code}", &code)]);
    let req = Request::raw(Some(cx.clone()), "POST", &mfa.path).service(service);
    ensure_success(send(req, body, flow.form).await?, &cx.config().redactor)
        .with_context(|| format!("second factor at {}", mfa.path))
}

/// TOTP time steps used so far, per secret (keyed by [`digest`]).
fn used_steps() -> &'static Mutex<HashMap<String, u64>> {
    static U: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    U.get_or_init(Default::default)
}

/// The step to use next: the current one, unless it (or a later one) is
/// already used, then the one after the last used.
fn next_step(last_used: Option<u64>, now: u64) -> u64 {
    last_used.map_or(now, |last| now.max(last + 1))
}

/// A TOTP code for `secret` from a time step this process has not used yet,
/// since a server accepts each code once. When the current step is taken, this
/// waits for the next one (at most one period per earlier sign-in). Other
/// processes (nextest) are not seen.
///
/// # Cryptography note
///
/// The code is HMAC-SHA-1 per RFC 6238 (see [`crate::totp`]), chosen to
/// interoperate with the service, not to protect anything of this tool's own.
/// The secret is kept apart from the step table: entries are keyed by a
/// truncated SHA-256 of it, which only has to tell secrets apart in this
/// process and reveals nothing usable about them. Grover's algorithm halves
/// SHA-256's preimage margin, which still leaves plenty for that purpose.
async fn fresh_totp(secret: &str) -> Result<String> {
    let options = crate::totp::Options::default();
    let now = crate::totp::unix_now();
    let step = {
        let mut used = used_steps().lock().unwrap();
        let step = next_step(used.get(&digest(secret)).copied(), now / options.period);
        used.insert(digest(secret), step);
        step
    };

    let start = step * options.period;
    if start > now {
        tokio::time::sleep(Duration::from_secs(start - now)).await;
    }

    crate::totp::code(
        secret,
        &crate::totp::Options {
            time: Some(start),
            ..options
        },
    )
}

/// The login request without a body: the contract operation if the service has
/// a contract, else the raw `POST` path.
fn login_request(cx: &Ctx, service: &str, flow: &LoginFlow) -> Result<Request<'static>> {
    match (&flow.operation, &flow.path) {
        (Some(op), _) if cx.contract(service).is_ok() => {
            Ok(Request::op(Some(cx.clone()), Some(service.to_string()), op))
        }
        (_, Some(path)) => Ok(Request::raw(Some(cx.clone()), "POST", path).service(service)),
        (Some(op), None) => bail!(
            "service '{service}' has no contract with operation '{op}'; set `path` in its login flow"
        ),
        (None, None) => bail!("login flow for '{service}' has neither `operation` nor `path`"),
    }
}

/// The top-level fields of a JSON object as form fields (strings unquoted, the
/// rest as JSON text). Anything but an object yields no fields.
fn form_fields(body: &Value) -> Vec<(String, String)> {
    body.as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str().map_or_else(|| v.to_string(), str::to_string),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Passes 2xx responses through; anything else fails with the status and the
/// first 300 characters of the body, masked with `redactor` before the cut so
/// no part of a secret stays.
fn ensure_success(resp: Response, redactor: &Redactor) -> Result<Response> {
    if !(200..300).contains(&resp.status) {
        let body = redactor.redact(&resp.text);
        bail!(
            "status {}: {}",
            resp.status,
            body.chars().take(300).collect::<String>()
        );
    }

    Ok(resp)
}

/// Requests a token with the client-credentials grant.
async fn client_credentials(cx: &Ctx, c: &ClientCredentials) -> Result<Cached> {
    let mut fields = vec![("grant_type", "client_credentials".to_string())];
    if !c.basic_auth {
        fields.push(("client_id", c.client_id.clone()));
        fields.push(("client_secret", c.client_secret.clone()));
    }

    if let Some(s) = &c.scope {
        fields.push(("scope", s.clone()));
    }

    if let Some(a) = &c.audience {
        fields.push(("audience", a.clone()));
    }

    let refs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut req = Request::raw(Some(cx.clone()), "POST", &c.token_url).form(&refs);
    if c.basic_auth {
        let (name, value) = basic_header(&c.client_id, &c.client_secret);
        req = req.header(&name, value);
    }

    let resp = ensure_success(req.await?, &cx.config().redactor)?;
    // Not `get`'s own error: it quotes the body, which may hold the token.
    let token: String = resp
        .get("/access_token")
        .map_err(|_| anyhow!("no string '/access_token' in the token response"))?;
    let kind = resp
        .get::<String>("/token_type")
        .unwrap_or_else(|_| "Bearer".into());
    // RFC 6749 token_type is case-insensitive; normalise the common one.
    let kind = if kind.eq_ignore_ascii_case("bearer") {
        "Bearer".to_string()
    } else {
        kind
    };

    Ok(Cached {
        header: ("Authorization".into(), format!("{kind} {token}")),
        expires: expiry(resp.get::<u64>("/expires_in").ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i.as_bytes()), o);
        }
        assert_eq!(
            base64(b"Aladdin:open sesame"),
            "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
    }

    /// A secret that crosses the cut of a failed login's body is masked
    /// whole, not left half shown.
    #[test]
    fn a_failed_login_masks_before_it_cuts_the_body() {
        let redactor = Redactor::default();
        redactor.secret("SECRET-ACROSS-THE-CUT");
        let resp = Response {
            status: 401,
            text: format!("{}SECRET-ACROSS-THE-CUT", "x".repeat(290)),
            headers: BTreeMap::new(),
            body: Value::Null,
            bytes: bytes::Bytes::new(),
            elapsed_ms: 0.0,
            operation: None,
            request: crate::http::SentRequest::default(),
            trace: None,
        };
        let err = ensure_success(resp, &redactor).unwrap_err().to_string();
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[tokio::test]
    async fn a_stale_header_is_replaced_once_for_all_waiting_requests() {
        let logins = std::sync::atomic::AtomicU32::new(0);
        let login = || async {
            let n = logins.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            Ok(Cached {
                header: ("Authorization".into(), format!("Bearer t{n}")),
                expires: None,
            })
        };
        let key = "test|a_stale_header_is_replaced_once";

        assert_eq!(cached(key, None, login).await.unwrap().1, "Bearer t1");
        assert_eq!(cached(key, None, login).await.unwrap().1, "Bearer t1");
        // Two requests got a 401 for t1: one login, both get t2.
        for _ in 0..2 {
            let fresh = cached(key, Some("Bearer t1"), login).await.unwrap();
            assert_eq!(fresh.1, "Bearer t2");
        }
    }

    #[test]
    fn tokens_for_different_audiences_are_cached_apart() {
        let reports = ClientCredentials::new("https://idp.test/token", "id", "secret-1");
        let billing = reports.clone().audience("billing");
        assert_ne!(
            client_credentials_key(&reports),
            client_credentials_key(&billing)
        );
        assert!(!client_credentials_key(&reports).contains("secret-1"));
    }

    #[test]
    fn substitutes_credentials() {
        let (user, pw) = (json!("a@b"), json!("pw"));
        let v = substitute(
            &json!({ "email": "{username}", "nested": ["{password}"], "n": 1 }),
            &[("{username}", &user), ("{password}", &pw)],
        );
        assert_eq!(v, json!({ "email": "a@b", "nested": ["pw"], "n": 1 }));

        let id = json!(42);
        let v = substitute(
            &json!({ "id": "{challenge_id}", "note": "challenge {challenge_id}" }),
            &[("{challenge_id}", &id)],
        );
        assert_eq!(v, json!({ "id": 42, "note": "challenge 42" }));
    }

    #[test]
    fn a_totp_step_is_used_once() {
        assert_eq!(next_step(None, 100), 100);
        assert_eq!(next_step(Some(99), 100), 100);
        assert_eq!(
            next_step(Some(100), 100),
            101,
            "same step: wait for the next"
        );
        assert_eq!(next_step(Some(101), 100), 102);
    }

    #[test]
    fn mfa_defaults_and_shape() {
        let mfa: Mfa = serde_json::from_value(json!({
            "type": "totp", "secret": "${S}", "path": "/auth/mfa", "challenge_id": "/challenge/id"
        }))
        .unwrap();
        assert_eq!(mfa, Mfa::totp("${S}", "/auth/mfa", "/challenge/id"));
    }

    #[test]
    fn auth_is_plain_data() {
        let a = Auth::login("hub", "${HUB_ADMIN_EMAIL}", "${HUB_ADMIN_PASSWORD}");
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["type"], "login");
        assert_eq!(serde_json::from_value::<Auth>(v).unwrap(), a);
    }

    #[test]
    fn templates_name_their_variables_and_errors_quote_nothing() {
        assert_eq!(
            references("Bearer ${T}-${U}-$${LITERAL}-${T}").unwrap(),
            ["T", "U", "T"]
        );
        let unterminated = references("hunter2${OPEN").unwrap_err().to_string();
        assert_eq!(unterminated, "unterminated ${ at byte 7");
        let empty = references("hunter2${}").unwrap_err().to_string();
        assert!(empty.contains("empty variable name"), "{empty}");
        assert!(!empty.contains("hunter2"), "{empty}");
    }
}
