//! Periodic recorded top-process snapshots (`j` → `J`, docs/PROTOCOL.md,
//! "Top process history"): lightweight `(pid, user, name, cpu, mem, rd, wr, gpu, gpu_mem)`
//! snapshots recorded on a configured interval so clients can inspect what
//! used CPU, memory, disk, or GPU at a past time.
//!
//! `J` is text: a header (`t=<unix seconds>`, the daemon's clock; unknown
//! keys are ignored), an empty line, then one tab-separated row per
//! recorded process entry in ascending timestamp order:
//!
//! ```text
//! t  pid  user  name  cpu%  mem_bytes  rd_B/s  wr_B/s  gpu%  gpu_mem_bytes
//! ```
//!
//! `-` is a value that is not known; rows with fewer than 10 columns are
//! skipped, and extra trailing columns are ignored.

use crate::codec::{Corrupt, Put, Reader};
use crate::{begin, end, req};
use std::fmt::Write as _;

/// Maximum snapshots returned in a single `X` answer.
pub const MAX_SNAPSHOTS: usize = 2048;
/// Maximum process rows retained per snapshot timestamp.
pub const MAX_ROWS_PER_SNAPSHOT: usize = 32;
/// Maximum UTF-8 byte length of `name` on the wire.
pub const MAX_NAME_LEN: usize = 32;
/// Maximum UTF-8 byte length of `user` on the wire.
pub const MAX_USER_LEN: usize = 32;

fn unwanted(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn clean_field(s: &str, max_bytes: usize) -> String {
    let cleaned: String = s.chars().map(|c| if unwanted(c) { ' ' } else { c }).collect();
    let trimmed = cleaned.trim();
    let mut n = trimmed.len().min(max_bytes);
    while n > 0 && !trimmed.is_char_boundary(n) {
        n -= 1;
    }
    trimmed[..n].trim_end().to_string()
}

/// One process entry within a recorded [`TopSnapshot`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct TopProc {
    /// process id
    pub pid: i32,
    /// owning user name (`""` when unknown)
    pub user: String,
    /// process name
    pub name: String,
    /// CPU usage (% of one core)
    pub cpu: Option<f32>,
    /// resident memory / physical footprint in bytes
    pub mem: Option<u64>,
    /// disk read rate in bytes/s
    pub rd: Option<u64>,
    /// disk write rate in bytes/s
    pub wr: Option<u64>,
    /// GPU utilization (%)
    pub gpu: Option<f32>,
    /// resident GPU VRAM in bytes
    pub gpu_mem: Option<u64>,
}

with_fields!(TopProc {} opt {
    with_cpu => cpu = f32,
    with_mem => mem = u64,
    with_rd => rd = u64,
    with_wr => wr = u64,
    with_gpu => gpu = f32,
    with_gpu_mem => gpu_mem = u64,
});

impl TopProc {
    /// Create a recorded process entry, sanitizing `user` and `name`.
    pub fn new(pid: i32, user: &str, name: &str) -> TopProc {
        TopProc {
            pid,
            user: clean_field(user, MAX_USER_LEN),
            name: clean_field(name, MAX_NAME_LEN),
            cpu: None,
            mem: None,
            rd: None,
            wr: None,
            gpu: None,
            gpu_mem: None,
        }
    }
}

/// One recorded point-in-time snapshot of top processes.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct TopSnapshot {
    /// sample timestamp, Unix seconds
    pub t: i64,
    /// top process rows at `t`
    pub procs: Vec<TopProc>,
}

impl TopSnapshot {
    /// Create a snapshot at Unix second `t`.
    pub fn new(t: i64, procs: Vec<TopProc>) -> TopSnapshot {
        TopSnapshot { t, procs }
    }
}

/// A parsed `J` answer.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct TopHistory {
    /// the daemon's clock, Unix seconds
    pub t: i64,
    /// recorded snapshots in the queried range
    pub snapshots: Vec<TopSnapshot>,
}

fn opt_f32(s: &str) -> Option<f32> {
    if s == "-" { None } else { s.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0) }
}

fn opt_u64(s: &str) -> Option<u64> {
    if s == "-" { None } else { s.parse::<u64>().ok() }
}

/// Format a `J` payload (`t={now}\n\n` followed by TSV rows).
pub fn write(out: &mut String, now: i64, snapshots: &[TopSnapshot]) {
    let _ = write!(out, "t={now}\n\n");
    for snap in snapshots.iter().take(MAX_SNAPSHOTS) {
        for p in snap.procs.iter().take(MAX_ROWS_PER_SNAPSHOT) {
            let user = clean_field(&p.user, MAX_USER_LEN);
            let name = clean_field(&p.name, MAX_NAME_LEN);
            let _ = write!(out, "{}\t{}\t{}\t{}\t", snap.t, p.pid, if user.is_empty() { "-" } else { &user }, if name.is_empty() { "-" } else { &name });
            match p.cpu {
                Some(v) if v.is_finite() => {
                    let _ = write!(out, "{v:.1}\t");
                }
                _ => out.push_str("-\t"),
            }
            match p.mem {
                Some(v) => {
                    let _ = write!(out, "{v}\t");
                }
                None => out.push_str("-\t"),
            }
            match p.rd {
                Some(v) => {
                    let _ = write!(out, "{v}\t");
                }
                None => out.push_str("-\t"),
            }
            match p.wr {
                Some(v) => {
                    let _ = write!(out, "{v}\t");
                }
                None => out.push_str("-\t"),
            }
            match p.gpu {
                Some(v) if v.is_finite() => {
                    let _ = write!(out, "{v:.1}\t");
                }
                _ => out.push_str("-\t"),
            }
            match p.gpu_mem {
                Some(v) => {
                    let _ = writeln!(out, "{v}");
                }
                None => out.push_str("-\n"),
            }
        }
    }
}

