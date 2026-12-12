//! The wire protocol of the [bedside](https://github.com/theontho/bedside)
//! system monitor's daemon: frames, the request and answer codecs, history
//! query results, the limits a query must keep, and the token handshake's
//! messages. The full description is
//! [docs/PROTOCOL.md](https://github.com/theontho/bedside/blob/main/docs/PROTOCOL.md).
//!
//! This crate does no I/O and has no dependencies. To talk to a daemon, use
//! [`bedside-client`](https://docs.rs/bedside-client), which is built on it.
//!
//! # Frames
//!
//! Both directions carry frames: a `u32` little-endian length `N`, then `N`
//! bytes: a `u8` type and the payload. All integers are little-endian;
//! strings (`str16`) are a `u16` length and UTF-8 bytes.
//!
//! ```
//! use bedside_proto::{self as proto, req};
//!
//! // ask for the daemon's info and subscribe to live samples
//! let mut out = Vec::new();
//! proto::simple(&mut out, req::INFO);
//! proto::simple(&mut out, req::SUBSCRIBE);
//! // a history query: CPU and memory over an hour, 60 s buckets
//! proto::encode_query(&mut out, 1_800_000_000, 1_800_003_600, 60, &["cpu", "mem.used"]);
//! assert_eq!(&out[..5], &[1, 0, 0, 0, b'i']);
//! assert!(proto::check_query(1_800_000_000, 1_800_003_600, 60, &["cpu", "mem.used"]).is_ok());
//! ```
//!
//! # Versions
//!
//! The protocol's version is [`VERSION`], announced in the info (`proto=`).
//! This crate's own version follows bedside's: it is released with each
//! bedside version, and its API may change between minor versions until 1.0.
//!
//! **Compatibility.** Within one protocol version, daemons only add: new
//! info keys, series, requests, flags, fields of JSON answers and error
//! names. A client of protocol `N` talks to any daemon whose `proto` is
//! `N`, ignores what it does not know, checks a capability key (or
//! [`err::UNKNOWN_REQUEST`]) before using a newer request, and treats a
//! missing series as "not measured here". A change that would break such
//! a client (a frame read differently, a request removed) comes with a
//! new [`VERSION`]: a client should refuse a daemon whose `proto` differs
//! from the one it was written for (or that it does not know), rather
//! than guess. docs/PROTOCOL.md, "Compatibility", has the details.
#![warn(missing_docs)]

pub mod alerts;
pub mod auth;
pub mod codec;
pub mod info;
pub mod listening;
pub mod procs;
pub mod query;
pub mod series;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use codec::{Corrupt, Put, Reader};
pub use query::{Agg, QueryResult, SeriesResult};

/// Largest frame a daemon sends (length field; type and payload).
pub const MAX_FRAME: u32 = 16 << 20;
/// Largest frame a daemon accepts from a client.
pub const MAX_REQUEST: u32 = 1 << 20;
/// The protocol version (`proto=` in the info).
///
/// 2: TCP authentication (`a`/`A`, `h`/`K`; see [`auth`])
/// 3: the history query is `c`, answered by `C` (packed buckets), or by
/// `R` when that is no larger; `q` is gone
pub const VERSION: u32 = 3;
/// Most buckets one query may ask for.
pub const MAX_BUCKETS: u64 = 200_000;
/// Default TCP port of bedside.
pub const PORT_DEFAULT: u16 = 7777;
/// A missing value in `L` frames and empty buckets of `R` and `C`.
pub const NONE: i32 = i32::MIN;

/// Times outside ±2^62 s cannot be real and would overflow slot arithmetic
/// (start + i * interval); see [`sane_time`].
pub const SANE_TIME: i64 = 1 << 62;

/// Whether `t` (Unix seconds, from disk or the network) is within
/// ±[`SANE_TIME`].
pub fn sane_time(t: i64) -> bool {
    t > -SANE_TIME && t < SANE_TIME
}

/// Request types (client to daemon).
pub mod req {
    /// no payload: the daemon's info (answer `I`)
    pub const INFO: u8 = b'i';
    /// no payload, or u8 flags ([`crate::SUBSCRIBE_MS`]): live samples
    /// (answer `D`, then `L` every sample; see [`crate::encode_subscribe`])
    pub const SUBSCRIBE: u8 = b's';
    /// history: the answer is `C`, or `R` when that is no larger
    pub const QUERY: u8 = b'c';
    /// i64 since, optional u8 flags: agent-coord jobs (answer `J`, JSON)
    pub const JOBS: u8 = b'j';
    /// str16 key: one job's series (answer `C` or `R`)
    pub const JOB_SERIES: u8 = b'k';
    /// u8 sort key, u16 rows: top processes (answer `P`, text; see
    /// [`crate::procs`])
    pub const PROCS: u8 = b'p';
    /// no payload: sensor list (answer `N`, text)
    pub const SENSORS: u8 = b'n';
    /// i64 since, u8 flags: coding agents (answer `G`, JSON)
    pub const AGENTS: u8 = b'g';
    /// no payload: re-read `[retention]` and `[budget]` from the daemon's
    /// config file (answer `O`, text). Local socket or pipe only: a TCP
    /// client gets `E` "LocalOnly".
    pub const RELOAD: u8 = b'l';
    /// no payload: active and recent alerts (answer `W`, text; see
    /// [`crate::alerts`]). Daemons with `alerts=1` in their info; one with
    /// no alert rules answers `E` "NoAlerts", an older one "UnknownRequest".
    pub const ALERTS: u8 = b'w';
    /// no payload, or environment variable names: the listening TCP and
    /// UDP sockets and their processes (answer `T`, text; see
    /// [`crate::listening`], [`crate::listening::encode_request`]).
    /// Daemons with `listening=1` in their info; older ones answer `E`
    /// "UnknownRequest".
    pub const LISTENING: u8 = b't';
}

/// `s` flag: the client wants sample times to the millisecond. A daemon
/// that knows it ends each `L` frame it sends this client with a `u16` of
/// milliseconds past the whole second ([`decode_live_time`]); others
/// ignore the flag and send whole seconds, as they do to every client
/// that does not ask. bedside after 0.3.0.
pub const SUBSCRIBE_MS: u8 = 1;

