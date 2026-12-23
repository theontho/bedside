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
//! proto::empty_frame(&mut out, req::INFO);
//! proto::subscribe_frame(&mut out);
//! // a history query: CPU and memory over an hour, 60 s buckets
//! proto::query_frame(&mut out, 1_800_000_000, 1_800_003_600, 60, &["cpu", "mem.used"]);
//! assert_eq!(&out[..5], &[1, 0, 0, 0, b'i']);
//! assert!(proto::check_query(1_800_000_000, 1_800_003_600, 60, &["cpu", "mem.used"]).is_ok());
//! ```
//!
//! # Frames and payloads: the naming rule
//!
//! Every function names which of the two it handles:
//!
//! - `*_frame` (and [`Subscribe::frame`]) **appends a whole frame** to a
//!   buffer: the length, the type and the payload, ready for the socket or
//!   for bedside-client's `Client::request`. Never wrap its output in
//!   another frame. [`frame`] wraps a payload built by hand, and
//!   [`empty_frame`] writes one without a payload.
//! - `decode*` and `parse*` read **a payload**: the bytes after the type
//!   byte, as a connection hands a frame out (or [`split_frame`] cuts it).
//! - `write*` write **a text answer's payload** (`H`, `T`, `V`, `Y`,
//!   ...); wrap it with [`frame`] to send it.
//!
//! [`check_request`] runs the decoder of a request's type on its payload,
//! as a daemon does before it answers: what a test double of a daemon
//! should accept.
//!
//! # Versions
//!
//! The protocol's version is [`VERSION`]. Every connection starts with the
//! hello ([`auth::hello_frame`]), which carries the client's version; the
//! daemon's challenge ([`auth::parse_challenge`]) carries its own. Where
//! they differ the daemon answers an `E` that says which side to upgrade
//! ([`auth::err::CLIENT_TOO_OLD`], [`auth::parse_version_error`]), and a
//! client stops at a challenge of another version: neither side guesses at
//! the other's frames. Within one protocol version, daemons only add info
//! keys, series, JSON and text fields and error names; a client ignores
//! what it does not know, and treats a missing series as "not measured
//! here". This crate's own version follows bedside's: it is released with
//! each bedside version, and its API may change between minor versions
//! until 1.0. docs/PROTOCOL.md, "Versions", has the details.
//!
//! # Compatibility of the types
//!
//! The decoded answers (such as [`events::Event`],
//! [`listening::Listener`], [`RFrame`]) and the request structs that may
//! grow ([`Subscribe`]) are `#[non_exhaustive]`:
//! a later version may add fields and variants without breaking a build.
//! Match their enums with a `_` arm, and build them with their
//! constructors (`new`, which takes what has no default) or from
//! `Default`, then set the rest with their `with_<field>` methods, one per
//! public field. A text or list field's takes anything that converts
//! into it (`with_label("F0Ac")`), a number's the number itself, and an
//! optional field's takes the value (`with_max(5000.0)` sets `max` to
//! `Some(5000.0)`):
//!
//! ```
//! use bedside_proto::sensors::{Group, Reading, Sensors, Unit, Value};
//!
//! let fan = Reading::new(Group::Fans, "F0Ac", Unit::Rpm, Value::Number(1200.0)).with_max(5000.0);
//! let s = Sensors::default().with_t(1_800_000_000).with_readings([fan]);
//! assert_eq!(s.readings[0].fraction(), Some(0.24));
//! ```
//!
//! The wire's
//! fixed values ([`Bucket`], [`LiveTime`]) and the encoder's inputs
//! ([`QueryResult`], [`Agg`]) are plain structs. [`changes::Cursor`] is
//! opaque.
#![warn(missing_docs)]

/// `with_<field>` builders for a non_exhaustive struct with public
/// fields: `with_fields!(Type { with_x => x: T, with_n => n = u32 } opt {
/// with_y => y: U, with_m => m = i64 })`. `x: T` takes `impl Into<T>`
/// (texts, lists); `n = u32` takes the type itself, so that an integer
/// literal infers it. In `opt`, the field is an `Option` of the type and
/// is set to `Some`.
macro_rules! with_fields {
    ($ty:ident { $($with:ident => $field:ident $sep:tt $fty:ty),* $(,)? } $(opt { $($owith:ident => $ofield:ident $osep:tt $ofty:ty),* $(,)? })?) => {
        impl $ty {
            $( with_fields!(@plain $ty, $with, $field $sep $fty); )*
            $($( with_fields!(@opt $ty, $owith, $ofield $osep $ofty); )*)?
        }
    };
    (@plain $ty:ident, $with:ident, $field:ident : $fty:ty) => {
        #[doc = concat!("This, with [`", stringify!($field), "`](Self::", stringify!($field), ") set to `v` (to build one in a test or a fake daemon).")]
        #[must_use]
        pub fn $with(mut self, v: impl Into<$fty>) -> $ty {
            self.$field = v.into();
            self
        }
    };
    (@plain $ty:ident, $with:ident, $field:ident = $fty:ty) => {
        #[doc = concat!("This, with [`", stringify!($field), "`](Self::", stringify!($field), ") set to `v` (to build one in a test or a fake daemon).")]
        #[must_use]
        pub fn $with(mut self, v: $fty) -> $ty {
            self.$field = v;
            self
        }
    };
    (@opt $ty:ident, $with:ident, $field:ident : $fty:ty) => {
        #[doc = concat!("This, with [`", stringify!($field), "`](Self::", stringify!($field), ") set to `Some(v)` (to build one in a test or a fake daemon).")]
        #[must_use]
        pub fn $with(mut self, v: impl Into<$fty>) -> $ty {
            self.$field = Some(v.into());
            self
        }
    };
    (@opt $ty:ident, $with:ident, $field:ident = $fty:ty) => {
        #[doc = concat!("This, with [`", stringify!($field), "`](Self::", stringify!($field), ") set to `Some(v)` (to build one in a test or a fake daemon).")]
        #[must_use]
        pub fn $with(mut self, v: $fty) -> $ty {
            self.$field = Some(v);
            self
        }
    };
}

pub mod auth;
pub mod changes;
pub mod codec;
pub mod events;
pub mod info;
pub mod json;
pub mod listening;
pub mod marks;
pub mod procs;
pub mod query;
pub mod sensors;
pub mod series;
pub mod storage;
pub mod top_procs;

/// The README's example, compiled as a doctest.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use codec::{Corrupt, Put, Reader};
pub use query::{Agg, QueryResult, SeriesResult};

