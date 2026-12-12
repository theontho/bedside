use super::*;
use crate::textfmt::human;

#[cfg(target_os = "macos")]
#[test]
fn os_dark_reads_what_defaults_prints() {
    let out = std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleInterfaceStyle"]).stderr(std::process::Stdio::null()).output().unwrap();
    let dark = out.status.success() && String::from_utf8_lossy(&out.stdout).trim().eq_ignore_ascii_case("dark");
    assert_eq!(os_dark(), Some(dark));
}

#[test]
fn formatting_helpers() {
    assert_eq!(&*human(660.0, ""), "660B");
    assert_eq!(&*human(7.1 * 1024.0 * 1024.0 * 1024.0, ""), "7.1G");
    assert_eq!(&*human(512.0 * 1048576.0, "/s"), "512M/s");
    assert_eq!(&*watts_str(4.25), "4.2W");
    assert_eq!(&*watts_str(142.0), "142W");
    let s = sf!(4, "héllo");
    assert_eq!(&*s, "hél");
    assert_eq!(Mode::Live.step(-1), Mode::Live);
    assert_eq!(Mode::H1.step(1), Mode::D1);
}

#[test]
fn hist_ring_pads_left() {
    let mut h = Hist::default();
    h.push(Some(1.0));
    h.push(None);
    h.push(Some(3.0));
    assert_eq!(h.at(5, 0), None);
    assert_eq!(h.at(5, 2), Some(1.0));
    assert_eq!(h.at(5, 3), None);
    assert_eq!(h.at(5, 4), Some(3.0));
    assert_eq!(h.max(5), 3.0);
    assert_eq!(ZSrc(&[1.0, f32::NAN, 2.0]).at(4, 3), Some(2.0));
}

#[test]
fn keys_zoom_direction() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "local".into(), addr: String::new(), token: String::new(), ..Default::default() });
    st.on_keys(b"-");
    assert_eq!(st.mode, Mode::H1);
    st.on_keys(b"--+");
    assert_eq!(st.mode, Mode::D1);
    st.on_keys(b"\x1b[D");
    assert_eq!(st.offset, 43200);
    st.on_keys(b"g");
    assert_eq!((st.mode, st.offset), (Mode::Live, 0));
    st.on_keys(b"r");
    assert!(st.want_connect);
}

/// `S` in the `?` overlay opens the storage page: it draws inside the
/// screen at every size; on the local host a change is written into the
/// config file (nothing else in it changes); remote hosts are read-only.
#[test]
fn storage_page_too_small_says_so_and_still_closes() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    for (w, h) in [(23, 30), (80, 7), (20, 6), (12, 1)] {
        st.open_storage();
        s.resize(w, h);
        st.draw(&mut s);
        assert!(screen_has(&s, "storage: too"), "{w}x{h}");
        assert_eq!(s.clipped, 0, "{w}x{h}");
        assert!(st.on_keys(b"q") && !st.show_storage);
        st.draw(&mut s);
        assert!(!screen_has(&s, "storage: too"), "{w}x{h}");
    }
}

#[test]
fn storage_page_edits_the_local_config_and_stays_inside() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut info = st.info.as_str().to_string();
    info.push_str("store.raw=9646899,2306867,2592000,,102\nstore.1m=2306867,207564,63072000,,31\nstore.15m=239718,6553,315360000,,6\nstore.jobs=223129,42803,15552000,,5\nstore.total=12416613,2563787,,,144\n");
    st.info.set(info.as_bytes());
    let dir = crate::store::TmpDir::new("tui-storage");
    let file = dir.0.join("config.toml");
    std::fs::write(&file, "# mine\nstyle = \"btop\"\n[retention]\nraw = 30   # a month\n").unwrap();
    st.persist_cfg = Some(file.clone());
    assert!(st.on_keys(b"?S"));
    assert!(st.show_storage && !st.show_help);
    let mut s = Screen::default();
    let sizes = [(24, 8), (30, 10), (38, 12), (45, 49), (60, 20), (70, 9), (80, 24), (120, 40), (200, 60)];
    // the page adds no write outside the screen to what the view below makes
    let inside = |st: &mut State, s: &mut Screen, what: &str| {
        for (w, h) in sizes {
            s.resize(w, h);
            st.show_storage = false;
            s.clear();
            s.clipped = 0;
            st.draw(s);
            let below = s.clipped;
            st.show_storage = true;
            s.clear();
            s.clipped = 0;
            st.draw(s);
            assert_eq!(s.clipped, below, "{what} {w}x{h}");
        }
    };
    inside(&mut st, &mut s, "local");
    s.resize(100, 30);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "storage") && screen_has(&s, "9.2 MiB") && screen_has(&s, "‹30 d›"), "local, raw retention selected");
    assert!(st.hits.has(Act::StorageRow(1)));
    // raw retention 30 -> 60 d, raw budget off -> 10 MiB -> 25 MiB
    assert!(st.on_keys(b"+j++"));
    assert!(st.storage.dirty());
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "60 d*") && screen_has(&s, "unsaved"));
    assert!(st.on_keys(b"\r"));
    assert!(!st.storage.dirty() && st.storage.msg.starts_with("saved to"), "{}", st.storage.msg);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "# mine\nstyle = \"btop\"\n[retention]\nraw = 60   # a month\n\n[budget]\nraw = \"25M\"\n");
    // tap: select the total budget, tap again to step it
    assert!(st.act(Act::StorageRow(8)));
    assert_eq!(st.storage.sel, 8);
    assert!(st.act(Act::StorageRow(8)));
    assert_eq!(st.storage.edit.unwrap().budgets.total, Some(10 << 20));
    assert!(st.on_keys(b"q") && !st.show_storage);
    // a remote host: read-only, nothing written
    st.hosts.push(Host { name: "nas".into(), addr: "192.0.2.9:7777".into(), token: String::new(), ..Default::default() });
    st.host_i = 1;
    let before = std::fs::read_to_string(&file).unwrap();
    assert!(st.on_keys(b"?S"));
    assert!(st.storage.edit.is_none());
    assert!(st.on_keys(b"+\r"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    inside(&mut st, &mut s, "remote");
    s.resize(100, 30);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "read-only") && !screen_has(&s, "‹"));
    // a host whose daemon sends no storage figures says so
    st.info.set(b"host=nas\n");
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "does not report storage"));
}

