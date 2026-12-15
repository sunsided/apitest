//! HTTP message signatures (RFC 9421) on responses.
//!
//! A service signs a response by listing the parts it covers in
//! `Signature-Input` and putting the signature over them in `Signature`.
//! [`Response::verify_signature`] rebuilds the signature base from the
//! response (and, for request components, from the request that produced it)
//! and checks every signature with the key its `keyid` names in
//! [`SigningKeys`].
//!
//! ```no_run
//! use apitest::signature::{KeyAlgorithm, SigningKey, SigningKeys};
//!
//! # fn check(resp: &apitest::http::Response) -> anyhow::Result<()> {
//! let mut keys = SigningKeys::new();
//! keys.insert(
//!     "test-key-ed25519".into(),
//!     SigningKey {
//!         alg: KeyAlgorithm::Ed25519,
//!         key: "MCowBQYDK2VwAyEAJrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=".into(),
//!     },
//! );
//! resp.verify_signature(&keys)?;
//! # Ok(())
//! # }
//! ```
//!
//! # Cryptography note
//!
//! Verification only: apitest checks signatures a service under test made,
//! with the algorithm the configured key names, all through `aws-lc-rs`, the
//! crypto provider the TLS stack already uses. Ed25519, ECDSA and RSA are
//! broken by Shor's algorithm on a large quantum computer; they are here
//! because services use them today. ML-DSA-44/65/87 (FIPS 204) are NIST's
//! post-quantum signatures and are not affected by Shor's algorithm; they are
//! not in the RFC 9421 algorithm registry yet, so they are named through the
//! key's `alg` only. HMAC-SHA-256 keeps a sufficient margin against Grover's
//! algorithm, which halves its security level.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use aws_lc_rs::signature::{self, UnparsedPublicKey, VerificationAlgorithm};
use serde::{Deserialize, Serialize};
use sfv::{BareItem, Dictionary, FieldType as _, InnerList, Item, ListEntry, Parser};

use crate::http::Response;

pub(crate) mod jwks;
mod sign;

pub use sign::sign;

/// How far a signature's `created` time may lie in the future, for clocks
/// that are not quite in step.
const CLOCK_SKEW_SECS: i64 = 60;

/// The signature algorithm of a key, by its RFC 9421 name (`ml-dsa-*` are
/// this crate's names for FIPS 204, which the registry does not list yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum KeyAlgorithm {
    /// `ed25519`: `EdDSA` over Curve25519.
    Ed25519,
    /// `ecdsa-p256-sha256`: ECDSA over P-256 with SHA-256, `r || s` encoded.
    EcdsaP256Sha256,
    /// `ecdsa-p384-sha384`: ECDSA over P-384 with SHA-384, `r || s` encoded.
    EcdsaP384Sha384,
    /// `rsa-pss-sha512`: RSASSA-PSS with SHA-512.
    RsaPssSha512,
    /// `rsa-v1_5-sha256`: RSASSA-PKCS1-v1_5 with SHA-256.
    RsaV15Sha256,
    /// `hmac-sha256`: HMAC with SHA-256 and a shared secret.
    HmacSha256,
    /// `ml-dsa-44`: ML-DSA (FIPS 204), security category 2.
    MlDsa44,
    /// `ml-dsa-65`: ML-DSA (FIPS 204), security category 3.
    MlDsa65,
    /// `ml-dsa-87`: ML-DSA (FIPS 204), security category 5.
    MlDsa87,
}

impl KeyAlgorithm {
    /// Every algorithm with its name, in the order error messages list them.
    const ALL: [(KeyAlgorithm, &'static str); 9] = [
        (KeyAlgorithm::Ed25519, "ed25519"),
        (KeyAlgorithm::EcdsaP256Sha256, "ecdsa-p256-sha256"),
        (KeyAlgorithm::EcdsaP384Sha384, "ecdsa-p384-sha384"),
        (KeyAlgorithm::RsaPssSha512, "rsa-pss-sha512"),
        (KeyAlgorithm::RsaV15Sha256, "rsa-v1_5-sha256"),
        (KeyAlgorithm::HmacSha256, "hmac-sha256"),
        (KeyAlgorithm::MlDsa44, "ml-dsa-44"),
        (KeyAlgorithm::MlDsa65, "ml-dsa-65"),
        (KeyAlgorithm::MlDsa87, "ml-dsa-87"),
    ];

    /// The algorithm's name, as `alg` carries it.
    #[must_use]
    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(a, _)| *a == self)
            .map_or("", |(_, n)| n)
    }

    /// The `aws-lc-rs` verifier of a public-key algorithm; `None` for HMAC.
    fn verifier(self) -> Option<&'static dyn VerificationAlgorithm> {
        Some(match self {
            KeyAlgorithm::Ed25519 => &signature::ED25519,
            KeyAlgorithm::EcdsaP256Sha256 => &signature::ECDSA_P256_SHA256_FIXED,
            KeyAlgorithm::EcdsaP384Sha384 => &signature::ECDSA_P384_SHA384_FIXED,
            KeyAlgorithm::RsaPssSha512 => &signature::RSA_PSS_2048_8192_SHA512,
            KeyAlgorithm::RsaV15Sha256 => &signature::RSA_PKCS1_2048_8192_SHA256,
            KeyAlgorithm::MlDsa44 => &signature::ML_DSA_44,
            KeyAlgorithm::MlDsa65 => &signature::ML_DSA_65,
            KeyAlgorithm::MlDsa87 => &signature::ML_DSA_87,
            KeyAlgorithm::HmacSha256 => return None,
        })
    }
}

