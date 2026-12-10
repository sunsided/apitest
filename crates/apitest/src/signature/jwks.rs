//! Signing keys from JSON Web Key Sets (RFC 7517), as services publish them
//! at a URL such as `https://idp.example/.well-known/jwks.json`.
//!
//! A JWK's `kid` is the RFC 9421 `keyid` it verifies. Its algorithm follows
//! from `kty`, `crv` and `alg`:
//!
//! | JWK | algorithm |
//! |---|---|
//! | `kty: OKP`, `crv: Ed25519` | `ed25519` |
//! | `kty: EC`, `crv: P-256` (`alg: ES256` if given) | `ecdsa-p256-sha256` |
//! | `kty: EC`, `crv: P-384` (`alg: ES384` if given) | `ecdsa-p384-sha384` |
//! | `kty: RSA`, `alg: PS512` | `rsa-pss-sha512` |
//! | `kty: RSA`, `alg: RS256` | `rsa-v1_5-sha256` |
//! | `kty: oct` (`alg: HS256` if given) | `hmac-sha256` |
//!
//! An RSA key needs its `alg`, since the key alone does not say which padding
//! it signs with. ML-DSA has no finished JWK representation yet (the IETF
//! draft uses `kty: AKP`), so ML-DSA keys are configured inline.
//!
//! # Cryptography note
//!
//! Only public keys (and, for `oct`, a shared secret) are read; the key
//! components are turned into the encodings `aws-lc-rs` parses (raw Ed25519
//! keys, uncompressed EC points, PKCS #1 RSA keys) and verified there, as in
//! the parent module, whose post-quantum assessment applies. A JWKS is only as
//! trustworthy as the connection it is fetched over: use `https` URLs.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;

use super::{KeyAlgorithm, SigningKey, SigningKeys};

/// The keys of one JWKS by `kid`, each usable or with the reason it is not.
#[derive(Debug, Clone)]
pub(crate) struct KeySet {
    /// Where the set came from, without its query, for messages.
    pub(crate) url: String,
    /// The keys by `kid`.
    pub(crate) keys: BTreeMap<String, std::result::Result<SigningKey, String>>,
}

/// The keys a run verifies signatures with: `signing_keys:` first, then the
/// JWKS of `signing_jwks:` in order.
#[derive(Debug, Clone, Default)]
pub(crate) struct RunKeys {
    /// The inline keys, resolved.
    pub(crate) inline: SigningKeys,
    /// The fetched key sets.
    pub(crate) sets: Vec<KeySet>,
}

impl RunKeys {
    /// The key for `keyid`.
    ///
    /// # Errors
    ///
    /// Fails when the JWKS that has the `kid` cannot use it (an unsupported
    /// key type, an RSA key without `alg`), and when no source has it; the
    /// message names the sources that were searched.
    pub(crate) fn get(&self, keyid: &str) -> Result<SigningKey> {
        if let Some(key) = self.inline.get(keyid) {
            return Ok(key.clone());
        }

        for set in &self.sets {
            match set.keys.get(keyid) {
                Some(Ok(key)) => return Ok(key.clone()),
                Some(Err(why)) => {
                    bail!(
                        "keyid '{keyid}' in the JWKS at {} cannot be used: {why}",
                        set.url
                    )
                }
                None => {}
            }
        }

        let mut searched = vec![];
        if !self.inline.is_empty() {
            searched.push("signing_keys".to_string());
        }
        searched.extend(self.sets.iter().map(|s| format!("the JWKS at {}", s.url)));
        bail!("unknown keyid '{keyid}': not in {}", searched.join(" or "))
    }
}

/// A JSON Web Key Set.
#[derive(Deserialize)]
struct JwkSet {
    /// The keys.
    keys: Vec<Jwk>,
}

/// The members of a JWK this module reads; others are ignored.
#[derive(Deserialize)]
struct Jwk {
    /// Key id, matched against the signature's `keyid`.
    kid: Option<String>,
    /// Key type: `OKP`, `EC`, `RSA` or `oct`.
    kty: String,
    /// Curve of `OKP` and `EC` keys.
    crv: Option<String>,
    /// Intended algorithm (`ES256`, `PS512`, ...).
    alg: Option<String>,
    /// Public key (`OKP`) or x coordinate (`EC`).
    x: Option<String>,
    /// y coordinate (`EC`).
    y: Option<String>,
    /// RSA modulus.
    n: Option<String>,
    /// RSA public exponent.
    e: Option<String>,
    /// Shared secret (`oct`).
    k: Option<String>,
}

