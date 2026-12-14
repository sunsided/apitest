//! Hashes, HMACs and the check of a response's digest headers.
//!
//! Services fingerprint their responses in `Content-Digest` or `Repr-Digest`
//! (RFC 9530), or in the older `Digest` and `Content-MD5` headers.
//! [`Response::verify_digest`] recomputes them over the body bytes as received.
//!
//! ```
//! use apitest::digest::{Algorithm, base64, hash, hex};
//!
//! let sum = hash(Algorithm::Sha256, br#"{"hello": "world"}"#);
//! assert_eq!(base64(&sum), "X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=");
//! assert!(hex(&sum).starts_with("5f8f04f6"));
//! ```
//!
//! # Cryptography note
//!
//! MD5 and SHA-1 are here to recompute what a service under test sends in
//! legacy headers, not to protect anything. Use SHA-256 or SHA-512 where the
//! choice is yours.

use std::collections::BTreeMap;
use std::str::FromStr;

use anyhow::{Result, anyhow, bail};
use hmac::Hmac;
use sha2::Digest as _;

use crate::http::Response;

/// A hash function for [`hash()`] and [`hmac()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    /// MD5, for `Content-MD5` and other legacy headers only.
    Md5,
    /// SHA-1, for legacy headers only.
    Sha1,
    /// SHA-256.
    Sha256,
    /// SHA-512.
    Sha512,
}

impl FromStr for Algorithm {
    type Err = anyhow::Error;

    /// Reads `md5`, `sha-1`, `sha-256`, `sha-512` in any case, with or
    /// without the dash.
    fn from_str(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().replace('-', "").as_str() {
            "md5" => Ok(Algorithm::Md5),
            "sha" | "sha1" => Ok(Algorithm::Sha1),
            "sha256" => Ok(Algorithm::Sha256),
            "sha512" => Ok(Algorithm::Sha512),
            _ => bail!("unknown hash algorithm '{name}' (md5, sha-1, sha-256, sha-512)"),
        }
    }
}

/// The hash of `data`.
#[must_use]
pub fn hash(algorithm: Algorithm, data: &[u8]) -> Vec<u8> {
    match algorithm {
        Algorithm::Md5 => md5::Md5::digest(data).to_vec(),
        Algorithm::Sha1 => sha1::Sha1::digest(data).to_vec(),
        Algorithm::Sha256 => sha2::Sha256::digest(data).to_vec(),
        Algorithm::Sha512 => sha2::Sha512::digest(data).to_vec(),
    }
}

/// The HMAC of `data` under `key`, for services that sign with a shared
/// secret. The key is a credential: register it with the run's redactor
/// ([`crate::redact::Redactor::secret`]) if it is text that could be printed.
#[must_use]
pub fn hmac(algorithm: Algorithm, key: &[u8], data: &[u8]) -> Vec<u8> {
    match algorithm {
        Algorithm::Md5 => mac::<Hmac<md5::Md5>>(key, data),
        Algorithm::Sha1 => mac::<Hmac<sha1::Sha1>>(key, data),
        Algorithm::Sha256 => mac::<Hmac<sha2::Sha256>>(key, data),
        Algorithm::Sha512 => mac::<Hmac<sha2::Sha512>>(key, data),
    }
}

/// The HMAC of `data` under `key` with the hash function of `M`.
fn mac<M: hmac::Mac + hmac::KeyInit>(key: &[u8], data: &[u8]) -> Vec<u8> {
    // HMAC takes a key of any length, so this cannot fail.
    let Ok(mut mac) = <M as hmac::KeyInit>::new_from_slice(key) else {
        return vec![];
    };

    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// `bytes` as lowercase hex.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(bytes)
}

/// `bytes` as base64 with padding, the form digest headers use.
#[must_use]
pub fn base64(bytes: &[u8]) -> String {
    data_encoding::BASE64.encode(bytes)
}

/// `bytes` as base64url without padding, the form JWS and JWT parts use.
#[must_use]
pub fn base64url(bytes: &[u8]) -> String {
    data_encoding::BASE64URL_NOPAD.encode(bytes)
}

impl Response {
    /// Recomputes the digests the response announces over its body bytes and
    /// compares them: `Content-Digest` and `Repr-Digest` (RFC 9530), the older
    /// `Digest` (RFC 3230) and `Content-MD5`. Every listed algorithm this
    /// crate knows must match; unknown ones are ignored.
    ///
    /// `Repr-Digest` is compared with the bytes as received, which is the
    /// representation unless the response is partial or was transformed on
    /// the way.
    ///
    /// # Errors
    ///
    /// Fails with `Content-Digest sha-256 mismatch: expected …, got …` when a
    /// digest differs, when a header cannot be read, and when the response
    /// carries no digest with a known algorithm, since then nothing was
    /// checked.
    pub fn verify_digest(&self) -> Result<()> {
        verify(&self.headers, &self.bytes)
    }
}

