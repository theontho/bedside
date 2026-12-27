use super::*;

#[test]
#[cfg(unix)]
fn after_a_reconnect_the_status_says_so_until_data_arrives() {
    // regression: the status line was cleared on reconnect, so a stalled
    // daemon showed a plain "loading…"
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    // a daemon that answers the local opening probe and then nothing
    let dir = crate::store::TmpDir::new("stall");
    let path = dir.0.join("s.sock");
    let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let _t = std::thread::spawn(move || {
        let mut held = Vec::new();
        for _ in 0..2 {
            let Ok((mut s, _)) = l.accept() else { return };
            let mut hello = [0u8; 9];
            if std::io::Read::read_exact(&mut s, &mut hello).is_err() {
                return;
            }
            let mut ch = Vec::new();
            crate::proto::auth::challenge_frame(&mut ch, crate::proto::auth::Mode::Off, None);
            let _ = std::io::Write::write_all(&mut s, &ch);
            let mut probe = [0; 5];
            std::io::Read::read_exact(&mut s, &mut probe).unwrap();
            assert_eq!(probe[4], proto::req::INFO);
            let mut answer = Vec::new();
            proto::empty_frame(&mut answer, proto::resp::INFO);
            std::io::Write::write_all(&mut s, &answer).unwrap();
            held.push(s);
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    });
    st.hosts[0].addr = path.to_string_lossy().into_owned();
    st.loaded = Some(0);
    st.have_data = true;
    st.conn_lost("went silent");
    st.connect_host();
    assert!(st.conn.is_some());
    assert!(st.status.contains("waiting for data"), "{}", st.status);
    // the first live frame clears it
    let mut lb = [0u8; 10];
    lb[..8].copy_from_slice(&1_800_000_000_000i64.to_le_bytes());
    st.on_live(&lb);
    assert!(st.status.is_empty());
    // a host switch (not a retry) starts with an empty status line
    st.set_status(format_args!("x"));
    st.loaded = Some(1);
    st.connect_host();
    assert!(st.status.is_empty(), "{}", st.status);
    st.conn = None;
}

/// SEC-3: the daemon's rate limit passes, so the host view tries again by
/// itself after a long wait; a rejected token waits for `r`.
#[test]
fn a_rate_limited_host_is_retried_after_a_long_wait() {
    use bedside_client::AuthError;
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    for want_s in [60, 120, 240, 300, 300] {
        let t0 = sys::mono_ns();
        st.auth_failed(&AuthError::RateLimited);
        assert_eq!((st.reconnect_at_ns - t0) / 1_000_000_000, want_s);
        assert!(st.status.contains(&format!("retrying in {want_s}s")), "{}", st.status);
    }
    // a lost connection after that: the usual short wait
    st.conn_lost("closed");
    assert!(st.backoff_ms <= 10_000);
    st.auth_failed(&AuthError::Rejected);
    assert_eq!(st.reconnect_at_ns, 0);
    assert!(st.status.contains("r retries"), "{}", st.status);
    st.auth_failed(&AuthError::Other("Busy".into()));
    assert_eq!(st.backoff_ms, 10_000);
}

/// TUI-8: a connection that is never opened (a resolver that hangs) is
/// given up and retried.
#[test]
fn opening_a_connection_has_a_deadline() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "far".into(), addr: "far:1".into(), ..Default::default() });
    st.host_i = 1;
    let (tx, rx) = std::sync::mpsc::channel();
    (st.opener, st.connecting) = (Opener::fake(rx), true);
    assert!(!st.finish_connect() && st.connecting);
    st.opener.expire();
    assert!(st.finish_connect());
    assert!(!st.connecting && st.reconnect_at_ns != 0);
    assert!(st.status.contains("cannot connect to far"), "{}", st.status);
    // its late answer is taken in place of the retry
    let (a, _b) = LocalStream::pair().unwrap();
    tx.send(Ok(Conn::new(proto::Stream::Local(a)))).unwrap();
    assert!(st.finish_connect());
    assert!(st.conn.is_some() && st.reconnect_at_ns == 0 && st.prefill.is_some());
}

#[test]
fn finish_connect_on_full_keeps_local_sampling_and_backoff() {
    use std::io::{Read, Write};
    let root = crate::store::TmpDir::new("tfull");
    std::fs::create_dir_all(&root.0).unwrap();
    let socket = root.0.join("s");
    let l = crate::sys::LocalListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        for i in 0..6 {
            let (mut s, _) = l.accept().unwrap();
            s.set_read_timeout(proto::ms(3000)).unwrap();
            s.read_exact(&mut [0; 9]).unwrap();
            let mut b = Vec::new();
            if i % 2 == 0 {
                proto::frame(&mut b, proto::resp::ERR, b"Full");
            } else {
                proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None);
                s.write_all(&b).unwrap();
                b.clear();
                s.read_exact(&mut [0; 5]).unwrap();
                proto::frame(&mut b, proto::resp::INFO, b"clients.full=1\n");
            }
            s.write_all(&b).unwrap();
        }
    });
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host::new("local", &socket.to_string_lossy()));
    st.connect_host();
    assert!(st.status.contains("daemon is full") && st.local.is_some());
    let local = std::ptr::from_ref(st.local.as_deref().unwrap());
    st.h_cpu.push(Some(42.0));
    for wait in [2000, 4000, 8000, 10000, 10000] {
        st.connect_host();
        assert_eq!(st.backoff_ms, wait);
        assert!(st.conn.is_none() && st.status.contains("sampling locally"));
        assert_eq!(std::ptr::from_ref(st.local.as_deref().unwrap()), local);
        assert_eq!(st.h_cpu.at(1, 0), Some(42.0));
    }
    server.join().unwrap();
}

