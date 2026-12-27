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
mod history;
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

#[cfg(test)]
use std::time::UNIX_EPOCH;
use std::time::{Duration, SystemTime};

use codec::{Corrupt, Put, Reader};
pub use history::{
    Bucket, BucketStats, RFrame, RFrameIndex, RSeries, TooLarge, align, decode_history, decode_history_into, history_frame, system_time, unix_secs,
};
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

/// Longest UTF-8 prefix of `s` of at most `max` bytes.
pub(crate) fn utf8_prefix(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Append `s` with tabs and line breaks turned into spaces.
pub(crate) fn write_tsv_field(out: &mut String, s: &str) {
    out.extend(s.chars().map(|c| if matches!(c, '\t' | '\n' | '\r') { ' ' } else { c }));
}

/// Append `s` as a str16 (cut at 65535 bytes on a UTF-8 char boundary).
pub fn str16(b: &mut Vec<u8>, s: &str) {
    bytes16(b, utf8_prefix(s, 65535).as_bytes())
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
    let names = &names[..names.len().min(u16::MAX as usize)];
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

/// Bound a wire-declared element count's initial allocation by the remaining
/// payload bytes (`min_entry_bytes` is the smallest valid encoded entry).
fn capped_capacity(declared: usize, remaining_bytes: usize, min_entry_bytes: usize) -> usize {
    declared.min(remaining_bytes / min_entry_bytes)
}

/// Read a `c` payload: Corrupt when it is not exactly the fields
/// [`query_frame`] writes. The range and size rules are
/// [`check_query`]'s.
pub fn decode_query(payload: &[u8]) -> Result<Query<'_>, Corrupt> {
    let mut r = Reader::new(payload);
    let (start, stop, step) = (r.i64le()?, r.i64le()?, r.u32le()?);
    let n = r.u16le()?;
    let mut names = Vec::with_capacity(capped_capacity(n as usize, r.rest(), 2));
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
    let mut series = Vec::with_capacity(capped_capacity(n as usize, r.rest(), 6));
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
        assert_eq!(MAX_FRAME, 16 << 20);
        // Exercise the exact frame-limit truncation paths at a 64 KiB cap so
        // the test does not allocate ~60 MiB of Agg/buffer memory.
        let limit = 64 << 10;
        // 17 bytes a bucket: gap, n, avg step, avg - min, max - avg
        let nb = limit as i64 / 17 + 10;
        let mut res = QueryResult::new(&["x"], 0, nb, 1, "raw");
        res.series[0].scale = 1;
        let hi = i32::MAX as i64;
        for (i, a) in res.series[0].aggs.iter_mut().enumerate() {
            *a = Agg { n: hi, min: -hi, max: hi, sum: if i % 2 == 0 { hi } else { -hi } as f64 * hi as f64, secs: 1 };
        }
        let mut c = vec![1, 2, 3];
        assert_eq!(history::history_frame_with_limit(&mut c, &res, None, limit), Err(TooLarge));
        assert_eq!(c, [1, 2, 3]);
        // Also cover the post-`write_secs` frame-limit check: fits before secs,
        // overflows once secs are appended.
        let mut small = QueryResult::new(&["x"], 0, 10, 1, "raw");
        small.series[0].scale = 1;
        for (i, a) in small.series[0].aggs.iter_mut().enumerate() {
            a.add_raw(i as i64);
            a.add_secs(1);
        }
        let mut exact = Vec::new();
        history_frame(&mut exact, &small, None).unwrap();
        let frame_len = exact.len() - 4;
        let mut c = vec![1, 2, 3];
        assert_eq!(history::history_frame_with_limit(&mut c, &small, None, frame_len - 1), Err(TooLarge));
        assert_eq!(c, [1, 2, 3]);
        assert_eq!(history::history_frame_with_limit(&mut c, &small, None, frame_len), Ok(()));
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
        for _ in 0..20_000u32 {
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
        assert!(decoded > 100, "the mutations should still decode sometimes ({decoded})");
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

    #[test]
    fn decode_history_into_reuses_buffers_across_shapes() {
        let mut res = QueryResult::new(&["cpu", "mem.used"], 1000, 1060, 10, "raw");
        res.series[0].scale = 10;
        res.series[0].aggs[0].add_raw(42);
        res.series[0].aggs[0].add_secs(1);
        res.series[1].scale = 1;
        res.series[1].aggs[3].add_raw(100);
        res.series[1].aggs[3].add_secs(1);
        let mut f1 = Vec::new();
        history_frame(&mut f1, &res, None).unwrap();

        let mut frame = RFrame::new(0, 1, 0, "", Vec::new());
        decode_history_into(&f1[5..], &mut frame).unwrap();
        assert_eq!(frame, decode_history(&f1[5..]).unwrap());

        // Reuse the same QueryResult and RFrame with a different series count and bucket count
        res.reuse(&["cpu"], 2000, 2120, 10, "1m");
        res.series[0].scale = 10;
        res.series[0].aggs[1].add_raw(75);
        res.series[0].aggs[1].add_raw(85);
        res.series[0].aggs[1].add_secs(2);
        let mut f2 = Vec::new();
        history_frame(&mut f2, &res, None).unwrap();
        decode_history_into(&f2[5..], &mut frame).unwrap();
        assert_eq!(frame, decode_history(&f2[5..]).unwrap());

        // Grow series count back up
        res.reuse(&["a", "b", "c"], 3000, 3030, 10, "raw");
        res.series[2].scale = 1;
        res.series[2].aggs[2].add_raw(9);
        res.series[2].aggs[2].add_secs(1);
        let mut f3 = Vec::new();
        history_frame(&mut f3, &res, None).unwrap();
        decode_history_into(&f3[5..], &mut frame).unwrap();
        assert_eq!(frame, decode_history(&f3[5..]).unwrap());
        assert!(res.clear_and_shrink() > 0);
    }

    #[test]
    fn varint_fast_and_slow_boundaries() {
        let vals = [0u64, 1, 127, 128, 129, 16383, 16384, 16385, (1 << 21) - 1, 1 << 21, u32::MAX as u64, u64::MAX - 1, u64::MAX];
        let mut buf = Vec::new();
        for v in vals {
            buf.varint(v);
        }
        let mut r = Reader::new(&buf);
        for v in vals {
            assert_eq!(r.varint(), Ok(v), "v={v}");
        }
        assert_eq!(r.rest(), 0);
        // Truncated 1-byte and 2-byte continuations and 10th-byte overflow
        assert_eq!(Reader::new(&[]).varint(), Err(Corrupt));
        assert_eq!(Reader::new(&[0x80]).varint(), Err(Corrupt));
        assert_eq!(Reader::new(&[0x80, 0x80]).varint(), Err(Corrupt));
        assert_eq!(Reader::new(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02]).varint(), Err(Corrupt));
    }

    #[test]
    fn str16_truncates_on_utf8_boundary() {
        let s = "é".repeat(40_000);
        let mut buf = Vec::new();
        str16(&mut buf, &s);
        let mut r = Reader::new(&buf);
        let decoded = read_str16(&mut r).unwrap();
        assert_eq!(decoded.len(), 65_534);
        assert_eq!(decoded, "é".repeat(32_767));
        assert_eq!(r.rest(), 0);
    }

    #[test]
    fn query_frame_and_history_frame_respect_wire_u16_u32_limits() {
        let names = vec!["a"; u16::MAX as usize + 2];
        let mut b = Vec::new();
        query_frame(&mut b, 1000, 1060, 10, &names);
        let (ty, payload) = split_frame(&b).unwrap();
        assert_eq!(ty, req::QUERY);
        let q = decode_query(payload).unwrap();
        assert_eq!(q.names.len(), u16::MAX as usize);

        // history_frame rejects > u16::MAX series or > u32::MAX buckets instead of wrapping
        let mut res = QueryResult::new(&[], 1000, 1010, 10, "raw");
        res.series = (0..=u16::MAX as usize).map(|_| SeriesResult { name: "x".into(), scale: 1, aggs: Vec::new() }).collect();
        let mut out = Vec::new();
        assert_eq!(history_frame(&mut out, &res, None), Err(TooLarge));
        assert!(out.is_empty());

        #[cfg(target_pointer_width = "64")]
        {
            let mut res_nb = QueryResult::new(&["x"], 1000, 1010, 10, "raw");
            res_nb.nb = u32::MAX as usize + 1;
            assert_eq!(history_frame(&mut out, &res_nb, None), Err(TooLarge));
            assert!(out.is_empty());
        }

        // CRT-035: pre-allocation capacity is capped by remaining wire bytes
        assert_eq!(capped_capacity(u16::MAX as usize, 0, 2), 0);
        assert_eq!(capped_capacity(u16::MAX as usize, 10, 6), 1);
        assert_eq!(capped_capacity(3, 100, 6), 3);

        // Truncated huge-count payloads fail cleanly with Corrupt
        let mut tiny_q = Vec::new();
        tiny_q.i64le(1000);
        tiny_q.i64le(1060);
        tiny_q.u32le(10);
        tiny_q.u16le(u16::MAX);
        assert_eq!(decode_query(&tiny_q), Err(Corrupt));

        let mut tiny_d = Vec::new();
        tiny_d.u32le(1);
        tiny_d.u16le(u16::MAX);
        assert_eq!(decode_directory(&tiny_d), Err(Corrupt));
    }

    #[test]
    fn add_raw_slots_does_not_stamp_scale_for_out_of_range_chunk() {
        let mut res = QueryResult::new(&["cpu"], 1000, 1010, 10, "raw");
        // Future chunk completely past `res.end()` must not set `scale`
        res.add_raw_slots(0, 2000, 1, [500].into_iter(), 100);
        assert_eq!(res.series[0].scale, 0);
        // Past chunk completely before `res.start` must not set `scale` either
        res.add_raw_slots(0, 900, 1, [1, 2, 3].into_iter(), 100);
        assert_eq!(res.series[0].scale, 0);
        // Subsequent in-range chunk sets the true scale without rescaling
        res.add_raw_slots(0, 1000, 1, [42].into_iter(), 10);
        assert_eq!(res.series[0].scale, 10);
        assert_eq!(res.series[0].aggs[0].n, 1);
        assert_eq!(res.series[0].aggs[0].min, 42);
    }

    #[test]
    fn add_raw_slots_matches_naive_across_steps_alignments_and_extremes() {
        fn naive_add(res: &mut QueryResult, si: usize, start: i64, interval: u32, vals: &[i64], scale: u32) {
            if res.nb == 0 || interval == 0 {
                return;
            }
            let (rstart, step, nb) = (res.start, res.step.max(1) as i64, res.nb as i64);
            let end = res.end();
            let iv = interval as i64;
            let mut touched = false;
            for (i, &v) in vals.iter().enumerate() {
                let t = start.saturating_add((i as i64).saturating_mul(iv));
                if t >= end {
                    break;
                }
                if t < rstart {
                    continue;
                }
                let Some(off) = t.checked_sub(rstart) else { continue };
                let b = off / step;
                if b >= nb {
                    break;
                }
                if !touched {
                    if res.series[si].scale == 0 {
                        res.series[si].scale = scale;
                    }
                    touched = true;
                }
                if v == codec::MISSING || v == i32::MIN as i64 {
                    continue;
                }
                let to_scale = res.series[si].scale;
                let a = &mut res.series[si].aggs[b as usize];
                a.add_raw(if scale == to_scale { v } else { query::rescale(v, scale, to_scale) });
                a.add_secs(iv);
            }
        }

        for interval in [1u32, 2, 5] {
            let slots = (3600 / interval) as usize;
            let vals: Vec<i64> = (0..slots)
                .map(|i| match i % 19 {
                    0 => codec::MISSING,
                    1 => i32::MIN as i64,
                    2 => i32::MIN as i64 + 1,
                    3 => i32::MAX as i64,
                    _ => ((i as i64 * 37) % 2000) - 500,
                })
                .collect();
            for chunk_start in [-7200i64, 1_800_000_000] {
                let windows = [
                    (chunk_start, chunk_start + 3600),
                    (chunk_start + 3599, chunk_start + 3600),
                    (chunk_start + 3570, chunk_start + 3600),
                    (chunk_start - 17, chunk_start + 1234),
                    (chunk_start + 13, chunk_start + 3587),
                    (chunk_start + 4000, chunk_start + 4100),
                    (chunk_start - 400, chunk_start - 10),
                ];
                for step in [1u32, 2, 3, 7, 13, 60, 3600] {
                    for (q0, q1) in windows {
                        let mut got = QueryResult::new(&["x"], q0, q1, step, "raw");
                        let mut want = QueryResult::new(&["x"], q0, q1, step, "raw");
                        got.add_raw_slots(0, chunk_start, interval, vals.iter().copied(), 10);
                        naive_add(&mut want, 0, chunk_start, interval, &vals, 10);
                        // Second overlapping call at a different scale exercises rescaling.
                        got.add_raw_slots(0, chunk_start + 60, interval, vals[..60.min(slots)].iter().copied(), 100);
                        naive_add(&mut want, 0, chunk_start + 60, interval, &vals[..60.min(slots)], 100);
                        assert_eq!(got.series[0].scale, want.series[0].scale, "iv={interval} step={step} [{q0},{q1})");
                        for (b, (g, w)) in got.series[0].aggs.iter().zip(&want.series[0].aggs).enumerate() {
                            assert_eq!(
                                (g.n, g.min, g.max, g.sum.to_bits(), g.secs),
                                (w.n, w.min, w.max, w.sum.to_bits(), w.secs),
                                "iv={interval} step={step} [{q0},{q1}) bucket={b}"
                            );
                        }
                    }
                }
            }
        }
    }
}
