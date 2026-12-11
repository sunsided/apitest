//! What a call shows of itself: the request and response lines with
//! credentials hidden, and the credentials typed for it registered with the
//! redactor.

use std::fmt::Write as _;

use crate::Redactor;
use crate::http::Response;
use crate::redact::is_secret_name;
use crate::runner::RunConfig;

use super::actor::credential_headers;

/// Request and response lines (`apitest call -v`, the TUI's Call tab), with
/// credentials redacted: any header or query parameter [`is_sensitive`] by
/// name, and with an actor also its credential header and the headers from
/// its `headers:` (they may hold keys too). `query` is the separately given
/// pairs (`--query`), which the sent URL lacks.
pub fn summary(
    resp: &Response,
    cfg: &RunConfig,
    actor: Option<&str>,
    query: &[(String, String)],
) -> String {
    let mut secret = vec![];
    if let Some(a) = actor.and_then(|a| cfg.actors.get(a)) {
        secret.extend(credential_headers(cfg, a));
        secret.extend(a.headers.keys().cloned());
    }

    let shown = |k: &str, v: &str| {
        if is_sensitive(k) || secret.iter().any(|s| s.eq_ignore_ascii_case(k)) {
            hide(k, v)
        } else {
            v.to_string()
        }
    };

    let mut s = format!(
        "> {} {}\n",
        resp.request.method,
        request_url(&resp.request.url, query)
    );
    for (k, v) in &resp.request.headers {
        let _ = writeln!(s, "> {k}: {}", shown(k, v));
    }

    let _ = writeln!(s, "< HTTP {} ({:.0} ms)", resp.status, resp.elapsed_ms);
    for (k, v) in &resp.headers {
        let _ = writeln!(s, "< {k}: {}", shown(k, v));
    }

    s
}

/// Registers credentials passed on the command line as secrets of
/// `redactor`, so they are masked wherever they show up (a body that echoes
/// them, an error), not only in the `-v` lines: the values of `-H` headers and
/// query parameters whose names [`is_secret_name`] accepts. `query` holds the
/// `--query` pairs and those written inline in the path.
///
/// Registration uses the word-based test rather than [`is_sensitive`]'s
/// substring match, because a registered value is masked everywhere: a
/// substring match would turn an `X-Idempotency-Key` or a `keyword` search term
/// in the body on stdout into `***`.
pub fn register_secrets(
    redactor: &Redactor,
    headers: &[(String, String)],
    query: &[(String, String)],
) {
    for (_, v) in headers
        .iter()
        .chain(query)
        .filter(|(k, v)| is_secret_name(k) && !is_plain_flag(v))
    {
        register_value(redactor, v);
    }
}

/// Whether `v` is a boolean or `null`: the value of a flag such as
/// `auth=true`, not a credential. Registering it would mask every `true` in
/// the body. Numbers are not exempt: a numeric token is still a token.
fn is_plain_flag(v: &str) -> bool {
    matches!(v, "true" | "false" | "null")
}

/// Registers `v` and, when it starts with an alphabetic scheme-like word
/// (`Bearer x`, `session abc123`), the part after that word too.
fn register_value(redactor: &Redactor, v: &str) {
    redactor.secret(v);
    if let Some((scheme, credential)) = v.split_once(' ')
        && scheme.chars().all(|c| c.is_ascii_alphabetic())
    {
        redactor.secret(credential.trim());
    }
}

/// Whether `name` is `Authorization` or `Proxy-Authorization`, whose values
/// start with an auth scheme.
fn is_authorization(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("proxy-authorization")
}

