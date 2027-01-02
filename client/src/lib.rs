//! `cosmea`, the Cosmea client. For now it signs a computer in to a Barycenter board server
//! (device login, RFC 8628) and keeps that computer's access token; the runner, the board CLI
//! and the MCP server grow here later.
//!
//! - [`server`]: the board server's address (https, or http to this computer only).
//! - [`credentials`]: `credentials.toml` (directory 0700, file 0600, written atomically, never
//!   through a symbolic link), one entry per server; [`token_store`]: the operating system's
//!   secure store, where the token itself goes when there is one.
//! - [`api`]: the HTTP calls; [`login`]: the device flow.
//! - [`runner`]: `cosmea runner` (follows the board; with workers on, runs one agent worker
//!   on a matching task);`worker_mcp`: `cosmea worker-mcp`, the worker's MCP
//!   server (Unix only).
//!
//! The token text is never printed or logged: [`Token`]'s `Debug` and `Display` redact it.

pub mod api;
pub mod credentials;
#[cfg(unix)]
pub mod doctor;
pub mod help_i18n;
#[cfg(unix)]
pub mod init;
pub mod login;
pub mod mcp;
pub mod msg_i18n;
pub mod runner;
pub mod server;
#[cfg(unix)]
pub mod skill;
pub mod token_store;
#[cfg(unix)]
pub mod worker_mcp;

use std::fmt;

use serde::{Deserialize, Serialize};

/// An access token. Its text is reachable only through [`Token::expose`], used to build the
/// `Authorization` header and to store it (credentials file or secure store).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Token(String);

impl Token {
    pub fn new(text: impl Into<String>) -> Token {
        Token(text.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// `cosmea_<prefix>` (not secret), when the token has that form.
    pub fn prefix(&self) -> Option<&str> {
        let rest = self.0.strip_prefix("cosmea_")?;
        rest.split('_').next().filter(|p| p.len() == 8)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.prefix() {
            Some(p) => write!(f, "Token(cosmea_{p}_<redacted>)"),
            None => f.write_str("Token(<redacted>)"),
        }
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.prefix() {
            Some(p) => write!(f, "cosmea_{p}_<redacted>"),
            None => f.write_str("<redacted>"),
        }
    }
}

/// The computer name sent at login when none is given: the host name, reduced to what a
/// runner name may hold (letters, digits, `.`, `-`, `_`; 1-64 characters).
pub fn default_computer_name() -> String {
    let raw = std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
        })
        .unwrap_or_default();
    computer_name_from(&raw)
}

/// `raw` as a runner name: other characters become `-`, at most 64, `computer` when empty.
pub fn computer_name_from(raw: &str) -> String {
    let raw = raw.trim();
    // `laptop.local` → `laptop` (the mDNS suffix says nothing).
    let raw = raw.strip_suffix(".local").unwrap_or(raw);
    let name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let name = name.trim_matches('-').to_string();
    if name.is_empty() {
        "computer".into()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_never_print_their_text() {
        let text = format!("cosmea_abcdefgh_{}", "q".repeat(52));
        let t = Token::new(text.clone());
        #[derive(Debug)]
        #[allow(dead_code)]
        struct Holder {
            token: Token,
        }
        for shown in [
            format!("{t:?}"),
            format!("{t}"),
            format!("{t:#?}"),
            format!("{:?}", Holder { token: t.clone() }),
        ] {
            assert!(!shown.contains(&"q".repeat(52)), "{shown}");
            assert!(
                shown.contains("abcdefgh") && shown.contains("<redacted>"),
                "{shown}"
            );
        }
        assert_eq!(t.expose(), text);
        let odd = Token::new("not-a-cosmea-token");
        assert_eq!(format!("{odd:?}"), "Token(<redacted>)");
        assert_eq!(format!("{odd}"), "<redacted>");
    }

    #[test]
    fn computer_names_follow_the_runner_rule() {
        assert_eq!(computer_name_from("build-box.local\n"), "build-box");
        assert_eq!(
            computer_name_from("Jane's MacBook Pro"),
            "Jane-s-MacBook-Pro"
        );
        assert_eq!(computer_name_from(""), "computer");
        assert_eq!(computer_name_from("ü"), "computer");
        assert_eq!(computer_name_from(&"x".repeat(100)).len(), 64);
        let d = default_computer_name();
        assert!(!d.is_empty() && d.len() <= 64, "{d}");
    }
}
