//! A client for the daemon of [bedside](https://github.com/theontho/bedside),
//! a system monitor with history: connect to a host's daemon, read its
//! info, its live samples once a second, and history from its store.
//!
//! The daemon listens on a local socket (Unix) or named pipe (Windows),
//! which needs no token, and optionally on TCP, where it may require one
//! (`bedside token add NAME` on that host prints the `NAME SECRET` line
//! the client needs). TCP needs the `remote` feature, on by default;
//! without it the crate connects to the local daemon only and has no
//! dependency but `libc` (Unix).
//!
//! # Example
//!
//! ```no_run
//! use bedside_client::Client;
//!
//! # fn main() -> Result<(), bedside_client::ConnError> {
//! // "nas" or "100.64.0.2:7777" over TCP; "/run/user/1000/bedside.sock"
//! // or "unix:PATH" for the local daemon
//! let mut c = Client::connect_with_token("nas", "file:~/.config/bedside/nas.key")?;
//! let info = c.info()?;
//! println!("{} runs bedside {}", info.host().unwrap_or("?"), info.get("version").unwrap_or("?"));
//!
//! // the last hour of CPU use, in 5-minute buckets
//! let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
//! let h = c.history(now - 3600, now, 300, &["cpu"])?;
//! for i in 0..h.nb as usize {
//!     println!("{}: {:?} %", h.start + i as i64 * h.step as i64, h.find("cpu").and_then(|s| s.avg(i)));
//! }
//!
//! // live samples
//! let mut live = c.subscribe()?;
//! for _ in 0..3 {
//!     let s = live.next()?;
//!     println!("{}: cpu {:?} %, memory used {:?} MiB", s.time(), s.get("cpu"), s.get("mem.used"));
//! }
//! # Ok(())
//! # }
//! ```
//!
//! Series names, units and scales are listed in
//! [docs/PROTOCOL.md](https://github.com/theontho/bedside/blob/main/docs/PROTOCOL.md#series);
//! [`Sample::get`] and [`RSeries::avg`] return real values (the stored
//! integer divided by the series' scale).
//!
//! # Layers
//!
//! [`Client`] covers the common requests on a blocking connection. Under
//! it, [`Conn`] reads and writes frames and suits a program with its own
//! event loop; [`auth`] has the token handshake, also as a state machine
//! ([`auth::Handshake`]); [`transport`] has the streams; and
//! [`proto`] (the `bedside-proto` crate) encodes and decodes every
//! request and answer.
//!
//! # Versions
//!
//! This crate is released with each bedside version, with the same version
//! number; its API may change between minor versions until 1.0. Daemons
//! of other versions speak the same protocol as long as their `proto`
//! info key ([`Info::proto`]) is the same.
#![warn(missing_docs)]

pub mod auth;
pub mod conn;
pub mod transport;
#[cfg(windows)]
mod win;

pub use bedside_proto as proto;
pub use bedside_proto::info::Info;
pub use bedside_proto::{Directory, RFrame, RSeries};
pub use conn::{Conn, ConnError};

use bedside_proto::{req, resp};
use std::collections::HashMap;

/// The error for a TCP address in a build without the `remote` feature.
pub const NO_NET: &str = "this bedside was built without the net feature (no TCP connections or remote hosts)";

/// How long a [`Client`] waits for an answer unless told otherwise.
pub const DEFAULT_TIMEOUT_MS: i32 = 5000;

/// A blocking connection to a daemon, authenticated if it asked for a token.
pub struct Client {
    conn: Conn,
    timeout_ms: i32,
}

impl Client {
    /// Connect to `addr` without a token: the local socket or pipe (`/path`,
    /// `./path`, `unix:PATH`; on Windows also `\\.\pipe\NAME`) or a TCP
    /// daemon with `[api] auth = "off"` (`host[:port]`, default port 7777).
    pub fn connect(addr: &str) -> Result<Client, ConnError> {
        Client::connect_with_token(addr, "")
    }

    /// Connect to `addr` and, over TCP, authenticate with the token `spec`:
    /// `file:PATH` (a private file holding `NAME SECRET`) or `env:VAR` (a
    /// variable holding it); empty: none. The local socket ignores it.
    pub fn connect_with_token(addr: &str, spec: &str) -> Result<Client, ConnError> {
        let conn = auth::open(addr, spec, DEFAULT_TIMEOUT_MS)?;
        Ok(Client { conn, timeout_ms: DEFAULT_TIMEOUT_MS })
    }