/// A live-only daemon (built without storage) has no storage settings: the
/// page says it keeps its history in memory, on the local host and on a
/// remote one, and nothing can be changed or saved, even when its info
/// arrives after the page opened.
#[test]
fn storage_page_of_a_live_only_daemon_is_read_only() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let dir = crate::store::TmpDir::new("tui-storage-live");
    let file = dir.0.join("config.toml");
    std::fs::write(&file, "[retention]\nraw = 30\n").unwrap();
    st.persist_cfg = Some(file.clone());
    let live = format!("{}storage=memory\nhistory=3600\n", st.info.as_str());
    let mut s = Screen::default();
    s.resize(100, 30);
    for remote in [false, true] {
        if remote {
            st.hosts.push(Host { name: "nas".into(), addr: "192.0.2.9:7777".into(), token: String::new(), ..Default::default() });
            st.host_i = 1;
        }
        for late in [false, true] {
            st.info.set(if late { b"host=x\n" } else { live.as_bytes() });
            assert!(st.on_keys(b"?S") && st.show_storage);
            st.info.set(live.as_bytes());
            s.clear();
            st.draw(&mut s);
            assert!(screen_has(&s, "memory only: this daemon keeps the last 60 min"), "remote={remote} late={late}");
            assert!(st.storage.edit.is_none() && !screen_has(&s, "‹"));
            assert!(st.on_keys(b"+j+\r"));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "[retention]\nraw = 30\n");
            assert!(st.hits.has(Act::Key(b'q')));
            assert!(st.on_keys(b"q") && !st.show_storage);
        }
    }
}

/// Regressions (hostile-daemon `extremes`): `boot=-1e300` overflowed the
/// uptime subtraction; `d.u`, `n.rx`, `n.tx` and `fs.size` sliced past
/// their ends; a result frame near i64::MAX overflowed the zoom end.
#[test]
fn hostile_names_and_info_draw_without_panicking() {
    let cfg = Config::default();
    for boot in ["-1e300", "1e300", "-9223372036854775808", "nan"] {
        let mut st = btop::tests::fake_state(&cfg, false);
        let mut names: Vec<String> = st.dir.names.clone();
        names.extend(["n.rx", "n.tx", "d.u", "fs.size", "n.rxtot", "fs..size", "d..u"].map(String::from));
        st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
        for v in st.dir.vals.iter_mut() {
            *v = 50;
        }
        st.tracks.sync(&st.dir.names);
        st.info.set(format!("host=x\nos=linux\ncpu=C\nboot={boot}\ngpu.=x\nif.=ether\nif.n=ether\n").as_bytes());
        let mut s = Screen::default();
        for (w, h) in [(160, 50), (80, 24), (40, 12)] {
            s.resize(w, h);
            s.clear();
            st.draw(&mut s);
        }
    }
}

