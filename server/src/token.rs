//! Access tokens: one per runner (computer), shown once, stored only as a SHA-256 hash.
//!
//! Format: `cosmea_<prefix>_<secret>`
//! - `prefix`: 8 characters of lower-case base32 (40 random bits). Not secret: it is stored in
//!   plain text and shown in runner lists so a person can tell tokens apart, and the operator
//!   revokes a token by it (`barycenter token revoke <prefix>`).
//! - `secret`: 52 characters of lower-case base32 encoding 32 bytes (256 bits) from the
//!   operating system's random source.
//!
//! **Why SHA-256 and not a slow password hash:** a slow hash (argon2, bcrypt) protects
//! low-entropy secrets that people choose. These tokens carry 256 random bits, so no
//! dictionary or brute-force attack on a leaked hash is feasible, and a fast hash lets the
//! server find the token with one indexed lookup (`token_hash = $1`) instead of comparing
//! hashes one by one. Comparison is by that lookup: the secret is never compared in Rust.
//!
//! [`NewToken`] holds the full text; its `Debug` and `Display` show only the prefix, so a log
//! line or a debug print cannot leak it. The text is reachable only through
//! [`NewToken::expose`], which is called where the token is handed to its owner (the HTTP
//! response that creates it, or the `account create` output).

use std::fmt;

use sha2::{Digest, Sha256};

/// The fixed tag at the start of every token (secret scanners can match on it).
pub const TAG: &str = "cosmea";
/// Characters in the prefix (40 bits).
pub const PREFIX_LEN: usize = 8;
/// Random bytes in the secret (256 bits).
pub const SECRET_BYTES: usize = 32;
/// Characters in the secret's base32 text.
pub const SECRET_LEN: usize = (SECRET_BYTES * 8).div_ceil(5);
/// Length of a whole token.
pub const TOKEN_LEN: usize = TAG.len() + 1 + PREFIX_LEN + 1 + SECRET_LEN;

const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// RFC 4648 base32 in lower case without padding.
fn base32(bytes: &[u8]) -> String {
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for b in bytes {
        acc = (acc << 8) | u32::from(*b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((acc >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// `n` random bytes from the operating system as lower-case base32 (session ids, OAuth
/// `state`, nonces and PKCE verifiers: the alphabet is URL- and cookie-safe).
pub fn random_text(n: usize) -> Result<String, String> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b)
        .map_err(|e| format!("the operating system's random source failed: {e}"))?;
    Ok(base32(&b))
}

/// Lower-case base32 of `bytes` (no padding).
pub fn base32_text(bytes: &[u8]) -> String {
    base32(bytes)
}

/// Equal without an early exit on the first differing byte (secrets a client sends).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

fn is_base32(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|c| ALPHABET.contains(&c))
}

/// The SHA-256 of a token's full text, as stored in `access_tokens.token_hash`.
pub fn hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// Whether `text` has the token format (checked before any database lookup).
pub fn well_formed(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(TAG).and_then(|r| r.strip_prefix('_')) else {
        return false;
    };
    match rest.split_once('_') {
        Some((prefix, secret)) => is_base32(prefix, PREFIX_LEN) && is_base32(secret, SECRET_LEN),
        None => false,
    }
}

/// The prefix of a token's text, or of `cosmea_<prefix>`, or a bare prefix; None when it is
/// none of these (for `barycenter token revoke`).
pub fn prefix_of(text: &str) -> Option<String> {
    let t = text.trim();
    let candidate = match t.strip_prefix(TAG).and_then(|r| r.strip_prefix('_')) {
        Some(rest) => rest.split('_').next().unwrap_or(""),
        None => t,
    };
    let lower = candidate.to_ascii_lowercase();
    is_base32(&lower, PREFIX_LEN).then_some(lower)
}

/// A freshly made token: the only place its text exists, until it is handed to its owner.
pub struct NewToken {
    text: String,
    prefix: String,
    hash: [u8; 32],
}

impl NewToken {
    /// A new token from the operating system's random source.
    pub fn generate() -> Result<NewToken, String> {
        let mut p = [0u8; PREFIX_LEN * 5 / 8];
        let mut s = [0u8; SECRET_BYTES];
        getrandom::fill(&mut p)
            .and_then(|_| getrandom::fill(&mut s))
            .map_err(|e| format!("the operating system's random source failed: {e}"))?;
        let prefix = base32(&p);
        let text = format!("{TAG}_{prefix}_{}", base32(&s));
        let hash = hash(&text);
        Ok(NewToken { text, prefix, hash })
    }

    /// The full token text. Call it only to hand the token to its owner, once.
    pub fn expose(&self) -> &str {
        &self.text
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn hash(&self) -> &[u8; 32] {
        &self.hash
    }
}

impl fmt::Debug for NewToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NewToken({TAG}_{}_<redacted>)", self.prefix)
    }
}

impl fmt::Display for NewToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{TAG}_{}_<redacted>", self.prefix)
    }
}

