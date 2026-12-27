use super::*;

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
    send_history(&mut st, &mut p_loc, q_start, q_stop, q_step, 150);
    assert_eq!(st.h_cpu.len(), HIST);

    // Interrupt prefill on linux-desk (after I+D+L) and pi-shelf (after I+D only), then cycle back.
    st.on_keys(b"\t");
    let (mut p_lin, since) = attach_host_pipe(&mut st);
    assert!(since.is_none());
    send_host_greeting(&mut st, &mut p_lin, "linux-desk", Some(320), now);
    assert!(st.have_data && st.h_cpu.len() == 0);
    assert!(recv_query(&mut p_lin).is_some());

    st.on_keys(b"\t");
    let (mut p_rpi, since) = attach_host_pipe(&mut st);
    assert!(since.is_none());
    send_host_greeting(&mut st, &mut p_rpi, "pi-shelf", None, now);
    assert!(recv_query(&mut p_rpi).is_some());

    st.on_keys(b"\t");
    let (_p_loc2, since) = attach_host_pipe(&mut st);
    assert!(since.is_some() && st.h_cpu.len() == HIST);

    // Shift-Tab back onto both remotes: both must still request full backfill and recover 600 pts.
    for (idx, name, val, expect) in [(2, "pi-shelf", 210, 21.0), (1, "linux-desk", 320, 32.0)] {
        st.on_keys(b"\x1b[Z");
        assert_eq!(st.host_i, idx);
        let (mut p, since) = attach_host_pipe(&mut st);
        assert!(since.is_none(), "{name} must still request full backfill");
        send_host_greeting(&mut st, &mut p, name, Some(val), now);
        let (s, e, step) = recv_query(&mut p).expect("final full query");
        assert!(e - s >= (HIST as i64 - 1) * step as i64);
        send_history(&mut st, &mut p, s, e, step, val as i64);
        assert_eq!((st.h_cpu.len(), st.h_cpu.at(HIST, 0)), (HIST, Some(expect)));
    }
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
    let mut f = fleet::Fleet::new(&st.hosts);
    f.open();
    st.fleet = Some(Box::new(f));
    st.open_hosts();

    // 1. Local host & privacy >= 1 reject `m` without entering edit mode.
    st.hosts_select_host(0);
    assert!(st.on_keys(b"m") && !st.hosts_view.is_editing());
    st.hosts_select_host(1);
    st.privacy = 1;
    assert!(st.on_keys(b"m") && !st.hosts_view.is_editing());
    st.privacy = 0;

    // 2. Edit `alpha` then Esc cancels without saving or closing Hosts.
    assert!(st.on_keys(b"m-new") && st.hosts_view.edit_machine == Some((1, "desk-new".into())));
    assert!(st.on_esc() && !st.hosts_view.is_editing() && st.overlay == Overlay::Hosts && st.hosts[1].machine == "desk");

    // 3. Edit `beta`: invalid TOML char keeps edit open; saving "desk" persists, preserves comments, re-clusters, pins sel_host.
    st.hosts_select_host(3);
    assert!(st.on_keys(b"mbad\"name\r") && st.hosts_view.is_editing() && st.hosts[3].machine.is_empty());
    assert!(st.on_keys(b"\x15desk\r") && !st.hosts_view.is_editing());
    assert_eq!((st.hosts[3].machine.as_str(), st.hosts_selected_idx(), st.hosts_view.sel), ("desk", Some(3), 2));
    assert_eq!(st.hosts_rows(0).iter().map(|r| r.idx).collect::<Vec<_>>(), vec![0, 1, 3, 2]);
    let saved = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(saved.contains("beta = { addr = \"100.64.0.11:7777\", machine = \"desk\" }") && saved.contains("# primary") && saved.contains("# storage"));

    // 4. Clearing machine unclusters and removes `machine` from TOML.
    assert!(st.on_keys(b"m\x15\r"));
    assert_eq!((st.hosts[3].machine.as_str(), st.hosts_selected_idx(), st.hosts_view.sel), ("", Some(3), 3));
    assert!(!std::fs::read_to_string(&cfg_path).unwrap().contains("beta = { addr = \"100.64.0.11:7777\", machine"));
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
fn dump_gather_ready_accepts_cached_live_sample_and_waits_for_priming_rates() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
    let (a, _b) = LocalStream::pair().unwrap();
    st.conn = Some(Conn::new(proto::Stream::Local(a)));
    st.info.set(b"host=testbox\nos=linux\ninterval=1\n");
    st.dir.set_all([("cpu", 10)].into_iter());

    // 1. Waiting on prefill or zero live samples -> not ready.
    st.start_prefill(None);
    st.live_n = 1;
    st.dir.vals[0] = 250;
    assert!(!App::dump_gather_ready(&st, 0), "wait until prefill finishes");
    st.prefill = None;
    assert!(App::dump_gather_ready(&st, 0), "cached rate-bearing live frame exits immediately");

    // 2. Zero live frames since gather start -> not ready.
    st.live_n = 0;
    assert!(!App::dump_gather_ready(&st, 0), "wait until at least 1 live frame arrives");

    // 3. Priming frame (cpu missing) -> wait until a rate-bearing tick arrives.
    st.live_n = 1;
    st.dir.vals[0] = crate::series::MISSING;
    assert!(!App::dump_gather_ready(&st, 0), "priming frame without cpu rates must wait");
    st.live_n = 2;
    st.dir.vals[0] = 310;
    assert!(App::dump_gather_ready(&st, 0), "second frame with rates satisfies gather");

    // 4. Synthetic daemon with no `cpu` series exits on the first live frame.
    st.dir.set_all([("custom.val", 10)].into_iter());
    st.dir.vals[0] = 420;
    st.live_n = 1;
    assert!(App::dump_gather_ready(&st, 0));
}