/// Largest frame a daemon sends (length field; type and payload).
pub const MAX_FRAME: u32 = 16 << 20;
/// Largest frame a daemon accepts from a client.
pub const MAX_REQUEST: u32 = 1 << 20;
/// The protocol version: in every hello and challenge ([`auth`]), and
/// `proto=` in the info.
///
/// 2: TCP authentication (`a`/`A`, `h`/`K`; see [`auth`])
/// 3: the history query is `c`, answered by `C` (packed buckets), or by
/// `R` when that is no larger; `q` is gone
/// 4 (bedside 0.4.0): every connection starts with a versioned hello; a
/// token always sets up an encrypted session (the HMAC response `h` is
/// gone); live sample times are milliseconds; history answers are `C`
/// only; `s`, `p` and `t` carry fixed payloads
pub const VERSION: u32 = 4;
/// Most buckets one query may ask for.
pub const MAX_BUCKETS: u64 = 200_000;
/// Default TCP port of bedside.
pub const PORT_DEFAULT: u16 = 7777;
/// A missing value in `L` frames and empty buckets of `C`.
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
    /// u8 flags: live samples (answer `D`, then `L` every sample, and `H`
    /// events with [`crate::SUBSCRIBE_EVENTS`]; see [`crate::Subscribe`])
    pub const SUBSCRIBE: u8 = b's';
    /// history (answer `C`; see [`crate::query_frame`])
    pub const QUERY: u8 = b'c';
    /// u8 sort key, u16 rows, u16 count, count × u32 pid: top processes,
    /// or those of the pids listed (answer `P`, text; see [`crate::procs`])
    pub const PROCS: u8 = b'p';
    /// no payload: sensor list (answer `N`, text)
    pub const SENSORS: u8 = b'n';
    /// no payload: re-read `[retention]` and `[budget]` from the daemon's
    /// config file (answer `O`, text). Local socket or pipe only: a TCP
    /// client gets `E` "LocalOnly".
    pub const RELOAD: u8 = b'l';
    /// u16 count, count × str16 environment variable name: the listening
    /// TCP and UDP sockets and their processes (answer `T`, text; see
    /// [`crate::listening`], [`crate::listening::request_frame`])
    pub const LISTENING: u8 = b't';
    /// no payload: what a planner of `[retention]` and `[budget]` needs
    /// (answer `V`, text; see [`crate::storage`]). Daemons with
    /// `storage_cfg=1` in their info (built with storage); local socket or
    /// pipe only: a TCP client gets `E` "LocalOnly".
    pub const STORAGE: u8 = b'v';
    /// text payload ([`crate::storage::set_frame`]): set `[retention]`
    /// and `[budget]` keys; the daemon writes them into its config file and
    /// reloads (answer `O`, as [`RELOAD`]). Daemons with `storage_cfg=1`;
    /// local socket or pipe only.
    pub const SET_STORAGE: u8 = b'u';
    /// a 40-byte cursor ([`crate::changes::Cursor`]): what changed since
    /// the sync that handed it out (answer `Y`, text; see
    /// [`crate::changes`])
    pub const CHANGES: u8 = b'y';
    /// i64 start, i64 end (Unix seconds, exclusive): the names of the series
    /// recorded in that time, those no longer live included (answer `R`;
    /// see [`crate::names_request_frame`]). Daemons with `names` in their
    /// `caps` ([`crate::info::CAP_NAMES`]).
    pub const NAMES: u8 = b'r';
    /// i64 start, i64 end (Unix seconds, exclusive): the marks in that time
    /// (answer `M`; see [`crate::marks`]). Daemons with `marks` in their
    /// `caps` ([`crate::info::CAP_MARKS`]).
    pub const MARKS: u8 = b'm';
    /// text: keep it as a note on now (answer `M`, that mark; see
    /// [`crate::marks::add_frame`]). Daemons with `marks` in their `caps`;
    /// local socket or pipe only: a TCP client gets `E` "LocalOnly".
    pub const ADD_MARK: u8 = b'w';
    /// i64 start, i64 end (Unix seconds, exclusive): recorded periodic top
    /// process snapshots in `[start, end)` (answer `J`; see
    /// [`crate::top_procs`]). Daemons with `top-procs` in their `caps`
    /// ([`crate::info::CAP_TOP_PROCS`]).
    pub const TOP_PROCS: u8 = b'j';
}

/// Answer types (daemon to client).
pub mod resp {
    /// text, `key=value` lines (see [`crate::info`])
    pub const INFO: u8 = b'I';
    /// u32 generation, u16 n, n × (str16 name, u32 scale): the live series
    pub const DIRECTORY: u8 = b'D';
    /// i64 t (Unix milliseconds), u16 n, n × i32 value: one live sample
    /// (see [`crate::decode_live`])
    pub const LIVE: u8 = b'L';
    /// a history answer, packed buckets (see [`crate::history_frame`])
    pub const COMPACT: u8 = b'C';
    /// text: an error name, instead of the expected answer
    pub const ERR: u8 = b'E';
    /// text: top processes
    pub const PROCS: u8 = b'P';
    /// text: sensors
    pub const SENSORS: u8 = b'N';
    /// text: the retention and budgets now in use
    pub const RELOADED: u8 = b'O';
    /// text: listening sockets (see [`crate::listening`])
    pub const LISTENING: u8 = b'T';
    /// text: storage facts (see [`crate::storage`])
    pub const STORAGE: u8 = b'V';
    /// text: events, on a subscription that asked for them
    /// ([`crate::SUBSCRIBE_EVENTS`], [`crate::events`]); not an answer
    pub const EVENTS: u8 = b'H';
    /// text: what changed since a cursor (see [`crate::changes`])
    pub const CHANGES: u8 = b'Y';
    /// u16 n, n × str16: series names (see [`crate::decode_names`])
    pub const NAMES: u8 = b'R';
    /// text: marks (see [`crate::marks`])
    pub const MARKS: u8 = b'M';
    /// text: recorded periodic top-process snapshots (see [`crate::top_procs`])
    pub const TOP_PROCS: u8 = b'J';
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
    /// `l` over TCP: served on the local socket or pipe only
    pub const LOCAL_ONLY: &str = "LocalOnly";
    /// `l` when the daemon's config file could not be read or applied
    pub const RELOAD_FAILED: &str = "ReloadFailed";
    /// `u` when the daemon could not write its config file (or the result
    /// would not load); nothing was changed
    pub const SAVE_FAILED: &str = "SaveFailed";
    /// admission refused: the daemon or a connection quota is full
    pub const FULL: &str = "Full";
    /// the daemon's system failed the request: no randomness for a
    /// challenge (`a`), no socket table to read (`t`)
    pub const SYS: &str = "Sys";
}