/// An AMD GPU's temperature: the SoC sensor `t.agpu` when the host has one,
/// else the GPU's own `.t`.
#[test]
fn amd_gpu_temperature_falls_back_to_its_own_sensor() {
    let cfg = Config::default();
    for (agpu, want) in [(None, "61°C"), (Some(55), "55°C")] {
        let mut st = State::new(&cfg);
        st.have_data = true;
        st.hosts.push(Host { name: "local".into(), addr: String::new(), token: String::new(), ..Default::default() });
        st.info.set(b"host=testbox\ncpu=Test CPU\ngpu.a0=Test APU\ninterval=1\n");
        let mut names = vec!["cpu", "mem.used", "mem.total", "a0.u", "a0.t"];
        let mut vals = vec![42, 4096, 16384, 30, 61];
        if let Some(t) = agpu {
            names.push("t.agpu");
            vals.push(t);
        }
        st.dir.set_all(names.iter().map(|&n| (n, 1)));
        st.dir.vals.copy_from_slice(&vals);
        st.interval_s = 1;
        st.push_hist();
        let mut s = Screen::default();
        s.resize(160, 50);
        st.draw(&mut s);
        let all = (0..50).map(|y| screen_row(&s, y)).collect::<Vec<_>>().join("\n");
        assert!(all.contains(want), "{agpu:?}: {all}");
    }
}

/// Regression R4: at privacy 2 the disk rates were looked up by the
/// masked name (`d.disk1.r`) and showed 0 B.
#[test]
fn disk_rates_use_the_real_device_at_privacy_2() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.have_data = true;
    st.hosts.push(Host { name: "local".into(), addr: String::new(), token: String::new(), ..Default::default() });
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
    let all = (0..50).map(|y| s.back[y * 160..(y + 1) * 160].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n");
    assert!(all.contains("disk1"), "{all}");
    assert!(!all.contains("nvme0n1"), "{all}");
    assert!(all.contains("▼4.0M ▲8.0M"), "{all}");
}

use btop::tests::{fake_panels, fake_state, screen_has};

fn screen_row(s: &Screen, y: usize) -> String {
    s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect()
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
fn escape_sequences_are_parsed_whole() {
    use input::parse_key;
    assert!(matches!(parse_key(b"\x1bOQ").0, Key::Ss3(b'Q')));
    assert_eq!(parse_key(b"\x1bOQq").1, 3);
    let (k, n) = parse_key(b"\x1b[1;2Cx");
    assert_eq!(n, 6);
    assert!(matches!(k, Key::Csi { params: b"1;2", fin: b'C' }));
    assert_eq!(parse_key(b"\x1b[15~").1, 5);
    assert!(matches!(parse_key(b"\x1b[1;").0, Key::Incomplete));
    assert!(matches!(parse_key(b"\x1bO").0, Key::Incomplete));
    assert_eq!(parse_key(b"\x1bq").1, 2); // alt+q: not q
    assert_eq!(parse_key(b"\x1b\x1b[C").1, 1);
    assert!(matches!(parse_key(b"q").0, Key::Byte(b'q')));
}

#[test]
fn f1_f2_and_modified_arrows_are_not_read_as_their_bytes() {
    // regression: F1 (ESC O P) cycled privacy, F2 (ESC O Q) quit and
    // shift+right (ESC [ 1 ; 2 C) switched to host 2
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "two".into(), addr: "/nonexistent-2".into(), token: String::new(), ..Default::default() });
    st.hosts.push(Host { name: "five".into(), addr: "/nonexistent-5".into(), token: String::new(), ..Default::default() });
    let priv0 = st.privacy;
    for seq in [&b"\x1bOP"[..], b"\x1bOQ", b"\x1bOS", b"\x1b[1;2C", b"\x1b[1;5C", b"\x1b[15~", b"\x1b[2~", b"\x1b[1;2D"] {
        st.on_keys(seq);
        assert_eq!(st.privacy, priv0);
        assert!(!st.quit);
        assert_eq!(st.host_i, 0);
        assert_eq!(st.mode, Mode::Live);
        assert!(!st.net_sync);
    }
    // a sequence split across two reads is still one key
    st.on_keys(b"\x1b[1;");
    st.on_keys(b"2Q");
    assert!(!st.quit);
    assert_eq!(st.privacy, priv0);
    // plain arrows still work (left scrolls back), also in application mode
    st.on_keys(b"\x1b[D");
    assert_eq!(st.mode, Mode::H1);
    st.mode = Mode::Live;
    st.on_keys(b"\x1bOD");
    assert_eq!(st.mode, Mode::H1);
    st.on_keys(b"q");
    assert!(st.quit);
}