/// Parses the JWKS `body` fetched from `url` (printable, without its query).
/// Keys without a `kid` are skipped, since no signature can name them.
///
/// # Errors
///
/// Fails when the body is not a JWKS.
pub(crate) fn parse(url: &str, body: &[u8]) -> Result<KeySet> {
    let set: JwkSet = serde_json::from_slice(body)
        .map_err(|e| anyhow!("the JWKS at {url} is not a JSON Web Key Set: {e}"))?;
    let keys = set
        .keys
        .iter()
        .filter_map(|jwk| Some((jwk.kid.clone()?, signing_key(jwk))))
        .collect();
    Ok(KeySet {
        url: url.to_string(),
        keys,
    })
}

/// The key a JWK describes, as base64 bytes `aws-lc-rs` parses, or why it
/// cannot be used.
fn signing_key(jwk: &Jwk) -> std::result::Result<SigningKey, String> {
    let alg = jwk.alg.as_deref();
    let (alg, bytes) = match (jwk.kty.as_str(), jwk.crv.as_deref()) {
        ("OKP", Some("Ed25519")) => {
            expect_alg(alg, &["EdDSA", "Ed25519"])?;
            (KeyAlgorithm::Ed25519, member(jwk.x.as_ref(), "x")?)
        }
        ("EC", Some(crv @ ("P-256" | "P-384"))) => {
            let (key_alg, jose) = if crv == "P-256" {
                (KeyAlgorithm::EcdsaP256Sha256, "ES256")
            } else {
                (KeyAlgorithm::EcdsaP384Sha384, "ES384")
            };
            expect_alg(alg, &[jose])?;
            let mut point = vec![0x04];
            point.extend(member(jwk.y.as_ref(), "y").and_then(|y| {
                let mut x = member(jwk.x.as_ref(), "x")?;
                x.extend(y);
                Ok(x)
            })?);
            (key_alg, point)
        }
        ("RSA", _) => {
            let key_alg = match alg {
                Some("PS512") => KeyAlgorithm::RsaPssSha512,
                Some("RS256") => KeyAlgorithm::RsaV15Sha256,
                Some(other) => {
                    return Err(format!("RSA alg {other} is not supported (PS512, RS256)"));
                }
                None => {
                    return Err(
                        "an RSA key needs alg (PS512 or RS256) to choose the padding".into(),
                    );
                }
            };
            let n = member(jwk.n.as_ref(), "n")?;
            let e = member(jwk.e.as_ref(), "e")?;
            (key_alg, rsa_public_key(&n, &e))
        }
        ("oct", _) => {
            // An oct key fits any HMAC alg, so HS384/HS512 are unsupported, not mismatched.
            if let Some(other) = alg.filter(|a| *a != "HS256") {
                return Err(format!("oct alg {other} is not supported (HS256)"));
            }
            (KeyAlgorithm::HmacSha256, member(jwk.k.as_ref(), "k")?)
        }
        (kty, crv) => {
            return Err(format!(
                "kty {kty}{} is not supported",
                crv.map(|c| format!(" with crv {c}")).unwrap_or_default()
            ));
        }
    };

    Ok(SigningKey {
        alg,
        key: data_encoding::BASE64.encode(&bytes),
    })
}

/// Refuses an `alg` other than `allowed`; no `alg` is fine.
fn expect_alg(alg: Option<&str>, allowed: &[&str]) -> std::result::Result<(), String> {
    match alg {
        Some(a) if !allowed.contains(&a) => Err(format!(
            "alg {a} does not fit the key (expected {})",
            allowed.join(" or ")
        )),
        _ => Ok(()),
    }
}

/// The bytes of a base64url member.
fn member(value: Option<&String>, name: &str) -> std::result::Result<Vec<u8>, String> {
    let value = value.ok_or_else(|| format!("member {name} is missing"))?;
    data_encoding::BASE64URL_NOPAD
        .decode(value.trim_end_matches('=').as_bytes())
        .map_err(|_| format!("member {name} is not base64url"))
}

/// The PKCS #1 `RSAPublicKey` DER of modulus `n` and exponent `e`.
fn rsa_public_key(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut content = der_unsigned(n);
    content.extend(der_unsigned(e));
    der(0x30, &content)
}