/// The exit status of `bedside connect --stdio` when no daemon runs on its
/// host (EX_UNAVAILABLE: no socket or pipe, or nothing listening on it);
/// any other failure exits with 1.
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

/// A complete frame with an empty payload: the requests that carry
/// nothing (`i`, `n`, `l`, `v`).
pub fn empty_frame(b: &mut Vec<u8>, ty: u8) {
    let at = begin(b, ty);
    end(b, at);
}

/// A complete frame of type `ty` around `payload`: for a payload built by
/// hand. The `*_frame` encoders already write whole frames; do not wrap
/// their output again.
pub fn frame(b: &mut Vec<u8>, ty: u8, payload: &[u8]) {
    let at = begin(b, ty);
    b.extend_from_slice(payload);
    end(b, at);
}

/// One whole frame's type and payload; None unless `frame` is exactly one
/// frame (its length field matches the bytes that follow).
///
/// ```
/// use bedside_proto as proto;
///
/// let mut b = Vec::new();
/// proto::changes::request_frame(&mut b, &proto::changes::Cursor::NONE);
/// let (ty, payload) = proto::split_frame(&b).unwrap();
/// assert_eq!((ty, proto::changes::decode_request(payload).unwrap()), (proto::req::CHANGES, proto::changes::Cursor::NONE));
/// // a frame wrapped in another frame decodes as neither
/// let mut twice = Vec::new();
/// proto::frame(&mut twice, proto::req::CHANGES, &b);
/// assert!(proto::changes::decode_request(proto::split_frame(&twice).unwrap().1).is_err());
/// ```
pub fn split_frame(frame: &[u8]) -> Option<(u8, &[u8])> {
    let (len, rest) = frame.split_first_chunk::<4>()?;
    if u32::from_le_bytes(*len) as usize != rest.len() {
        return None;
    }
    let (&ty, payload) = rest.split_first()?;
    Some((ty, payload))
}

/// Check a request's payload as a daemon does before it answers: Err
/// with the [`err`] name a daemon answers with ([`err::CORRUPT`] for a
/// payload that is not the request's fields, [`err::BAD_RANGE`] or
/// [`err::TOO_LARGE`] for a query [`check_query`] refuses, the
/// [`auth::err`] names for a hello of another version,
/// [`err::UNKNOWN_REQUEST`] for a type no daemon knows). It runs the
/// same decoders the daemon does; whether the daemon then serves the
/// request (a TCP client's `l`, `v`, `u`) is the daemon's to say.
///
/// ```
/// use bedside_proto::{self as proto, err, req};
///
/// assert_eq!(proto::check_request(req::CHANGES, &[0; 40]), Ok(()));
/// assert_eq!(proto::check_request(req::CHANGES, &[0; 39]), Err(err::CORRUPT));
/// assert_eq!(proto::check_request(req::INFO, b"x"), Err(err::CORRUPT));
/// assert_eq!(proto::check_request(req::SUBSCRIBE, &[0x80]), Err(err::CORRUPT));
/// assert_eq!(proto::check_request(b'?', &[]), Err(err::UNKNOWN_REQUEST));
/// ```
pub fn check_request(ty: u8, payload: &[u8]) -> Result<(), &'static str> {
    let corrupt = |_| err::CORRUPT;
    match ty {
        auth::req::HELLO => {
            if let Some(e) = auth::version_error(auth::hello_version(payload)) {
                return Err(e);
            }
            if payload.len() != 4 {
                return Err(auth::err::CORRUPT);
            }
        }
        auth::req::KEY_EXCHANGE => {
            auth::parse_key_exchange(payload).map_err(|_| auth::err::CORRUPT)?;
        }
        req::INFO | req::SENSORS | req::RELOAD | req::STORAGE => {
            if !payload.is_empty() {
                return Err(err::CORRUPT);
            }
        }
        req::SUBSCRIBE => {
            Subscribe::decode(payload).map_err(corrupt)?;
        }
        req::QUERY => {
            let q = decode_query(payload).map_err(corrupt)?;
            check_query(q.start, q.stop, q.step.max(1), &q.names).map_err(QueryError::name)?;
        }
        req::PROCS => {
            procs::decode_request(payload).map_err(corrupt)?;
        }
        req::LISTENING => {
            listening::decode_request(payload).map_err(corrupt)?;
        }
        req::SET_STORAGE => {
            storage::decode_set(payload).map_err(corrupt)?;
        }
        req::CHANGES => {
            changes::decode_request(payload).map_err(corrupt)?;
        }
        req::NAMES => {
            let (start, stop) = decode_names_request(payload).map_err(corrupt)?;
            check_query::<&[u8]>(start, stop, u32::MAX, &[]).map_err(QueryError::name)?;
        }
        req::MARKS => {
            let (start, stop) = marks::decode_request(payload).map_err(corrupt)?;
            check_query::<&[u8]>(start, stop, u32::MAX, &[]).map_err(QueryError::name)?;
        }
        req::ADD_MARK => {
            marks::decode_add(payload).map_err(corrupt)?;
        }
        req::TOP_PROCS => {
            let (start, stop) = top_procs::decode_request(payload).map_err(corrupt)?;
            check_query::<&[u8]>(start, stop, u32::MAX, &[]).map_err(QueryError::name)?;
        }
        _ => return Err(err::UNKNOWN_REQUEST),
    }
    Ok(())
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

/// The header of a history answer: start, step, bucket count, tier,
/// number of series.
fn write_result_head(b: &mut Vec<u8>, res: &QueryResult) {
    b.i64le(res.start);
    b.u32le(res.step);
    b.u32le(res.nb as u32);
    str16(b, &res.tier);
    b.u16le(res.series.len() as u16);
}

/// The history answer would not fit in a frame ([`MAX_FRAME`]):
/// [`history_frame`] wrote nothing, and the daemon answers
/// [`err::TOO_LARGE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(err::TOO_LARGE)
    }
}

impl std::error::Error for TooLarge {}