/// Parse a `J` payload. Malformed rows are skipped; Err without header `t=`.
pub fn parse(payload: &[u8]) -> Result<TopHistory, Corrupt> {
    let text = String::from_utf8_lossy(payload);
    let mut lines = text.lines();
    let mut header_t = None;
    for l in lines.by_ref().take_while(|l| !l.is_empty()) {
        if let Some(("t", v)) = l.split_once('=') {
            header_t = v.parse::<i64>().ok();
        }
    }
    let clock = header_t.ok_or(Corrupt)?;
    let mut snapshots: Vec<TopSnapshot> = Vec::new();
    for line in lines {
        let mut cols = line.split('\t');
        let (Some(ts), Some(pids), Some(user), Some(name), Some(cpu), Some(mem), Some(rd), Some(wr), Some(gpu), Some(gpu_mem)) =
            (cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        let Ok(t) = ts.parse::<i64>() else { continue };
        if !crate::sane_time(t) {
            continue;
        }
        let Ok(pid) = pids.parse::<i32>() else { continue };
        let user_clean = if user == "-" { "" } else { user };
        let name_clean = if name == "-" { "" } else { name };
        let mut proc = TopProc::new(pid, user_clean, name_clean);
        proc.cpu = opt_f32(cpu);
        proc.mem = opt_u64(mem);
        proc.rd = opt_u64(rd);
        proc.wr = opt_u64(wr);
        proc.gpu = opt_f32(gpu);
        proc.gpu_mem = opt_u64(gpu_mem);

        if let Some(last) = snapshots.last_mut()
            && last.t == t
        {
            if last.procs.len() < MAX_ROWS_PER_SNAPSHOT {
                last.procs.push(proc);
            }
        } else if snapshots.len() < MAX_SNAPSHOTS {
            snapshots.push(TopSnapshot::new(t, vec![proc]));
        } else {
            break;
        }
    }
    Ok(TopHistory { t: clock, snapshots })
}

/// Append a `j` request frame for snapshots in `[start, end)` (Unix seconds).
pub fn request_frame(b: &mut Vec<u8>, start: i64, end_t: i64) {
    let at = begin(b, req::TOP_PROCS);
    b.i64le(start);
    b.i64le(end_t);
    end(b, at);
}

/// Decode a `j` request payload into `(start, end)`.
pub fn decode_request(payload: &[u8]) -> Result<(i64, i64), Corrupt> {
    let mut r = Reader::new(payload);
    let range = (r.i64le()?, r.i64le()?);
    if r.rest() == 0 { Ok(range) } else { Err(Corrupt) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{check_request, err, split_frame};

    #[test]
    fn request_and_payload_round_trip() {
        let mut b = Vec::new();
        request_frame(&mut b, 100, 200);
        let (ty, payload) = split_frame(&b).unwrap();
        assert_eq!(ty, req::TOP_PROCS);
        assert_eq!(decode_request(payload), Ok((100, 200)));
        assert_eq!(check_request(req::TOP_PROCS, payload), Ok(()));
        assert_eq!(check_request(req::TOP_PROCS, &payload[..15]), Err(err::CORRUPT));

        let p1 = TopProc::new(42, "alice\t\n", "python3\x1b[31m")
            .with_cpu(187.4)
            .with_mem(4_294_967_296)
            .with_rd(1024)
            .with_wr(2048)
            .with_gpu(64.5)
            .with_gpu_mem(1_073_741_824);
        let p2 = TopProc::new(99, "-", "postgres").with_mem(512_000_000);
        let snaps = vec![TopSnapshot::new(120, vec![p1.clone(), p2.clone()]), TopSnapshot::new(180, vec![p2.clone()])];

        let mut wire = String::new();
        write(&mut wire, 200, &snaps);
        let parsed = parse(wire.as_bytes()).unwrap();
        assert_eq!(parsed.t, 200);
        assert_eq!(parsed.snapshots.len(), 2);
        assert_eq!(parsed.snapshots[0].procs[0].user, "alice");
        assert_eq!(parsed.snapshots[0].procs[0].name, "python3 [31m");
        assert_eq!(parsed.snapshots[0].procs[0].cpu, Some(187.4));
        assert_eq!(parsed.snapshots[0].procs[0].gpu_mem, Some(1_073_741_824));
        assert_eq!(parsed.snapshots[0].procs[1].user, "");
        assert_eq!(parsed.snapshots[0].procs[1].cpu, None);
        assert_eq!(parsed.snapshots[1].t, 180);
    }

    #[test]
    fn parse_caps_rows_and_snapshots() {
        let mut s = String::from("t=500\nextra=ignored\n\n");
        for row_i in 0..40 {
            let _ = writeln!(s, "100\t{row_i}\tu\tp\t1.0\t10\t-\t-\t-\t-");
        }
        s.push_str("bad\trow\n");
        let parsed = parse(s.as_bytes()).unwrap();
        assert_eq!(parsed.snapshots.len(), 1);
        assert_eq!(parsed.snapshots[0].procs.len(), MAX_ROWS_PER_SNAPSHOT);
    }
}
