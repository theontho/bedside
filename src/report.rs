//! summary / jobs / export (stub).
use crate::config::Config;
use std::io;
pub fn summary(_c: &Config, _h: Option<&str>, _s: Option<&str>, _j: bool) -> io::Result<()> {
    Ok(())
}
pub fn jobs(_c: &Config, _h: Option<&str>, _s: Option<&str>, _b: Option<&str>, _j: bool) -> io::Result<()> {
    Ok(())
}
#[allow(clippy::too_many_arguments)]
pub fn export_csv(_c: &Config, _h: Option<&str>, _s: Option<&str>, _u: Option<&str>, _st: Option<&str>, _m: Option<&str>, _w: bool) -> io::Result<()> {
    Ok(())
}