/// `g` flags: leave out session ids, paths, branches and titles.
pub const AGENTS_NO_DETAILS: u8 = 1;
/// `g` flag: add `periods` (per-kind totals for today, yesterday, the last
/// 7 and 30 days); daemons without it answer as before
pub const AGENTS_PERIODS: u8 = 2;
/// `g` flags: leave a kind of token out of the rates (tokens per minute
/// and the graphs). An older daemon ignores them and counts every kind.
pub const AGENTS_SKIP_INPUT: u8 = 0x10;
/// `g` flag: leave cached input tokens out of the rates.
pub const AGENTS_SKIP_CACHED: u8 = 0x20;
/// `g` flag: leave output tokens out of the rates.
pub const AGENTS_SKIP_OUTPUT: u8 = 0x40;
/// `g` flags: every `AGENTS_SKIP_*` flag.
pub const AGENTS_SKIP: u8 = AGENTS_SKIP_INPUT | AGENTS_SKIP_CACHED | AGENTS_SKIP_OUTPUT;

/// Answer types (daemon to client).
pub mod resp {
    /// text, `key=value` lines (see [`crate::info`])
    pub const INFO: u8 = b'I';
    /// u32 generation, u16 n, n × (str16 name, u32 scale): the live series
    pub const DIRECTORY: u8 = b'D';
    /// i64 t, u16 n, n × i32 value, and for a client that asked
    /// ([`crate::SUBSCRIBE_MS`]) u16 milliseconds: one live sample (see
    /// [`crate::decode_live_time`])
    pub const LIVE: u8 = b'L';
    /// a history answer, one 16-byte bucket after another
    pub const RESULT: u8 = b'R';
    /// a history answer, packed buckets
    pub const COMPACT: u8 = b'C';
    /// JSON: agent-coord jobs
    pub const JOBS: u8 = b'J';
    /// text: an error name, instead of the expected answer
    pub const ERR: u8 = b'E';
    /// text: top processes
    pub const PROCS: u8 = b'P';
    /// text: sensors
    pub const SENSORS: u8 = b'N';
    /// JSON: coding agents
    pub const AGENTS: u8 = b'G';
    /// text: the retention and budgets now in use
    pub const RELOADED: u8 = b'O';
    /// text: alerts (see [`crate::alerts`])
    pub const ALERTS: u8 = b'W';
    /// text: listening sockets (see [`crate::listening`])
    pub const LISTENING: u8 = b'T';
}

/// The error names a daemon sends in an `E` frame (text) instead of the
/// answer asked for; the handshake's own are in [`auth::err`]. A daemon may
/// send names that are not listed here (a newer one, or another server).
pub mod err {
    /// a history query with `end <= start`, times outside ±2^62 s, or over
    /// [`MAX_BUCKETS`](crate::MAX_BUCKETS) buckets
    pub const BAD_RANGE: &str = "BadRange";
    /// a history answer would exceed [`MAX_FRAME`](crate::MAX_FRAME)
    pub const TOO_LARGE: &str = "TooLarge";
    /// a request payload the daemon could not decode
    pub const CORRUPT: &str = "Corrupt";
    /// a request type the daemon does not know
    pub const UNKNOWN_REQUEST: &str = "UnknownRequest";
    /// `k` to a daemon with job tracking off
    pub const NO_JOBS: &str = "NoJobs";
    /// `g` to a daemon with coding-agent tracking off
    pub const NO_AGENTS: &str = "NoAgents";
    /// `l` over TCP: served on the local socket or pipe only
    pub const LOCAL_ONLY: &str = "LocalOnly";
    /// `l` when the daemon's config file could not be read or applied
    pub const RELOAD_FAILED: &str = "ReloadFailed";
    /// `w` to a daemon with no alert rules (or built without alerts)
    pub const NO_ALERTS: &str = "NoAlerts";
    /// the daemon's system failed the request: no randomness for a
    /// challenge (`a`), no socket table to read (`t`)
    pub const SYS: &str = "Sys";
}

/// The exit status of `bedside connect --stdio` when no daemon runs on its
/// host (EX_UNAVAILABLE: no socket or pipe, or nothing listening on it).
/// bedside after 0.3.0; up to 0.3.0 it exited with 1, as it still does for any
/// other failure.
pub const NO_DAEMON_EXIT: i32 = 69;

/// Start a frame of `ty` in `b`; returns the offset to pass to `end`.
pub fn begin(b: &mut Vec<u8>, ty: u8) -> usize {
    let at = b.len();
    b.u32le(0);
    b.push(ty);
    at
}

/// Finish the frame started at `at` by [`begin`]: write its length.
pub fn end(b: &mut [u8], at: usize) {
    let n = (b.len() - at - 4) as u32;
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}

/// A complete frame with an empty payload.
pub fn simple(b: &mut Vec<u8>, ty: u8) {
    let at = begin(b, ty);
    end(b, at);
}

/// Append `s` as a str16 (cut at 65535 bytes).
pub fn str16(b: &mut Vec<u8>, s: &str) {
    bytes16(b, s.as_bytes())
}

/// str16 of raw bytes (cut at 65535).
fn bytes16(b: &mut Vec<u8>, s: &[u8]) {
    let n = s.len().min(65535);
    b.u16le(n as u16);
    b.extend_from_slice(&s[..n]);
}

/// Read a str16; Corrupt when it is not UTF-8.
pub fn read_str16<'a>(r: &mut Reader<'a>) -> Result<&'a str, Corrupt> {
    let n = r.u16le()? as usize;
    std::str::from_utf8(r.take(n)?).map_err(|_| Corrupt)
}

/// `v` as an i32, clamped so that it never reads as [`NONE`].
pub fn clamp32(v: i64) -> i32 {
    v.clamp(i32::MIN as i64 + 1, i32::MAX as i64) as i32
}

/// Encode a query result ('R').
pub fn encode_result(b: &mut Vec<u8>, res: &QueryResult) {
    encode_result_raw(b, res, None)
}

/// The header `R` and `C` share: start, step, bucket count, tier, number
/// of series.
fn write_result_head(b: &mut Vec<u8>, res: &QueryResult) {
    b.i64le(res.start);
    b.u32le(res.step);
    b.u32le(res.nb as u32);
    str16(b, &res.tier);
    b.u16le(res.series.len() as u16);
}

/// What starts each series in `R` and `C`: its name (the request's raw
/// bytes when given, so a name that is not UTF-8 is echoed back) and its
/// scale (0 goes out as 1).
fn write_series_head(b: &mut Vec<u8>, s: &SeriesResult, raw: Option<&[u8]>) {
    bytes16(b, raw.unwrap_or(s.name.as_bytes()));
    b.u32le(if s.scale == 0 { 1 } else { s.scale });
}

