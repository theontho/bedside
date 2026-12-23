//! Entry points of the cargo-fuzz targets in `fuzz/` (docs/FUZZING.md):
//! one function per target, taking the fuzzer's bytes. Each feeds them to
//! code that reads untrusted bytes (frames from the network, files on disk)
//! and checks what must hold whatever the input: no panic, an
//! answer that encodes and decodes, a file written back that reads back.
//!
//! `fuzz/` builds this program's source as a library with `--cfg fuzzing`
//! (cargo fuzz sets it). The tests below run every entry point over its
//! seeds (which `write_seeds` stores in `fuzz/seeds/`), so none of them
//! rots between fuzzing runs.
use crate::codec::{self, Put, Reader};
use crate::config::{self, Config};
use crate::proto::{self, Directory, QueryResult, resp};
use crate::{auth, json, sys};
use bedside_client::conn::frame_size;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A target's entry point.
pub type Target = fn(&[u8]);

/// The targets, by name (the file names under `fuzz/fuzz_targets/`).
pub const TARGETS: &[(&str, Target)] = &[
    ("frames", frames),
    ("query", query),
    ("daemon_requests", daemon_requests),
    ("tokens", tokens),
    ("chunk", chunk),
    ("column", column),
    ("wal", wal),
    ("json", json_text),
    ("config", config_text),
    ("handshake", handshake),
    ("records", records),
    ("changes", changes),
    ("tzif", tzif),
    ("helper", helper),
    ("scrub", scrub),
];

/// An hour (2026-12-08 10:00 UTC) for the stores' seeds and clocks.
pub const BASE: i64 = 1_796_724_000;

/// An empty directory of its own under the temp directory; removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!("bedside-fuzz-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&p);
        sys::mkdirp(&p).expect("scratch directory");
        Scratch(p)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------- protocol

/// `rewrite` parses `data` and writes what it got: what it wrote parses, and
/// is written the same again (the first time may round, cut and clean).
fn written_twice(what: &str, data: &[u8], rewrite: impl Fn(&[u8]) -> Option<String>) {
    let Some(one) = rewrite(data) else { return };
    let two = rewrite(one.as_bytes()).unwrap_or_else(|| panic!("{what} written do not parse: {one:?}"));
    assert_eq!(one, two, "{what} written twice");
}

/// The payload of a client's request as the daemon decodes it: what it
/// takes encodes to a payload that decodes to the same.
pub fn request_payload(ty: u8, payload: &[u8]) {
    let mut b = Vec::new();
    match ty {
        proto::req::PROCS => {
            if let Ok(r) = proto::procs::decode_request(payload)
                && let Some(k) = proto::procs::SortKey::ALL.into_iter().find(|k| k.as_u8() == r.key)
            {
                match r.name.as_str() {
                    "" => proto::procs::request_pids_frame(&mut b, k, r.n, &r.pids).expect("at most MAX_PIDS"),
                    name => proto::procs::request_named_frame(&mut b, k, r.n, name).expect("at most MAX_NAME"),
                }
                assert_eq!(payload, &b[5..], "a process request reads back");
            }
        }
        proto::req::LISTENING => {
            if let Ok(names) = proto::listening::decode_request(payload) {
                proto::listening::request_frame(&mut b, &names);
                assert_eq!(proto::listening::decode_request(&b[5..]).expect("names written read"), names);
            }
        }
        proto::req::SET_STORAGE => {
            if let Ok(set) = proto::storage::decode_set(payload) {
                proto::storage::set_frame(&mut b, &set);
                let mut again = Vec::new();
                proto::storage::set_frame(&mut again, &proto::storage::decode_set(&b[5..]).expect("settings written read"));
                assert_eq!(b, again, "storage settings written twice");
            }
        }
        proto::req::ADD_MARK => {
            if let Ok(text) = proto::marks::decode_add(payload) {
                proto::marks::add_frame(&mut b, &text);
                assert_eq!(proto::marks::decode_add(&b[5..]), Ok(text), "a note written reads back");
            }
        }
        _ => {}
    }
}

