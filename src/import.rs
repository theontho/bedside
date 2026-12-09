//! `bedside import-host-telemetry DIR`: import the archives of the older
//! Python host-telemetry collector (DIR = its state directory with raw/, 1m/
//! and 15m/ holding YYYY-MM-DD.htz (xz) and .csv files).
//!
//! - raw rows become raw chunks (when within raw retention) and are rolled up
//!   into the 1m and 15m tiers exactly as live data would be;
//! - for days without raw files, 1m archives are merged into the 1m and 15m
//!   tiers, and 15m archives into the 15m tier (min is unknown there and is
//!   stored as the average);
//! - hours that already have a raw chunk, and the current hour, are skipped,
//!   so existing data always wins. The daemon must not be running (the data
//!   directory lock is taken).
//!
//! Metric names are mapped to bedside names (see `map_name`); unknown metrics
//! are kept under an `ht.` prefix.
use crate::codec::{Corrupt, MISSING, Scratch};
use crate::config::Config;
use crate::store::{self, BucketSeries, ChunkWriter, Kind, RawSeries, Tier};
use crate::{elog, sys};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;

struct Segment {
    specs: Vec<String>,
    /// column-major; cols[0] holds the timestamps
    cols: Vec<Vec<i64>>,
}

impl Segment {
    fn rows(&self) -> usize {
        self.cols.first().map_or(0, Vec::len)
    }
}

#[derive(Default)]
struct Table {
    host: String,
    segments: Vec<Segment>,
}

fn spec_name(spec: &str) -> &str {
    spec.split('/').next().unwrap_or(spec)
}

fn spec_scale(spec: &str) -> u32 {
    // "x/0" would write chunks with scale 0
    spec.split_once('/').and_then(|(_, s)| s.parse().ok()).unwrap_or(1).max(1)
}

/// Timestamps an archive may hold: 1970 to about 2514. Others cannot be
/// real, and the hour and bucket loops over them would overflow or not end.
const MAX_IMPORT_TIME: i64 = 1 << 34;

/// Parse decompressed .htz text or live .csv text.
/// An integer as Zig's std.fmt.parseInt(T, s, 10) reads it, with its error
/// names (shown by `import-host-telemetry`): an optional sign, digits, and
/// underscores between digits.
fn zig_int(s: &str, lo: i128, hi: i128) -> io::Result<i128> {
    let bad = |name: &str| io::Error::new(io::ErrorKind::InvalidData, name.to_string());
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let d = digits.as_bytes();
    if d.is_empty() || d[0] == b'_' || d[d.len() - 1] == b'_' {
        return Err(bad("InvalidCharacter"));
    }
    let mut v: i128 = 0;
    for &c in d {
        if c == b'_' {
            continue;
        }
        if !c.is_ascii_digit() {
            return Err(bad("InvalidCharacter"));
        }
        let k = i128::from(c - b'0');
        v = v * 10 + if neg { -k } else { k };
        // the first digit out of range is an Overflow, before any later
        // invalid character (Zig's order)
        if v < lo || v > hi {
            return Err(bad("Overflow"));
        }
    }
    Ok(v)
}

/// Fast path for parsing an `i64` with Zig's rules (optional sign, digits,
/// underscores between digits). Falls back to `zig_int` on edge cases so error
/// precedence (Overflow vs InvalidCharacter) stays identical.
#[inline]
fn zig_i64(s: &str) -> io::Result<i64> {
    let b = s.as_bytes();
    if !b.is_empty() && b.len() <= 18 {
        let (neg, start) = match b[0] {
            b'-' => (true, 1usize),
            b'+' => (false, 1usize),
            _ => (false, 0usize),
        };
        if start < b.len() {
            let mut v = 0i64;
            let mut ok = true;
            for &c in &b[start..] {
                if c.is_ascii_digit() {
                    v = v * 10 + (c - b'0') as i64;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Ok(if neg { -v } else { v });
            }
        }
    }
    zig_int(s, i64::MIN.into(), i64::MAX.into()).map(|v| v as i64)
}

fn parse_table(text: &str, archive: bool) -> io::Result<Table> {
    let mut t = Table::default();
    let mut lines = text.split('\n');
    let mut row_buf = [0i64; 512];
    while let Some(line) = lines.next() {
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if line.starts_with("#ht1") {
                if let Some(h) = line.split(' ').find_map(|w| w.strip_prefix("host=")) {
                    t.host = h.to_string();
                }
            } else if let Some(rest) = line.strip_prefix("#cols ") {
                let specs: Vec<String> = rest.split(',').map(String::from).collect();
                let mut cols = vec![Vec::new(); specs.len()];
                if archive {
                    let rl = lines.next().and_then(|l| l.strip_prefix("#rows ")).ok_or(Corrupt)?;
                    let nrows = zig_int(rl.trim_matches([' ', '\r']), 0, usize::MAX as i128)? as usize;
                    for col in &mut cols {
                        let cl = lines.next().ok_or(Corrupt)?;
                        *col = Vec::with_capacity(nrows);
                        if nrows > 0 {
                            let mut prev = 0i64;
                            for field in cl.split(',') {
                                if col.len() >= nrows {
                                    return Err(Corrupt.into());
                                }
                                if field.is_empty() {
                                    col.push(MISSING);
                                } else {
                                    let d = zig_i64(field)?;
                                    prev = prev.checked_add(d).ok_or(Corrupt)?;
                                    col.push(prev);
                                }
                            }
                        }
                        if col.len() != nrows {
                            return Err(Corrupt.into());
                        }
                    }
                }
                t.segments.push(Segment { specs, cols });
            }
            continue;
        }
        if archive {
            continue;
        }
        // live CSV row; a torn last line has the wrong field count
        let Some(seg) = t.segments.last_mut() else { continue };
        let ncols = seg.specs.len();
        if ncols == 0 || ncols > 512 {
            continue;
        }
        let mut count = 0usize;
        let mut ok = true;
        for f in line.split(',') {
            if count >= ncols {
                ok = false;
                break;
            }
            if f.is_empty() {
                row_buf[count] = MISSING;
            } else if let Ok(v) = zig_i64(f) {
                row_buf[count] = v;
            } else {
                ok = false;
                break;
            }
            count += 1;
        }
        if !ok || count != ncols || row_buf[0] == MISSING {
            continue;
        }
        for (col, &v) in seg.cols.iter_mut().zip(&row_buf[..ncols]) {
            col.push(v);
        }
    }
    for sg in &t.segments {
        if let Some(ts) = sg.cols.first()
            && ts.iter().any(|&t| !(0..MAX_IMPORT_TIME).contains(&t))
        {
            return Err(Corrupt.into());
        }
    }
    Ok(t)
}

#[derive(Clone, Debug)]
struct Target {
    name: Cow<'static, str>,
    /// 0 = keep the source scale
    scale: u32,
    mul: f64,
}

fn target(name: impl Into<Cow<'static, str>>, scale: u32) -> Option<Target> {
    Some(Target { name: name.into(), scale, mul: 1.0 })
}