/// As `encode_result`, with each series named by the request's raw bytes.
pub fn encode_result_raw(b: &mut Vec<u8>, res: &QueryResult, raw: Option<&[&[u8]]>) {
    let at = begin(b, resp::RESULT);
    write_result_head(b, res);
    for (i, s) in res.series.iter().enumerate() {
        write_series_head(b, s, raw.and_then(|r| r.get(i)).copied());
        for a in &s.aggs {
            let bk = Bucket::of(a);
            b.i32le(bk.n);
            b.i32le(bk.min);
            b.i32le(bk.avg);
            b.i32le(bk.max);
        }
    }
    end(b, at);
}

/// The size of the `R` frame for `res` (type and payload, no length).
fn result_len(res: &QueryResult, raw: Option<&[&[u8]]>) -> usize {
    let names: usize = res.series.iter().enumerate().map(|(i, s)| raw.and_then(|r| r.get(i)).map_or(s.name.len(), |r| r.len())).sum();
    1 + 8 + 4 + 4 + 2 + res.tier.len() + 2 + names + res.series.len() * (2 + 4 + res.nb * 16)
}

/// Answer a query (`c`, `k`): a `C` frame, or the `R` frame when that is
/// not larger (so no answer exceeds the size `check_query` allows for `R`).
///
/// `C` has the header of `R`; each series is str16 name, u32 scale, u32 len,
/// then `len` bytes: for each bucket with data, varint count of empty
/// buckets before it, varint n, svarint avg minus the previous such
/// bucket's avg (0 before the first), svarint avg - min, svarint max - avg;
/// then the varint count of trailing empty buckets, if any.
pub fn encode_result_compact(b: &mut Vec<u8>, res: &QueryResult, raw: Option<&[&[u8]]>) {
    let at = begin(b, resp::COMPACT);
    write_result_head(b, res);
    for (i, s) in res.series.iter().enumerate() {
        write_series_head(b, s, raw.and_then(|r| r.get(i)).copied());
        let len_at = b.len();
        b.u32le(0);
        let mut empty = 0u64;
        let mut prev = 0i64;
        for a in &s.aggs {
            let bk = Bucket::of(a);
            if bk.n <= 0 {
                empty += 1;
                continue;
            }
            b.varint(empty);
            empty = 0;
            b.varint(bk.n as u64);
            let avg = bk.avg as i64;
            b.svarint(avg - prev);
            b.svarint(avg - bk.min as i64);
            b.svarint(bk.max as i64 - avg);
            prev = avg;
        }
        if empty > 0 {
            b.varint(empty);
        }
        let len = (b.len() - len_at - 4) as u32;
        b[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
    }
    if b.len() - at - 4 > result_len(res, raw) {
        b.truncate(at);
        encode_result_raw(b, res, raw);
        return;
    }
    end(b, at);
}

/// One bucket of a history answer. Values are stored integers (real value
/// = value / the series' scale); all three are [`NONE`] where `n` is 0.
#[derive(Clone, Copy, Debug)]
pub struct Bucket {
    /// raw samples in the bucket
    pub n: i32,
    /// the smallest value
    pub min: i32,
    /// the n-weighted mean, rounded
    pub avg: i32,
    /// the largest value
    pub max: i32,
}

impl Bucket {
    /// A query bucket as the wire carries it.
    pub fn of(a: &Agg) -> Bucket {
        match a.avg() {
            None => Bucket { n: 0, min: NONE, avg: NONE, max: NONE },
            Some(avg) => Bucket { n: a.n.min(i32::MAX as i64) as i32, min: clamp32(a.min), avg: clamp32(avg.round() as i64), max: clamp32(a.max) },
        }
    }
}

/// One series of a history answer.
#[derive(Debug)]
pub struct RSeries {
    /// the series name (docs/PROTOCOL.md, "Series")
    pub name: String,
    /// stored = real × scale
    pub scale: u32,
    /// `nb` buckets
    pub b: Vec<Bucket>,
}

impl RSeries {
    /// Real value of bucket i's average, if it has data.
    pub fn avg(&self, i: usize) -> Option<f64> {
        let bk = self.b.get(i)?;
        if bk.n <= 0 { None } else { Some(bk.avg as f64 / self.scale.max(1) as f64) }
    }

    /// Bucket i in real units (each value divided by the scale), if it has
    /// data: how many samples, their smallest, mean and largest value.
    pub fn bucket(&self, i: usize) -> Option<BucketStats> {
        let bk = self.b.get(i)?;
        if bk.n <= 0 {
            return None;
        }
        let s = self.scale.max(1) as f64;
        Some(BucketStats { n: bk.n as u32, min: bk.min as f64 / s, avg: bk.avg as f64 / s, max: bk.max as f64 / s })
    }
}

/// One bucket of a history answer in real units ([`RSeries::bucket`]).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct BucketStats {
    /// raw samples in the bucket (more than 0)
    pub n: u32,
    /// the smallest value
    pub min: f64,
    /// the n-weighted mean
    pub avg: f64,
    /// the largest value
    pub max: f64,
}

/// `[start, end)` widened to whole multiples of `step` seconds (`start`
/// rounded down, `end` up; Unix time), so that the buckets of a history
/// query fall on the same boundaries whenever it is asked: a bar chart
/// that asks every few seconds keeps its bars still. A query's buckets
/// start at its `start` exactly (docs/PROTOCOL.md, "Query semantics");
/// the daemon does not align them. A step of 0 counts as 1.
///
/// ```
/// assert_eq!(bedside_proto::align(1_000_007, 1_000_100, 60), (999_960, 1_000_140));
/// assert_eq!(bedside_proto::align(-7, 5, 10), (-10, 10));
/// ```
pub fn align(start: i64, end: i64, step: u32) -> (i64, i64) {
    let step = step.max(1) as i64;
    let s = start.div_euclid(step).saturating_mul(step);
    let e = end.div_euclid(step).saturating_mul(step);
    let e = if e < end { e.saturating_add(step) } else { e };
    (s, e)
}

/// Unix seconds as a [`SystemTime`] (times before 1970 too).
pub fn system_time(t: i64) -> SystemTime {
    if t >= 0 { UNIX_EPOCH + Duration::from_secs(t as u64) } else { UNIX_EPOCH - Duration::from_secs(t.unsigned_abs()) }
}

/// A [`SystemTime`] as Unix seconds, rounded down (towards the past).
pub fn unix_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => {
            let d = e.duration();
            let s = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
            if d.subsec_nanos() > 0 { -s - 1 } else { -s }
        }
    }
}

/// A decoded history answer (`R` or `C`).
#[derive(Debug)]
pub struct RFrame {
    /// start of the first bucket, Unix seconds
    pub start: i64,
    /// bucket width, seconds
    pub step: u32,
    /// number of buckets in each series
    pub nb: u32,
    /// the storage tier the buckets came from (`raw`, `1m`, `15m`, `job`)
    pub tier: String,
    /// the series, in the order asked
    pub series: Vec<RSeries>,
}