/// Answer a query (`c`): a `C` frame. Each series is str16 name (the
/// request's raw bytes when given, so a name that is not UTF-8 is echoed
/// back), u32 scale (0 goes out as 1), u32 len, then `len` bytes: for each
/// bucket with data, varint count of empty buckets before it, varint n,
/// svarint avg minus the previous such bucket's avg (0 before the first),
/// svarint avg - min, svarint max - avg; then the varint count of trailing
/// empty buckets, if any. After the last series, for each series in the same
/// order: the seconds its buckets with data cover ([`RSeries::secs`]), as
/// varint `k + 1`, varint count for a run of buckets whose seconds are `k * n`,
/// or varint 0, varint seconds for one bucket.
///
/// [`check_query`] bounds a query by 16 bytes a bucket; packed buckets
/// take a few bytes each, but a series of far-apart values can take up to
/// 23. An answer that would still pass [`MAX_FRAME`] is not written: Err,
/// and `b` is as it was.
pub fn history_frame(b: &mut Vec<u8>, res: &QueryResult, raw: Option<&[&[u8]]>) -> Result<(), TooLarge> {
    let at = begin(b, resp::COMPACT);
    write_result_head(b, res);
    for (i, s) in res.series.iter().enumerate() {
        bytes16(b, raw.and_then(|r| r.get(i)).copied().unwrap_or(s.name.as_bytes()));
        b.u32le(if s.scale == 0 { 1 } else { s.scale });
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
        if b.len() - at - 4 > MAX_FRAME as usize {
            b.truncate(at);
            return Err(TooLarge);
        }
    }
    for s in &res.series {
        write_secs(b, &s.aggs);
    }
    if b.len() - at - 4 > MAX_FRAME as usize {
        b.truncate(at);
        return Err(TooLarge);
    }
    end(b, at);
    Ok(())
}

/// The seconds a bucket's samples cover, as [`RSeries::secs`] holds them.
fn secs32(a: &Agg) -> u32 {
    if a.n <= 0 { 0 } else { a.secs.clamp(0, u32::MAX as i64) as u32 }
}

/// The covered seconds of a series' buckets with data (see [`history_frame`]).
fn write_secs(b: &mut Vec<u8>, aggs: &[Agg]) {
    // buckets in a row whose seconds are this multiple of their n
    let (mut k, mut count) = (0u64, 0u64);
    let flush = |b: &mut Vec<u8>, k: u64, count: &mut u64| {
        if *count > 0 {
            b.varint(k + 1);
            b.varint(std::mem::take(count));
        }
    };
    for a in aggs.iter().filter(|a| a.n > 0) {
        let (secs, n) = (secs32(a) as u64, Bucket::of(a).n as u64);
        if !secs.is_multiple_of(n) {
            flush(b, k, &mut count);
            b.varint(0);
            b.varint(secs);
            continue;
        }
        if secs / n != k {
            flush(b, k, &mut count);
            k = secs / n;
        }
        count += 1;
    }
    flush(b, k, &mut count);
}

/// Read what [`write_secs`] wrote for `buckets`.
fn read_secs(r: &mut Reader, buckets: &[Bucket]) -> Result<Vec<u32>, Corrupt> {
    let mut out = vec![0u32; buckets.len()];
    let (mut k, mut count) = (0u64, 0u64);
    for (o, bk) in out.iter_mut().zip(buckets).filter(|(_, bk)| bk.n > 0) {
        if count == 0 {
            match r.varint()? {
                0 => {
                    *o = u32::try_from(r.varint()?).map_err(|_| Corrupt)?;
                    continue;
                }
                v => (k, count) = (v - 1, r.varint()?),
            }
        }
        count = count.checked_sub(1).ok_or(Corrupt)?;
        *o = k.checked_mul(bk.n as u64).and_then(|s| u32::try_from(s).ok()).ok_or(Corrupt)?;
    }
    if count > 0 { Err(Corrupt) } else { Ok(out) }
}

/// One bucket of a history answer. Values are stored integers (real value
/// = value / the series' scale); all three are [`NONE`] where `n` is 0.
/// The wire format's fixed four numbers: [`RSeries::bucket`] reads one
/// in real units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// One series of a history answer. Later versions may add fields: build
/// one with [`RSeries::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RSeries {
    /// the series name (docs/PROTOCOL.md, "Series")
    pub name: String,
    /// stored = real × scale
    pub scale: u32,
    /// the answer's `nb` buckets, stored integers
    pub buckets: Vec<Bucket>,
    /// the seconds the samples of each bucket cover, each sample counted at
    /// the interval it was taken at ([`RSeries::covered`]); 0 for a bucket
    /// without data, and empty when the daemon did not say
    pub secs: Vec<u32>,
}

impl RSeries {
    /// A series of these buckets (stored integers; real = stored / `scale`).
    pub fn new(name: impl Into<String>, scale: u32, buckets: Vec<Bucket>) -> RSeries {
        RSeries { name: name.into(), scale, buckets, secs: Vec::new() }
    }

    /// The seconds bucket i's samples cover; None without data, or when the
    /// daemon did not say (an older one). A sampling interval longer than the
    /// bucket covers more than the bucket's width.
    pub fn covered(&self, i: usize) -> Option<u32> {
        self.secs.get(i).copied().filter(|&s| s > 0)
    }

    /// Real value of bucket i's average, if it has data.
    pub fn avg(&self, i: usize) -> Option<f64> {
        let bk = self.buckets.get(i)?;
        if bk.n <= 0 { None } else { Some(bk.avg as f64 / self.scale.max(1) as f64) }
    }