/// host-telemetry metric -> bedside series (None = drop). Columns bedside
/// has no series for keep their name under `ht.`.
fn map_name(name: &str) -> Option<Target> {
    const FIXED: [(&str, &str, u32); 31] = [
        ("cpu", "cpu", 10),
        ("usr", "cpu.usr", 1),
        ("sys", "cpu.sys", 1),
        ("iow", "cpu.iow", 1),
        ("nic", "cpu.nice", 1),
        ("load1", "load1", 100),
        ("run", "procs.run", 1),
        ("blk", "procs.blk", 1),
        ("forks", "forks", 1),
        ("mused", "mem.used", 1),
        ("mavail", "mem.avail", 1),
        ("mcache", "mem.cache", 1),
        ("swap", "swap.used", 1),
        ("zorig", "zram.orig", 1),
        ("zmem", "zram.mem", 1),
        ("arc", "arc.size", 1),
        ("therm", "thermal", 1),
        ("batt", "batt", 1),
        ("ac", "ac", 1),
        ("procs", "procs", 1),
        ("cmax", "cpu.max", 10),
        ("cbusy", "cpu.nbusy", 1),
        ("swin", "swap.in", 1),
        ("swout", "swap.out", 1),
        ("majflt", "majflt", 1),
        // macOS: page-ins are bedside' majflt there
        ("pgin", "majflt", 1),
        ("mwired", "mem.wired", 1),
        ("mcomp", "mem.comp", 1),
        ("mcsrc", "mem.comp.orig", 1),
        ("mpress", "mem.press", 1),
        ("dcmp", "mem.dcmp", 1),
    ];
    if let Some(&(_, to, scale)) = FIXED.iter().find(|f| f.0 == name) {
        return target(to, scale);
    }
    // exact stall time (ms per s); map_targets adds psi.* (% of time) too
    if let Some((base, full)) = stall_parts(name) {
        return target(format!("stall.{base}{full}"), 1);
    }
    if name.starts_with("psi.") {
        return None; // avg10 windows: bedside keeps exact totals
    }
    let owned = || Cow::Owned(name.to_string());
    if name.starts_with("ag.") || name.starts_with("t.") || name.starts_with("n.") || (name.starts_with("d.") && !name.ends_with(".io")) {
        return target(owned(), 1);
    }
    // battery power, + into / - out of the battery, as bedside' batt.w
    if name == "p.batt" {
        return target("batt.w", 10);
    }
    // macOS disks: reads and writes together (iostat does not split them)
    if name.starts_with("d.") && name.ends_with(".io") {
        return target(owned(), 1);
    }
    if name.starts_with("p.") {
        return target(owned(), 10);
    }
    let b = name.as_bytes();
    if b.len() > 3 && b[0] == b'g' && b[1].is_ascii_digit() {
        return target(owned(), if name.ends_with(".pw") { 10 } else { 1 });
    }
    target(format!("ht.{name}"), 0)
}

/// `st.io` -> ("io", ""), `st.memf` -> ("mem", ".f").
fn stall_parts(name: &str) -> Option<(&str, &'static str)> {
    let rest = name.strip_prefix("st.")?;
    Some(match rest.strip_suffix('f') {
        Some(b) => (b, ".f"),
        None => (rest, ""),
    })
}

/// Every bedside series a host-telemetry column feeds: the stall columns
/// fill both `stall.*` (ms/s) and `psi.*` (% of time), as the daemon records.
fn map_targets(name: &str) -> Vec<Target> {
    let mut out: Vec<Target> = map_name(name).into_iter().collect();
    if let Some((base, full)) = stall_parts(name) {
        out.push(Target { name: format!("psi.{base}{full}").into(), scale: 1, mul: 0.1 });
    }
    out
}

fn convert(v: i64, from_scale: u32, tgt: &Target) -> i64 {
    let scale = if tgt.scale == 0 { from_scale } else { tgt.scale };
    if scale == from_scale && tgt.mul == 1.0 {
        return v;
    }
    let real = v as f64 / from_scale.max(1) as f64 * tgt.mul;
    // `as` saturates; the Zig version's @intFromFloat would trap on absurd values
    (real * scale as f64).round() as i64
}

#[derive(Default)]
struct Stats {
    hours: usize,
    skipped: usize,
    raw_chunks: usize,
    buckets_files: usize,
    rows: usize,
}

struct Mapped {
    tgt: Target,
    from_scale: u32,
}

impl Mapped {
    fn scale(&self) -> u32 {
        if self.tgt.scale == 0 { self.from_scale } else { self.tgt.scale }
    }
}

/// (column index, target) for every mapped column of a segment.
fn map_segment(sg: &Segment) -> Vec<(usize, Mapped)> {
    let mut out = Vec::new();
    for (i, sp) in sg.specs.iter().enumerate() {
        let name = spec_name(sp);
        if i == 0 || name == "n" || name.ends_with("~max") {
            continue;
        }
        for tgt in map_targets(name) {
            out.push((i, Mapped { tgt, from_scale: spec_scale(sp) }));
        }
    }
    out
}

/// The first xz stream of `blob`, decompressed, as the Zig twin's xzText:
/// the container is walked here (LZMA2 data decoded by `lzma2_decode`) and
/// everything is verified:
/// - each block header's CRC32, its reserved flag bits, and the sizes it
///   declares;
/// - each block's check (CRC32, CRC64 or SHA-256 of its uncompressed data);
/// - the index: one record per block whose unpadded and uncompressed sizes
///   match the blocks read, zero padding, CRC32;
/// - the footer: CRC32, backward size, the header's stream flags, "YZ".
///
/// Bytes after the footer are ignored. Errors are
/// named as Zig's: EndOfStream, NotXzStream or WrongChecksum for the 12-byte
/// stream header, ReadFailed for anything after it.
fn xz_text(blob: &[u8]) -> io::Result<String> {
    let err = |name: &str| io::Error::new(io::ErrorKind::InvalidData, name.to_string());
    if blob.len() < 6 {
        return Err(err("EndOfStream"));
    }
    if blob[..6] != [0xFD, b'7', b'z', b'X', b'Z', 0x00] {
        return Err(err("NotXzStream"));
    }
    if blob.len() < 12 {
        return Err(err("EndOfStream"));
    }
    if crate::codec::crc32(&blob[6..8]) != u32::from_le_bytes(blob[8..12].try_into().unwrap()) {
        return Err(err("WrongChecksum"));
    }
    let out = xz_body(blob).ok_or_else(|| err("ReadFailed"))?;
    Ok(text_of(out))
}

/// Archive or CSV bytes as text. Zig parses bytes: invalid UTF-8 (stored
/// garbage before the header, say) only fails the lines it is on, so it is
/// replaced rather than rejecting the whole file.
fn text_of(b: Vec<u8>) -> String {
    match String::from_utf8(b) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// `n` bytes from the front of `r`, or None when it is shorter.
fn take<'a>(r: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if r.len() < n {
        return None;
    }
    let (a, b) = r.split_at(n);
    *r = b;
    Some(a)
}