#[test]
#[cfg(unix)]
fn after_a_reconnect_the_status_says_so_until_data_arrives() {
    // regression: the status line was cleared on reconnect, so a stalled
    // daemon showed a plain "loading…"
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    // a daemon that accepts and never answers
    let path = format!("/tmp/bedside-test-stall-{}.sock", std::process::id());
    let _ = std::fs::remove_file(&path);
    let _l = std::os::unix::net::UnixListener::bind(&path).unwrap();
    st.hosts[0].addr = path.clone();
    st.loaded = Some(0);
    st.have_data = true;
    st.conn_lost("went silent");
    st.connect_host();
    assert!(st.conn.is_some());
    assert!(st.status.contains("waiting for data"), "{}", st.status);
    // the first live frame clears it
    let mut lb = [0u8; 10];
    lb[..8].copy_from_slice(&1_800_000_000i64.to_le_bytes());
    st.on_live(&lb);
    assert!(st.status.is_empty());
    // a host switch (not a retry) starts with an empty status line
    st.set_status(format_args!("x"));
    st.loaded = Some(1);
    st.connect_host();
    assert!(st.status.is_empty(), "{}", st.status);
    st.conn = None;
    let _ = std::fs::remove_file(&path);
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

#[test]
fn mac_memory_pressure_warns_from_level_2() {
    assert_eq!(mem_press_word(None), None);
    assert_eq!(mem_press_word(Some(1.0)), None);
    assert_eq!(mem_press_word(Some(2.0)), Some("warn"));
    assert_eq!(mem_press_word(Some(4.0)), Some("critical"));
    assert!(mem_press_label(None, None).is_none());
    assert!(mem_press_label(None, Some(1.0)).is_none());
    assert_eq!(mem_press_label(Some(25.0), Some(1.0)).map(|(s, w)| (s.to_string(), w)), Some(("25%".into(), false)));
    assert_eq!(mem_press_label(Some(55.0), Some(1.0)).map(|(s, w)| (s.to_string(), w)), Some(("55%".into(), true)));
    assert_eq!(mem_press_label(Some(68.0), Some(2.0)).map(|(s, w)| (s.to_string(), w)), Some(("68% warn".into(), true)));
    assert_eq!(mem_press_label(Some(91.0), Some(4.0)).map(|(s, w)| (s.to_string(), w)), Some(("91% critical".into(), true)));
    assert!(mem_press_label(None, Some(2.0)).is_none());
}

#[test]
fn a_status_message_too_long_for_its_buffer_is_cut_with_an_ellipsis() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let addr = format!("/private/var/folders/xy/{}/T/bedside-test/host-unknown/bedside.sock", "d".repeat(120));
    st.set_status(format_args!("cannot connect to {} ({}); retrying in {}s (r now)", "nope", addr, 1));
    assert!(st.status.starts_with("cannot connect to nope (/private"));
    assert!(st.status.ends_with("retrying in 1s (r now)")); // 191 bytes: fits
    let long = "€".repeat(300);
    st.set_status(format_args!("cannot connect to {long}"));
    assert!(st.status.len() <= STATUS_MAX && st.status.len() > STATUS_MAX - 6);
    assert!(st.status.ends_with("€\u{2026}"));
}

#[test]
fn scrolling_back_stops_at_the_longest_retention() {
    // regression: h / left moved the window back without bound
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.mode = Mode::Mo1;
    for _ in 0..1000 {
        st.scroll(1);
    }
    assert_eq!(st.offset, cfg.tiers.m15.retention);
    st.scroll(-1);
    assert!(st.offset < cfg.tiers.m15.retention);
    for _ in 0..1000 {
        st.scroll(-1);
    }
    assert_eq!(st.offset, 0);
}

#[test]
fn mouse_reports_sgr_and_legacy_releases_big_coordinates_split_reads() {
    use input::parse_key;
    let m = |b: &[u8]| match parse_key(b).0 {
        Key::Mouse(m) => m,
        k => panic!("{k:?}"),
    };
    // SGR press, release (final m), wheel, drag; 1-based in, 0-based out
    let (k, n) = parse_key(b"\x1b[<0;12;5Mq");
    assert_eq!(n, 10);
    assert!(matches!(k, Key::Mouse(Mouse { ev: Ev::Press, button: 0, x: 11, y: 4 })));
    assert_eq!(m(b"\x1b[<0;12;5m"), Mouse { ev: Ev::Release, button: 0, x: 11, y: 4 });
    assert_eq!(m(b"\x1b[<64;1;1M").ev, Ev::WheelUp);
    assert_eq!(m(b"\x1b[<65;1;1M").ev, Ev::WheelDown);
    assert_eq!(m(b"\x1b[<69;1;1M").ev, Ev::WheelDown); // with shift
    assert_eq!(m(b"\x1b[<32;3;8M"), Mouse { ev: Ev::Drag, button: 0, x: 2, y: 7 });
    assert_eq!(m(b"\x1b[<2;3;8m").ev, Ev::Release); // right button
    // coordinates past 223 (where legacy reports end)
    assert_eq!(m(b"\x1b[<0;300;250M"), Mouse { ev: Ev::Press, button: 0, x: 299, y: 249 });
    // malformed reports are dropped whole, never typed
    for b in [&b"\x1b[<0;1M"[..], b"\x1b[<0;1;2;3M", b"\x1b[<;1;1M", b"\x1b[<99999999999;1;1M"] {
        let (k, n) = parse_key(b);
        assert!(matches!(k, Key::Ignored));
        assert_eq!(n, b.len());
    }
    assert!(matches!(parse_key(b"\x1b[<0;12").0, Key::Incomplete));
    // legacy (X10): ESC [ M and three bytes + 32; release is button 3
    let (k, n) = parse_key(&[0x1b, b'[', b'M', 32, 32 + 10, 32 + 5, b'z']);
    assert_eq!(n, 6);
    assert!(matches!(k, Key::Mouse(Mouse { ev: Ev::Press, button: 0, x: 9, y: 4 })));
    assert_eq!(m(&[0x1b, b'[', b'M', 35, 33, 33]).ev, Ev::Release);
    assert_eq!(m(&[0x1b, b'[', b'M', 97, 33, 33]).ev, Ev::WheelDown);
    assert!(matches!(parse_key(&[0x1b, b'[', b'M', 32]).0, Key::Incomplete));
    assert!(matches!(parse_key(b"\x1b[M").0, Key::Incomplete));
}

