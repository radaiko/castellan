//! Castellan Core — source-available, review-only, All Rights Reserved (see LICENSE).
//!
//! This crate is the Rust core for identity, sessions, users and groups.

pub mod api_tokens;
pub mod auth;
pub mod config;
pub mod connector;
pub mod cycle;
pub mod dashboards;
pub mod db;
pub mod error;
pub mod history;
pub mod lists;
pub mod live;
pub mod models;
pub mod routes;
pub mod secrets;
pub mod state;
pub mod sync;
pub mod throttle;
pub mod visibility;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