impl RFrame {
    /// The series named `name`.
    pub fn find(&self, name: &str) -> Option<&RSeries> {
        self.series.iter().find(|s| s.name == name)
    }
    /// Lookup closure over bucket i (real values).
    pub fn at(&self, i: usize) -> impl Fn(&str) -> Option<f64> + '_ {
        move |name| self.find(name).and_then(|s| s.avg(i))
    }

    /// The start of bucket i, Unix seconds (`start + i * step`; buckets
    /// past `nb` are not checked).
    pub fn bucket_start(&self, i: usize) -> i64 {
        self.start.saturating_add((i as i64).saturating_mul(self.step as i64))
    }

    /// The start of bucket i as a [`SystemTime`].
    pub fn bucket_time(&self, i: usize) -> SystemTime {
        system_time(self.bucket_start(i))
    }

    /// The bucket width as a [`Duration`].
    pub fn step_duration(&self) -> Duration {
        Duration::from_secs(self.step as u64)
    }

    /// Each bucket of the series `name` with the time it starts: `nb`
    /// items, None for a bucket without data; nothing when no series has
    /// that name.
    ///
    /// ```
    /// # let res = bedside_proto::QueryResult::new(&["cpu"], 60, 180, 60, "raw");
    /// # let h = bedside_proto::RFrame::from_result(&res);
    /// for (t, b) in h.buckets("cpu") {
    ///     println!("{t:?}: {:?}", b.map(|b| (b.min, b.avg, b.max)));
    /// }
    /// ```
    pub fn buckets<'a>(&'a self, name: &str) -> impl Iterator<Item = (SystemTime, Option<BucketStats>)> + 'a {
        let s = self.find(name);
        let n = if s.is_some() { self.nb as usize } else { 0 };
        (0..n).map(move |i| (self.bucket_time(i), s.and_then(|s| s.bucket(i))))
    }

    /// Convert an in-process query result (the file fallback of the CLI).
    pub fn from_result(res: &QueryResult) -> RFrame {
        let series = res
            .series
            .iter()
            .map(|s| RSeries { name: s.name.clone(), scale: if s.scale == 0 { 1 } else { s.scale }, b: s.aggs.iter().map(Bucket::of).collect() })
            .collect();
        RFrame { start: res.start, step: res.step, nb: res.nb as u32, tier: res.tier.clone(), series }
    }
}

/// Decode an 'R' payload (after the type byte).
pub fn decode_result(payload: &[u8]) -> Result<RFrame, Corrupt> {
    let mut r = Reader::new(payload);
    let start = r.i64le()?;
    let step = r.u32le()?;
    let nb = r.u32le()?;
    // no series means no bytes to check `nb` against, and clients loop over
    // 0..nb: a daemon never sends more than a query may ask for
    if nb as u64 > MAX_BUCKETS {
        return Err(Corrupt);
    }
    let tier = read_str16(&mut r)?.to_string();
    let ns = r.u16le()?;
    let mut series = Vec::with_capacity(ns as usize);
    for _ in 0..ns {
        let name = read_str16(&mut r)?.to_string();
        let scale = r.u32le()?;
        if nb as u64 * 16 > r.rest() as u64 {
            return Err(Corrupt);
        }
        let mut b = Vec::with_capacity(nb as usize);
        for _ in 0..nb {
            b.push(Bucket { n: r.i32le()?, min: r.i32le()?, avg: r.i32le()?, max: r.i32le()? });
        }
        series.push(RSeries { name, scale, b });
    }
    Ok(RFrame { start, step, nb, tier, series })
}

/// Decode a `C` frame (see `encode_result_compact`).
pub fn decode_compact(payload: &[u8]) -> Result<RFrame, Corrupt> {
    let mut r = Reader::new(payload);
    let start = r.i64le()?;
    let step = r.u32le()?;
    let nb = r.u32le()?;
    if nb as u64 > MAX_BUCKETS {
        return Err(Corrupt);
    }
    let nb_us = nb as usize;
    let tier = read_str16(&mut r)?.to_string();
    let ns = r.u16le()?;
    // gaps expand to empty buckets without costing wire bytes, so bound the
    // total the way check_query bounds the answer on the server: the 'R'
    // form of the same result (16 bytes a bucket) must fit in one frame
    if ns as u64 * nb as u64 > MAX_FRAME as u64 / 16 {
        return Err(Corrupt);
    }
    let mut series = Vec::with_capacity(ns as usize);
    let empty = Bucket { n: 0, min: NONE, avg: NONE, max: NONE };
    let i32_of = |v: Option<i64>| v.and_then(|v| i32::try_from(v).ok()).ok_or(Corrupt);
    for _ in 0..ns {
        let name = read_str16(&mut r)?.to_string();
        let scale = r.u32le()?;
        let len = r.u32le()? as usize;
        let mut br = Reader::new(r.take(len)?);
        let mut b = Vec::with_capacity(nb_us);
        let mut prev = 0i64;
        while b.len() < nb_us {
            let gap = br.varint()?;
            if gap > (nb_us - b.len()) as u64 {
                return Err(Corrupt);
            }
            b.resize(b.len() + gap as usize, empty);
            if b.len() == nb_us {
                break;
            }
            let n = br.varint()?;
            if n == 0 || n > i32::MAX as u64 {
                return Err(Corrupt);
            }
            let avg = i32_of(prev.checked_add(br.svarint()?))?;
            let min = i32_of((avg as i64).checked_sub(br.svarint()?))?;
            let max = i32_of((avg as i64).checked_add(br.svarint()?))?;
            prev = avg as i64;
            b.push(Bucket { n: n as i32, min, avg, max });
        }
        if br.rest() != 0 {
            return Err(Corrupt);
        }
        series.push(RSeries { name, scale, b });
    }
    Ok(RFrame { start, step, nb, tier, series })
}

/// Decode the answer to a query: `R` or `C`.
pub fn decode_any(ty: u8, payload: &[u8]) -> Result<RFrame, Corrupt> {
    match ty {
        resp::RESULT => decode_result(payload),
        resp::COMPACT => decode_compact(payload),
        _ => Err(Corrupt),
    }
}

/// A history query frame (`c`).
pub fn encode_query(b: &mut Vec<u8>, start: i64, stop: i64, step: u32, names: &[&str]) {
    let at = begin(b, req::QUERY);
    b.i64le(start);
    b.i64le(stop);
    b.u32le(step);
    b.u16le(names.len() as u16);
    for n in names {
        str16(b, n);
    }
    end(b, at);
}