/// The token in an `Authorization: Bearer <token>` header value, if that is what it holds.
pub fn bearer(header: &str) -> Option<&str> {
    let (scheme, rest) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let t = rest.trim();
    (!t.is_empty()).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[test]
    fn base32_matches_rfc_4648_in_lower_case() {
        // RFC 4648 section 10 test vectors, without padding.
        assert_eq!(base32(b""), "");
        assert_eq!(base32(b"f"), "my");
        assert_eq!(base32(b"fo"), "mzxq");
        assert_eq!(base32(b"foo"), "mzxw6");
        assert_eq!(base32(b"foob"), "mzxw6yq");
        assert_eq!(base32(b"fooba"), "mzxw6ytb");
        assert_eq!(base32(b"foobar"), "mzxw6ytboi");
    }

    #[test]
    fn a_token_has_the_format_and_at_least_256_random_bits() {
        let t = NewToken::generate().unwrap();
        let text = t.expose();
        assert_eq!(text.len(), TOKEN_LEN);
        assert!(text.starts_with("cosmea_"), "{text}");
        assert!(well_formed(text), "{text}");
        assert_eq!(&text[7..15], t.prefix());
        assert_eq!(text.as_bytes()[15], b'_');
        const { assert!(SECRET_BYTES * 8 >= 256) };
        assert_eq!(SECRET_LEN, 52);
        assert_eq!(prefix_of(text).as_deref(), Some(t.prefix()));
        // Two tokens differ (in prefix and secret).
        let u = NewToken::generate().unwrap();
        assert_ne!(t.expose(), u.expose());
        assert_ne!(t.prefix(), u.prefix());
        assert_ne!(t.expose()[16..], u.expose()[16..]);
    }

    #[test]
    fn only_the_hash_of_the_full_text_is_kept() {
        let t = NewToken::generate().unwrap();
        assert_eq!(t.hash(), &hash(t.expose()));
        assert_ne!(t.hash(), &hash(&t.expose().to_uppercase()));
        // SHA-256 of "abc" (FIPS 180-2 test vector), so the hash is the standard one.
        let h = hash("abc");
        assert_eq!(h[0], 0xba);
        assert_eq!(h[31], 0xad);
    }

    #[test]
    fn malformed_texts_are_not_tokens() {
        let fake_secret = "a".repeat(SECRET_LEN);
        assert!(well_formed(&format!("cosmea_aaaaaaaa_{fake_secret}")));
        for bad in [
            String::new(),
            "cosmea_".into(),
            format!("cosmea_aaaaaaa_{fake_secret}"),
            format!("cosmea_aaaaaaaaa_{fake_secret}"),
            format!("cosmea_AAAAAAAA_{fake_secret}"),
            format!("cosmea_aaaaaaaa_{}", "a".repeat(SECRET_LEN - 1)),
            format!("cosmea_aaaaaaaa_{fake_secret}a"),
            format!("cosmea_aaaaaaaa_{}1", "a".repeat(SECRET_LEN - 1)),
            format!("other_aaaaaaaa_{fake_secret}"),
            format!("cosmea-aaaaaaaa-{fake_secret}"),
        ] {
            assert!(!well_formed(&bad), "{bad}");
        }
    }

    #[test]
    fn prefixes_are_read_from_a_token_or_given_bare() {
        let fake_secret = "a".repeat(SECRET_LEN);
        assert_eq!(
            prefix_of(&format!("cosmea_abcdefgh_{fake_secret}")).as_deref(),
            Some("abcdefgh")
        );
        assert_eq!(prefix_of("cosmea_abcdefgh").as_deref(), Some("abcdefgh"));
        assert_eq!(prefix_of(" ABCDEFGH ").as_deref(), Some("abcdefgh"));
        assert_eq!(prefix_of("abcdefg"), None);
        assert_eq!(prefix_of("abcdefg1"), None);
    }

    #[test]
    fn bearer_headers_are_parsed_strictly() {
        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer   abc  "), Some("abc"));
        assert_eq!(bearer("Basic abc"), None);
        assert_eq!(bearer("Bearer"), None);
        assert_eq!(bearer("Bearer "), None);
        assert_eq!(bearer("abc"), None);
    }

    /// A tracing writer into a shared buffer.
    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn debug_display_and_logs_never_show_the_token_text() {
        let t = NewToken::generate().unwrap();
        let secret_part = t.expose()[16..].to_string();
        #[derive(Debug)]
        #[allow(dead_code)]
        struct Holder<'a> {
            token: &'a NewToken,
        }
        let printed = [
            format!("{t:?}"),
            format!("{t}"),
            format!("{t:#?}"),
            format!("{:?}", Holder { token: &t }),
        ];
        for p in &printed {
            assert!(!p.contains(t.expose()), "{p}");
            assert!(!p.contains(&secret_part), "{p}");
            assert!(p.contains(t.prefix()) && p.contains("<redacted>"), "{p}");
        }
        // Through the log, in both formats the server uses.
        for json in [false, true] {
            let buf = Buf::default();
            let writer = buf.clone();
            let builder = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false);
            let log = |t: &NewToken| {
                tracing::info!(token = ?t, shown = %t, "made a token");
                tracing::warn!("token {t} / {t:?}");
            };
            if json {
                tracing::subscriber::with_default(builder.json().finish(), || log(&t));
            } else {
                tracing::subscriber::with_default(builder.finish(), || log(&t));
            }
            let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            assert!(out.contains("made a token"), "nothing was logged: {out}");
            assert!(out.contains(t.prefix()), "{out}");
            assert!(!out.contains(&secret_part), "{out}");
        }
    }
}
