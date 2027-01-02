//! Core modules for the iptv-rs HLS relay.
//!
//! The binary in `main.rs` is intentionally thin so the relay can be exercised
//! through the same public entry points in integration tests and future M3/M4
//! components.

pub mod app;
pub mod catalog;
pub mod compat;
pub mod config;
pub mod domain;
pub mod epg;
pub mod generation;
pub mod hls;
pub mod http;
pub mod identity;
pub mod logo;
pub mod observability;
pub mod scheduler;
pub mod secrets;
pub mod update;
