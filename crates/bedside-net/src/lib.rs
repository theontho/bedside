//! bedside-net: what secures the TCP API. Client tokens (the daemon's tokens
//! file, `bedside token`), the HMAC-SHA256 challenge-response and the rate
//! limit on failures (`auth`; docs/PROTOCOL.md "Authentication"). The
//! client half of the handshake is in bedside-client.
//!
//! Without the `net` feature there is no TCP API: the tokens file is still
//! parsed, but no MAC is computed and none verifies.
#![cfg_attr(not(feature = "net"), allow(dead_code, unused_imports))]
pub mod auth;

// the lower crates, under the paths these modules have always used
#[cfg(windows)]
use bedside_core::win;
use bedside_core::{codec, elog, sys};
use bedside_proto as proto;
