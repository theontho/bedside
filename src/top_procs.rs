//! Recorded periodic top-process snapshot store (`top_procs/YYYY-MM-DD.tsv`, F-1).
//!
//! Stores compact daily UTC TSV files when the `storage` feature is enabled
//! (and drops oldest days according to `[top_procs] retention` and `budget`),
//! or keeps a 360-snapshot in-memory ring when built without `storage`.

use crate::proto::top_procs::{MAX_ROWS_PER_SNAPSHOT, MAX_SNAPSHOTS, TopProc, TopSnapshot};
use crate::tz::Zone;
use crate::{elog, sys};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

/// Subdirectory under `<data_dir>` holding daily TSV snapshots.
pub const DIR: &str = "top_procs";
/// Maximum snapshots retained in memory when disk storage is unavailable.
const MEM_RING_CAP: usize = 360;
const _: () = assert!(MEM_RING_CAP <= MAX_SNAPSHOTS);
/// Cap range scans to 366 UTC day files.
const MAX_QUERY_DAYS: i64 = 366;
/// Buffered reader capacity for linear TSV scans (8x larger than default 8 KiB).
const SCAN_BUF_BYTES: usize = 64 * 1024;
/// Minimum file size before binary-searching for `start`/`end` byte offsets.
/// Smaller files scan linearly from offset 0 without monotonicity assumptions.
const BSEARCH_MIN_BYTES: u64 = 32 * 1024;
/// Stop narrowing binary search once `[lo, hi]` fits within this window.
const BSEARCH_STOP_BYTES: u64 = 16 * 1024;
/// Initial byte read size for boundary probes and single-snapshot seeks (1 page).
const PROBE_CHUNK_BYTES: usize = 4 * 1024;
/// Maximum bytes scanned forward during a single probe or snapshot seek.
const PROBE_SCAN_LIMIT: usize = 64 * 1024;
/// Maximum bytes scanned when locating the exact first snapshot after `start_off`.
const FIRST_SNAP_SCAN_LIMIT: usize = 128 * 1024;
/// Maximum bytes read backwards when locating the complete final snapshot before `end_off`.
const TAIL_SCAN_MAX_BYTES: u64 = 256 * 1024;
/// Minimum total in-range byte span before attempting pigeonhole seek-sampling.
/// Ranges at or below this threshold (including all collector 4h pulls) always run the exact linear scan.
const SEEK_SAMPLE_MIN_BYTES: u64 = 4 * 1024 * 1024;
/// Spare interior probes beyond `MAX_SNAPSHOTS` so day-boundary rollovers or collisions
/// never needlessly abort seek-sampling when true snapshots exceed `MAX_SNAPSHOTS`.
const SEEK_SAMPLE_EXTRA: usize = 16;
/// Maximum simultaneously retained open file descriptors across prepare -> scan/sample.
/// Keeps open FDs well under macOS's default `RLIMIT_NOFILE = 256` even on 366-day queries.
const MAX_KEPT_FDS: usize = 32;
/// Number of day files kept open in the sliding prefetch window during seek-sampling so
/// `POSIX_FADV_WILLNEED` keeps cold reads pipelined without draining between batches,
/// while bounding open FDs well below `RLIMIT_NOFILE` (even on macOS default 256 or ulimit 64).
const PREFETCH_WINDOW_FDS: usize = 32;

fn day_index(t: i64) -> i64 {
    t.div_euclid(86400)
}

fn day_filename(day: i64) -> String {
    let tm = Zone::Utc.civil(day.saturating_mul(86400));
    format!("{:04}-{:02}-{:02}.tsv", tm.year, tm.mon, tm.mday)
}

fn parse_day_filename(name: &str) -> Option<i64> {
    let stem = name.strip_suffix(".tsv")?;
    if stem.len() != 10 {
        return None;
    }
    let t = Zone::Utc.parse_local(stem)?;
    Some(day_index(t))
}

fn opt_scale10_encode(v: Option<f32>, buf: &mut String) {
    match v {
        Some(x) if x.is_finite() && x >= 0.0 => {
            let scaled = (f64::from(x) * 10.0).round().clamp(0.0, 1_000_000.0) as u64;
            let _ = write!(buf, "{scaled}");
        }
        _ => buf.push('-'),
    }
}

fn opt_mib_encode(bytes: Option<u64>, buf: &mut String) {
    match bytes {
        Some(b) => {
            let mib = b.saturating_add(524_288) >> 20;
            let _ = write!(buf, "{mib}");
        }
        None => buf.push('-'),
    }
}

fn opt_kib_encode(bps: Option<u64>, buf: &mut String) {
    match bps {
        Some(b) => {
            let kib = b.saturating_add(512) >> 10;
            let _ = write!(buf, "{kib}");
        }
        None => buf.push('-'),
    }
}

fn encode_snapshot_lines(snap: &TopSnapshot, out: &mut String) {
    for p in snap.procs.iter().take(MAX_ROWS_PER_SNAPSHOT) {
        let user = if p.user.is_empty() { "-" } else { &p.user };
        let name = if p.name.is_empty() { "-" } else { &p.name };
        let _ = write!(out, "{}\t{}\t{}\t{}\t", snap.t, p.pid, user, name);
        opt_scale10_encode(p.cpu, out);
        out.push('\t');
        opt_mib_encode(p.mem, out);
        out.push('\t');
        opt_kib_encode(p.rd, out);
        out.push('\t');
        opt_kib_encode(p.wr, out);
        out.push('\t');
        opt_scale10_encode(p.gpu, out);
        out.push('\t');
        opt_mib_encode(p.gpu_mem, out);
        out.push('\n');
    }
}

fn parse_u64_ascii(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let bytes = bytes.strip_prefix(b"+").unwrap_or(bytes);
    if bytes.is_empty() {
        return None;
    }
    let mut val = 0u64;
    for &b in bytes {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        val = val.checked_mul(10)?.checked_add(u64::from(d))?;
    }
    Some(val)
}