impl FromStr for KeyAlgorithm {
    type Err = anyhow::Error;

    /// Reads an algorithm name, ignoring case.
    fn from_str(name: &str) -> Result<Self> {
        Self::ALL
            .iter()
            .find(|(_, n)| n.eq_ignore_ascii_case(name))
            .map(|(a, _)| *a)
            .ok_or_else(|| {
                let known: Vec<_> = Self::ALL.iter().map(|(_, n)| *n).collect();
                anyhow!(
                    "unknown signature algorithm '{name}' ({})",
                    known.join(", ")
                )
            })
    }
}

impl From<KeyAlgorithm> for String {
    /// The algorithm's name ([`KeyAlgorithm::name`]).
    fn from(alg: KeyAlgorithm) -> Self {
        alg.name().to_string()
    }
}

impl TryFrom<String> for KeyAlgorithm {
    type Error = anyhow::Error;

    /// Like [`FromStr`], for configuration files.
    fn try_from(name: String) -> Result<Self> {
        name.parse()
    }
}

/// A key a service signs responses with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigningKey {
    /// The algorithm the key is used with. A signature whose `alg` parameter
    /// names another one is refused.
    pub alg: KeyAlgorithm,
    /// For public keys: PEM (`-----BEGIN PUBLIC KEY-----`, also PKCS #1 RSA),
    /// or base64 of the DER `SubjectPublicKeyInfo` or the raw key. For
    /// `hmac-sha256`: the shared secret, base64 encoded; it is registered with
    /// the run's redactor when verified inside a fixture, hook, test or
    /// cleanup. Outside one (or on a task spawned from one) there is no run
    /// to register it with: register it yourself
    /// ([`crate::redact::Redactor::secret`]) if it could end up in output.
    pub key: String,
}

/// Keys by the `keyid` signatures name them with.
pub type SigningKeys = BTreeMap<String, SigningKey>;

/// One signature of a response: its `Signature-Input` and `Signature` members.
struct Signed {
    /// The label both headers use for it (`sig1`).
    label: String,
    /// The covered components and the signature parameters.
    input: InnerList,
    /// The signature bytes.
    signature: Vec<u8>,
}

impl Response {
    /// Verifies the HTTP message signatures (RFC 9421) of the response: every
    /// signature `Signature-Input` lists must have its `Signature`, name a
    /// `keyid` in `keys`, agree with the key's algorithm, be valid over the
    /// signature base, have a `created` time not in the future and, if it
    /// has one, an `expires` time not passed.
    ///
    /// The signature base covers `@status`, the request components
    /// `@method`, `@scheme`, `@authority`, `@path`, `@query`,
    /// `@query-param;name=..`, `@target-uri` and `@request-target`, and header
    /// fields. Header fields come from the response, or with `;req` from the
    /// request that produced it. Request components are resolved against that
    /// request with or without `;req`, since some services leave the
    /// parameter out. The query is the one recorded as sent
    /// ([`crate::http::SentRequest::query`]).
    ///
    /// The `nonce` parameter is not checked: replay protection needs the
    /// nonces seen per `keyid` kept across responses, which this check does
    /// not do. A replayed response with a valid signature verifies.
    ///
    /// # Errors
    ///
    /// Fails with the reason: no signature, an unknown `keyid`, an
    /// unsupported component, a missing header field, a time out of range,
    /// or `signature sig1 (ed25519, keyid …) is invalid over:` and the
    /// signature base. Key material never appears in the message.
    pub fn verify_signature(&self, keys: &SigningKeys) -> Result<()> {
        if let Ok(cx) = crate::context::current() {
            for key in keys.values().filter(|k| k.alg == KeyAlgorithm::HmacSha256) {
                cx.config().redactor.secret(&key.key);
            }
        }

        self.verify_with(|keyid| {
            keys.get(keyid)
                .cloned()
                .ok_or_else(|| anyhow!("unknown keyid '{keyid}'"))
        })
    }

    /// [`Response::verify_signature`] with the key `lookup` returns for each
    /// `keyid`, or the error that explains why there is none.
    fn verify_with(&self, lookup: impl Fn(&str) -> Result<SigningKey>) -> Result<()> {
        let signatures = self.signatures()?;
        ensure!(
            !signatures.is_empty(),
            "no signature to verify: the response has no Signature-Input header"
        );

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        for signed in &signatures {
            self.verify_one(signed, &lookup, now)?;
        }

        Ok(())
    }

    /// [`Response::verify_signature`] with the run's keys, for use inside a
    /// fixture, hook, test or cleanup: `signing_keys:` in `apitest.nova` (see
    /// [`crate::Ctx::signing_keys`]), then the JSON Web Key Sets of
    /// `signing_jwks:`, fetched once per run when first needed.
    ///
    /// # Errors
    ///
    /// Fails outside a run, when no keys are configured, a key's variable is
    /// not set or a JWKS cannot be fetched (the message names its URL), when a
    /// `keyid` is in neither source, and like [`Response::verify_signature`].
    pub async fn verify_signature_with_run_keys(&self) -> Result<()> {
        self.verify_signature_in(&crate::context::current()?).await
    }

