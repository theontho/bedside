use super::*;

// ---------------------------------------------------------------- fuzzing

/// Fuzzing (`fuzz/fuzz_targets/daemon_requests.rs`): answer `data` as the
/// requests of one client of a daemon kept for the whole run (auth =
/// required, an hour and a half of history). `data` is a flags byte (bit
/// 0: the client came in over TCP, so the handshake gate is in front),
/// the client's IPv4 address, then frames as `u8` type, `u16` length and
/// payload, sent with the protocol's `u32` length. Requests that read the
/// machine rather than bytes (`p`, `n`, `t`, `v`), `l` and `u` are sent as
/// `i`.
#[cfg(any(test, fuzzing))]
pub fn fuzz_requests(data: &[u8]) {
    use std::cell::RefCell;
    thread_local! {
        static D: RefCell<Option<Daemon<'static>>> = const { RefCell::new(None) };
    }
    let Some((&flags, rest)) = data.split_first() else { return };
    let Some((ip, inbuf)) = fuzz_frames(rest) else { return };
    D.with(|cell| {
        let mut slot = cell.borrow_mut();
        let d = slot.get_or_insert_with(fuzz_daemon);
        // after the hello, which this target does not fuzz (handshake does)
        let mut b = Vec::with_capacity(9 + inbuf.len());
        auth::hello_frame(&mut b);
        b.extend_from_slice(&inbuf);
        fuzz_answer(d, flags & 1 != 0, ip, b);
    });
}

/// Fuzzing (`fuzz/fuzz_targets/handshake.rs`): [`fuzz_requests`] for a
/// TCP client, from its first frame: the hello `a` (of any version), `x`
/// and its Noise message, requests before or between them. `data` is as
/// there (the flags byte is not read).
#[cfg(all(any(test, fuzzing), feature = "net"))]
pub fn fuzz_handshake(data: &[u8]) {
    use std::cell::RefCell;
    thread_local! {
        static D: RefCell<Option<Daemon<'static>>> = const { RefCell::new(None) };
    }
    let Some((_, rest)) = data.split_first() else { return };
    let Some((ip, inbuf)) = fuzz_frames(rest) else { return };
    D.with(|cell| {
        let mut slot = cell.borrow_mut();
        let d = slot.get_or_insert_with(fuzz_daemon);
        fuzz_answer(d, true, ip, inbuf);
    });
}

/// Fuzzing (`fuzz/fuzz_targets/records.rs`, the daemon's half): a TCP
/// client that completed the encrypted handshake, then sends the records
/// `data` describes ([`crate::fuzzing::sealed_stream`]): requests sealed
/// whole or cut anywhere, changed, replayed or sent in the clear. A
/// record that does not verify drops the client; nothing panics.
#[cfg(all(any(test, fuzzing), feature = "net"))]
pub fn fuzz_records(data: &[u8]) {
    use std::cell::RefCell;
    use std::io::Read;
    thread_local! {
        static D: RefCell<Option<Daemon<'static>>> = const { RefCell::new(None) };
    }
    D.with(|cell| {
        let mut slot = cell.borrow_mut();
        let d = slot.get_or_insert_with(fuzz_daemon);
        d.limiter = auth::Limiter::default();
        let Ok((mut peer, stream)) = sys::LocalStream::pair() else { return };
        let _ = stream.set_nonblocking(true);
        let _ = peer.set_nonblocking(true);
        let mut c = Client::new(proto::Stream::Local(stream), true, sys::mono_ns());
        c.peer = Some(std::net::Ipv4Addr::new(100, 64, 0, 1).into());
        d.clients.push(c);
        let i = d.clients.len() - 1;
        // the handshake, as bedside-client makes it
        let mut a = Vec::new();
        auth::hello_frame(&mut a);
        let mut got = Vec::new();
        let mut take = |d: &mut Daemon, input: Vec<u8>, got: &mut Vec<u8>| -> Option<(u8, Vec<u8>)> {
            d.clients[i].inbuf = input;
            d.clients[i].in_pos = 0;
            d.answer(i);
            let mut buf = [0u8; 4096];
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            let n = proto::frame_size(got, proto::MAX_FRAME as usize).ok()??;
            let f = (got[4], got[5..n].to_vec());
            got.drain(..n);
            Some(f)
        };
        let Some((auth::resp::CHALLENGE, ch)) = take(d, a.clone(), &mut got) else { panic!("no challenge") };
        let prologue = auth::noise_prologue(&a[5..], &ch, "fuzz");
        let Ok((init, m1)) = bedside_client::secure::Initiator::start(&[0x5a; 32], &prologue) else { panic!("initiator") };
        let mut x = Vec::new();
        auth::key_exchange_frame(&mut x, "fuzz", &m1);
        let Some((auth::resp::KEY_EXCHANGE, m2)) = take(d, x, &mut got) else { panic!("no key exchange") };
        let Ok(mut ch) = init.finish(&m2) else { panic!("daemon's proof") };
        assert!(d.clients[i].sec.is_some());
        let wire = crate::fuzzing::sealed_stream(&mut ch, data, |ty| match ty {
            proto::req::PROCS
            | proto::req::SENSORS
            | proto::req::RELOAD
            | proto::req::LISTENING
            | proto::req::SET_STORAGE
            | proto::req::STORAGE
            | proto::req::ADD_MARK => proto::req::INFO,
            t => t,
        });
        d.clients[i].feed_sealed(&wire);
        d.clients[i].eof = true;
        d.answer(i);
        // what it answered opens with the client's half of the session
        let mut buf = [0u8; 4096];
        let mut answers = Vec::new();
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            ch.push(&buf[..n]);
            if ch.open(&mut answers, usize::MAX).is_err() {
                panic!("the daemon sent a record that does not open");
            }
        }
        d.clients.pop();
        drop(peer);
    });
}