#[test]
fn mouse_reports_never_act_as_keys_split_or_in_bursts() {
    // coordinates are digits ('1'-'9' open hosts), 'q', 'p', ...: a report
    // cut by a read or a whole burst of them must not type any of it
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "two".into(), addr: "/nonexistent-2".into(), token: String::new(), ..Default::default() });
    let priv0 = st.privacy;
    let mut s = Screen::default();
    s.resize(120, 40);
    st.draw(&mut s);
    // split anywhere inside an SGR report
    let rep = b"\x1b[<65;21;13M";
    for cut in 1..rep.len() {
        st.on_keys(&rep[..cut]);
        st.on_keys(&rep[cut..]);
        assert_eq!(st.key_pend.len(), 0);
    }
    // legacy report whose bytes are 'q', '2' and 'p'
    let leg = [0x1b, b'[', b'M', b'q', b'2', b'p'];
    for cut in 1..leg.len() {
        st.on_keys(&leg[..cut]);
        st.on_keys(&leg[cut..]);
    }
    // a burst cut by a full read right after an ESC
    let mut burst = vec![b'x'; input::READ_MAX]; // filler that does nothing
    let mut n = 0;
    while n + rep.len() <= burst.len() {
        burst[n..n + rep.len()].copy_from_slice(rep);
        n += rep.len();
    }
    *burst.last_mut().unwrap() = 0x1b;
    st.on_keys(&burst);
    assert_eq!(st.key_pend.len(), 1);
    st.on_keys(&rep[1..]);
    assert_eq!(st.key_pend.len(), 0);
    assert!(!st.quit);
    assert_eq!(st.privacy, priv0);
    assert_eq!(st.host_i, 0);
    // one typed Escape closes an overlay by itself once no sequence
    // follows (the loop wakes for it), without a second key
    st.show_help = true;
    st.on_keys(b"\x1b");
    assert!(st.show_help && !st.take_lone_esc(), "not before the join window");
    st.key_pend_ns = st.key_pend_ns.saturating_sub(2 * input::ESC_JOIN_NS);
    assert!(st.take_lone_esc());
    assert!(!st.show_help && st.key_pend.is_empty());
    // a typed ESC is dropped when the next key comes later: that key works
    st.on_keys(b"\x1b");
    assert_eq!(st.key_pend.len(), 1);
    st.key_pend_ns = st.key_pend_ns.saturating_sub(2 * input::ESC_JOIN_NS);
    st.on_keys(b"p");
    assert_eq!(st.privacy, (priv0 + 1) % 3);
    // an unfinished sequence longer than any reply is not waited for:
    // the keys after its introducer still work, nothing stays pending
    for intro in [&b"\x1b]"[..], b"\x1b[", b"\x1bO"] {
        st.show_help = false;
        let mut k = intro.to_vec();
        k.extend_from_slice(&[b'x'; input::KEY_PEND_MAX]);
        k.push(b'?');
        st.on_keys(&k);
        assert!(st.show_help && st.key_pend.is_empty(), "{intro:?}");
    }
    st.show_help = false;
}

#[test]
fn clicks_sort_tags_footer_keys_nothing_else_drags_do_not_click() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    let priv0 = st.privacy;
    let mut s = Screen::default();
    s.resize(200, 55);
    st.draw(&mut s);
    // sort tags in the process box's border: a click sorts as the key does
    let m = hit_of(&st, Act::Key(b'm')).expect("sort tag");
    assert!(m.y < s.h - 1);
    assert!(click(&mut st, &mut s, m.x + 1, m.y));
    assert_eq!(st.pv.key, crate::procs::Key::Mem);
    // footer hints: privacy, then the net sync switch
    let ph = hit_of(&st, Act::Key(b'p')).expect("privacy hint");
    assert_eq!(ph.y, s.h - 1);
    assert!(click(&mut st, &mut s, ph.x, ph.y));
    assert_eq!(st.privacy, (priv0 + 1) % 3);
    // a drag that starts on a hint is not a click
    let sync0 = st.net_sync;
    let bh = hit_of(&st, Act::Key(b's')).expect("sync hint");
    st.on_keys(b"\x1b[<0;1;1M");
    st.on_keys(format!("\x1b[<0;{};{}M\x1b[<32;{};{}M\x1b[<0;{};{}m", bh.x + 1, bh.y + 1, bh.x + 1, bh.y, bh.x + 1, bh.y + 1).as_bytes());
    assert_eq!(st.net_sync, sync0);
    // pressed on one hint, released on another: nothing
    st.on_keys(format!("\x1b[<0;{};{}M\x1b[<0;{};{}m", bh.x + 1, bh.y + 1, ph.x + 1, ph.y + 1).as_bytes());
    assert_eq!(st.net_sync, sync0);
    assert!(click(&mut st, &mut s, bh.x, bh.y));
    assert_eq!(st.net_sync, !sync0);
    // "q quits" and plain text are not click targets; right clicks do nothing
    assert!(!click(&mut st, &mut s, 0, 54));
    assert!(!st.quit);
    assert!(!click(&mut st, &mut s, 100, 27));
    let bh2 = hit_of(&st, Act::Key(b's')).expect("sync hint");
    st.on_keys(format!("\x1b[<2;{};{}M\x1b[<2;{};{}m", bh2.x + 1, bh2.y + 1, bh2.x + 1, bh2.y + 1).as_bytes());
    assert_eq!(st.net_sync, !sync0);
}