/// A coding-agents request (`g`): per-day rows since `since` (0: none) and
/// `AGENTS_*` flags.
pub fn encode_agents(b: &mut Vec<u8>, since: i64, flags: u8) {
    encode_agents_days(b, since, flags, 0);
}

/// With `AGENTS_PERIODS`, `days` > 0 adds the period of the last `days`
/// days (named `<days>d`); an older daemon ignores it.
pub fn encode_agents_days(b: &mut Vec<u8>, since: i64, flags: u8, days: u16) {
    let at = begin(b, req::AGENTS);
    b.i64le(since);
    b.push(flags);
    if days > 0 {
        b.u16le(days);
    }
    end(b, at);
}

/// A jobs request (`j`): the finished jobs since `since` (0: live jobs only).
pub fn encode_jobs(b: &mut Vec<u8>, since: i64) {
    encode_jobs_flags(b, since, 0);
}

/// `j` flags: with `JOBS_GROUPS`, the finished jobs since `since` come
/// summed by label (`groups`) instead of one by one; a daemon that
/// advertises `job_groups=1` in its info understands it.
pub const JOBS_GROUPS: u8 = 1;

/// A jobs request (`j`) with flags ([`JOBS_GROUPS`]).
pub fn encode_jobs_flags(b: &mut Vec<u8>, since: i64, flags: u8) {
    let at = begin(b, req::JOBS);
    b.i64le(since);
    if flags != 0 {
        b.push(flags);
    }
    end(b, at);
}

// ---------------------------------------------------------------- live samples

/// A decoded `D` frame: the series of the `L` frames that follow it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Directory {
    /// changes whenever the directory does (it only grows while a daemon runs)
    pub generation: u32,
    /// (name, scale) per series; an `L` frame's values are in this order
    pub series: Vec<(String, u32)>,
}

/// Decode a `D` payload (after the type byte).
pub fn decode_directory(payload: &[u8]) -> Result<Directory, Corrupt> {
    let mut r = Reader::new(payload);
    let generation = r.u32le()?;
    let n = r.u16le()?;
    let mut series = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let name = read_str16(&mut r)?.to_string();
        series.push((name, r.u32le()?));
    }
    Ok(Directory { generation, series })
}

/// A subscribe frame (`s`) with [`SUBSCRIBE_MS`] or no flags (0 sends the
/// `s` of every version, with no payload).
///
/// ```
/// let mut b = Vec::new();
/// bedside_proto::encode_subscribe(&mut b, bedside_proto::SUBSCRIBE_MS);
/// assert_eq!(b, [2, 0, 0, 0, b's', 1]);
/// ```
pub fn encode_subscribe(b: &mut Vec<u8>, flags: u8) {
    let at = begin(b, req::SUBSCRIBE);
    if flags != 0 {
        b.push(flags);
    }
    end(b, at);
}

/// When a live sample was taken ([`decode_live_time`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LiveTime {
    /// Unix seconds (rounded down), as every `L` frame carries them
    pub secs: i64,
    /// milliseconds past `secs` (0 to 999); None from a daemon that sent
    /// whole seconds only (older, or the client did not ask with
    /// [`SUBSCRIBE_MS`])
    pub millis: Option<u16>,
}

impl LiveTime {
    /// Unix milliseconds: `secs` × 1000 plus `millis` (0 when not sent),
    /// saturating.
    pub fn unix_ms(&self) -> i64 {
        self.secs.saturating_mul(1000).saturating_add(self.millis.unwrap_or(0) as i64)
    }

    /// As a [`SystemTime`], to the millisecond when the daemon sent them
    /// ([`system_time`] of `secs` at the far end of what it holds).
    pub fn system_time(&self) -> SystemTime {
        let t = system_time(self.secs);
        t.checked_add(Duration::from_millis(self.millis.unwrap_or(0) as u64)).unwrap_or(t)
    }
}

/// Decode an `L` payload (after the type byte) into `values` (cleared
/// first; [`NONE`] where missing); returns the sample time, Unix seconds.
/// An `L` frame may hold fewer values than the directory has series: the
/// ones after it are missing. Bytes after the values (the milliseconds of
/// [`SUBSCRIBE_MS`]) are not read: [`decode_live_time`] reads them.
pub fn decode_live(payload: &[u8], values: &mut Vec<i32>) -> Result<i64, Corrupt> {
    let mut r = Reader::new(payload);
    live_values(&mut r, values)
}

/// The time and values of an `L` payload; `r` is left after the values.
fn live_values(r: &mut Reader<'_>, values: &mut Vec<i32>) -> Result<i64, Corrupt> {
    let secs = r.i64le()?;
    let n = r.u16le()? as usize;
    if n * 4 > r.rest() {
        return Err(Corrupt);
    }
    values.clear();
    for _ in 0..n {
        values.push(r.i32le()?);
    }
    Ok(secs)
}

/// [`decode_live`], with the milliseconds that a daemon sends a client
/// that subscribed with [`SUBSCRIBE_MS`]: a `u16` (0 to 999) after the
/// values. Corrupt when it is over 999; bytes after it are reserved (and
/// one byte alone is not read).
///
/// ```
/// use bedside_proto::{LiveTime, codec::Put};
/// let mut p = Vec::new();
/// p.i64le(1_800_000_000);
/// p.u16le(1);
/// p.i32le(42);
/// let mut v = Vec::new();
/// assert_eq!(bedside_proto::decode_live_time(&p, &mut v).unwrap(), LiveTime { secs: 1_800_000_000, millis: None });
/// p.u16le(250);
/// let t = bedside_proto::decode_live_time(&p, &mut v).unwrap();
/// assert_eq!((t.millis, t.unix_ms(), v), (Some(250), 1_800_000_000_250, vec![42]));
/// ```
pub fn decode_live_time(payload: &[u8], values: &mut Vec<i32>) -> Result<LiveTime, Corrupt> {
    let mut r = Reader::new(payload);
    let secs = live_values(&mut r, values)?;
    let millis = if r.rest() >= 2 {
        let ms = r.u16le()?;
        if ms > 999 {
            return Err(Corrupt);
        }
        Some(ms)
    } else {
        None
    };
    Ok(LiveTime { secs, millis })
}