fn parse_i64_ascii(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let (neg, digits) = match bytes[0] {
        b'-' => (true, &bytes[1..]),
        b'+' => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() {
        return None;
    }
    if neg {
        let mut val = 0i64;
        for &b in digits {
            let d = b.wrapping_sub(b'0');
            if d > 9 {
                return None;
            }
            val = val.checked_mul(10)?.checked_sub(i64::from(d))?;
        }
        Some(val)
    } else {
        let mut val = 0i64;
        for &b in digits {
            let d = b.wrapping_sub(b'0');
            if d > 9 {
                return None;
            }
            val = val.checked_mul(10)?.checked_add(i64::from(d))?;
        }
        Some(val)
    }
}

fn parse_i32_ascii(bytes: &[u8]) -> Option<i32> {
    let v = parse_i64_ascii(bytes)?;
    i32::try_from(v).ok()
}

fn parse_opt_u64_bytes(tok: &[u8]) -> Option<u64> {
    if tok == b"-" { None } else { parse_u64_ascii(tok) }
}

/// Split a raw TSV line at the first tab and parse the leading Unix timestamp without
/// validating the rest of the line or allocating.
fn parse_ts_prefix_rest(line: &[u8]) -> Option<(i64, &[u8])> {
    let tab = line.iter().position(|&b| b == b'\t')?;
    let t = parse_i64_ascii(&line[..tab]).filter(|&v| crate::sys::sane_time(v))?;
    Some((t, &line[tab + 1..]))
}

/// Validate that `rest` (the bytes immediately after `<ts>\t`) has exact `parse_tsv_line`
/// syntactic validity (valid UTF-8, valid `i32` pid, at least 9 columns remaining)
/// without allocating any `String` or `TopProc`.
fn valid_rest(rest: &[u8]) -> bool {
    if std::str::from_utf8(rest).is_err() {
        return false;
    }
    let mut cols = rest.split(|&b| b == b'\t');
    let Some(pids) = cols.next() else { return false };
    if cols.nth(7).is_none() {
        return false;
    }
    parse_i32_ascii(pids).is_some()
}

/// Validate that a raw TSV line has exact `parse_tsv_line` syntactic validity
/// and return its timestamp without allocating any `String` or `TopProc`.
fn valid_row_ts(line: &[u8]) -> Option<i64> {
    let (t, rest) = parse_ts_prefix_rest(line)?;
    valid_rest(rest).then_some(t)
}

fn parse_tsv_after_ts(rest: &[u8]) -> Option<TopProc> {
    let s = std::str::from_utf8(rest).ok()?;
    let mut cols = s.split('\t');
    let (Some(pids), Some(user), Some(name), Some(cpu), Some(mem), Some(rd), Some(wr), Some(gpu), Some(gpu_mem)) =
        (cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next())
    else {
        return None;
    };
    let pid = parse_i32_ascii(pids.as_bytes())?;
    let u = if user == "-" { "" } else { user };
    let n = if name == "-" { "" } else { name };
    let mut p = TopProc::new(pid, u, n);
    if let Some(c) = parse_opt_u64_bytes(cpu.as_bytes()) {
        p = p.with_cpu(c as f32 / 10.0);
    }
    if let Some(m) = parse_opt_u64_bytes(mem.as_bytes()) {
        p = p.with_mem(m.saturating_mul(1 << 20));
    }
    if let Some(r) = parse_opt_u64_bytes(rd.as_bytes()) {
        p = p.with_rd(r.saturating_mul(1 << 10));
    }
    if let Some(w) = parse_opt_u64_bytes(wr.as_bytes()) {
        p = p.with_wr(w.saturating_mul(1 << 10));
    }
    if let Some(g) = parse_opt_u64_bytes(gpu.as_bytes()) {
        p = p.with_gpu(g as f32 / 10.0);
    }
    if let Some(gm) = parse_opt_u64_bytes(gpu_mem.as_bytes()) {
        p = p.with_gpu_mem(gm.saturating_mul(1 << 20));
    }
    Some(p)
}

fn trim_line_end(mut line: &[u8]) -> &[u8] {
    while let Some(&b) = line.last() {
        if b == b'\n' || b == b'\r' {
            line = &line[..line.len() - 1];
        } else {
            break;
        }
    }
    line
}

#[cfg(target_os = "linux")]
fn prefetch_range(file: &File, off: u64, len: u64) {
    use std::os::unix::io::AsRawFd as _;
    if len == 0 {
        return;
    }
    let off_i64 = i64::try_from(off).unwrap_or(i64::MAX);
    let len_i64 = i64::try_from(len).unwrap_or(i64::MAX);
    // SAFETY: `file.as_raw_fd()` is an open file descriptor owned by `file` for the duration of
    // this call, and `posix_fadvise` is a pure advisory kernel hint with no memory safety impact.
    let _ = unsafe { libc::posix_fadvise(file.as_raw_fd(), off_i64, len_i64, libc::POSIX_FADV_WILLNEED) };
}

#[cfg(not(target_os = "linux"))]
fn prefetch_range(_file: &File, _off: u64, _len: u64) {}

#[cfg(unix)]
fn read_at_once(file: &mut File, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt as _;
    file.read_at(buf, off)
}

#[cfg(not(unix))]
fn read_at_once(file: &mut File, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::io::Read as _;
    file.seek(SeekFrom::Start(off))?;
    file.read(buf)
}

fn read_at_fill(file: &mut File, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match read_at_once(file, off + filled as u64, &mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Read the first valid TSV line starting at or after byte offset `off`.
/// When `off > 0`, skips the potentially partial line containing `off`.
fn probe_ts_after(file: &mut File, off: u64, file_len: u64, scratch: &mut Vec<u8>) -> io::Result<Option<(u64, i64)>> {
    if off >= file_len {
        return Ok(None);
    }
    scratch.clear();
    let max_read = (file_len - off).min(PROBE_SCAN_LIMIT as u64) as usize;
    let mut target_len = PROBE_CHUNK_BYTES.min(max_read);
    let mut skipped_partial = off == 0;
    let mut scan_pos = 0usize;

    loop {
        let old_len = scratch.len();
        if target_len > old_len {
            scratch.resize(target_len, 0);
            let got = read_at_fill(file, off + old_len as u64, &mut scratch[old_len..target_len])?;
            scratch.truncate(old_len + got);
        }
        let at_eof = off + scratch.len() as u64 >= file_len || scratch.len() < target_len;

        if !skipped_partial {
            if let Some(rel) = scratch[scan_pos..].iter().position(|&b| b == b'\n') {
                scan_pos += rel + 1;
                skipped_partial = true;
            } else if at_eof || scratch.len() >= max_read {
                return Ok(None);
            } else {
                scan_pos = scratch.len();
                target_len = (target_len * 2).min(max_read);
                continue;
            }
        }

        while scan_pos < scratch.len() {
            let nl = scratch[scan_pos..].iter().position(|&b| b == b'\n');
            let end = match nl {
                Some(rel) => scan_pos + rel,
                None if at_eof => scratch.len(),
                None => break,
            };
            let line = trim_line_end(&scratch[scan_pos..end]);
            if let Some(t) = valid_row_ts(line) {
                return Ok(Some((off + scan_pos as u64, t)));
            }
            scan_pos = match nl {
                Some(rel) => scan_pos + rel + 1,
                None => scratch.len(),
            };
        }

        if at_eof || scratch.len() >= max_read {
            return Ok(None);
        }
        target_len = (target_len * 2).min(max_read);
    }
}

/// Read the last valid TSV line near the end of `file`.
fn probe_last_ts(file: &mut File, file_len: u64, scratch: &mut Vec<u8>) -> io::Result<Option<(u64, i64)>> {
    if file_len == 0 {
        return Ok(None);
    }
    let mut win = (PROBE_CHUNK_BYTES as u64).min(file_len);
    let limit = (PROBE_SCAN_LIMIT as u64).min(file_len);
    loop {
        let win_start = file_len - win;
        scratch.resize(win as usize, 0);
        let got = read_at_fill(file, win_start, scratch)?;
        scratch.truncate(got);
        let body_start = if win_start == 0 {
            0
        } else if let Some(nl) = scratch.iter().position(|&b| b == b'\n') {
            nl + 1
        } else {
            scratch.len()
        };
        let mut end = scratch.len();
        while end > body_start {
            let line_start = scratch[body_start..end].iter().rposition(|&b| b == b'\n').map_or(body_start, |p| body_start + p + 1);
            let line = trim_line_end(&scratch[line_start..end]);
            if let Some(t) = valid_row_ts(line) {
                return Ok(Some((win_start + line_start as u64, t)));
            }
            end = line_start.saturating_sub(1);
        }
        if win >= limit {
            return Ok(None);
        }
        win = (win * 2).min(limit);
    }
}

/// Binary-search `[lo, hi]` for the first line with `t >= target`, returning a tight
/// `(lo, lo_t, hi)` bracket (`lo` has `lo_t < target` or `0`, `hi` has `t >= target` or `file_len`).
/// Returns `Ok(None)` if any probe fails or violates monotonicity.
#[allow(clippy::too_many_arguments)]
fn bsearch_ge(
    file: &mut File,
    file_len: u64,
    target: i64,
    mut lo: u64,
    mut lo_t: i64,
    mut hi: u64,
    mut hi_t: i64,
    scratch: &mut Vec<u8>,
) -> io::Result<Option<(u64, i64, u64)>> {
    while hi.saturating_sub(lo) > BSEARCH_STOP_BYTES {
        let mid_probe = lo + (hi - lo) / 2;
        let Some((m_off, m_t)) = probe_ts_after(file, mid_probe, file_len, scratch)? else {
            return Ok(None);
        };
        if m_t < lo_t || m_t > hi_t {
            return Ok(None);
        }
        if m_t < target {
            if m_off > hi {
                return Ok(None);
            }
            if m_off <= lo || m_off == hi {
                break;
            }
            lo = m_off;
            lo_t = m_t;
        } else {
            if m_off >= hi {
                break;
            }
            hi = m_off;
            hi_t = m_t;
        }
    }
    Ok(Some((lo, lo_t, hi)))
}

struct FileSeg {
    path: PathBuf,
    file: Option<File>,
    start_off: u64,
    end_off: u64,
    monotonic: bool,
    has_trailing_out_of_range: bool,
}

impl FileSeg {
    fn open_file(&mut self) -> io::Result<File> {
        if let Some(f) = self.file.take() { Ok(f) } else { File::open(&self.path) }
    }
}

fn prepare_segments(dir: &Path, start_day: i64, last_day: i64, start: i64, end: i64, scratch: &mut Vec<u8>) -> io::Result<Vec<FileSeg>> {
    let mut segs = Vec::new();
    let mut kept_fds = 0usize;
    let multi_day = start_day < last_day;

    for d in start_day..=last_day {
        let path = dir.join(day_filename(d));
        let is_boundary = d == start_day || d == last_day;

        // Intermediate day files lie strictly inside `[start, end)` by filename: stat only
        // (zero file opens / zero cold data reads during prepare). Any out-of-order or
        // out-of-range row is still caught during seek-sampling or scanned in full linearly.
        if !is_boundary {
            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let file_len = meta.len();
            if file_len == 0 {
                continue;
            }
            segs.push(FileSeg { path, file: None, start_off: 0, end_off: file_len, monotonic: true, has_trailing_out_of_range: false });
            continue;
        }

        let mut f = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let file_len = f.metadata()?.len();
        if file_len == 0 {
            continue;
        }

        let keep_file = |f: File, kept_fds: &mut usize| -> Option<File> {
            if *kept_fds < MAX_KEPT_FDS {
                *kept_fds += 1;
                Some(f)
            } else {
                None
            }
        };

        if file_len <= BSEARCH_MIN_BYTES && !multi_day {
            segs.push(FileSeg { path, file: keep_file(f, &mut kept_fds), start_off: 0, end_off: file_len, monotonic: false, has_trailing_out_of_range: false });
            continue;
        }

        let first = probe_ts_after(&mut f, 0, file_len, scratch)?;
        let last = probe_last_ts(&mut f, file_len, scratch)?;
        let mid = if file_len > BSEARCH_MIN_BYTES { probe_ts_after(&mut f, file_len / 2, file_len, scratch)? } else { None };

        let (Some((_first_off, first_t)), Some((_last_off, last_t))) = (first, last) else {
            segs.push(FileSeg { path, file: keep_file(f, &mut kept_fds), start_off: 0, end_off: file_len, monotonic: false, has_trailing_out_of_range: false });
            continue;
        };

        let mid_ok = match mid {
            Some((_, mt)) => first_t <= mt && mt <= last_t,
            None => file_len <= BSEARCH_MIN_BYTES && first_t <= last_t,
        };
        if !mid_ok {
            segs.push(FileSeg { path, file: keep_file(f, &mut kept_fds), start_off: 0, end_off: file_len, monotonic: false, has_trailing_out_of_range: false });
            continue;
        }

        if last_t < start || first_t >= end {
            continue;
        }

        let mut monotonic = true;
        let mut start_off = 0u64;
        let mut start_lo_t = first_t;
        if file_len > BSEARCH_MIN_BYTES && first_t < start {
            let (init_lo, init_lo_t, init_hi, init_hi_t) = match mid {
                Some((m_off, m_t)) if m_t < start => (m_off, m_t, file_len, last_t),
                Some((m_off, m_t)) => (0, first_t, m_off, m_t),
                None => (0, first_t, file_len, last_t),
            };
            match bsearch_ge(&mut f, file_len, start, init_lo, init_lo_t, init_hi, init_hi_t, scratch)? {
                Some((lo, lo_t, _hi)) => {
                    start_off = lo;
                    start_lo_t = lo_t;
                }
                None => {
                    monotonic = false;
                    start_off = 0;
                }
            }
        }

        let mut end_off = file_len;
        let has_trailing_out_of_range = monotonic && last_t >= end;
        if monotonic && file_len > BSEARCH_MIN_BYTES && last_t >= end {
            let (init_lo, init_lo_t, init_hi, init_hi_t) = match mid {
                Some((m_off, m_t)) if m_off >= start_off && m_t < end => (m_off, m_t, file_len, last_t),
                Some((m_off, m_t)) if m_off >= start_off => (start_off, start_lo_t.min(m_t), m_off, m_t),
                _ => (start_off, start_lo_t, file_len, last_t),
            };
            match bsearch_ge(&mut f, file_len, end, init_lo, init_lo_t, init_hi, init_hi_t, scratch)? {
                Some((_lo, _lo_t, hi)) => end_off = hi.max(start_off),
                None => {
                    monotonic = false;
                    start_off = 0;
                    end_off = file_len;
                }
            }
        }

        segs.push(FileSeg {
            path,
            file: keep_file(f, &mut kept_fds),
            start_off,
            end_off,
            monotonic,
            has_trailing_out_of_range: monotonic && has_trailing_out_of_range,
        });
    }
    Ok(segs)
}

/// Read one complete snapshot starting at or after `off` within `[off, end_off)`.
///
/// When `skip_first_ts` is `true` (mid-file seek), skips the partial line containing `off`
/// AND all remaining rows of the timestamp that `off` landed inside, guaranteeing the
/// returned snapshot starts at row 0. When `skip_first_ts` is `false`, `off` must already
/// be on a line boundary (either 0 or a previous `probe_ts_after` offset) and scans
/// forward to the first complete snapshot with `start <= t < end`.
#[allow(clippy::too_many_arguments)]
fn read_complete_snapshot_after(
    file: &mut File,
    off: u64,
    end_off: u64,
    start: i64,
    end: i64,
    skip_first_ts: bool,
    scan_limit: usize,
    scratch: &mut Vec<u8>,
) -> io::Result<Option<TopSnapshot>> {
    if off >= end_off {
        return Ok(None);
    }
    scratch.clear();
    let max_read = (end_off - off).min(scan_limit as u64) as usize;
    let mut target_len = PROBE_CHUNK_BYTES.min(max_read);
    let mut skipped_partial = !skip_first_ts || off == 0;
    let mut skip_ts: Option<i64> = None;
    let mut snap: Option<TopSnapshot> = None;
    let mut scan_pos = 0usize;

    loop {
        let old_len = scratch.len();
        if target_len > old_len {
            scratch.resize(target_len, 0);
            let got = read_at_fill(file, off + old_len as u64, &mut scratch[old_len..target_len])?;
            scratch.truncate(old_len + got);
        }
        let at_eof = off + scratch.len() as u64 >= end_off || scratch.len() < target_len;

        if !skipped_partial {
            if let Some(rel) = scratch[scan_pos..].iter().position(|&b| b == b'\n') {
                scan_pos += rel + 1;
                skipped_partial = true;
            } else if at_eof || scratch.len() >= max_read {
                return Ok(None);
            } else {
                scan_pos = scratch.len();
                target_len = (target_len * 2).min(max_read);
                continue;
            }
        }

        while scan_pos < scratch.len() {
            let nl = scratch[scan_pos..].iter().position(|&b| b == b'\n');
            let line_end = match nl {
                Some(rel) => scan_pos + rel,
                None if at_eof => scratch.len(),
                None => break,
            };
            let line = trim_line_end(&scratch[scan_pos..line_end]);
            scan_pos = match nl {
                Some(rel) => scan_pos + rel + 1,
                None => scratch.len(),
            };

            let Some((t, rest)) = parse_ts_prefix_rest(line) else { continue };

            if let Some(cur) = snap.as_mut() {
                if t == cur.t {
                    if cur.procs.len() < MAX_ROWS_PER_SNAPSHOT
                        && let Some(p) = parse_tsv_after_ts(rest)
                    {
                        cur.procs.push(p);
                    }
                    if cur.procs.len() >= MAX_ROWS_PER_SNAPSHOT {
                        return Ok(snap);
                    }
                } else if valid_rest(rest) {
                    return Ok(snap);
                }
                continue;
            }

            if skip_first_ts && off > 0 {
                match skip_ts {
                    None => {
                        if valid_rest(rest) {
                            skip_ts = Some(t);
                        }
                        continue;
                    }
                    Some(st) if t == st => continue,
                    Some(_) => {}
                }
            }

            if t < start {
                continue;
            }
            if t >= end {
                if valid_rest(rest) {
                    return Ok(None);
                }
                continue;
            }
            if let Some(p) = parse_tsv_after_ts(rest) {
                let mut procs = Vec::with_capacity(20);
                procs.push(p);
                snap = Some(TopSnapshot::new(t, procs));
            }
        }

        if at_eof {
            return Ok(snap);
        }
        if scratch.len() >= max_read {
            // Hit scan cap without finishing the snapshot boundary; abort so caller falls back.
            return Ok(None);
        }
        target_len = (target_len * 2).min(max_read);
    }
}

/// Read the exact last complete snapshot with `start <= t < end` ending before `end_off`.
fn read_last_snapshot_before(file: &mut File, start_off: u64, end_off: u64, start: i64, end: i64, scratch: &mut Vec<u8>) -> io::Result<Option<TopSnapshot>> {
    let avail = end_off.saturating_sub(start_off);
    if avail == 0 {
        return Ok(None);
    }
    let mut win = (32 * 1024u64).min(avail);
    let limit = TAIL_SCAN_MAX_BYTES.min(avail);

    loop {
        let win_start = end_off - win;
        scratch.resize(win as usize, 0);
        let got = read_at_fill(file, win_start, scratch)?;
        scratch.truncate(got);

        let at_known_boundary = win_start == 0 || win_start == start_off;
        let body_start = if at_known_boundary {
            0
        } else if let Some(nl) = scratch.iter().position(|&b| b == b'\n') {
            nl + 1
        } else {
            scratch.len()
        };

        let mut last_t: Option<i64> = None;
        let mut last_t_pos = 0usize;
        let mut saw_earlier_ts = at_known_boundary;
        let mut pos = body_start;

        while pos < scratch.len() {
            let nl = scratch[pos..].iter().position(|&b| b == b'\n');
            let line_end = nl.map_or(scratch.len(), |rel| pos + rel);
            let line_start = pos;
            pos = nl.map_or(scratch.len(), |rel| pos + rel + 1);

            let line = trim_line_end(&scratch[line_start..line_end]);
            let Some((t, rest)) = parse_ts_prefix_rest(line) else { continue };
            if t < start {
                if last_t.is_none() && valid_rest(rest) {
                    saw_earlier_ts = true;
                }
                continue;
            }
            if t >= end {
                if valid_rest(rest) {
                    break;
                }
                continue;
            }
            if last_t == Some(t) {
                continue;
            }
            if valid_rest(rest) {
                if last_t.is_some() {
                    saw_earlier_ts = true;
                }
                last_t = Some(t);
                last_t_pos = line_start;
            }
        }

        if let Some(target_t) = last_t
            && saw_earlier_ts
        {
            let mut procs = Vec::with_capacity(20);
            let mut p = last_t_pos;
            while p < scratch.len() && procs.len() < MAX_ROWS_PER_SNAPSHOT {
                let nl = scratch[p..].iter().position(|&b| b == b'\n');
                let line_end = nl.map_or(scratch.len(), |rel| p + rel);
                let line = trim_line_end(&scratch[p..line_end]);
                p = nl.map_or(scratch.len(), |rel| p + rel + 1);
                let Some((t, rest)) = parse_ts_prefix_rest(line) else { continue };
                if t == target_t {
                    if let Some(proc) = parse_tsv_after_ts(rest) {
                        procs.push(proc);
                    }
                } else if valid_rest(rest) {
                    break;
                }
            }
            if !procs.is_empty() {
                return Ok(Some(TopSnapshot::new(target_t, procs)));
            }
        }

        if win >= limit {
            return Ok(None);
        }
        win = (win * 2).min(limit);
    }
}

enum SeekSampleOutcome {
    Done(Vec<TopSnapshot>),
    /// Could not prove `true_snapshots > MAX_SNAPSHOTS` (lossless/sparse range); fall back keeping bounds.
    FallbackLossless,
    /// Observed non-monotonic timestamps; fall back scanning every file from offset 0.
    FallbackUnsorted,
}

/// Fast O(MAX_SNAPSHOTS) seek-sampler for large monotonic multi-megabyte ranges.
///
/// Uses the pigeonhole principle: it only commits if it observes at least `MAX_SNAPSHOTS + 1`
/// distinct strictly-increasing valid snapshots in `[start, end)`, which mathematically proves
/// downsampling is required and guarantees 100% lossless fallback on any range with `<= MAX_SNAPSHOTS`.
fn try_seek_sample(segs: &mut [FileSeg], start: i64, end: i64, total_bytes: u64, scratch: &mut Vec<u8>) -> io::Result<SeekSampleOutcome> {
    if total_bytes <= SEEK_SAMPLE_MIN_BYTES || segs.is_empty() || !segs.iter().all(|s| s.monotonic) {
        return Ok(SeekSampleOutcome::FallbackLossless);
    }

    let mut prefix = Vec::with_capacity(segs.len());
    let mut acc = 0u64;
    for s in segs.iter() {
        prefix.push(acc);
        acc += s.end_off.saturating_sub(s.start_off);
    }

    let interior_probes = MAX_SNAPSHOTS + SEEK_SAMPLE_EXTRA - 2;
    let mut probes: Vec<(usize, u64)> = Vec::with_capacity(interior_probes);
    let mut cur_seg = 0usize;
    for k in 0..interior_probes {
        let voff = (total_bytes as u128 * (k as u128 + 1) / (interior_probes as u128 + 1)) as u64;
        while cur_seg + 1 < segs.len() && voff >= prefix[cur_seg + 1] {
            cur_seg += 1;
        }
        let local_off = segs[cur_seg].start_off + (voff - prefix[cur_seg]);
        probes.push((cur_seg, local_off));
    }

    // Index the probe slice `(start..end)` per segment so sliding-window prefetching is O(1) lookup.
    let mut seg_probe_ranges: Vec<(usize, usize)> = vec![(0, 0); segs.len()];
    {
        let mut pi = 0usize;
        for (sidx, slot) in seg_probe_ranges.iter_mut().enumerate() {
            let start_p = pi;
            while pi < probes.len() && probes[pi].0 == sidx {
                pi += 1;
            }
            *slot = (start_p, pi);
        }
    }

    let open_and_prefetch = |sidx: usize, segs: &mut [FileSeg], seg_probe_ranges: &[(usize, usize)], probes: &[(usize, u64)]| -> io::Result<File> {
        let f = segs[sidx].open_file()?;
        if sidx == 0 {
            let so = segs[0].start_off;
            let len = segs[0].end_off.saturating_sub(so).min(PROBE_CHUNK_BYTES as u64 * 4);
            prefetch_range(&f, so, len);
        }
        let (p0, p1) = seg_probe_ranges[sidx];
        for &(_, loff) in &probes[p0..p1] {
            let len = segs[sidx].end_off.saturating_sub(loff).min(PROBE_CHUNK_BYTES as u64);
            prefetch_range(&f, loff, len);
        }
        if sidx + 1 == segs.len() {
            let so = segs[sidx].start_off;
            let eo = segs[sidx].end_off;
            let win = eo.saturating_sub(so).min(32 * 1024);
            prefetch_range(&f, eo - win, win);
        }
        Ok(f)
    };

    // Sliding window of up to `PREFETCH_WINDOW_FDS` open files so cold reads stay continuously
    // pipelined in the kernel I/O queue without draining at batch boundaries.
    let mut window: VecDeque<File> = VecDeque::with_capacity(PREFETCH_WINDOW_FDS);
    let mut next_open = 0usize;
    while next_open < segs.len() && window.len() < PREFETCH_WINDOW_FDS {
        window.push_back(open_and_prefetch(next_open, segs, &seg_probe_ranges, &probes)?);
        next_open += 1;
    }

    let mut collected = Vec::with_capacity(interior_probes + 2);
    let mut last_snap: Option<TopSnapshot> = None;

    for sidx in 0..segs.len() {
        let mut cur_file = window.pop_front().expect("sliding window has current segment");
        // Refill the lookahead tail immediately so the next file starts reading while we parse `sidx`.
        if next_open < segs.len() {
            window.push_back(open_and_prefetch(next_open, segs, &seg_probe_ranges, &probes)?);
            next_open += 1;
        }

        let (so, eo) = (segs[sidx].start_off, segs[sidx].end_off);

        // 1. Exact first in-range snapshot.
        if collected.is_empty()
            && let Some(s) = read_complete_snapshot_after(&mut cur_file, so, eo, start, end, false, FIRST_SNAP_SCAN_LIMIT, scratch)?
        {
            collected.push(s);
        }

        // 2. Interior probes belonging to `sidx`.
        let (p0, p1) = seg_probe_ranges[sidx];
        for &(_, local_off) in &probes[p0..p1] {
            let mut got = read_complete_snapshot_after(&mut cur_file, local_off, eo, start, end, local_off > 0, PROBE_SCAN_LIMIT, scratch)?;
            if got.is_none() && sidx + 1 < segs.len() {
                // Probe landed inside the final snapshot of `sidx`; roll over to start of `sidx + 1`
                // (which is already open at the front of `window`).
                let next_idx = sidx + 1;
                let (nso, neo) = (segs[next_idx].start_off, segs[next_idx].end_off);
                if let Some(nf) = window.front_mut() {
                    got = read_complete_snapshot_after(nf, nso, neo, start, end, false, FIRST_SNAP_SCAN_LIMIT, scratch)?;
                }
            }
            if let Some(s) = got {
                if let Some(prev) = collected.last() {
                    if s.t < prev.t {
                        return Ok(SeekSampleOutcome::FallbackUnsorted);
                    }
                    if s.t > prev.t {
                        collected.push(s);
                    }
                } else {
                    collected.push(s);
                }
            }
        }

        // 3. Exact last in-range snapshot when we reach the final segment.
        if sidx + 1 == segs.len() {
            last_snap = read_last_snapshot_before(&mut cur_file, so, eo, start, end, scratch)?;
        }
    }

    if last_snap.is_none() {
        for sidx in (0..segs.len().saturating_sub(1)).rev() {
            let (so, eo) = (segs[sidx].start_off, segs[sidx].end_off);
            let mut f = segs[sidx].open_file()?;
            if let Some(s) = read_last_snapshot_before(&mut f, so, eo, start, end, scratch)? {
                last_snap = Some(s);
                break;
            }
        }
    }

    let Some(last) = last_snap else {
        return Ok(SeekSampleOutcome::FallbackLossless);
    };
    let Some(prev) = collected.last() else {
        return Ok(SeekSampleOutcome::FallbackLossless);
    };
    if last.t < prev.t {
        return Ok(SeekSampleOutcome::FallbackUnsorted);
    }
    if last.t > prev.t {
        collected.push(last);
    }

    // Pigeonhole proof: we need strictly more than MAX_SNAPSHOTS distinct valid snapshots.
    if collected.len() <= MAX_SNAPSHOTS {
        return Ok(SeekSampleOutcome::FallbackLossless);
    }

    // Uniformly thin `collected` to exact `MAX_SNAPSHOTS`, always preserving index 0 and `m - 1`.
    let m = collected.len();
    let mut slots: Vec<Option<TopSnapshot>> = collected.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(MAX_SNAPSHOTS);
    for k in 0..MAX_SNAPSHOTS {
        let idx = k * (m - 1) / (MAX_SNAPSHOTS - 1);
        if let Some(s) = slots[idx].take() {
            out.push(s);
        }
    }
    Ok(SeekSampleOutcome::Done(out))
}

/// Read the single snapshot starting at `(seg_idx, snap_off)` with timestamp `snap_t`,
/// rolling over into subsequent segments if the same timestamp spans a file boundary.
fn read_snapshot_at_offset(segs: &[FileSeg], seg_idx: usize, snap_off: u64, snap_t: i64, line_buf: &mut Vec<u8>) -> io::Result<Option<TopSnapshot>> {
    let mut procs = Vec::with_capacity(20);
    for (i, seg) in segs[seg_idx..].iter().enumerate() {
        let mut f = File::open(&seg.path)?;
        if i == 0 && snap_off > 0 {
            f.seek(SeekFrom::Start(snap_off))?;
        }
        let mut reader = BufReader::with_capacity(PROBE_CHUNK_BYTES * 2, f);
        let mut done = false;
        loop {
            line_buf.clear();
            if reader.read_until(b'\n', line_buf)? == 0 {
                break;
            }
            let trimmed = trim_line_end(line_buf);
            let Some((t, rest)) = parse_ts_prefix_rest(trimmed) else { continue };
            if t == snap_t {
                if let Some(p) = parse_tsv_after_ts(rest) {
                    procs.push(p);
                    if procs.len() >= MAX_ROWS_PER_SNAPSHOT {
                        done = true;
                        break;
                    }
                }
            } else if valid_rest(rest) {
                done = true;
                break;
            }
        }
        if done {
            break;
        }
    }
    Ok((!procs.is_empty()).then(|| TopSnapshot::new(snap_t, procs)))
}

enum LinearOutcome {
    Done(Vec<TopSnapshot>),
    /// Detected a backward timestamp jump inside a segment that started past offset 0; retry unbounded.
    RetryUnbounded,
}

fn linear_scan(segs: &mut [FileSeg], start: i64, end: i64, trust_bounds: bool) -> io::Result<LinearOutcome> {
    enum CurState {
        None,
        Keeping(TopSnapshot),
        Skipping(i64),
    }

    let mut snaps: Vec<TopSnapshot> = Vec::new();
    let mut stride: usize = 1;
    let mut snap_index: usize = 0;
    let mut cur_state = CurState::None;
    let mut last_skipped: Option<(usize, u64, i64)> = None;
    let mut line_buf: Vec<u8> = Vec::with_capacity(256);

    for (seg_idx, seg) in segs.iter_mut().enumerate() {
        let use_bounds = trust_bounds && seg.monotonic;
        let seek_off = if use_bounds { seg.start_off } else { 0 };
        let mut allow_early_exit = use_bounds && seg.has_trailing_out_of_range;
        let mut f = seg.open_file()?;
        if seek_off > 0 {
            f.seek(SeekFrom::Start(seek_off))?;
        }
        let mut reader = BufReader::with_capacity(SCAN_BUF_BYTES, f);
        let mut pos = seek_off;
        let mut prev_file_t: Option<i64> = None;

        loop {
            line_buf.clear();
            let line_off = pos;
            let n = reader.read_until(b'\n', &mut line_buf)?;
            if n == 0 {
                break;
            }
            pos += n as u64;
            let trimmed = trim_line_end(&line_buf);
            let Some((t, rest)) = parse_ts_prefix_rest(trimmed) else { continue };
            if t < start {
                continue;
            }
            if t >= end {
                if allow_early_exit && valid_rest(rest) {
                    break;
                }
                continue;
            }

            match &mut cur_state {
                CurState::Skipping(st) if *st == t => continue,
                CurState::Keeping(cur) if cur.t == t => {
                    if cur.procs.len() < MAX_ROWS_PER_SNAPSHOT
                        && let Some(p) = parse_tsv_after_ts(rest)
                    {
                        cur.procs.push(p);
                    }
                    continue;
                }
                _ => {}
            }

            // New timestamp: decide keep vs skip before mutating state so malformed lines are ignored cleanly.
            let pending_len = snaps.len() + usize::from(matches!(cur_state, CurState::Keeping(_)));
            let next_is_kept = snap_index.is_multiple_of(stride) && (pending_len < MAX_SNAPSHOTS || snap_index.is_multiple_of(stride.saturating_mul(2)));
            let first_proc = if next_is_kept {
                let Some(p) = parse_tsv_after_ts(rest) else { continue };
                Some(p)
            } else {
                if !valid_rest(rest) {
                    continue;
                }
                None
            };

            if use_bounds {
                if let Some(pt) = prev_file_t
                    && t < pt
                {
                    if seek_off > 0 {
                        return Ok(LinearOutcome::RetryUnbounded);
                    }
                    allow_early_exit = false;
                }
                prev_file_t = Some(t);
            }

            if let CurState::Keeping(prev) = std::mem::replace(&mut cur_state, CurState::None) {
                snaps.push(prev);
            }
            if snap_index.is_multiple_of(stride) && snaps.len() >= MAX_SNAPSHOTS {
                let mut kept = 0usize;
                for i in 0..snaps.len() {
                    if i.is_multiple_of(2) {
                        snaps.swap(kept, i);
                        kept += 1;
                    }
                }
                snaps.truncate(kept);
                stride = stride.saturating_mul(2);
            }
            if let Some(p) = first_proc {
                cur_state = CurState::Keeping(TopSnapshot::new(t, vec![p]));
                last_skipped = None;
            } else {
                cur_state = CurState::Skipping(t);
                last_skipped = Some((seg_idx, line_off, t));
            }
            snap_index += 1;
        }
    }

    if let CurState::Keeping(prev) = cur_state {
        snaps.push(prev);
    }
    if let Some((ls_seg, ls_off, ls_t)) = last_skipped
        && snaps.last().is_none_or(|s| s.t < ls_t)
        && let Some(ls) = read_snapshot_at_offset(segs, ls_seg, ls_off, ls_t, &mut line_buf)?
    {
        if snaps.len() < MAX_SNAPSHOTS {
            snaps.push(ls);
        } else if let Some(slot) = snaps.last_mut() {
            *slot = ls;
        }
    }
    Ok(LinearOutcome::Done(snaps))
}

/// Query snapshots in `[start, end)` from daily UTC TSV files in `dir`.
pub fn query_dir(dir: &Path, start: i64, end: i64) -> io::Result<Vec<TopSnapshot>> {
    if end <= start || !dir.is_dir() {
        return Ok(Vec::new());
    }
    let first_day = day_index(start);
    let last_day = day_index(end.saturating_sub(1));
    let span_days = last_day.saturating_sub(first_day).saturating_add(1).min(MAX_QUERY_DAYS);
    let start_day = last_day.saturating_sub(span_days).saturating_add(1);

    let mut scratch = Vec::with_capacity(PROBE_CHUNK_BYTES);
    let mut segs = prepare_segments(dir, start_day, last_day, start, end, &mut scratch)?;
    if segs.is_empty() {
        return Ok(Vec::new());
    }

    let full_unbounded_scan = |dir: &Path, start_day: i64, last_day: i64, start: i64, end: i64| -> io::Result<Vec<TopSnapshot>> {
        let mut full_segs = Vec::new();
        for d in start_day..=last_day {
            let path = dir.join(day_filename(d));
            let Ok(meta) = fs::metadata(&path) else { continue };
            let file_len = meta.len();
            if file_len > 0 {
                full_segs.push(FileSeg { path, file: None, start_off: 0, end_off: file_len, monotonic: false, has_trailing_out_of_range: false });
            }
        }
        match linear_scan(&mut full_segs, start, end, false)? {
            LinearOutcome::Done(snaps) => Ok(snaps),
            LinearOutcome::RetryUnbounded => unreachable!("unbounded scan never requests retry"),
        }
    };

    let total_bytes: u64 = segs.iter().map(|s| s.end_off.saturating_sub(s.start_off)).sum();
    match try_seek_sample(&mut segs, start, end, total_bytes, &mut scratch)? {
        SeekSampleOutcome::Done(snaps) => return Ok(snaps),
        SeekSampleOutcome::FallbackUnsorted => return full_unbounded_scan(dir, start_day, last_day, start, end),
        SeekSampleOutcome::FallbackLossless => {}
    }

    match linear_scan(&mut segs, start, end, true)? {
        LinearOutcome::Done(snaps) => Ok(snaps),
        LinearOutcome::RetryUnbounded => full_unbounded_scan(dir, start_day, last_day, start, end),
    }
}

/// Daemon-side store for recorded top-process snapshots.
pub struct Store {
    dir: Option<PathBuf>,
    retention: i64,
    budget: Option<u64>,
    mem_ring: VecDeque<TopSnapshot>,
    err_logged: bool,
    line_buf: String,
}

impl Store {
    /// Open a store backed by `dir` (daily TSV files) or an in-memory ring when `dir` is `None`.
    pub fn open(dir: Option<PathBuf>, retention: i64, budget: Option<u64>) -> Self {
        Self { dir, retention, budget, mem_ring: VecDeque::new(), err_logged: false, line_buf: String::with_capacity(512) }
    }

    /// Record one snapshot. Errors on disk write are logged once without failing the daemon tick.
    pub fn append(&mut self, snap: &TopSnapshot) {
        if snap.procs.is_empty() {
            return;
        }
        let Some(dir) = &self.dir else {
            if self.mem_ring.len() >= MEM_RING_CAP {
                self.mem_ring.pop_front();
            }
            self.mem_ring.push_back(snap.clone());
            return;
        };
        self.line_buf.clear();
        encode_snapshot_lines(snap, &mut self.line_buf);
        if self.line_buf.is_empty() {
            return;
        }
        let res = (|| -> io::Result<()> {
            sys::mkdirp(dir)?;
            let path = dir.join(day_filename(day_index(snap.t)));
            let mut f = sys::open_append(path)?;
            f.write_all(self.line_buf.as_bytes())?;
            Ok(())
        })();
        if let Err(e) = res
            && !self.err_logged
        {
            self.err_logged = true;
            elog!("top_procs store write failed: {e}");
        }
    }

    /// Query recorded snapshots in `[start, end)`.
    pub fn query(&self, start: i64, end: i64) -> Vec<TopSnapshot> {
        if end <= start {
            return Vec::new();
        }
        let Some(dir) = &self.dir else {
            return self.mem_ring.iter().filter(|s| s.t >= start && s.t < end).cloned().collect();
        };
        match query_dir(dir, start, end) {
            Ok(v) => v,
            Err(e) => {
                elog!("top_procs store read failed: {e}");
                Vec::new()
            }
        }
    }

    /// Prune expired or over-budget day files while always keeping today's file.
    pub fn prune(&mut self, now: i64) {
        let Some(dir) = &self.dir else { return };
        let Ok(rd) = fs::read_dir(dir) else { return };
        let today = day_index(now);
        let min_keep_day = if self.retention > 0 { day_index(now.saturating_sub(self.retention)) } else { today };

        let mut files: Vec<(i64, PathBuf, u64)> = Vec::new();
        for ent in rd.flatten() {
            let path = ent.path();
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else { continue };
            let Some(day) = parse_day_filename(fname) else { continue };
            if day < min_keep_day && day < today {
                let _ = fs::remove_file(&path);
                continue;
            }
            let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
            files.push((day, path, sz));
        }

        if let Some(limit) = self.budget {
            files.sort_by_key(|(day, _, _)| *day);
            let mut total: u64 = files.iter().map(|(_, _, sz)| *sz).sum();
            for (day, path, sz) in files {
                if total <= limit || day >= today {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    total = total.saturating_sub(sz);
                }
            }
        }
    }
}

/// Merge `incoming` snapshots into daily UTC TSV files under `dir`, skipping
/// timestamps already present in each day file so repeated collector pulls are
/// idempotent.
pub fn merge_snapshots(dir: &Path, incoming: &[TopSnapshot]) -> io::Result<()> {
    if incoming.is_empty() {
        return Ok(());
    }
    let mut by_day: std::collections::BTreeMap<i64, Vec<&TopSnapshot>> = std::collections::BTreeMap::new();
    for snap in incoming {
        if !snap.procs.is_empty() {
            by_day.entry(day_index(snap.t)).or_default().push(snap);
        }
    }
    if by_day.is_empty() {
        return Ok(());
    }
    sys::mkdirp(dir)?;
    let mut buf = String::with_capacity(1024);
    for (day, mut list) in by_day {
        list.sort_by_key(|s| s.t);
        let path = dir.join(day_filename(day));
        let mut seen = std::collections::HashSet::new();
        match File::open(&path) {
            Ok(f) => {
                let mut r = BufReader::with_capacity(SCAN_BUF_BYTES, f);
                let mut line = Vec::with_capacity(256);
                while r.read_until(b'\n', &mut line)? > 0 {
                    let trimmed = trim_line_end(&line);
                    let first = trimmed.split(|&b| b == b'\t').next().unwrap_or(&[]);
                    if let Some(ts) = parse_i64_ascii(first) {
                        seen.insert(ts);
                    }
                    line.clear();
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        buf.clear();
        for snap in list {
            if seen.insert(snap.t) {
                encode_snapshot_lines(snap, &mut buf);
            }
        }
        if !buf.is_empty() {
            let mut f = sys::open_append(path)?;
            f.write_all(buf.as_bytes())?;
        }
    }
    Ok(())
}

/// List daily UTC TSV files in `dir` as `(day_index, filename, size_bytes)`,
/// sorted oldest first.
#[cfg_attr(not(feature = "collector"), allow(dead_code))]
pub fn list_day_files(dir: &Path) -> Vec<(i64, String, u64)> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let Some(fname) = ent.file_name().into_string().ok() else { continue };
        let Some(day) = parse_day_filename(&fname) else { continue };
        let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
        out.push((day, fname, sz));
    }
    out.sort_unstable_by_key(|(day, _, _)| *day);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    #[test]
    fn disk_store_round_trips_across_midnight_and_prunes() {
        let dir = TmpDir::new("disk");
        let mut st = Store::open(Some(dir.0.clone()), 2 * 86400, Some(200));

        // Day 0, Day 1, and Day 3 (just before and after midnight).
        let day0_t = 1_799_884_700; // 2027-01-13 23:58:20 UTC? exact day index doesn't matter
        let d0 = day_index(day0_t);
        let t_old = d0 * 86400 + 60;
        let t_mid1 = (d0 + 2) * 86400 + 86340;
        let t_mid2 = (d0 + 3) * 86400 + 60;

        let p = TopProc::new(100, "postgres", "postgres")
            .with_cpu(42.5)
            .with_mem(256 << 20)
            .with_rd(10 << 10)
            .with_wr(20 << 10)
            .with_gpu(5.0)
            .with_gpu_mem(64 << 20);
        st.append(&TopSnapshot::new(t_old, vec![p.clone()]));
        st.append(&TopSnapshot::new(t_mid1, vec![p.clone()]));
        st.append(&TopSnapshot::new(t_mid2, vec![p]));

        // Query across midnight (d0+2 to d0+3).
        let got = st.query(t_mid1 - 10, t_mid2 + 10);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].t, t_mid1);
        assert_eq!(got[1].t, t_mid2);
        assert_eq!(got[0].procs[0].cpu, Some(42.5));
        assert_eq!(got[0].procs[0].mem, Some(256 << 20));
        assert_eq!(got[0].procs[0].rd, Some(10 << 10));
        assert_eq!(got[0].procs[0].wr, Some(20 << 10));
        assert_eq!(got[0].procs[0].gpu, Some(5.0));
        assert_eq!(got[0].procs[0].gpu_mem, Some(64 << 20));

        // Prune at t_mid2 + 100 with 2d retention and tiny 200B budget: removes d0 and d0+2, keeps today (d0+3).
        st.prune(t_mid2 + 100);
        assert!(!dir.0.join(day_filename(d0)).exists());
        assert!(dir.0.join(day_filename(d0 + 3)).exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let pdir = dir.0.join("nested");
            let mut pst = Store::open(Some(pdir.clone()), 7 * 86400, None);
            pst.append(&TopSnapshot::new(t_mid2, vec![TopProc::new(1, "u", "p").with_cpu(1.0)]));
            assert_eq!(fs::metadata(&pdir).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(fs::metadata(pdir.join(day_filename(d0 + 3))).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn memory_ring_caps_and_downsamples() {
        let mut st = Store::open(None, 3600, None);
        let p = TopProc::new(1, "root", "init").with_cpu(1.0);
        for i in 0..400 {
            st.append(&TopSnapshot::new(1_800_000_000 + i * 60, vec![p.clone()]));
        }
        let all = st.query(0, i64::MAX);
        assert_eq!(all.len(), MEM_RING_CAP);
        assert_eq!(all.first().unwrap().t, 1_800_000_000 + 40 * 60);

        // Streaming query_dir keeps working set <= MAX_SNAPSHOTS and retains first + last snapshot.
        let dir = TmpDir::new("streamcap");
        let mut dstore = Store::open(Some(dir.0.clone()), 7 * 86400, None);
        let t0 = 1_800_000_000;
        let total = MAX_SNAPSHOTS as i64 + 500;
        for i in 0..total {
            dstore.append(&TopSnapshot::new(t0 + i * 10, vec![p.clone()]));
        }
        let queried = dstore.query(t0, t0 + total * 10);
        assert!(queried.len() <= MAX_SNAPSHOTS, "len={}", queried.len());
        assert_eq!(queried.first().unwrap().t, t0);
        assert_eq!(queried.last().unwrap().t, t0 + (total - 1) * 10);
    }

    #[test]
    fn merge_snapshots_is_idempotent_and_prunes() {
        let dir = TmpDir::new("merge");
        let t0 = 1_800_000_000;
        let s1 = TopSnapshot::new(t0, vec![TopProc::new(10, "alice", "cargo").with_cpu(55.0)]);
        let s2 = TopSnapshot::new(t0 + 60, vec![TopProc::new(11, "alice", "rustc").with_cpu(95.0)]);
        let s3 = TopSnapshot::new(t0 + 3 * 86400, vec![TopProc::new(12, "alice", "python").with_cpu(40.0)]);
        merge_snapshots(&dir.0, &[s2.clone(), s1.clone()]).unwrap();
        // Repeat s1/s2 and add s3: must not duplicate s1 or s2
        merge_snapshots(&dir.0, &[s1, s2, s3]).unwrap();
        let got = query_dir(&dir.0, t0 - 1, t0 + 4 * 86400).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].t, t0);
        assert_eq!(got[1].t, t0 + 60);
        assert_eq!(got[2].t, t0 + 3 * 86400);

        // list_day_files reports both day files sorted oldest first with non-zero sizes
        let listed = list_day_files(&dir.0);
        assert_eq!(listed.len(), 2);
        assert!(listed[0].0 < listed[1].0);
        assert!(listed[0].2 > 0 && listed[1].2 > 0);
    }

    /// Naive full-scan reference implementation (original algorithm, skipping invalid UTF-8 lines)
    /// used to verify exact output parity of the fast seek/skip paths.
    fn reference_query_dir(dir: &Path, start: i64, end: i64) -> Vec<TopSnapshot> {
        if end <= start || !dir.is_dir() {
            return Vec::new();
        }
        let first_day = day_index(start);
        let last_day = day_index(end.saturating_sub(1));
        let span_days = last_day.saturating_sub(first_day).saturating_add(1).min(MAX_QUERY_DAYS);
        let start_day = last_day.saturating_sub(span_days).saturating_add(1);

        let mut snaps: Vec<TopSnapshot> = Vec::new();
        let mut stride: usize = 1;
        let mut snap_index: usize = 0;
        let mut cur_snap: Option<TopSnapshot> = None;
        let mut last_snap: Option<TopSnapshot> = None;

        let flush = |snap: TopSnapshot, snaps: &mut Vec<TopSnapshot>, last_snap: &mut Option<TopSnapshot>, stride: &mut usize, snap_index: &mut usize| {
            *last_snap = Some(snap.clone());
            if (*snap_index).is_multiple_of(*stride) {
                if snaps.len() >= MAX_SNAPSHOTS {
                    let mut kept = 0usize;
                    for i in 0..snaps.len() {
                        if i.is_multiple_of(2) {
                            snaps.swap(kept, i);
                            kept += 1;
                        }
                    }
                    snaps.truncate(kept);
                    *stride = stride.saturating_mul(2);
                }
                if (*snap_index).is_multiple_of(*stride) {
                    snaps.push(snap);
                }
            }
            *snap_index += 1;
        };

        for d in start_day..=last_day {
            let p = dir.join(day_filename(d));
            let Ok(f) = File::open(&p) else { continue };
            let mut reader = BufReader::new(f);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                if reader.read_until(b'\n', &mut raw).unwrap() == 0 {
                    break;
                }
                let trimmed = trim_line_end(&raw);
                let Some((t, rest)) = parse_ts_prefix_rest(trimmed) else { continue };
                let Some(proc) = parse_tsv_after_ts(rest) else { continue };
                if t < start || t >= end {
                    continue;
                }
                if let Some(cur) = cur_snap.as_mut()
                    && cur.t == t
                {
                    if cur.procs.len() < MAX_ROWS_PER_SNAPSHOT {
                        cur.procs.push(proc);
                    }
                } else {
                    if let Some(prev) = cur_snap.take() {
                        flush(prev, &mut snaps, &mut last_snap, &mut stride, &mut snap_index);
                    }
                    cur_snap = Some(TopSnapshot::new(t, vec![proc]));
                }
            }
        }
        if let Some(prev) = cur_snap.take() {
            flush(prev, &mut snaps, &mut last_snap, &mut stride, &mut snap_index);
        }
        if let Some(ls) = last_snap
            && snaps.last().is_none_or(|s| s.t < ls.t)
        {
            if snaps.len() < MAX_SNAPSHOTS {
                snaps.push(ls);
            } else if let Some(slot) = snaps.last_mut() {
                *slot = ls;
            }
        }
        snaps
    }

    fn write_day_snaps(dir: &Path, day: i64, snaps: &[TopSnapshot]) {
        let mut buf = String::new();
        for s in snaps {
            encode_snapshot_lines(s, &mut buf);
        }
        fs::write(dir.join(day_filename(day)), buf.as_bytes()).unwrap();
    }

    fn make_snap(t: i64, rows: usize) -> TopSnapshot {
        let mut procs = Vec::with_capacity(rows);
        for r in 0..rows {
            procs.push(
                TopProc::new((r as i32) + 100, "worker", &format!("proc_{r:02}"))
                    .with_cpu((rows - r) as f32 * 3.5)
                    .with_mem(((r as u64) + 1) << 20)
                    .with_rd(((r as u64) + 1) << 10),
            );
        }
        TopSnapshot::new(t, procs)
    }

    #[test]
    fn narrow_at_query_matches_reference_in_large_day_file() {
        let dir = TmpDir::new("narrow_bsearch");
        let day = 20_800i64;
        let base = day * 86400;
        // 1,500 snapshots * 8 rows (~700 KiB >> BSEARCH_MIN_BYTES) across 15,000 seconds.
        let all: Vec<TopSnapshot> = (0..1500).map(|i| make_snap(base + i * 10, 8)).collect();
        write_day_snaps(&dir.0, day, &all);

        for (start, end) in [
            (base + 5000, base + 7000),   // middle window
            (base + 20, base + 300),      // near start
            (base + 14500, base + 15000), // near end
            (base + 7770, base + 7771),   // exact single snapshot
            (base - 100, base),           // completely before file
            (base + 20000, base + 25000), // completely after file
        ] {
            let got = query_dir(&dir.0, start, end).unwrap();
            let want = reference_query_dir(&dir.0, start, end);
            assert_eq!(got, want, "mismatch for [{start}, {end})");
        }
    }

    #[test]
    fn linear_scan_downsampling_matches_reference_exactly() {
        let dir = TmpDir::new("linear_stride");
        let day = 20_801i64;
        let base = day * 86400;
        // 2,750 snapshots * 4 rows (~650 KiB: > BSEARCH_MIN_BYTES, <= SEEK_SAMPLE_MIN_BYTES)
        // exercises stride doubling (1 -> 2), zero-alloc skipping, and last_skipped recovery.
        let total = MAX_SNAPSHOTS as i64 + 702;
        let all: Vec<TopSnapshot> = (0..total).map(|i| make_snap(base + i * 10, 4)).collect();
        write_day_snaps(&dir.0, day, &all);

        let start = base + 50;
        let end = base + (total - 3) * 10;
        let got = query_dir(&dir.0, start, end).unwrap();
        let want = reference_query_dir(&dir.0, start, end);
        assert_eq!(got, want);
        assert_eq!(got.first().unwrap().t, start);
        assert_eq!(got.last().unwrap().t, end - 10);
    }

    #[test]
    fn lossless_boundary_over_seek_threshold_returns_every_snapshot() {
        let dir = TmpDir::new("pigeonhole_lossless");
        let day = 20_802i64;
        let base = day * 86400;
        // Exactly MAX_SNAPSHOTS (2,048) snapshots * 32 rows (~4.6 MiB > SEEK_SAMPLE_MIN_BYTES).
        // Pigeonhole check MUST prove we cannot safely seek-sample and fall back to exact lossless scan.
        let mut buf = String::with_capacity(5 * 1024 * 1024);
        for i in 0..MAX_SNAPSHOTS as i64 {
            let t = base + i * 10;
            for r in 0..MAX_ROWS_PER_SNAPSHOT {
                let _ = writeln!(buf, "{t}\t{}\tuser_name_padded\tprocess_name_padded_{r:02}\t125\t64\t10\t20\t-\t-", r + 1);
            }
        }
        assert!(buf.len() as u64 > SEEK_SAMPLE_MIN_BYTES, "fixture must exceed SEEK_SAMPLE_MIN_BYTES (got {} B)", buf.len());
        fs::write(dir.0.join(day_filename(day)), buf.as_bytes()).unwrap();

        let got = query_dir(&dir.0, base, base + (MAX_SNAPSHOTS as i64) * 10).unwrap();
        assert_eq!(got.len(), MAX_SNAPSHOTS, "must be 100% lossless at exact MAX_SNAPSHOTS boundary");
        assert_eq!(got[0].t, base);
        assert_eq!(got[MAX_SNAPSHOTS - 1].t, base + (MAX_SNAPSHOTS as i64 - 1) * 10);
        assert!(got.iter().all(|s| s.procs.len() == MAX_ROWS_PER_SNAPSHOT));
    }

    #[test]
    fn massive_multiday_seek_sample_preserves_bounds_completeness_and_small_tail_day() {
        let dir = TmpDir::new("multiday_seek");
        let d0 = 20_810i64;
        // 5 full days (1,000 snaps/day * 16 rows ≈ 4.6 MiB) + 1 tiny final day (3 snaps < 32 KiB, like 00:02 UTC).
        let rows = 16usize;
        for d_off in 0..5i64 {
            let day = d0 + d_off;
            let base = day * 86400;
            let mut buf = String::with_capacity(1024 * 1024);
            for i in 0..1000i64 {
                let t = base + i * 60;
                for r in 0..rows {
                    let _ = writeln!(buf, "{t}\t{}\tuser_padded\tproc_padded_{r:02}\t{}\t128\t4\t8\t-\t-", r + 10, (rows - r) * 10);
                }
            }
            fs::write(dir.0.join(day_filename(day)), buf.as_bytes()).unwrap();
        }
        // Tiny 6th day (< BSEARCH_MIN_BYTES) with 3 snapshots.
        let tail_day = d0 + 5;
        let tail_base = tail_day * 86400;
        let tail_snaps = vec![make_snap(tail_base + 60, rows), make_snap(tail_base + 120, rows), make_snap(tail_base + 180, rows)];
        write_day_snaps(&dir.0, tail_day, &tail_snaps);

        // Full range from middle of day 0 through end of tiny tail day.
        let start = d0 * 86400 + 600;
        let end = tail_base + 240;
        let got = query_dir(&dir.0, start, end).unwrap();
        assert_eq!(got.len(), MAX_SNAPSHOTS);
        assert_eq!(got.first().unwrap().t, start);
        assert_eq!(got.last().unwrap().t, tail_base + 180);
        for w in got.windows(2) {
            assert!(w[0].t < w[1].t, "timestamps must be strictly increasing: {} vs {}", w[0].t, w[1].t);
        }
        for s in &got {
            assert!(s.t >= start && s.t < end);
            assert_eq!(s.procs.len(), rows, "snapshot at t={} must have all {rows} rows (no partial mid-seek snapshot)", s.t);
            // Row 0 must be the first row written (pid 10 for full days, pid 100 for tail day).
            assert!(s.procs[0].pid == 10 || s.procs[0].pid == 100, "unexpected first row pid={}", s.procs[0].pid);
        }
    }

    #[test]
    fn unsorted_large_files_fall_back_without_data_loss() {
        // Case A: completely reversed large (> 32 KiB) file.
        let dir_rev = TmpDir::new("unsorted_rev");
        let day = 20_820i64;
        let base = day * 86400;
        let rev: Vec<TopSnapshot> = (0..400).rev().map(|i| make_snap(base + i * 60, 4)).collect();
        write_day_snaps(&dir_rev.0, day, &rev);
        let got = query_dir(&dir_rev.0, base + 6000, base + 12000).unwrap();
        let want = reference_query_dir(&dir_rev.0, base + 6000, base + 12000);
        assert_eq!(got, want);

        // Case B: passes first <= mid <= last probe, but has a hidden backward jump inside the queried window.
        let dir_adv = TmpDir::new("unsorted_hidden");
        let mut snaps = Vec::new();
        for i in 0..200i64 {
            snaps.push(make_snap(base + i * 60, 4));
        }
        // Hidden backward jump back into [base+1000, base+3000) after passing mid!
        for i in 200..300i64 {
            snaps.push(make_snap(base + i * 60, 4));
        }
        snaps.push(make_snap(base + 1500, 4));
        for i in 300..400i64 {
            snaps.push(make_snap(base + i * 60, 4));
        }
        write_day_snaps(&dir_adv.0, day, &snaps);
        let got = query_dir(&dir_adv.0, base + 1000, base + 20000).unwrap();
        let want = reference_query_dir(&dir_adv.0, base + 1000, base + 20000);
        assert_eq!(got, want);

        // Case C: multi-day > SEEK_SAMPLE_MIN_BYTES where an intermediate day file is reversed,
        // triggering `SeekSampleOutcome::FallbackUnsorted` -> full unbounded linear scan.
        let dir_multi = TmpDir::new("unsorted_multiday_seek");
        let d0 = 20_825i64;
        for d_off in 0..5i64 {
            let d = d0 + d_off;
            let b = d * 86400;
            let mut buf = String::with_capacity(1024 * 1024);
            let iter: Box<dyn Iterator<Item = i64>> = if d_off == 2 { Box::new((0..1000i64).rev()) } else { Box::new(0..1000i64) };
            for i in iter {
                let t = b + i * 60;
                for r in 0..16usize {
                    let _ = writeln!(buf, "{t}\t{}\tuser_padded\tproc_padded_{r:02}\t50\t64\t1\t2\t-\t-", r + 1);
                }
            }
            fs::write(dir_multi.0.join(day_filename(d)), buf.as_bytes()).unwrap();
        }
        let start = d0 * 86400;
        let end = (d0 + 5) * 86400;
        let got = query_dir(&dir_multi.0, start, end).unwrap();
        let want = reference_query_dir(&dir_multi.0, start, end);
        assert_eq!(got, want);
    }

    #[test]
    fn ascii_int_parsers_match_std_edge_cases() {
        for s in [
            "0", "-0", "+0", "42", "+42", "-42", "9223372036854775807", "-9223372036854775808", "9223372036854775808", "-9223372036854775809", "", "+", "-",
            "12a", " 1",
        ] {
            assert_eq!(parse_i64_ascii(s.as_bytes()), s.parse::<i64>().ok(), "i64 mismatch for {s:?}");
            assert_eq!(parse_u64_ascii(s.as_bytes()), s.parse::<u64>().ok(), "u64 mismatch for {s:?}");
            assert_eq!(parse_i32_ascii(s.as_bytes()), s.parse::<i32>().ok(), "i32 mismatch for {s:?}");
        }
    }

    #[test]
    fn handles_malformed_utf8_empty_files_crlf_and_huge_lines() {
        let dir = TmpDir::new("bad_inputs");
        let d0 = 20_830i64;
        let base = d0 * 86400;

        // Day 0: huge 80 KiB garbage line + invalid UTF-8 + truncated rows + CRLF + missing final newline.
        let mut raw = Vec::new();
        raw.extend_from_slice(&vec![b'X'; 80 * 1024]);
        raw.push(b'\n');
        raw.extend_from_slice(format!("{}\t1\talice\tapp1\t50\t10\t-\t-\t-\t-\r\n", base + 60).as_bytes());
        raw.extend_from_slice(format!("{}\t2\t", base + 60).as_bytes());
        raw.extend_from_slice(&[0xff, 0xfe]);
        raw.extend_from_slice(b"\tbadutf8\t10\t10\t-\t-\t-\t-\n");
        raw.extend_from_slice(format!("{}\tnotapid\tu\tn\t1\t2\t3\t4\t5\t6\n", base + 120).as_bytes());
        raw.extend_from_slice(format!("{}\tshort\tcols\n", base + 120).as_bytes());
        raw.extend_from_slice(b"999999999999999999999\t3\tu\tn\t1\t2\t3\t4\t5\t6\n");
        raw.extend_from_slice(format!("{}\t4\tbob\tapp2\t80\t20\t1\t2\t3\t4", base + 180).as_bytes());
        fs::write(dir.0.join(day_filename(d0)), &raw).unwrap();

        // Day 1: completely empty 0-byte file.
        fs::write(dir.0.join(day_filename(d0 + 1)), b"").unwrap();

        // Day 2: normal valid snapshot.
        let base2 = (d0 + 2) * 86400;
        write_day_snaps(&dir.0, d0 + 2, &[make_snap(base2 + 30, 2)]);

        let got = query_dir(&dir.0, base, base2 + 600).unwrap();
        let want = reference_query_dir(&dir.0, base, base2 + 600);
        assert_eq!(got, want);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].t, base + 60);
        assert_eq!(got[0].procs.len(), 1);
        assert_eq!(got[1].t, base + 180);
        assert_eq!(got[1].procs[0].name, "app2");
        assert_eq!(got[2].t, base2 + 30);
    }
}
