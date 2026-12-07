//! status / fsck / dev commands (stub).
use crate::Args;
use crate::config::Config;
use std::io;
pub fn status(_c: &Config) -> io::Result<()> {
    Ok(())
}
pub fn fsck(_c: &Config) -> io::Result<usize> {
    Ok(0)
}
pub fn chunk_stats(_p: &str) -> io::Result<()> {
    Ok(())
}
pub fn bench_sample(_a: &Args) -> io::Result<()> {
    Ok(())
}
pub fn bench_jobs(_c: &Config, _a: &Args) -> io::Result<()> {
    Ok(())
}
pub fn fuzz_chunks(_a: &Args) -> io::Result<()> {
    Ok(())
}
