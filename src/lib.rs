//! Local-first decision-model triage hub (`for-youd` + `for-you` CLI).
pub mod abort;
pub mod calibration;
pub mod cli;
pub mod client;
mod clock;
pub mod config;
mod curl;
pub mod daemon;
pub mod decision;
pub mod decision_client;
pub mod env;
pub mod error;
pub mod for_you;
pub mod host;
pub mod http;
pub mod inbox;
pub mod learn;
pub mod log;
#[cfg(test)]
mod plugin_tests;
mod private_file;
mod process;
pub mod random;
pub mod server;
pub mod setup;
pub mod sha256;
pub mod sources_poll;
pub mod sqlite;
mod text;
pub mod token;
pub mod turn;
pub mod wait;
pub mod xdg;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