/// The host view opens its connection beside the loop: switching away from
/// a host that does not answer drops that attempt, and a lost connection is
/// made again, saying so until data comes.
#[test]
#[cfg(feature = "net")]
fn the_host_view_connects_beside_the_loop() {
    use std::io::{Read, Write};
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.tty = true;
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    st.hosts = [&silent, &l]
        .iter()
        .enumerate()
        .map(|(i, l)| Host { name: format!("h{i}"), addr: l.local_addr().unwrap().to_string(), ..Default::default() })
        .collect();
    let daemon = std::thread::spawn(move || {
        (0..2)
            .map(|_| {
                let (mut s, _) = l.accept().unwrap();
                s.read_exact(&mut [0u8; 9]).unwrap();
                let mut ch = Vec::new();
                proto::auth::challenge_frame(&mut ch, proto::auth::Mode::Off, None);
                s.write_all(&ch).unwrap();
                let mut asked = [0u8; 10];
                s.read_exact(&mut asked).unwrap();
                (asked[4], asked[9], s)
            })
            .collect::<Vec<_>>()
    });
    let finish = |st: &mut State| {
        let until = sys::mono_ns() + 5_000_000_000;
        while !st.finish_connect() && sys::mono_ns() < until {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    st.host_i = 0;
    st.loaded = None;
    st.connect_host();
    assert!(st.connecting && !st.finish_connect());
    st.host_i = 1;
    st.connect_host();
    finish(&mut st);
    assert!(st.conn.is_some() && !st.connecting && st.prefill.is_some() && st.status.is_empty(), "{}", st.status);
    st.conn_lost("closed");
    assert!(st.conn.is_none() && st.reconnect_at_ns != 0);
    st.connect_host();
    finish(&mut st);
    assert!(st.conn.is_some() && st.reconnect_at_ns == 0 && st.status.contains("reconnected; waiting for data from"), "{}", st.status);
    for (a, b, _s) in daemon.join().unwrap() {
        assert_eq!((a, b), (proto::req::INFO, proto::req::SUBSCRIBE));
    }
}

/// Right after connecting, the history fill-in's query is out and live
/// samples arrive: their numbers show at once (the first frame never waits
/// for the history, which a busy daemon can be slow to answer), and their
/// graph points follow the history when it is in.
#[test]
fn live_numbers_show_before_the_history_fill_in_answers() {
    use crate::proto::{Conn, Stream};
    use std::io::Write as _;
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
    let (a, mut b) = LocalStream::pair().unwrap();
    st.conn = Some(Conn::new(Stream::Local(a)));
    st.start_prefill(None);
    let mut w = Vec::new();
    let at = proto::begin(&mut w, resp::INFO);
    w.extend_from_slice(b"host=box\ninterval=1\n");
    proto::end(&mut w, at);
    let at = proto::begin(&mut w, resp::DIRECTORY);
    w.extend_from_slice(&1u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    proto::str16(&mut w, "cpu.busy");
    w.extend_from_slice(&10u32.to_le_bytes());
    proto::end(&mut w, at);
    let t = sys::now();
    proto::live_frame(&mut w, t * 1000, [425i32].into_iter());
    b.write_all(&w).unwrap();
    let cn = st.conn.as_mut().unwrap();
    assert!(matches!(cn.fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    // the history query is out, unanswered: the numbers show regardless
    assert!(st.prefill.is_some());
    assert!(st.have_data);
    assert_eq!(st.dir.get("cpu.busy"), Some(42.5));
    assert_eq!(st.last_t, t, "the clock goes with the numbers");
    assert_eq!(st.live_n, 0, "no graph point before the history");
    // the history query fails: the held sample's graph point follows
    let mut w = Vec::new();
    let at = proto::begin(&mut w, resp::ERR);
    w.extend_from_slice(b"Busy");
    proto::end(&mut w, at);
    b.write_all(&w).unwrap();
    let cn = st.conn.as_mut().unwrap();
    assert!(matches!(cn.fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert!(st.prefill.is_none());
    assert_eq!(st.live_n, 1);
    assert_eq!((st.last_t, st.dir.get("cpu.busy")), (t, Some(42.5)));
}

/// A daemon of protocol 3 (its `A` starts with the mode byte): the host
/// says which side to upgrade, is not retried on its own, and the local
/// host does not fall back to sampling here.
#[test]
#[cfg(unix)]
fn a_daemon_of_another_protocol_says_to_upgrade_it() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let dir = crate::store::TmpDir::new("v3");
    let path = dir.0.join("s.sock");
    let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut hello = [0u8; 9];
        std::io::Read::read_exact(&mut s, &mut hello).unwrap();
        // protocol 3's answer on the local socket: mode 0, nothing more
        std::io::Write::write_all(&mut s, &[2, 0, 0, 0, b'A', 0]).unwrap();
    });
    st.hosts[0].addr = path.to_string_lossy().into_owned();
    // sampling here as before, while no daemon answered
    st.start_local();
    st.local_sample(false);
    assert!(st.have_data);
    st.connect_host();
    t.join().unwrap();
    assert!(st.conn.is_none() && st.local.is_none() && !st.have_data);
    assert_eq!(st.version_err, Some(3));
    assert!(st.status.contains("protocol 3") && st.status.contains("upgrade bedside on the daemon's host"), "{}", st.status);
    assert_eq!(st.reconnect_at_ns, 0, "no retry on its own");
    assert!(st.loading_msg().is_some_and(|m| m.contains("upgrade bedside there")));
}

/// Holding Tab/Shift-Tab rapidly across local + slow remotes must never poison
/// a slow remote's cache with an empty `Hist` ring when `I`+`D`+`L` arrive
/// before the remote's `QUERY` (`C`) reply.
#[test]
fn rapid_tab_cycling_interrupted_prefill_never_loses_slow_remote_live_history() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    for name in ["local", "linux-desk", "pi-shelf"] {
        st.hosts.push(Host { name: name.into(), addr: format!("{name}:9100"), ..Default::default() });
    }
    let now = sys::now();

    // Pass 1: local completes its full 600s backfill immediately.
    let (mut p_loc, since) = attach_host_pipe(&mut st);
    assert!(since.is_none());
    send_host_greeting(&mut st, &mut p_loc, "local", Some(150), now);
    let (q_start, q_stop, q_step) = recv_query(&mut p_loc).expect("local initial query");
    assert!(q_stop - q_start >= (HIST as i64 - 1) * q_step as i64);
    send_history(&mut st, &mut p_loc, q_start, q_stop, q_step, 150);
    assert_eq!(st.h_cpu.len(), HIST);

    // Rapid Tab cycling: 3 laps where slow remotes deliver I+D+L (populating
    // dir.names and have_data) and have QUERY in flight, then Tab/Shift-Tab
    // switches away BEFORE C arrives.
    for lap in 0..3 {
        // Tab -> linux-desk
        st.on_keys(b"\t");
        assert_eq!(st.host_i, 1);
        let (mut p_lin, since) = attach_host_pipe(&mut st);
        assert!(since.is_none(), "lap {lap}: linux-desk must still need full backfill");
        send_host_greeting(&mut st, &mut p_lin, "linux-desk", Some(320), now);
        assert!(st.have_data && !st.dir.names.is_empty());
        assert_eq!(st.h_cpu.len(), 0, "live point held while prefill is in flight");
        let (s, e, step) = recv_query(&mut p_lin).expect("linux-desk full query");
        assert!(e - s >= (HIST as i64 - 1) * step as i64);
        // Tab away BEFORE C arrives!

        // Tab -> pi-shelf (on lap 0, interrupt after DIRECTORY only, before LIVE!)
        st.on_keys(b"\t");
        assert_eq!(st.host_i, 2);
        let (mut p_rpi, since) = attach_host_pipe(&mut st);
        assert!(since.is_none(), "lap {lap}: pi-shelf must still need full backfill");
        let live = (lap > 0).then_some(210);
        send_host_greeting(&mut st, &mut p_rpi, "pi-shelf", live, now);
        let (s, e, step) = recv_query(&mut p_rpi).expect("pi-shelf full query");
        assert!(e - s >= (HIST as i64 - 1) * step as i64);
        // Tab away BEFORE C arrives!

        // Tab -> local: already-loaded local keeps its full 600-point history.
        st.on_keys(b"\t");
        assert_eq!(st.host_i, 0);
        let (_p_loc2, since) = attach_host_pipe(&mut st);
        assert!(since.is_some(), "local retains completed history watermark");
        assert_eq!(st.h_cpu.len(), HIST);
    }

    // Shift-Tab backwards onto pi-shelf and let its C reply finish!
    st.on_keys(b"\x1b[Z");
    assert_eq!(st.host_i, 2);
    let (mut p_rpi, since) = attach_host_pipe(&mut st);
    assert!(since.is_none(), "pi-shelf still requests full backfill after rapid tabs");
    send_host_greeting(&mut st, &mut p_rpi, "pi-shelf", Some(210), now);
    let (s, e, step) = recv_query(&mut p_rpi).expect("pi-shelf final full query");
    assert!(e - s >= (HIST as i64 - 1) * step as i64);
    send_history(&mut st, &mut p_rpi, s, e, step, 210);
    assert_eq!(st.h_cpu.len(), HIST, "pi-shelf recovered full visual live history");
    assert_eq!(st.h_cpu.at(HIST, 0), Some(21.0));
    assert_eq!(st.tracks.hist[st.tracks.find("c.0").unwrap()].len(), HIST);

    // Shift-Tab backwards onto linux-desk and let its C reply finish!
    st.on_keys(b"\x1b[Z");
    assert_eq!(st.host_i, 1);
    let (mut p_lin, since) = attach_host_pipe(&mut st);
    assert!(since.is_none(), "linux-desk still requests full backfill after rapid tabs");
    send_host_greeting(&mut st, &mut p_lin, "linux-desk", Some(320), now);
    let (s, e, step) = recv_query(&mut p_lin).expect("linux-desk final full query");
    assert!(e - s >= (HIST as i64 - 1) * step as i64);
    send_history(&mut st, &mut p_lin, s, e, step, 320);
    assert_eq!(st.h_cpu.len(), HIST, "linux-desk recovered full visual live history");
    assert_eq!(st.h_cpu.at(HIST, 0), Some(32.0));

    // Cycling back to pi-shelf now preserves its full history with a valid watermark.
    st.on_keys(b"\t");
    assert_eq!(st.host_i, 2);
    let (_p_rpi2, since) = attach_host_pipe(&mut st);
    assert!(since.is_some());
    assert_eq!(st.h_cpu.len(), HIST);
    assert_eq!(st.h_cpu.at(HIST, 0), Some(21.0));
}

/// Sweeping rapidly across already-cached hosts (without connecting, or with
/// `I`+`D`+`L` arriving before gap `C`) must never wipe their 600-point rings
/// or advance `hist_upto` past an unfilled gap.
#[test]
fn rapid_tab_sweeping_across_cached_hosts_preserves_history_and_gap_watermark() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    for name in ["local", "linux-desk", "pi-shelf"] {
        st.hosts.push(Host { name: name.into(), addr: format!("{name}:9100"), ..Default::default() });
    }
    let now = sys::now();
    let old_t = now - 45;

    // Fully populate all 3 hosts and backdate their cached watermarks by 45s.
    for (idx, (name, val)) in [("local", 100), ("linux-desk", 250), ("pi-shelf", 400)].into_iter().enumerate() {
        st.host_i = idx;
        let (mut p, _) = attach_host_pipe(&mut st);
        send_host_greeting(&mut st, &mut p, name, Some(val), old_t);
        let (s, e, step) = recv_query(&mut p).unwrap();
        send_history(&mut st, &mut p, s, e, step, val as i64);
        assert_eq!(st.h_cpu.len(), HIST);
        st.hist_upto = Some(old_t);
        st.cached_at = old_t;
    }
    // Switch back to local so pi-shelf is also in cache with old_t.
    st.host_i = 0;
    st.switch_state();

    // Sweep 1: pass through linux-desk without even finishing TCP connect.
    st.on_keys(b"\t");
    assert_eq!(st.host_i, 1);
    let since_lin = st.switch_state();
    assert_eq!(since_lin, Some(old_t));
    assert_eq!(st.h_cpu.len(), HIST);

    // Sweep 2: pass through pi-shelf, receive I+D+L (clearing cached_at),
    // but Tab away BEFORE the 45s gap C reply arrives!
    st.on_keys(b"\t");
    assert_eq!(st.host_i, 2);
    let (mut p_rpi, since_rpi) = attach_host_pipe(&mut st);
    assert_eq!(since_rpi, Some(old_t));
    send_host_greeting(&mut st, &mut p_rpi, "pi-shelf", Some(450), now);
    assert_eq!(st.cached_at, 0, "fresh live numbers cleared cached_at");
    let (s, e, _) = recv_query(&mut p_rpi).expect("rpi gap query");
    assert_eq!(s, old_t);
    assert!(e >= now);

    // Tab away back to local, then revisit both remotes: BOTH must still keep
    // all 600 points AND still query their full 45s gap starting at old_t!
    st.on_keys(b"\t");
    st.switch_state();

    st.on_keys(b"\t");
    assert_eq!(st.host_i, 1);
    let (mut p_lin, since_lin2) = attach_host_pipe(&mut st);
    assert_eq!(since_lin2, Some(old_t), "unconnected sweep must not advance watermark");
    assert_eq!(st.h_cpu.len(), HIST);
    send_host_greeting(&mut st, &mut p_lin, "linux-desk", Some(260), now);
    let (s, e, step) = recv_query(&mut p_lin).expect("lin gap query");
    assert_eq!(s, old_t);
    send_history(&mut st, &mut p_lin, s, e, step, 260);
    assert_eq!(st.h_cpu.len(), HIST);
    assert!(st.hist_upto.unwrap() >= now);

    st.on_keys(b"\t");
    assert_eq!(st.host_i, 2);
    let (mut p_rpi2, since_rpi2) = attach_host_pipe(&mut st);
    assert_eq!(since_rpi2, Some(old_t), "interrupted gap prefill must not advance watermark");
    assert_eq!(st.h_cpu.len(), HIST);
    send_host_greeting(&mut st, &mut p_rpi2, "pi-shelf", Some(450), now);
    let (s, e, step) = recv_query(&mut p_rpi2).expect("rpi second gap query");
    assert_eq!(s, old_t);
    send_history(&mut st, &mut p_rpi2, s, e, step, 450);
    assert_eq!(st.h_cpu.len(), HIST);
    assert!(st.hist_upto.unwrap() >= now);
}

fn two_host_prefill_state(cfg: &Config) -> State<'_> {
    let mut st = State::new(cfg);
    for name in ["local", "pi-shelf"] {
        st.hosts.push(Host { name: name.into(), addr: format!("{name}:9100"), ..Default::default() });
    }
    st
}

fn busy_err_frame() -> Vec<u8> {
    let mut err_f = Vec::new();
    let at = proto::begin(&mut err_f, resp::ERR);
    err_f.extend_from_slice(b"Busy");
    proto::end(&mut err_f, at);
    err_f
}

/// Failed (`ERR`) initial prefill must recover full live history on revisit.
#[test]
fn failed_initial_prefill_recovers_full_history_on_revisit() {
    let cfg = Config::default();
    let mut st = two_host_prefill_state(&cfg);
    let now = sys::now();

    st.host_i = 1;
    let (mut p, since) = attach_host_pipe(&mut st);
    assert!(since.is_none());
    send_host_greeting(&mut st, &mut p, "pi-shelf", Some(180), now);
    assert!(recv_query(&mut p).is_some());
    p.send(&busy_err_frame()).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert!(st.prefill.is_none());
    assert!(st.hist_upto.is_none(), "failed prefill must not mark history complete");
    assert_eq!(st.h_cpu.len(), 1);

    // Two more live ticks arrive (3 samples total, still incomplete).
    for dt in 1..=2 {
        let mut lf = Vec::new();
        proto::live_frame(&mut lf, (now + dt) * 1000, [180, 180].into_iter());
        p.send(&lf).unwrap();
        assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        st.drain_frames();
    }
    assert_eq!(st.h_cpu.len(), 3);
    assert!(st.hist_upto.is_none());

    // Switch away via Fleet/Act::Host and come back: must retry full backfill
    // and replace the 3-sample stub with full 600-point history.
    assert!(st.act(Act::Host(0)));
    st.switch_state();
    assert!(st.act(Act::Host(1)));
    let (mut p2, since2) = attach_host_pipe(&mut st);
    assert!(since2.is_none(), "revisiting after ERR must retry full backfill");
    assert_eq!(st.h_cpu.len(), 3, "stub live points stay visible while reconnecting");
    send_host_greeting(&mut st, &mut p2, "pi-shelf", Some(190), now + 3);
    let (s, e, step) = recv_query(&mut p2).expect("retry full query");
    assert!(e - s >= (HIST as i64 - 1) * step as i64);
    send_history(&mut st, &mut p2, s, e, step, 190);
    assert_eq!(st.h_cpu.len(), HIST);
    assert_eq!(st.h_cpu.at(HIST, 0), Some(19.0));
    assert!(st.hist_upto.is_some());
}

/// A late `COMPACT` reply from a timed-out prefill rescues live history
/// without clobbering zoom state.
#[test]
fn timed_out_prefill_late_reply_rescues_live_history_without_clobbering_zoom() {
    let cfg = Config::default();
    let mut st = two_host_prefill_state(&cfg);
    let now = sys::now();

    st.host_i = 1;
    let (mut p, since) = attach_host_pipe(&mut st);
    assert!(since.is_none());
    send_host_greeting(&mut st, &mut p, "pi-shelf", Some(220), now + 10);
    let (s, e, step) = recv_query(&mut p).expect("initial query before timeout");
    st.timeout_prefill();
    assert!(st.prefill.is_none());
    assert!(st.late_prefill.is_some());
    assert_eq!(st.h_cpu.len(), 1);

    // Two newer live ticks arrive after the timeout before the late C returns.
    for (dt, val) in [(11, 770i32), (12, 880i32)] {
        let mut lf = Vec::new();
        proto::live_frame(&mut lf, (now + dt) * 1000, [val, val].into_iter());
        p.send(&lf).unwrap();
        assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        st.drain_frames();
    }
    assert_eq!(st.h_cpu.len(), 3);

    // User zooms to 1h while the slow prefill query is still on the wire.
    st.on_keys(b"-");
    assert_eq!(st.mode, Mode::H1);
    st.refresh_zoom(100);
    let (zs, ze, zstep) = recv_query(&mut p).expect("zoom query");

    // Late prefill reply arrives first: rescues live history, preserves the
    // 3 post-query live samples at the tail, and leaves st.z untouched!
    send_history(&mut st, &mut p, s, e, step, 330);
    assert_eq!(st.z.n, 0, "late prefill reply must never clobber zoom state");
    assert_eq!(st.h_cpu.len(), HIST, "late prefill reply still backfills live history");
    assert_eq!(st.h_cpu.at(HIST, 0), Some(33.0));
    assert_eq!(st.h_cpu.at(HIST, HIST - 3), Some(22.0));
    assert_eq!(st.h_cpu.at(HIST, HIST - 2), Some(77.0));
    assert_eq!(st.h_cpu.at(HIST, HIST - 1), Some(88.0));
    let c0 = &st.tracks.hist[st.tracks.find("c.0").unwrap()];
    assert_eq!(c0.at(HIST, HIST - 1), Some(88.0));
    assert!(st.hist_upto.is_some());
    assert!(st.late_prefill.is_none());

    // Actual zoom reply arrives next and populates st.z cleanly.
    send_history(&mut st, &mut p, zs, ze, zstep, 550);
    assert!(st.z.n > 0);
    assert_eq!(st.z.cpu[0], 55.0);
}

/// Failed gap prefill on an already-cached full-ring host must NOT advance
/// `hist_upto` via pend_live/live ticks or the full-ring fallback.
#[test]
fn failed_gap_prefill_on_cached_host_repairs_via_full_backfill() {
    let cfg = Config::default();
    let mut st = two_host_prefill_state(&cfg);
    let now = sys::now();

    // Seed a complete cached full ring for host 1 first.
    st.host_i = 1;
    let (mut p0, _) = attach_host_pipe(&mut st);
    send_host_greeting(&mut st, &mut p0, "pi-shelf", Some(220), now - 60);
    let (s0, e0, step0) = recv_query(&mut p0).expect("initial full query");
    send_history(&mut st, &mut p0, s0, e0, step0, 330);
    assert_eq!(st.h_cpu.len(), HIST);

    let gap_t = now - 60;
    st.hist_upto = Some(gap_t);
    st.cached_at = gap_t;
    st.host_i = 0;
    st.switch_state();
    st.host_i = 1;
    let (mut p4, since4) = attach_host_pipe(&mut st);
    assert_eq!(since4, Some(gap_t));
    assert_eq!(st.h_cpu.len(), HIST);
    send_host_greeting(&mut st, &mut p4, "pi-shelf", Some(410), now + 20);
    assert!(recv_query(&mut p4).is_some());
    p4.send(&busy_err_frame()).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert!(st.hist_upto.is_none(), "failed gap prefill must not advance hist_upto");
    assert_eq!(st.h_cpu.len(), HIST, "existing 600-point ring stays visible");

    // Additional live tick + switching away/back must still require a clean
    // full backfill to repair the gap (pre-gap samples must not trigger full-ring fallback).
    let mut lf = Vec::new();
    proto::live_frame(&mut lf, (now + 21) * 1000, [420, 420].into_iter());
    p4.send(&lf).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert!(st.hist_upto.is_none());

    st.host_i = 0;
    st.switch_state();
    st.host_i = 1;
    let (mut p5, since5) = attach_host_pipe(&mut st);
    assert!(since5.is_none(), "revisiting after failed gap prefill must repair via full backfill");
    send_host_greeting(&mut st, &mut p5, "pi-shelf", Some(430), now + 22);
    let (rs, re, rstep) = recv_query(&mut p5).expect("full repair query");
    assert!(re - rs >= (HIST as i64 - 1) * rstep as i64);
    send_history(&mut st, &mut p5, rs, re, rstep, 430);
    assert_eq!(st.h_cpu.len(), HIST);
    assert!(st.hist_upto.is_some());
}

/// Hosts past `MAX_CACHED` still keep their live history cache, and switching
/// to another host clears stale reconnect timers and previous host zoom data.
#[test]
fn host_cache_scales_past_max_cached_and_clears_stale_reconnect_and_zoom_on_switch() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    for i in 0..12 {
        st.hosts.push(Host { name: format!("h{i}"), addr: format!("h{i}:9100"), ..Default::default() });
    }
    let now = sys::now();

    // Load host 11 (> MAX_CACHED = 10) with full history.
    st.host_i = 11;
    let (mut p11, _) = attach_host_pipe(&mut st);
    send_host_greeting(&mut st, &mut p11, "h11", Some(330), now);
    let (s, e, step) = recv_query(&mut p11).unwrap();
    send_history(&mut st, &mut p11, s, e, step, 330);
    assert_eq!(st.h_cpu.len(), HIST);

    // Switch to host 1, simulate a failed connect + populated zoom state.
    st.host_i = 1;
    st.switch_state();
    st.connect_failed(false);
    st.z.n = 25;
    assert!(st.reconnect_at_ns != 0 && st.backoff_ms != 0);

    // Switch to host 11: stale reconnect timer and zoom buffer are cleared,
    // and host 11's 600-point live history is restored intact!
    st.host_i = 11;
    let since11 = st.switch_state();
    assert_eq!(st.reconnect_at_ns, 0);
    assert_eq!(st.backoff_ms, 0);
    assert_eq!(st.z.n, 0);
    assert!(since11.is_some(), "host 11 must be cached past MAX_CACHED");
    assert_eq!(st.h_cpu.len(), HIST);
    assert_eq!(st.h_cpu.at(HIST, 0), Some(33.0));
}

