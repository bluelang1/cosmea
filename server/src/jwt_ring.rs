//! The cryptography behind `jsonwebtoken` for ID token signatures, on `ring`.
//!
//! jsonwebtoken 10 does no cryptography itself: it asks a process-wide `CryptoProvider`. Its
//! two built-in providers would add a second crypto stack (aws-lc-rs, a C library built at
//! compile time) or ship the RustCrypto `rsa` crate. Barycenter already ships `ring` through
//! rustls, and only ever verifies RS256 and ES256 signatures, so this provider does just that
//! with `ring`: the same primitives jsonwebtoken 9 used.
//!
//! What it does not do, on purpose: sign anything (the server mints no JWTs), or any other
//! algorithm (every other one is refused with `InvalidAlgorithm`, never a panic). Keys are
//! taken only in the shapes `DecodingKey::from_jwk` builds: RSA from its `n` and `e`, P-256
//! from its `x` and `y`; an RSA key given as DER is refused. The JWK helpers are left
//! unimplemented: they serve thumbprints and keys built from private keys, which the server
//! never uses (`DecodingKey::from_jwk` does not call them).

use std::sync::atomic::{AtomicBool, Ordering};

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

static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Make this the process's jsonwebtoken provider. Idempotent; called once when sign-in is set
/// up (`web::SignIn::from_config`), before any `jsonwebtoken::decode`. Returns false only when
/// another provider was installed first, which nothing in Barycenter does.
pub fn install() -> bool {
    let ok = match PROVIDER.install_default() {
        Ok(()) => true,
        Err(installed) => std::ptr::eq(installed, &PROVIDER),
    };
    if ok {
        INSTALLED.store(true, Ordering::Release);
    }
    ok
}

/// Whether `install` has made this the provider. ID token checks refuse every token until it
/// has (jsonwebtoken would otherwise panic, or use another provider).
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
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
    let key = match (alg, key.kind()) {
        (Algorithm::ES256, DecodingKeyKind::SecretOrDer(point)) => Key::P256(point.clone()),
        (Algorithm::RS256, DecodingKeyKind::RsaModulusExponent { n, e }) => Key::Rsa {
            n: n.clone(),
            e: e.clone(),
        },
        _ => return Err(new_error(ErrorKind::InvalidKeyFormat)),
    };
    Ok(Box::new(RingVerifier { alg: *alg, key }))
}

enum Key {
    /// ES256: an uncompressed P-256 point (what `DecodingKey::from_jwk` builds from `x` and `y`).
    P256(Vec<u8>),
    /// RS256: the big-endian modulus and exponent.
    Rsa { n: Vec<u8>, e: Vec<u8> },
}

struct RingVerifier {
    alg: Algorithm,
    key: Key,
}

impl Verifier<Vec<u8>> for RingVerifier {
    fn verify(&self, msg: &[u8], signature: &Vec<u8>) -> std::result::Result<(), SignatureError> {
        let ok = match &self.key {
            Key::Rsa { n, e } => RsaPublicKeyComponents { n, e }
                .verify(&RSA_PKCS1_2048_8192_SHA256, msg, signature)
                .is_ok(),
            Key::P256(point) => UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
                .verify(msg, signature)
                .is_ok(),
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
    use ring::signature::{EcdsaKeyPair, KeyPair, RsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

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

    /// Randomness for the `rsa` crate's key generation, from ring's system source.
    struct SysRng;
    impl rsa::rand_core::TryRng for SysRng {
        type Error = std::convert::Infallible;
        fn try_next_u32(&mut self) -> std::result::Result<u32, Self::Error> {
            let mut b = [0; 4];
            self.try_fill_bytes(&mut b)?;
            Ok(u32::from_le_bytes(b))
        }
        fn try_next_u64(&mut self) -> std::result::Result<u64, Self::Error> {
            let mut b = [0; 8];
            self.try_fill_bytes(&mut b)?;
            Ok(u64::from_le_bytes(b))
        }
        fn try_fill_bytes(&mut self, dst: &mut [u8]) -> std::result::Result<(), Self::Error> {
            use ring::rand::SecureRandom;
            ring::rand::SystemRandom::new().fill(dst).unwrap();
            Ok(())
        }
    }
    impl rsa::rand_core::TryCryptoRng for SysRng {}

    /// A fresh 2048-bit RSA key (ring cannot generate RSA keys; it signs with this one), the
    /// key pair as ring holds it and its PKCS#1 DER, and the JWK-built verifying key.
    fn rsa2048() -> (RsaKeyPair, Vec<u8>, DecodingKey) {
        use rsa::pkcs1::EncodeRsaPrivateKey;
        use rsa::traits::PublicKeyParts;
        let k = rsa::PrivateKey::new(&mut SysRng, 2048).unwrap();
        let der = k.to_pkcs1_der().unwrap().as_bytes().to_vec();
        let jwk: Jwk = serde_json::from_value(serde_json::json!({
            "kty": "RSA", "n": b64(&k.n_bytes()), "e": b64(&k.e_bytes()),
        }))
        .unwrap();
        let kp = RsaKeyPair::from_der(&der).unwrap();
        let public_der = kp.public().as_ref().to_vec();
        (kp, public_der, DecodingKey::from_jwk(&jwk).unwrap())
    }

    fn rsa_sign(kp: &RsaKeyPair, msg: &[u8]) -> Vec<u8> {
        let mut sig = vec![0; kp.public().modulus_len()];
        let rng = ring::rand::SystemRandom::new();
        kp.sign(&ring::signature::RSA_PKCS1_SHA256, &rng, msg, &mut sig)
            .unwrap();
        sig
    }

    #[test]
    fn rs256_signatures_verify_and_others_are_refused() {
        let (kp, public_der, key) = rsa2048();
        let sig = rsa_sign(&kp, b"message");
        let v = verifier(&Algorithm::RS256, &key).unwrap();
        assert!(v.verify(b"message", &sig).is_ok());
        assert!(v.verify(b"another message", &sig).is_err());
        let (other, _, _) = rsa2048();
        assert!(v.verify(b"message", &rsa_sign(&other, b"message")).is_err());
        // An RSA key as DER (never built from a JWK) is not taken, nor an RSA key for ES256.
        let der_key = DecodingKey::from_rsa_der(&public_der);
        assert!(verifier(&Algorithm::RS256, &der_key).is_err());
        assert!(verifier(&Algorithm::ES256, &key).is_err());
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