    /// [`Response::verify_signature_with_run_keys`] with the run of `cx`.
    pub(crate) async fn verify_signature_in(&self, cx: &crate::Ctx) -> Result<()> {
        let keys = cx.run_signing_keys().await?;
        self.verify_with(|keyid| keys.get(keyid))
    }

    /// The signatures `Signature-Input` lists, each with its `Signature`.
    fn signatures(&self) -> Result<Vec<Signed>> {
        let Some(inputs) = self.header("Signature-Input") else {
            return Ok(vec![]);
        };

        let inputs = parse_dictionary("Signature-Input", inputs)?;
        let values = parse_dictionary("Signature", self.header("Signature").unwrap_or_default())?;
        inputs
            .into_iter()
            .map(|(label, entry)| {
                let ListEntry::InnerList(input) = entry else {
                    bail!("Signature-Input: {label} is not a list of components");
                };
                let signature = match values.get(&label) {
                    Some(ListEntry::Item(Item {
                        bare_item: BareItem::ByteSequence(bytes),
                        ..
                    })) => bytes.clone(),
                    Some(_) => bail!("Signature: {label} is not a byte sequence"),
                    None => {
                        bail!("signature {label} is listed in Signature-Input but has no Signature")
                    }
                };
                Ok(Signed {
                    label: label.as_str().to_string(),
                    input,
                    signature,
                })
            })
            .collect()
    }

    /// Checks one signature: key, algorithm, times, then the cryptography.
    fn verify_one(
        &self,
        signed: &Signed,
        lookup: &impl Fn(&str) -> Result<SigningKey>,
        now: i64,
    ) -> Result<()> {
        let label = &signed.label;
        let keyid = string_param(&signed.input, "keyid")
            .ok_or_else(|| anyhow!("signature {label} has no keyid"))?;
        let key = lookup(keyid).with_context(|| format!("signature {label}"))?;
        if let Some(alg) = string_param(&signed.input, "alg") {
            ensure!(
                alg.eq_ignore_ascii_case(key.alg.name()),
                "signature {label}: alg '{alg}' does not match key '{keyid}' ({})",
                key.alg.name()
            );
        }

        check_times(signed, now)?;
        let base = self
            .signature_base(&signed.input)
            .with_context(|| format!("signature {label}"))?;
        if verify_bytes(&key, base.as_bytes(), &signed.signature)? {
            return Ok(());
        }

        bail!(
            "signature {label} ({}, keyid {keyid}) is invalid over:\n{base}",
            key.alg.name()
        )
    }

    /// The signature base of RFC 9421 section 2.5: one line per covered
    /// component, then `"@signature-params"`.
    fn signature_base(&self, input: &InnerList) -> Result<String> {
        let mut base = String::new();
        let mut seen = Vec::new();
        for component in &input.items {
            let id = component.serialize();
            ensure!(!seen.contains(&id), "component {id} is covered twice");
            let value = self.component_value(component)?;
            let _ = writeln!(base, "{id}: {value}");
            seen.push(id);
        }

        let params = vec![ListEntry::InnerList(input.clone())]
            .serialize()
            .ok_or_else(|| anyhow!("Signature-Input cannot be serialized"))?;
        let _ = write!(base, "\"@signature-params\": {params}");
        Ok(base)
    }

    /// The value of one covered component; a field value without leading and
    /// trailing SP and HTAB, as RFC 9421 section 2.1 canonicalizes it.
    fn component_value(&self, component: &Item) -> Result<String> {
        let id = component.serialize();
        let BareItem::String(name) = &component.bare_item else {
            bail!("component {id} is not a string");
        };
        let name = name.as_str();
        let (mut req, mut param_name) = (false, None);
        for (key, value) in &component.params {
            match (key.as_str(), value) {
                ("req", BareItem::Boolean(true)) => req = true,
                ("name", BareItem::String(n)) if name == "@query-param" => {
                    param_name = Some(n.as_str());
                }
                _ => bail!(
                    "component {id}: only the req parameter (and name on @query-param) is supported"
                ),
            }
        }

        if name == "@query-param" {
            let param = param_name.ok_or_else(|| anyhow!("{id} needs a name parameter"))?;
            return query_param(self.request_query().as_deref(), param);
        }
        if name.starts_with('@') {
            return self.derived_value(name, req);
        }

        let value = if req {
            self.request.header(name)
        } else {
            self.header(name)
        };
        let from = if req { "request" } else { "response" };
        value
            .map(|v| v.trim_matches([' ', '\t']).to_string())
            .ok_or_else(|| anyhow!("covered field {name} is missing from the {from}"))
    }

    /// The value of a derived component (`@status`, `@method`, ...).
    fn derived_value(&self, name: &str, req: bool) -> Result<String> {
        if name == "@status" {
            ensure!(!req, "@status;req does not exist: a request has no status");
            return Ok(self.status.to_string());
        }
        if name == "@method" {
            return Ok(self.request.method.clone());
        }

        let url = reqwest::Url::parse(&self.request.url)
            .map_err(|e| anyhow!("{name}: the request URL cannot be read: {e}"))?;
        match name {
            "@scheme" => Ok(url.scheme().to_string()),
            "@authority" => {
                let host = url.host_str().unwrap_or_default();
                Ok(url
                    .port()
                    .map_or_else(|| host.to_string(), |p| format!("{host}:{p}")))
            }
            "@path" => Ok(if url.path().is_empty() {
                "/"
            } else {
                url.path()
            }
            .to_string()),
            "@query" => Ok(format!("?{}", self.request_query().unwrap_or_default())),
            "@request-target" => Ok(match self.request_query() {
                Some(query) => format!("{}?{query}", url.path()),
                None => url.path().to_string(),
            }),
            "@target-uri" => {
                let mut target = url.clone();
                let _ = target.set_username("");
                let _ = target.set_password(None);
                target.set_query(self.request_query().as_deref());
                target.set_fragment(None);
                Ok(target.to_string())
            }
            _ => bail!("unknown derived component {name}"),
        }
    }

