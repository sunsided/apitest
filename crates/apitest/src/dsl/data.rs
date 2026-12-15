//! Test data: values unique per run, and links pulled out of e-mails or pages.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};

/// Sequence number for [`unique`]; shared by all threads of the process.
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A short hex tag (at most 6 digits) identifying this process, computed once.
///
/// Mixes the start time with the process id, so two runs started at the same
/// time on one machine still get different tags.
fn run_tag() -> &'static str {
    static TAG: OnceLock<String> = OnceLock::new();
    TAG.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();

        tag(nanos, std::process::id())
    })
}

/// The run tag of a process with id `pid` that started `nanos` after the epoch.
///
/// The pid is multiplied by an odd constant, so pids that differ in their low
/// 24 bits give different tags for the same `nanos`. The product is below
/// 2^64 and cannot overflow a `u128`.
fn tag(nanos: u128, pid: u32) -> String {
    format!(
        "{:x}",
        (nanos ^ (u128::from(pid) * 0x9e37_79b9)) & 0xff_ffff
    )
}

/// A value unique across this run and concurrent runs: `prefix-<run>-<n>`.
#[must_use]
pub fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        run_tag(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// A unique e-mail address on the reserved `.test` TLD.
#[must_use]
pub fn unique_email(prefix: &str) -> String {
    format!("{}@example.test", unique(prefix))
}

/// The first match of the regular expression `pattern` in `text`: its first
/// capture group if it has one, else the whole match. `None` without a match.
///
/// `capture(mail, r"token=([\w-]+)")` pulls the token out of a mailed link.
///
/// The pattern is compiled on every call, which is nothing next to the
/// request a test makes around it. In a loop over many texts, build a
/// `regex::Regex` once and use it directly.
///
/// # Errors
///
/// Fails if `pattern` is not a valid regular expression.
pub fn capture(text: &str, pattern: &str) -> Result<Option<String>> {
    let re = regex::Regex::new(pattern).map_err(|e| anyhow!("invalid pattern: {e}"))?;

    Ok(re.captures(text).and_then(|c| {
        c.get(1)
            .or_else(|| c.get(0))
            .map(|m| m.as_str().to_string())
    }))
}

/// All `http(s)://` links in a text (plain text, HTML or JSON-escaped).
///
/// A link ends at whitespace, a quote, `<`, `>`, `)`, `]` or a backslash;
/// trailing `.`, `,` and `;` are dropped and `&amp;` is decoded.
#[must_use]
pub fn links(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(start) = next_link_start(rest) {
        let tail = &rest[start..];
        let end = tail.find(ends_link).unwrap_or(tail.len());
        out.push(
            tail[..end]
                .trim_end_matches(['.', ',', ';'])
                .replace("&amp;", "&"),
        );
        rest = &tail[end..];
    }

    out
}

/// Byte offset of the first `http://` or `https://` in `text`.
fn next_link_start(text: &str) -> Option<usize> {
    match (text.find("http://"), text.find("https://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Whether `c` terminates a link in running text or markup.
fn ends_link(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '\\')
}

/// The first link in `text` containing `needle`.
///
/// # Errors
///
/// Fails when no link contains `needle`; the error shows the first 300
/// characters of `text`.
pub fn link_containing(text: &str, needle: &str) -> Result<String> {
    links(text)
        .into_iter()
        .find(|l| l.contains(needle))
        .ok_or_else(|| {
            anyhow!(
                "no link containing '{needle}' in: {}",
                text.chars().take(300).collect::<String>()
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_extraction() {
        let mail = r#"<p>Hi! <a href="http://127.0.0.1:4000/confirm?token=abc&amp;x=1">Confirm</a>.</p> Or visit https://example.test/help."#;
        assert_eq!(
            links(mail),
            vec![
                "http://127.0.0.1:4000/confirm?token=abc&x=1",
                "https://example.test/help"
            ]
        );
        assert_eq!(
            link_containing(mail, "/confirm").unwrap(),
            "http://127.0.0.1:4000/confirm?token=abc&x=1"
        );
        assert!(link_containing(mail, "/nope").is_err());
    }

    #[test]
    fn unique_values_differ() {
        assert_ne!(unique("a"), unique("a"));
        assert!(unique_email("p").ends_with("@example.test"));
    }

    /// Two processes that start in the same nanosecond still get different tags.
    #[test]
    fn the_tag_depends_on_the_process_id() {
        assert_ne!(tag(1_000, 1), tag(1_000, 2));
        assert!(tag(u128::MAX, u32::MAX).len() <= 6);
    }
}
