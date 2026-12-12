//! Entry points of the cargo-fuzz targets in `fuzz/` (docs/FUZZING.md):
//! one function per target, taking the fuzzer's bytes. Each feeds them to
//! code that reads untrusted bytes (frames from the network, files on disk,
//! agent logs) and checks what must hold whatever the input: no panic, an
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
    ("agent_lines", agent_lines),
    ("agents_state", agents_state),
    ("agents_files", agents_files),
    ("opencode", opencode),
    ("json", json_text),
    ("config", config_text),
    ("alerts", alerts),
    ("handshake", handshake),
    ("records", records),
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

/// What a client reads from a daemon: `data` is the byte stream. Its
/// frames go through each decoder, and the stream through bedside-client
/// itself (the first byte: info, a history query, a subscription or the
/// token handshake).
pub fn frames(data: &[u8]) {
    let Some((&mode, stream)) = data.split_first() else { return };
    let mut buf = stream;
    let mut dir: Option<Directory> = None;
    let mut vals = Vec::new();
    let key = bedside_client::auth::Key { name: "fuzz".into(), secret: [0x5a; 32] };
    let mut hs = bedside_client::auth::Handshake::with_key(Some(key.clone()));
    let mut out = Vec::new();
    while let Ok(Some(n)) = frame_size(buf, proto::MAX_FRAME as usize) {
        let (ty, p) = (buf[4], &buf[5..n]);
        match ty {
            resp::DIRECTORY => dir = proto::decode_directory(p).ok(),
            resp::LIVE => {
                let t = proto::decode_live_time(p, &mut vals);
                // the seconds alone read the same where the milliseconds
                // do (decode_live does not look at them)
                let secs = proto::decode_live(p, &mut Vec::new());
                if let Ok(t) = &t {
                    assert_eq!(secs.ok(), Some(t.secs));
                }
                if let Ok(t) = t {
                    assert!(t.millis.is_none_or(|ms| ms < 1000));
                    let _ = (t.unix_ms(), t.system_time());
                }
                if t.is_ok()
                    && let Some(d) = &dir
                {
                    let _ = d.series.iter().zip(&vals).map(|((_, scale), v)| *v as f64 / (*scale).max(1) as f64).sum::<f64>();
                }
            }
            resp::RESULT | resp::COMPACT => {
                if let Ok(f) = proto::decode_any(ty, p) {
                    assert!(f.series.iter().all(|s| s.b.len() == f.nb as usize));
                    for i in 0..f.nb as usize {
                        let at = f.at(i);
                        for s in &f.series {
                            let _ = at(&s.name);
                        }
                    }
                }
            }
            resp::INFO => {
                let i = proto::info::Info::parse(p);
                let _ = (i.host(), i.proto(), i.interval(), i.serves_procs(), i.serves_agents(), i.tracks_jobs(), i.iter().count());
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
    let mut cn = bedside_client::Conn::new(bedside_client::transport::Stream::Local(b));
    let t = Some(std::time::Duration::from_millis(50));
    match mode % 4 {
        0 => {
            let mut c = bedside_client::Client::from_conn(cn);
            c.set_timeout(t);
            let _ = c.info();
        }
        1 => {
            let mut c = bedside_client::Client::from_conn(cn);
            c.set_timeout(t);
            if let Ok(f) = c.history(BASE, BASE + 3600, 60, &["cpu", "mem.used"]) {
                assert!(f.series.iter().all(|s| s.b.len() == f.nb as usize));
            }
        }
        2 => {
            let mut c = bedside_client::Client::from_conn(cn);
            c.set_timeout(t);
            if let Ok(mut s) = c.subscribe() {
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
        _ => {
            let mut hs = bedside_client::auth::Handshake::with_key(Some(key));
            let mut out = Vec::new();
            for _ in 0..8 {
                out.clear();
                match cn.await_any(&[resp::ERR, proto::auth::resp::CHALLENGE, proto::auth::resp::OK], t) {
                    Ok((ty, p)) => match hs.on_frame(ty, &p, &mut out) {
                        Ok(None) => {}
                        _ => break,
                    },
                    Err(_) => break,
                }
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
    proto::encode_result_compact(&mut b, &res, Some(&raw));
    assert!(b.len() - 4 <= proto::MAX_FRAME as usize, "an answer of {} bytes", b.len());
    let utf8 = raw.iter().all(|n| std::str::from_utf8(n).is_ok_and(|s| s.len() <= u16::MAX as usize));
    match proto::decode_any(b[4], &b[5..]) {
        Ok(f) => {
            let want = proto::RFrame::from_result(&res);
            assert_eq!((f.start, f.step, f.nb, f.series.len()), (want.start, want.step, want.nb, want.series.len()));
            for (got, want) in f.series.iter().zip(&want.series) {
                assert_eq!(got.name, want.name);
                for (x, y) in got.b.iter().zip(&want.b) {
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

/// The encrypted handshake (the `encrypt` feature): `data` as a client's
/// frames to a daemon with `[api] encrypt = "on"` (as
/// [`daemon_requests`] takes them), as a daemon's frames to a client that
/// asks for encryption, and whole as each handshake message and decoder
/// takes it. The Noise messages fail (they are not keyed by the token);
/// nothing panics, and nothing is accepted.
#[cfg(feature = "encrypt")]
pub fn handshake(data: &[u8]) {
    use bedside_client::secure::{Initiator, respond};
    use proto::auth;
    crate::daemon::fuzz_handshake(data);
    let _ = (auth::parse_hello(data), auth::parse_challenge_full(data), auth::parse_key_exchange(data), auth::record_size(data));
    let secret = [0x5a; 32];
    let prologue = auth::noise_prologue(1, data.get(..34).unwrap_or(data), "fuzz");
    if let Ok((init, _)) = Initiator::start(&secret, &prologue) {
        assert!(init.finish(data).is_err(), "a daemon's message the fuzzer made up");
    }
    assert!(respond(&secret, &prologue, data).is_err(), "a client's message the fuzzer made up");
    // the client's half, fed the same bytes as a daemon's frames
    let key = bedside_client::auth::Key { name: "fuzz".into(), secret };
    let mut hs = bedside_client::auth::Handshake::with_key(Some(key)).with_encrypt(auth::Encrypt::On);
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

#[cfg(not(feature = "encrypt"))]
pub fn handshake(_: &[u8]) {}

/// The record layer (the `encrypt` feature) after a real handshake: the
/// daemon reading a client's records ([`crate::daemon::fuzz_records`]),
/// and bedside-client reading a daemon's, both from the stream `data`
/// describes ([`sealed_stream`]). Records that verify are opened, any
/// other ends the session; nothing panics.
#[cfg(feature = "encrypt")]
pub fn records(data: &[u8]) {
    use bedside_client::secure::{Initiator, respond};
    crate::daemon::fuzz_records(data);
    let secret = [0x5a; 32];
    let prologue = proto::auth::noise_prologue(1, &[2; 34], "fuzz");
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

#[cfg(not(feature = "encrypt"))]
pub fn records(_: &[u8]) {}

/// The bytes of an encrypted stream, sealed by `ch`, that `data`
/// describes: entries of `u8` op, `u8` frame type (passed through `ty`),
/// `u16` length and payload. Each entry's frame is, by `op & 7`: sealed
/// (0, 6, 7), cut into two records at `op >> 3` (1), sealed with a bit
/// flipped at `op >> 3` (2), sent in the clear (3), sealed and sent
/// twice (4), or sealed and dropped (5).
#[cfg(feature = "encrypt")]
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
    proto::encode_result_compact(&mut b, res, None);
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
    let (mut cols, mut u, mut ns) = (Vec::new(), Vec::new(), 0);
    let _ = crate::status::check_chunk(&d, &mut cols, &mut u, &mut ns);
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
        proto::decode_any(a[4], &a[5..]).expect("the answer decodes");
    }
    // a seal: the hour's raw chunk merged, then rolled up into each tier
    if let Ok(series) = store::decode_raw(&d, start, tiers.raw.interval, tiers.raw.slots()) {
        let raw: Vec<RawSeries> = series.iter().map(|s| RawSeries { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
        let mut sc = codec::Scratch::new();
        for t in tiers.rollups() {
            if store::rollup_into(&mut sc, &root.0, &t, start, tiers.raw.interval, &raw).is_ok() {
                let back = store::read_chunk(&store::tier_dir(&root.0, t.name), t.chunk_start(start)).expect("the rollup was written");
                let checked = crate::status::check_chunk(&back, &mut cols, &mut u, &mut ns);
                assert!(checked.is_some_and(|(_, ok)| ok), "{} tier: a rollup written does not read back", t.name);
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
        proto::decode_any(b[4], &b[5..]).expect("the answer decodes");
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
        proto::decode_any(b[4], &b[5..]).expect("the answer decodes");
    }
    db.close();
}

#[cfg(not(feature = "storage"))]
pub fn chunk(_: &[u8]) {}

#[cfg(not(feature = "storage"))]
pub fn wal(_: &[u8]) {}

// ---------------------------------------------------------------- agents and text

/// Agent log lines ([`crate::agents::parse::fuzz_tests::fuzz_lines`]).
#[cfg(feature = "agents")]
pub fn agent_lines(data: &[u8]) {
    crate::agents::parse::fuzz_tests::fuzz_lines(data);
}

/// The agents state file and journal
/// ([`crate::agents::parse::fuzz_tests::fuzz_state`]).
#[cfg(feature = "agents")]
pub fn agents_state(data: &[u8]) {
    crate::agents::parse::fuzz_tests::fuzz_state(data);
}

/// A tracker's files and a log on disk
/// ([`crate::agents::parse::fuzz_tests::fuzz_files`]).
#[cfg(feature = "agents")]
pub fn agents_files(data: &[u8]) {
    crate::agents::parse::fuzz_tests::fuzz_files(data);
}

/// OpenCode's database as `sqlite3` prints it
/// ([`crate::agents::opencode::fuzz_output`]).
#[cfg(feature = "agents")]
pub fn opencode(data: &[u8]) {
    crate::agents::opencode::fuzz_output(data);
}

#[cfg(not(feature = "agents"))]
pub fn agent_lines(_: &[u8]) {}
#[cfg(not(feature = "agents"))]
pub fn agents_state(_: &[u8]) {}
#[cfg(not(feature = "agents"))]
pub fn agents_files(_: &[u8]) {}
#[cfg(not(feature = "agents"))]
pub fn opencode(_: &[u8]) {}

/// The JSON parser (agent logs, agent-coord's state, plugs): every string
/// of a parsed value quotes back to itself, and an error is within the text.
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
/// page writes its `[retention]` and `[budget]` keys into it, with them.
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
}

/// Alert rules and the alerts history file
/// ([`crate::alerts::fuzz_input`]): rule lines, a NUL, the file.
#[cfg(feature = "alerts")]
pub fn alerts(data: &[u8]) {
    let dir = Scratch::new("alerts");
    crate::alerts::fuzz_input(data, &dir.0);
}

#[cfg(not(feature = "alerts"))]
pub fn alerts(_: &[u8]) {}

// ---------------------------------------------------------------- seeds

// (the seeds, and the tests over them, use every part: the default build)

/// The seed inputs of each target, from the shapes the tests use.
#[cfg(all(test, feature = "agents", feature = "storage"))]
pub fn seeds(target: &str) -> Vec<Vec<u8>> {
    match target {
        "frames" => seeds::frames(),
        "query" => seeds::query(),
        "daemon_requests" => seeds::daemon_requests(),
        "tokens" => seeds::tokens(),
        "chunk" => seeds::chunk(),
        "column" => seeds::column(),
        "wal" => seeds::wal(),
        "agent_lines" => seeds::agent_lines(),
        "agents_state" => seeds::agents_state(),
        "agents_files" => seeds::agents_files(),
        "opencode" => seeds::opencode(),
        "json" => seeds::json(),
        "config" => seeds::config(),
        "alerts" => seeds::alerts(),
        "handshake" => seeds::handshake(),
        "records" => seeds::records(),
        t => panic!("no target {t}"),
    }
}

#[cfg(all(test, feature = "agents", feature = "storage"))]
mod seeds {
    use super::*;
    use crate::agents::parse::fuzz_tests as af;
    use crate::agents::parse::{KINDS, Kind};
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
        let info =
            frame(resp::INFO, b"host=nas\nversion=0.3.0\nproto=3\ninterval=1\nprocs=cpu,mem\nsensors=1\nagents=claude\njobs=1\njob_groups=1\nauth=required\n");
        let mut dir = Vec::new();
        dir.u32le(7);
        dir.u16le(3);
        for (n, s) in [("cpu", 100u32), ("mem.used", 1), ("c.0", 100)] {
            proto::str16(&mut dir, n);
            dir.u32le(s);
        }
        let dir = frame(resp::DIRECTORY, &dir);
        let live = |t: i64, v: &[i32]| {
            let mut p = Vec::new();
            p.i64le(t);
            p.u16le(v.len() as u16);
            for &x in v {
                p.i32le(x);
            }
            frame(resp::LIVE, &p)
        };
        let live_ms = |t: i64, ms: u16, v: &[i32]| {
            let mut b = Vec::new();
            proto::encode_live(&mut b, t, Some(ms), v.iter().copied());
            b
        };
        let (mut r, mut c) = (Vec::new(), Vec::new());
        proto::encode_result(&mut r, &result(60));
        proto::encode_result_compact(&mut c, &result(60), None);
        let mut challenge = Vec::new();
        proto::auth::encode_challenge(&mut challenge, proto::auth::Mode::Required, Some(&[7; proto::auth::NONCE_LEN]));
        let ok = frame(proto::auth::resp::OK, b"fuzz");
        let err = frame(resp::ERR, b"BadRange");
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
            cat(1, &[&r]),
            cat(1, &[&err]),
            cat(2, &[&dir, &live(BASE, &[1500, 42, proto::NONE]), &live(BASE + 1, &[1600, 43]), &dir, &live(BASE + 2, &[1, 2, 3])]),
            cat(3, &[&challenge, &ok]),
            cat(3, &[&frame(proto::auth::resp::CHALLENGE, &[0])]),
            cat(3, &[&challenge, &frame(resp::ERR, b"AuthFailed")]),
            // a daemon that samples every 250 ms, to a client that asked
            // for milliseconds (SUBSCRIBE_MS)
            cat(2, &[&dir, &live_ms(BASE, 0, &[1500, 42, 7]), &live_ms(BASE, 250, &[1600, 43]), &live_ms(BASE, 999, &[1, 2, 3]), &live(BASE + 1, &[1])]),
        ]
    }

    pub fn query() -> Vec<Vec<u8>> {
        let q = |start: i64, stop: i64, step: u32, names: &[&str], vals: &[(u8, u32, i32)]| {
            let mut b = Vec::new();
            proto::encode_query(&mut b, start, stop, step, names);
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
            proto::encode_query(&mut b, start, stop, step, names);
            b[5..].to_vec()
        };
        let now = sys::now();
        let mut agents = Vec::new();
        agents.i64le(now - 86400);
        agents.push(proto::AGENTS_PERIODS);
        agents.u16le(7);
        let mut jobs = Vec::new();
        jobs.i64le(now - 86400);
        jobs.push(proto::JOBS_GROUPS);
        let mut key = Vec::new();
        proto::str16(&mut key, "lease-1");
        let mut resp = Vec::new();
        proto::str16(&mut resp, "fuzz");
        resp.extend_from_slice(&[0; 32]);
        vec![
            req(0, &[(b'i', vec![]), (b's', vec![])]),
            req(0, &[(b'c', query(now - 5400, now, 60, &["cpu", "mem.used"])), (b'c', query(now - 600, now, 1, &["c.0", "nope"]))]),
            req(0, &[(b'c', query(now - 86400 * 30, now, 900, &["cpu"])), (b'c', query(i64::MIN, i64::MAX, 1, &["cpu"]))]),
            req(0, &[(b'g', agents), (b'j', jobs), (b'k', key), (b'z', vec![1, 2])]),
            req(1, &[(b'a', vec![]), (b'h', resp.clone())]),
            req(1, &[(b'i', vec![]), (b'a', vec![])]),
            req(1, &[(b'a', vec![]), (b'a', vec![]), (b'h', resp)]),
            // subscribe with milliseconds (SUBSCRIBE_MS), then other flags
            req(0, &[(b's', vec![proto::SUBSCRIBE_MS]), (b'i', vec![]), (b's', vec![0xfe, 9])]),
        ]
    }

    /// As `daemon_requests` takes them: `a` with caps, then `x`, `h`.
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
        let mut h = Vec::new();
        proto::str16(&mut h, "fuzz");
        h.extend_from_slice(&[0; 32]);
        vec![
            req(&[(b'a', vec![1]), (b'x', x.clone())]),
            req(&[(b'a', vec![3, 9]), (b'h', h)]),
            req(&[(b'x', x.clone()), (b'a', vec![])]),
            req(&[(b'a', vec![1]), (b'x', x[..20].to_vec()), (b'i', vec![])]),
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
        proto::encode_query(&mut q, BASE, BASE + 3600, 60, &["cpu", "mem.used"]);
        vec![
            [e(0, b'i', &[]), e(0, b's', &[]), e(0, b'c', &q[5..])].concat(),
            [e(1 | (3 << 3), b'i', &[]), e(0, b'c', &q[5..])].concat(),
            [e(0, b'i', &[]), e(2 | (5 << 3), b'i', &[])].concat(),
            [e(4, b'i', &[]), e(3, b'i', &[])].concat(),
            [e(5, b'i', &[]), e(0, b'I', b"host=nas\nproto=3\n")].concat(),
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
        let raw = store::encode_raw(&mut sc, BASE, 1, slots as u32, &series).unwrap();
        let dir = Scratch::new("seed-chunk");
        let rs: Vec<RawSeries> = series.iter().map(|s| RawSeries { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
        let mut out = vec![raw[..raw.len() - 4].to_vec()];
        for t in tiers.rollups() {
            store::rollup_into(&mut sc, &dir.0, &t, BASE, 1, &rs).unwrap();
            let d = store::read_chunk(&store::tier_dir(&dir.0, t.name), t.chunk_start(BASE)).unwrap();
            out.push(d[..d.len() - 4].to_vec());
        }
        // a small raw chunk: one series, ten slots
        let small =
            store::encode_raw(&mut sc, BASE, 1, 10, &[OwnedSeries { name: "cpu".into(), scale: 100, vals: vec![1, 2, m, 4, 4, 4, 4, m, m, 10] }]).unwrap();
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

    pub fn agent_lines() -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (b, k) in af::LINE_KINDS.iter().enumerate() {
            let b = b as u8;
            let lines = af::seeds(*k).join("\n");
            out.push([&[b][..], lines.as_bytes()].concat());
            let ctx = crate::agents::parse::ctx_json(&af::full_ctx());
            out.push([&[b | 0x80][..], ctx.as_bytes(), b"\n", lines.as_bytes()].concat());
        }
        out
    }

    fn journal() -> String {
        let mut j = format!("{}G\t0\n", crate::agents::header());
        let batch = "D\t2026-12-08\tclaude\t\"claude-opus-5-5\"\t\"/home/u/proj\"\t1\t2\t3\t4\t5\t0.25\t1\t1\t2\nK\t1796688000\tabc\n";
        j.push_str(batch);
        j.push_str(&format!("E\t2\t{:x}\n", crate::agents::parse::Seen::hash(batch)));
        j
    }

    pub fn agents_state() -> Vec<Vec<u8>> {
        let st = af::state_seed();
        vec![[&[0u8][..], st.as_bytes()].concat(), [&[1u8][..], st.as_bytes(), b"\0", journal().as_bytes()].concat()]
    }

    pub fn agents_files() -> Vec<Vec<u8>> {
        let st = af::state_seed();
        let mut out = Vec::new();
        for (b, k) in af::LINE_KINDS.iter().enumerate() {
            let lines = af::seeds(*k).join("\n") + "\n";
            let mut v = vec![b as u8];
            for part in [st.as_str(), &journal(), "", "", "", &lines] {
                v.extend_from_slice(part.as_bytes());
                v.push(0);
            }
            if *k == Kind::Grok {
                v.extend_from_slice(br#"{"sessionId":"01-sess","session":{},"turns":[{"turnNumber":1,"endedAt":"2026-12-08T10:00:00.000Z","inputTokens":1000,"outputTokens":50,"cachedReadTokens":800,"cacheCreationTokens":3,"reasoningTokens":20,"costUsdTicks":20000000000,"primaryModelId":"grok-4.7-build"}]}"#);
            } else {
                v.pop();
            }
            out.push(v);
        }
        out
    }

    pub fn opencode() -> Vec<Vec<u8>> {
        let (us, rs) = ("\x1f", "\x1e");
        let probe: Vec<String> = [
            ("session_message", "id"),
            ("session_message", "session_id"),
            ("session_message", "time_created"),
            ("session_message", "data"),
            ("session_message", "type"),
            ("session_v2", "id"),
            ("session_v2", "directory"),
            ("session_v2", "parent_id"),
            ("session_v2", "title"),
        ]
        .iter()
        .map(|(t, c)| format!("{t}{us}{c}{rs}"))
        .collect();
        let m = |id: &str, t: i64, cost: &str| {
            format!("M{us}{id}{us}s1{us}{us}/home/u/p{us}Fix it{us}{t}{us}claude-haiku-5-5{us}10{us}20{us}5{us}100{us}0{us}{cost}{rs}")
        };
        let a = format!("A{us}s1{us}{us}/home/u/p{us}Fix it{us}{}{us}1{rs}", BASE * 1000);
        vec![
            probe.concat().into_bytes(),
            format!("{}{}{}\n", m("m1", BASE * 1000, ""), m("m2", BASE * 1000 + 5, "0.25"), a).into_bytes(),
            format!("{}{}", m("m'3", BASE * 1000, "1e400"), m("m4", -1, "-1")).into_bytes(),
        ]
    }

    pub fn json() -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = KINDS.iter().flat_map(|&k| af::seeds(k)).map(String::into_bytes).collect();
        v.push(crate::agents::parse::ctx_json(&af::full_ctx()).into_bytes());
        v.push(r#"{"a": [1, 2.5, -3e2, true, null], "b": "x\"é\né😀😀", "c": {}}"#.as_bytes().to_vec());
        v.push(br#"[{"id":"l1","agent":"a","label":"bedside fuzz","pid":42,"cores":4,"mem":4294967296,"granted":1796724000.5}]"#.to_vec());
        v
    }

    /// The rules of the alert tests and the README, and history files
    /// as the daemon writes them.
    pub fn alerts() -> Vec<Vec<u8>> {
        let rules = "cpu > 90 for 5m clear 80\nfs.*.free%<10% clear 15 for 1m\nhost.*.up < 1 for 2m\nagents.cost.today >= $20\n\
                     agents.claude.cost.today > 5\ng0.mem% >= 95\nbatt <= 10\ncpu >= 90 clear 90\nmem.avail% < 10 for 2m clear 15\n\
                     t.* >= 80\nagents.waiting for 2m\nagents.codex.waiting\njobs.done\njobs.gpu.done\ncpu >> 90\ncpu > 90 clear 95\n";
        let history = "# bedside alerts: active, then cleared (newest first)\n\
                       state=active\trule=r0\tsubject=cpu\tsince=1796724000\tvalue=95\tpeak=99\tlimit=90\top=>\tnotified=1\tmsg=cpu 95 > 90 for 5m\n\
                       state=active\trule=gone\tsubject=load1\tsince=1796724010\tvalue=3\tlimit=1\top=>\tmsg=load1 3 > 1\n\
                       state=cleared\trule=r0\tsubject=cpu\tsince=1796720000\tuntil=1796720900\tvalue=93.5\tpeak=99\tlimit=90\top=>\tmsg=cpu 93.5 > 90; cpu back to 71 after 15m (worst 99)\n\
                       state=cleared\trule=r12\tsubject=jobs.L7\tsince=1796710000\tuntil=1796713600\tvalue=3600\tnotified=1\tmsg=job train finished after 1h (L7, a1)\n";
        vec![format!("{rules}\0{history}").into_bytes(), format!("{rules}\0").into_bytes(), format!("busy = cpu\0{history}").into_bytes(), b"cpu > 90".to_vec()]
    }

    pub fn config() -> Vec<Vec<u8>> {
        vec![
            br#"# bedside config
price_per_kwh = 0.55   # USD
baseline_watts = 25
style = "btop"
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
[agent_prices]
"gpt-x" = "1, 8, 0.1"
"#
            .to_vec(),
            b"interval = 2\n[retention]\nraw = 30\n".to_vec(),
            b"".to_vec(),
        ]
    }
}

#[cfg(all(test, feature = "agents", feature = "storage"))]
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
