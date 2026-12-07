//! macOS sampler (stub; see collect/mod.rs for the API).
use super::Shared;
use crate::series::{Registry, Sample};
use std::io;

pub struct Mac {
    pub shared: Shared,
}

impl Mac {
    pub fn new(_reg: &mut Registry) -> io::Result<Mac> {
        Ok(Mac { shared: Shared::default() })
    }
    pub fn sample(&mut self, _reg: &mut Registry, _s: &mut Sample) {}
    pub fn info(&self, out: &mut String) {
        out.push_str("os=macos\n");
    }
    pub fn set_profile(&mut self, _on: bool) {}
    pub fn profile(&self) -> Vec<(&'static str, u64)> {
        Vec::new()
    }
}
