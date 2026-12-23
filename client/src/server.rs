//! The board server's address as the user gives it (`--server`), reduced to its origin. It must
//! be https, except to this computer (`localhost`, 127.0.0.0/8, `::1`), so a token never travels
//! in clear text over a network.

/// `https://board.example.com` (scheme, host, port when not the default; no path, no slash).
pub fn origin(raw: &str) -> Result<String, String> {
    let u = url::Url::parse(raw.trim()).map_err(|e| format!("not a URL ({e}): {raw}"))?;
    let host = u.host_str().unwrap_or("").to_string();
    if host.is_empty() {
        return Err(format!("no host in {raw}"));
    }
    match u.scheme() {
        "https" => {}
        "http" if is_loopback(&host) => {}
        "http" => {
            return Err(format!(
                "the server must use https (plain http only to this computer): {raw}"
            ))
        }
        other => return Err(format!("the server must be an https URL, not {other}:")),
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("the server URL must not hold a user name or password".into());
    }
    if !(u.path() == "/" || u.path().is_empty()) || u.query().is_some() || u.fragment().is_some() {
        return Err(format!(
            "give the server's address only, like https://board.example.com (no path): {raw}"
        ));
    }
    Ok(u.origin().ascii_serialization())
}

/// Whether an origin from [`origin`] points at this computer.
pub fn is_loopback_origin(origin: &str) -> bool {
    url::Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback))
        .unwrap_or(false)
}

fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_or_loopback_http_origins_only() {
        assert_eq!(
            origin("https://board.example.com").unwrap(),
            "https://board.example.com"
        );
        assert_eq!(
            origin(" https://Board.Example.com:443/ ").unwrap(),
            "https://board.example.com"
        );
        assert_eq!(
            origin("https://board.example.com:8443").unwrap(),
            "https://board.example.com:8443"
        );
        assert_eq!(
            origin("http://127.0.0.1:8787").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            origin("http://localhost:8787/").unwrap(),
            "http://localhost:8787"
        );
        assert_eq!(origin("http://[::1]:8787").unwrap(), "http://[::1]:8787");
        for bad in [
            "http://board.example.com",
            "http://10.0.0.1:8787",
            "ftp://board.example.com",
            "https://user:pw@board.example.com",
            "https://board.example.com/path",
            "https://board.example.com/?x=1",
            "board.example.com",
            "",
        ] {
            assert!(origin(bad).is_err(), "{bad}");
        }
    }
}
