//! `vitals-rs` TUI (stub).
use crate::config::Config;
use std::io;

pub mod term;

/// `--dump WxH [--zoom N] [--jobs]`: render one frame as text.
#[derive(Clone, Debug, Default)]
pub struct Dump {
    pub spec: String,
    pub zoom: u8,
    pub jobs: bool,
}

pub fn main(_cfg: &Config, _host: Option<&str>, _dump: Option<Dump>) -> io::Result<()> {
    Ok(())
}
