//! Signing with a private key, for scripts that act as a client which signs:
//! an `OAuth2` `private_key_jwt` client assertion, a `DPoP` proof, or any other
//! JWS or detached signature a service under test expects.
//!
//! # Cryptography note
//!
//! Signing, unlike the rest of [`crate::signature`], uses private keys the
//! test suite holds for its own client; the keys are test credentials, and
//! the script frontends mask text keys in logs and reports. Everything goes
//! through `aws-lc-rs`. ML-DSA-44/65/87 (FIPS 204) are the post-quantum
//! algorithms; Ed25519, ECDSA and RSA are broken by Shor's algorithm and are
//! offered because authorization servers accept them today. ECDSA signatures
//! come out as fixed-length `r || s`, the form JWS and RFC 9421 use. HMAC is
//! not a private-key signature; `hmac()` covers it.

use anyhow::{Result, anyhow, bail};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    self, EcdsaKeyPair, Ed25519KeyPair, PqdsaKeyPair, RsaEncoding, RsaKeyPair,
};

use super::KeyAlgorithm;

/// The length of an ML-DSA seed (FIPS 204 ξ); a key of any other length is
/// read as PKCS#8.
const ML_DSA_SEED_LEN: usize = 32;

/// Signs `data` with `key` under `alg` and returns the signature bytes.
///
/// `key` is a PKCS#8 private key (DER) for every algorithm; for ML-DSA it
/// may instead be the 32-byte seed. Errors name the algorithm and why the
/// key was refused, never the key.
///
/// # Errors
///
/// Fails for `hmac-sha256`, on a key that does not parse as one for `alg`,
/// and if signing itself fails.
// shortcut: parses the key on every call; cache key pairs if load runs sign per request.
pub fn sign(alg: KeyAlgorithm, key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let refused = |e: aws_lc_rs::error::KeyRejected| {
        anyhow!("the {} private key was refused: {e}", alg.name())
    };
    let failed = |_| anyhow!("signing with {} failed", alg.name());
    let rng = SystemRandom::new();
    match alg {
        KeyAlgorithm::Ed25519 => Ok(Ed25519KeyPair::from_pkcs8_maybe_unchecked(key)
            .map_err(refused)?
            .sign(data)
            .as_ref()
            .to_vec()),
        KeyAlgorithm::EcdsaP256Sha256 | KeyAlgorithm::EcdsaP384Sha384 => {
            let curve = if alg == KeyAlgorithm::EcdsaP256Sha256 {
                &signature::ECDSA_P256_SHA256_FIXED_SIGNING
            } else {
                &signature::ECDSA_P384_SHA384_FIXED_SIGNING
            };
            let pair = EcdsaKeyPair::from_pkcs8(curve, key).map_err(refused)?;
            Ok(pair.sign(&rng, data).map_err(failed)?.as_ref().to_vec())
        }
        KeyAlgorithm::RsaPssSha512 | KeyAlgorithm::RsaV15Sha256 => {
            let encoding: &'static dyn RsaEncoding = if alg == KeyAlgorithm::RsaPssSha512 {
                &signature::RSA_PSS_SHA512
            } else {
                &signature::RSA_PKCS1_SHA256
            };
            let pair = RsaKeyPair::from_pkcs8(key).map_err(refused)?;
            let mut out = vec![0; pair.public_modulus_len()];
            pair.sign(encoding, &rng, data, &mut out).map_err(failed)?;
            Ok(out)
        }
        KeyAlgorithm::MlDsa44 | KeyAlgorithm::MlDsa65 | KeyAlgorithm::MlDsa87 => {
            let algorithm = match alg {
                KeyAlgorithm::MlDsa44 => &signature::ML_DSA_44_SIGNING,
                KeyAlgorithm::MlDsa65 => &signature::ML_DSA_65_SIGNING,
                _ => &signature::ML_DSA_87_SIGNING,
            };
            let pair = if key.len() == ML_DSA_SEED_LEN {
                PqdsaKeyPair::from_seed(algorithm, key)
            } else {
                PqdsaKeyPair::from_pkcs8(algorithm, key)
            }
            .map_err(refused)?;
            let mut out = vec![0; algorithm.signature_len()];
            let len = pair.sign(data, &mut out).map_err(failed)?;
            out.truncate(len);
            Ok(out)
        }
        KeyAlgorithm::HmacSha256 => {
            bail!("hmac-sha256 has no private key: use hmac(\"sha256\", key, data)")
        }
    }
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::encoding::AsDer as _;
    use aws_lc_rs::signature::{KeyPair as _, UnparsedPublicKey};

    use super::*;

    /// Verifies `sig` over `data` with `pair`'s public key under `alg`.
    fn verifies(alg: KeyAlgorithm, public: &[u8], data: &[u8], sig: &[u8]) -> bool {
        UnparsedPublicKey::new(alg.verifier().unwrap(), public)
            .verify(data, sig)
            .is_ok()
    }

    /// An ML-DSA key from a seed and from PKCS#8 signs what the
    /// verifier accepts, for every parameter set.
    #[test]
    fn ml_dsa_from_seed_and_pkcs8() {
        for (alg, signing) in [
            (KeyAlgorithm::MlDsa44, &signature::ML_DSA_44_SIGNING),
            (KeyAlgorithm::MlDsa65, &signature::ML_DSA_65_SIGNING),
            (KeyAlgorithm::MlDsa87, &signature::ML_DSA_87_SIGNING),
        ] {
            let seed = [7u8; ML_DSA_SEED_LEN];
            let pair = PqdsaKeyPair::from_seed(signing, &seed).unwrap();
            let public = pair.public_key().as_ref().to_vec();

            let sig = sign(alg, &seed, b"header.payload").unwrap();
            assert!(verifies(alg, &public, b"header.payload", &sig), "{alg:?}");

            let pkcs8 = pair.private_key().as_der().unwrap();
            let sig = sign(alg, pkcs8.as_ref(), b"other").unwrap();
            assert!(verifies(alg, &public, b"other", &sig), "{alg:?}");
            assert!(!verifies(alg, &public, b"tampered", &sig), "{alg:?}");
        }
    }

    /// Ed25519, both ECDSA curves and both RSA paddings sign from PKCS#8.
    #[test]
    fn classical_algorithms_from_pkcs8() {
        let rng = SystemRandom::new();
        let ed = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let ed_pub = Ed25519KeyPair::from_pkcs8(ed.as_ref()).unwrap();
        let sig = sign(KeyAlgorithm::Ed25519, ed.as_ref(), b"m").unwrap();
        assert!(verifies(
            KeyAlgorithm::Ed25519,
            ed_pub.public_key().as_ref(),
            b"m",
            &sig
        ));

        for (alg, curve) in [
            (
                KeyAlgorithm::EcdsaP256Sha256,
                &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            ),
            (
                KeyAlgorithm::EcdsaP384Sha384,
                &signature::ECDSA_P384_SHA384_FIXED_SIGNING,
            ),
        ] {
            let der = EcdsaKeyPair::generate_pkcs8(curve, &rng).unwrap();
            let pair = EcdsaKeyPair::from_pkcs8(curve, der.as_ref()).unwrap();
            let sig = sign(alg, der.as_ref(), b"m").unwrap();
            assert!(
                verifies(alg, pair.public_key().as_ref(), b"m", &sig),
                "{alg:?}"
            );
        }

        let rsa = RsaKeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        let der = rsa.as_der().unwrap();
        let public = rsa.public_key().as_ref().to_vec();
        for alg in [KeyAlgorithm::RsaPssSha512, KeyAlgorithm::RsaV15Sha256] {
            let sig = sign(alg, der.as_ref(), b"m").unwrap();
            assert!(verifies(alg, &public, b"m", &sig), "{alg:?}");
        }
    }

    /// HMAC and a key of the wrong kind are refused with the reason, and the
    /// error never carries the key.
    #[test]
    fn refusals() {
        let e = sign(KeyAlgorithm::HmacSha256, b"secret", b"m").unwrap_err();
        assert!(e.to_string().contains("use hmac"), "{e}");

        let e = sign(KeyAlgorithm::MlDsa65, b"0123456789abcdef", b"m").unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("ml-dsa-65 private key was refused"), "{text}");
        assert!(!text.contains("0123456789abcdef"), "{text}");
    }
}
