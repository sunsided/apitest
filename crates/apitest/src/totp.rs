//! Time-based one-time passwords (RFC 6238), for sign-ins that ask for an
//! authenticator code as second factor.
//!
//! ```
//! use apitest::totp::{Options, code};
//!
//! // RFC 6238's SHA-1 secret, base32 encoded, at the RFC's first test time.
//! let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
//! let options = Options { digits: 8, time: Some(59), ..Options::default() };
//! assert_eq!(code(secret, &options)?, "94287082");
//! # anyhow::Ok(())
//! ```
//!
//! A server accepts each code once. Two sign-ins with the same secret inside
//! one period (30 s by default) produce the same code, and the second one is
//! turned down; wait for the next period before signing in again.
//!
//! # Cryptography note
//!
//! HMAC-SHA-1 is the algorithm authenticator apps and RFC 6238 default to; it
//! is used here to interoperate with the service under test, not to protect
//! anything of this tool's own.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use serde::Deserialize;

use crate::digest;

/// The hash function of the HMAC a code is derived from: the subset of
/// [`crate::digest::Algorithm`] RFC 6238 allows, as options and enrollment
/// URIs name it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum Algorithm {
    /// HMAC-SHA-1, what authenticator apps use unless told otherwise.
    #[default]
    Sha1,
    /// HMAC-SHA-256.
    Sha256,
    /// HMAC-SHA-512.
    Sha512,
}

impl TryFrom<String> for Algorithm {
    type Error = anyhow::Error;

    /// Reads `SHA1`, `SHA256` or `SHA512` in any case, with or without a dash,
    /// through [`crate::digest::Algorithm`]'s parser, which also takes the bare
    /// `SHA` for SHA-1. MD5, which that parser knows too, is refused: RFC 6238
    /// allows only the SHA family.
    fn try_from(name: String) -> Result<Self> {
        match name.parse() {
            Ok(digest::Algorithm::Sha1) => Ok(Algorithm::Sha1),
            Ok(digest::Algorithm::Sha256) => Ok(Algorithm::Sha256),
            Ok(digest::Algorithm::Sha512) => Ok(Algorithm::Sha512),
            _ => bail!("unknown TOTP algorithm '{name}' (SHA1, SHA256, SHA512)"),
        }
    }
}

impl From<Algorithm> for digest::Algorithm {
    /// The hash function [`crate::digest::hmac`] computes the code's HMAC with.
    fn from(algorithm: Algorithm) -> Self {
        match algorithm {
            Algorithm::Sha1 => digest::Algorithm::Sha1,
            Algorithm::Sha256 => digest::Algorithm::Sha256,
            Algorithm::Sha512 => digest::Algorithm::Sha512,
        }
    }
}

/// How a code is computed. The defaults are those of authenticator apps:
/// 6 digits, a new code every 30 s, HMAC-SHA-1, at the current time.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    /// Length of the code, 1 to 10 digits.
    pub digits: u32,
    /// Seconds one code is valid for.
    pub period: u64,
    /// The HMAC's hash function.
    pub algorithm: Algorithm,
    /// Unix time in seconds to compute the code for; `None` means now.
    pub time: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            digits: 6,
            period: 30,
            algorithm: Algorithm::Sha1,
            time: None,
        }
    }
}

/// The code for the base32 `secret` (as an enrollment response or QR code
/// carries it; spaces, dashes, padding and case do not matter), zero-padded
/// to [`Options::digits`].
///
/// # Errors
///
/// Fails when the secret is empty or not base32, when `digits` is not within
/// 1 to 10, or when `period` is zero. The message never contains the secret.
pub fn code(secret: &str, options: &Options) -> Result<String> {
    ensure!(
        (1..=10).contains(&options.digits),
        "TOTP digits must be between 1 and 10, not {}",
        options.digits
    );
    ensure!(options.period > 0, "TOTP period must not be zero");
    let key = decode_secret(secret)?;
    let time = options.time.unwrap_or_else(unix_now);
    let counter = (time / options.period).to_be_bytes();

    let mac = crate::digest::hmac(options.algorithm.into(), &key, &counter);

    // RFC 4226 dynamic truncation: the low nibble of the last byte picks four
    // bytes, whose low 31 bits are the number.
    let offset = usize::from(mac[mac.len() - 1] & 0x0f);
    let number = u64::from(u32::from_be_bytes([
        mac[offset] & 0x7f,
        mac[offset + 1],
        mac[offset + 2],
        mac[offset + 3],
    ]));
    let width = options.digits as usize;
    Ok(format!("{:0width$}", number % 10_u64.pow(options.digits)))
}

/// The secret and options of an enrollment URI, the text behind an
/// authenticator QR code:
/// `otpauth://totp/Label?secret=…&digits=6&period=30&algorithm=SHA1`.
/// Parameters the URI leaves out keep their defaults.
///
/// # Errors
///
/// Fails when `uri` is not an `otpauth://totp/` URI, has no `secret`, or has
/// a `digits`, `period` or `algorithm` that cannot be read. The message never
/// contains the URI, since the secret is part of it.
pub fn from_uri(uri: &str) -> Result<(String, Options)> {
    let url = reqwest::Url::parse(uri).map_err(|e| anyhow!("TOTP URI is not a URI: {e}"))?;
    ensure!(
        url.scheme() == "otpauth" && url.host_str() == Some("totp"),
        "TOTP URI must start with otpauth://totp/"
    );

    let mut secret = None;
    let mut options = Options::default();
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "secret" => secret = Some(value.into_owned()),
            "digits" => options.digits = value.parse().context("TOTP URI: digits")?,
            "period" => options.period = value.parse().context("TOTP URI: period")?,
            "algorithm" => options.algorithm = Algorithm::try_from(value.into_owned())?,
            _ => {}
        }
    }

    let secret = secret.ok_or_else(|| anyhow!("TOTP URI has no secret parameter"))?;
    Ok((secret, options))
}