/// An xz multibyte integer, read as Zig's takeLeb128(u64) does (LEB128,
/// at most 64 bits; a longer encoding is an error).
fn take_varint(r: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for i in 0..10 {
        let b = *take(r, 1)?.first()?;
        if i == 9 && b & 0x7e != 0 {
            return None;
        }
        v |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

fn xz_body(blob: &[u8]) -> Option<Vec<u8>> {
    // stream flags: a zero byte, then the check type in the low 4 bits
    if blob[6] != 0 || blob[7] & 0xf0 != 0 {
        return None;
    }
    let check = blob[7];
    let check_len = match check {
        0x00 => 0,
        0x01 => 4,
        0x04 => 8,
        0x0a => 32,
        _ => return None,
    };
    let mut r = &blob[12..];
    let mut out = Vec::new();
    // per block: unpadded size (header + data + check), uncompressed size
    let mut records: Vec<(u64, u64)> = Vec::new();
    loop {
        let first = *r.first()?;
        if first == 0 {
            break; // the index
        }
        let hsize = (first as usize + 1) * 4;
        let hdr = take(&mut r, hsize)?;
        if crate::codec::crc32(&hdr[..hsize - 4]) != u32::from_le_bytes(hdr[hsize - 4..].try_into().ok()?) {
            return None;
        }
        let mut hr = &hdr[2..hsize - 4];
        let flags = hdr[1];
        if flags & 0x3c != 0 || flags & 0x03 != 0 {
            return None; // reserved bits; more than one filter
        }
        let packed_size = if flags & 0x40 != 0 { Some(take_varint(&mut hr)?) } else { None };
        let unpacked_size = if flags & 0x80 != 0 { Some(take_varint(&mut hr)?) } else { None };
        if take_varint(&mut hr)? != 0x21 || take_varint(&mut hr)? != 1 {
            return None; // LZMA2 only, one property byte
        }
        take(&mut hr, 1)?; // dictionary size (the decoder grows as needed)
        if hr.iter().any(|&b| b != 0) {
            return None;
        }
        let before = out.len();
        let packed_n = lzma2_decode(&mut r, &mut out)?;
        let data = &out[before..];
        if packed_size.is_some_and(|n| n != packed_n as u64) || unpacked_size.is_some_and(|n| n != data.len() as u64) {
            return None;
        }
        let pad = (4 - (hsize + packed_n) % 4) % 4;
        if take(&mut r, pad)?.iter().any(|&b| b != 0) {
            return None;
        }
        let want = take(&mut r, check_len)?;
        let ok = match check {
            0x00 => true,
            0x01 => crate::codec::crc32(data).to_le_bytes() == want,
            0x04 => crc64(data).to_le_bytes() == want,
            _ => sha256(data) == want,
        };
        if !ok {
            return None;
        }
        records.push(((hsize + packed_n + check_len) as u64, data.len() as u64));
    }
    // index
    let istart = blob.len() - r.len();
    take(&mut r, 1)?;
    if take_varint(&mut r)? != records.len() as u64 {
        return None;
    }
    for &(unpadded, size) in &records {
        if take_varint(&mut r)? != unpadded || take_varint(&mut r)? != size {
            return None;
        }
    }
    let pad = (4 - (blob.len() - r.len() - istart) % 4) % 4;
    if take(&mut r, pad)?.iter().any(|&b| b != 0) {
        return None;
    }
    let iend = blob.len() - r.len();
    if crate::codec::crc32(&blob[istart..iend]).to_le_bytes() != *take(&mut r, 4)? {
        return None;
    }
    // footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
    let foot = take(&mut r, 12)?;
    if crate::codec::crc32(&foot[4..10]).to_le_bytes() != foot[..4] {
        return None;
    }
    if (u64::from(u32::from_le_bytes(foot[4..8].try_into().ok()?)) + 1) * 4 != (iend - istart + 4) as u64 {
        return None;
    }
    if foot[8..10] != blob[6..8] || &foot[10..12] != b"YZ" {
        return None;
    }
    Some(out)
}

/// The LZMA2 data of one block, appended to `out`; returns the compressed
/// bytes read, or None when the data is corrupt or cut. The decoder of the
/// Zig twin (std.compress.lzma2 on std's LZMA decoder) with its rules:
/// control bytes 0 (end), 1/2 (uncompressed chunk, 1 with a dictionary
/// reset), 0x80.. (LZMA chunk with a state/props/dictionary reset level);
/// properties below 225 with lc + lp <= 4; the range coder's first byte is
/// 0; a chunk must produce exactly its unpacked size and read exactly its
/// packed size; distances stay inside what was written since the last
/// dictionary reset; an end marker inside a chunk is an error. And the check
/// Zig added (liblzma's rc_is_finished): at the end of each LZMA chunk the
/// range coder's code must be 0, else a chunk whose last bytes were damaged
/// but decode to the same bytes would pass.
fn lzma2_decode(r: &mut &[u8], out: &mut Vec<u8>) -> Option<usize> {
    let start_len = r.len();
    let mut dict: Vec<u8> = Vec::new();
    let mut lz = Lzma::new();
    loop {
        let status = take(r, 1)?[0];
        match status {
            0 => break,
            1 | 2 => {
                let h = take(r, 2)?;
                let size = (usize::from(h[0]) << 8 | usize::from(h[1])) + 1;
                if status == 1 {
                    out.extend_from_slice(&dict);
                    dict.clear();
                }
                dict.extend_from_slice(take(r, size)?);
            }
            0x80.. => {
                let h = take(r, 4)?;
                let unpacked = ((usize::from(status & 0x1f) << 16) | (usize::from(h[0]) << 8 | usize::from(h[1]))) + 1;
                let packed = (usize::from(h[2]) << 8 | usize::from(h[3])) + 1;
                let reset = (status >> 5) & 3; // 0 none, 1 state, 2 state+props, 3 all
                if reset == 3 {
                    out.extend_from_slice(&dict);
                    dict.clear();
                }
                if reset >= 1 {
                    let mut props = lz.props;
                    if reset >= 2 {
                        let mut b = take(r, 1)?[0];
                        if b >= 225 {
                            return None;
                        }
                        let lc = u32::from(b % 9);
                        b /= 9;
                        let lp = u32::from(b % 5);
                        b /= 5;
                        if lc + lp > 4 {
                            return None;
                        }
                        props = (lc, lp, u32::from(b));
                    }
                    lz.reset(props);
                }
                let want = dict.len() + unpacked;
                let before = r.len();
                let mut rc = RangeDec::new(r)?;
                while dict.len() < want {
                    lz.step(&mut rc, &mut dict)?;
                }
                let code = rc.code;
                *r = rc.input;
                if dict.len() != want || before - r.len() != packed || code != 0 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    out.extend_from_slice(&dict);
    Some(start_len - r.len())
}

struct RangeDec<'a> {
    input: &'a [u8],
    range: u32,
    code: u32,
}

impl<'a> RangeDec<'a> {
    fn new(r: &&'a [u8]) -> Option<RangeDec<'a>> {
        let mut input = *r;
        let h = take(&mut input, 5)?;
        if h[0] != 0 {
            return None; // Zig: InvalidRangeCode
        }
        Some(RangeDec { input, range: 0xFFFF_FFFF, code: u32::from_be_bytes([h[1], h[2], h[3], h[4]]) })
    }

    fn normalize(&mut self) -> Option<()> {
        if self.range < 0x0100_0000 {
            self.range <<= 8;
            self.code = (self.code << 8) ^ u32::from(take(&mut self.input, 1)?[0]);
        }
        Some(())
    }

    fn direct(&mut self, count: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..count {
            self.range >>= 1;
            let bit = self.code >= self.range;
            if bit {
                self.code -= self.range;
            }
            self.normalize()?;
            v = (v << 1) ^ u32::from(bit);
        }
        Some(v)
    }

    fn bit(&mut self, p: &mut u16) -> Option<bool> {
        let bound = (self.range >> 11) * u32::from(*p);
        let b = if self.code < bound {
            *p += (0x800 - *p) >> 5;
            self.range = bound;
            false
        } else {
            *p -= *p >> 5;
            self.code -= bound;
            self.range -= bound;
            true
        };
        self.normalize()?;
        Some(b)
    }

    fn tree(&mut self, probs: &mut [u16], bits: u32) -> Option<u32> {
        let mut t = 1usize;
        for _ in 0..bits {
            t = (t << 1) ^ usize::from(self.bit(&mut probs[t])?);
        }
        Some((t - (1 << bits)) as u32)
    }

    fn rev_tree(&mut self, probs: &mut [u16], offset: usize, bits: u32) -> Option<u32> {
        let (mut v, mut t) = (0u32, 1usize);
        for i in 0..bits {
            let b = self.bit(&mut probs[offset + t])?;
            t = (t << 1) ^ usize::from(b);
            v ^= u32::from(b) << i;
        }
        Some(v)
    }
}

struct LenDec {
    choice: [u16; 2],
    low: [[u16; 8]; 16],
    mid: [[u16; 8]; 16],
    high: [u16; 256],
}

impl LenDec {
    fn new() -> LenDec {
        LenDec { choice: [0x400; 2], low: [[0x400; 8]; 16], mid: [[0x400; 8]; 16], high: [0x400; 256] }
    }

    fn decode(&mut self, rc: &mut RangeDec, pos_state: usize) -> Option<usize> {
        Some(if !rc.bit(&mut self.choice[0])? {
            rc.tree(&mut self.low[pos_state], 3)? as usize
        } else if !rc.bit(&mut self.choice[1])? {
            rc.tree(&mut self.mid[pos_state], 3)? as usize + 8
        } else {
            rc.tree(&mut self.high, 8)? as usize + 16
        })
    }
}

/// LZMA decoder state (probabilities, state, reps) kept across chunks.
struct Lzma {
    props: (u32, u32, u32), // lc, lp, pb
    literal: Vec<u16>,
    pos_slot: [[u16; 64]; 4],
    align: [u16; 16],
    pos: [u16; 115],
    is_match: [u16; 192],
    is_rep: [u16; 12],
    is_rep_g0: [u16; 12],
    is_rep_g1: [u16; 12],
    is_rep_g2: [u16; 12],
    is_rep_0long: [u16; 192],
    state: usize,
    rep: [usize; 4],
    len: LenDec,
    rep_len: LenDec,
}

impl Lzma {
    fn new() -> Lzma {
        Lzma::with((0, 0, 0), Vec::new())
    }

    /// Fresh state for `props` (lc, lp, pb), reusing `literal`'s memory.
    fn with(props: (u32, u32, u32), mut literal: Vec<u16>) -> Lzma {
        literal.clear();
        literal.resize(0x300 << (props.0 + props.1), 0x400);
        Lzma {
            props,
            literal,
            pos_slot: [[0x400; 64]; 4],
            align: [0x400; 16],
            pos: [0x400; 115],
            is_match: [0x400; 192],
            is_rep: [0x400; 12],
            is_rep_g0: [0x400; 12],
            is_rep_g1: [0x400; 12],
            is_rep_g2: [0x400; 12],
            is_rep_0long: [0x400; 192],
            state: 0,
            rep: [0; 4],
            len: LenDec::new(),
            rep_len: LenDec::new(),
        }
    }

    fn reset(&mut self, props: (u32, u32, u32)) {
        *self = Lzma::with(props, std::mem::take(&mut self.literal));
    }

    /// Bytes `dist` back from the end of the dictionary (1: the last).
    fn back(dict: &[u8], dist: usize) -> Option<u8> {
        if dist > dict.len() {
            return None;
        }
        Some(dict[dict.len() - dist])
    }

    fn copy(dict: &mut Vec<u8>, len: usize, dist: usize) -> Option<()> {
        if dist > dict.len() {
            return None;
        }
        let from = dict.len() - dist;
        if dist >= len {
            dict.extend_from_within(from..from + len);
        } else {
            dict.reserve(len);
            for i in 0..len {
                let b = dict[from + i];
                dict.push(b);
            }
        }
        Some(())
    }

    /// One literal or match; None when corrupt.
    fn step(&mut self, rc: &mut RangeDec, dict: &mut Vec<u8>) -> Option<()> {
        let (lc, lp, pb) = self.props;
        let pos_state = dict.len() & ((1 << pb) - 1);
        let st = self.state;
        if !rc.bit(&mut self.is_match[(st << 4) + pos_state])? {
            let prev = dict.last().copied().unwrap_or(0) as usize;
            let lit_state = ((dict.len() & ((1 << lp) - 1)) << lc) + (prev >> (8 - lc));
            let probs = &mut self.literal[lit_state * 0x300..][..0x300];
            let mut result = 1usize;
            if st >= 7 {
                let mut m = Self::back(dict, self.rep[0] + 1)? as usize;
                while result < 0x100 {
                    let mb = (m >> 7) & 1;
                    m <<= 1;
                    let b = usize::from(rc.bit(&mut probs[((1 + mb) << 8) + result])?);
                    result = (result << 1) ^ b;
                    if mb != b {
                        break;
                    }
                }
            }
            while result < 0x100 {
                result = (result << 1) ^ usize::from(rc.bit(&mut probs[result])?);
            }
            dict.push((result - 0x100) as u8);
            self.state = if st < 4 {
                0
            } else if st < 10 {
                st - 3
            } else {
                st - 6
            };
            return Some(());
        }
        let len;
        if rc.bit(&mut self.is_rep[st])? {
            if !rc.bit(&mut self.is_rep_g0[st])? {
                if !rc.bit(&mut self.is_rep_0long[(st << 4) + pos_state])? {
                    self.state = if st < 7 { 9 } else { 11 };
                    return Self::copy(dict, 1, self.rep[0] + 1);
                }
            } else {
                let idx = if !rc.bit(&mut self.is_rep_g1[st])? {
                    1
                } else if !rc.bit(&mut self.is_rep_g2[st])? {
                    2
                } else {
                    3
                };
                let d = self.rep[idx];
                for i in (1..=idx).rev() {
                    self.rep[i] = self.rep[i - 1];
                }
                self.rep[0] = d;
            }
            len = self.rep_len.decode(rc, pos_state)?;
            self.state = if st < 7 { 8 } else { 11 };
        } else {
            self.rep[3] = self.rep[2];
            self.rep[2] = self.rep[1];
            self.rep[1] = self.rep[0];
            len = self.len.decode(rc, pos_state)?;
            self.state = if st < 7 { 7 } else { 10 };
            let rep0 = self.distance(rc, len)?;
            self.rep[0] = rep0;
            if rep0 == 0xFFFF_FFFF {
                // an end marker: Zig stops the chunk short of its size
                return None;
            }
        }
        Self::copy(dict, len + 2, self.rep[0] + 1)
    }

    fn distance(&mut self, rc: &mut RangeDec, len: usize) -> Option<usize> {
        let slot = rc.tree(&mut self.pos_slot[len.min(3)], 6)? as usize;
        if slot < 4 {
            return Some(slot);
        }
        let ndb = ((slot >> 1) - 1) as u32;
        let mut result = (2 ^ (slot & 1)) << ndb;
        if slot < 14 {
            result += rc.rev_tree(&mut self.pos, result - slot, ndb)? as usize;
        } else {
            result += (rc.direct(ndb - 4)? as usize) << 4;
            result += rc.rev_tree(&mut self.align, 0, 4)? as usize;
        }
        Some(result)
    }
}
/// CRC-64/XZ (ECMA-182, reflected), the xz block check 0x04 (slice-by-4).
fn crc64(data: &[u8]) -> u64 {
    const fn tables() -> [[u64; 256]; 4] {
        let mut t = [[0u64; 256]; 4];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u64;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 { 0xC96C_5795_D787_0F42 ^ (c >> 1) } else { c >> 1 };
                k += 1;
            }
            t[0][i] = c;
            i += 1;
        }
        let mut s = 1;
        while s < 4 {
            let mut i = 0;
            while i < 256 {
                let c = t[s - 1][i];
                t[s][i] = (c >> 8) ^ t[0][(c & 0xff) as usize];
                i += 1;
            }
            s += 1;
        }
        t
    }
    static T: [[u64; 256]; 4] = tables();
    let mut c = !0u64;
    let (chunks, rem) = data.as_chunks::<4>();
    for &ch in chunks {
        let w = (c as u32) ^ u32::from_le_bytes(ch);
        c = (c >> 32)
            ^ T[3][(w & 0xff) as usize]
            ^ T[2][((w >> 8) & 0xff) as usize]
            ^ T[1][((w >> 16) & 0xff) as usize]
            ^ T[0][(w >> 24) as usize];
    }
    for &b in rem {
        c = T[0][((c ^ b as u64) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// SHA-256 (FIPS 180-4), the xz block check 0x0A.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_be_bytes());
    for blk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(blk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(v);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

pub fn run(cfg: &Config, src_dir: &str) -> io::Result<()> {
    let _lock = crate::daemon::lock_data_dir(cfg).inspect_err(|e| {
        if e.kind() == io::ErrorKind::AddrInUse {
            elog!("the daemon is using {}; stop it first (or import into another --data directory)", cfg.data_dir.display());
        }
    })?;
    let mut scratch = Scratch::new();
    // Files are written without syncs and made durable together (see
    // store::Batch); on an error the unflushed ones are dropped.
    let mut batch = store::Batch::new(&cfg.data_dir);
    let mut st = Stats::default();
    let mut raw_days: Vec<String> = Vec::new();
    let mut m1_days: Vec<String> = Vec::new();
    let now = sys::now();
    let me = sys::hostname();
    let mut so = io::stdout().lock();
    for tier_name in ["raw", "1m", "15m"] {
        let dir = Path::new(src_dir).join(tier_name);
        let mut files: Vec<String> = sys::list_dir(&dir)
            .into_iter()
            .filter(|n| n.len() == 14 && (n.ends_with(".htz") || n.ends_with(".csv")))
            .collect();
        files.sort();
        for name in files {
            let day = &name[..10];
            if tier_name != "raw" && (raw_days.iter().any(|d| d == day) || (tier_name == "15m" && m1_days.iter().any(|d| d == day))) {
                continue;
            }
            let path = dir.join(&name);
            let archive = name.ends_with(".htz");
            let table = sys::read_file(&path, 1 << 30)
                .and_then(|blob| if archive { xz_text(&blob) } else { Ok(text_of(blob)) })
                .and_then(|text| parse_table(&text, archive));
            let table = match table {
                Ok(t) => t,
                Err(e) => {
                    writeln!(so, "{}: {e}", path.display())?;
                    continue;
                }
            };
            if !table.host.is_empty() && table.host != me {
                writeln!(so, "note: {name} was recorded on host '{}', importing into this host's data", table.host)?;
            }
            let nrows: usize = table.segments.iter().map(Segment::rows).sum();
            st.rows += nrows;
            if tier_name == "raw" {
                raw_days.push(day.to_string());
                import_raw(cfg, &mut scratch, &table, now, &mut st, &mut batch)?;
            } else {
                let targets: Vec<Tier> = if tier_name == "1m" {
                    m1_days.push(day.to_string());
                    vec![cfg.tiers.m1, cfg.tiers.m15]
                } else {
                    vec![cfg.tiers.m15]
                };
                import_buckets(cfg, &mut scratch, &table, &targets, now, &mut st, &mut batch)?;
            }
            if batch.pending.len() >= store::Batch::LIMIT {
                batch.flush()?;
            }
            writeln!(so, "{tier_name}/{name}: {nrows} rows")?;
        }
    }
    batch.flush()?;
    let mut msg = String::new();
    let _ = writeln!(
        msg,
        "imported {} rows: {} raw hours ({} raw chunks written, {} hours skipped because bedside already has them), {} rollup-only files",
        st.rows, st.hours, st.raw_chunks, st.skipped, st.buckets_files
    );
    so.write_all(msg.as_bytes())
}

fn import_raw(cfg: &Config, scratch: &mut Scratch, t: &Table, now: i64, st: &mut Stats, batch: &mut store::Batch) -> io::Result<()> {
    let iv = cfg.tiers.raw.interval as i64;
    let slots = cfg.tiers.raw.slots() as usize;
    let segs: Vec<&Segment> = t.segments.iter().filter(|s| s.rows() > 0).collect();
    let (Some(lo), Some(hi)) = (segs.iter().map(|s| s.cols[0][0]).min(), segs.iter().map(|s| s.cols[0][s.rows() - 1]).max()) else {
        return Ok(());
    };
    let maps: Vec<Vec<(usize, Mapped)>> = segs.iter().map(|s| map_segment(s)).collect();
    let mut cursor = vec![0usize; segs.len()];
    let raw_dir = store::tier_dir(&cfg.data_dir, "raw");
    sys::mkdirp(&raw_dir)?;
    let rollup_tiers = cfg.tiers.rollups();
    let mut accums = [store::RollupAccum::new(rollup_tiers[0]), store::RollupAccum::new(rollup_tiers[1])];
    let mut h = lo - lo.rem_euclid(3600);
    // never the current hour
    while h <= hi && h + 3600 <= now - now.rem_euclid(3600) {
        let exists = batch.path(&raw_dir, &store::chunk_name(h)).exists();
        // this hour's series: (name, scale, slot values) in first-seen order
        let mut raws: Vec<(&str, u32, Vec<i64>)> = Vec::new();
        let mut any = false;
        for (si, sg) in segs.iter().enumerate() {
            let times = &sg.cols[0];
            let mut r = cursor[si];
            while r < times.len() && times[r] < h {
                r += 1;
            }
            let first = r;
            while r < times.len() && times[r] < h + 3600 {
                r += 1;
            }
            cursor[si] = r;
            if r == first || exists {
                continue;
            }
            for &(ci, ref mp) in &maps[si] {
                let k = match raws.iter().position(|x| x.0 == mp.tgt.name) {
                    Some(k) => k,
                    None => {
                        raws.push((&mp.tgt.name, mp.scale(), vec![MISSING; slots]));
                        raws.len() - 1
                    }
                };
                for (&v, &t) in sg.cols[ci][first..r].iter().zip(&times[first..r]) {
                    // rows out of time order can fall before the hour: skipped
                    let slot = (t - h).div_euclid(iv);
                    if v == MISSING || slot < 0 || slot >= slots as i64 {
                        continue;
                    }
                    let slot = slot as usize;
                    raws[k].2[slot] = convert(v, mp.from_scale, &mp.tgt);
                    any = true;
                }
            }
        }
        if exists {
            st.skipped += 1;
        } else if any {
            st.hours += 1;
            let series: Vec<RawSeries> = raws.iter().map(|(n, s, v)| RawSeries { name: n, scale: *s, vals: v }).collect();
            if h + 3600 > now - cfg.tiers.raw.retention {
                let mut w = ChunkWriter::new(Kind::Raw, h, iv as u32, slots as u32);
                for s in &series {
                    w.add_series(scratch, s.name, s.scale, &[s.vals])?;
                }
                batch.write(&raw_dir, &store::chunk_name(h), &w.finish())?;
                st.raw_chunks += 1;
            }
            for (ti, tier) in rollup_tiers.iter().enumerate() {
                if h + 3600 > now - tier.retention {
                    accums[ti].add_hour(scratch, &cfg.data_dir, h, iv as u32, &series, Some(batch))?;
                }
            }
            if batch.pending.len() >= store::Batch::LIMIT {
                for a in &mut accums {
                    a.flush(scratch, &cfg.data_dir, Some(batch))?;
                }
                batch.flush()?;
            }
        }
        h += 3600;
    }
    for a in &mut accums {
        a.flush(scratch, &cfg.data_dir, Some(batch))?;
    }
    Ok(())
}

struct Buckets {
    name: String,
    scale: u32,
    start: i64,
    interval: u32,
    n: Vec<i64>,
    avg: Vec<i64>,
    max: Vec<i64>,
}

fn import_buckets(cfg: &Config, scratch: &mut Scratch, t: &Table, targets: &[Tier], now: i64, st: &mut Stats, batch: &mut store::Batch) -> io::Result<()> {
    let mut list: Vec<Buckets> = Vec::new();
    for sg in t.segments.iter().filter(|s| s.rows() > 0) {
        let rows = sg.rows();
        let times = &sg.cols[0];
        // bucket width from the timestamps (60 or 900)
        let mut width = times.windows(2).map(|w| w[1] - w[0]).filter(|&d| d > 0).min().unwrap_or(0);
        if width <= 0 {
            width = if times[0].rem_euclid(900) == 0 { 900 } else { 60 };
        }
        // buckets wider than the 15m tier's chunk cannot be merged anywhere
        if width > 7 * 86400 {
            continue;
        }
        let start = times[0];
        // rows out of time order: those before the first row are skipped,
        // and a segment whose last row is before its first has no span
        let span = (times[rows - 1] - start).div_euclid(width) + 1;
        if span <= 0 {
            continue;
        }
        let span = span as usize;
        let n_col = sg.specs.iter().position(|sp| spec_name(sp) == "n").map(|i| &sg.cols[i]);
        for (ci, mp) in map_segment(sg) {
            // matching ~max column
            let base = spec_name(&sg.specs[ci]);
            let max_col = sg
                .specs
                .iter()
                .position(|sp| spec_name(sp).strip_prefix(base).is_some_and(|r| r == "~max"))
                .map(|k| &sg.cols[k]);
            let mut b = Buckets {
                name: mp.tgt.name.to_string(),
                scale: mp.scale(),
                start,
                interval: width as u32,
                n: vec![0; span],
                avg: vec![0; span],
                max: vec![0; span],
            };
            let mut any = false;
            for r in 0..rows {
                let v = sg.cols[ci][r];
                let bi = (times[r] - start).div_euclid(width);
                if v == MISSING || bi < 0 || bi >= span as i64 {
                    continue;
                }
                let bi = bi as usize;
                let cnt = n_col.map_or(1, |nc| if nc[r] == MISSING { 1 } else { nc[r] });
                b.n[bi] = cnt.max(1);
                b.avg[bi] = convert(v, mp.from_scale, &mp.tgt);
                let mv = max_col.map_or(v, |mc| if mc[r] == MISSING { v } else { mc[r] });
                b.max[bi] = convert(mv, mp.from_scale, &mp.tgt);
                any = true;
            }
            if any {
                list.push(b);
            }
        }
    }
    let input: Vec<BucketSeries> = list
        .iter()
        .map(|b| BucketSeries { name: &b.name, scale: b.scale, start: b.start, interval: b.interval, n: &b.n, min: &b.avg, avg: &b.avg, max: &b.max })
        .collect();
    for tier in targets {
        let Some(first) = input.first() else { break };
        // skip data past this tier's retention
        if first.start + 86400 <= now - tier.retention || tier.interval % first.interval != 0 {
            continue;
        }
        store::merge_buckets(scratch, &cfg.data_dir, tier, &input, Some(&mut *batch))?;
    }
    st.buckets_files += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(h: &str) -> Vec<u8> {
        (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn integers_and_their_errors_are_read_as_zig_reads_them() {
        let e = |s: &str| zig_int(s, i64::MIN.into(), i64::MAX.into()).map_err(|e| e.to_string());
        assert_eq!(e("12").unwrap(), 12);
        assert_eq!(e("+1_000").unwrap(), 1000);
        assert_eq!(e("-9223372036854775808").unwrap(), i64::MIN.into());
        assert_eq!(e("9223372036854775808").unwrap_err(), "Overflow");
        assert_eq!(e("99999999999999999999x").unwrap_err(), "Overflow");
        assert_eq!(e("1x").unwrap_err(), "InvalidCharacter");
        assert_eq!(e("_1").unwrap_err(), "InvalidCharacter");
        assert_eq!(e("").unwrap_err(), "InvalidCharacter");
        assert_eq!(e("-").unwrap_err(), "InvalidCharacter");
        let r = parse_table("#cols t,x\n#rows 1\n1\n1x\n", true).err().unwrap();
        assert_eq!(r.to_string(), "InvalidCharacter");
        let r = parse_table("#cols t,x\n#rows 1a\n", true).err().unwrap();
        assert_eq!(r.to_string(), "InvalidCharacter");
        let r = parse_table("#cols t,x\n#rows -1\n", true).err().unwrap();
        assert_eq!(r.to_string(), "Overflow");
        let r = parse_table("#cols t,x\nrows 1\n", true).err().unwrap();
        assert_eq!(r.to_string(), "Corrupt");
    }

    #[test]
    fn crc64_and_sha256_known_values() {
        assert_eq!(crc64(b"123456789"), 0x995D_C9BB_DF19_39FA);
        assert_eq!(sha256(b"abc")[..4], [0xba, 0x78, 0x16, 0xbf]);
        assert_eq!(sha256(b"")[28..], [0x78, 0x52, 0xb8, 0x55]);
        let long = vec![b'a'; 1000];
        assert_eq!(sha256(&long)[..4], [0x41, 0xed, 0xec, 0xe4]);
    }

    #[test]
    fn xz_block_checks_index_and_footer_are_verified_any_cut_is_an_error() {
        // as the Zig twin: lzma-rs rejected SHA-256 and trailing bytes, and
        // every failure must be named as Zig names it
        let text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n";
        // python lzma (preset 0: one stored LZMA2 chunk, so a flipped data byte
        // still decodes) and `xz -0 --block-size=20` (three blocks with sizes)
        let crc32 = unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a");
        let crc64 = unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a");
        let sha = unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a");
        let none = unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a");
        let multi = unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a");
        let all = [&crc32, &crc64, &sha, &none, &multi];
        let errname = |b: &[u8]| xz_text(b).err().map(|e| e.to_string());
        for x in all {
            assert_eq!(xz_text(x).unwrap(), text);
            // trailing bytes after the footer are ignored
            let mut t = x.clone();
            t.extend_from_slice(b"\x00\x00\x00\x00junk");
            assert_eq!(xz_text(&t).unwrap(), text);
            // every cut is an error
            for n in 0..x.len() {
                assert!(xz_text(&x[..n]).is_err(), "cut at {n} of {} decoded", x.len());
            }
        }
        // the single-block CRC32 archive cut in its check field
        let cut = &crc32[..12 + 12 + 3 + 52 + 1 + 2];
        assert_eq!(errname(cut).as_deref(), Some("ReadFailed"));
        // a data byte changed ("1,2" -> "1,3"): the check rejects it
        for x in [&crc32, &crc64, &sha, &multi] {
            let mut bad = x.clone();
            let at = bad.windows(4).rposition(|w| w == b"1,2\n").unwrap();
            bad[at + 2] = b'3';
            assert_eq!(errname(&bad).as_deref(), Some("ReadFailed"));
        }
        for (xi, x) in all.iter().enumerate() {
            for i in 12..x.len() {
                // a flipped bit anywhere after the stream header is caught (a
                // block with check none relies on the index's sizes and CRC)
                let mut bad = (*x).clone();
                bad[i] ^= 0x10;
                if let Ok(got) = xz_text(&bad) {
                    assert!(got == text || xi == 3, "flip at {i} decoded wrong text");
                }
            }
        }
        // the stream header keeps Zig's error names
        assert_eq!(errname(b"not xz at all").as_deref(), Some("NotXzStream"));
        assert_eq!(errname(&crc32[..8]).as_deref(), Some("EndOfStream"));
        let mut hb = crc32.clone();
        hb[7] = 4;
        assert_eq!(errname(&hb).as_deref(), Some("WrongChecksum"));
    }

    #[test]
    fn xz_an_lzma_chunk_whose_range_coder_does_not_end_at_code_0_is_corrupt() {
        // as the Zig twin: lzma-rs (and Zig's std) accepted a chunk whose
        // last bytes were damaged when the decoded bytes came out the same
        // (the block check then matches too); liblzma, xz and Python reject
        // it, and so does the import now (PATH: ReadFailed)
        let text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n";
        // python lzma.compress(text, check=CHECK_CRC32, preset=0): one LZMA
        // chunk, its data at bytes 30..85
        let good = unhex("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a");
        assert_eq!(xz_text(&good).unwrap(), text);
        // the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
        let mut bad = good.clone();
        bad[84] ^= 0x01;
        assert_eq!(xz_text(&bad).err().map(|e| e.to_string()).as_deref(), Some("ReadFailed"));
        // python rejects every one of the 440 single-bit flips of the LZMA
        // data; so does xz_text (Zig's std accepted 20 of them)
        for i in 30..85 {
            for bit in 0..8 {
                let mut y = good.clone();
                y[i] ^= 1 << bit;
                assert!(xz_text(&y).is_err(), "flip {i}.{bit} decoded");
            }
        }
    }

    #[test]
    fn lzma2_decoder_round_trips_multi_chunk_streams() {
        // `xz -9e` of 200 KB of text with repeats: several LZMA chunks with
        // state resets, matches, reps and long distances
        let Ok(o) = std::process::Command::new("xz").args(["--version"]).output() else { return };
        if !o.status.success() {
            return;
        }
        let mut text = String::new();
        let mut x: u32 = 1;
        for i in 0..20000 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            text += &format!("{},{},{}\n", 1796600000 + i, (x >> 16) % 1000, (x >> 8) % 7);
        }
        for args in [&["-0", "-c"][..], &["-9e", "-c"], &["-6", "--check=sha256", "-c", "--block-size=50000"]] {
            let mut ch = std::process::Command::new("xz")
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write as _;
            let mut si = ch.stdin.take().unwrap();
            let t2 = text.clone();
            let w = std::thread::spawn(move || si.write_all(t2.as_bytes()));
            let out = ch.wait_with_output().unwrap();
            w.join().unwrap().unwrap();
            assert_eq!(xz_text(&out.stdout).unwrap(), text, "xz {args:?}");
        }
    }

    #[test]
    fn csv_rows_memory_grows_linearly_with_the_row_count() {
        // the Zig twin copied every column per row (quadratic); Vec::push is
        // amortized, this keeps it so
        for rows in [500usize, 1000, 2000] {
            let mut text = String::from("#ht1 host=t\n#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10\n");
            for i in 0..rows {
                text.push_str(&format!("{},{},{},{},{},{}\n", 1796600000 + i, i % 1000, i % 300, i, i * 2, 400 + i % 90));
            }
            let t = parse_table(&text, false).unwrap();
            let sg = &t.segments[0];
            assert_eq!(sg.rows(), rows);
            assert_eq!(sg.cols[0][rows - 1], (1796600000 + rows - 1) as i64);
            assert_eq!(sg.cols[3][rows - 1], (rows - 1) as i64);
            let cap: usize = sg.cols.iter().map(Vec::capacity).sum();
            assert!(cap <= 6 * rows * 2);
        }
    }

    #[test]
    fn parse_archive_and_csv_text() {
        let archive = "#ht1 host=gpu-box os=Linux interval=1\n#meta {\"if\":{\"eth0\":\"ether\"}}\n#cols t,cpu/10,mused\n#rows 3\n1796600000,1,1\n455,,5\n20000,0,-100\n";
        let t = parse_table(archive, true).unwrap();
        assert_eq!(t.host, "gpu-box");
        let sg = &t.segments[0];
        assert_eq!(sg.rows(), 3);
        assert_eq!(sg.cols[0][2], 1796600002);
        assert_eq!(sg.cols[1][1], MISSING);
        assert_eq!(sg.cols[1][2], 460);
        assert_eq!(sg.cols[2][2], 19900);
        let csv = "#ht1 host=gpu-box os=Linux interval=1\n#cols t,cpu/10,load1/100\n1796600000,455,120\n1796600001,,130\n1796600002,44";
        let c = parse_table(csv, false).unwrap();
        assert_eq!(c.segments[0].rows(), 2); // torn last line dropped
        assert_eq!(c.segments[0].cols[1][1], MISSING);
        assert!(parse_table("#cols t,x\n#rows 2\n1\n1,2\n", true).is_err());
        assert!(parse_table("#cols t\n#rows 2\n9223372036854775807,1\n", true).is_err());
    }

    #[test]
    fn name_mapping_and_conversion() {
        let io: Vec<Target> = map_targets("st.iof");
        let names: Vec<&str> = io.iter().map(|t| &*t.name).collect();
        assert_eq!(names, ["stall.io.f", "psi.io.f"]);
        assert_eq!(convert(250, 1, &io[0]), 250); // ms/s as recorded
        assert_eq!(convert(250, 1, &io[1]), 25); // 250 ms/s stalled = 25%
        assert_eq!(map_targets("st.cpu")[0].name, "stall.cpu");
        assert_eq!(map_targets("st.mem")[1].name, "psi.mem");
        assert_eq!(convert(731, 10, &map_name("t.cpu").unwrap()), 73);
        assert!(map_name("psi.cpu").is_none());
        assert!(map_targets("psi.memf").is_empty(), "avg10 windows: bedside keeps exact totals");
        assert_eq!(map_name("nic").unwrap().name, "cpu.nice");
        // the columns bedside now records under its own names
        // (column, its scale, a stored value) -> (series, its scale, stored value)
        for (from, from_scale, v, to, to_scale, want) in [
            ("cmax", 10, 993, "cpu.max", 10, 993),
            ("cbusy", 1, 7, "cpu.nbusy", 1, 7),
            ("mpress", 1, 2, "mem.press", 1, 2),
            ("dcmp", 1, 4100, "mem.dcmp", 1, 4100),
            ("mcsrc", 1, 5120, "mem.comp.orig", 1, 5120),
            ("mcomp", 1, 1800, "mem.comp", 1, 1800),
            ("mwired", 1, 2600, "mem.wired", 1, 2600),
            ("p.in", 10, 612, "p.in", 10, 612),
            ("p.batt", 10, -154, "batt.w", 10, -154),
            ("swout", 1, 12, "swap.out", 1, 12),
            ("pgin", 1, 30, "majflt", 1, 30),
            ("d.disk8.io", 1, 2048, "d.disk8.io", 1, 2048),
            ("d.sda.r", 1, 640, "d.sda.r", 1, 640),
        ] {
            let t = map_targets(from);
            assert_eq!(t.len(), 1, "{from}");
            assert_eq!(t[0].name, to, "{from}");
            assert_eq!(Mapped { tgt: t[0].clone(), from_scale }.scale(), to_scale, "{from}");
            assert_eq!(convert(v, from_scale, &t[0]), want, "{from}");
        }
        let u = map_name("forks2").unwrap();
        assert_eq!(u.name, "ht.forks2");
    }

    #[test]
    fn imports_raw_and_rollup_archives() {
        let root = store::TmpDir::new("import");
        let src = root.0.join("ht");
        let now = sys::now();
        let h = now - now.rem_euclid(3600) - 2 * 3600;
        // raw: two hours of a live CSV; 1m: an archive of a day without raw files
        let mut csv = String::from("#ht1 host=x os=Linux interval=1\n#cols t,cpu/10,mused,st.cpu,cmax/10,cbusy\n");
        for i in 0..7200 {
            let _ = writeln!(csv, "{},{},{},{},{},{}", h + i, i % 1000, 1_000_000 + i, 100, 995, 3);
        }
        std::fs::create_dir_all(src.join("raw")).unwrap();
        std::fs::write(src.join("raw").join("2026-01-01.csv"), csv).unwrap();
        let mut cfg = Config { data_dir: root.0.join("data"), ..Config::default() };
        cfg.tiers.raw.interval = 1;
        run(&cfg, src.to_str().unwrap()).unwrap();
        let raw = store::list_chunks(&root.0.join("data/raw"));
        assert_eq!(raw, vec![h, h + 3600]);
        let mut res = store::QueryResult::new(&["cpu", "psi.cpu", "mem.used", "stall.cpu", "cpu.max", "cpu.nbusy"], h, h + 7200, 3600, "1m");
        store::query_files(&cfg.data_dir, &cfg.tiers.m1, &mut res);
        let cpu = res.find("cpu").unwrap();
        assert_eq!(cpu.aggs[0].n, 3600);
        assert_eq!(res.find("psi.cpu").unwrap().aggs[1].max, 10);
        // one st.cpu column feeds both stall.cpu (ms/s) and psi.cpu (%)
        let stall = res.find("stall.cpu").unwrap();
        assert_eq!((stall.scale, stall.aggs[1].n, stall.aggs[1].max), (1, 3600, 100));
        let cmax = res.find("cpu.max").unwrap();
        assert_eq!((cmax.scale, cmax.aggs[0].max), (10, 995));
        assert_eq!(res.find("cpu.nbusy").unwrap().aggs[0].max, 3);
        // a second run skips the hours bedside already has
        run(&cfg, src.to_str().unwrap()).unwrap();
        assert_eq!(store::list_chunks(&root.0.join("data/raw")).len(), 2);
    }

    #[test]
    fn archives_with_impossible_timestamps_are_corrupt() {
        assert!(parse_table("#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n", true).is_err());
        assert!(parse_table("#cols t,cpu/10\n#rows 2\n,1\n1,1\n", true).is_err());
        assert!(parse_table("#cols t,cpu/10\n9000000000000000000,5\n", false).is_err());
        assert!(parse_table("#cols t,cpu/10\n1796594400,5\n", false).is_ok());
        assert_eq!(spec_scale("cpu/0"), 1);
    }

    /// Regression (Zig 685bd71): raw rows 3700,100,7300 and 1m rows 1000,100
    /// must be skipped, not panic on a negative slot / span.
    #[test]
    fn rows_out_of_time_order_are_skipped_not_a_panic() {
        let root = store::TmpDir::new("import-order");
        let cfg = Config { data_dir: root.0.clone(), ..Config::default() };
        let mut scratch = crate::codec::Scratch::new();
        let mut st = Stats::default();
        let mut batch = store::Batch::new(&cfg.data_dir);
        let base: i64 = 1_796_594_400; // an hour boundary
        let raw = parse_table(&format!("#cols t,cpu/10\n{},5\n{},6\n{},7\n", base + 3700, base + 100, base + 7300), false).unwrap();
        import_raw(&cfg, &mut scratch, &raw, base + 30 * 86400, &mut st, &mut batch).unwrap();
        assert_eq!(st.hours, 2);
        let m1 = parse_table(&format!("#cols t,cpu/10\n{},5\n{},6\n", base + 1000, base + 100), false).unwrap();
        import_buckets(&cfg, &mut scratch, &m1, &[cfg.tiers.m1, cfg.tiers.m15], base + 86400, &mut st, &mut batch).unwrap();
        let m1b = parse_table(&format!("#cols t,cpu/10\n{},5\n{},6\n{},7\n", base + 120, base + 60, base + 240), false).unwrap();
        import_buckets(&cfg, &mut scratch, &m1b, &[cfg.tiers.m1, cfg.tiers.m15], base + 86400, &mut st, &mut batch).unwrap();
        batch.flush().unwrap();
    }
}