#[cfg(feature = "net")]
#[test]
fn hosts_settings_overlay_disconnects_persists_and_skips_in_tab() {
    let td = crate::store::TmpDir::new("tui-hosts-disc");
    let cfg_path = td.0.join("config.toml");
    std::fs::write(&cfg_path, "[hosts]\nminipc = \"100.77.201.81:7777\"\nspare = { addr = \"100.99.61.93:7777\", machine = \"netbook\" }\n").unwrap();
    let cfg = crate::config::load(Some(cfg_path.to_str().unwrap())).unwrap();
    let mut st = State::new(&cfg);
    st.persist_cfg = Some(cfg_path.clone());
    st.hosts = vec![Host::new("local", "/nonexistent")];
    st.hosts.extend(cfg.hosts.iter().cloned());
    st.have_data = true;

    // Open via `?` -> `H`, verify render at wide & narrow sizes and privacy masking
    assert!(st.on_keys(b"?") && st.overlay == Overlay::Help);
    assert!(st.on_keys(b"H") && st.overlay == Overlay::Hosts);
    assert_eq!(st.hosts_view.sel, 1, "starts on first remote host");
    let wide = draw_txt(&mut st, 100, 24);
    assert!(wide.contains("minipc") && wide.contains("spare (netbook)") && wide.contains("[Disconnect]"), "{wide}");
    let _narrow = draw_txt(&mut st, 40, 16);
    st.privacy = 1;
    let priv_txt = draw_txt(&mut st, 100, 24);
    assert!(!priv_txt.contains("minipc") && !priv_txt.contains("100.77.201.81") && priv_txt.contains("host 2"), "{priv_txt}");
    st.privacy = 0;

    // Move to `spare` (row 2) and press Enter to disconnect -> persisted to config.toml
    assert!(st.on_keys(b"j") && st.hosts_view.sel == 2);
    assert!(st.on_keys(b"\r"));
    assert!(st.hosts[2].disconnected);
    let saved = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(saved.contains("disconnected = true"), "{saved}");
    let after = draw_txt(&mut st, 100, 24);
    assert!(after.contains("disconnected") && after.contains("[Reconnect]"), "{after}");

    // Close overlay; Tab cycles local -> minipc -> local (skipping disconnected spare)
    assert!(st.on_keys(b"H") && st.overlay == Overlay::None);
    assert_eq!(st.host_i, 0);
    assert!(st.on_keys(b"\t") && st.host_i == 1);
    assert!(st.on_keys(b"\t") && st.host_i == 0);

    // Manually switching to disconnected host does NOT open a connection; `r` reconnects and persists
    st.host_i = 2;
    st.connect_host();
    assert!(!st.connecting && st.conn.is_none() && st.reconnect_at_ns == 0);
    assert!(st.conn_status().contains("disconnected"), "{}", st.conn_status());
    assert!(st.on_keys(b"r"));
    assert!(!st.hosts[2].disconnected && st.want_connect);
    let saved2 = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(!saved2.contains("disconnected = true"), "{saved2}");

    // Typing `H` and `D` inside Fleet `/` filter types characters instead of triggering shortcuts
    st.toggle_fleet();
    assert_eq!(st.view, View::Fleet);
    assert!(st.on_keys(b"/HD\r"));
    assert_eq!(st.overlay, Overlay::None);
    assert_eq!(st.fleet.as_ref().unwrap().filter, "HD");
    assert!(!st.hosts[1].disconnected && !st.hosts[2].disconnected);

    // After closing Fleet, `?` -> `H` from an offline Host view shows Host status and `r` retries it
    st.toggle_fleet();
    assert_eq!(st.view, View::Host);
    st.host_i = 1;
    st.reconnect_at_ns = sys::mono_ns() + 5_000_000_000;
    st.want_connect = false;
    st.open_hosts();
    let rows = st.hosts_rows(0);
    assert_eq!(rows[1].status, "offline");
    assert!(st.on_keys(b"r"));
    assert!(st.want_connect && st.hosts_view.msg.contains("retrying"));

    // Disconnecting an ad-hoc host (not in config.toml) reports session-only instead of saved
    st.hosts.push(Host::new("adhoc:7777", "adhoc:7777"));
    st.set_host_disconnected(3, true);
    assert!(st.hosts_view.msg.contains("session only"), "{}", st.hosts_view.msg);
}