    /// The query string the request was sent with: [`SentRequest::query`], or
    /// the one in its URL for requests recorded without it.
    ///
    /// Requests apitest sends always record their query, so the fallback only
    /// serves a [`SentRequest`] built by hand with the query in `url`; there
    /// it is a best-effort reconstruction, right when `url` holds the query as
    /// sent. The path of `@path`, `@request-target` and `@target-uri` comes
    /// from `url`, parsed by the same URL parser `reqwest` sent it with.
    ///
    /// [`SentRequest`]: crate::http::SentRequest
    /// [`SentRequest::query`]: crate::http::SentRequest::query
    fn request_query(&self) -> Option<String> {
        self.request.query.clone().or_else(|| {
            reqwest::Url::parse(&self.request.url)
                .ok()
                .and_then(|u| u.query().map(str::to_string))
        })
    }
}

/// The `@query-param` value of the parameter whose encoded name is `name`
/// (RFC 9421 section 2.2.8): parsed as form data, then percent-encoded.
fn query_param(query: Option<&str>, name: &str) -> Result<String> {
    let mut parsed = reqwest::Url::parse("http://query.invalid/")?;
    parsed.set_query(query);
    let mut values = parsed
        .query_pairs()
        .filter(|(n, _)| form_encode(n) == name)
        .map(|(_, v)| form_encode(&v));
    let value = values
        .next()
        .ok_or_else(|| anyhow!("query parameter {name} is not in the request"))?;
    ensure!(
        values.next().is_none(),
        "query parameter {name} occurs more than once, so it cannot be covered on its own"
    );

    Ok(value)
}

/// `s` percent-encoded as RFC 9421 `@query-param` wants it: every byte but
/// ASCII letters, digits and `*-._` as `%XX`, spaces too.
fn form_encode(s: &str) -> String {
    s.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"*-._".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

/// Parses a structured-field dictionary header.
fn parse_dictionary(header: &str, value: &str) -> Result<Dictionary> {
    Parser::new(value)
        .parse::<Dictionary>()
        .map_err(|e| anyhow!("{header} is not a structured-field dictionary: {e}"))
}

/// A string parameter of the signature (`keyid`, `alg`).
fn string_param<'a>(input: &'a InnerList, name: &str) -> Option<&'a str> {
    input
        .params
        .iter()
        .find(|(k, _)| k.as_str() == name)
        .and_then(|(_, v)| v.as_string())
        .map(sfv::StringRef::as_str)
}

/// An integer parameter of the signature (`created`, `expires`).
fn integer_param(input: &InnerList, name: &str) -> Result<Option<i64>> {
    match input.params.iter().find(|(k, _)| k.as_str() == name) {
        None => Ok(None),
        Some((_, v)) => v
            .as_integer()
            .map(i64::from)
            .map(Some)
            .ok_or_else(|| anyhow!("{name} is not an integer")),
    }
}

/// Refuses a signature created in the future (beyond [`CLOCK_SKEW_SECS`]) or
/// past its `expires` time.
fn check_times(signed: &Signed, now: i64) -> Result<()> {
    let label = &signed.label;
    if let Some(created) = integer_param(&signed.input, "created")? {
        ensure!(
            created <= now + CLOCK_SKEW_SECS,
            "signature {label} was created in the future ({created}, now {now})"
        );
    }
    if let Some(expires) = integer_param(&signed.input, "expires")? {
        ensure!(
            now <= expires,
            "signature {label} expired at {expires} (now {now})"
        );
    }

    Ok(())
}

/// Whether `signature` is valid for `message` under `key`.
///
/// # Cryptography note
///
/// Public-key signatures go to `aws-lc-rs`'s verifiers for the key's
/// algorithm (ECDSA as fixed-length `r || s`, as RFC 9421 encodes it);
/// HMAC-SHA-256 is compared in constant time by `aws_lc_rs::hmac::verify`.
/// The post-quantum assessment is in the module documentation.
fn verify_bytes(key: &SigningKey, message: &[u8], signature: &[u8]) -> Result<bool> {
    Ok(verify(key.alg, &key_bytes(key)?, message, signature))
}

/// Whether `signature` is a valid signature of `message` under `alg` with
/// `key`: a public key (SPKI DER, or the raw form `aws-lc-rs` accepts for
/// the algorithm) or, for `hmac-sha256`, the shared secret.
///
/// # Cryptography note
///
/// As [`verify_bytes`]: `aws-lc-rs` verifiers, HMAC compared in constant
/// time.
#[must_use]
pub fn verify(alg: KeyAlgorithm, key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    if let Some(algorithm) = alg.verifier() {
        return UnparsedPublicKey::new(algorithm, key)
            .verify(message, signature)
            .is_ok();
    }

    let secret = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, key);
    aws_lc_rs::hmac::verify(&secret, message, signature).is_ok()
}