/// The client's address and the request frames of a [`fuzz_requests`] input
/// (after its flags byte).
#[cfg(any(test, fuzzing))]
pub(super) fn fuzz_frames(rest: &[u8]) -> Option<(std::net::Ipv4Addr, Vec<u8>)> {
    use crate::codec::{Put, Reader};
    let mut r = Reader::new(rest);
    let ip = r.take(4).ok()?;
    let ip = std::net::Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3]);
    let mut inbuf = Vec::new();
    while let (Ok(ty), Ok(len)) = (r.byte(), r.u16le()) {
        let payload = r.take((len as usize).min(r.rest())).unwrap_or(&[]);
        // some requests are not answered (reading the machine for every
        // input is too slow), but their payloads are decoded as the
        // daemon decodes them
        crate::fuzzing::request_payload(ty, payload);
        let ty = match ty {
            proto::req::PROCS
            | proto::req::SENSORS
            | proto::req::RELOAD
            | proto::req::LISTENING
            | proto::req::SET_STORAGE
            | proto::req::STORAGE
            | proto::req::ADD_MARK => proto::req::INFO,
            t => t,
        };
        inbuf.u32le(1 + payload.len() as u32);
        inbuf.push(ty);
        inbuf.extend_from_slice(payload);
    }
    Some((ip, inbuf))
}

/// The daemon a fuzz target keeps for its whole run: auth = required with
/// one token ("fuzz", 0x5a × 32), an hour and a half of history.
#[cfg(any(test, fuzzing))]
pub(super) fn fuzz_daemon() -> Daemon<'static> {
    use std::sync::atomic::AtomicU32;
    static N: AtomicU32 = AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!("bedside-fuzz-daemon-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&root);
    let cfg = Config { data_dir: root.clone(), interval: 1, tokens: root.join("tokens"), auth: "required".into(), ..Config::default() };
    auth::write_tokens(&cfg.tokens, &[auth::Token { name: "fuzz".into(), secret: [0x5a; 32], extra: String::new() }]).expect("tokens file");
    let cfg: &'static Config = Box::leak(Box::new(cfg));
    let mut d = Daemon::new(cfg).expect("daemon");
    for (name, scale) in [("cpu", 100), ("mem.used", 1), ("c.0", 100), ("p.sys", 1000)] {
        d.reg.add(name, scale);
    }
    // sealed chunks, rollups and the open hour for queries to read
    let now = sys::now();
    for k in 0..90i64 {
        let vals: Vec<i64> = (0..d.reg.count() as i64).map(|i| if (i + k) % 7 == 0 { MISSING } else { i * 1000 + k * k }).collect();
        let _ = d.db.append(&mut d.reg, now - 5400 + k * 60, &vals);
    }
    d.build_info();
    d
}

/// Answer `inbuf` as the whole input of one client of `d`.
#[cfg(any(test, fuzzing))]
pub(super) fn fuzz_answer(d: &mut Daemon, tcp: bool, ip: std::net::Ipv4Addr, inbuf: Vec<u8>) {
    // each input on its own: no failed attempts from earlier ones
    d.limiter = auth::Limiter::default();
    let Ok((peer, stream)) = sys::LocalStream::pair() else { return };
    let _ = stream.set_nonblocking(true);
    let mut c = Client::new(proto::Stream::Local(stream), tcp, sys::mono_ns());
    if tcp {
        c.peer = Some(ip.into());
    }
    c.inbuf = inbuf;
    c.eof = true;
    d.clients.push(c);
    let i = d.clients.len() - 1;
    d.answer(i);
    d.clients.pop();
    // the peer goes last: writing to a closed socket raises SIGPIPE,
    // which a fuzz target does not ignore
    drop(peer);
}