    /// Bucket i in real units (each value divided by the scale), if it has
    /// data: how many samples, their smallest, mean and largest value.
    pub fn bucket(&self, i: usize) -> Option<BucketStats> {
        let bk = self.buckets.get(i)?;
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

/// Unix seconds as a [`SystemTime`] (times before 1970 too). A time past
/// what the system's `SystemTime` holds (Windows: some 30,000 years, and
/// none before 1601), which only a broken or hostile daemon sends, is
/// [`UNIX_EPOCH`].
pub fn system_time(t: i64) -> SystemTime {
    let d = Duration::from_secs(t.unsigned_abs());
    if t >= 0 { UNIX_EPOCH.checked_add(d) } else { UNIX_EPOCH.checked_sub(d) }.unwrap_or(UNIX_EPOCH)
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

/// A decoded history answer (`C`). Later versions may add fields: build
/// one with [`RFrame::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RFrame {
    /// start of the first bucket, Unix seconds
    pub start: i64,
    /// bucket width, seconds
    pub step: u32,
    /// number of buckets in each series
    pub nb: u32,
    /// the storage tier the buckets came from (`raw`, `1m`, `15m`)
    pub tier: String,
    /// the series, in the order asked
    pub series: Vec<RSeries>,
}

impl RFrame {
    /// An answer of `nb` buckets of `step` seconds from `start` (Unix
    /// seconds), from storage tier `tier`; each series should hold `nb`
    /// buckets.
    pub fn new(start: i64, step: u32, nb: u32, tier: impl Into<String>, series: Vec<RSeries>) -> RFrame {
        RFrame { start, step, nb, tier: tier.into(), series }
    }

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
            .map(|s| RSeries {
                name: s.name.clone(),
                scale: if s.scale == 0 { 1 } else { s.scale },
                buckets: s.aggs.iter().map(Bucket::of).collect(),
                secs: s.aggs.iter().map(secs32).collect(),
            })
            .collect();
        RFrame { start: res.start, step: res.step, nb: res.nb as u32, tier: res.tier.clone(), series }
    }
}

/// Decode a history answer: a `C` payload, after the type byte (see
/// [`history_frame`]).
pub fn decode_history(payload: &[u8]) -> Result<RFrame, Corrupt> {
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
    // total the way check_query bounds a query on the server: 16 bytes a
    // bucket must fit in one frame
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
        series.push(RSeries { name, scale, buckets: b, secs: Vec::new() });
    }
    // an older daemon leaves them out
    if r.rest() > 0 {
        for s in &mut series {
            s.secs = read_secs(&mut r, &s.buckets)?;
        }
    }
    Ok(RFrame { start, step, nb, tier, series })
}

/// A history query frame (`c`): i64 start, i64 end, u32 step, u16 n,
/// n × str16 name.
///
/// ```
/// use bedside_proto as proto;
///
/// let mut b = Vec::new();
/// proto::query_frame(&mut b, 1_800_000_000, 1_800_003_600, 60, &["cpu"]);
/// let (ty, payload) = proto::split_frame(&b).unwrap();
/// let q = proto::decode_query(payload).unwrap();
/// assert_eq!((ty, q.start, q.stop, q.step, q.names), (proto::req::QUERY, 1_800_000_000, 1_800_003_600, 60, vec![&b"cpu"[..]]));
/// ```
pub fn query_frame(b: &mut Vec<u8>, start: i64, stop: i64, step: u32, names: &[&str]) {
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

/// A request (`r`) for the names of the series recorded in `[start, stop)`.
///
/// ```
/// use bedside_proto as proto;
///
/// let mut b = Vec::new();
/// proto::names_request_frame(&mut b, 1_800_000_000, 1_800_003_600);
/// let (ty, payload) = proto::split_frame(&b).unwrap();
/// assert_eq!((ty, proto::decode_names_request(payload)), (proto::req::NAMES, Ok((1_800_000_000, 1_800_003_600))));
/// ```
pub fn names_request_frame(b: &mut Vec<u8>, start: i64, stop: i64) {
    let at = begin(b, req::NAMES);
    b.i64le(start);
    b.i64le(stop);
    end(b, at);
}

/// Read an `r` payload: (start, stop).
pub fn decode_names_request(payload: &[u8]) -> Result<(i64, i64), Corrupt> {
    let mut r = Reader::new(payload);
    let range = (r.i64le()?, r.i64le()?);
    if r.rest() == 0 { Ok(range) } else { Err(Corrupt) }
}

/// The answer to `r`: an `R` frame (at most 65535 names).
pub fn names_frame(b: &mut Vec<u8>, names: &[String]) {
    let names = &names[..names.len().min(u16::MAX as usize)];
    let at = begin(b, resp::NAMES);
    b.u16le(names.len() as u16);
    for n in names {
        str16(b, n);
    }
    end(b, at);
}

/// Read an `R` payload.
pub fn decode_names(payload: &[u8]) -> Result<Vec<String>, Corrupt> {
    let mut r = Reader::new(payload);
    let n = r.u16le()?;
    (0..n).map(|_| read_str16(&mut r).map(str::to_string)).collect()
}

/// A history query as a `c` payload carries it ([`decode_query`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Query<'a> {
    /// first second asked for
    pub start: i64,
    /// end (exclusive)
    pub stop: i64,
    /// bucket width as sent (a daemon takes 0 as 1)
    pub step: u32,
    /// the series names as sent: bytes, as one that is not UTF-8 matches
    /// no series and is echoed back
    pub names: Vec<&'a [u8]>,
}

/// Read a `c` payload: Corrupt when it is not exactly the fields
/// [`query_frame`] writes. The range and size rules are
/// [`check_query`]'s.
pub fn decode_query(payload: &[u8]) -> Result<Query<'_>, Corrupt> {
    let mut r = Reader::new(payload);
    let (start, stop, step) = (r.i64le()?, r.i64le()?, r.u32le()?);
    let n = r.u16le()?;
    let mut names = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let len = r.u16le()? as usize;
        names.push(r.take(len)?);
    }
    if r.rest() != 0 {
        return Err(Corrupt);
    }
    Ok(Query { start, stop, step, names })
}

// ---------------------------------------------------------------- live samples

/// A decoded `D` frame: the series of the `L` frames that follow it.
/// Later versions may add fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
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

/// [`Subscribe`] flag: interleave event frames (`H`, [`crate::events`])
/// with the live samples.
pub const SUBSCRIBE_EVENTS: u8 = 1;

/// A subscribe request (`s`) as the frame carries it: no payload (live
/// samples only, as protocol 4 began), or u8 flags ([`SUBSCRIBE_EVENTS`];
/// the other bits are reserved and must be 0). Without flags it is sent
/// with no payload, so that every protocol-4 daemon takes it; a daemon
/// from before events answers a flags byte with `E` `Corrupt`, as it does
/// a payload of another length or a reserved bit.
///
/// ```
/// use bedside_proto::{SUBSCRIBE_EVENTS, Subscribe};
///
/// let s = Subscribe::new(SUBSCRIBE_EVENTS);
/// let mut b = Vec::new();
/// s.frame(&mut b);
/// assert_eq!(b, [2, 0, 0, 0, b's', 1]);
/// assert_eq!(Subscribe::decode(&b[5..]).unwrap(), s);
/// let mut plain = Vec::new();
/// Subscribe::default().frame(&mut plain);
/// assert_eq!(plain, [1, 0, 0, 0, b's']);
/// assert_eq!(Subscribe::decode(&[]).unwrap(), Subscribe::default());
/// assert!(Subscribe::decode(&[2]).is_err() && Subscribe::decode(&[1, 0]).is_err());
/// ```
///
/// Later versions may add fields: build one with [`Subscribe::new`] or
/// [`Subscribe::default`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Subscribe {
    /// `SUBSCRIBE_*` flags
    pub flags: u8,
}