#[cfg(feature = "net")]
#[test]
fn hosts_overlay_multiboot_clustering_maps_keys_and_clicks_to_true_host_indices() {
    let td = crate::store::TmpDir::new("tui-hosts-multiboot");
    let cfg_path = td.0.join("config.toml");
    // Separated 3-boot ("ws": arch=idx 1, win=idx 3, ubu=idx 5) interleaved with nas=idx 2 and rpi=idx 4.
    std::fs::write(
        &cfg_path,
        "[hosts]\n\
arch = { addr = \"100.64.0.10:7777\", machine = \"ws\" }\n\
nas = \"100.64.0.20:7777\"\n\
win = { addr = \"100.64.0.11:7777\", machine = \"ws\", disconnected = true }\n\
rpi = \"100.64.0.30:7777\"\n\
ubu = { addr = \"100.64.0.12:7777\", machine = \"ws\" }\n",
    )
    .unwrap();
    let cfg = crate::config::load(Some(cfg_path.to_str().unwrap())).unwrap();
    let mut st = State::new(&cfg);
    st.persist_cfg = Some(cfg_path);
    st.hosts = vec![Host::new("local", "/nonexistent")];
    st.hosts.extend(cfg.hosts.iter().cloned());
    st.have_data = true;
    // Mark ubu (idx 5) live in single-host view so it sorts first within the "ws" cluster!
    st.host_i = 5;
    let (a, _b) = crate::sys::LocalStream::pair().unwrap();
    st.conn = Some(crate::proto::Conn::new(crate::proto::Stream::Local(a)));

    st.open_hosts();
    let rows = st.hosts_rows(0);
    // Expected clustered visual order:
    // row 0: local (idx 0)
    // row 1: ubu   (idx 5, live, First)
    // row 2: arch  (idx 1, enabled, Mid)
    // row 3: win   (idx 3, disconnected, Last)
    // row 4: nas   (idx 2)
    // row 5: rpi   (idx 4)
    let idxs: Vec<usize> = rows.iter().map(|r| r.idx).collect();
    assert_eq!(idxs, vec![0, 5, 1, 3, 2, 4], "clustered visual rows");
    assert_eq!(st.hosts_view.sel, 1, "starts on first remote visual row (ubu, idx 5)");

    // Press `d` on visual row 1 -> must disconnect ubu (idx 5), NOT arch (idx 1)!
    assert!(st.on_keys(b"d"));
    assert!(st.hosts[5].disconnected, "ubu (idx 5) disconnected");
    assert!(!st.hosts[1].disconnected, "arch (idx 1) untouched");
    // Selection follows ubu (idx 5) to its new visual row within the cluster!
    assert_eq!(st.hosts_selected_idx(), Some(5), "selection follows toggled host");

    // Press `Enter` immediately -> reconnects ubu (idx 5) back!
    assert!(st.on_keys(b"\r"));
    assert!(!st.hosts[5].disconnected, "ubu (idx 5) reconnected");
    assert_eq!(st.hosts_selected_idx(), Some(5));

    // Render and click on visual row for `nas` (idx 2) -> toggles nas (idx 2) and selects nas's visual row!
    let mut s = Screen::default();
    s.resize(104, 24);
    st.draw(&mut s);
    let nas_hit = hit_of(&st, Act::HostToggle(2)).expect("nas click target");
    assert!(click(&mut st, &mut s, nas_hit.x + 2, nas_hit.y));
    assert!(st.hosts[2].disconnected, "click toggled nas (idx 2)");
    assert!(!st.hosts[1].disconnected && !st.hosts[4].disconnected && !st.hosts[5].disconnected);
    assert_eq!(st.hosts_selected_idx(), Some(2), "click moved visual selection to nas's row, not raw idx 2");

    // Reconnect ubu as live and select it at visual row 1, then drop its liveness BEFORE redrawing:
    // arch (idx 1) now sorts ahead of ubu (idx 5) in fresh hosts_rows(), yet pressing `d` must STILL
    // act on the highlighted host ubu (idx 5), NOT arch (idx 1), and redraw keeps `▸` on ubu!
    let (a2, _b2) = crate::sys::LocalStream::pair().unwrap();
    st.host_i = 5;
    st.conn = Some(crate::proto::Conn::new(crate::proto::Stream::Local(a2)));
    st.hosts_select_host(5);
    assert_eq!(st.hosts_view.sel, 1);
    st.draw(&mut s);
    // Drop liveness in background without redrawing first.
    st.conn = None;
    let reordered = st.hosts_rows(0);
    assert_eq!(reordered[1].idx, 1, "arch moved into row 1 after ubu dropped");
    assert_eq!(reordered[2].idx, 5, "ubu moved to row 2");
    assert!(st.on_keys(b"d"));
    assert!(st.hosts[5].disconnected, "pinned selection still disconnected ubu (idx 5)");
    assert!(!st.hosts[1].disconnected, "arch (idx 1) was NOT accidentally disconnected");
    assert_eq!(st.hosts_selected_idx(), Some(5));
    st.draw(&mut s);
    assert_eq!(st.hosts_view.sel, 3, "redraw keeps visual selection reconciled on ubu");
}