    /// Connect to `addr` and, over TCP, authenticate with `key`.
    pub fn connect_with_key(addr: &str, key: auth::Key) -> Result<Client, ConnError> {
        let conn = auth::handshake_with_key(Conn::open(addr)?, Some(key), DEFAULT_TIMEOUT_MS)?;
        Ok(Client { conn, timeout_ms: DEFAULT_TIMEOUT_MS })
    }

    /// A client on a connection that is ready (authenticated if needed).
    pub fn from_conn(conn: Conn) -> Client {
        Client { conn, timeout_ms: DEFAULT_TIMEOUT_MS }
    }

    /// How long to wait for each answer (default [`DEFAULT_TIMEOUT_MS`]).
    pub fn set_timeout_ms(&mut self, ms: u32) {
        self.timeout_ms = ms.min(i32::MAX as u32) as i32;
    }

    /// The daemon's info: host, version, protocol, and what it serves.
    pub fn info(&mut self) -> Result<Info, ConnError> {
        let mut b = Vec::with_capacity(5);
        proto::simple(&mut b, req::INFO);
        let p = self.conn.request(&b, resp::INFO, self.timeout_ms)?;
        Ok(Info::parse(&p))
    }

    /// History of `names` over `[start, end)` (Unix seconds) in buckets of
    /// `step` seconds; the daemon answers from its finest tier that covers
    /// the range. A range the daemon would refuse fails here, without a
    /// round trip, with the error it would send (`BadRange`, `TooLarge`);
    /// so does a request the protocol cannot carry (more than 65535 names,
    /// a name over 65535 bytes, a frame over [`proto::MAX_REQUEST`]), as
    /// `TooLarge`.
    pub fn history(&mut self, start: i64, end: i64, step: u32, names: &[&str]) -> Result<RFrame, ConnError> {
        proto::check_query(start, end, step, names).map_err(|e| ConnError::Server(e.to_string()))?;
        let too_large = || ConnError::Server("TooLarge".into());
        if names.len() > u16::MAX as usize || names.iter().any(|n| n.len() > u16::MAX as usize) {
            return Err(too_large());
        }
        let mut b = Vec::new();
        proto::encode_query(&mut b, start, end, step, names);
        if b.len() - 4 > proto::MAX_REQUEST as usize {
            return Err(too_large());
        }
        self.conn.send(&b)?;
        let (ty, p) = self.conn.await_any(&[resp::RESULT, resp::COMPACT], self.timeout_ms)?;
        Ok(proto::decode_any(ty, &p)?)
    }

    /// Send a request frame (built with [`proto`]) and wait for the answer
    /// of type `want`: its payload. For the requests this type has no
    /// method for (processes, sensors, jobs, agents).
    pub fn request(&mut self, frame: &[u8], want: u8) -> Result<Vec<u8>, ConnError> {
        self.conn.request(frame, want, self.timeout_ms)
    }

    /// Subscribe to live samples: the daemon sends one each sampling
    /// interval (normally a second) until the connection closes.
    pub fn subscribe(mut self) -> Result<Subscription, ConnError> {
        let mut b = Vec::with_capacity(5);
        proto::simple(&mut b, req::SUBSCRIBE);
        self.conn.send(&b)?;
        let p = self.conn.await_frame(resp::DIRECTORY, self.timeout_ms)?;
        let mut s =
            Subscription { conn: self.conn, timeout_ms: self.timeout_ms, dir: Directory::default(), index: HashMap::new(), values: Vec::new(), time: 0 };
        s.set_directory(&p)?;
        Ok(s)
    }

    /// The connection, for requests of your own.
    pub fn conn(&mut self) -> &mut Conn {
        &mut self.conn
    }

    /// The connection, for a program that takes it from here.
    pub fn into_conn(self) -> Conn {
        self.conn
    }
}

/// Live samples from a daemon ([`Client::subscribe`]).
pub struct Subscription {
    conn: Conn,
    timeout_ms: i32,
    dir: Directory,
    index: HashMap<String, usize>,
    values: Vec<i32>,
    time: i64,
}

impl Subscription {
    fn set_directory(&mut self, payload: &[u8]) -> Result<(), ConnError> {
        self.dir = proto::decode_directory(payload)?;
        self.index = self.dir.series.iter().enumerate().map(|(i, (n, _))| (n.clone(), i)).collect();
        Ok(())
    }