#[test]
fn fleet_a_click_on_a_card_opens_that_host_wheel_and_keys_scroll_by_rows() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    for i in 1..30 {
        st.hosts.push(Host { name: format!("h{i}"), addr: "/nonexistent-h".into(), token: String::new(), ..Default::default() });
    }
    st.fleet = Some(Box::new(fleet::Fleet::new(&st.hosts)));
    st.show_fleet = true;
    // the cards (thirty hosts would get the table by themselves)
    st.on_keys(b"v");
    let mut s = Screen::default();
    s.resize(80, 24);
    st.draw(&mut s);
    st.on_keys(b"v");
    assert_eq!(st.fleet.as_ref().unwrap().layout, fleet::table::Layout::Auto);
    st.on_keys(b"v");
    st.draw(&mut s);
    assert_eq!(st.fleet.as_ref().unwrap().layout, fleet::table::Layout::Cards);
    let f = |st: &State| -> (usize, fleet::Grid) {
        let f = st.fleet.as_ref().unwrap();
        (f.scroll, f.grid)
    };
    let (sc, g) = f(&st);
    assert!(g.scrolls());
    assert_eq!(sc, 0);
    // wheel down: one card row; ↓ one more; PgDn a page; End; Home
    st.on_keys(b"\x1b[<65;10;10M");
    assert_eq!(f(&st).0, 1);
    st.on_keys(b"\x1b[B");
    assert_eq!(f(&st).0, 2);
    st.on_keys(b"\x1b[6~");
    assert_eq!(f(&st).0, 2 + g.vis - 1);
    st.on_keys(b"\x1b[F");
    assert_eq!(f(&st).0, g.max_first());
    assert!(!st.on_keys(b"\x1b[<65;10;10M")); // at the end: nothing moves
    st.on_keys(b"\x1b[H");
    assert_eq!(f(&st).0, 0);
    // a drag up of a card row's height scrolls one row (a finger swipe)
    let rh = g.row_h(0);
    st.on_keys(format!("\x1b[<0;5;{}M\x1b[<32;5;{}M\x1b[<0;5;{}m", rh + 2, 2, 2).as_bytes());
    assert_eq!(f(&st).0, 1);
    assert!(st.show_fleet); // the drag did not open a card
    // the "▼ N more" count pages down
    st.draw(&mut s);
    let more = hit_of(&st, Act::Nav(Nav::PageDown)).expect("more count");
    assert!(click(&mut st, &mut s, more.x, more.y));
    assert_eq!(f(&st).0, 1 + g.vis - 1);
    // a click on the last card opens that host (past 9: no number key)
    st.on_keys(b"\x1b[F");
    st.draw(&mut s);
    let last = st.hosts.len() - 1;
    let card = hit_of(&st, Act::Host(last)).expect("card");
    assert!(click(&mut st, &mut s, card.x + 2, card.y + 1));
    assert!(!st.show_fleet);
    assert_eq!(st.host_i, last);
}

