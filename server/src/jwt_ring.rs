//! The cryptography behind `jsonwebtoken` for ID token signatures, on `ring`.
//!
//! jsonwebtoken 10 does no cryptography itself: it asks a process-wide `CryptoProvider`. Its
//! two built-in providers would add a second crypto stack (aws-lc-rs, a C library built at
//! compile time) or ship the RustCrypto `rsa` crate. Barycenter already ships `ring` through
//! rustls, and only ever verifies RS256 and ES256 signatures, so this provider does just that
//! with `ring`: the same primitives jsonwebtoken 9 used.
//!
//! What it does not do, on purpose: sign anything (the server mints no JWTs), or any other
//! algorithm (every other one is refused with `InvalidAlgorithm`, never a panic). The JWK
//! helpers are left unimplemented: they serve thumbprints and keys built from private keys,
//! which the server never uses (`DecodingKey::from_jwk` does not call them).

use jsonwebtoken::crypto::{CryptoProvider, JwkUtils, JwtSigner, JwtVerifier};
use jsonwebtoken::errors::{new_error, ErrorKind, Result};
use jsonwebtoken::signature::{Error as SignatureError, Verifier};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, DecodingKeyKind, EncodingKey};
use ring::signature::{
    RsaPublicKeyComponents, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED, RSA_PKCS1_2048_8192_SHA256,
};

static PROVIDER: CryptoProvider = CryptoProvider {
    signer_factory: no_signer,
    verifier_factory: verifier,
    jwk_utils: JwkUtils::new_unimplemented(),
};

/// Make this the process's jsonwebtoken provider. Idempotent; call it before any
/// `jsonwebtoken::decode`. Returns false only when another provider was installed first,
/// which nothing in Barycenter does.
pub fn install() -> bool {
    match PROVIDER.install_default() {
        Ok(()) => true,
        Err(installed) => std::ptr::eq(installed, &PROVIDER),
    }
}

fn no_signer(_: &Algorithm, _: &EncodingKey) -> Result<Box<dyn JwtSigner>> {
    Err(new_error(ErrorKind::InvalidAlgorithm))
}

fn verifier(alg: &Algorithm, key: &DecodingKey) -> Result<Box<dyn JwtVerifier>> {
    let family = match alg {
        Algorithm::RS256 => AlgorithmFamily::Rsa,
        Algorithm::ES256 => AlgorithmFamily::Ec,
        _ => return Err(new_error(ErrorKind::InvalidAlgorithm)),
    };
    if key.family() != family {
        return Err(new_error(ErrorKind::InvalidAlgorithm));
    }
    let key = match key.kind() {
        DecodingKeyKind::SecretOrDer(bytes) => Key::Der(bytes.clone()),
        DecodingKeyKind::RsaModulusExponent { n, e } if *alg == Algorithm::RS256 => Key::Rsa {
            n: n.clone(),
            e: e.clone(),
        },
        DecodingKeyKind::RsaModulusExponent { .. } => {
            return Err(new_error(ErrorKind::InvalidKeyFormat))
        }
    };
    Ok(Box::new(RingVerifier { alg: *alg, key }))
}

enum Key {
    /// RS256: a PKCS#1 `RSAPublicKey`; ES256: an uncompressed P-256 point (what
    /// `DecodingKey::from_jwk` builds from `x` and `y`).
    Der(Vec<u8>),
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
}

struct RingVerifier {
    alg: Algorithm,
    key: Key,
}

impl Verifier<Vec<u8>> for RingVerifier {
    fn verify(&self, msg: &[u8], signature: &Vec<u8>) -> std::result::Result<(), SignatureError> {
        let ok = match (&self.key, self.alg) {
            (Key::Rsa { n, e }, _) => RsaPublicKeyComponents { n, e }
                .verify(&RSA_PKCS1_2048_8192_SHA256, msg, signature)
                .is_ok(),
            (Key::Der(der), Algorithm::RS256) => {
                UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, der)
                    .verify(msg, signature)
                    .is_ok()
            }
            (Key::Der(point), Algorithm::ES256) => {
                UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
                    .verify(msg, signature)
                    .is_ok()
            }
            _ => false,
        };
        if ok {
            Ok(())
        } else {
            Err(SignatureError::new())
        }
    }
}

impl JwtVerifier for RingVerifier {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::jwk::Jwk;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

    fn b64(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    fn p256() -> (EcdsaKeyPair, DecodingKey) {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let p = kp.public_key().as_ref().to_vec();
        let jwk: Jwk = serde_json::from_value(serde_json::json!({
            "kty": "EC", "crv": "P-256", "x": b64(&p[1..33]), "y": b64(&p[33..65]),
        }))
        .unwrap();
        (kp, DecodingKey::from_jwk(&jwk).unwrap())
    }

    #[test]
    fn es256_signatures_verify_and_other_algorithms_are_refused() {
        let (kp, key) = p256();
        let rng = ring::rand::SystemRandom::new();
        let sig = kp.sign(&rng, b"message").unwrap().as_ref().to_vec();
        let v = verifier(&Algorithm::ES256, &key).unwrap();
        assert!(v.verify(b"message", &sig).is_ok());
        assert!(v.verify(b"another message", &sig).is_err());
        // The family must match the key, and nothing outside RS256 / ES256 is offered.
        for alg in [
            Algorithm::RS256,
            Algorithm::HS256,
            Algorithm::ES384,
            Algorithm::EdDSA,
        ] {
            assert!(verifier(&alg, &key).is_err(), "{alg:?}");
        }
        let hmac = DecodingKey::from_secret(b"not-a-real-secret");
        assert!(verifier(&Algorithm::HS256, &hmac).is_err());
        assert!(no_signer(&Algorithm::ES256, &EncodingKey::from_secret(b"x")).is_err());
    }
}