#[cfg(feature = "net")]
#[test]
fn hosts_overlay_m_group_edit_save_cancel_recluster_privacy_and_health() {
    let td = crate::store::TmpDir::new("tui-hosts-machine-edit");
    let cfg_path = td.0.join("config.toml");
    std::fs::write(
        &cfg_path,
        "[hosts]\n\
alpha = { addr = \"100.64.0.10:7777\", token = \"file:/keys/a\", machine = \"desk\" }  # primary\n\
nas = \"100.64.0.20:7777\"  # storage\n\
beta = \"100.64.0.11:7777\"\n",
    )
    .unwrap();
    let cfg = crate::config::load(Some(cfg_path.to_str().unwrap())).unwrap();
    let mut st = State::new(&cfg);
    st.persist_cfg = Some(cfg_path.clone());
    st.hosts = vec![Host::new("local", "/nonexistent")];
    st.hosts.extend(cfg.hosts.iter().cloned());
    st.have_data = true;
    // Give local host a stale helper note -> `H` Hosts surfaces `live (!HELPER)` on row 0.
    st.info.set(b"host=local\nnote.helper=stale (update /Library/PrivilegedHelperTools/bedside)\n");

    let mut f = fleet::Fleet::new(&st.hosts);
    f.open();
    st.fleet = Some(Box::new(f));

    st.open_hosts();
    let rows = st.hosts_rows(0);
    assert_eq!(rows[0].status, "live (!HELPER)");
    assert!(rows[0].live && rows[0].warn);

    // Near-full filesystem (>= 95%) overrides advisory `!HELPER` and surfaces `live (!DISK)` with live=true, warn=true;
    // dropping below 95% restores `!HELPER` cleanly.
    st.dir.set_all([("fs.root.size", 1), ("fs.root.used", 1)].into_iter());
    st.dir.vals = vec![1000, 960];
    let rows_disk = st.hosts_rows(0);
    assert_eq!(rows_disk[0].status, "live (!DISK)");
    assert!(rows_disk[0].live && rows_disk[0].warn);
    st.dir.vals = vec![1000, 940];
    assert_eq!(st.hosts_rows(0)[0].status, "live (!HELPER)");

    // 1. Pressing `m` on local host (idx 0) is rejected cleanly.
    st.hosts_select_host(0);
    assert!(st.on_keys(b"m"));
    assert!(!st.hosts_view.is_editing());
    assert!(st.hosts_view.msg.contains("remote hosts"), "{}", st.hosts_view.msg);

    // 2. Pressing `m` at privacy >= 1 is blocked without entering edit mode or leaking raw machine names.
    st.hosts_select_host(1);
    st.privacy = 1;
    assert!(st.on_keys(b"m"));
    assert!(!st.hosts_view.is_editing());
    assert!(st.hosts_view.msg.contains("privacy"), "{}", st.hosts_view.msg);
    st.privacy = 0;

    // 3. Edit `alpha` (idx 1): pre-filled with "desk", type extra chars, then Esc cancels without saving or closing Hosts.
    assert!(st.on_keys(b"m"));
    assert_eq!(st.hosts_view.edit_machine, Some((1, "desk".into())));
    assert!(st.on_keys(b"-new"));
    assert_eq!(st.hosts_view.edit_machine, Some((1, "desk-new".into())));
    assert!(st.on_esc());
    assert!(!st.hosts_view.is_editing());
    assert_eq!(st.overlay, Overlay::Hosts, "Esc cancels edit without closing Hosts modal");
    assert_eq!(st.hosts[1].machine, "desk");

    // 4. Select `beta` (idx 3, visual row 3), press `m`, reject invalid TOML chars, then fix and save "desk":
    //    beta immediately re-clusters right under alpha (visual row 2) AND `sel_host` stays pinned on idx 3!
    st.hosts_select_host(3);
    assert_eq!(st.hosts_view.sel, 3);
    assert!(st.on_keys(b"m"));
    assert_eq!(st.hosts_view.edit_machine, Some((3, String::new())));
    // Invalid quote keeps edit open with validation error and writes nothing.
    assert!(st.on_keys(b"bad\"name\r"));
    assert!(st.hosts_view.is_editing(), "invalid machine keeps edit open");
    assert!(st.hosts_view.msg.contains("cannot contain"), "{}", st.hosts_view.msg);
    assert_eq!(st.hosts[3].machine, "");

    // Ctrl+U clears draft, then type "desk" + Enter -> persists to config.toml, re-clusters, pins sel_host = Some(3).
    assert!(st.on_keys(b"\x15desk\r"));
    assert!(!st.hosts_view.is_editing());
    assert_eq!(st.hosts[3].machine, "desk");
    assert_eq!(st.hosts_selected_idx(), Some(3), "sel_host stayed pinned on beta (idx 3)");
    assert_eq!(st.hosts_view.sel, 2, "beta jumped into clustered visual row 2 beside alpha");
    let rows_after = st.hosts_rows(0);
    let order: Vec<usize> = rows_after.iter().map(|r| r.idx).collect();
    assert_eq!(order, vec![0, 1, 3, 2], "alpha(1) and beta(3) clustered before nas(2)");
    assert_eq!(rows_after[1].cluster, hostsview::ClusterPos::First);
    assert_eq!(rows_after[2].cluster, hostsview::ClusterPos::Last);

    let saved = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(saved.contains("beta = { addr = \"100.64.0.11:7777\", machine = \"desk\" }"), "{saved}");
    assert!(saved.contains("# primary") && saved.contains("# storage"), "comments preserved:\n{saved}");

    // 5. Clear `beta`'s machine group via `m` -> Ctrl+U -> Enter: removes machine, unclusters, keeps pin on idx 3!
    assert!(st.on_keys(b"m\x15\r"));
    assert_eq!(st.hosts[3].machine, "");
    assert_eq!(st.hosts_selected_idx(), Some(3));
    assert_eq!(st.hosts_view.sel, 3, "beta returned to row 3 after ungrouping");
    let saved2 = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(!saved2.contains("beta = { addr = \"100.64.0.11:7777\", machine"), "{saved2}");
}