#[test]
fn host_view_a_narrow_window_too_short_for_every_box_scrolls_the_page() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    let mut s = Screen::default();
    // everything fits: the page does not scroll, keys behave as before
    for (w, h) in [(40, 80), (50, 100), (200, 55), (120, 40), (100, 30)] {
        s.resize(w, h);
        st.draw(&mut s);
        assert_eq!(st.vmax, 0, "{w}x{h}");
        assert!(!st.on_keys(b"\x1b[H"));
        assert!(!st.on_keys(b"\x1b[1;2B"));
    }
    // phone portrait, short: a page taller than the window (3-row touch dock at bottom)
    s.resize(60, 40);
    st.vscroll = 0;
    st.draw(&mut s);
    assert!(st.vmax > 0);
    assert_eq!(st.vpage, 37);
    let foot = screen_row(&s, 38);
    assert!(foot.contains('▼') && !foot.contains('▲'), "{foot}");
    // the wheel outside the process box scrolls the page by 3 rows
    assert!(st.on_keys(b"\x1b[<65;5;3M"));
    assert_eq!(st.vscroll, 3);
    assert!(st.on_keys(b"\x1b[<64;5;3M"));
    assert_eq!(st.vscroll, 0);
    assert!(!st.on_keys(b"\x1b[<64;5;3M")); // at the top: nothing
    // End / Home, shift+arrows, shift+PgDn
    st.on_keys(b"\x1b[F");
    assert_eq!(st.vscroll, st.vmax);
    st.draw(&mut s);
    let foot2 = screen_row(&s, 38);
    assert!(foot2.contains('▲') && !foot2.contains('▼'), "{foot2}");
    st.on_keys(b"\x1b[H");
    assert_eq!(st.vscroll, 0);
    st.on_keys(b"\x1b[1;2B");
    assert_eq!(st.vscroll, 1);
    st.on_keys(b"\x1b[6;2~");
    assert_eq!(st.vscroll, (1 + 36).min(st.vmax));
    st.on_keys(b"\x1b[H");
    st.draw(&mut s);
    // the process box is off screen: ↓ and PgDn scroll the page
    assert!(!st.procs_on_screen);
    st.on_keys(b"\x1b[B");
    assert_eq!(st.vscroll, 1);
    assert_eq!(st.pv.scroll, 0);
    // scrolled to it: the wheel over the box scrolls the list, ↓ too
    st.on_keys(b"\x1b[F");
    st.draw(&mut s);
    assert!(st.procs_on_screen);
    let pr = hit_of(&st, Act::Procs).expect("process box");
    assert!(st.on_keys(format!("\x1b[<65;{};{}M", pr.x + 3, pr.y + 2).as_bytes()));
    assert_eq!(st.pv.scroll, 3);
    assert_eq!(st.vscroll, st.vmax);
    st.on_keys(b"\x1b[B");
    assert_eq!(st.pv.scroll, 4);
    // at the top of the list, ↑ goes on to the page
    st.on_keys(b"\x1b[A\x1b[A\x1b[A\x1b[A");
    assert_eq!(st.pv.scroll, 0);
    assert_eq!(st.vscroll, st.vmax);
    st.on_keys(b"\x1b[A");
    assert_eq!(st.vscroll, st.vmax - 1);
    // sort tags scrolled out of view are not clickable
    st.on_keys(b"\x1b[H");
    st.draw(&mut s);
    assert!(hit_of(&st, Act::Key(b'm')).is_none());
    assert!(screen_has(&s, "cpu"));
}

#[test]
#[cfg(unix)]
fn signal_menu_and_renice_act_on_a_local_child_after_confirmation() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    st.pv.want_procs = true;
    assert!(st.is_local_host());
    let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id() as i32;
    st.pv.selected_pid = Some(pid);
    // renice: X, +, then y
    st.on_keys(b"X");
    assert_eq!(st.pv.sig_menu, Some(pid));
    st.on_keys(b"+");
    assert_eq!(st.pv.sig_menu, None);
    assert_eq!(st.pv.kill_confirm, Some((pid, crate::procs::PAction::Renice(crate::procs::RENICE_STEP))));
    let n0 = crate::procs::nice_of(pid).unwrap();
    st.on_keys(b"y");
    assert_eq!(crate::procs::nice_of(pid), Some((n0 + crate::procs::RENICE_STEP).min(19)));
    // any key but y cancels; Esc closes the menu
    st.on_keys(b"X2n");
    assert!(st.pv.kill_confirm.is_none() && st.pv.sig_menu.is_none());
    st.on_keys(b"X");
    assert!(st.pv.on_esc());
    assert!(st.pv.sig_menu.is_none());
    assert!(child.try_wait().unwrap().is_none(), "nothing was sent without y");
    // SIGKILL: X, 2, y
    st.on_keys(b"X2");
    assert_eq!(st.pv.kill_confirm, Some((pid, crate::procs::PAction::Signal(crate::procs::sig::SIGKILL, "KILL"))));
    st.on_keys(b"y");
    let status = child.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(st.status.contains("SIGKILL"), "{}", st.status);
}