/// An `L` frame: time `secs`, `values` (stored integers, [`NONE`] where
/// missing), and with `millis` (for a client that asked with
/// [`SUBSCRIBE_MS`]) the `u16` of milliseconds after them.
pub fn encode_live(b: &mut Vec<u8>, secs: i64, millis: Option<u16>, values: impl ExactSizeIterator<Item = i32>) {
    let at = begin(b, resp::LIVE);
    b.i64le(secs);
    b.u16le(values.len().min(u16::MAX as usize) as u16);
    for v in values.take(u16::MAX as usize) {
        b.i32le(v);
    }
    if let Some(ms) = millis {
        b.u16le(ms.min(999));
    }
    end(b, at);
}

// ---------------------------------------------------------------- addresses and limits

/// Split `host:port` (IPv6 in brackets); the port defaults to `default_port`.
pub fn split_host_port(addr: &str, default_port: u16) -> (String, u16) {
    if let Some(rest) = addr.strip_prefix('[')
        && let Some(close) = rest.find(']')
    {
        let host = &rest[..close];
        let port = rest[close + 1..].strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
        return (host.to_string(), port);
    }
    match addr.rfind(':') {
        // a bare IPv6 address has several colons and no port
        Some(i) if addr[..i].contains(':') => (addr.to_string(), default_port),
        Some(i) => (addr[..i].to_string(), addr[i + 1..].parse().unwrap_or(default_port)),
        None => (addr.to_string(), default_port),
    }
}