/// TUI-031 & TUI-032: corrupt gap-prefill reply fails prefill instead of masking the gap,
/// and `resp::INFO` updates `interval_s` after prefill while preserving `cfg.interval` when omitted.
#[test]
fn corrupt_gap_prefill_fails_and_info_updates_interval_safely() {
    let cfg = Config { interval: 5, ..Config::default() };
    let mut st = two_host_prefill_state(&cfg);
    let now = sys::now();

    // TUI-032: INFO omitting `interval=` must NOT clobber cfg.interval (5) down to 1
    st.host_i = 1;
    let (mut p, _) = attach_host_pipe(&mut st);
    assert_eq!(st.interval_s, 5);
    let mut info_no_ivl = Vec::new();
    let at = proto::begin(&mut info_no_ivl, resp::INFO);
    info_no_ivl.extend_from_slice(b"host=pi-shelf\n");
    proto::end(&mut info_no_ivl, at);
    p.send(&info_no_ivl).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert_eq!(st.interval_s, 5, "INFO without interval must preserve cfg.interval");

    // Finish initial prefill, then receive a post-prefill INFO with interval=10
    let mut dir = Vec::new();
    let at = proto::begin(&mut dir, resp::DIRECTORY);
    dir.extend_from_slice(&1u32.to_le_bytes());
    dir.extend_from_slice(&2u16.to_le_bytes());
    proto::str16(&mut dir, "cpu");
    dir.extend_from_slice(&10u32.to_le_bytes());
    proto::str16(&mut dir, "c.0");
    dir.extend_from_slice(&10u32.to_le_bytes());
    proto::end(&mut dir, at);
    p.send(&dir).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    let (s0, e0, step0) = recv_query(&mut p).expect("initial full query");
    send_history(&mut st, &mut p, s0, e0, step0, 200);
    assert!(st.prefill.is_none());

    let mut info_10 = Vec::new();
    let at = proto::begin(&mut info_10, resp::INFO);
    info_10.extend_from_slice(b"host=pi-shelf\ninterval=10\n");
    proto::end(&mut info_10, at);
    p.send(&info_10).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert_eq!(st.interval_s, 10, "post-prefill INFO must update interval_s");

    // TUI-031: corrupt gap-prefill reply must call fail_prefill() so hist_upto becomes None
    let gap_t = now - 60;
    st.hist_upto = Some(gap_t);
    st.cached_at = gap_t;
    st.host_i = 0;
    st.switch_state();
    st.host_i = 1;
    let (mut p2, since2) = attach_host_pipe(&mut st);
    assert_eq!(since2, Some(gap_t));
    send_host_greeting(&mut st, &mut p2, "pi-shelf", Some(210), now + 10);
    assert!(recv_query(&mut p2).is_some());
    let mut corrupt = Vec::new();
    let at = proto::begin(&mut corrupt, resp::COMPACT);
    corrupt.extend_from_slice(b"\xff\xffbad");
    proto::end(&mut corrupt, at);
    p2.send(&corrupt).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert!(st.prefill.is_none());
    assert!(st.hist_upto.is_none(), "corrupt gap prefill must clear hist_upto via fail_prefill()");
}