/// The bytes of a configured key: PEM or base64 (standard or URL-safe, with
/// or without padding). Errors never contain the key.
fn key_bytes(key: &SigningKey) -> Result<Vec<u8>> {
    decode_key(key.alg, &key.key)
}

/// The bytes of a key given as text, as [`key_bytes`] reads it.
pub(crate) fn decode_key(alg: KeyAlgorithm, key: &str) -> Result<Vec<u8>> {
    let text: String = if key.contains("-----BEGIN") {
        key.lines().filter(|l| !l.starts_with("-----")).collect()
    } else {
        key.to_string()
    };
    decode_base64(&text).ok_or_else(|| anyhow!("the {} key is neither PEM nor base64", alg.name()))
}

/// The bytes of base64 text, standard or URL-safe, with or without padding;
/// whitespace is ignored.
pub(crate) fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    [
        data_encoding::BASE64,
        data_encoding::BASE64_NOPAD,
        data_encoding::BASE64URL,
        data_encoding::BASE64URL_NOPAD,
    ]
    .iter()
    .find_map(|encoding| encoding.decode(text.as_bytes()).ok())
}

#[cfg(test)]
pub(crate) mod tests {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair as _, PqdsaKeyPair, RsaKeyPair};

    use super::*;

    /// RFC 9421 B.1.2, `test-key-rsa-pss`.
    const RSA_PSS: &str = "-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAr4tmm3r20Wd/PbqvP1s2
+QEtvpuRaV8Yq40gjUR8y2Rjxa6dpG2GXHbPfvMs8ct+Lh1GH45x28Rw3Ry53mm+
oAXjyQ86OnDkZ5N8lYbggD4O3w6M6pAvLkhk95AndTrifbIFPNU8PPMO7OyrFAHq
gDsznjPFmTOtCEcN2Z1FpWgchwuYLPL+Wokqltd11nqqzi+bJ9cvSKADYdUAAN5W
Utzdpiy6LbTgSxP7ociU4Tn0g5I6aDZJ7A8Lzo0KSyZYoA485mqcO0GVAdVw9lq4
aOT9v6d+nb4bnNkQVklLQ3fVAvJm+xdDOp9LCNCN48V2pnDOkFV6+U9nV5oyc6XI
2wIDAQAB
-----END PUBLIC KEY-----";
    /// RFC 9421 B.1.3, `test-key-ecc-p256`.
    const ECC_P256: &str = "-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEqIVYZVLCrPZHGHjP17CTW0/+D9Lf
w0EkjqF7xB4FivAxzic30tMM4GF+hR6Dxh71Z50VGGdldkkDXZCnTNnoXQ==
-----END PUBLIC KEY-----";
    /// RFC 9421 B.1.4, `test-key-ed25519`.
    const ED25519: &str = "-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEAJrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=