/// A DER INTEGER of the unsigned big-endian `value`.
fn der_unsigned(value: &[u8]) -> Vec<u8> {
    let value = &value[value.iter().take_while(|b| **b == 0).count()..];
    let mut content = Vec::with_capacity(value.len() + 1);
    if value.first().is_none_or(|b| b & 0x80 != 0) {
        content.push(0);
    }
    content.extend_from_slice(value);
    der(0x02, &content)
}

/// A DER element with `tag` and `content`.
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len().to_be_bytes();
    let len = &len[len.iter().take_while(|b| **b == 0).count()..];
    match len {
        [] => out.push(0),
        [short] if *short < 0x80 => out.push(*short),
        long => {
            out.push(0x80 | u8::try_from(long.len()).unwrap_or(0));
            out.extend_from_slice(long);
        }
    }
    out.extend_from_slice(content);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::tests::{b24, signed_like_the_request};

    /// RFC 9421 Appendix B.1's keys as a JWKS: B.1.2 (with `alg: PS512`,
    /// which the RFC's JWK leaves out), B.1.3, B.1.4 and B.1.5.
    const RFC_JWKS: &str = r#"{"keys": [
        {"kty": "RSA", "kid": "test-key-rsa-pss", "alg": "PS512", "e": "AQAB",
         "n": "r4tmm3r20Wd_PbqvP1s2-QEtvpuRaV8Yq40gjUR8y2Rjxa6dpG2GXHbPfvMs8ct-Lh1GH45x28Rw3Ry53mm-oAXjyQ86OnDkZ5N8lYbggD4O3w6M6pAvLkhk95AndTrifbIFPNU8PPMO7OyrFAHqgDsznjPFmTOtCEcN2Z1FpWgchwuYLPL-Wokqltd11nqqzi-bJ9cvSKADYdUAAN5WUtzdpiy6LbTgSxP7ociU4Tn0g5I6aDZJ7A8Lzo0KSyZYoA485mqcO0GVAdVw9lq4aOT9v6d-nb4bnNkQVklLQ3fVAvJm-xdDOp9LCNCN48V2pnDOkFV6-U9nV5oyc6XI2w"},
        {"kty": "EC", "crv": "P-256", "kid": "test-key-ecc-p256",
         "x": "qIVYZVLCrPZHGHjP17CTW0_-D9Lfw0EkjqF7xB4FivA", "y": "Mc4nN9LTDOBhfoUeg8Ye9WedFRhnZXZJA12Qp0zZ6F0"},
        {"kty": "OKP", "crv": "Ed25519", "kid": "test-key-ed25519", "x": "JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs"},
        {"kty": "oct", "kid": "test-shared-secret",
         "k": "uzvJfB4u3N0Jy4T7NZ75MDVcr8zSTInedJtkgcu46YW4XByzNJjxBdtjUkdJPBtbmHhIDi6pcl8jsasjlTMtDQ"},
        {"kty": "RSA", "kid": "no-alg", "e": "AQAB", "n": "AQAB"},
        {"kty": "AKP", "kid": "ml-dsa", "alg": "ML-DSA-65", "pub": "AAAA"},
        {"kty": "OKP", "crv": "Ed25519", "x": "JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs"}
    ]}"#;

    /// The RFC keys as a run would see them, from a JWKS only.
    fn run_keys() -> RunKeys {
        RunKeys {
            inline: SigningKeys::new(),
            sets: vec![parse("https://keys.test/jwks.json", RFC_JWKS.as_bytes()).unwrap()],
        }
    }

    #[test]
    fn rfc_9421_vectors_verify_with_jwks_keys() {
        let keys = run_keys();
        let lookup = |id: &str| keys.get(id);
        b24().verify_with(lookup).unwrap();
        signed_like_the_request(
            r#"sig-b21=();created=1618884473;keyid="test-key-rsa-pss";nonce="b3k2pp5k7z-50gnwp.yemd""#,
            "sig-b21=:d2pmTvmbncD3xQm8E9ZV2828BjQWGgiwAaw5bAkgibUopemLJcWDy/lkbbHAve4cRAtx31Iq786U7it++wgGxbtRxf8Udx7zFZsckzXaJMkA7ChG52eSkFxykJeNqsrWH5S+oxNFlD4dzVuwe8DhTSja8xxbR/Z2cOGdCbzR72rgFWhzx2VjBqJzsPLMIQKhO4DGezXehhWwE56YCE+O6c0mKZsfxVrogUvA4HELjVKWmAvtl6UnCh8jYzuVG5WSb/QEVPnP5TmcAnLH1g+s++v6d4s8m0gCw1fV5/SITLq9mhho8K3+7EPYTU8IU1bLhdxO5Nyt8C8ssinQ98Xw9Q==:",
        )
        .verify_with(lookup)
        .unwrap();
        signed_like_the_request(
            r#"sig-b25=("date" "@authority" "content-type");created=1618884473;keyid="test-shared-secret""#,
            "sig-b25=:pxcQw6G3AjtMBQjwo8XzkZf/bws5LelbaMk5rGIGtE8=:",
        )
        .verify_with(lookup)
        .unwrap();
        signed_like_the_request(
            r#"sig-b26=("date" "@method" "@path" "@authority" "content-type" "content-length");created=1618884473;keyid="test-key-ed25519""#,
            "sig-b26=:wqcAqbmYJ2ji2glfAMaRy4gruYYnx2nEFN2HN6jrnDnQCK1u02Gb04v9EDgwUPiu4A0w6vuQv5lIp5WPpBKRCw==:",
        )
        .verify_with(lookup)
        .unwrap();
    }

    #[test]
    fn unusable_and_unknown_kids_say_why_and_where() {
        let keys = run_keys();
        let e = keys.get("no-alg").unwrap_err().to_string();
        assert_eq!(
            e,
            "keyid 'no-alg' in the JWKS at https://keys.test/jwks.json cannot be used: an RSA key needs alg (PS512 or RS256) to choose the padding"
        );
        let e = keys.get("ml-dsa").unwrap_err().to_string();
        assert!(e.ends_with("kty AKP is not supported"), "{e}");
        let e = keys.get("nobody").unwrap_err().to_string();
        assert_eq!(
            e,
            "unknown keyid 'nobody': not in the JWKS at https://keys.test/jwks.json"
        );

        let mut both = run_keys();
        both.inline.insert(
            "nobody".into(),
            SigningKey {
                alg: KeyAlgorithm::HmacSha256,
                key: "c2VjcmV0".into(),
            },
        );
        assert!(both.get("nobody").is_ok());
        let e = both.get("other").unwrap_err().to_string();
        assert!(
            e.ends_with("not in signing_keys or the JWKS at https://keys.test/jwks.json"),
            "{e}"
        );

        let e = parse("https://keys.test/x", b"{}").unwrap_err().to_string();
        assert!(
            e.starts_with("the JWKS at https://keys.test/x is not a JSON Web Key Set"),
            "{e}"
        );
    }

    #[test]
    fn mismatched_algs_and_missing_members_are_refused() {
        let key = |json: &str| signing_key(&serde_json::from_str(json).unwrap());
        assert!(
            key(r#"{"kty": "EC", "crv": "P-256", "alg": "ES384", "x": "AA", "y": "AA"}"#)
                .unwrap_err()
                .contains("alg ES384 does not fit")
        );
        assert_eq!(
            key(r#"{"kty": "oct", "alg": "HS512", "k": "AA"}"#).unwrap_err(),
            "oct alg HS512 is not supported (HS256)"
        );
        assert!(key(r#"{"kty": "oct", "alg": "HS256", "k": "AA"}"#).is_ok());
        assert_eq!(
            key(r#"{"kty": "OKP", "crv": "Ed25519"}"#).unwrap_err(),
            "member x is missing"
        );
        assert_eq!(
            key(r#"{"kty": "OKP", "crv": "X25519", "x": "AA"}"#).unwrap_err(),
            "kty OKP with crv X25519 is not supported"
        );
    }

    #[test]
    fn der_lengths_and_integers() {
        assert_eq!(der_unsigned(&[0x00, 0x01]), [0x02, 0x01, 0x01]);
        assert_eq!(der_unsigned(&[0x80]), [0x02, 0x02, 0x00, 0x80]);
        assert_eq!(der_unsigned(&[]), [0x02, 0x01, 0x00]);
        assert_eq!(&der(0x04, &[0; 200])[..3], [0x04, 0x81, 200]);
        assert_eq!(&der(0x04, &[0; 300])[..4], [0x04, 0x82, 0x01, 0x2c]);
    }
}