#[test]
fn dump_gather_ready_ports_view_skips_live_sample_wait() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
    st.view = View::Ports;
    // Disconnected / auth-failed host does not wait.
    assert!(App::dump_gather_ready(&st, 0));

    // Connected ports view waits only for INFO, never for a live sample tick.
    let (mut peer, _) = attach_host_pipe(&mut st);
    assert!(!App::dump_gather_ready(&st, 0), "wait until INFO arrives");

    let mut w = Vec::new();
    let at = proto::begin(&mut w, resp::INFO);
    w.extend_from_slice(b"host=testbox\nos=linux\ninterval=1\n");
    proto::end(&mut w, at);
    peer.send(&w).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert_eq!(st.live_n, 0, "no live sample arrived");
    assert!(App::dump_gather_ready(&st, 0), "ports view should exit gather as soon as INFO arrives");
}

#[test]
fn dump_gather_ready_accepts_cached_live_sample_and_waits_for_priming_rates() {
    let cfg = Config::default();
    let new_state = || {
        let mut st = State::new(&cfg);
        st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
        st
    };
    let now = sys::now();

    // 1. Running daemon: SUBSCRIBE immediately pushes cached rate-bearing LIVE frame.
    let mut st = new_state();
    let (mut peer, _) = attach_host_pipe(&mut st);
    let n0 = st.live_n;
    send_host_greeting(&mut st, &mut peer, "testbox", Some(250), now);
    assert!(st.prefill.is_some());
    assert!(!App::dump_gather_ready(&st, n0), "wait until prefill finishes");
    let (s0, e0, step0) = recv_query(&mut peer).expect("prefill query");
    send_history(&mut st, &mut peer, s0, e0, step0, 200);
    assert!(st.prefill.is_none());
    assert_eq!(st.live_n - n0, 1);
    assert_eq!(st.dir.get("cpu"), Some(25.0));
    assert!(App::dump_gather_ready(&st, n0), "cached rate-bearing live frame should exit immediately");

    // 2. Brand-new daemon sending a priming frame (cpu=NONE): wait for first rate-bearing tick.
    let mut st = new_state();
    let (mut peer, _) = attach_host_pipe(&mut st);
    let n0 = st.live_n;
    send_host_greeting(&mut st, &mut peer, "testbox", Some(proto::NONE), now);
    let (s0, e0, step0) = recv_query(&mut peer).expect("prefill query");
    send_history(&mut st, &mut peer, s0, e0, step0, 200);
    assert_eq!(st.live_n - n0, 1);
    assert_eq!(st.dir.get("cpu"), None, "priming frame leaves cpu missing");
    assert!(!App::dump_gather_ready(&st, n0), "must wait for rate-bearing tick when cpu is missing");

    let mut w = Vec::new();
    proto::live_frame(&mut w, (now + 1) * 1000, [310i32, 310i32].into_iter());
    peer.send(&w).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert_eq!(st.live_n - n0, 2);
    assert_eq!(st.dir.get("cpu"), Some(31.0));
    assert!(App::dump_gather_ready(&st, n0), "second frame with rates satisfies gather");

    // 3. Daemon with sample.t == 0 (no LIVE frame on SUBSCRIBE): wait for first tick, then exit.
    let mut st = new_state();
    let (mut peer, _) = attach_host_pipe(&mut st);
    let n0 = st.live_n;
    send_host_greeting(&mut st, &mut peer, "testbox", None, now);
    let (s0, e0, step0) = recv_query(&mut peer).expect("prefill query");
    send_history(&mut st, &mut peer, s0, e0, step0, 200);
    assert_eq!(st.live_n - n0, 0);
    assert!(!App::dump_gather_ready(&st, n0), "must wait until at least 1 live frame arrives");
    let mut w = Vec::new();
    proto::live_frame(&mut w, (now + 2) * 1000, [180i32, 180i32].into_iter());
    peer.send(&w).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert_eq!(st.live_n - n0, 1);
    assert!(App::dump_gather_ready(&st, n0), "first rate-bearing tick exits without waiting for a second");

    // 4. Synthetic daemon with no `cpu` series in directory exits on the first live frame.
    let mut st = new_state();
    let (mut peer, _) = attach_host_pipe(&mut st);
    let n0 = st.live_n;
    let mut w = Vec::new();
    let at = proto::begin(&mut w, resp::INFO);
    w.extend_from_slice(b"host=custom\nos=linux\ninterval=1\n");
    proto::end(&mut w, at);
    let at = proto::begin(&mut w, resp::DIRECTORY);
    w.extend_from_slice(&1u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    proto::str16(&mut w, "custom.val");
    w.extend_from_slice(&10u32.to_le_bytes());
    proto::end(&mut w, at);
    proto::live_frame(&mut w, (now + 3) * 1000, [420i32].into_iter());
    peer.send(&w).unwrap();
    assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    let (s0, e0, step0) = recv_query(&mut peer).expect("prefill query");
    send_history(&mut st, &mut peer, s0, e0, step0, 0);
    assert_eq!(st.live_n - n0, 1);
    assert!(!st.dir.has("cpu"));
    assert!(App::dump_gather_ready(&st, n0));
}

#[test]
fn hosts_overlay_nav_invalidates_cached_order_on_disconnect_and_liveness_change() {
    let cfg = Config {
        hosts: vec![
            Host { name: "arch".into(), addr: "10.0.0.1:7777".into(), machine: "desk".into(), ..Host::default() },
            Host { name: "ubu".into(), addr: "10.0.0.2:7777".into(), machine: "desk".into(), ..Host::default() },
            Host { name: "nas".into(), addr: "10.0.0.3:7777".into(), ..Host::default() },
        ],
        ..Config::default()
    };
    let mut st = State::new(&cfg);
    st.hosts = vec![Host::new("local", "/nonexistent")];
    st.hosts.extend(cfg.hosts.iter().cloned());
    st.have_data = true;
    // Start with arch (idx 1) live in host view:
    // visual rows: [0: local, 1: arch (live), 2: ubu (enabled), 3: nas]
    st.host_i = 1;
    let (a, _b) = crate::sys::LocalStream::pair().unwrap();
    st.conn = Some(crate::proto::Conn::new(crate::proto::Stream::Local(a)));
    st.open_hosts();
    assert_eq!(st.hosts_rows(0).iter().map(|r| r.idx).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    assert_eq!(st.hosts_selected_idx(), Some(1));

    // 1. Disconnecting arch via set_host_disconnected() directly (without redraw) reorders
    // the desk cluster to [0: local, 2: ubu (enabled), 1: arch (disconnected), 3: nas].
    // Immediately pressing `j` must step from arch (row 2) to nas (idx 3), NOT stale row 2 (ubu)!
    st.set_host_disconnected(1, true);
    assert_eq!(st.hosts_rows(0).iter().map(|r| r.idx).collect::<Vec<_>>(), vec![0, 2, 1, 3]);
    assert_eq!(st.hosts_view.sel, 2, "set_host_disconnected must refresh visual row immediately");
    assert!(st.on_keys(b"j"));
    assert_eq!(st.hosts_selected_idx(), Some(3), "j after disconnect must step to nas in new visual order");

    // 2. Re-enable arch and simulate a background liveness change (ubu becomes live while
    // Overlay::Hosts is open, before any redraw):
    // new order is [0: local, 2: ubu (live), 1: arch (enabled), 3: nas].
    st.set_host_disconnected(1, false);
    st.hosts_select_host(1);
    assert_eq!(st.hosts_rows(0).iter().map(|r| r.idx).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    assert_eq!(st.hosts_view.sel, 1);

    let (a2, _b2) = crate::sys::LocalStream::pair().unwrap();
    st.host_i = 2;
    st.conn = Some(crate::proto::Conn::new(crate::proto::Stream::Local(a2)));
    // Without calling draw(), press `k` from arch (now row 2): must step up to ubu (idx 2), NOT local (idx 0)!
    assert!(st.on_keys(b"k"));
    assert_eq!(st.hosts_selected_idx(), Some(2), "k after background liveness reorder must step to ubu");
}
