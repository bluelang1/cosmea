//! The minimum client version (stage M5b): how a version is read and compared, and which
//! requests the setting `min_client_version` refuses. The version is the client's own word, so
//! this keeps honest old clients away from the board; it is no defence against a modified one.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use axum::http::header::USER_AGENT;
use axum::http::HeaderMap;

const MAX_PARTS: usize = 4;
const MAX_DIGITS: usize = 9;
/// What the `User-Agent` of the `cosmea` program begins with; its version follows.
const CLIENT_PREFIX: &[u8] = b"cosmea/";
/// Answered to every client: how an operator checks the server, and the minimum in force.
const OPEN_PATHS: [&str; 3] = ["/health", "/ready", "/version"];

/// 1 to 4 dot-separated numbers of 1 to 9 digits. Missing parts count as 0 when compared
/// (`0.10` equals `0.10.0`); `Display` keeps the number of parts it was written with.
#[derive(Debug, Clone, Copy)]
pub struct ClientVersion {
    parts: [u32; MAX_PARTS],
    written: usize,
}

impl FromStr for ClientVersion {
    type Err = String;

    fn from_str(raw: &str) -> Result<ClientVersion, String> {
        let bad = || {
            format!("not a version (1 to {MAX_PARTS} numbers separated by dots, such as 0.10.0): {raw:?}")
        };
        let mut v = ClientVersion {
            parts: [0; MAX_PARTS],
            written: 0,
        };
        for part in raw.split('.') {
            let digits =
                (1..=MAX_DIGITS).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit());
            if !digits || v.written == MAX_PARTS {
                return Err(bad());
            }
            v.parts[v.written] = part.parse().map_err(|_| bad())?;
            v.written += 1;
        }
        Ok(v)
    }
}

impl fmt::Display for ClientVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, part) in self.parts[..self.written].iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            write!(f, "{part}")?;
        }
        Ok(())
    }
}

impl Ord for ClientVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.parts.cmp(&other.parts)
    }
}

impl PartialOrd for ClientVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for ClientVersion {
    fn eq(&self, other: &Self) -> bool {
        self.parts == other.parts
    }
}

impl Eq for ClientVersion {}

/// Whether a request is refused under `minimum`: its first `User-Agent` names `cosmea/` with a
/// lower version, or with one that cannot be read. Requests without that name (browsers, other
/// products' MCP clients) pass.
pub fn too_old(minimum: ClientVersion, path: &str, headers: &HeaderMap) -> bool {
    if OPEN_PATHS.contains(&path) {
        return false;
    }
    let Some(rest) = headers
        .get(USER_AGENT)
        .and_then(|v| v.as_bytes().strip_prefix(CLIENT_PREFIX))
    else {
        return false;
    };
    let version = rest.split(|b| *b == b' ').next().unwrap_or_default();
    std::str::from_utf8(version)
        .ok()
        .and_then(|s| s.parse::<ClientVersion>().ok())
        .is_none_or(|v| v < minimum)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn v(s: &str) -> ClientVersion {
        s.parse().unwrap()
    }

    // Comparing and refused texts: `tests/min_version_m5b.rs`.

    /// The number of parts stays as written; leading zeros go.
    #[test]
    fn a_version_prints_as_it_was_written() {
        for (raw, shown) in [
            ("1", "1"),
            ("0.10", "0.10"),
            ("0.1.0.0", "0.1.0.0"),
            ("01.002", "1.2"),
        ] {
            assert_eq!(v(raw).to_string(), shown);
        }
    }

    /// Only the first `User-Agent` counts; bytes that are not text are an unreadable version.
    #[test]
    fn the_first_user_agent_decides() {
        let min = v("0.2.0");
        let ua = |values: &[&[u8]]| {
            let mut h = HeaderMap::new();
            for x in values {
                h.append(USER_AGENT, HeaderValue::from_bytes(x).unwrap());
            }
            too_old(min, "/v1/me", &h)
        };
        assert!(ua(&[b"cosmea/0.1.9", b"cosmea/9.0.0"]));
        assert!(!ua(&[b"cosmea/9.0.0", b"cosmea/0.1.9"]));
        assert!(ua(&[b"cosmea/0.2.0\xff"]));
        assert!(ua(&[b"cosmea/ 9.0.0"]));
        assert!(!ua(&[b"cosmea/0.2.0 (macos)"]));
        assert!(!ua(&[]));
    }

    /// The three open paths are matched whole, not as a prefix.
    #[test]
    fn only_the_exact_open_paths_pass() {
        let mut h = HeaderMap::new();
        h.insert(USER_AGENT, HeaderValue::from_static("cosmea/0.0.1"));
        for p in OPEN_PATHS {
            assert!(!too_old(v("1"), p, &h), "{p}");
        }
        for p in [
            "/version/",
            "/versions",
            "/health/x",
            "/",
            "//ready",
            "/Health",
        ] {
            assert!(too_old(v("1"), p, &h), "{p}");
        }
    }
}
