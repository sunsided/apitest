//! One request to a configured service, outside any suite: the checks and
//! the masking behind `apitest call` and the TUI's Call tab.
//!
//! Nothing is guessed. The service must be listed under `services:`, the
//! actor under `actors:`, and an actor that logs in needs an explicit login
//! flow with a `path` under `auth:` ([`actor::check`]). The path is appended
//! to the service's URL, so a request never reaches a host that is not
//! listed ([`target`]). What is shown of a call hides its credentials
//! ([`summary`]).

pub mod actor;
pub mod summary;
pub mod target;

use reqwest::header::{HeaderName, HeaderValue};

/// Parses a header written as `Name: value`; the value is trimmed and may
/// contain `:`. The name must be an HTTP token and the value visible ASCII,
/// so a bad header is refused before anything is sent.
///
/// # Errors
///
/// Fails with a message that names the header but never quotes the value,
/// which may be a credential.
pub fn parse_header(s: &str) -> Result<(String, String), String> {
    let (k, v) = s
        .split_once(':')
        // The argument is not quoted: it may be a credential.
        .ok_or_else(|| "expected 'Name: value'".to_string())?;
    let (k, v) = (k.trim(), v.trim());
    if k.is_empty() {
        return Err("empty header name, expected 'Name: value'".to_string());
    }

    if HeaderName::from_bytes(k.as_bytes()).is_err() {
        return Err(format!(
            "invalid header name '{k}': use letters, digits and !#$%&'*+-.^_`|~, no spaces"
        ));
    }

    if HeaderValue::from_str(v).is_err() {
        return Err(format!(
            "invalid value for header '{k}': only visible ASCII, spaces and tabs, no line breaks"
        ));
    }

    Ok((k.to_string(), v.to_string()))
}

/// The query pairs written inline in `path` (`/export?access_token=...`), so
/// their credentials can be registered like separately given ones.
#[must_use]
pub fn path_query(path: &str) -> Vec<(String, String)> {
    reqwest::Url::parse(&format!("http://path.invalid{path}"))
        .map(|u| u.query_pairs().into_owned().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{parse_header, path_query};

    #[test]
    fn inline_query_pairs_are_found() {
        assert_eq!(
            path_query("/export?access_token=abc123&page=2"),
            vec![
                ("access_token".to_string(), "abc123".to_string()),
                ("page".to_string(), "2".to_string())
            ]
        );
        assert_eq!(path_query("/plain"), vec![]);
    }

    #[test]
    fn parses_headers() {
        assert_eq!(
            parse_header("X-Tenant: 42").unwrap(),
            ("X-Tenant".into(), "42".into())
        );
        assert_eq!(
            parse_header("X-Url:http://a:b").unwrap(),
            ("X-Url".into(), "http://a:b".into())
        );
        assert!(parse_header("nope").is_err());
        assert!(parse_header(": v").is_err());
        assert!(parse_header("X Foo: v").unwrap_err().contains("'X Foo'"));
        assert!(
            parse_header("X-A: a\r\nY: b")
                .unwrap_err()
                .contains("header 'X-A'")
        );
    }
}