/// Validate a client's query before any arithmetic on it. Every field comes
/// from the socket or the TCP port, so extreme times must not overflow, and
/// the answer must fit in one frame rather than allocate without bound.
/// The CLI applies the same rule when it reads the data files itself.
pub fn check_query<N: AsRef<[u8]>>(start: i64, stop: i64, step: u32, names: &[N]) -> Result<(), &'static str> {
    if !sane_time(start) || !sane_time(stop) || stop <= start {
        return Err("BadRange");
    }
    let span = (stop - start) as u64;
    let step = step.max(1) as u64;
    // the answer holds the rounded-up count (QueryResult::new), and clients
    // refuse an answer of more than MAX_BUCKETS
    let nb = span.div_ceil(step);
    if nb > MAX_BUCKETS {
        return Err("BadRange");
    }
    // 'R' frame: type, start, step, nb, tier, count, then per series its
    // name, scale and 16 bytes per bucket
    let mut size: u64 = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for nm in names {
        size += 2 + nm.as_ref().len() as u64 + 4 + nb * 16;
    }
    if size > MAX_FRAME as u64 {
        return Err("TooLarge");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The xorshift64* of bedside's fuzz tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            if n == 0 { 0 } else { self.next() % n }
        }
    }

    #[test]
    fn directory_and_live_frames() {
        let mut b = Vec::new();
        b.u32le(7);
        b.u16le(2);
        str16(&mut b, "cpu");
        b.u32le(10);
        str16(&mut b, "mem.used");
        b.u32le(1);
        let d = decode_directory(&b).unwrap();
        assert_eq!(d, Directory { generation: 7, series: vec![("cpu".into(), 10), ("mem.used".into(), 1)] });
        assert!(decode_directory(&b[..b.len() - 1]).is_err());
        let mut l = Vec::new();
        l.i64le(1_800_000_000);
        l.u16le(2);
        l.i32le(123);
        l.i32le(NONE);
        let mut v = vec![9];
        assert_eq!(decode_live(&l, &mut v).unwrap(), 1_800_000_000);
        assert_eq!(v, [123, NONE]);
        // the milliseconds of SUBSCRIBE_MS after the values; one stray
        // byte is not read, a value over 999 is corrupt
        assert_eq!(decode_live_time(&l, &mut v).unwrap(), LiveTime { secs: 1_800_000_000, millis: None });
        let mut m = l.clone();
        m.push(7);
        assert_eq!(decode_live_time(&m, &mut v).unwrap().millis, None);
        let mut m = l.clone();
        m.u16le(999);
        let t = decode_live_time(&m, &mut v).unwrap();
        assert_eq!((t.millis, t.unix_ms(), decode_live(&m, &mut v).unwrap()), (Some(999), 1_800_000_000_999, 1_800_000_000));
        assert_eq!(t.system_time(), UNIX_EPOCH + Duration::from_millis(1_800_000_000_999));
        m.push(0xff);
        assert_eq!(decode_live_time(&m, &mut v).unwrap().millis, Some(999));
        let mut m = l.clone();
        m.u16le(1000);
        assert!(decode_live_time(&m, &mut v).is_err());
        // decode_live reads the values only, as in 0.3.0
        assert_eq!(decode_live(&m, &mut v).unwrap(), 1_800_000_000);
        // before 1970: the milliseconds count forward from the second
        let neg = LiveTime { secs: -2, millis: Some(500) };
        assert_eq!((neg.unix_ms(), neg.system_time()), (-1500, UNIX_EPOCH - Duration::from_millis(1500)));
        // encode_live writes the same bytes, with or without milliseconds
        let mut e = Vec::new();
        encode_live(&mut e, 1_800_000_000, None, [123, NONE].into_iter());
        assert_eq!((e[4], &e[5..]), (resp::LIVE, &l[..]));
        e.clear();
        encode_live(&mut e, 1_800_000_000, Some(250), [123, NONE].into_iter());
        assert_eq!(u32::from_le_bytes(e[..4].try_into().unwrap()) as usize + 4, e.len());
        assert_eq!(&e[5..e.len() - 2], &l[..]);
        assert_eq!(decode_live_time(&e[5..], &mut v).unwrap(), LiveTime { secs: 1_800_000_000, millis: Some(250) });
        // docs/PROTOCOL.md's example frames
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        e.clear();
        encode_live(&mut e, 1_800_000_000, Some(250), [123, 2048].into_iter());
        assert_eq!(hex(&e), "150000004c00d2496b0000000002007b00000000080000fa00");
        e.clear();
        encode_live(&mut e, 1_800_000_000, None, [123, 2048].into_iter());
        assert_eq!(hex(&e), "130000004c00d2496b0000000002007b00000000080000");
        let mut s = Vec::new();
        encode_subscribe(&mut s, 0);
        assert_eq!(s, [1, 0, 0, 0, b's']);
        l[8] = 200;
        assert!(decode_live(&l, &mut v).is_err());
    }

    #[test]
    fn result_frame_round_trip() {
        let mut res = QueryResult::new(&["cpu", "mem.used"], 1000, 1060, 10, "raw");
        res.series[0].scale = 10;
        res.series[0].aggs[0].add_raw(55);
        res.series[0].aggs[0].add_raw(65);
        let mut b = Vec::new();
        encode_result(&mut b, &res);
        let n = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
        assert_eq!(n + 4, b.len());
        assert_eq!(b[4], b'R');
        let f = decode_result(&b[5..]).unwrap();
        assert_eq!(f.nb, 6);
        assert_eq!(f.tier, "raw");
        let cpu = f.find("cpu").unwrap();
        assert_eq!(cpu.scale, 10);
        assert_eq!(cpu.b[0].n, 2);
        assert_eq!(cpu.b[0].avg, 60);
        assert_eq!(cpu.b[1].avg, NONE);
    }

    type Plain = Vec<(String, u32, Vec<(i32, i32, i32, i32)>)>;

    fn buckets(f: &RFrame) -> Plain {
        f.series.iter().map(|s| (s.name.clone(), s.scale, s.b.iter().map(|b| (b.n, b.min, b.avg, b.max)).collect())).collect()
    }

    /// `C` decodes to the same buckets as `R`: leading, inner and trailing
    /// empty buckets, negative and extreme values, an unknown series.
    #[test]
    fn compact_frame_matches_result_frame() {
        let mut res = QueryResult::new(&["cpu", "t", "gone"], 1000, 1200, 10, "raw");
        res.series[0].scale = 10;
        for (i, v) in [(2, 5), (2, 9), (3, 7), (7, -40), (12, 1000), (13, 1000), (19, 3)] {
            res.series[0].aggs[i].add_raw(v);
        }
        res.series[1].scale = 1;
        for (i, a) in res.series[1].aggs.iter_mut().enumerate() {
            a.add_raw(if i % 2 == 0 { i32::MAX as i64 } else { NONE as i64 + 1 });
        }
        let (mut r, mut c) = (Vec::new(), Vec::new());
        encode_result(&mut r, &res);
        encode_result_compact(&mut c, &res, None);
        assert_eq!(c[4], b'C');
        let n = u32::from_le_bytes(c[..4].try_into().unwrap()) as usize;
        assert_eq!(n + 4, c.len());
        let (fr, fc) = (decode_result(&r[5..]).unwrap(), decode_any(c[4], &c[5..]).unwrap());
        assert_eq!((fc.start, fc.step, fc.nb, fc.tier.as_str()), (fr.start, fr.step, fr.nb, fr.tier.as_str()));
        assert_eq!(buckets(&fc), buckets(&fr));
    }

    /// A dense series of far-apart values packs worse than `R`: the answer
    /// is then `R`, so it is never larger than `check_query` allows.
    #[test]
    fn compact_falls_back_to_result_when_larger() {
        let mut res = QueryResult::new(&["x"], 0, 40, 1, "raw");
        res.series[0].scale = 1;
        // 17 bytes a bucket: gap, n, avg step, avg - min, max - avg
        let hi = i32::MAX as i64;
        for (i, a) in res.series[0].aggs.iter_mut().enumerate() {
            *a = Agg { n: hi, min: -hi, max: hi, sum: if i % 2 == 0 { hi } else { -hi } as f64 * hi as f64 };
        }
        let mut c = Vec::new();
        encode_result_compact(&mut c, &res, None);
        assert_eq!(c[4], b'R');
        let mut r = Vec::new();
        encode_result(&mut r, &res);
        assert_eq!(c, r);
    }

    #[test]
    fn compact_frame_rejects_corrupt_input() {
        let mut res = QueryResult::new(&["cpu"], 1000, 1100, 10, "raw");
        res.series[0].aggs[3].add_raw(5);
        let mut c = Vec::new();
        encode_result_compact(&mut c, &res, None);
        let p = &c[5..];
        for cut in 0..p.len() {
            assert!(decode_compact(&p[..cut]).is_err(), "cut at {cut}");
        }
        // too many buckets claimed
        let mut big = p.to_vec();
        big[12..16].copy_from_slice(&(MAX_BUCKETS as u32 + 1).to_le_bytes());
        assert!(decode_compact(&big).is_err());
        // a gap past the end, then trailing bytes
        // header 23 bytes, then "cpu" str16, scale, len: the body is
        // gap 3, n, avg, avg - min, max - avg, trailing gap 6
        let body = 23 + 5 + 4 + 4;
        assert_eq!(&p[body..], [3, 1, 10, 0, 0, 6]);
        let mut gap = p.to_vec();
        gap[body] = 11;
        assert!(decode_compact(&gap).is_err());
        // a series body with a byte after its last bucket
        let mut extra = p.to_vec();
        extra[body - 4..body].copy_from_slice(&7u32.to_le_bytes());
        extra.push(0);
        assert!(decode_compact(&extra).is_err());
    }

    /// A hostile daemon: 65535 series of one gap of 200k buckets each is about
    /// 13 bytes a series on the wire but 210 GB decoded. It must be refused
    /// before any bucket is allocated, while the largest answer check_query
    /// lets the server send still decodes.
    #[test]
    fn compact_frame_rejects_bucket_bomb() {
        fn frame(ns: u16, nb: u32) -> Vec<u8> {
            let mut b = Vec::new();
            b.i64le(0);
            b.u32le(1);
            b.u32le(nb);
            str16(&mut b, "raw");
            b.u16le(ns);
            for _ in 0..ns {
                str16(&mut b, "x");
                b.u32le(1);
                let mut body = Vec::new();
                body.varint(nb as u64);
                b.u32le(body.len() as u32);
                b.extend_from_slice(&body);
            }
            b
        }
        let bomb = frame(u16::MAX, MAX_BUCKETS as u32);
        assert!(bomb.len() < 1 << 20);
        assert!(decode_compact(&bomb).is_err());
        // the most check_query allows for 5 one-letter series still decodes
        let names = ["a"; 5];
        let nb = ((MAX_FRAME as u64 - 24) / 5 / (2 + 1 + 4 + 16)).min(MAX_BUCKETS) as u32;
        assert!(check_query(0, nb as i64, 1, &names).is_ok());
        let ok = decode_compact(&frame(5, nb)).unwrap();
        assert_eq!(ok.series.len(), 5);
        assert!(ok.series.iter().all(|s| s.b.len() == nb as usize && s.b.iter().all(|b| b.n == 0)));
    }

    /// Regression: an `R` frame with no series and a bucket count of 4e9 (23
    /// bytes from a hostile daemon) decoded, and the TUI's history fill and
    /// the fleet's `on_result` then looped 4e9 times.
    #[test]
    fn result_frame_refuses_more_buckets_than_a_query_may_ask_for() {
        let mut b = Vec::new();
        b.i64le(0);
        b.u32le(1);
        b.u32le(u32::MAX);
        str16(&mut b, "raw");
        b.u16le(0);
        assert!(decode_result(&b).is_err());
        b[12..16].copy_from_slice(&(MAX_BUCKETS as u32 + 1).to_le_bytes());
        assert!(decode_result(&b).is_err());
        b[12..16].copy_from_slice(&(MAX_BUCKETS as u32).to_le_bytes());
        assert_eq!(decode_result(&b).unwrap().nb as u64, MAX_BUCKETS);
    }

    /// Fuzz the answer decoders as the chunk fuzzers do: random and mutated
    /// `R` and `C` payloads never panic, and whatever decodes is consistent
    /// (every series holds `nb` buckets, `nb` within the query limit), so
    /// clients may index and loop over it.
    #[test]
    fn fuzz_result_decoders() {
        let mut res = QueryResult::new(&["cpu", "mem.used", "g"], 1000, 1300, 10, "raw");
        for (i, v) in [(0, 5), (3, -9), (4, 1 << 20), (29, 7)] {
            res.series[0].aggs[i].add_raw(v);
            res.series[1].aggs[29 - i].add_raw(v);
        }
        let (mut r, mut c) = (Vec::new(), Vec::new());
        encode_result(&mut r, &res);
        encode_result_compact(&mut c, &res, None);
        assert_eq!((r[4], c[4]), (resp::RESULT, resp::COMPACT));
        let seeds = [r[5..].to_vec(), c[5..].to_vec()];
        let mut rng = Rng(0xF1EE7);
        let mut decoded = 0;
        for i in 0..100_000u32 {
            let base = &seeds[(i % 2) as usize];
            let mut p = base.clone();
            if rng.below(8) == 0 {
                p = (0..rng.below(64)).map(|_| rng.next() as u8).collect();
            } else {
                for _ in 0..1 + rng.below(4) {
                    let k = rng.below(p.len().max(1) as u64) as usize;
                    match rng.below(5) {
                        0 if k < p.len() => p[k] = rng.next() as u8,
                        // bucket count and series count, the fields that size allocations
                        1 if p.len() >= 16 => p[12 + rng.below(4) as usize] = rng.next() as u8,
                        2 if p.len() >= 23 => p[21 + rng.below(2) as usize] = rng.next() as u8,
                        3 => p.truncate(k),
                        _ => p.insert(k.min(p.len()), rng.next() as u8),
                    }
                }
            }
            for ty in [resp::RESULT, resp::COMPACT] {
                if let Ok(f) = decode_any(ty, &p) {
                    decoded += 1;
                    assert!(f.nb as u64 <= MAX_BUCKETS);
                    assert!(f.series.iter().all(|s| s.b.len() == f.nb as usize));
                    assert!(f.series.len() as u64 * f.nb as u64 <= MAX_FRAME as u64 / 16);
                }
            }
        }
        assert!(decoded > 1000, "the mutations should still decode sometimes ({decoded})");
    }

    #[test]
    fn bucket_stats_and_times() {
        let mut res = QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        res.series[0].scale = 10;
        for v in [50, 70, 60] {
            res.series[0].aggs[1].add_raw(v);
        }
        let f = RFrame::from_result(&res);
        let s = f.find("cpu").unwrap();
        assert_eq!(s.bucket(0), None);
        assert_eq!(s.bucket(1), Some(BucketStats { n: 3, min: 5.0, avg: 6.0, max: 7.0 }));
        assert_eq!(s.bucket(2), None);
        assert_eq!((f.bucket_start(1), f.bucket_time(1), f.step_duration()), (1030, UNIX_EPOCH + Duration::from_secs(1030), Duration::from_secs(30)));
        let all: Vec<_> = f.buckets("cpu").collect();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].0, UNIX_EPOCH + Duration::from_secs(1030));
        assert_eq!(all[1].1.map(|b| b.n), Some(3));
        assert_eq!(f.buckets("nope").count(), 0);
        assert_eq!(align(1000, 1060, 30), (990, 1080));
        assert_eq!(align(990, 1080, 30), (990, 1080));
        assert_eq!(align(5, 6, 0), (5, 6));
        for t in [-3_i64, -1, 0, 1, 1_800_000_000] {
            assert_eq!(unix_secs(system_time(t)), t);
        }
        assert_eq!(unix_secs(UNIX_EPOCH - Duration::from_millis(1500)), -2);
        assert_eq!(unix_secs(UNIX_EPOCH + Duration::from_millis(1500)), 1);
    }

    #[test]
    fn host_port() {
        assert_eq!(split_host_port("100.1.2.3:7788", 7777), ("100.1.2.3".into(), 7788));
        assert_eq!(split_host_port("nas.example", 7777), ("nas.example".into(), 7777));
        assert_eq!(split_host_port("[::1]:9", 7777), ("::1".into(), 9));
        assert_eq!(split_host_port("::1", 7777), ("::1".into(), 7777));
    }

    /// The exact bytes of an `R` and a `C` frame (raw names, a scale of 0,
    /// empty and trailing empty buckets), so a refactor of the encoders
    /// cannot change what goes on the wire.
    #[test]
    fn result_frames_are_byte_for_byte_stable() {
        let mut res = QueryResult::new(&["cpu", "mem.used", "x"], 1000, 1080, 10, "1m");
        res.series[0].scale = 10;
        for v in [55, 65, -3] {
            res.series[0].aggs[1].add_raw(v);
        }
        res.series[0].aggs[5].add_raw(1 << 40);
        res.series[1].scale = 1;
        res.series[1].aggs[0].add_raw(7);
        let raw: [&[u8]; 3] = [b"cpu", b"\xff\xfe", b"x"];
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let mut r = Vec::new();
        encode_result_raw(&mut r, &res, Some(&raw));
        let mut c = Vec::new();
        encode_result_compact(&mut c, &res, Some(&raw));
        let mut c2 = Vec::new();
        encode_result_compact(&mut c2, &res, None);
        assert_eq!(
            hex(&r),
            "af01000052e8030000000000000a000000080000000200316d030003006370750a0000000000000000000080000000800000008003000000fdffffff270000004100000000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008001000000ffffff7fffffff7fffffff7f00000000000000800000008000000080000000000000008000000080000000800200fffe010000000100000007000000070000000700000000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008000000000000000800000008000000080010078010000000000000000000080000000800000008000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008000000000000000800000008000000080"
        );
        assert_eq!(
            hex(&c),
            "5100000043e8030000000000000a000000080000000200316d030003006370750a0000000f00000001034e54340301b0ffffff0f0000020200fffe010000000600000000010e000007010078010000000100000008"
        );
        assert_eq!(
            hex(&c2),
            "5700000043e8030000000000000a000000080000000200316d030003006370750a0000000f00000001034e54340301b0ffffff0f00000208006d656d2e75736564010000000600000000010e000007010078010000000100000008"
        );
    }
}