/// Whether a header or query parameter name suggests a credential: it contains
/// `auth`, `cookie`, `token`, `key`, `secret`, `session`, `password` or
/// `credential`, ignoring case (`Authorization`, `Set-Cookie`, `X-Api-Key`,
/// `access_token`, `clientkey`, ...), or [`is_secret_name`] takes it for one
/// (`X-Amz-Signature`, `sig`, `PHPSESSID`).
///
/// This is the test for what is never shown or written: it errs towards
/// hiding, so `Idempotency-Key` and `keyword` count too. Registering a
/// value, which masks it everywhere, uses the narrower [`is_secret_name`].
#[must_use]
pub fn is_sensitive(name: &str) -> bool {
    const PARTS: [&str; 8] = [
        "auth",
        "cookie",
        "token",
        "key",
        "secret",
        "session",
        "password",
        "credential",
    ];
    let lower = name.to_ascii_lowercase();

    PARTS.iter().any(|p| lower.contains(p)) || is_secret_name(name)
}

/// The URL as sent, with the `--query` pairs appended, sensitive parameters
/// redacted and any `user:password@` removed.
fn request_url(sent: &str, query: &[(String, String)]) -> String {
    let Ok(mut url) = reqwest::Url::parse(sent) else {
        return sent.to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);

    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .into_owned()
        .chain(query.iter().cloned())
        .collect();
    if !pairs.is_empty() {
        url.query_pairs_mut().clear().extend_pairs(
            pairs
                .iter()
                .map(|(k, v)| (k, if is_sensitive(k) { "***" } else { v.as_str() })),
        );
    }

    url.into()
}

/// Hides a credential. Only an `Authorization` or `Proxy-Authorization` value
/// keeps its auth scheme (`Bearer ***`); anything else becomes `***`, since a
/// first word there may be part of the secret.
#[must_use]
pub fn hide(name: &str, v: &str) -> String {
    match v.split_once(' ') {
        Some((scheme, _))
            if is_authorization(name) && scheme.chars().all(|c| c.is_ascii_alphabetic()) =>
        {
            format!("{scheme} ***")
        }
        _ => "***".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{hide, is_sensitive, register_secrets, request_url};

    #[test]
    fn flag_values_under_credential_names_are_not_registered() {
        let r = crate::Redactor::default();
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        let query = [
            pair("auth", "true"),
            pair("session", "12345678"),
            pair("token", "tok-abcdef"),
        ];
        register_secrets(&r, &[], &query);
        assert_eq!(
            r.redact(r#"{"enabled":true,"n":12345678,"t":"tok-abcdef"}"#),
            r#"{"enabled":true,"n":***,"t":"***"}"#
        );
    }

    #[test]
    fn only_authorization_keeps_its_scheme() {
        assert_eq!(hide("Authorization", "Bearer abc.def"), "Bearer ***");
        assert_eq!(
            hide("proxy-authorization", "Basic dXNlcjpwdw=="),
            "Basic ***"
        );
        assert_eq!(hide("Authorization", "raw-key"), "***");
        assert_eq!(hide("X-Session", "session abc"), "***");
        assert_eq!(hide("Cookie", "sid=1; Path=/"), "***");
    }

    #[test]
    fn credential_like_names_are_sensitive() {
        for n in [
            "Authorization",
            "Proxy-Authorization",
            "Cookie",
            "set-cookie",
            "X-Api-Key",
            "X-Auth-Token",
            "X-Session",
            "client_secret",
            "password",
            "X-Credentials",
            "apikey",
            "X-ApiKey",
            "clientkey",
            "Idempotency-Key",
            "X-Amz-Signature",
            "sig",
            "PHPSESSID",
            "passwd",
        ] {
            assert!(is_sensitive(n), "{n}");
        }

        for n in ["Content-Type", "X-Tenant", "Accept", "page"] {
            assert!(!is_sensitive(n), "{n}");
        }
    }

    #[test]
    fn the_request_url_shows_the_query_without_secrets() {
        let q = [
            ("page".to_string(), "2".to_string()),
            ("api_key".to_string(), "k".to_string()),
        ];
        assert_eq!(
            request_url("http://user:pw@hub.test/x?a=1&token=t", &q),
            "http://hub.test/x?a=1&token=***&page=2&api_key=***"
        );
        assert_eq!(request_url("http://hub.test/x", &[]), "http://hub.test/x");
    }
}
