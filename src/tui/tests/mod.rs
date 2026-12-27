use super::*;
#[cfg(feature = "storage")]
use btop::tests::screen_has;
use btop::tests::{fake_panels, fake_state};

mod fleet_solo;
mod hosts;
mod keys_mouse;
#[cfg(feature = "storage")]
mod storage;

#[cfg(feature = "storage")]
use fleet_solo::privacy_state;
#[cfg(feature = "storage")]
use storage::storage_cfg;

#[test]
fn typed_bytes_become_characters() {
    let mut t = fmt::Typed::default();
    let got: String = "aé€😀ü".bytes().filter_map(|b| t.push(b)).collect();
    assert_eq!(got, "aé€😀ü");
    // broken sequences and control bytes are dropped, what follows is not
    let got: String = b"\xe2\x82x\xffy\x80\x01z\xc2\x85!".iter().filter_map(|&b| t.push(b)).collect();
    assert_eq!(got, "xyz!");
}

/// Regressions (hostile-daemon `extremes`): `boot=-1e300` overflowed the
/// uptime subtraction; `d.u`, `n.rx`, `n.tx` and `fs.size` sliced past
/// their ends; a result frame near i64::MAX overflowed the zoom end.
#[test]
fn hostile_names_and_info_draw_without_panicking() {
    let cfg = Config::default();
    for boot in ["-1e300", "1e300", "-9223372036854775808", "nan"] {
        let mut st = btop::tests::fake_state(&cfg, false);
        for name in ["n.rx", "n.tx", "d.u", "fs.size", "n.rxtot", "fs..size", "d..u"] {
            st.dir.set(name, 1, 50);
        }
        st.tracks.sync(&st.dir.names);
        st.info.set(format!("host=x\nos=linux\ncpu=C\nboot={boot}\ngpu.=x\nif.=ether\nif.n=ether\n").as_bytes());
        let mut s = Screen::default();
        for (w, h) in [(160, 50), (80, 24), (40, 12)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "clipped for boot={boot} at {w}x{h}");
        }
    }

    // A result frame near i64::MAX must saturate z.end instead of overflowing.
    let mut st = btop::tests::fake_state(&cfg, false);
    st.mode = Mode::H1;
    let qr = proto::QueryResult {
        start: i64::MAX - 10,
        step: 60,
        nb: 10,
        tier: "1m".into(),
        series: vec![proto::SeriesResult {
            name: "cpu".into(),
            scale: 10,
            aggs: vec![proto::Agg { n: 60, sum: 300.0 * 60.0, min: 300, max: 300, secs: 60 }; 10],
        }],
    };
    let mut frame = Vec::new();
    proto::history_frame(&mut frame, &qr, None).unwrap();
    st.on_result(&frame[5..]);
    assert_eq!(st.z.end, i64::MAX);
    let mut s = Screen::default();
    s.resize(120, 32);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0, "clipped on i64::MAX zoom result frame");
}

/// Regression R4: at privacy 2 the disk rates were looked up by the
/// masked name (`d.disk1.r`) and showed 0 B.
#[test]
fn disk_rates_use_the_real_device_at_privacy_2() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.have_data = true;
    st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
    st.info.set(b"host=testbox\ncpu=Test CPU\ninterval=1\n");
    // two disks under no filesystem: each gets an I/O entry
    let names = ["cpu", "mem.used", "mem.total", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w", "d.sda.u", "d.sda.r", "d.sda.w"];
    st.dir.set_all(names.iter().map(|&n| (n, 1)));
    st.dir.vals.copy_from_slice(&[42, 4096, 16384, 30, 4096, 8192, 0, 0, 0]);
    st.interval_s = 1;
    st.push_hist();
    st.privacy = 2;
    let mut s = Screen::default();
    s.resize(160, 50);
    st.draw(&mut s);
    let all = s.frame_text();
    assert!(all.contains("disk1"), "{all}");
    assert!(!all.contains("nvme0n1"), "{all}");
    assert!(all.contains("▼4.0M ▲8.0M"), "{all}");
}

fn draw_rows(st: &mut State, w: usize, h: usize) -> Vec<String> {
    let mut s = Screen::default();
    s.resize(w, h);
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0, "clipped at {w}x{h} focus={:?}", st.focus_panel);
    s.lines()
}

fn draw_txt(st: &mut State, w: usize, h: usize) -> String {
    draw_rows(st, w, h).join("\n")
}

fn click(st: &mut State, s: &mut Screen, x: usize, y: usize) -> bool {
    let mut changed = st.on_keys(format!("\x1b[<0;{};{}M", x + 1, y + 1).as_bytes());
    changed = st.on_keys(format!("\x1b[<0;{};{}m", x + 1, y + 1).as_bytes()) || changed;
    st.draw(s);
    changed
}