    /// Wait for the next sample (up to the client's timeout; a sample comes
    /// every sampling interval, the info's `interval`, so set the timeout
    /// above it with [`Client::set_timeout_ms`] before subscribing to a
    /// daemon that samples less often than every few seconds). A new
    /// directory on the way is taken in.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Sample<'_>, ConnError> {
        loop {
            let (ty, p) = self.conn.await_any(&[resp::DIRECTORY, resp::LIVE], self.timeout_ms)?;
            if ty == resp::DIRECTORY {
                self.set_directory(&p)?;
                continue;
            }
            self.time = proto::decode_live(&p, &mut self.values)?;
            return Ok(Sample { time: self.time, sub: self });
        }
    }

    /// The series the samples carry.
    pub fn directory(&self) -> &Directory {
        &self.dir
    }

    /// The connection (its descriptor can be polled for the next sample).
    pub fn conn(&mut self) -> &mut Conn {
        &mut self.conn
    }
}

/// One live sample: a value per series of the directory.
pub struct Sample<'a> {
    time: i64,
    sub: &'a Subscription,
}

impl Sample<'_> {
    /// When it was taken, Unix seconds.
    pub fn time(&self) -> i64 {
        self.time
    }

    /// The real value of series `name` (e.g. `cpu` in %, `mem.used` in
    /// MiB), if the host has it and it was measured this time.
    pub fn get(&self, name: &str) -> Option<f64> {
        self.at(*self.sub.index.get(name)?)
    }

    fn at(&self, i: usize) -> Option<f64> {
        let v = *self.sub.values.get(i)?;
        let scale = self.sub.dir.series.get(i)?.1.max(1);
        (v != proto::NONE).then(|| v as f64 / scale as f64)
    }

    /// Every series and its real value, in directory order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Option<f64>)> + '_ {
        self.sub.dir.series.iter().enumerate().map(|(i, (n, _))| (n.as_str(), self.at(i)))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::transport::{LocalStream, Stream};
    use proto::codec::Put;
    use std::io::Write;

    /// A fake daemon on a socket pair: the client sees its info, a history
    /// answer and two live samples.
    #[test]
    fn client_over_a_socket_pair() {
        let (a, b) = LocalStream::pair().unwrap();
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut d = Stream::Local(a);
        let mut out = Vec::new();
        let at = proto::begin(&mut out, resp::INFO);
        out.extend_from_slice(b"host=box\nproto=3\n");
        proto::end(&mut out, at);
        let mut res = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        res.series[0].scale = 10;
        res.series[0].aggs[1].add_raw(255);
        proto::encode_result_compact(&mut out, &res, None);
        let at = proto::begin(&mut out, resp::DIRECTORY);
        out.u32le(1);
        out.u16le(2);
        proto::str16(&mut out, "cpu");
        out.u32le(10);
        proto::str16(&mut out, "mem.used");
        out.u32le(1);
        proto::end(&mut out, at);
        for (t, v) in [(1100i64, 125), (1101, proto::NONE)] {
            let at = proto::begin(&mut out, resp::LIVE);
            out.i64le(t);
            out.u16le(2);
            out.i32le(v);
            out.i32le(4096);
            proto::end(&mut out, at);
        }
        d.write_all(&out).unwrap();
        assert_eq!(c.info().unwrap().host(), Some("box"));
        let h = c.history(1000, 1060, 30, &["cpu"]).unwrap();
        assert_eq!((h.nb, h.find("cpu").unwrap().avg(0), h.find("cpu").unwrap().avg(1)), (2, None, Some(25.5)));
        assert!(matches!(c.history(10, 5, 30, &["cpu"]), Err(ConnError::Server(e)) if e == "BadRange"));
        let many = vec!["cpu"; 65536];
        assert!(matches!(c.history(1000, 1001, 1, &many), Err(ConnError::Server(e)) if e == "TooLarge"));
        let long = "x".repeat(65536);
        assert!(matches!(c.history(1000, 1001, 1, &[&long]), Err(ConnError::Server(e)) if e == "TooLarge"));
        let big = vec!["x".repeat(60000).leak() as &str; 20];
        assert!(matches!(c.history(1000, 1001, 1, &big), Err(ConnError::Server(e)) if e == "TooLarge"));
        let mut s = c.subscribe().unwrap();
        let x = s.next().unwrap();
        assert_eq!((x.time(), x.get("cpu"), x.get("mem.used"), x.get("gpu")), (1100, Some(12.5), Some(4096.0), None));
        assert_eq!(x.iter().count(), 2);
        let x = s.next().unwrap();
        assert_eq!((x.time(), x.get("cpu")), (1101, None));
    }
}