impl Subscribe {
    /// A request with these `SUBSCRIBE_*` flags (0: live samples only).
    pub fn new(flags: u8) -> Subscribe {
        Subscribe { flags }
    }

    /// The `s` frame.
    pub fn frame(&self, b: &mut Vec<u8>) {
        let at = begin(b, req::SUBSCRIBE);
        if self.flags != 0 {
            b.push(self.flags);
        }
        end(b, at);
    }

    /// Read an `s` payload (after the type byte): Corrupt when it is
    /// neither empty nor one byte of flags, or sets a reserved bit.
    pub fn decode(payload: &[u8]) -> Result<Subscribe, Corrupt> {
        match payload {
            [] => Ok(Subscribe::default()),
            [flags] if flags & !SUBSCRIBE_EVENTS == 0 => Ok(Subscribe { flags: *flags }),
            _ => Err(Corrupt),
        }
    }

    /// Whether it asks for event frames.
    pub fn events(&self) -> bool {
        self.flags & SUBSCRIBE_EVENTS != 0
    }
}

/// A subscribe frame (`s`) for live samples only ([`Subscribe`] with no
/// flags).
///
/// ```
/// let mut b = Vec::new();
/// bedside_proto::subscribe_frame(&mut b);
/// assert_eq!(b, [1, 0, 0, 0, b's']);
/// ```
pub fn subscribe_frame(b: &mut Vec<u8>) {
    Subscribe::default().frame(b);
}

/// When a live sample was taken ([`decode_live`]): Unix time to the
/// millisecond, as the `L` frame carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LiveTime {
    /// Unix seconds, rounded down (towards the past)
    pub secs: i64,
    /// milliseconds past `secs`, 0 to 999
    pub millis: u16,
}

impl LiveTime {
    /// The time `ms` Unix milliseconds.
    pub fn from_unix_ms(ms: i64) -> LiveTime {
        LiveTime { secs: ms.div_euclid(1000), millis: ms.rem_euclid(1000) as u16 }
    }

    /// Unix milliseconds: `secs` × 1000 plus `millis`, saturating.
    pub fn unix_ms(&self) -> i64 {
        self.secs.saturating_mul(1000).saturating_add(self.millis as i64)
    }

    /// As a [`SystemTime`], to the millisecond ([`system_time`] of `secs`
    /// at the far end of what it holds).
    pub fn system_time(&self) -> SystemTime {
        let t = system_time(self.secs);
        t.checked_add(Duration::from_millis(self.millis as u64)).unwrap_or(t)
    }
}

/// Decode an `L` payload (after the type byte): i64 Unix milliseconds,
/// u16 n, n × i32 value. The values go into `values` (cleared first;
/// [`NONE`] where missing); returns the sample's time. An `L` frame may
/// hold fewer values than the directory has series: the ones after it are
/// missing. Corrupt when the payload is not exactly that.
///
/// ```
/// use bedside_proto::{LiveTime, codec::Put};
/// let mut p = Vec::new();
/// p.i64le(1_800_000_000_250);
/// p.u16le(1);
/// p.i32le(42);
/// let mut v = Vec::new();
/// let t = bedside_proto::decode_live(&p, &mut v).unwrap();
/// assert_eq!((t, v), (LiveTime { secs: 1_800_000_000, millis: 250 }, vec![42]));
/// ```
pub fn decode_live(payload: &[u8], values: &mut Vec<i32>) -> Result<LiveTime, Corrupt> {
    let mut r = Reader::new(payload);
    let ms = r.i64le()?;
    let n = r.u16le()? as usize;
    if n * 4 != r.rest() {
        return Err(Corrupt);
    }
    values.clear();
    for _ in 0..n {
        values.push(r.i32le()?);
    }
    Ok(LiveTime::from_unix_ms(ms))
}