fn hit_of(st: &State, a: Act) -> Option<input::Hit> {
    st.hits.items.iter().copied().find(|h| h.act == a)
}

#[test]
fn fmt_cut_keeps_what_fits_and_ends_a_cut_text_with_an_ellipsis() {
    assert_eq!(fmt_cut(10, format_args!("{} {}", "abc", 12)), "abc 12");
    assert_eq!(fmt_cut(10, format_args!("0123456789")), "0123456789"); // exactly full
    assert_eq!(fmt_cut(10, format_args!("0123456789a")), "0123456\u{2026}");
    // never inside a character: "é" (2 bytes) would straddle byte 7
    assert_eq!(fmt_cut(10, format_args!("abcdef{}", "ééé")), "abcdef\u{2026}");
    assert_eq!(fmt_cut(10, format_args!("€€€€")), "€€\u{2026}");
    assert_eq!(fmt_cut(2, format_args!("abc")), "a");
}

/// Test helper: attach a synthetic daemon socket pair to `st` for the current
/// `host_i`, returning the daemon end of the pipe and the prefill `since`
/// watermark from `switch_state()`.
fn attach_host_pipe(st: &mut State) -> (Conn, Option<i64>) {
    use crate::proto::{Conn, Stream};
    st.conn = None;
    let since = st.switch_state();
    let (client, server) = LocalStream::pair().unwrap();
    let cn = Conn::new(Stream::Local(client));
    let peer = Conn::new(Stream::Local(server));
    st.connected(cn, false);
    st.start_prefill(since);
    (peer, since)
}