/// Seconds since the Unix epoch on this machine's clock.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The key bytes of a base32 secret, forgiving about how it was copied.
fn decode_secret(secret: &str) -> Result<Vec<u8>> {
    let cleaned: String = secret
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '='))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    ensure!(!cleaned.is_empty(), "TOTP secret is empty");
    data_encoding::BASE32_NOPAD
        .decode(cleaned.as_bytes())
        .map_err(|_| anyhow!("TOTP secret is not valid base32"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Base32 of the ASCII digits `1234567890` repeated to `len` bytes, the
    /// shape of RFC 6238's test secrets.
    fn rfc_secret(len: usize) -> String {
        let key: Vec<u8> = b"1234567890".iter().copied().cycle().take(len).collect();
        data_encoding::BASE32.encode(&key)
    }

    #[test]
    fn rfc_6238_test_vectors() {
        let vectors: [(u64, &str, &str, &str); 6] = [
            (59, "94287082", "46119246", "90693936"),
            (1_111_111_109, "07081804", "68084774", "25091201"),
            (1_111_111_111, "14050471", "67062674", "99943326"),
            (1_234_567_890, "89005924", "91819424", "93441116"),
            (2_000_000_000, "69279037", "90698825", "38618901"),
            (20_000_000_000, "65353130", "77737706", "47863826"),
        ];
        for (time, sha1, sha256, sha512) in vectors {
            for (algorithm, len, expected) in [
                (Algorithm::Sha1, 20, sha1),
                (Algorithm::Sha256, 32, sha256),
                (Algorithm::Sha512, 64, sha512),
            ] {
                let options = Options {
                    digits: 8,
                    algorithm,
                    time: Some(time),
                    ..Options::default()
                };
                assert_eq!(
                    code(&rfc_secret(len), &options).unwrap(),
                    expected,
                    "{algorithm:?} at {time}"
                );
            }
        }
    }

    #[test]
    fn defaults_give_six_digits_and_secrets_may_be_copied_sloppily() {
        let at = Options {
            time: Some(59),
            ..Options::default()
        };
        assert_eq!(code(&rfc_secret(20), &at).unwrap(), "287082");
        assert_eq!(
            code("gezd gnbv-gy3t qojq gezd gnbv gy3t qojq==", &at).unwrap(),
            "287082"
        );
        assert_eq!(code(&rfc_secret(20), &Options::default()).unwrap().len(), 6);
    }

    #[test]
    fn bad_input_is_refused_without_echoing_the_secret() {
        let e = code("not!base32", &Options::default())
            .unwrap_err()
            .to_string();
        assert_eq!(e, "TOTP secret is not valid base32");
        assert!(code("", &Options::default()).is_err());
        assert!(
            code(
                "GEZDGNBV",
                &Options {
                    digits: 11,
                    ..Options::default()
                }
            )
            .is_err()
        );
        assert!(
            code(
                "GEZDGNBV",
                &Options {
                    period: 0,
                    ..Options::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn an_enrollment_uri_carries_secret_and_options() {
        let uri = "otpauth://totp/ACME:staff@example.test?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=ACME&digits=8&period=60&algorithm=sha256";
        let (secret, options) = from_uri(uri).unwrap();
        assert_eq!(secret, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(
            options,
            Options {
                digits: 8,
                period: 60,
                algorithm: Algorithm::Sha256,
                time: None
            }
        );

        let e = from_uri("otpauth://hotp/x?secret=GEZDGNBV")
            .unwrap_err()
            .to_string();
        assert!(!e.contains("GEZDGNBV"), "{e}");
        assert!(from_uri("otpauth://totp/x?digits=6").is_err());
    }

    #[test]
    fn options_read_from_script_values() {
        let options: Options = serde_json::from_value(
            serde_json::json!({ "digits": 8, "algorithm": "sha-512", "time": 59 }),
        )
        .unwrap();
        assert_eq!(code(&rfc_secret(64), &options).unwrap(), "90693936");
        assert!(serde_json::from_value::<Options>(serde_json::json!({ "digit": 8 })).is_err());
    }

    #[test]
    fn algorithm_names_follow_the_digest_parser_without_md5() {
        for (name, algorithm) in [
            ("SHA1", Algorithm::Sha1),
            ("sha", Algorithm::Sha1),
            ("sha-256", Algorithm::Sha256),
            ("Sha512", Algorithm::Sha512),
        ] {
            assert_eq!(
                Algorithm::try_from(name.to_string()).unwrap(),
                algorithm,
                "{name}"
            );
        }

        let e = Algorithm::try_from("md5".to_string())
            .unwrap_err()
            .to_string();
        assert_eq!(e, "unknown TOTP algorithm 'md5' (SHA1, SHA256, SHA512)");
    }
}