-----END PUBLIC KEY-----";
    /// RFC 9421 B.1.5, `test-shared-secret`.
    const SHARED_SECRET: &str =
        "uzvJfB4u3N0Jy4T7NZ75MDVcr8zSTInedJtkgcu46YW4XByzNJjxBdtjUkdJPBtbmHhIDi6pcl8jsasjlTMtDQ==";

    /// The keys of RFC 9421 Appendix B.1.
    fn rfc_keys() -> SigningKeys {
        [
            ("test-key-rsa-pss", KeyAlgorithm::RsaPssSha512, RSA_PSS),
            ("test-key-ecc-p256", KeyAlgorithm::EcdsaP256Sha256, ECC_P256),
            ("test-key-ed25519", KeyAlgorithm::Ed25519, ED25519),
            (
                "test-shared-secret",
                KeyAlgorithm::HmacSha256,
                SHARED_SECRET,
            ),
        ]
        .into_iter()
        .map(|(id, alg, key)| {
            (
                id.to_string(),
                SigningKey {
                    alg,
                    key: key.to_string(),
                },
            )
        })
        .collect()
    }

    /// A response with `status` and `headers`, produced by RFC 9421's
    /// test-request (`POST http://example.com/foo`).
    fn response(status: u16, headers: &[(&str, &str)]) -> Response {
        Response {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: serde_json::Value::Null,
            text: String::new(),
            bytes: bytes::Bytes::new(),
            elapsed_ms: 0.0,
            operation: None,
            request: crate::http::SentRequest {
                method: "POST".into(),
                url: "http://example.com/foo".into(),
                headers: BTreeMap::from([("Host".into(), "example.com".into())]),
                query: Some("param=Value&Pet=dog".into()),
            },
            trace: None,
        }
    }

    /// RFC 9421's test-response with a signature (B.2.4).
    pub(super) fn b24() -> Response {
        response(
            200,
            &[
                ("date", "Tue, 20 Apr 2021 02:07:56 GMT"),
                ("content-type", "application/json"),
                (
                    "content-digest",
                    "sha-512=:mEWXIS7MaLRuGgxOBdODa3xqM1XdEvxoYhvlCFJ41QJgJc4GTsPp29l5oGX69wWdXymyU0rjJuahq4l5aGgfLQ==:",
                ),
                ("content-length", "23"),
                (
                    "signature-input",
                    r#"sig-b24=("@status" "content-type" "content-digest" "content-length");created=1618884473;keyid="test-key-ecc-p256""#,
                ),
                (
                    "signature",
                    "sig-b24=:wNmSUAhwb5LxtOtOpNa6W5xj067m5hFrj0XQ4fvpaCLx0NKocgPquLgyahnzDnDAUy5eCdlYUEkLIj+32oiasw==:",
                ),
            ],
        )
    }

    /// A response carrying the test-request's header fields and one of the
    /// RFC's request signatures, which then cover `@method`, `@path` and
    /// `@authority` without `;req`: the form some services send. It carries the
    /// test-request's `Content-Digest` too, for B.2.2 and B.2.3.
    pub(super) fn signed_like_the_request(input: &str, signature: &str) -> Response {
        response(
            200,
            &[
                ("date", "Tue, 20 Apr 2021 02:07:55 GMT"),
                ("content-type", "application/json"),
                ("content-length", "18"),
                (
                    "content-digest",
                    "sha-512=:WZDPaVn/7XgHaAy8pmojAkGWoRx2UFChF41A2svX+TaPm+AbwAgBWnrIiYllu7BNNyealdVLvRwEmTHWXvJwew==:",
                ),
                ("signature-input", input),
                ("signature", signature),
            ],
        )
    }

    #[test]
    fn rfc_9421_test_vectors_verify() {
        let keys = rfc_keys();
        b24().verify_signature(&keys).unwrap();

        // B.2.1: no components, rsa-pss-sha512.
        signed_like_the_request(
            r#"sig-b21=();created=1618884473;keyid="test-key-rsa-pss";nonce="b3k2pp5k7z-50gnwp.yemd""#,
            "sig-b21=:d2pmTvmbncD3xQm8E9ZV2828BjQWGgiwAaw5bAkgibUopemLJcWDy/lkbbHAve4cRAtx31Iq786U7it++wgGxbtRxf8Udx7zFZsckzXaJMkA7ChG52eSkFxykJeNqsrWH5S+oxNFlD4dzVuwe8DhTSja8xxbR/Z2cOGdCbzR72rgFWhzx2VjBqJzsPLMIQKhO4DGezXehhWwE56YCE+O6c0mKZsfxVrogUvA4HELjVKWmAvtl6UnCh8jYzuVG5WSb/QEVPnP5TmcAnLH1g+s++v6d4s8m0gCw1fV5/SITLq9mhho8K3+7EPYTU8IU1bLhdxO5Nyt8C8ssinQ98Xw9Q==:",
        )
        .verify_signature(&keys)
        .unwrap();
        // B.2.5: hmac-sha256.
        signed_like_the_request(
            r#"sig-b25=("date" "@authority" "content-type");created=1618884473;keyid="test-shared-secret""#,
            "sig-b25=:pxcQw6G3AjtMBQjwo8XzkZf/bws5LelbaMk5rGIGtE8=:",
        )
        .verify_signature(&keys)
        .unwrap();
        // B.2.6: ed25519.
        signed_like_the_request(
            r#"sig-b26=("date" "@method" "@path" "@authority" "content-type" "content-length");created=1618884473;keyid="test-key-ed25519""#,
            "sig-b26=:wqcAqbmYJ2ji2glfAMaRy4gruYYnx2nEFN2HN6jrnDnQCK1u02Gb04v9EDgwUPiu4A0w6vuQv5lIp5WPpBKRCw==:",
        )
        .verify_signature(&keys)
        .unwrap();
        // B.2.2: @query-param, rsa-pss-sha512.
        signed_like_the_request(
            r#"sig-b22=("@authority" "content-digest" "@query-param";name="Pet");created=1618884473;keyid="test-key-rsa-pss";tag="header-example""#,
            "sig-b22=:LjbtqUbfmvjj5C5kr1Ugj4PmLYvx9wVjZvD9GsTT4F7GrcQEdJzgI9qHxICagShLRiLMlAJjtq6N4CDfKtjvuJyE5qH7KT8UCMkSowOB4+ECxCmT8rtAmj/0PIXxi0A0nxKyB09RNrCQibbUjsLS/2YyFYXEu4TRJQzRw1rLEuEfY17SARYhpTlaqwZVtR8NV7+4UKkjqpcAoFqWFQh62s7Cl+H2fjBSpqfZUJcsIk4N6wiKYd4je2U/lankenQ99PZfB4jY3I5rSV2DSBVkSFsURIjYErOs0tFTQosMTAoxk//0RoKUqiYY8Bh0aaUEb0rQl3/XaVe4bXTugEjHSw==:",
        )
        .verify_signature(&keys)
        .unwrap();
        // B.2.3: @query and full coverage, rsa-pss-sha512.
        signed_like_the_request(
            r#"sig-b23=("date" "@method" "@path" "@query" "@authority" "content-type" "content-digest" "content-length");created=1618884473;keyid="test-key-rsa-pss""#,
            "sig-b23=:bbN8oArOxYoyylQQUU6QYwrTuaxLwjAC9fbY2F6SVWvh0yBiMIRGOnMYwZ/5MR6fb0Kh1rIRASVxFkeGt683+qRpRRU5p2voTp768ZrCUb38K0fUxN0O0iC59DzYx8DFll5GmydPxSmme9v6ULbMFkl+V5B1TP/yPViV7KsLNmvKiLJH1pFkh/aYA2HXXZzNBXmIkoQoLd7YfW91kE9o/CCoC1xMy7JA1ipwvKvfrs65ldmlu9bpG6A9BmzhuzF8Eim5f8ui9eH8LZH896+QIF61ka39VBrohr9iyMUJpvRX2Zbhl5ZJzSRxpJyoEZAFL2FUo5fTIztsDZKEgM4cUA==:",
        )
        .verify_signature(&keys)
        .unwrap();
    }

    #[test]
    fn query_components_follow_rfc_9421() {
        let mut r = response(200, &[]);
        r.request.url = "https://user:pw@www.example.com/parameters".into();
        r.request.query = Some(
            "var=this%20is%20a%20big%0Amultiline%20value&bar=with+plus+whitespace&fa%C3%A7ade%22%3A%20=something&qux=&d=1&d=2"
                .into(),
        );
        let value = |r: &Response, id: &str| {
            let Ok(Some(ListEntry::InnerList(list))) =
                parse_dictionary("x", &format!("s=({id})")).map(|mut d| d.swap_remove("s"))
            else {
                unreachable!()
            };
            r.component_value(&list.items[0])
        };
        // RFC 9421 section 2.2.8's examples.
        assert_eq!(
            value(&r, r#""@query-param";name="var""#).unwrap(),
            "this%20is%20a%20big%0Amultiline%20value"
        );
        assert_eq!(
            value(&r, r#""@query-param";name="bar""#).unwrap(),
            "with%20plus%20whitespace"
        );
        assert_eq!(
            value(&r, r#""@query-param";name="fa%C3%A7ade%22%3A%20""#).unwrap(),
            "something"
        );
        assert_eq!(value(&r, r#""@query-param";name="qux""#).unwrap(), "");
        assert!(
            format!("{:#}", value(&r, r#""@query-param";name="d""#).unwrap_err())
                .contains("more than once")
        );
        assert!(
            format!(
                "{:#}",
                value(&r, r#""@query-param";name="nope""#).unwrap_err()
            )
            .contains("not in the request")
        );
        assert!(value(&r, r#""@query-param""#).is_err());
        assert!(value(&r, r#""@query";name="var""#).is_err());

        r.request.query = Some("param=value".into());
        assert_eq!(value(&r, r#""@query""#).unwrap(), "?param=value");
        assert_eq!(
            value(&r, r#""@request-target""#).unwrap(),
            "/parameters?param=value"
        );
        assert_eq!(
            value(&r, r#""@target-uri""#).unwrap(),
            "https://www.example.com/parameters?param=value"
        );
        r.request.query = None;
        assert_eq!(value(&r, r#""@query""#).unwrap(), "?");
        assert_eq!(value(&r, r#""@request-target""#).unwrap(), "/parameters");
    }

    #[test]
    fn a_tampered_response_fails_with_the_signature_base() {
        let mut tampered = b24();
        tampered.status = 201;
        let e = tampered
            .verify_signature(&rfc_keys())
            .unwrap_err()
            .to_string();
        assert!(
            e.starts_with("signature sig-b24 (ecdsa-p256-sha256, keyid test-key-ecc-p256) is invalid over:\n\"@status\": 201\n"),
            "{e}"
        );
        assert!(
            e.ends_with(r#""@signature-params": ("@status" "content-type" "content-digest" "content-length");created=1618884473;keyid="test-key-ecc-p256""#),
            "{e}"
        );
    }

    /// The B.2.4 response with its `Signature-Input` replaced by `input`.
    fn with_input(input: &str) -> Response {
        let mut r = b24();
        r.headers.insert("signature-input".into(), input.into());
        r
    }

    /// The error of verifying `r` with the RFC keys.
    fn failure(r: &Response) -> String {
        format!("{:#}", r.verify_signature(&rfc_keys()).unwrap_err())
    }

    #[test]
    fn keys_algorithms_times_and_components_are_checked() {
        let e = failure(&with_input(r#"sig-b24=("@status");keyid="nobody""#));
        assert_eq!(e, "signature sig-b24: unknown keyid 'nobody'");
        let e = failure(&with_input(
            r#"sig-b24=("@status");keyid="test-key-ecc-p256";alg="ed25519""#,
        ));
        assert!(e.contains("alg 'ed25519' does not match"), "{e}");
        let e = failure(&with_input(
            r#"sig-b24=("@status");keyid="test-key-ecc-p256";expires=1618884473"#,
        ));
        assert!(
            e.starts_with("signature sig-b24 expired at 1618884473"),
            "{e}"
        );
        let e = failure(&with_input(
            r#"sig-b24=("@status");keyid="test-key-ecc-p256";created=99999999999"#,
        ));
        assert!(e.contains("created in the future"), "{e}");
        let e = failure(&with_input(
            r#"sig-b24=("x-missing");keyid="test-key-ecc-p256""#,
        ));
        assert!(
            e.contains("covered field x-missing is missing from the response"),
            "{e}"
        );
        let e = failure(&with_input(
            r#"sig-b24=("content-type";sf);keyid="test-key-ecc-p256""#,
        ));
        assert!(e.contains("only the req parameter"), "{e}");
        let e = failure(&with_input(
            r#"sig-b24=("@status" "@status");keyid="test-key-ecc-p256""#,
        ));
        assert!(e.contains("covered twice"), "{e}");
        let e = failure(&with_input(
            r#"other=("@status");keyid="test-key-ecc-p256""#,
        ));
        assert!(e.contains("has no Signature"), "{e}");
        let e = failure(&response(200, &[]));
        assert!(e.starts_with("no signature to verify"), "{e}");
    }

    #[test]
    fn request_fields_are_read_with_req() {
        let r = with_input(r#"sig-b24=("host";req "@method";req);keyid="test-key-ecc-p256""#);
        let base = r
            .signature_base(
                &match parse_dictionary("x", r.header("signature-input").unwrap())
                    .unwrap()
                    .swap_remove("sig-b24")
                {
                    Some(ListEntry::InnerList(l)) => l,
                    other => panic!("{other:?}"),
                },
            )
            .unwrap();
        assert!(
            base.starts_with("\"host\";req: example.com\n\"@method\";req: POST\n"),
            "{base}"
        );
    }

    /// A response covering `@status`, `content-type` and `@authority`, signed
    /// by `sign` over its signature base as `alg`.
    fn signed_with(alg: KeyAlgorithm, sign: impl Fn(&[u8]) -> Vec<u8>) -> Response {
        let input = format!(
            r#"sig1=("@status" "content-type" "@authority");created=1700000000;keyid="k";alg="{}""#,
            alg.name()
        );
        let mut r = response(
            200,
            &[
                ("content-type", "application/json"),
                ("signature-input", &input),
            ],
        );
        let Some(ListEntry::InnerList(list)) =
            parse_dictionary("x", &input).unwrap().swap_remove("sig1")
        else {
            unreachable!()
        };
        let signature = sign(r.signature_base(&list).unwrap().as_bytes());
        r.headers.insert(
            "signature".into(),
            format!("sig1=:{}:", data_encoding::BASE64.encode(&signature)),
        );
        r
    }

    /// A field sent in two lines is covered as one value, the lines joined
    /// with `, ` (RFC 9421 section 2.1), not as its last line.
    #[test]
    fn a_repeated_covered_field_is_combined() {
        let mut sent = reqwest::header::HeaderMap::new();
        sent.append("x-a", "1".parse().unwrap());
        sent.append("x-a", "2".parse().unwrap());
        let mut r = response(200, &[]);
        r.headers = crate::http::header_map(&sent);
        let input = r#"sig1=("x-a");created=1700000000;keyid="k""#;
        let Some(ListEntry::InnerList(list)) =
            parse_dictionary("x", input).unwrap().swap_remove("sig1")
        else {
            unreachable!()
        };
        let base = r.signature_base(&list).unwrap();
        assert!(base.starts_with("\"x-a\": 1, 2\n"), "{base}");
    }

    /// `public` as the only key, `k`.
    fn only_key(alg: KeyAlgorithm, public: &[u8]) -> SigningKeys {
        SigningKeys::from([(
            "k".to_string(),
            SigningKey {
                alg,
                key: data_encoding::BASE64.encode(public),
            },
        )])
    }

    #[test]
    fn ml_dsa_signatures_verify() {
        for (alg, signing) in [
            (KeyAlgorithm::MlDsa44, &signature::ML_DSA_44_SIGNING),
            (KeyAlgorithm::MlDsa65, &signature::ML_DSA_65_SIGNING),
            (KeyAlgorithm::MlDsa87, &signature::ML_DSA_87_SIGNING),
        ] {
            let pair = PqdsaKeyPair::generate(signing).unwrap();
            let keys = only_key(alg, pair.public_key().as_ref());
            let r = signed_with(alg, |base| {
                let mut sig = vec![0; signing.signature_len()];
                let n = pair.sign(base, &mut sig).unwrap();
                sig.truncate(n);
                sig
            });
            r.verify_signature(&keys).unwrap();

            let mut tampered = r;
            tampered.status = 500;
            assert!(tampered.verify_signature(&keys).is_err(), "{alg:?}");
        }
    }

    #[test]
    fn ecdsa_p384_and_rsa_v1_5_signatures_verify() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P384_SHA384_FIXED_SIGNING, &rng)
            .unwrap();
        let p384 =
            EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P384_SHA384_FIXED_SIGNING, pkcs8.as_ref())
                .unwrap();
        signed_with(KeyAlgorithm::EcdsaP384Sha384, |base| {
            p384.sign(&rng, base).unwrap().as_ref().to_vec()
        })
        .verify_signature(&only_key(
            KeyAlgorithm::EcdsaP384Sha384,
            p384.public_key().as_ref(),
        ))
        .unwrap();

        let rsa = RsaKeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        signed_with(KeyAlgorithm::RsaV15Sha256, |base| {
            let mut sig = vec![0; rsa.public_modulus_len()];
            rsa.sign(&signature::RSA_PKCS1_SHA256, &rng, base, &mut sig)
                .unwrap();
            sig
        })
        .verify_signature(&only_key(
            KeyAlgorithm::RsaV15Sha256,
            rsa.public_key().as_ref(),
        ))
        .unwrap();
    }

    #[test]
    fn algorithm_names_and_bad_keys() {
        assert_eq!(
            "ML-DSA-65".parse::<KeyAlgorithm>().unwrap(),
            KeyAlgorithm::MlDsa65
        );
        assert!("rsa-v1_5-sha1".parse::<KeyAlgorithm>().is_err());
        let keys = SigningKeys::from([(
            "test-key-ecc-p256".to_string(),
            SigningKey {
                alg: KeyAlgorithm::EcdsaP256Sha256,
                key: "not base64 at all!".into(),
            },
        )]);
        let e = b24().verify_signature(&keys).unwrap_err().to_string();
        assert_eq!(e, "the ecdsa-p256-sha256 key is neither PEM nor base64");
    }
}