#[test]
fn detail_card_shows_totals_inspector_and_prompts() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();
    s.resize(200, 55);
    st.draw(&mut s);
    let me = std::process::id() as i32;
    st.pv.rows[0].pid = me;
    st.pv.rows[0].time = Some(83.5);
    st.pv.selected_pid = Some(me);
    st.pv.detail = true;
    st.draw(&mut s);
    let dump = |s: &Screen| (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n");
    assert!(screen_has(&s, "TIME+ 1:23.50"), "{}", dump(&s));
    assert!(screen_has(&s, if sys::IS_WINDOWS { " handles" } else { "fds (" }), "{}", dump(&s));
    assert!(hit_of(&st, Act::Key(b'X')).is_some());
    st.on_keys(b"X");
    st.draw(&mut s);
    assert!(screen_has(&s, if sys::IS_WINDOWS { "1end 2suspend" } else { "1term 2kill" }));
    let k2 = hit_of(&st, Act::Key(b'2')).expect("menu entry hit");
    assert!(click(&mut st, &mut s, k2.x, k2.y));
    assert!(screen_has(&s, if sys::IS_WINDOWS { "suspend " } else { "SIGKILL" }));
    assert!(hit_of(&st, Act::Key(b'y')).is_some());
    let n = hit_of(&st, Act::Key(b'n')).expect("cancel hit");
    assert!(click(&mut st, &mut s, n.x, n.y));
    assert!(st.pv.kill_confirm.is_none());
    // a remote host: no inspector, no signal hit
    st.hosts[0].addr = "gpu-box:7777".into();
    st.draw(&mut s);
    assert!(screen_has(&s, "local host only"));
    assert!(hit_of(&st, Act::Key(b'X')).is_none());
}

#[test]
fn signals_are_refused_on_remote_hosts_and_per_core_toggles() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    st.pv.want_procs = true;
    st.hosts[0].addr = "gpu-box:7777".into();
    assert!(!st.is_local_host());
    st.pv.selected_pid = Some(1001);
    st.on_keys(b"X");
    assert!(st.pv.sig_menu.is_none());
    st.on_keys(b"K");
    assert!(st.pv.kill_confirm.is_none());
    assert!(st.status.contains("local-host only"));
    let o0 = *st.look.opts();
    st.on_keys(b"C");
    assert_eq!(st.look.opts().proc_per_core, !o0.proc_per_core);
    st.on_keys(b"C");
    assert_eq!(st.look.opts().proc_per_core, o0.proc_per_core);
}

/// Regression: on a phone-sized screen (16-63 columns, 16 rows or more)
/// the touch dock covered the fleet table's last two rows and the period
/// view's last host and totals, even scrolled to the end.
#[test]
fn fleet_table_and_period_view_keep_their_last_rows_above_the_touch_dock() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    for i in 1..30 {
        st.hosts.push(Host { name: format!("h{i}"), addr: "/nonexistent-h".into(), token: String::new(), ..Default::default() });
    }
    st.fleet = Some(Box::new(fleet::Fleet::new(&st.hosts)));
    st.show_fleet = true;
    let mut s = Screen::default();
    for (w, h) in [(40, 20), (63, 16), (20, 30)] {
        s.resize(w, h);
        st.fleet.as_mut().unwrap().period_on = false;
        st.draw(&mut s);
        assert!(st.fleet.as_ref().unwrap().table_on);
        st.on_keys(b"\x1b[F"); // End
        st.draw(&mut s);
        let rows: Vec<String> = (0..h).map(|y| screen_row(&s, y)).collect();
        let all = rows.join("\n");
        let last = rows.iter().position(|r| r.contains("h29")).unwrap_or_else(|| panic!("{w}x{h}: last host hidden\n{all}"));
        assert!(last < h - 4, "{w}x{h}\n{all}");
        // the period view: the last host and the totals above the dock
        st.on_keys(b"e");
        st.draw(&mut s);
        st.on_keys(b"\x1b[F");
        st.draw(&mut s);
        let rows: Vec<String> = (0..h).map(|y| screen_row(&s, y)).collect();
        let all = rows.join("\n");
        let last = rows.iter().position(|r| r.contains("h29")).unwrap_or_else(|| panic!("{w}x{h}: last host hidden\n{all}"));
        let tot = rows.iter().position(|r| r.contains("Σ 30")).unwrap_or_else(|| panic!("{w}x{h}: totals hidden\n{all}"));
        assert!(last < tot && tot < h - 4, "{w}x{h}\n{all}");
        st.on_keys(b"e");
    }
}

#[test]
fn a_found_host_without_a_token_is_not_connected_from_the_host_view() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "local".into(), addr: "/nonexistent".into(), token: String::new(), ..Default::default() });
    // the fleet hands over a found host without a token, then the same
    // one with its token
    let h = Host { name: "pi".into(), addr: "192.0.2.40:7777".into(), token: String::new(), ..Default::default() };
    st.take_found(vec![(1, h.clone(), true), (5, h.clone(), false)]);
    assert_eq!((st.hosts.len(), st.no_token.as_slice()), (2, &[1][..]), "a number past the end is dropped");
    st.host_i = 1;
    st.connect_host();
    assert!(st.conn.is_none() && st.auth_err.as_deref().is_some_and(|e| e.contains("no token")), "{:?}", st.auth_err);
    st.take_found(vec![(1, Host { token: "file:/k/pi".into(), ..h }, false)]);
    assert!(st.no_token.is_empty() && st.hosts[1].token == "file:/k/pi");
}
