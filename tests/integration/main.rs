//! Consolidated integration test suite.
//!
//! Runs all active end-to-end integration tests in a single compiled binary so
//! Cargo links `bedside-client` and the shared harness once and runs tests from
//! all modules in parallel.

#[path = "../common/mod.rs"]
mod common;

#[cfg(all(feature = "net", feature = "tui"))]
mod auth_api;
mod client_api;
#[cfg(unix)]
mod daemon_start;
#[cfg(feature = "net")]
mod disclosure_api;
mod fuzz_features;
#[cfg(unix)]
mod pipelined_requests;
#[cfg(all(unix, feature = "storage"))]
mod reports_cli;
#[cfg(all(unix, feature = "tui", feature = "net"))]
mod tui_startup;
