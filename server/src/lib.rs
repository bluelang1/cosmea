//! Barycenter, the Cosmea board server (stage M1c: accounts, runners, tokens, browser sign-in
//! and sessions, device login for the CLI and the account pages). See
//! `server/README.md` and the stage M1b and M1c design notes (not in this repository).

pub mod accounts;
pub mod api;
pub mod approvals;
pub mod artifacts;
pub mod auth;
pub mod blocks;
pub mod board;
pub mod board_meta;
pub mod board_text;
pub mod budget;
pub mod changes;
pub mod checks;
pub mod client_version;
pub mod clock;
pub mod company;
pub mod config;
pub mod dashboard;
pub mod db;
pub mod device;
pub mod gravity;
pub mod http;
pub mod idempotency;
pub mod jwt_ring;
pub mod landing;
pub mod landing_page;
pub mod mcp;
pub mod membership;
pub mod migrate;
pub mod outbound;
pub mod pages;
pub mod providers;
pub mod questions;
pub mod ratelimit;
pub mod runners;
pub mod session;
pub mod strings;
pub mod supervision;
pub mod sweeper;
pub mod token;
pub mod ui;
pub mod web;
mod worker_view;