/// [`Response::verify_digest`] over a response's `headers` (names in any
/// case) and its body `bytes`, for responses that reached a script as values.
///
/// # Errors
///
/// Like [`Response::verify_digest`].
pub fn verify(headers: &BTreeMap<String, String>, bytes: &[u8]) -> Result<()> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };

    let mut checked = 0;
    for name in ["Content-Digest", "Repr-Digest", "Digest", "Content-MD5"] {
        let Some(value) = header(name) else {
            continue;
        };

        let listed = if name == "Content-MD5" {
            vec![("md5", value.trim())]
        } else {
            digest_members(name, value)?
        };
        for (label, expected) in listed {
            let Ok(algorithm) = label.parse::<Algorithm>() else {
                continue;
            };

            let actual = base64(&hash(algorithm, bytes));
            if actual != expected {
                bail!("{name} {label} mismatch: expected {expected}, got {actual}");
            }

            checked += 1;
        }
    }

    if checked == 0 {
        bail!(
            "no digest to verify: the response has no Content-Digest, Repr-Digest, Digest or Content-MD5 header with a known algorithm"
        );
    }

    Ok(())
}

/// The `(algorithm, base64 digest)` members of a digest header value:
/// `sha-256=:…:, sha-512=:…:` in the RFC 9530 headers (a structured-field
/// dictionary of byte sequences, parameters ignored), `SHA-256=…,MD5=…` in
/// the older `Digest`.
fn digest_members<'a>(header: &str, value: &'a str) -> Result<Vec<(&'a str, &'a str)>> {
    value
        .split(',')
        .map(str::trim)
        .filter(|member| !member.is_empty())
        .map(|member| {
            let (label, digest) = member
                .split_once('=')
                .ok_or_else(|| anyhow!("{header}: '{member}' is not algorithm=digest"))?;
            let digest = digest.split(';').next().unwrap_or_default().trim();
            let digest = match digest.strip_prefix(':') {
                Some(bytes) => bytes.strip_suffix(':').ok_or_else(|| {
                    anyhow!("{header}: the {label} digest is not closed with ':'")
                })?,
                None => digest,
            };
            Ok((label.trim(), digest))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 9530's example representation and its digests.
    const BODY: &[u8] = br#"{"hello": "world"}"#;
    /// SHA-256 of [`BODY`], base64.
    const SHA256: &str = "X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=";
    /// SHA-512 of [`BODY`], base64.
    const SHA512: &str =
        "WZDPaVn/7XgHaAy8pmojAkGWoRx2UFChF41A2svX+TaPm+AbwAgBWnrIiYllu7BNNyealdVLvRwEmTHWXvJwew==";

    /// A response with [`BODY`] and the given headers.
    fn response(headers: &[(&str, &str)]) -> Response {
        Response {
            status: 200,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: serde_json::Value::Null,
            text: String::new(),
            bytes: bytes::Bytes::from_static(BODY),
            elapsed_ms: 0.0,
            operation: None,
            request: crate::http::SentRequest::default(),
            trace: None,
        }
    }

    #[test]
    fn hashes_and_hmacs_match_known_values() {
        assert_eq!(base64(&hash(Algorithm::Sha256, BODY)), SHA256);
        assert_eq!(base64(&hash(Algorithm::Sha512, BODY)), SHA512);
        assert_eq!(
            hex(&hash(Algorithm::Md5, b"")),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            hex(&hash(Algorithm::Sha1, b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        // RFC 4231 test case 2.
        assert_eq!(
            hex(&hmac(
                Algorithm::Sha256,
                b"Jefe",
                b"what do ya want for nothing?"
            )),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 2202 test case 2.
        assert_eq!(
            hex(&hmac(
                Algorithm::Sha1,
                b"Jefe",
                b"what do ya want for nothing?"
            )),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        assert_eq!("SHA-512".parse::<Algorithm>().unwrap(), Algorithm::Sha512);
        assert!("md6".parse::<Algorithm>().is_err());
    }

    #[test]
    fn digest_headers_are_recomputed() {
        let both = format!(
            r#"sha-512=:{SHA512}:, sha-256=:{SHA256}:;x=1;ct=:AAAA:;q="a=b", sha-3=:AAAA:"#
        );
        response(&[("content-digest", &both)])
            .verify_digest()
            .unwrap();
        response(&[("repr-digest", &format!("sha-256=:{SHA256}:"))])
            .verify_digest()
            .unwrap();
        response(&[("digest", &format!("SHA-256={SHA256}"))])
            .verify_digest()
            .unwrap();
        response(&[("content-md5", "Sd/dVLAcvNLSq16eXua5uQ==")])
            .verify_digest()
            .unwrap();
    }

    #[test]
    fn a_wrong_or_missing_digest_fails_with_the_reason() {
        let wrong = format!("sha-256=:{}:", base64(&hash(Algorithm::Sha256, b"other")));
        let e = response(&[("content-digest", &wrong)])
            .verify_digest()
            .unwrap_err()
            .to_string();
        assert!(
            e.starts_with("Content-Digest sha-256 mismatch: expected "),
            "{e}"
        );
        assert!(e.ends_with(&format!("got {SHA256}")), "{e}");

        let e = response(&[]).verify_digest().unwrap_err().to_string();
        assert!(e.starts_with("no digest to verify"), "{e}");
        let e = response(&[("content-digest", "sha-3=:AAAA:")])
            .verify_digest()
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("no digest to verify"), "{e}");
        assert!(
            response(&[("content-digest", "sha-256=:abc")])
                .verify_digest()
                .is_err()
        );
    }
}