/// What a client reads from a daemon: `data` is the byte stream. Its
/// frames go through each decoder, and the stream through bedside-client
/// itself (the first byte modulo 5: info, a history query, a subscription
/// (with events when its value has the 4 set, as 7 has), the token handshake
/// or the changes). What parses writes back to the same.
pub fn frames(data: &[u8]) {
    let Some((&mode, stream)) = data.split_first() else { return };
    let mut buf = stream;
    let mut dir: Option<Directory> = None;
    let mut vals = Vec::new();
    let key = bedside_client::auth::Key::new("fuzz", [0x5a; 32]);
    let mut hs = bedside_client::auth::Handshake::with_key(Some(key.clone()));
    let mut out = Vec::new();
    while let Ok(Some(n)) = frame_size(buf, proto::MAX_FRAME as usize) {
        let (ty, p) = (buf[4], &buf[5..n]);
        match ty {
            resp::DIRECTORY => dir = proto::decode_directory(p).ok(),
            resp::LIVE => {
                let t = proto::decode_live(p, &mut vals);
                if let Ok(t) = t {
                    assert!(t.millis < 1000);
                    assert_eq!(p.len(), 10 + 4 * vals.len(), "a live frame of exactly its values");
                    let _ = (t.unix_ms(), t.system_time());
                }
                if t.is_ok()
                    && let Some(d) = &dir
                {
                    let _ = d.series.iter().zip(&vals).map(|((_, scale), v)| *v as f64 / (*scale).max(1) as f64).sum::<f64>();
                }
            }
            resp::COMPACT => {
                if let Ok(f) = proto::decode_history(p) {
                    assert!(f.series.iter().all(|s| s.buckets.len() == f.nb as usize));
                    for i in 0..f.nb as usize {
                        let at = f.at(i);
                        for s in &f.series {
                            let _ = at(&s.name);
                        }
                    }
                }
            }
            resp::SENSORS => {
                if let Ok(got) = proto::sensors::parse(p) {
                    // written back, the same readings (values are rounded
                    // on the first write only)
                    let mut text = String::new();
                    proto::sensors::write(&mut text, &got);
                    let again = proto::sensors::parse(text.as_bytes()).expect("sensors written read");
                    let mut text2 = String::new();
                    proto::sensors::write(&mut text2, &again);
                    assert_eq!(text, text2, "sensors written twice");
                }
            }
            resp::EVENTS => {
                if let Ok(got) = proto::events::parse(p) {
                    let mut text = String::new();
                    proto::events::write_header(&mut text, got.t_ms);
                    for e in &got.events {
                        proto::events::write_line(&mut text, &e.kind);
                    }
                    let again = proto::events::parse(text.as_bytes()).expect("events written read");
                    assert_eq!(again.events.len(), got.events.len(), "events write back: {text:?}");
                    assert!(again.malformed.is_empty(), "events written read: {text:?}");
                    // written again, they read the same (values are cut and
                    // cleaned on the first write only)
                    let mut text2 = String::new();
                    proto::events::write_header(&mut text2, again.t_ms);
                    for e in &again.events {
                        proto::events::write_line(&mut text2, &e.kind);
                    }
                    assert_eq!(text, text2, "events written twice");
                }
            }
            resp::PROCS => {
                written_twice("processes", p, |p| {
                    let mut s = String::new();
                    proto::procs::write(&mut s, &proto::procs::parse(p).ok()?);
                    Some(s)
                });
            }
            resp::LISTENING => {
                written_twice("listening sockets", p, |p| {
                    let mut s = String::new();
                    proto::listening::write(&mut s, &proto::listening::parse(p).ok()?);
                    Some(s)
                });
            }
            resp::STORAGE => {
                written_twice("storage facts", p, |p| {
                    let mut s = String::new();
                    proto::storage::write(&mut s, &proto::storage::parse(p));
                    Some(s)
                });
            }
            resp::CHANGES => {
                // reading what it wrote gives what it read
                if let Ok(c) = proto::changes::parse(p) {
                    let mut s = String::new();
                    proto::changes::write(&mut s, &c);
                    assert_eq!(proto::changes::parse(s.as_bytes()), Ok(c.clone()));
                    let _ = c.history_start(0);
                }
            }
            resp::MARKS => {
                written_twice("marks", p, |p| {
                    let m = proto::marks::parse(p).ok()?;
                    let mut s = String::new();
                    proto::marks::write(&mut s, m.t, &m.marks);
                    Some(s)
                });
            }
            resp::INFO => {
                let i = proto::info::Info::parse(p);
                let _ = (i.host(), i.proto(), i.interval(), i.serves_procs(), i.machine_id(), i.iter().count());
                let _ = (i.serves_events(), i.serves_changes(), i.caps().count());
            }
            _ => {}
        }
        out.clear();
        let _ = hs.on_frame(ty, p, &mut out);
        buf = &buf[n..];
    }
    // the same bytes, as a daemon's answers to bedside-client
    let Ok((a, b)) = sys::LocalStream::pair() else { return };
    let mut a = a;
    let _ = a.set_nonblocking(true);
    let _ = std::io::Write::write_all(&mut a, stream);
    let _ = a.shutdown(std::net::Shutdown::Write);
    let cn = bedside_client::Conn::new(bedside_client::transport::Stream::Local(b));
    let t = Some(std::time::Duration::from_millis(50));
    match mode % 5 {
        0 => {
            let mut c = bedside_client::Client::from_conn(cn);
            c.set_timeout(t);
            let _ = c.info();
        }
        1 => {
            let mut c = bedside_client::Client::from_conn(cn);
            c.set_timeout(t);
            if let Ok(f) = c.history(BASE, BASE + 3600, 60, &["cpu", "mem.used"]) {
                assert!(f.series.iter().all(|s| s.buckets.len() == f.nb as usize));
            }
        }
        2 => {
            let mut c = bedside_client::Client::from_conn(cn);
            c.set_timeout(t);
            let sub = if mode & 4 != 0 { c.subscribe_events() } else { c.subscribe() };
            if let Ok(mut s) = sub {
                if mode & 4 != 0 {
                    let mut n = 0;
                    while let Ok(e) = s.next_event(t) {
                        assert!(!e.kind.name().is_empty());
                        n += 1;
                        if n == 64 {
                            break;
                        }
                    }
                    assert!(s.drain_events().map_or(0, |d| d.events.len()) <= bedside_client::MAX_EVENTS);
                }
                for _ in 0..64 {
                    match s.next() {
                        Ok(x) => {
                            // (saturating at the ends of i64)
                            if x.time().unsigned_abs() < 1 << 50 {
                                assert_eq!(x.time_ms().div_euclid(1000), x.time());
                            }
                            let _ = (x.system_time(), x.subsec_millis(), x.get("cpu"), x.iter().count());
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        4 => {
            let mut c = bedside_client::Client::from_conn(cn);
            c.set_timeout(t);
            let _ = c.changes(&proto::changes::Cursor::NONE);
        }
        _ => {
            // the whole handshake, with a token (the Noise message made up
            // by the fuzzer never verifies)
            let hs = bedside_client::auth::Handshake::with_key(Some(key));
            if let Ok(cn) = bedside_client::auth::run(cn, hs, t) {
                assert!(!cn.is_encrypted(), "a session from a made-up `X`");
            }
        }
    }
    drop(a);
}

/// The daemon's check of a history query (`c`), then its answer: when the
/// check passes, the answer fits in a frame, and it decodes to the buckets
/// it was made from. `data` is a `c` payload; bytes after it add values to
/// buckets (a series byte, a bucket `u32`, a value `i32`).
pub fn query(data: &[u8]) {
    let mut r = Reader::new(data);
    let (Ok(start), Ok(stop), Ok(step), Ok(n)) = (r.i64le(), r.i64le(), r.u32le(), r.u16le()) else { return };
    let mut raw = Vec::new();
    for _ in 0..n {
        let Ok(len) = r.u16le() else { return };
        let Ok(name) = r.take(len as usize) else { return };
        raw.push(name);
    }
    if proto::check_query(start, stop, step.max(1), &raw).is_err() {
        return;
    }
    let names: Vec<&str> = raw.iter().map(|b| std::str::from_utf8(b).unwrap_or("\0")).collect();
    let mut res = QueryResult::new(&names, start, stop, step.max(1), "raw");
    while let (Ok(si), Ok(bi), Ok(v)) = (r.byte(), r.u32le(), r.i32le()) {
        if res.series.is_empty() || res.nb == 0 {
            break;
        }
        let ns = res.series.len();
        let nb = res.nb;
        let s = &mut res.series[si as usize % ns];
        s.scale = 1 + si as u32 % 3;
        s.aggs[bi as usize % nb].add_raw(v as i64);
    }
    let mut b = Vec::new();
    // the check bounds an answer to a frame
    proto::history_frame(&mut b, &res, Some(&raw)).expect("a checked query's answer fits in a frame");
    assert!(b.len() - 4 <= proto::MAX_FRAME as usize, "an answer of {} bytes", b.len());
    let utf8 = raw.iter().all(|n| std::str::from_utf8(n).is_ok_and(|s| s.len() <= u16::MAX as usize));
    match proto::decode_history(&b[5..]) {
        Ok(f) => {
            let want = proto::RFrame::from_result(&res);
            assert_eq!((f.start, f.step, f.nb, f.series.len()), (want.start, want.step, want.nb, want.series.len()));
            for (got, want) in f.series.iter().zip(&want.series) {
                assert_eq!(got.name, want.name);
                for (x, y) in got.buckets.iter().zip(&want.buckets) {
                    assert_eq!((x.n, x.min, x.avg, x.max), (y.n, y.min, y.avg, y.max), "series {}", got.name);
                }
            }
        }
        // names that are not UTF-8 are echoed as sent, which a client
        // refuses
        Err(_) => assert!(!utf8, "an answer does not decode"),
    }
}

/// Requests from a client to a daemon ([`crate::daemon::fuzz_requests`]).
pub fn daemon_requests(data: &[u8]) {
    crate::daemon::fuzz_requests(data);
}

/// The daemon's tokens file and a client's key file: a tokens file that
/// parses reads back the same after `bedside token` writes it.
pub fn tokens(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    if let Ok(list) = auth::parse_tokens(&text) {
        let back = auth::parse_tokens(&auth::tokens_text(&list)).expect("a written tokens file parses");
        assert_eq!(back.len(), list.len());
        for (a, b) in back.iter().zip(&list) {
            assert_eq!((&a.name, a.secret, &a.extra), (&b.name, b.secret, &b.extra));
        }
    }
    if let Ok(k) = bedside_client::auth::Key::parse(&text) {
        assert!(proto::auth::valid_name(&k.name));
    }
}

// ------------------------------------------------------------- encryption

/// The handshake: `data` as a client's frames to a daemon that requires
/// a token (as [`daemon_requests`] takes them, from the first frame on),
/// as a daemon's frames to a client with a token, and whole as each
/// handshake message and decoder takes it. The Noise messages fail (they are not keyed by the token);
/// nothing panics, and nothing is accepted.
#[cfg(feature = "net")]
pub fn handshake(data: &[u8]) {
    use bedside_client::secure::{Initiator, respond};
    use proto::auth;
    crate::daemon::fuzz_handshake(data);
    let _ = (auth::hello_version(data), auth::parse_key_exchange(data), auth::record_size(data));
    if let Ok(ch) = auth::parse_challenge(data) {
        assert_eq!(ch.nonce.is_some(), ch.mode == auth::Mode::Required);
    }
    if let Some(v) = auth::parse_version_error(&String::from_utf8_lossy(data)) {
        let _ = v;
    }
    let secret = [0x5a; 32];
    let prologue = auth::noise_prologue(&4u32.to_le_bytes(), data.get(..37).unwrap_or(data), "fuzz");
    if let Ok((init, _)) = Initiator::start(&secret, &prologue) {
        assert!(init.finish(data).is_err(), "a daemon's message the fuzzer made up");
    }
    assert!(respond(&secret, &prologue, data).is_err(), "a client's message the fuzzer made up");
    // the client's half, fed the same bytes as a daemon's frames
    let key = bedside_client::auth::Key::new("fuzz", secret);
    let mut hs = bedside_client::auth::Handshake::with_key(Some(key));
    hs.first_frame(&mut Vec::new());
    let mut buf = data.get(1..).unwrap_or(&[]);
    let mut out = Vec::new();
    while let Ok(Some(n)) = frame_size(buf, proto::MAX_FRAME as usize) {
        out.clear();
        match hs.on_frame(buf[4], &buf[5..n], &mut out) {
            Ok(Some(_)) => assert!(!hs.is_encrypted(), "a session from a made-up `X`"),
            Ok(None) => {}
            Err(_) => break,
        }
        buf = &buf[n..];
    }
}

#[cfg(not(feature = "net"))]
pub fn handshake(_: &[u8]) {}

/// The record layer after a real handshake: the
/// daemon reading a client's records ([`crate::daemon::fuzz_records`]),
/// and bedside-client reading a daemon's, both from the stream `data`
/// describes ([`sealed_stream`]). Records that verify are opened, any
/// other ends the session; nothing panics.
#[cfg(feature = "net")]
pub fn records(data: &[u8]) {
    use bedside_client::secure::{Initiator, respond};
    crate::daemon::fuzz_records(data);
    let secret = [0x5a; 32];
    let prologue = proto::auth::noise_prologue(&4u32.to_le_bytes(), &[2; 37], "fuzz");
    let Ok((init, m1)) = Initiator::start(&secret, &prologue) else { panic!("initiator") };
    let Ok((m2, mut server)) = respond(&secret, &prologue, &m1) else { panic!("responder") };
    let Ok(client) = init.finish(&m2) else { panic!("finish") };
    let wire = sealed_stream(&mut server, data, |t| t);
    let Ok((a, b)) = sys::LocalStream::pair() else { return };
    let mut a = a;
    let _ = a.set_nonblocking(true);
    // what the socket takes at once (a few KB at least); the rest is lost
    let mut sent = 0;
    while sent < wire.len() {
        match std::io::Write::write(&mut a, &wire[sent..]) {
            Ok(n) if n > 0 => sent += n,
            _ => break,
        }
    }
    let _ = a.shutdown(std::net::Shutdown::Write);
    let mut cn = bedside_client::Conn::new(bedside_client::transport::Stream::Local(b));
    if cn.start_encryption(client).is_err() {
        return;
    }
    let t = Some(std::time::Duration::from_millis(50));
    for _ in 0..256 {
        while let Ok(Some((ty, p))) = cn.poll_frame_ref() {
            if ty == resp::INFO {
                let _ = proto::info::Info::parse(p).host();
            }
        }
        match cn.fill(t) {
            Ok(bedside_client::Fill::Ready) => {}
            _ => break,
        }
    }
    drop(a);
}

#[cfg(not(feature = "net"))]
pub fn records(_: &[u8]) {}

/// The bytes of an encrypted stream, sealed by `ch`, that `data`
/// describes: entries of `u8` op, `u8` frame type (passed through `ty`),
/// `u16` length and payload. Each entry's frame is, by `op & 7`: sealed
/// (0, 6, 7), cut into two records at `op >> 3` (1), sealed with a bit
/// flipped at `op >> 3` (2), sent in the clear (3), sealed and sent
/// twice (4), or sealed and dropped (5).
#[cfg(feature = "net")]
pub fn sealed_stream(ch: &mut bedside_client::secure::Channel, data: &[u8], ty: impl Fn(u8) -> u8) -> Vec<u8> {
    let mut r = Reader::new(data);
    let mut wire = Vec::new();
    while let (Ok(op), Ok(t), Ok(len)) = (r.byte(), r.byte(), r.u16le()) {
        let payload = r.take((len as usize).min(r.rest())).unwrap_or(&[]);
        let mut plain = Vec::new();
        let at = proto::begin(&mut plain, ty(t));
        plain.extend_from_slice(payload);
        proto::end(&mut plain, at);
        let k = (op >> 3) as usize;
        let mut rec = Vec::new();
        match op & 7 {
            1 => {
                let cut = 1 + k % plain.len();
                let _ = ch.seal(&plain[..cut], &mut wire);
                let _ = ch.seal(&plain[cut..], &mut wire);
            }
            2 => {
                let _ = ch.seal(&plain, &mut rec);
                let i = k % rec.len();
                rec[i] ^= 1 << (op & 7);
                wire.extend_from_slice(&rec);
            }
            3 => wire.extend_from_slice(&plain),
            4 => {
                let _ = ch.seal(&plain, &mut rec);
                wire.extend_from_slice(&rec);
                wire.extend_from_slice(&rec);
            }
            5 => {
                let _ = ch.seal(&plain, &mut rec);
            }
            _ => {
                let _ = ch.seal(&plain, &mut wire);
            }
        }
    }
    wire
}

// ---------------------------------------------------------------- store

#[cfg(feature = "storage")]
fn answer_bytes(res: &QueryResult) -> Vec<u8> {
    let mut b = Vec::new();
    proto::history_frame(&mut b, res, None).expect("a chunk's answer fits in a frame");
    b
}

/// A chunk file (`data` without its CRC32, which is added): checked as
/// `fsck` does, read by queries in each tier (with and without the chunk
/// cache, which must agree), merged into rollups as a seal does (what
/// that writes must read back whole).
#[cfg(feature = "storage")]
pub fn chunk(data: &[u8]) {
    use crate::store::{self, ChunkReader, RawSeries, Tiers};
    let mut d = Vec::with_capacity(data.len() + 4);
    d.extend_from_slice(data);
    d.extend_from_slice(&codec::crc32(data).to_le_bytes());
    let (mut cols, mut u) = (Vec::new(), Vec::new());
    let _ = crate::status::check_chunk(&d, &mut cols, &mut u);
    let Ok(mut cr) = ChunkReader::open(&d) else { return };
    let mut names: Vec<String> = Vec::new();
    while let Ok(Some(e)) = cr.next_entry() {
        if names.len() < 12 && !names.iter().any(|n| *n == e.name) {
            names.push(e.name.into_owned());
        }
    }
    if !names.iter().any(|n| n == "cpu") {
        names.push("cpu".into());
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let start = if sys::sane_time(cr.start) { cr.start } else { BASE };
    let root = Scratch::new("chunk");
    let tiers = Tiers::default();
    for t in tiers.all() {
        let dir = store::tier_dir(&root.0, t.name);
        sys::mkdirp(&dir).unwrap();
        std::fs::write(dir.join(store::chunk_name(t.chunk_start(start))), &d).unwrap();
    }
    for t in tiers.all() {
        let cs = t.chunk_start(start);
        let new = || QueryResult::new(&names, cs, cs + t.chunk_secs as i64, t.interval, t.name);
        let mut a = new();
        store::query_files(&root.0, &t, &mut a);
        let mut cache = store::ChunkCache::new(store::CACHE_BYTES);
        cache.begin(&root.0);
        let (mut b, mut c) = (new(), new());
        store::FileQuerySession::new(&root.0, t, &names).fill_cached(&mut b, &mut cache);
        // again, from what the cache kept
        store::FileQuerySession::new(&root.0, t, &names).fill_cached(&mut c, &mut cache);
        let (a, b, c) = (answer_bytes(&a), answer_bytes(&b), answer_bytes(&c));
        assert!(a == b && b == c, "{} tier: the chunk cache changes the answer", t.name);
        proto::decode_history(&a[5..]).expect("the answer decodes");
    }
    // a seal: the hour's raw chunk merged, then rolled up into each tier
    if let Ok(hour) = store::Hour::decode(&d, start) {
        let raw: Vec<RawSeries> = hour.series.iter().map(|s| RawSeries { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
        let mut sc = codec::Scratch::new();
        for t in tiers.rollups() {
            if store::rollup_into(&mut sc, &root.0, &t, start, hour.interval, &raw).is_ok() {
                let back = store::read_chunk(&store::tier_dir(&root.0, t.name), t.chunk_start(start)).expect("the rollup was written");
                let checked = crate::status::check_chunk(&back, &mut cols, &mut u);
                assert!(checked.is_ok(), "{} tier: a rollup written does not read back: {checked:?}", t.name);
            }
        }
    }
}

/// One encoded column: the first two bytes are its slot count (1-4096).
/// A column that decodes encodes again to the same values.
pub fn column(data: &[u8]) {
    if data.len() < 2 {
        return;
    }
    let slots = 1 + u16::from_le_bytes([data[0], data[1]]) as usize % 4096;
    let (mut out, mut u) = (vec![0i64; slots], Vec::new());
    if codec::decode_column(&mut Reader::new(&data[2..]), &mut out, &mut u).is_err() {
        return;
    }
    let mut enc = Vec::new();
    if codec::encode_column(&mut codec::Scratch::new(), &mut enc, &out).is_ok() {
        let mut back = vec![0i64; slots];
        codec::decode_column(&mut Reader::new(&enc), &mut back, &mut u).expect("an encoded column decodes");
        assert_eq!(back, out);
    }
}

/// The WAL: a flags byte, then (bit 0 clear) records as a `u16` length and
/// a payload, written with their length and CRC32 as the daemon writes
/// them, or (bit 0 set) the file's bytes as they are. Read as `summary`
/// reads it without a daemon, then recovered as a daemon starts (sealing
/// the hour it holds), appended to and queried.
#[cfg(feature = "storage")]
pub fn wal(data: &[u8]) {
    use crate::db::Db;
    use crate::series::Registry;
    use crate::store::Tiers;
    let Some((&flags, rest)) = data.split_first() else { return };
    let mut w = Vec::new();
    if flags & 1 != 0 {
        w.extend_from_slice(rest);
    } else {
        let mut r = Reader::new(rest);
        while let Ok(len) = r.u16le() {
            let p = r.take((len as usize).min(r.rest())).unwrap_or(&[]);
            w.u32le(p.len() as u32);
            w.u32le(codec::crc32(p));
            w.extend_from_slice(p);
        }
    }
    let root = Scratch::new("wal");
    std::fs::write(root.0.join("wal"), &w).unwrap();
    let tiers = Tiers::default();
    if let Some((db, reg)) = Db::read_wal(&root.0, tiers) {
        let names: Vec<&str> = reg.list.iter().take(8).map(|s| s.name.as_str()).collect();
        let mut res = QueryResult::new(&names, db.open_start, db.open_start + 3600, 1, "raw");
        db.add_open_to_result(&reg, &mut res);
        let b = answer_bytes(&res);
        proto::decode_history(&b[5..]).expect("the answer decodes");
    }
    let mut db = Db::new(&root.0, tiers).unwrap();
    db.quiet = true;
    let mut reg = Registry::new();
    let now = BASE + 1800;
    if db.recover(&mut reg, now).is_ok() {
        reg.add("cpu", 100);
        let vals: Vec<i64> = (0..reg.count() as i64).collect();
        let _ = db.append(&mut reg, now + 1, &vals);
        let names: Vec<&str> = reg.list.iter().rev().take(8).map(|s| s.name.as_str()).collect();
        let res = db.query(&reg, &names, BASE - 3600, now + 60, 60);
        let b = answer_bytes(&res);
        proto::decode_history(&b[5..]).expect("the answer decodes");
    }
    db.close();
}

#[cfg(not(feature = "storage"))]
pub fn chunk(_: &[u8]) {}

#[cfg(not(feature = "storage"))]
pub fn wal(_: &[u8]) {}

// ---------------------------------------------------------------- text

/// The JSON parser: every string of a parsed value quotes back to itself,
/// and an error is within the text.
pub fn json_text(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    match json::parse(&text) {
        Ok(v) => {
            fn walk(v: &json::Value, n: &mut usize) {
                *n += 1;
                match v {
                    json::Value::Str(s) => assert_eq!(json::parse(&json::quote(s)).unwrap().as_str(), Some(s.as_str())),
                    json::Value::Arr(a) => a.iter().for_each(|x| walk(x, n)),
                    json::Value::Obj(kv) => kv.iter().for_each(|(k, x)| {
                        assert_eq!(json::parse(&json::quote(k)).unwrap().as_str(), Some(k.as_str()));
                        walk(x, n)
                    }),
                    _ => {}
                }
            }
            let mut n = 0;
            walk(&v, &mut n);
            assert!(n <= text.len(), "{n} values from {} bytes", text.len());
        }
        Err(json::ParseError(at)) => assert!(at <= text.len(), "error at {at} of {}", text.len()),
    }
}

/// The config file: one that loads still loads after the TUI's storage
/// page writes its `[retention]` and `[budget]` keys into it, with them,
/// and after `bedside storage` writes a plan's, with whose each is.
pub fn config_text(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let mut cfg = Config::default();
    if config::apply(&mut cfg, &text).is_err() {
        return;
    }
    config::finish(&mut cfg);
    let text = config::set_keys(&text, "retention", &[("raw", Some(config::fmt_retention(7 * 86400))), ("15m", None)]);
    let text = config::set_keys(&text, "budget", &[("total", Some("\"20G\"".into())), ("raw", None)]);
    let mut back = Config::default();
    if let Err(e) = config::apply(&mut back, &text) {
        panic!("the edited config does not load: {e}\n{text}");
    }
    assert_eq!(back.tiers.raw.retention, 7 * 86400, "{text}");
    assert_eq!(back.budgets.total, Some(20 << 30), "{text}");
    // (the settings differ with the input's length)
    for k in [data.len(), data.len() + 5] {
        save_marked(&text, &back, k);
    }
}

/// Settings `k` saved as a planner does over the config `text` (loaded as
/// `old`): the file loads, with them and the marks asked for.
fn save_marked(text: &str, old: &Config, k: usize) {
    let bit = |n: usize| k >> n & 1 == 1;
    let auto = config::StorageAuto { total: bit(0), budget: [bit(1), bit(2), bit(3)], retention: [bit(2), bit(0), bit(1)] };
    let mut st = config::Storage::of(old);
    for c in 0..3 {
        if bit(c + 1) {
            st.retention[c] = (k as i64 % 400 + 1 + c as i64) * 86400;
        }
        st.budgets.cat[c] = bit(3 - c).then(|| (k as u64 % 900 + 1) << 20);
    }
    st.budgets.total = (!auto.total && bit(3)).then_some(3 << 30);
    let dir = Scratch::new("config");
    let path = dir.0.join("config.toml");
    std::fs::write(&path, text).expect("scratch file");
    config::save_storage_marked(&path, &config::Storage::of(old), &st, Some(auto)).expect("the config is written");
    let text = std::fs::read_to_string(&path).expect("UTF-8");
    let mut back = Config::default();
    if let Err(e) = config::apply(&mut back, &text) {
        panic!("the saved config does not load: {e}\n{text}");
    }
    assert_eq!((config::Storage::of(&back), back.storage_auto), (st, auto), "{text}");
}

/// The change journal behind `y` ([`crate::changes::fuzz_input`]): `data`
/// as the journal file a daemon reads at start; then as a `y` payload and
/// as a `Y` answer. Also as its file of marks ([`crate::marks::fuzz_input`]).
pub fn changes(data: &[u8]) {
    let dir = Scratch::new("changes");
    let path = dir.0.join(crate::changes::FILE);
    std::fs::write(&path, data).expect("scratch file");
    crate::changes::fuzz_input(&path, BASE);
    let path = dir.0.join(crate::marks::FILE);
    std::fs::write(&path, data).expect("scratch file");
    crate::marks::fuzz_input(&path, BASE);
    if let Ok(c) = proto::changes::decode_request(data) {
        let mut b = Vec::new();
        proto::changes::request_frame(&mut b, &c);
        assert_eq!(&b[5..], data);
    }
    if let Ok(c) = proto::changes::parse(data) {
        let mut s = String::new();
        proto::changes::write(&mut s, &c);
        assert_eq!(proto::changes::parse(s.as_bytes()), Ok(c));
    }
}

/// A zone file of the tz database ([`crate::tz::fuzz_input`]).
pub fn tzif(data: &[u8]) {
    crate::tz::fuzz_input(data);
}

/// Windows power replies and the macOS root helper protocol, both ways: `data` as the text of each
/// answer the daemon reads, as `wdutil`'s output, and as the request lines
/// the helper (root) reads from a client.
pub fn helper(data: &[u8]) {
    use crate::win_helper::power;
    if let Some((state, mask)) = power::State::parse(data) {
        assert_eq!(state.caps(mask), data);
    }
    if let Some(snapshot) = power::decode(data) {
        let mut out = Vec::new();
        power::encode(snapshot, &mut out);
        assert_eq!(out, data);
    }
    if let Ok(smart) = crate::win_helper::decode_smart_slice(data) {
        let mut out = Vec::new();
        crate::win_helper::encode_smart(&mut out, smart.as_deref());
        assert_eq!(crate::win_helper::decode_smart_slice(&out).expect("encoded smart parses"), smart);
    }
    let _ = crate::collect::smart_raw::parse_ata_smart_page("disk0", true, data, Some(data));
    use crate::macos_helper as h;
    let parsed = |d: &[u8]| String::from_utf8_lossy(d).into_owned();
    written_twice("processes", data, |d| {
        let (rows, unreadable) = h::parse_procs_response(&parsed(d));
        let mut s = String::new();
        rows.iter().for_each(|r| h::format_proc_row(&mut s, r));
        Some(s + &format!("unreadable\t{unreadable}\n\n"))
    });
    written_twice("metadata", data, |d| {
        let mut s = String::new();
        h::parse_meta_response(&parsed(d)).iter().for_each(|r| h::format_meta_row(&mut s, r));
        Some(s + "\n")
    });
    written_twice("environments", data, |d| {
        let envs = h::parse_env_response(&parsed(d))?;
        let mut pids: Vec<_> = envs.keys().copied().collect();
        pids.sort_unstable();
        let mut s = String::new();
        pids.iter().for_each(|p| h::format_env_row(&mut s, *p, &envs[p]));
        Some(s + "\n")
    });
    let wifi = |w: h::WifiInfo| {
        let mut s = String::new();
        h::format_wifi(&mut s, &w);
        Some(s + "\n")
    };
    written_twice("Wi-Fi", data, |d| wifi(h::parse_wifi_response(&parsed(d))));
    if let Some(s) = wifi(h::parse_wdutil_info(&parsed(data))) {
        written_twice("wdutil", s.as_bytes(), |d| wifi(h::parse_wifi_response(&parsed(d))));
    }
    written_twice("sockets", data, |d| {
        let (socks, unreadable) = crate::listening::parse_helper(&parsed(d))?;
        let mut s = String::new();
        crate::listening::format_helper(&mut s, &socks, unreadable);
        Some(s + "\n")
    });
    written_twice("inspect", data, |d| {
        let info = h::parse_inspect_response(&parsed(d))?;
        let mut s = String::new();
        h::format_inspect(&mut s, &info);
        Some(s + "\n")
    });
    written_twice("threads", data, |d| {
        let rows = h::parse_threads_response(&parsed(d))?;
        let mut s = String::new();
        rows.iter().for_each(|r| h::format_thread_row(&mut s, r));
        Some(s + "\n")
    });
    let _ = h::parse_env_all_response(&parsed(data));
    for line in parsed(data).lines() {
        if let Some(rest) = line.strip_prefix("M ") {
            let (_, pids) = h::parse_meta_request(rest);
            assert!(pids.len() <= h::MAX_META_PIDS && pids.iter().all(|&p| p > 0));
        }
        if let Some(rest) = line.strip_prefix("E ") {
            let (pids, names) = h::parse_env_request(rest);
            assert!(pids.len() <= h::MAX_ENV_PIDS && pids.iter().all(|&p| p > 0));
            if !pids.is_empty() {
                let req = h::env_request(&pids, &names);
                assert_eq!(h::parse_env_request(req["E ".len()..].trim_end_matches('\n')), (pids, names));
            }
        }
    }
}

/// Messages with the paths in a home directory hidden (privacy 1 and
/// above); the text can come from a daemon.
#[cfg(feature = "tui")]
pub fn scrub(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let a = crate::tui::anon::Anon::new();
    assert_eq!(a.scrub(0, &text), text);
    let out = a.scrub(1, &text);
    assert!(!out.contains("/Users/") && !out.contains("/home/"), "{text:?} -> {out:?}");
}

#[cfg(not(feature = "tui"))]
pub fn scrub(_: &[u8]) {}

// ---------------------------------------------------------------- seeds

// (the seeds, and the tests over them, use every part: the default build)

/// The seed inputs of each target, from the shapes the tests use.
#[cfg(all(test, feature = "storage"))]
pub fn seeds(target: &str) -> Vec<Vec<u8>> {
    match target {
        "frames" => seeds::frames(),
        "query" => seeds::query(),
        "daemon_requests" => seeds::daemon_requests(),
        "tokens" => seeds::tokens(),
        "chunk" => seeds::chunk(),
        "column" => seeds::column(),
        "wal" => seeds::wal(),
        "json" => seeds::json(),
        "config" => seeds::config(),
        "handshake" => seeds::handshake(),
        "records" => seeds::records(),
        "changes" => seeds::changes(),
        "tzif" => crate::tz::fuzz_seeds(),
        "helper" => seeds::helper(),
        "scrub" => seeds::scrub(),
        t => panic!("no target {t}"),
    }
}

#[cfg(all(test, feature = "storage"))]
mod seeds {
    use super::*;
    use crate::store::{self, OwnedSeries, RawSeries, Tiers};

    fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        let at = proto::begin(&mut b, ty);
        b.extend_from_slice(payload);
        proto::end(&mut b, at);
        b
    }

    fn result(nb: usize) -> QueryResult {
        let mut res = QueryResult::new(&["cpu", "mem.used", "c.0"], BASE, BASE + 60 * nb as i64, 60, "1m");
        for (si, s) in res.series.iter_mut().enumerate() {
            s.scale = [100, 1, 100][si];
            for (i, a) in s.aggs.iter_mut().enumerate() {
                if (i + si) % 5 != 0 {
                    a.add_raw((i * i + si * 1000) as i64);
                    a.add_raw(i as i64 * 3);
                }
            }
        }
        res
    }

    pub fn frames() -> Vec<Vec<u8>> {
        let info = frame(
            resp::INFO,
            b"host=nas\nversion=0.4.0\nproto=4\ninterval=1\nprocs=cpu,mem\nsensors=1\nauth=required\ncaps=changes,events,names,marks,procs-name\n",
        );
        let mut dir = Vec::new();
        dir.u32le(7);
        dir.u16le(3);
        for (n, s) in [("cpu", 100u32), ("mem.used", 1), ("c.0", 100)] {
            proto::str16(&mut dir, n);
            dir.u32le(s);
        }
        let dir = frame(resp::DIRECTORY, &dir);
        let live = |t: i64, v: &[i32]| {
            let mut b = Vec::new();
            proto::live_frame(&mut b, t * 1000, v.iter().copied());
            b
        };
        let live_ms = |t: i64, ms: u16, v: &[i32]| {
            let mut b = Vec::new();
            proto::live_frame(&mut b, t * 1000 + i64::from(ms), v.iter().copied());
            b
        };
        let mut c = Vec::new();
        proto::history_frame(&mut c, &result(60), None).unwrap();
        let mut challenge = Vec::new();
        proto::auth::challenge_frame(&mut challenge, proto::auth::Mode::Required, Some(&[7; proto::auth::NONCE_LEN]));
        let mut open = Vec::new();
        proto::auth::challenge_frame(&mut open, proto::auth::Mode::Off, None);
        let x = frame(proto::auth::resp::KEY_EXCHANGE, &[9; 48]);
        // a protocol 3 daemon's challenge, and its errors
        let mut old = vec![2];
        old.extend_from_slice(&[7; proto::auth::NONCE_LEN]);
        let err = frame(resp::ERR, b"BadRange");
        let y = {
            use proto::events::EventKind;
            let mut l = proto::listening::Listener::new(proto::listening::Proto::Udp, "::".parse().unwrap(), 5353);
            l.pid = Some(9);
            l.name = "mdns".into();
            l.args = Some("mdns -v".into());
            let mut text = String::new();
            proto::events::write_header(&mut text, BASE * 1000 + 250);
            for k in [EventKind::ListenerOpened(l.clone()), EventKind::ListenerClosed(l), EventKind::Resync { dropped: 3 }] {
                proto::events::write_line(&mut text, &k);
            }
            text.push_str("ev=future.kind\tx=1\n");
            frame(resp::EVENTS, text.as_bytes())
        };
        let cat = |mode: u8, parts: &[&[u8]]| {
            let mut v = vec![mode];
            for p in parts {
                v.extend_from_slice(p);
            }
            v
        };
        vec![
            cat(0, &[&info]),
            cat(0, &[&err]),
            cat(1, &[&c]),
            cat(1, &[&err]),
            cat(2, &[&dir, &live(BASE, &[1500, 42, proto::NONE]), &live(BASE + 1, &[1600, 43]), &dir, &live(BASE + 2, &[1, 2, 3])]),
            // (7: modulo 5 a subscription, with the 4 set)
            // a subscription with events: between the samples, and before
            // the directory's answer
            cat(7, &[&dir, &live(BASE, &[1500, 42, 7]), &y, &live(BASE + 1, &[1600, 43]), &y]),
            cat(7, &[&y, &dir, &y, &live(BASE, &[1])]),
            cat(3, &[&challenge, &x]),
            cat(3, &[&open]),
            cat(3, &[&frame(proto::auth::resp::CHALLENGE, &[0])]),
            cat(3, &[&frame(proto::auth::resp::CHALLENGE, &old)]),
            cat(3, &[&frame(resp::ERR, b"EncryptRequired")]),
            cat(3, &[&frame(resp::ERR, proto::auth::err::CLIENT_TOO_NEW.as_bytes())]),
            cat(3, &[&challenge, &frame(resp::ERR, b"AuthFailed")]),
            // a daemon that samples every 250 ms
            cat(2, &[&dir, &live_ms(BASE, 0, &[1500, 42, 7]), &live_ms(BASE, 250, &[1600, 43]), &live_ms(BASE, 999, &[1, 2, 3]), &live(BASE + 1, &[1])]),
            cat(4, &[&changes_answer()]),
            cat(4, &[&frame(resp::CHANGES, b"t=x\ncursor=12\nfull=1\nhistory.oldest.raw=-5\n")]),
            // the answers made of text, after an `H` that does not parse
            cat(0, &[&frame(resp::EVENTS, b"\xff"), &texts()]),
        ]
    }

    /// `N`, `P`, `T`, `V` and `O` answers.
    fn texts() -> Vec<u8> {
        let mut p = proto::procs::Processes::default();
        p.procs = 2;
        let mut r = proto::procs::Process::default();
        (r.pid, r.name, r.user) = (42, "bedside".into(), "mac".into());
        (r.cpu, r.mem, r.watts, r.ppid, r.state) = (Some(12.5), Some(8 << 20), Some(0.25), Some(1), Some('S'));
        r.args = Some("bedside daemon".into());
        p.processes = vec![r];
        let mut procs = String::new();
        proto::procs::write(&mut procs, &p);
        let mut l = proto::listening::Listening::default();
        (l.time, l.complete, l.source, l.env) = (BASE, true, "procfs".into(), proto::listening::EnvStatus::Sent);
        let mut s = proto::listening::Listener::new(proto::listening::Proto::Tcp, "::1".parse().unwrap(), 7777);
        (s.pid, s.name, s.args) = (Some(42), "bedside".into(), Some("bedside daemon".into()));
        s.env = Some(vec![("A".into(), "x y%".into())]);
        l.listeners = vec![s];
        let mut socks = String::new();
        proto::listening::write(&mut socks, &l);
        let mut storage = String::new();
        proto::storage::write(&mut storage, &proto::storage::Facts::default());
        [
            frame(resp::SENSORS, b"cpu\ttemp\tc\t51.5\t90\npower\tUnder-voltage\ttext\tno\n"),
            frame(resp::PROCS, procs.as_bytes()),
            frame(resp::LISTENING, socks.as_bytes()),
            frame(resp::STORAGE, storage.as_bytes()),
            frame(resp::RELOADED, b"reloaded"),
        ]
        .concat()
    }

    /// The helper's answers, its requests, `wdutil info`.
    pub fn helper() -> Vec<Vec<u8>> {
        use crate::macos_helper as h;
        let mut env = String::new();
        h::format_env_row(&mut env, 42, &[("A".into(), "x y\tz".into()), ("B".into(), String::new())]);
        use crate::win_helper::power;
        let mut snapshot = Vec::new();
        power::encode(Some(power::Power { ms: 123, package: Some(120), cores: Some(80) }), &mut snapshot);
        vec![
            b"42\t999\t12345\t65536\t100\t200\t777\n99\t1000\t0\t4096\t0\t0\t0\nunreadable\t3\n\n".to_vec(),
            b"42\t501\t1\tR\tbedside\tbedside daemon\n1\t0\t0\t-\tlaunchd\t\n\n".to_vec(),
            env.into_bytes(),
            b"rssi=-60\nnoise=-90\ntx_rate=866.0\ncca=12\nchannel=5g149/80\n\n".to_vec(),
            b"WIFI\n    RSSI                 : -54 dBm\n    Tx Rate              : 866.7 Mbps\n    CCA                  : 12 %\n    Channel              : 5g149/80\nBLUETOOTH\n".to_vec(),
            b"tcp\t127.0.0.1\t7777\t42\t501\nudp\t::\t5353\t0\t-1\nunreadable\t0\n\n".to_vec(),
            b"V\nP\nM 1 42,7\nM 0 -1,x\nE 42,7 PATH HOME\nW\nS\n".to_vec(),
            b"err unknown\n\n".to_vec(),
            snapshot,
            vec![0, 1, 6, 24],
            vec![1, 0, 0, 0, 0],
        ]
    }

    pub fn scrub() -> Vec<Vec<u8>> {
        vec![
            b"cannot read '/Users/me/x y': no such file; see /home/me/.config (or ~/a), /root".to_vec(),
            br"C:\Users\me\bedside.log: denied".to_vec(),
            b"nothing to hide".to_vec(),
            // no drive letter: it took the line end for one, found a path of
            // no length there, and never got past it
            b"x\n:\\Users\\me\\a and ':\\Users\\me".to_vec(),
        ]
    }

    fn changes_answer() -> Vec<u8> {
        let mut c = proto::changes::Changes::default();
        c.t = BASE;
        c.cursor = proto::changes::Cursor::from_bytes([1; proto::changes::CURSOR_LEN]);
        c.history_from = Some(BASE - 3600);
        c.history_oldest = [Some(BASE - 86400), Some(BASE - 30 * 86400), None];
        let mut s = String::new();
        proto::changes::write(&mut s, &c);
        frame(resp::CHANGES, s.as_bytes())
    }

    /// Journal files (the daemon's, a folded one, a torn one, another
    /// format), a `y` payload and a `Y` answer.
    pub fn changes() -> Vec<Vec<u8>> {
        let dir = Scratch::new("changes-seed");
        let path = dir.0.join(crate::changes::FILE);
        let mut j = crate::changes::Journal::open(Some(path.clone()), BASE);
        j.cursor();
        j.note(crate::changes::Store::History, BASE - 7200, BASE - 7200, BASE);
        drop(j);
        let file = std::fs::read(&path).expect("journal");
        let mut y = Vec::new();
        proto::changes::request_frame(&mut y, &proto::changes::Cursor::from_bytes([7; proto::changes::CURSOR_LEN]));
        vec![
            file.clone(),
            b"bedside changes 1\nid 00000000000000ff\nbase 9000\nfloor h 1796000000\nh 1796724000\nh 1796720000\n".to_vec(),
            [&file[..], b"h 17967"].concat(),
            b"bedside changes 2\nid 1\n".to_vec(),
            y[5..].to_vec(),
            changes_answer()[5..].to_vec(),
            b"bedside marks 1\nt=1796724000\tkind=note\ttext=new kernel\nt=1796720000\tkind=suspend\tend=1796723000\nt=17967".to_vec(),
        ]
    }

    pub fn query() -> Vec<Vec<u8>> {
        let q = |start: i64, stop: i64, step: u32, names: &[&str], vals: &[(u8, u32, i32)]| {
            let mut b = Vec::new();
            proto::query_frame(&mut b, start, stop, step, names);
            let mut v = b[5..].to_vec();
            for &(s, i, x) in vals {
                v.push(s);
                v.u32le(i);
                v.i32le(x);
            }
            v
        };
        vec![
            q(BASE, BASE + 3600, 60, &["cpu", "mem.used"], &[(0, 0, 5), (0, 1, -7), (1, 0, 1 << 30), (0, 0, i32::MIN)]),
            q(BASE, BASE + 86400, 1, &["cpu"], &[(0, 86399, 1), (0, 5, 2)]),
            q(BASE, BASE + 7 * 86400, 900, &["cpu", "c.0", "c.1", "p.sys"], &[]),
            q(-(1 << 40), (1 << 40) + 1, u32::MAX, &["x"], &[(0, 0, i32::MAX)]),
            q(BASE, BASE + 1, 0, &[], &[]),
        ]
    }

    pub fn daemon_requests() -> Vec<Vec<u8>> {
        let req = |flags: u8, frames: &[(u8, Vec<u8>)]| {
            let mut v = vec![flags, 127, 0, 0, 1];
            for (ty, p) in frames {
                v.push(*ty);
                v.u16le(p.len() as u16);
                v.extend_from_slice(p);
            }
            v
        };
        let query = |start: i64, stop: i64, step: u32, names: &[&str]| {
            let mut b = Vec::new();
            proto::query_frame(&mut b, start, stop, step, names);
            b[5..].to_vec()
        };
        let now = sys::now();
        let mut pids = Vec::new();
        proto::procs::request_pids_frame(&mut pids, proto::procs::SortKey::Mem, 3, &[1, 42, 65536]).expect("3 pids");
        let pids = pids[5..].to_vec();
        let mut x = Vec::new();
        proto::str16(&mut x, "fuzz");
        x.extend_from_slice(&[0; 48]);
        let hello = 4u32.to_le_bytes().to_vec();
        vec![
            req(0, &[(b'i', vec![]), (b's', vec![])]),
            req(0, &[(b'c', query(now - 5400, now, 60, &["cpu", "mem.used"])), (b'c', query(now - 600, now, 1, &["c.0", "nope"]))]),
            req(0, &[(b'c', query(now - 86400 * 30, now, 900, &["cpu"])), (b'c', query(i64::MIN, i64::MAX, 1, &["cpu"]))]),
            req(0, &[(b'z', vec![1, 2])]),
            req(1, &[(b'x', x.clone())]),
            req(1, &[(b'i', vec![]), (b'a', hello.clone())]),
            req(1, &[(b'a', hello), (b'x', x)]),
            // subscribe (flags 0), with events, without flags, then payloads it does not take
            req(0, &[(b's', vec![0]), (b'i', vec![]), (b's', vec![1]), (b's', vec![]), (b's', vec![0xfe]), (b's', vec![1, 9])]),
            // processes: plain, by pid, by name, a list cut short
            req(0, &[(b'p', vec![1, 20, 0, 0, 0]), (b'p', pids), (b'p', b"\0\x14\0\0\0Fuzz".to_vec()), (b'p', vec![0, 1, 0, 3, 0, 1, 0])]),
            // storage settings, facts, sensors, reload, the listening sockets
            req(
                0,
                &[
                    (b'u', b"retention.raw=2592000\nbudget.1m=off\nbudget.total=auto\nauto=1m\nauto.retention=raw\n".to_vec()),
                    (b'u', b"budget.raw=-1\n".to_vec()),
                    (b'v', vec![]),
                    (b'n', vec![]),
                    (b'l', vec![]),
                    (b't', vec![0, 0]),
                    (b't', vec![2, 0, 1, 0, b'A', 2, 0, b'=', b'B']),
                ],
            ),
            // changes: the first sync, a cursor of another daemon, one cut short
            req(0, &[(b'y', vec![0; proto::changes::CURSOR_LEN]), (b'y', vec![9; proto::changes::CURSOR_LEN]), (b'y', vec![0; 39])]),
            req(0, &[(b'm', [0i64.to_le_bytes(), (BASE + 1).to_le_bytes()].concat()), (b'm', vec![0; 16]), (b'w', b"new\tkernel".to_vec())]),
        ]
    }

    /// As `daemon_requests` takes them, from the first frame: the hello of
    /// this and other versions, `x`.
    pub fn handshake() -> Vec<Vec<u8>> {
        let req = |frames: &[(u8, Vec<u8>)]| {
            let mut v = vec![1, 100, 64, 0, 1];
            for (ty, p) in frames {
                v.push(*ty);
                v.u16le(p.len() as u16);
                v.extend_from_slice(p);
            }
            v
        };
        let mut x = Vec::new();
        proto::str16(&mut x, "fuzz");
        x.extend_from_slice(&[7; proto::auth::NOISE_MSG1_LEN]);
        let v4 = 4u32.to_le_bytes().to_vec();
        vec![
            req(&[(b'a', v4.clone()), (b'x', x.clone())]),
            // protocol 3 clients: an `a` with caps, one without, a request first
            req(&[(b'a', vec![1]), (b'x', x.clone())]),
            req(&[(b'a', vec![]), (b'i', vec![])]),
            req(&[(b'i', vec![]), (b's', vec![])]),
            // a later protocol, a hello too long
            req(&[(b'a', vec![5, 0, 0, 0])]),
            req(&[(b'a', vec![4, 0, 0, 0, 0])]),
            req(&[(b'x', x.clone()), (b'a', v4.clone())]),
            req(&[(b'a', v4), (b'x', x[..20].to_vec()), (b'i', vec![])]),
        ]
    }

    /// Records (`sealed_stream`): requests sealed, cut, changed, replayed.
    pub fn records() -> Vec<Vec<u8>> {
        let e = |op: u8, ty: u8, p: &[u8]| {
            let mut v = vec![op, ty];
            v.u16le(p.len() as u16);
            v.extend_from_slice(p);
            v
        };
        let mut q = Vec::new();
        proto::query_frame(&mut q, BASE, BASE + 3600, 60, &["cpu", "mem.used"]);
        vec![
            [e(0, b'i', &[]), e(0, b's', &[]), e(0, b'c', &q[5..])].concat(),
            [e(1 | (3 << 3), b'i', &[]), e(0, b'c', &q[5..])].concat(),
            [e(0, b'i', &[]), e(2 | (5 << 3), b'i', &[])].concat(),
            [e(4, b'i', &[]), e(3, b'i', &[])].concat(),
            [e(5, b'i', &[]), e(0, b'I', b"host=nas\nproto=4\n")].concat(),
        ]
    }

    pub fn tokens() -> Vec<Vec<u8>> {
        let s = "5a".repeat(32);
        vec![
            format!("# bedside API tokens: NAME SECRET [added=DATE]. Keep this file mode 0600.\nlaptop {s} added=2026-12-08\nnas {} \n", "0f".repeat(32))
                .into_bytes(),
            format!("laptop {s}\nlaptop {s}\n").into_bytes(),
            format!("# key\nlaptop:{s}\n").into_bytes(),
            format!("\n  phone {s} # comment\n").into_bytes(),
        ]
    }

    /// Raw and rollup chunk files of an hour, without their CRC.
    pub fn chunk() -> Vec<Vec<u8>> {
        let tiers = Tiers::default();
        let slots = tiers.raw.slots() as usize;
        let m = codec::MISSING;
        let series = vec![
            OwnedSeries { name: "cpu".into(), scale: 100, vals: (0..slots as i64).map(|i| 1000 + (i * 37) % 900).collect() },
            OwnedSeries { name: "mem.used".into(), scale: 1, vals: (0..slots as i64).map(|i| if i % 600 < 30 { m } else { 8 << 30 }).collect() },
            OwnedSeries { name: "c.0".into(), scale: 100, vals: (0..slots as i64).map(|i| i * i).collect() },
            OwnedSeries { name: "net.rx".into(), scale: 1, vals: (0..slots as i64).map(|i| if i < 1800 { m } else { i * 1_000_003 - (i & 7) }).collect() },
        ];
        let mut sc = codec::Scratch::new();
        let hour = store::Hour { start: BASE, interval: tiers.raw.interval, series };
        let raw = hour.encode(&mut sc).unwrap();
        let dir = Scratch::new("seed-chunk");
        let rs: Vec<RawSeries> = hour.series.iter().map(|s| RawSeries { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
        let mut out = vec![raw[..raw.len() - 4].to_vec()];
        for t in tiers.rollups() {
            store::rollup_into(&mut sc, &dir.0, &t, BASE, 1, &rs).unwrap();
            let d = store::read_chunk(&store::tier_dir(&dir.0, t.name), t.chunk_start(BASE)).unwrap();
            out.push(d[..d.len() - 4].to_vec());
        }
        // a small raw chunk: one series, ten slots
        let mut w = store::ChunkWriter::new(store::Kind::Raw, BASE, 1, 10);
        w.add_series(&mut sc, "cpu", 100, &[&[1, 2, m, 4, 4, 4, 4, m, m, 10]]).unwrap();
        let small = w.finish();
        out.push(small[..small.len() - 4].to_vec());
        out
    }

    pub fn column() -> Vec<Vec<u8>> {
        let m = codec::MISSING;
        let cols: Vec<Vec<i64>> = vec![
            vec![5; 60],
            (0..60).collect(),
            (0..60).map(|i| i * i).collect(),
            (0..60).map(|i| if i % 3 == 0 { m } else { i * 1000 - 7 }).collect(),
            (0..60).map(|i| if i < 30 { m } else { -i }).collect(),
            vec![m; 60],
            vec![-(1 << 58), 1 << 58, 0, -1],
            vec![42],
        ];
        cols.iter()
            .map(|c| {
                let mut v = (c.len() as u16 - 1).to_le_bytes().to_vec();
                codec::encode_column(&mut codec::Scratch::new(), &mut v, c).unwrap();
                v
            })
            .collect()
    }

    /// WALs a daemon wrote, as records (`u16` length, payload).
    pub fn wal() -> Vec<Vec<u8>> {
        use crate::db::Db;
        use crate::series::Registry;
        let mut out = Vec::new();
        for (hour, samples) in [(BASE, 40i64), (BASE - 3600, 5)] {
            let root = Scratch::new("seed-wal");
            let mut db = Db::new(&root.0, Tiers::default()).unwrap();
            db.quiet = true;
            let mut reg = Registry::new();
            db.recover(&mut reg, hour + 1).unwrap();
            for (n, s) in [("cpu", 100), ("mem.used", 1), ("c.0", 100)] {
                reg.add(n, s);
            }
            for k in 0..samples {
                let vals = [1000 + k * 13, if k % 4 == 0 { codec::MISSING } else { 8 << 30 }, k * k];
                db.append(&mut reg, hour + 2 + k, &vals).unwrap();
            }
            db.sync();
            let w = std::fs::read(root.0.join("wal")).unwrap();
            db.close();
            let mut v = vec![0u8];
            let mut r = Reader::new(&w);
            while let (Ok(len), Ok(_crc)) = (r.u32le(), r.u32le()) {
                let p = r.take(len as usize).unwrap();
                v.u16le(p.len() as u16);
                v.extend_from_slice(p);
            }
            out.push(v);
        }
        out
    }

    pub fn json() -> Vec<Vec<u8>> {
        vec![
            r#"{"a": [1, 2.5, -3e2, true, null], "b": "x\"é\né😀😀", "c": {}}"#.as_bytes().to_vec(),
            br#"[{"id":"1","label":"bedside fuzz","pid":42,"cores":4,"mem":4294967296}]"#.to_vec(),
        ]
    }

    pub fn config() -> Vec<Vec<u8>> {
        vec![
            br#"# bedside config
price_per_kwh = 0.55   # USD
baseline_watts = 25
mouse = true
[retention]
raw = "14d"   # two weeks
1m = 365
15m = 3650
[budget]
total = "50G"
raw = "10G"
[api]
listen = ["100.64.0.1:7777", "127.0.0.1:7778"]
auth = "off"
[hosts]
gpu-box = "100.64.0.1:7777"
lab = { addr = "100.64.0.3:7777", token = "file:/keys/lab" }  # comment, with = inside
"odd" = { token = 'env:BEDSIDE_KEY', addr = "[fd7a::1]:7777", other = "x, y" }
[thresholds]
cpu = 80
'd.*.u' = off
"#
            .to_vec(),
            b"interval = 2\n[retention]\nraw = 30\n".to_vec(),
            b"".to_vec(),
        ]
    }
}

#[cfg(all(test, feature = "storage"))]
mod tests {
    use super::*;

    /// Every target takes its seeds without failing a check.
    #[test]
    fn every_target_takes_its_seeds() {
        let _nf = sys::test_no_flush();
        for (name, f) in TARGETS {
            let s = seeds(name);
            assert!(!s.is_empty(), "{name}: no seeds");
            for (i, x) in s.iter().enumerate() {
                eprintln!("{name} seed {i}");
                f(x);
            }
        }
    }

    /// `cargo test write_fuzz_seeds -- --ignored` writes the seeds to
    /// fuzz/seeds/<target>/ (after a change to a format or the seeds).
    #[test]
    #[ignore]
    fn write_fuzz_seeds() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
        for (name, _) in TARGETS {
            let dir = base.join(name);
            let _ = std::fs::remove_dir_all(&dir);
            sys::mkdirp(&dir).unwrap();
            for (i, s) in seeds(name).iter().enumerate() {
                std::fs::write(dir.join(format!("seed-{i:02}")), s).unwrap();
            }
        }
    }
}