/// An `L` frame: time `ms` (Unix milliseconds) and `values` (stored
/// integers, [`NONE`] where missing).
pub fn live_frame(b: &mut Vec<u8>, ms: i64, values: impl ExactSizeIterator<Item = i32>) {
    let at = begin(b, resp::LIVE);
    b.i64le(ms);
    b.u16le(values.len().min(u16::MAX as usize) as u16);
    for v in values.take(u16::MAX as usize) {
        b.i32le(v);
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
pub fn check_query<N: AsRef<[u8]>>(start: i64, stop: i64, step: u32, names: &[N]) -> Result<(), QueryError> {
    if !sane_time(start) || !sane_time(stop) || stop <= start {
        return Err(QueryError::BadRange);
    }
    let span = (stop - start) as u64;
    let step = step.max(1) as u64;
    // the answer holds the rounded-up count (QueryResult::new), and clients
    // refuse an answer of more than MAX_BUCKETS
    let nb = span.div_ceil(step);
    if nb > MAX_BUCKETS {
        return Err(QueryError::BadRange);
    }
    // the answer reckoned at 16 bytes a bucket (packed buckets take a few
    // each): type, start, step, nb, tier, count, then per series its name,
    // scale and the buckets
    let mut size: u64 = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for nm in names {
        size += 2 + nm.as_ref().len() as u64 + 4 + nb * 16;
    }
    if size > MAX_FRAME as u64 {
        return Err(QueryError::TooLarge);
    }
    Ok(())
}

/// Why [`check_query`] refused a query: what the daemon answers it with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum QueryError {
    /// `end <= start`, a time outside ±[`SANE_TIME`], or over
    /// [`MAX_BUCKETS`] buckets ([`err::BAD_RANGE`])
    BadRange,
    /// the answer could exceed [`MAX_FRAME`] ([`err::TOO_LARGE`])
    TooLarge,
}

impl QueryError {
    /// The error name a daemon sends for it in an `E` frame ([`err`]).
    pub fn name(self) -> &'static str {
        match self {
            QueryError::BadRange => err::BAD_RANGE,
            QueryError::TooLarge => err::TOO_LARGE,
        }
    }
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for QueryError {}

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
        l.i64le(1_800_000_000_999);
        l.u16le(2);
        l.i32le(123);
        l.i32le(NONE);
        let mut v = vec![9];
        let t = decode_live(&l, &mut v).unwrap();
        assert_eq!(t, LiveTime { secs: 1_800_000_000, millis: 999 });
        assert_eq!(v, [123, NONE]);
        assert_eq!((t.unix_ms(), t.system_time()), (1_800_000_000_999, UNIX_EPOCH + Duration::from_millis(1_800_000_000_999)));
        // the payload is exactly its fields: a byte more or less is corrupt
        let mut m = l.clone();
        m.push(7);
        assert!(decode_live(&m, &mut v).is_err());
        assert!(decode_live(&l[..l.len() - 1], &mut v).is_err());
        // before 1970: the milliseconds count forward from the second
        let neg = LiveTime::from_unix_ms(-1500);
        assert_eq!(neg, LiveTime { secs: -2, millis: 500 });
        assert_eq!((neg.unix_ms(), neg.system_time()), (-1500, UNIX_EPOCH - Duration::from_millis(1500)));
        // live_frame writes the same bytes
        let mut e = Vec::new();
        live_frame(&mut e, 1_800_000_000_999, [123, NONE].into_iter());
        assert_eq!((e[4], &e[5..]), (resp::LIVE, &l[..]));
        assert_eq!(u32::from_le_bytes(e[..4].try_into().unwrap()) as usize + 4, e.len());
        // docs/PROTOCOL.md's example frame
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        e.clear();
        live_frame(&mut e, 1_800_000_000_250, [123, 2048].into_iter());
        assert_eq!(hex(&e), "130000004cfa505c18a301000002007b00000000080000");
        let mut s = Vec::new();
        subscribe_frame(&mut s);
        assert_eq!(s, [1, 0, 0, 0, b's']);
        l[8] = 200;
        assert!(decode_live(&l, &mut v).is_err());
    }

    type Plain = Vec<(String, u32, Vec<(i32, i32, i32, i32)>)>;

    fn buckets(f: &RFrame) -> Plain {
        f.series.iter().map(|s| (s.name.clone(), s.scale, s.buckets.iter().map(|b| (b.n, b.min, b.avg, b.max)).collect())).collect()
    }

    fn plain(res: &QueryResult) -> Plain {
        buckets(&RFrame::from_result(res))
    }

    /// `C` decodes to the buckets of the result: leading, inner and
    /// trailing empty buckets, negative and extreme values, an unknown
    /// series.
    #[test]
    fn history_frame_round_trip() {
        let mut res = QueryResult::new(&["cpu", "t", "gone"], 1000, 1200, 10, "raw");
        res.series[0].scale = 10;
        for (i, v) in [(2, 5), (2, 9), (3, 7), (7, -40), (12, 1000), (13, 1000), (19, 3)] {
            res.series[0].aggs[i].add_raw(v);
        }
        res.series[1].scale = 1;
        for (i, a) in res.series[1].aggs.iter_mut().enumerate() {
            a.add_raw(if i % 2 == 0 { i32::MAX as i64 } else { NONE as i64 + 1 });
        }
        let mut c = Vec::new();
        history_frame(&mut c, &res, None).unwrap();
        assert_eq!(c[4], resp::COMPACT);
        let n = u32::from_le_bytes(c[..4].try_into().unwrap()) as usize;
        assert_eq!(n + 4, c.len());
        let f = decode_history(&c[5..]).unwrap();
        assert_eq!((f.start, f.step, f.nb, f.tier.as_str()), (1000, 10, 20, "raw"));
        assert_eq!(buckets(&f), plain(&res));
        assert_eq!(f.find("cpu").unwrap().buckets[2].avg, 7);
    }

    /// An answer that would pass the frame limit is refused, not cut:
    /// `history_frame` leaves the buffer as it was.
    #[test]
    fn history_over_the_frame_limit_is_too_large() {
        // 17 bytes a bucket: gap, n, avg step, avg - min, max - avg
        let nb = MAX_FRAME as i64 / 17 + 10;
        let mut res = QueryResult::new(&["x"], 0, nb, 1, "raw");
        res.series[0].scale = 1;
        let hi = i32::MAX as i64;
        for (i, a) in res.series[0].aggs.iter_mut().enumerate() {
            *a = Agg { n: hi, min: -hi, max: hi, sum: if i % 2 == 0 { hi } else { -hi } as f64 * hi as f64, secs: 1 };
        }
        let mut c = vec![1, 2, 3];
        assert_eq!(history_frame(&mut c, &res, None), Err(TooLarge));
        assert_eq!(c, [1, 2, 3]);
    }

    #[test]
    fn history_frame_rejects_corrupt_input() {
        let mut res = QueryResult::new(&["cpu"], 1000, 1100, 10, "raw");
        res.series[0].aggs[3].add_raw(5);
        let mut c = Vec::new();
        history_frame(&mut c, &res, None).unwrap();
        let p = &c[5..];
        // the covered seconds (2 bytes here) may be missing, not cut
        for cut in (0..p.len()).filter(|&cut| cut != p.len() - 2) {
            assert!(decode_history(&p[..cut]).is_err(), "cut at {cut}");
        }
        // too many buckets claimed
        let mut big = p.to_vec();
        big[12..16].copy_from_slice(&(MAX_BUCKETS as u32 + 1).to_le_bytes());
        assert!(decode_history(&big).is_err());
        // a gap past the end, then trailing bytes
        // header 23 bytes, then "cpu" str16, scale, len: the body is
        // gap 3, n, avg, avg - min, max - avg, trailing gap 6; then the
        // covered seconds (not counted, 1 bucket)
        let body = 23 + 5 + 4 + 4;
        assert_eq!(&p[body..], [3, 1, 10, 0, 0, 6, 1, 1]);
        let mut gap = p.to_vec();
        gap[body] = 11;
        assert!(decode_history(&gap).is_err());
        // a series body with a byte after its last bucket
        let mut extra = p.to_vec();
        extra[body - 4..body].copy_from_slice(&7u32.to_le_bytes());
        extra.insert(p.len() - 2, 0);
        assert!(decode_history(&extra).is_err());
    }

    /// A hostile daemon: 65535 series of one gap of 200k buckets each is about
    /// 13 bytes a series on the wire but 210 GB decoded. It must be refused
    /// before any bucket is allocated, while the largest answer check_query
    /// lets the server send still decodes.
    #[test]
    fn history_frame_rejects_bucket_bomb() {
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
        assert!(decode_history(&bomb).is_err());
        // the most check_query allows for 5 one-letter series still decodes
        let names = ["a"; 5];
        let nb = ((MAX_FRAME as u64 - 24) / 5 / (2 + 1 + 4 + 16)).min(MAX_BUCKETS) as u32;
        assert!(check_query(0, nb as i64, 1, &names).is_ok());
        let ok = decode_history(&frame(5, nb)).unwrap();
        assert_eq!(ok.series.len(), 5);
        assert!(ok.series.iter().all(|s| s.buckets.len() == nb as usize && s.buckets.iter().all(|b| b.n == 0)));
        // no series and a bucket count of 4e9 (23 bytes from a hostile
        // daemon): clients loop over 0..nb, so it must not decode
        assert!(decode_history(&frame(0, u32::MAX)).is_err());
        assert!(decode_history(&frame(0, MAX_BUCKETS as u32 + 1)).is_err());
        assert_eq!(decode_history(&frame(0, MAX_BUCKETS as u32)).unwrap().nb as u64, MAX_BUCKETS);
    }

    /// Fuzz the answer decoder as the chunk fuzzers do: random and mutated
    /// `C` payloads never panic, and whatever decodes is consistent (every
    /// series holds `nb` buckets, `nb` within the query limit), so clients
    /// may index and loop over it.
    #[test]
    fn fuzz_history_decoder() {
        let mut res = QueryResult::new(&["cpu", "mem.used", "g"], 1000, 1300, 10, "raw");
        for (i, v) in [(0, 5), (3, -9), (4, 1 << 20), (29, 7)] {
            res.series[0].aggs[i].add_raw(v);
            res.series[1].aggs[29 - i].add_raw(v);
        }
        let mut c = Vec::new();
        history_frame(&mut c, &res, None).unwrap();
        let seed = c[5..].to_vec();
        let mut rng = Rng(0xF1EE7);
        let mut decoded = 0;
        for _ in 0..100_000u32 {
            let mut p = seed.clone();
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
            if let Ok(f) = decode_history(&p) {
                decoded += 1;
                assert!(f.nb as u64 <= MAX_BUCKETS);
                assert!(f.series.iter().all(|s| s.buckets.len() == f.nb as usize));
                assert!(f.series.len() as u64 * f.nb as u64 <= MAX_FRAME as u64 / 16);
            }
        }
        assert!(decoded > 500, "the mutations should still decode sometimes ({decoded})");
    }

    /// RPT-8: the covered seconds travel with each bucket, also where the
    /// interval changed within one; an answer without them still reads.
    #[test]
    fn covered_seconds_round_trip() {
        let mut res = QueryResult::new(&["cpu", "slow", "none"], 0, 600, 60, "raw");
        res.add_raw_slots(0, 0, 1, std::iter::repeat_n(5, 150), 1);
        res.add_raw_slots(0, 150, 2, std::iter::repeat_n(5, 200), 1);
        res.add_raw_slots(1, 0, 300, std::iter::repeat_n(5, 2), 1);
        let mut b = Vec::new();
        history_frame(&mut b, &res, None).unwrap();
        let f = decode_history(&b[5..]).unwrap();
        assert_eq!(f, RFrame::from_result(&res));
        assert_eq!(f.series[0].secs, [60, 60, 60, 60, 60, 60, 60, 60, 60, 10]);
        assert_eq!((f.series[0].buckets[2].n, f.series[1].covered(0), f.series[1].covered(1)), (45, Some(300), None));
        assert_eq!(f.series[2].secs, [0; 10]);
        // runs: (1 s, 2 buckets), one of its own, (2 s, 7 buckets); (300 s, 2)
        let tail = [2, 2, 0, 60, 3, 7, 173, 2, 2];
        assert!(b.ends_with(&tail), "{b:?}");
        let old = decode_history(&b[5..b.len() - tail.len()]).unwrap();
        assert!(old.series[0].secs.is_empty() && old.series[0].covered(0).is_none());
        assert!(decode_history(&b[5..b.len() - 1]).is_err());
    }

    #[test]
    fn names_round_trip() {
        let names = ["cpu".to_string(), "d.old.u".to_string()];
        let mut b = Vec::new();
        names_frame(&mut b, &names);
        assert_eq!(split_frame(&b).map(|(ty, p)| (ty, decode_names(p).unwrap())), Some((resp::NAMES, names.to_vec())));
        assert!(decode_names(&b[5..b.len() - 1]).is_err());
        let ask = |a: i64, z: i64| {
            let mut b = Vec::new();
            names_request_frame(&mut b, a, z);
            check_request(b[4], &b[5..])
        };
        assert_eq!((ask(1, 2), ask(2, 2), check_request(req::NAMES, &[0; 15])), (Ok(()), Err(err::BAD_RANGE), Err(err::CORRUPT)));
        assert_eq!(ask(0, SANE_TIME), Err(err::BAD_RANGE));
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
        // whatever a daemon sends is a time, not a panic
        let _ = system_time(i64::MIN);
        for t in [i64::MIN + 1, i64::MAX] {
            let s = system_time(t);
            assert!(unix_secs(s) == t || s == UNIX_EPOCH, "{t}");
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

    /// The exact bytes of a `C` frame (raw names, a scale of 0, empty and
    /// trailing empty buckets), so a refactor of the encoder cannot change
    /// what goes on the wire.
    #[test]
    fn history_frames_are_byte_for_byte_stable() {
        let mut res = QueryResult::new(&["cpu", "mem.used", "x"], 1000, 1080, 10, "1m");
        res.series[0].scale = 10;
        for v in [55, 65, -3] {
            res.series[0].aggs[1].add_raw(v);
        }
        res.series[0].aggs[1].add_secs(3);
        res.series[0].aggs[5].add_raw(1 << 40);
        res.series[1].scale = 1;
        res.series[1].aggs[0].add_raw(7);
        let raw: [&[u8]; 3] = [b"cpu", b"\xff\xfe", b"x"];
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let mut c = Vec::new();
        history_frame(&mut c, &res, Some(&raw)).unwrap();
        let mut c2 = Vec::new();
        history_frame(&mut c2, &res, None).unwrap();
        assert_eq!(
            hex(&c),
            "5700000043e8030000000000000a000000080000000200316d030003006370750a0000000f00000001034e54340301b0ffffff0f0000020200fffe010000000600000000010e000007010078010000000100000008020101010101"
        );
        assert_eq!(
            hex(&c2),
            "5d00000043e8030000000000000a000000080000000200316d030003006370750a0000000f00000001034e54340301b0ffffff0f00000208006d656d2e75736564010000000600000000010e000007010078010000000100000008020101010101"
        );
    }
}