/// Write `INFO`, `DIRECTORY`, and optionally `LIVE` from a synthetic daemon
/// peer, then drain them into `st`.
fn send_host_greeting(st: &mut State, peer: &mut Conn, host: &str, live_cpu_tenths: Option<i32>, t_s: i64) {
    let mut w = Vec::new();
    let at = proto::begin(&mut w, resp::INFO);
    w.extend_from_slice(format!("host={host}\nos=linux\ninterval=1\n").as_bytes());
    proto::end(&mut w, at);
    let at = proto::begin(&mut w, resp::DIRECTORY);
    w.extend_from_slice(&1u32.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    proto::str16(&mut w, "cpu");
    w.extend_from_slice(&10u32.to_le_bytes());
    proto::str16(&mut w, "c.0");
    w.extend_from_slice(&10u32.to_le_bytes());
    proto::end(&mut w, at);
    if let Some(cpu) = live_cpu_tenths {
        proto::live_frame(&mut w, t_s * 1000, [cpu, cpu].into_iter());
    }
    peer.send(&w).unwrap();
    let cn = st.conn.as_mut().unwrap();
    assert!(matches!(cn.fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
}

/// Read the next `req::QUERY` sent by `st` on `peer` (skipping `INFO`/`SUBSCRIBE`).
fn recv_query(peer: &mut Conn) -> Option<(i64, i64, u32)> {
    let mut p = Vec::new();
    loop {
        if let Ok(Some(ty)) = peer.poll_frame_into(&mut p) {
            if ty == proto::req::QUERY {
                let q = proto::decode_query(&p).unwrap();
                return Some((q.start, q.stop, q.step));
            }
            continue;
        }
        match peer.fill(proto::ms(50)) {
            Ok(Fill::Ready) => continue,
            _ => return None,
        }
    }
}

/// Build and send a `COMPACT` history answer covering `[start, stop)` with `step`
/// where `cpu` and `c.0` carry `cpu_tenths` (scale 10).
fn send_history(st: &mut State, peer: &mut Conn, start: i64, stop: i64, step: u32, cpu_tenths: i64) {
    let mut res = proto::QueryResult::new(&["cpu", "c.0"], start, stop, step, "raw");
    for sr in &mut res.series {
        sr.scale = 10;
        for agg in &mut sr.aggs {
            agg.add_raw(cpu_tenths);
        }
    }
    let mut w = Vec::new();
    proto::history_frame(&mut w, &res, None).unwrap();
    peer.send(&w).unwrap();
    let cn = st.conn.as_mut().unwrap();
    assert!(matches!(cn.fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
}

/// TUI-12: every view, densely across small widths/heights (1..=24) and
/// around every layout breakpoint, plus strided across large sizes up to
/// 260×80: no panic, and nothing drawn outside the screen.
#[cfg(feature = "storage")]
#[test]
fn every_view_draws_inside_the_screen_at_every_width_and_height() {
    let (_dir, cfg) = storage_cfg("tui-sweep");
    let mut seen = std::collections::HashSet::new();
    let mut sizes = Vec::new();
    let mut push = |w: usize, h: usize| {
        if seen.insert((w, h)) {
            sizes.push((w, h));
        }
    };
    // Dense 1-by-1 coverage for small widths (1..=24) and layout breakpoints ±1,
    // plus strided coverage across wide widths up to 260.
    let mut widths: Vec<usize> = (1..=24).collect();
    for b in [28usize, 34, 40, 48, 56, 64, 70, 72, 80, 90, 100, 110, 120, 150, 160, 200, 260] {
        widths.extend([b.saturating_sub(1), b, (b + 1).min(260)]);
    }
    widths.extend((25..=260).step_by(8));
    widths.sort_unstable();
    widths.dedup();
    for w in widths {
        for h in [(w * 37) % 80 + 1, (w * 11 + 23) % 80 + 1] {
            push(w, h);
        }
    }
    // Dense 1-by-1 coverage for small heights (1..=24) and strided up to 80.
    let mut heights: Vec<usize> = (1..=24).collect();
    heights.extend((25..=80).step_by(4));
    heights.push(80);
    heights.sort_unstable();
    heights.dedup();
    for h in heights {
        for w in [(h * 97) % 260 + 1, (h * 41 + 60) % 260 + 1] {
            push(w, h);
        }
    }
    // Small (w, h) pairs where cramped overlays/widgets are most likely to clip.
    for h in 1..=10 {
        for w in (1..=24).step_by(2) {
            push(w + h % 2, h);
        }
    }
    let fleet = |st: &mut State, keys: &[u8]| {
        let mut f = fleet::Fleet::new(&st.hosts);
        for i in 0..7 {
            fleet::tests::seed_hover_host(&mut f, i, if i % 2 == 0 { b'g' } else { b'n' }, 1, sys::now(), 35.0, 12.0);
        }
        st.fleet = Some(Box::new(f));
        st.view = View::Fleet;
        st.on_keys(keys);
    };
    type Setup<'a> = &'a dyn Fn(&mut State);
    let views: &[(&str, Setup)] = &[
        ("host", &|_| {}),
        ("host, a process picked", &|st| {
            st.pv.selected_pid = Some(2002);
            st.pv.detail = true;
        }),
        ("groups", &|st| {
            st.on_keys(b"G");
        }),
        ("tree", &|st| {
            st.on_keys(b"t");
        }),
        ("zoomed", &|st| {
            (st.mode, st.offset) = (Mode::D1, 7200);
            (st.z.n, st.z.start, st.z.end) = (200, sys::now() - 93600, sys::now() - 7200);
            st.hover = Some(GraphHover { kind: GraphKind::Cpu, col: 3 });
        }),
        ("go to", &|st| st.goto = Some("2026-12-01".into())),
        ("ports", &|st| {
            st.view = View::Ports;
            st.ports.on_ports(super::fixtures::GPU_PORTS.as_bytes());
        }),
        ("fleet cards", &|st| fleet(st, b"v")),
        ("fleet by size", &|st| fleet(st, b"\x1b[B")),
        ("fleet periods", &|st| fleet(st, b"e")),
        ("help", &|st| st.overlay = Overlay::Help),
        ("help over the fleet", &|st| {
            fleet(st, b"");
            st.overlay = Overlay::Help;
        }),
        ("storage", &|st| st.open_storage()),
        ("menu", &|st| st.overlay = Overlay::Menu),
        #[cfg(unix)]
        ("process", &|st| {
            st.privacy = 0;
            st.proc_page = procpage::View::open(std::process::id() as i32, "a rather long process name").ok();
            st.overlay = Overlay::Proc;
        }),
    ];
    let mut bad = Vec::new();
    for (name, setup) in views {
        let mut st = privacy_state(&cfg);
        for i in 1..9 {
            st.hosts.push(Host { name: format!("h{i}"), addr: "/nonexistent-h".into(), ..Default::default() });
        }
        setup(&mut st);
        let mut s = Screen::default();
        for &(w, h) in &sizes {
            s.resize(w, h);
            s.clipped = 0;
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.draw(&mut s)));
            if r.is_err() || s.clipped > 0 || s.h != h {
                bad.push(format!("{name} {w}x{h}: {}", if r.is_err() { "panic".into() } else { format!("{} cells outside", s.clipped) }));
                if r.is_err() {
                    s = Screen::default();
                }
            }
        }
    }
    assert!(bad.is_empty(), "{} of them: {:#?}", bad.len(), &bad[..bad.len().min(60)]);
}
