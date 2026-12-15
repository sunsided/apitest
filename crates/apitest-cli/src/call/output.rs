//! What `apitest call` writes: the response on stdout. The `-v` summary is
//! [`apitest::call::summary`].

use std::borrow::Cow;
use std::io::{ErrorKind, Write as _};

use anyhow::{Context as _, Result};

use apitest::Redactor;
use apitest::http::Response;

/// Writes the body to stdout as received, after `HTTP <status>` and the
/// response headers with `-i`. A reader that stops early (`| head`) is fine.
///
/// Secrets and redaction patterns are masked here too: a token endpoint's
/// answer must not end up in a terminal or CI log.
///
/// # Errors
///
/// Fails when stdout cannot be written for any reason but a closed pipe.
pub fn write_response(resp: &Response, include: bool, redactor: &Redactor) -> Result<()> {
    match write_to_stdout(resp, include, redactor) {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        other => other.context("writing the response to stdout"),
    }
}

/// The unguarded write behind [`write_response`].
fn write_to_stdout(resp: &Response, include: bool, redactor: &Redactor) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    if include {
        write!(out, "HTTP {}\r\n", resp.status)?;
        // `split` undoes the `\n` join of repeated `Set-Cookie` lines.
        for (k, v) in &resp.headers {
            for line in v.split('\n') {
                write!(out, "{}: {}\r\n", redactor.redact(k), redactor.redact(line))?;
            }
        }

        write!(out, "\r\n")?;
    }

    out.write_all(&masked_body(resp, redactor))?;
    out.flush()
}

/// The body to write: the bytes as received, so binary downloads stay intact,
/// unless a secret or redaction pattern matches it. Then it is the masked text,
/// and a binary body that holds a secret loses its exact bytes.
fn masked_body<'a>(resp: &'a Response, redactor: &Redactor) -> Cow<'a, [u8]> {
    let masked = redactor.redact(&resp.text);
    if masked == resp.text {
        Cow::Borrowed(&resp.bytes)
    } else {
        Cow::Owned(masked.into_bytes())
    }
}
