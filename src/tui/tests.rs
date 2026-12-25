use super::*;
use crate::storageplan::{NO_LIMIT, Total};
use crate::textfmt::human_in;

#[cfg(target_os = "macos")]
#[test]
fn os_dark_reads_what_defaults_prints() {
    let out = std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleInterfaceStyle"]).stderr(std::process::Stdio::null()).output().unwrap();
    let dark = out.status.success() && String::from_utf8_lossy(&out.stdout).trim().eq_ignore_ascii_case("dark");
    assert_eq!(os_dark(), Some(dark));
}

#[test]
fn formatting_helpers() {
    assert_eq!(&*human_in(false, 660.0, ""), "660B");
    assert_eq!(&*human_in(false, 7.1 * 1024.0 * 1024.0 * 1024.0, ""), "7.1G");
    assert_eq!(&*human_in(false, 512.0 * 1048576.0, "/s"), "512M/s");
    assert_eq!(&*watts_str(4.25), "4.2W");
    assert_eq!(&*watts_str(142.0), "142W");
    assert_eq!(&*live_span_str(500), "<1s");
    assert_eq!(&*live_span_str(999), "<1s");
    assert_eq!(&*live_span_str(1_000), "1s");
    assert_eq!(&*live_span_str(22_500), "23s");
    assert_eq!(&*live_span_str(23_000), "23s");
    assert_eq!(&*live_span_str(46_000), "46s");
    assert_eq!(&*live_span_str(60_000), "1m");
    assert_eq!(&*live_span_str(75_000), "1m15s");
    assert_eq!(&*live_span_str(90_000), "1m30s");
    assert_eq!(&*live_span_str(120_000), "2m");
    assert_eq!(&*live_span_str(240_000), "4m");
    assert_eq!(&*live_span_str(3_600_000), "1h");
    assert_eq!(&*live_span_str(5_400_000), "1h30m");
    assert_eq!(&*live_span_str(3_605_000), "1h5s");
    let s = sf!(4, "héllo");
    assert_eq!(&*s, "hél");
    assert_eq!(Mode::Live.step(-1), Mode::Live);
    assert_eq!(Mode::H1.step(1), Mode::D1);
}

#[test]
fn typed_bytes_become_characters() {
    let mut t = fmt::Typed::default();
    let got: String = "aé€😀ü".bytes().filter_map(|b| t.push(b)).collect();
    assert_eq!(got, "aé€😀ü");
    // broken sequences and control bytes are dropped, what follows is not
    let got: String = b"\xe2\x82x\xffy\x80\x01z\xc2\x85!".iter().filter_map(|&b| t.push(b)).collect();
    assert_eq!(got, "xyz!");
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
    st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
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

/// A config whose data directory is a scratch one (the storage page
/// measures the local host's files), with a few days of files: raw hours,
/// 1m days and 15m weeks.
fn storage_cfg(tag: &str) -> (crate::store::TmpDir, Config) {
    let dir = crate::store::TmpDir::new(tag);
    let data = dir.0.join("data");
    let now = sys::now();
    let put = |sub: &str, name: String, size: usize| {
        let d = data.join(sub);
        sys::mkdirp(&d).unwrap();
        std::fs::write(d.join(name), vec![0u8; size]).unwrap();
    };
    let hour = now - now.rem_euclid(3600);
    for h in 1..=72 {
        put("raw", crate::store::chunk_name(hour - h * 3600), 128 << 10);
    }
    let day = now - now.rem_euclid(86400);
    for d in 1..=20 {
        put("1m", crate::store::chunk_name(day - d * 86400), 300 << 10);
    }
    let week = crate::store::Tiers::default().m15.chunk_secs as i64;
    for w in 1..=4 {
        put("15m", crate::store::chunk_name(now - now.rem_euclid(week) - w * week), 150 << 10);
    }
    let cfg = Config { data_dir: data, config_path: dir.0.join("config.toml"), ..Config::default() };
    (dir, cfg)
}

/// Every visible character inside the page differs from its background.
#[cfg(feature = "storage")]
fn readable(s: &Screen) -> bool {
    s.back.iter().all(|c| c.ch == ' ' || c.st.fg.is_default() || c.st.fg != c.st.bg)
}

/// `S` in the `?` overlay opens the storage page: it draws inside the
/// screen at every size, and says so when the screen is too small.
#[test]
fn storage_page_too_small_says_so_and_still_closes() {
    let (_dir, cfg) = storage_cfg("tui-storage-small");
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    for (w, h) in [(23, 30), (80, 7), (20, 6), (12, 1)] {
        st.open_storage();
        s.resize(w, h);
        st.draw(&mut s);
        assert!(screen_has(&s, "storage: too"), "{w}x{h}");
        assert_eq!(s.clipped, 0, "{w}x{h}");
        assert!(st.on_keys(b"q") && st.overlay != Overlay::Storage);
        st.draw(&mut s);
        assert!(!screen_has(&s, "storage: too"), "{w}x{h}");
    }
}

#[cfg(all(windows, feature = "storage"))]
#[test]
fn system_pipe_without_storage_access_never_edits_a_local_file() {
    let (_dir, cfg) = storage_cfg("tui-storage-reader");
    let mut st = fake_state(&cfg, false);
    st.persist_cfg = Some(cfg.config_path.clone());
    st.hosts[0].addr = r"\\.\pipe\bedside-system".into();
    st.info.set(b"proto=4\n");
    st.open_storage();
    assert!(!st.storage.editable());
    assert!(st.storage.msg.contains("AdminRequired"));
    assert!(!cfg.config_path.exists());
}

/// Ensure `st.storage.input` reports a spacious filesystem (at least 500 GiB
/// total and 100 GiB free) so tests asserting the 512M-capped-at-256M auto plan
/// stay deterministic even when `/tmp` is a small tmpfs (e.g. 8 GiB on 16 GiB RAM).
#[cfg(feature = "storage")]
fn ensure_spacious_storage_fs(st: &mut State) {
    if let Some(input) = st.storage.input.as_mut() {
        if let Some(fs) = input.fs.as_mut() {
            fs.size = fs.size.max(500 << 30);
            fs.free = fs.free.max(100 << 30);
        }
        input.usage[3].budget = None;
        let ch = crate::storageplan::Choice::current(input);
        let st_cur = crate::storageplan::plan(input, &ch).effective();
        input.set_current(&st_cur);
        let c = crate::storageplan::Choice::current(input);
        st.storage.base = Some(c);
        st.storage.choice = Some(c);
    }
}

/// The local host (its daemon has no `storage_cfg`): the files are
/// measured here, the slider and the rows edit, Enter shows the summary,
/// Esc leaves it, `y` writes the config file (only those keys); remote
/// hosts are read-only.
#[cfg(feature = "storage")]
#[test]
fn storage_page_edits_the_local_config_and_stays_inside() {
    let (dir, cfg) = storage_cfg("tui-storage");
    let mut st = fake_state(&cfg, false);
    let file = dir.0.join("config.toml");
    std::fs::write(&file, "# mine\nstyle = \"btop\"\n[retention]\nraw = 30   # a month\n").unwrap();
    st.persist_cfg = Some(file.clone());
    assert!(st.on_keys(b"?S"));
    ensure_spacious_storage_fs(&mut st);
    assert!(st.overlay == Overlay::Storage && st.overlay != Overlay::Help && st.storage.editable());
    let mut s = Screen::default();
    let sizes = [(24, 8), (30, 10), (36, 30), (38, 12), (40, 24), (45, 49), (60, 20), (70, 9), (80, 24), (120, 40), (200, 60)];
    // the page adds no write outside the screen to what the view below
    // makes, in a dark and a light theme, and every character shows
    let inside = |st: &mut State, s: &mut Screen, what: &str| {
        for light in [false, true] {
            st.look.set_light(light);
            for (w, h) in sizes {
                s.resize(w, h);
                st.overlay = Overlay::None;
                s.clear();
                s.clipped = 0;
                st.draw(s);
                let below = s.clipped;
                st.overlay = Overlay::Storage;
                s.clear();
                s.clipped = 0;
                st.draw(s);
                assert_eq!(s.clipped, below, "{what} {w}x{h} light={light}");
                assert!(readable(s), "{what} {w}x{h} light={light}");
            }
        }
        st.look.set_light(false);
    };
    inside(&mut st, &mut s, "local");
    s.resize(100, 30);
    s.clear();
    st.draw(&mut s);
    let text = |s: &Screen| (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n");
    // raw's 30 d by hand (90M) under ★auto: it keeps them, the others share the rest
    assert!(screen_has(&s, "disk limit ‹ 256M ★auto ›") && screen_has(&s, "★ 512M recommended"), "{}", text(&s));
    assert!(screen_has(&s, "30 days") && screen_has(&s, "90 MiB") && screen_has(&s, " set "), "raw: 3 MiB a day, 30 d by hand\n{}", text(&s));
    assert!(st.hits.has(Act::StorageNotch(0)) && st.hits.has(Act::StorageNotch(NO_LIMIT)) && st.hits.has(Act::StorageRow(1)));
    // ← from auto (256M) is 128M, every row halved; a tap on a notch picks it
    let before = st.storage.plan().unwrap().rows.map(|r| r.proj);
    assert!(st.on_keys(b"\x1b[D"));
    assert_eq!(st.storage.choice.unwrap().total, Total::Size(128 << 20));
    let half = st.storage.plan().unwrap().rows.map(|r| r.proj);
    assert!((half[0] - 0.5 * before[0]).abs() <= (1 << 20) as f64, "{before:?} {half:?}");
    assert!(st.act(Act::StorageNotch(3)));
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "disk limit ‹ 64M ›") && screen_has(&s, "unsaved"), "{}", text(&s));
    // a drag along the slider from the first notch to the 1G one
    let at = |st: &State, a: Act| st.hits.items.iter().find(|h| h.act == a).map(|h| (h.x + h.w / 2 + 1, h.y + 1)).unwrap();
    let (x0, y0) = at(&st, Act::StorageNotch(0));
    let (x4, _) = at(&st, Act::StorageNotch(7));
    st.on_keys(format!("\x1b[<0;{x0};{y0}M\x1b[<32;{x4};{y0}M\x1b[<0;{x4};{y0}m").as_bytes());
    assert_eq!(st.storage.choice.unwrap().total, Total::Size(1 << 30));
    // raw back one notch further; 1m's uses one notch down: the limit is their sum
    assert!(st.on_keys(b"j+j\t-"));
    let ch = st.storage.choice.unwrap();
    assert_eq!(ch.set[..2], [true, true]);
    let p = st.storage.plan().unwrap();
    let sum: f64 = p.rows.iter().map(|r| r.proj).sum();
    assert_eq!(p.total, Some(((sum / (1 << 20) as f64).ceil() as u64) << 20));
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "(set by every minute ") && screen_has(&s, "unsaved"), "{}", text(&s));
    // Enter: the summary; Esc goes back to editing, q would discard it all
    assert!(st.on_keys(b"\r") && st.storage.confirm);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "apply to gpu-box:") && screen_has(&s, "disk limit: 256M ★auto → ") && screen_has(&s, "every minute: "), "summary\n{}", text(&s));
    assert!(st.hits.has(Act::Key(b'y')));
    assert!(st.on_esc() && !st.storage.confirm && st.overlay == Overlay::Storage);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "# mine\nstyle = \"btop\"\n[retention]\nraw = 30   # a month\n", "nothing written yet");
    // y before a frame showed the review applies nothing
    assert!(st.on_keys(b"\ry") && st.storage.confirm);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "# mine\nstyle = \"btop\"\n[retention]\nraw = 30   # a month\n");
    // too short a window for every line of it: no y
    s.resize(60, 11);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "do not fit") && !st.hits.has(Act::Key(b'y')), "short window");
    assert!(st.on_keys(b"y") && st.storage.confirm);
    s.resize(100, 30);
    s.clear();
    st.draw(&mut s);
    let shown = p.total;
    assert!(st.on_keys(b"y"));
    assert!(st.storage.msg.starts_with("saved to"), "{}", st.storage.msg);
    let out = std::fs::read_to_string(&file).unwrap();
    // every row written; the two set by hand without the mark, the limit as the sum
    assert!(out.starts_with("# mine\nstyle = \"btop\"\n[retention]\nraw = "), "{out}");
    assert!(out.contains(&format!("\ntotal = \"{}\"\n", crate::budget::fmt_size(shown.unwrap()))), "{out}");
    assert!(out.contains("\n15m = ") && out.contains("   # auto\n"), "{out}");
    // reopened from the file: as shown
    assert!(!st.storage.dirty() && st.storage.choice.unwrap().total == Total::Size(shown.unwrap()), "{out}");
    assert_eq!(st.storage.choice.unwrap().set, [true, true, false]);
    assert!(st.on_keys(b"q") && st.overlay != Overlay::Storage);
    // a remote host: read-only, nothing written
    st.hosts.push(Host { name: "nas".into(), addr: "192.0.2.9:7777".into(), ..Default::default() });
    st.host_i = 1;
    let mut info = st.info.as_str().to_string();
    info.push_str("store.raw=9646899,2306867,2592000,,102\nstore.1m=2306867,207564,63072000,,31\nstore.15m=239718,6553,315360000,,6\nstore.total=12193484,2520984,,,139\n");
    st.info.set(info.as_bytes());
    let before = std::fs::read_to_string(&file).unwrap();
    assert!(st.on_keys(b"?S"));
    assert!(!st.storage.editable());
    assert!(st.on_keys(b"+\ry"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    inside(&mut st, &mut s, "remote");
    s.resize(100, 30);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "read-only") && screen_has(&s, "bedside storage --target ") && !screen_has(&s, "‹"));
    // a host whose daemon sends no storage figures says so
    st.info.set(b"host=nas\n");
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "does not report storage"));
}

/// At phone width the page keeps the slider, the rows and their cells.
#[cfg(feature = "storage")]
#[test]
fn storage_page_on_a_phone() {
    let (_dir, cfg) = storage_cfg("tui-storage-phone");
    let mut st = fake_state(&cfg, false);
    assert!(st.on_keys(b"?S"));
    ensure_spacious_storage_fs(&mut st);
    let mut s = Screen::default();
    s.resize(40, 30);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "‹256M ★auto›") && screen_has(&s, "●") && screen_has(&s, "∞"));
    for name in ["every ", "every minute", "every 15 min"] {
        assert!(screen_has(&s, name), "{name}");
    }
    assert!(st.on_keys(b"\x1b[B\t\x1b[D"), "into every 2 s, its uses down");
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "‹16 MiB›"), "auto (21M, raw cut to its week by the 256M limit), down one");
}

/// The page opens on ★auto (the recommended 512M capped at 256M; the ★
/// on 512M), raw shortened to its week; at 8G every row is at its
/// ceiling and the limit stops there.
#[cfg(feature = "storage")]
#[test]
fn storage_page_opens_on_auto_and_the_limit_scales_the_rows() {
    let (_dir, cfg) = storage_cfg("tui-storage-auto");
    let mut st = fake_state(&cfg, false);
    assert!(st.on_keys(b"?S"));
    ensure_spacious_storage_fs(&mut st);
    let mut s = Screen::default();
    s.resize(100, 18);
    let text = |s: &Screen| (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n");
    st.draw(&mut s);
    let default = text(&s);
    assert!(screen_has(&s, "disk limit ‹ 256M ★auto ›") && screen_has(&s, "auto caps at 256M (512M recommended for "), "{default}");
    assert!(screen_has(&s, "7 days") && screen_has(&s, "a limit, not reserved") && screen_has(&s, "goes back"), "{default}");
    assert_eq!(st.storage.choice.unwrap().total, Total::Auto);
    assert!(!st.storage.dirty());
    assert!(st.hits.has(Act::StorageNotch(5)) && screen_has(&s, "256M") && screen_has(&s, "512M"));
    // to 8G: every row at its ceiling, the limit stops below it
    assert!(st.act(Act::StorageNotch(10)));
    s.clear();
    st.draw(&mut s);
    let eight = text(&s);
    assert!(screen_has(&s, "1 year") && screen_has(&s, "50 years") && screen_has(&s, "every row at its ceiling"), "{eight}");
    assert!(st.on_keys(b"\r"));
    s.clear();
    st.draw(&mut s);
    let review = text(&s);
    assert!(screen_has(&s, "goes back 7 days → 1 year;"), "{review}");
    // back, then a on the limit: ★auto again
    assert!(st.on_esc() && st.on_keys(b"a"));
    assert!(!st.storage.dirty());
}

/// A live-only daemon (built without storage) has no storage settings: the
/// page says it keeps its history in memory, on the local host and on a
/// remote one, and nothing can be changed or saved, even when its info
/// arrives after the page opened.
#[cfg(feature = "storage")]
#[test]
fn storage_page_of_a_live_only_daemon_is_read_only() {
    let (dir, cfg) = storage_cfg("tui-storage-live");
    let mut st = fake_state(&cfg, false);
    let file = dir.0.join("config.toml");
    std::fs::write(&file, "[retention]\nraw = 30\n").unwrap();
    st.persist_cfg = Some(file.clone());
    let live = format!("{}storage=memory\nhistory=3600\n", st.info.as_str());
    let mut s = Screen::default();
    s.resize(100, 30);
    for remote in [false, true] {
        if remote {
            st.hosts.push(Host { name: "nas".into(), addr: "192.0.2.9:7777".into(), ..Default::default() });
            st.host_i = 1;
        }
        for late in [false, true] {
            st.info.set(if late { b"host=x\n" } else { live.as_bytes() });
            assert!(st.on_keys(b"?S") && st.overlay == Overlay::Storage);
            st.info.set(live.as_bytes());
            s.clear();
            st.draw(&mut s);
            assert!(screen_has(&s, "memory only: this daemon keeps the last 60 min"), "remote={remote} late={late}");
            assert!(st.storage.choice.is_none() && !screen_has(&s, "‹"));
            assert!(st.on_keys(b"+j+\ry"));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "[retention]\nraw = 30\n");
            assert!(st.hits.has(Act::Key(b'q')));
            assert!(st.on_keys(b"q") && st.overlay != Overlay::Storage);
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
        st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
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
    st.hosts.push(Host { name: "two".into(), addr: "/nonexistent-2".into(), ..Default::default() });
    st.hosts.push(Host { name: "five".into(), addr: "/nonexistent-5".into(), ..Default::default() });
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
    // a daemon that answers the local opening probe and then nothing
    let path = format!("/tmp/bedside-test-stall-{}.sock", std::process::id());
    let _ = std::fs::remove_file(&path);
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
    st.hosts[0].addr = path.clone();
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
    // the window's start at the oldest data the retention keeps
    let far = cfg.tiers.m15.retention - 30 * 86400;
    assert_eq!(st.offset, far);
    st.scroll(-1);
    assert!(st.offset < far);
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
    st.hosts.push(Host { name: "two".into(), addr: "/nonexistent-2".into(), ..Default::default() });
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
    st.overlay = Overlay::Help;
    st.on_keys(b"\x1b");
    assert!(st.overlay == Overlay::Help && !st.take_lone_esc(), "not before the join window");
    st.key_pend_ns = st.key_pend_ns.saturating_sub(2 * input::ESC_JOIN_NS);
    assert!(st.take_lone_esc());
    assert!(st.overlay != Overlay::Help && st.key_pend.is_empty());
    // a typed ESC is dropped when the next key comes later: that key works
    st.on_keys(b"\x1b");
    assert_eq!(st.key_pend.len(), 1);
    st.key_pend_ns = st.key_pend_ns.saturating_sub(2 * input::ESC_JOIN_NS);
    st.on_keys(b"p");
    assert_eq!(st.privacy, (priv0 + 1) % 3);
    // an unfinished sequence longer than any reply is not waited for:
    // the keys after its introducer still work, nothing stays pending
    for intro in [&b"\x1b]"[..], b"\x1b[", b"\x1bO"] {
        st.overlay = Overlay::None;
        let mut k = intro.to_vec();
        k.extend_from_slice(&[b'x'; input::KEY_PEND_MAX]);
        k.push(b'?');
        st.on_keys(&k);
        assert!(st.overlay == Overlay::Help && st.key_pend.is_empty(), "{intro:?}");
    }
    st.overlay = Overlay::None;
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
#[cfg(feature = "net")]
fn fleet_a_click_on_a_card_opens_that_host_wheel_and_keys_scroll_by_rows() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    for i in 1..30 {
        st.hosts.push(Host { name: format!("h{i}"), addr: "/nonexistent-h".into(), ..Default::default() });
    }
    st.fleet = Some(Box::new(fleet::Fleet::new(&st.hosts)));
    st.view = View::Fleet;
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
    // wheel down: one card row, and one more; PgDn a page; End; Home
    st.on_keys(b"\x1b[<65;10;10M");
    assert_eq!(f(&st).0, 1);
    st.on_keys(b"\x1b[<65;10;10M");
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
    assert!(st.view == View::Fleet); // the drag did not open a card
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
    assert!(st.view != View::Fleet);
    assert_eq!(st.host_i, last);
    // the keyboard alone: the last host and the one before it, Enter
    st.on_keys(b"f\x1b[F");
    st.draw(&mut s);
    assert!(!st.on_keys(b"\r"), "no host picked yet");
    for _ in 0..g.vis {
        st.on_keys(b"\x1b[B");
        st.draw(&mut s);
    }
    assert!(st.view == View::Fleet && st.on_keys(b"\x1b[A\r"));
    assert!(st.view != View::Fleet);
    assert_eq!(st.host_i, last - 1);
    assert!(std::mem::take(&mut st.want_connect));
    // Esc drops the cursor, and Enter then opens nothing
    st.on_keys(b"f\x1b[B");
    assert!(st.on_esc() && !st.on_keys(b"\r") && st.view == View::Fleet);
}

/// TUI-16: `p` masks (and shows again) the host a connection's status names.
#[test]
fn privacy_masks_the_host_in_the_status_line_at_once() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() });
    st.hosts.push(Host { name: "zqbox".into(), addr: "zqaddr:1".into(), ..Default::default() });
    st.host_i = 1;
    st.have_data = true;
    type Case = (&'static str, fn(&mut State));
    let cases: [Case; 5] = [
        ("daemon is full", |st| st.connect_failed(true)),
        ("cannot connect to", |st| st.connect_failed(false)),
        ("auth failed for", |st| st.auth_failed(&bedside_client::AuthError::Rejected)),
        ("refused the connection", |st| st.auth_failed(&bedside_client::AuthError::RateLimited)),
        ("protocol 3", |st| st.wrong_version(&ConnError::Version { daemon: 3 })),
    ];
    for (what, fail) in cases {
        fail(&mut st);
        assert!(st.status.contains(what) && st.status.contains("zqbox"), "{}", st.status);
        for _ in 0..2 {
            assert!(st.on_keys(b"p"));
            assert!(st.status.contains(what) && st.status.contains("host 2") && !st.status.contains("zq"), "{}", st.status);
        }
        st.on_keys(b"p");
        assert!(st.status.contains("zqbox"), "{}", st.status);
        // made while masked, then shown
        st.on_keys(b"p");
        fail(&mut st);
        assert!(!st.status.contains("zq"), "{}", st.status);
        st.on_keys(b"pp");
        assert!(st.status.contains("zqbox"), "{}", st.status);
    }
    // a notice may name anything: gone with the next level
    st.set_status(format_args!("saved to zqfile"));
    st.on_keys(b"p");
    assert!(!st.status.contains("zqfile"), "{}", st.status);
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
    let start_ms = crate::procs::start_of(pid).unwrap();
    st.pv.rows.push(crate::procs::Row { pid, start_ms: Some(start_ms), ..Default::default() });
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
    // any other signal: X, 0, its name or number
    st.on_keys(b"X0usr1\x7f2\r");
    assert_eq!(st.pv.kill_confirm, Some((pid, crate::procs::PAction::Signal(libc::SIGUSR2, "USR2"))));
    st.on_keys(b"nX0SIGwinch\r");
    assert_eq!(st.pv.kill_confirm, Some((pid, crate::procs::PAction::Signal(libc::SIGWINCH, "WINCH"))));
    st.on_keys(b"nX015\r");
    assert_eq!(st.pv.kill_confirm, Some((pid, crate::procs::PAction::Signal(libc::SIGTERM, "TERM"))));
    st.on_keys(b"nX0nope\r");
    assert!(st.pv.kill_confirm.is_none() && st.status.contains("no signal called nope"), "{}", st.status);
    st.on_keys(b"X0q");
    assert!(st.pv.sig_edit.is_some() && !st.quit, "keys are typed, not run");
    assert!(st.pv.on_esc() && st.pv.sig_edit.is_none());
    // SIGKILL: X, 2, y
    st.on_keys(b"X2");
    assert_eq!(st.pv.kill_confirm, Some((pid, crate::procs::PAction::Signal(crate::procs::sig::SIGKILL, "KILL"))));
    st.on_keys(b"y");
    let status = child.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(st.status.contains("SIGKILL"), "{}", st.status);
}

/// A pid is acted on only while it is the process that was picked, and the
/// list it was picked from is this machine's.
#[test]
#[cfg(unix)]
fn a_signal_never_reaches_another_process_than_the_one_picked() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    st.pv.want_procs = true;
    let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id() as i32;
    let start_ms = crate::procs::start_of(pid).unwrap();
    st.pv.selected_pid = Some(pid);
    // unknown start identity on the displayed row refuses immediately
    let row_i = st.pv.rows.len();
    st.pv.rows.push(crate::procs::Row { pid, start_ms: None, ..Default::default() });
    st.on_keys(b"K");
    assert!(st.pv.kill_confirm.is_none() && st.pv.sig_menu.is_none() && st.status.contains("cannot verify"), "{}", st.status);
    st.on_keys(b"X");
    assert!(st.pv.kill_confirm.is_none() && st.pv.sig_menu.is_none() && st.status.contains("cannot verify"), "{}", st.status);
    // stale or reused PID on the displayed row refuses before opening a prompt
    st.pv.rows[row_i].start_ms = Some(start_ms - 1);
    st.on_keys(b"K");
    assert!(st.pv.kill_confirm.is_none() && st.pv.sig_menu.is_none() && st.status.contains("nothing sent"), "{}", st.status);
    st.on_keys(b"X");
    assert!(st.pv.kill_confirm.is_none() && st.pv.sig_menu.is_none() && st.status.contains("nothing sent"), "{}", st.status);
    // matching start identity opens the prompt, then a changed identity before `y` refuses
    st.pv.rows[row_i].start_ms = Some(start_ms);
    st.on_keys(b"K");
    assert!(st.pv.kill_confirm.is_some() && st.pv.prompt_start == Some(start_ms));
    st.pv.prompt_start = Some(start_ms - 1);
    st.on_keys(b"y");
    assert!(st.status.contains("nothing sent"), "{}", st.status);
    // confirming `y` without a verified `prompt_start` also refuses
    st.pv.kill_confirm = Some((pid, crate::procs::PAction::Signal(crate::procs::TERM.0, crate::procs::TERM.1)));
    st.pv.prompt_start = None;
    st.on_keys(b"y");
    assert!(st.status.contains("nothing sent"), "{}", st.status);
    // picked on a remote host, then Tab to this one and K, y in one read
    st.hosts.truncate(1);
    st.hosts[0].addr = "gpu-box:7777".into();
    st.hosts.push(Host { name: "here".into(), addr: "/nonexistent".into(), ..Default::default() });
    st.host_i = 0;
    st.pv.selected_pid = Some(pid);
    st.on_keys(b"\tKy");
    assert!(st.host_i == 1 && st.want_connect && st.pv.kill_confirm.is_none());
    st.want_connect = false;
    assert!(st.is_local_host());
    // a socket forwarded from another machine
    if let Some(me) = this_machine() {
        let info = st.info.as_str().to_string();
        st.info.set(format!("{info}machine_id={me}\n").as_bytes());
        assert!(st.is_local_host());
        st.info.set(format!("{info}machine_id=another\n").as_bytes());
        st.pv.selected_pid = Some(pid);
        st.on_keys(b"Ky");
        assert!(!st.is_local_host() && st.status.contains("local-host only"), "{}", st.status);
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(child.try_wait().unwrap().is_none(), "nothing was sent");
    child.kill().unwrap();
    child.wait().unwrap();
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
    st.pv.rows[0].start_ms = crate::procs::start_of(me);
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
    // the pid in front of the entries is no entry, whatever digit it starts
    // with: the only targets on the line are the entries themselves
    for pid in [2345, 7, 1] {
        st.pv.sig_menu = Some(pid);
        st.draw(&mut s);
        let (x, y) = (0..s.h).find_map(|y| screen_row(&s, y).find(&format!("{pid}: 1")).map(|b| (ulen(&screen_row(&s, y)[..b]), y))).expect("prompt");
        assert!(matches!(st.hits.at(x, y), None | Some(Act::Procs)), "pid {pid}: {:?}", st.hits.at(x, y));
    }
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
        st.hosts.push(Host { name: format!("h{i}"), addr: "/nonexistent-h".into(), ..Default::default() });
    }
    st.fleet = Some(Box::new(fleet::Fleet::new(&st.hosts)));
    st.view = View::Fleet;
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

/// The renders for the PR: auto, a row edit by days and by size, the
/// limit 256M → 1G → 128M, at 80 and 60 columns.
/// `BEDSIDE_PRINT_RENDERS=1` prints them.
#[cfg(feature = "storage")]
#[test]
fn storage_page_renders() {
    let (_dir, cfg) = storage_cfg("tui-storage-renders");
    let mut st = fake_state(&cfg, false);
    assert!(st.on_keys(b"?S"));
    let mut s = Screen::default();
    let text = |s: &Screen| {
        (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>().trim_end().to_string()).collect::<Vec<_>>().join("\n")
    };
    let mut out = Vec::new();
    let mut shot = |st: &mut State, s: &mut Screen, w: usize, what: &str| {
        s.resize(w, 17);
        s.clear();
        st.draw(s);
        out.push(format!("--- {what} ({w} columns)\n{}", text(s)));
    };
    shot(&mut st, &mut s, 80, "default: ★auto");
    shot(&mut st, &mut s, 60, "default: ★auto");
    assert!(st.on_keys(b"j+"));
    shot(&mut st, &mut s, 80, "every 2 s goes back one notch further (a days edit)");
    assert!(st.on_keys(b"\t+"));
    shot(&mut st, &mut s, 80, "then its uses one notch up (a size edit)");
    shot(&mut st, &mut s, 60, "then its uses one notch up (a size edit)");
    assert!(st.on_keys(b"a"));
    st.storage.select(-4);
    assert!(st.on_keys(b"a"));
    shot(&mut st, &mut s, 80, "a, then a on the limit: ★auto again");
    assert!(st.act(Act::StorageNotch(7)));
    shot(&mut st, &mut s, 80, "disk limit 256M → 1G");
    assert!(st.act(Act::StorageNotch(4)));
    shot(&mut st, &mut s, 80, "then → 128M");
    assert!(st.act(Act::StorageNotch(0)));
    shot(&mut st, &mut s, 80, "then → 8M: stops at the minimum");
    if std::env::var_os("BEDSIDE_PRINT_RENDERS").is_some() {
        println!("{}", out.join("\n\n"));
    }
}

/// A daemon of protocol 3 (its `A` starts with the mode byte): the host
/// says which side to upgrade, is not retried on its own, and the local
/// host does not fall back to sampling here.
#[test]
#[cfg(unix)]
fn a_daemon_of_another_protocol_says_to_upgrade_it() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let path = format!("/tmp/bedside-test-v3-{}.sock", std::process::id());
    let _ = std::fs::remove_file(&path);
    let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut hello = [0u8; 9];
        std::io::Read::read_exact(&mut s, &mut hello).unwrap();
        // protocol 3's answer on the local socket: mode 0, nothing more
        std::io::Write::write_all(&mut s, &[2, 0, 0, 0, b'A', 0]).unwrap();
    });
    st.hosts[0].addr = path.clone();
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
    let _ = std::fs::remove_file(&path);
}

/// Fixture data for the privacy tests: every name that identifies work
/// holds "zq" (or "/home/u"), so a frame that shows any of it is caught.
const PRIVACY_SECRETS: [&str; 2] = ["zq", "/home/u"];

/// A host with programs started from a home directory, a filesystem mounted
/// in one, a dev build's branch and a status line naming a config file in a
/// home directory.
fn privacy_state(cfg: &Config) -> State<'_> {
    use crate::proto::{Conn, Stream};
    let mut st = fake_state(cfg, false);
    fake_panels(&mut st);
    st.build = crate::sys::Build { version: "0.3.0", dev: true, label: "zqbranch-feature", bar: "zqbranch-feature - 5abd27b", time: Some(1_765_565_760) };
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}fs.zqmount=/home/u/zqmount\n").as_bytes());
    // a filesystem mounted in a home directory (its label is its last part)
    let mut names = st.dir.names.clone();
    names.extend(["fs.zqmount.size", "fs.zqmount.used"].map(String::from));
    let old = st.dir.vals.clone();
    st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
    st.dir.vals[..old.len()].copy_from_slice(&old);
    let n = st.dir.vals.len();
    st.dir.vals[n - 2] = 500_000;
    st.dir.vals[n - 1] = 120_000;
    st.tracks.sync(&st.dir.names);
    // programs: one in a home directory, one running a script from one
    let mut pb = String::from("sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=4\nwindow=2.00\n\n");
    pb.push_str("2001\tzquser\t190.5\t1048576\t0\t0\t-\t-\t1.25\t/home/u/zqproj/target/release/zqtool\t/home/u/zqproj/target/release/zqtool --zqarg=1\n");
    pb.push_str("2002\tzquser\t180.5\t1048576\t0\t0\t-\t-\t1.25\tpython3\tpython3 /home/u/zqscript.py --zqarg\n");
    // Linux names a program by its comm (the file's name alone)
    pb.push_str("2004\tzquser\t175.5\t1048576\t0\t0\t-\t-\t1.25\tzqcomm\t/home/u/zqproj2/zqcomm --x\n");
    pb.push_str("2003\troot\t170.5\t1048576\t0\t0\t-\t-\t1.25\t/usr/bin/zsh\t/usr/bin/zsh -c cd /home/u/zqrepo\n");
    st.pv.on_procs(pb.as_bytes());
    st.set_status(format_args!("saved [btop] and [theme] to /home/u/zqcfg zqb zqc/config.toml; reloaded"));
    let (a, _) = LocalStream::pair().unwrap();
    st.conn = Some(Conn::new(Stream::Local(a)));
    st
}

fn frame_text(s: &Screen) -> String {
    (0..s.h).map(|y| screen_row(s, y) + "\n").collect()
}

/// At privacy 1 and 2 no view, card, popup, footer or bar shows a program
/// path, command line, home-directory mount or path: the btop view (with
/// the process detail card and a zoom level), the ports and storage pages
/// and the `?` help, at several sizes.
#[cfg(feature = "storage")]
#[test]
fn privacy_shows_no_work_names_in_any_view() {
    let (_dir, cfg) = storage_cfg("tui-privacy");
    let mut s = Screen::default();
    for lvl in [1, 2] {
        let mut st = privacy_state(&cfg);
        st.privacy = lvl;
        // view name, setup
        type Setup = fn(&mut State);
        let views: [(&str, &str, Setup); 7] = [
            ("btop", "zqproj", |_| {}),
            ("detail card", "zqarg", |st| {
                st.pv.selected_pid = Some(2001);
                st.pv.detail = true;
            }),
            ("detail card, script", "zqscript", |st| {
                st.pv.selected_pid = Some(2002);
                st.pv.detail = true;
            }),
            ("zoom", "zqproj", |st| st.mode = Mode::D1),
            ("ports", "zqtool", |st| {
                st.view = View::Ports;
                st.ports.on_ports(
                    b"t=1\n\ntcp\t0.0.0.0\t8080\t2001\t1\t1000\t/home/u/zqproj/target/release/zqtool\t/home/u/zqproj/target/release/zqtool --zqarg=1\n",
                );
            }),
            ("storage", "zqfs", |st| {
                st.open_storage();
                if let Some(i) = st.storage.input.as_mut() {
                    i.fs = Some(crate::storageplan::Fs { mount: "/home/u/zqfs".into(), size: 2 << 40, free: 1 << 40 });
                }
                st.storage.msg = "save failed: '/home/u/zqcfg zqb/config.toml' denied".into();
            }),
            ("help", "zqbranch", |st| st.overlay = Overlay::Help),
        ];
        for (name, shown, setup) in views {
            // without privacy the view shows the name it is to hide
            let mut st = privacy_state(&cfg);
            setup(&mut st);
            s.resize(200, 55);
            st.draw(&mut s);
            assert!(frame_text(&s).contains(shown), "{name}: {shown}\n{}", frame_text(&s));
            st.privacy = lvl;
            for (w, h) in [(200, 55), (120, 40), (80, 24), (50, 30)] {
                s.resize(w, h);
                s.clear();
                st.draw(&mut s);
                let all = frame_text(&s);
                for bad in PRIVACY_SECRETS {
                    assert!(!all.to_lowercase().contains(bad), "{name} at privacy {lvl}, {w}x{h}: {bad}\n{all}");
                }
            }
        }
        // the labels show in their place
        s.resize(200, 55);
        st.draw(&mut s);
        let all = frame_text(&s);
        let want = if lvl == 1 { ["process 1", "python3"] } else { ["process 1", "process 2"] };
        assert!(want.iter().all(|w| all.contains(w)), "{all}");
        assert!(all.contains(if lvl == 1 { "fs 1" } else { "disk" }), "{all}");
    }
}

/// `b` opens the ports view (Esc clears its filter, then goes back), and
/// the process detail card lists the selected process's ports.
#[test]
fn ports_view_and_detail_card_ports_keys() {
    use super::fixtures;
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();
    s.resize(120, 40);
    st.ports.on_ports(fixtures::GPU_PORTS.as_bytes());
    st.on_keys(b"b");
    assert!(st.view == View::Ports && st.want_ports());
    st.draw(&mut s);
    assert!(frame_text(&s).starts_with("gpu-box · ports · 80 listening"), "{}", frame_text(&s));
    assert!(hit_of(&st, Act::Key(b'b')).is_some(), "the footer's b back");
    // the filter takes every key, also the view's own and the global ones
    st.on_keys(b"/termshare");
    assert!(st.view == View::Ports && st.ports.filter == "termshare");
    st.draw(&mut s);
    assert!(frame_text(&s).starts_with("gpu-box · ports · 24 of 80"), "{}", frame_text(&s));
    assert!(st.on_esc());
    assert!(st.view == View::Ports && st.ports.filter.is_empty());
    assert!(st.on_esc());
    assert!(st.view != View::Ports);
    // the detail card's ports line
    st.ports.on_ports(b"t=1\n\ntcp\t0.0.0.0\t22\t1000\t1\t0\tsshd-session\t-\nudp\t127.0.0.1\t5353\t1000\t1\t0\tsshd-session\t-\n");
    s.resize(200, 55);
    st.pv.selected_pid = Some(1000);
    st.pv.detail = true;
    assert!(st.want_ports());
    st.draw(&mut s);
    assert!(frame_text(&s).contains("listens tcp :22 · udp 127.0.0.1:5353"), "{}", frame_text(&s));
    st.pv.detail = false;
    assert!(!st.want_ports());
}

#[test]
fn zoom_goes_out_to_a_year_and_not_past_the_oldest_data() {
    assert_eq!(Mode::Mo1.step(1), Mode::Mo3);
    assert_eq!(Mode::Mo3.step(1), Mode::Y1);
    assert_eq!(Mode::Y1.step(1), Mode::Y1);
    assert_eq!([Mode::Mo3.name(), Mode::Y1.name()], ["3mo", "1y"]);
    assert_eq!(ZOOM_LEVELS, 7);
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
    // an older daemon (no changes answer): as far as the retention goes
    st.on_keys(b"------");
    assert_eq!(st.mode, Mode::Y1);
    st.on_keys(b"-");
    assert_eq!(st.mode, Mode::Y1);
    // history from 40 days ago: 3 months shows all of it, a year is not offered
    let mut text = String::new();
    let mut c = proto::changes::Changes::default();
    c.history_oldest = [Some(sys::now() - 10 * 86400), Some(sys::now() - 40 * 86400), None];
    proto::changes::write(&mut text, &c);
    st.on_changes(text.as_bytes());
    st.mode = Mode::Mo1;
    st.on_keys(b"-");
    assert_eq!(st.mode, Mode::Mo3);
    st.on_keys(b"-");
    assert_eq!(st.mode, Mode::Mo3, "{}", st.status);
    assert!(st.status.starts_with("history starts ") && st.status.ends_with("(40d): 3mo shows all of it"), "{}", st.status);
    // scrolling back stops when the window's start reaches the oldest
    // data: 3 months already show it all, 1 month goes back 10 days
    for _ in 0..100 {
        st.scroll(1);
    }
    assert_eq!(st.offset, 0);
    st.on_keys(b"+");
    assert_eq!(st.mode, Mode::Mo1);
    for _ in 0..100 {
        st.scroll(1);
    }
    assert!((st.offset - 10 * 86400).abs() <= 1, "{}", st.offset);
}

#[test]
fn the_zoomed_window_says_when_its_data_starts() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.mode = Mode::Y1;
    st.z.n = 100;
    st.z.start = 1_790_000_000;
    st.z.end = st.z.start + 365 * 86400;
    for (i, slot) in st.z.cpu.iter_mut().enumerate().take(100) {
        *slot = if i < 90 { f32::NAN } else { 10.0 };
    }
    // an older daemon: the window's first bucket with data
    let first = st.z.start + (st.z.end - st.z.start) * 90 / 100;
    let want = sf!(24, "since {}", sys::fmt_local(first).get(5..10).unwrap());
    assert_eq!(st.zoom_since().as_deref(), Some(&*want));
    // the daemon's oldest data
    st.hist_oldest = Some(st.z.start + 200 * 86400);
    let want = sf!(24, "since {}", sys::fmt_local(st.z.start + 200 * 86400).get(5..10).unwrap());
    assert_eq!(st.zoom_since().as_deref(), Some(&*want));
    // data from the window's start: nothing to say
    st.hist_oldest = Some(st.z.start - 1);
    assert!(st.zoom_since().is_none());
    st.mode = Mode::Live;
    assert!(st.zoom_since().is_none());
}

#[test]
fn zooming_asks_once_per_connection_how_far_the_history_goes() {
    use crate::proto::{Conn, Stream};
    use std::io::Read as _;
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "local".into(), addr: String::new(), ..Default::default() });
    let (a, mut b) = LocalStream::pair().unwrap();
    st.conn = Some(Conn::new(Stream::Local(a)));
    st.mode = Mode::Mo3;
    st.refresh_zoom(100);
    let mut buf = vec![0u8; 1 << 16];
    let n = b.read(&mut buf).unwrap();
    assert!(n > 5 && buf[4] == proto::req::CHANGES, "the changes request first");
    st.refresh_zoom(100);
    let n = b.read(&mut buf).unwrap();
    assert!(n > 5 && buf[4] == proto::req::QUERY, "then only the history");
    // an answer from the daemon is taken
    let mut w = Vec::new();
    let at = proto::begin(&mut w, resp::CHANGES);
    let mut ch = proto::changes::Changes::default();
    ch.t = 1_800_000_000;
    ch.history_oldest = [Some(1_799_000_000), None, Some(1_790_000_000)];
    let mut text = String::new();
    proto::changes::write(&mut text, &ch);
    w.extend_from_slice(text.as_bytes());
    proto::end(&mut w, at);
    std::io::Write::write_all(&mut b, &w).unwrap();
    let cn = st.conn.as_mut().unwrap();
    assert!(matches!(cn.fill(proto::ms(1000)), Ok(Fill::Ready)));
    st.drain_frames();
    assert_eq!(st.hist_oldest, Some(1_790_000_000));
}

#[test]
fn transient_notices_expire_and_clear_on_esc_zoom_or_host_switch() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    st.hosts.push(Host { name: "remote".into(), addr: "remote:7777".into(), ..Default::default() });
    let mut s = Screen::default();
    s.resize(140, 40);
    // Simulate a 40-day history limit; zooming past 3mo sets "history starts …".
    let mut text = String::new();
    let mut c = proto::changes::Changes::default();
    c.history_oldest = [Some(sys::now() - 40 * 86400), None, None];
    proto::changes::write(&mut text, &c);
    st.on_changes(text.as_bytes());
    let trigger_zoom_notice = |st: &mut State| {
        st.mode = Mode::Mo3;
        st.on_keys(b"-");
        assert!(st.status.starts_with("history starts ") && st.status.ends_with("(40d): 3mo shows all of it"), "{}", st.status);
    };

    // 1. Auto-expiry restores the bottom keybinding guide even without keys.
    trigger_zoom_notice(&mut st);
    st.draw(&mut s);
    let foot = screen_row(&s, s.h - 1);
    assert!(foot.contains("history starts "), "{foot}");
    assert!(!foot.contains("q quits"), "{foot}");
    assert!(!st.expire_notice(st.status_until_ns.saturating_sub(1)));
    assert!(st.expire_notice(st.status_until_ns));
    assert!(st.status.is_empty());
    st.draw(&mut s);
    let foot = screen_row(&s, s.h - 1);
    assert!(foot.contains("q quits") && foot.contains("? help"), "{foot}");

    // 2. Pressing Esc (when no overlay/filter consumes it first) clears the notice immediately.
    trigger_zoom_notice(&mut st);
    st.draw(&mut s);
    assert!(st.pv.want_procs, "process panel active by default");
    // An overlay consumes Esc first, leaving the notice until a bare Esc arrives.
    st.overlay = Overlay::Help;
    st.on_keys(b"\x1b");
    st.key_pend_ns = st.key_pend_ns.saturating_sub(2 * input::ESC_JOIN_NS);
    assert!(st.take_lone_esc());
    assert!(st.overlay != Overlay::Help && !st.status.is_empty());
    // Bare Esc now clears the active notice immediately.
    st.on_keys(b"\x1b");
    st.key_pend_ns = st.key_pend_ns.saturating_sub(2 * input::ESC_JOIN_NS);
    assert!(st.take_lone_esc());
    assert!(st.status.is_empty());
    st.draw(&mut s);
    assert!(screen_row(&s, s.h - 1).contains("q quits"));

    // 3. Zooming back in (+) or returning to Live (L) clears stale zoom notices immediately.
    trigger_zoom_notice(&mut st);
    st.on_keys(b"+");
    assert_eq!(st.mode, Mode::Mo1);
    assert!(st.status.is_empty());

    trigger_zoom_notice(&mut st);
    st.on_keys(b"L");
    assert_eq!(st.mode, Mode::Live);
    assert!(st.status.is_empty());

    // 4. Switching hosts clears stale notices immediately.
    trigger_zoom_notice(&mut st);
    st.on_keys(b"\t");
    assert_eq!(st.host_i, 1);
    assert!(st.status.is_empty());

    // 5. Other transient notices (e.g. toggling per-core CPU%) also expire and clear on Esc.
    st.on_keys(b"C");
    assert!(st.status.starts_with("process CPU%:"), "{}", st.status);
    assert!(st.on_esc());
    assert!(st.status.is_empty());
}

#[test]
fn persistent_connection_errors_survive_esc_and_expiry() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.conn_lost("closed");
    assert!(st.status.contains("reconnecting in"), "{}", st.status);
    assert_eq!(st.status_until_ns, 0);
    // Neither time nor Esc clears a genuine connection error.
    assert!(!st.expire_notice(u64::MAX));
    assert!(!st.on_esc());
    assert!(st.status.contains("reconnecting in"), "{}", st.status);

    // A transient notice overlays it briefly, and clearing/expiring restores the connection error.
    st.set_status(format_args!("process CPU%: of one core"));
    assert!(st.status.starts_with("process CPU%:"));
    // A same-host background retry preserves the active transient notice while updating conn_status.
    st.loaded = Some(0);
    st.backoff_ms = 1000;
    st.switch_state();
    st.connect_failed(false);
    assert!(st.status.starts_with("process CPU%:"), "{}", st.status);
    assert!(st.on_esc());
    assert!(st.status.contains("retrying in"), "{}", st.status);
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

/// Failed (`ERR`) or timed-out initial prefill must recover full live history
/// cleanly, and a late `COMPACT` reply from a timed-out prefill must never
/// clobber zoom state.
#[test]
fn failed_or_timed_out_prefill_recovers_full_history_and_late_reply_never_clobbers_zoom() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    for name in ["local", "pi-shelf"] {
        st.hosts.push(Host { name: name.into(), addr: format!("{name}:9100"), ..Default::default() });
    }
    let now = sys::now();

    // Part A: initial prefill gets ERR("Busy"), followed by 3 live ticks.
    st.host_i = 1;
    let (mut p, since) = attach_host_pipe(&mut st);
    assert!(since.is_none());
    send_host_greeting(&mut st, &mut p, "pi-shelf", Some(180), now);
    assert!(recv_query(&mut p).is_some());
    let mut err_f = Vec::new();
    let at = proto::begin(&mut err_f, resp::ERR);
    err_f.extend_from_slice(b"Busy");
    proto::end(&mut err_f, at);
    p.send(&err_f).unwrap();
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

    // Part B: timed-out initial prefill + post-timeout live ticks + zoom query + late prefill reply.
    st.cache[1] = None;
    st.loaded = None;
    st.host_i = 1;
    let (mut p3, since3) = attach_host_pipe(&mut st);
    assert!(since3.is_none());
    send_host_greeting(&mut st, &mut p3, "pi-shelf", Some(220), now + 10);
    let (s, e, step) = recv_query(&mut p3).expect("initial query before timeout");
    st.timeout_prefill();
    assert!(st.prefill.is_none());
    assert!(st.late_prefill.is_some());
    assert_eq!(st.h_cpu.len(), 1);

    // Two newer live ticks arrive after the timeout before the late C returns.
    for (dt, val) in [(11, 770i32), (12, 880i32)] {
        let mut lf = Vec::new();
        proto::live_frame(&mut lf, (now + dt) * 1000, [val, val].into_iter());
        p3.send(&lf).unwrap();
        assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        st.drain_frames();
    }
    assert_eq!(st.h_cpu.len(), 3);

    // User zooms to 1h while the slow prefill query is still on the wire.
    st.on_keys(b"-");
    assert_eq!(st.mode, Mode::H1);
    st.refresh_zoom(100);
    let (zs, ze, zstep) = recv_query(&mut p3).expect("zoom query");

    // Late prefill reply arrives first: rescues live history, preserves the
    // 3 post-query live samples at the tail, and leaves st.z untouched!
    send_history(&mut st, &mut p3, s, e, step, 330);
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
    send_history(&mut st, &mut p3, zs, ze, zstep, 550);
    assert!(st.z.n > 0);
    assert_eq!(st.z.cpu[0], 55.0);

    // Part C: failed gap prefill on an already-cached full-ring host must NOT
    // advance hist_upto via pend_live/live ticks or the full-ring fallback.
    let gap_t = now - 60;
    st.mode = Mode::Live;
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
    p4.send(&err_f).unwrap();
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

#[test]
fn sgr_mouse_move_parsing_and_no_op_redraw_avoidance() {
    // SGR mouse-move (cb = 35 = 32|3, and with Shift cb = 39)
    let (k, n) = input::parse_key(b"\x1b[<35;14;9Mx");
    assert_eq!(n, 11);
    assert_eq!(k, Key::Mouse(Mouse { ev: Ev::Move, button: 3, x: 13, y: 8 }));
    let (k2, _) = input::parse_key(b"\x1b[<39;20;4M");
    assert_eq!(k2, Key::Mouse(Mouse { ev: Ev::Move, button: 3, x: 19, y: 3 }));

    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "h2".into(), addr: "127.0.0.1:9999".into(), ..Default::default() });
    let mut s = Screen::default();
    s.resize(160, 50);
    st.draw(&mut s);

    let cpu_z = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::Cpu).expect("cpu graph zone");
    let net_z = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::Net).expect("net graph zone");

    // Moving outside all graphs when nothing is hovered triggers NO redraw.
    assert!(!st.on_keys(b"\x1b[<35;1;1M"));
    assert_eq!(st.hover, None);
    assert!(!st.on_keys(b"\x1b[<35;160;50M"));
    assert_eq!(st.hover, None);

    // Moving onto CPU graph col 5 triggers a redraw.
    let col = 5.min(cpu_z.w - 1);
    let mx = cpu_z.x + col + 1;
    let my1 = cpu_z.y + 1;
    let my2 = cpu_z.y + (cpu_z.h.min(2));
    assert!(st.on_keys(format!("\x1b[<35;{mx};{my1}M").as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::Cpu, col }));

    // Moving vertically inside the SAME (panel, col) triggers NO redraw!
    assert!(!st.on_keys(format!("\x1b[<35;{mx};{my2}M").as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::Cpu, col }));

    // Moving horizontally to col + 1 triggers a redraw.
    let mx_next = mx + 1;
    assert!(st.on_keys(format!("\x1b[<35;{mx_next};{my1}M").as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::Cpu, col: col + 1 }));

    // Moving onto Network graph switches hover target.
    let nx = net_z.x + 2 + 1;
    let ny = net_z.y + 1;
    assert!(st.on_keys(format!("\x1b[<35;{nx};{ny}M").as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::Net, col: 2 }));

    // Leaving all graphs clears hover cleanly (and moving again outside is a no-op).
    assert!(st.on_keys(b"\x1b[<35;1;1M"));
    assert_eq!(st.hover, None);
    assert!(!st.on_keys(b"\x1b[<35;1;2M"));
}

#[test]
fn graph_hover_clears_on_esc_host_switch_zoom_pan_and_modal() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "remote".into(), addr: "127.0.0.1:9999".into(), ..Default::default() });
    let mut s = Screen::default();
    s.resize(160, 50);
    st.draw(&mut s);

    let cpu_z = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::Cpu).expect("cpu graph zone");
    let hover_cpu = |st: &mut State| {
        let seq = format!("\x1b[<35;{};{}M", cpu_z.x + 4, cpu_z.y + 2);
        assert!(st.on_keys(seq.as_bytes()));
        assert!(st.hover.is_some());
    };

    // 1. Esc clears hover cleanly.
    hover_cpu(&mut st);
    assert!(st.on_esc());
    assert_eq!(st.hover, None);
    assert!(!st.on_esc());

    // 2. Opening `?` help modal clears hover and ignores motion while open.
    hover_cpu(&mut st);
    assert!(st.on_keys(b"?"));
    assert!(st.overlay == Overlay::Help);
    assert_eq!(st.hover, None);
    st.draw(&mut s);
    assert!(st.graphs.items.is_empty(), "help overlay clears graph zones");
    assert!(!st.on_keys(format!("\x1b[<35;{};{}M", cpu_z.x + 4, cpu_z.y + 2).as_bytes()));
    assert_eq!(st.hover, None);
    // Wheel steps help selection instead of scrolling background page.
    let sel0 = st.help_sel;
    assert!(st.on_keys(b"\x1b[<65;40;15M"));
    assert_eq!(st.help_sel, (sel0 + 1) % btop::HELP_OPT_COUNT);
    assert!(st.on_keys(b"?"));
    assert!(st.overlay != Overlay::Help);
    st.draw(&mut s);

    // 3. Zooming out (`-`), panning (`h`), and returning to live (`L`) all clear hover.
    hover_cpu(&mut st);
    assert!(st.on_keys(b"-"));
    assert_eq!(st.mode, Mode::H1);
    assert_eq!(st.hover, None);

    st.z.n = 20;
    st.z.start = 1_700_000_000;
    st.z.end = 1_700_003_600;
    st.z.cpu[..20].fill(50.0);
    st.draw(&mut s);
    hover_cpu(&mut st);
    assert!(st.on_keys(b"h"));
    assert_eq!(st.hover, None);

    hover_cpu(&mut st);
    assert!(st.on_keys(b"L"));
    assert_eq!(st.mode, Mode::Live);
    assert_eq!(st.hover, None);

    // 4. Host switch (`Tab`) clears hover.
    hover_cpu(&mut st);
    assert!(st.on_keys(b"\t"));
    assert_eq!(st.hover, None);
    assert_eq!(st.host_i, 1);

    // 5. Opening Fleet (`f`) clears hover.
    st.host_i = 0;
    st.draw(&mut s);
    hover_cpu(&mut st);
    assert!(st.on_keys(b"f"));
    assert_eq!(st.hover, None);
    if st.view == View::Fleet {
        st.on_keys(b"f");
    }

    // 6. Opening Ports (`b`) clears hover.
    st.draw(&mut s);
    hover_cpu(&mut st);
    assert!(st.on_keys(b"b"));
    assert!(st.view == View::Ports);
    assert_eq!(st.hover, None);
}

#[test]
fn fleet_hover_interactions_scroll_clear_click_privacy_and_noop_redraw() {
    let cfg = Config::default();
    let hosts: Vec<Host> = (0..4).map(|i| Host { name: format!("node-{i}"), addr: format!("127.0.0.1:{}", 9000 + i), ..Default::default() }).collect();
    let mut st = State::new(&cfg);
    st.hosts = hosts;
    st.build = crate::sys::Build { dev: true, label: "feat/hover", bar: "feat/hover - abc1234", ..crate::sys::BUILD };
    let now = sys::now();
    let mut fl = fleet::Fleet::new(&st.hosts);
    fl.layout = fleet::table::Layout::Cards;
    for i in 0..4 {
        fleet::tests::seed_hover_host(&mut fl, i, if i % 2 == 0 { b'g' } else { b'n' }, (i as u32) + 1, now, 20.0 + i as f64 * 15.0, 10.0 + i as f64 * 10.0);
    }
    st.fleet = Some(Box::new(fl));
    st.view = View::Fleet;

    // Mobile-card viewport (50x26, with touch dock + dev bar) scrolls 4 cards (1 card per screen,
    // full mirrored CPU/GPU main graph on each card)!
    let mut s = Screen::default();
    s.resize(50, 26);
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);

    let z0 = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(0)).expect("visible host 0 card graph");
    assert!(z0.y >= 1, "dev bar must shift Fleet graph zones down by 1 row");
    assert!(st.graphs.items.iter().all(|z| z.kind != GraphKind::FleetCard(3)), "host 3 must be scrolled off-screen initially");

    // 1. Moving outside all Fleet graphs when not hovered triggers NO redraw.
    assert!(!st.on_keys(b"\x1b[<35;1;1M")); // dev bar row 0
    assert_eq!(st.hover, None);
    assert!(!st.on_keys(format!("\x1b[<35;1;{}M", s.h).as_bytes())); // footer row
    assert_eq!(st.hover, None);

    // 2. Moving onto Host 0 graph triggers redraw; moving vertically in same column is a no-op!
    let col = z0.w / 2;
    let mx = z0.x + col + 1;
    let my1 = z0.y + 1;
    let my2 = z0.y + z0.h.min(2);
    assert!(st.on_keys(format!("\x1b[<35;{mx};{my1}M").as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::FleetCard(0), col }));
    assert!(!st.on_keys(format!("\x1b[<35;{mx};{my2}M").as_bytes()), "same (host, graph, col) must not trigger redraw");
    assert!(st.on_keys(format!("\x1b[<35;{};{my1}M", mx + 1).as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::FleetCard(0), col: col + 1 }));

    // 3. Leaving all graphs clears hover cleanly (and moving again outside is a no-op).
    assert!(st.on_keys(b"\x1b[<35;1;1M"));
    assert_eq!(st.hover, None);
    assert!(!st.on_keys(b"\x1b[<35;2;1M"));

    // 4. Wheel scroll scrolls Fleet cards AND clears stale hover; newly scrolled-in card is pixel-accurate!
    assert!(st.on_keys(format!("\x1b[<35;{mx};{my1}M").as_bytes()));
    assert!(st.hover.is_some());
    assert!(st.on_keys(b"\x1b[<65;10;5M"), "wheel down scrolls Fleet cards");
    assert_eq!(st.hover, None, "wheel scroll in Fleet must clear stale hover");
    st.draw(&mut s);
    let scrolled_first = st.fleet.as_ref().unwrap().grid.first;
    assert!(scrolled_first > 0, "Fleet should have scrolled down");
    let vis_z = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(scrolled_first)).expect("scrolled-in host card graph");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", vis_z.x + vis_z.w, vis_z.y + 1).as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::FleetCard(scrolled_first), col: vis_z.w - 1 }));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let scrolled_txt: String = (0..s.h).map(|y| fleet::tests::screen_line(&s, y)).collect::<Vec<_>>().join("\n");
    let expect_cpu = format!("CPU {:.0}%", 20.0 + scrolled_first as f64 * 15.0);
    assert!(scrolled_txt.contains("┆ ") && scrolled_txt.contains(&expect_cpu), "scrolled Fleet card hover expected {expect_cpu}:\n{scrolled_txt}");

    // 5. Esc clears Fleet hover.
    assert!(st.on_esc());
    assert_eq!(st.hover, None);

    // 6. View-mode switches (`v` cards <-> table, `e` periods) and `?` modal clear hover.
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", vis_z.x + 1, vis_z.y + 1).as_bytes()));
    assert!(st.hover.is_some());
    assert!(st.on_keys(b"e"), "switch to period view");
    assert_eq!(st.hover, None);
    st.draw(&mut s);
    assert!(!st.on_keys(b"\x1b[<35;20;5M"), "period view has no graphs: motion is no-op");
    assert!(st.on_keys(b"e"), "back to cards");

    // Switch to table view (`v`) on a wide screen with `cpu history` sparklines.
    s.resize(130, 14);
    st.draw(&mut s);
    let tz_card = st.graphs.items.iter().copied().find(|z| matches!(z.kind, GraphKind::FleetCard(_))).expect("card graph before v");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", tz_card.x + 1, tz_card.y + 1).as_bytes()));
    assert!(st.hover.is_some());
    assert!(st.on_keys(b"v"));
    assert_eq!(st.hover, None, "`v` layout switch must clear hover");
    // Ensure table mode is active (`v` from Cards goes to Auto; press `v` again if Auto picked Cards).
    st.draw(&mut s);
    if !st.fleet.as_ref().unwrap().table_on {
        assert!(st.on_keys(b"v"));
        st.draw(&mut s);
    }
    assert!(st.fleet.as_ref().unwrap().table_on, "expected Fleet table view");
    let t_spark = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::FleetTableCpu(0)).expect("table sparkline zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", t_spark.x + t_spark.w, t_spark.y + 1).as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::FleetTableCpu(0), col: t_spark.w - 1 }));
    // Privacy mode (`p`) masks host name in Fleet table hover readout.
    assert!(st.on_keys(b"p"));
    assert_eq!(st.privacy, 1);
    st.draw(&mut s);
    let priv_txt: String = (0..s.h).map(|y| fleet::tests::screen_line(&s, y)).collect::<Vec<_>>().join("\n");
    assert!(priv_txt.contains("host 1") && !priv_txt.contains("gpu-box"), "privacy mode in Fleet table hover:\n{priv_txt}");
    assert!(st.on_keys(b"pp")); // cycle back to privacy 0
    assert_eq!(st.privacy, 0);

    // `?` help modal clears hover and ignores motion while open.
    assert!(st.on_keys(b"?"));
    assert!(st.overlay == Overlay::Help);
    assert_eq!(st.hover, None);
    assert!(!st.on_keys(format!("\x1b[<35;{};{}M", t_spark.x + 1, t_spark.y + 1).as_bytes()));
    assert_eq!(st.hover, None);
    assert!(st.on_keys(b"?"));
    assert!(st.overlay != Overlay::Help);

    // 7. Clicking a hovered Fleet card still opens that host and clears hover.
    st.fleet.as_mut().unwrap().layout = fleet::table::Layout::Cards;
    st.fleet.as_mut().unwrap().scroll = 0;
    s.resize(160, 26);
    st.draw(&mut s);
    let card1 = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(1)).expect("host 1 card graph");
    let cx1 = card1.x + card1.w / 2 + 1;
    let cy1 = card1.y + 1;
    assert!(st.on_keys(format!("\x1b[<35;{cx1};{cy1}M").as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::FleetCard(1), col: card1.w / 2 }));
    st.on_keys(format!("\x1b[<0;{cx1};{cy1}M").as_bytes());
    assert!(st.on_keys(format!("\x1b[<0;{cx1};{cy1}m").as_bytes()), "click on hovered Fleet card opens host");
    assert!(st.view != View::Fleet, "clicking Fleet card exits Fleet view");
    assert_eq!(st.host_i, 1, "clicking host 1 card switches to host 1");
    assert_eq!(st.hover, None, "opening host from Fleet clears hover");
}

#[test]
fn fleet_cards_show_timespan_with_dev_bar_and_hover_coexistence() {
    let cfg = Config::default();
    let hosts = vec![
        Host { name: "linux-1s".into(), addr: "127.0.0.1:9101".into(), ..Default::default() },
        Host { name: "mac-2s".into(), addr: "127.0.0.1:9102".into(), ..Default::default() },
    ];
    let mut st = State::new(&cfg);
    st.hosts = hosts;
    st.build = crate::sys::Build { dev: true, label: "feat/fleet-span", bar: "feat/fleet-span - 110755f", ..crate::sys::BUILD };
    let now = sys::now();
    let mut fl = fleet::Fleet::new(&st.hosts);
    fl.layout = fleet::table::Layout::Cards;
    fleet::tests::seed_hover_host(&mut fl, 0, b'g', 1, now, 42.0, 15.0);
    fleet::tests::seed_hover_host(&mut fl, 1, b'n', 2, now, 28.0, 0.0);
    st.fleet = Some(Box::new(fl));
    st.view = View::Fleet;

    let mut s = Screen::default();
    s.resize(160, 26);
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);

    // Row 0 is dev bar; row 1 is Fleet cards top border with 1s (2m36s) and 2s (5m12s) live spans.
    let card_top = fleet::tests::screen_line(&s, 1);
    assert!(card_top.contains("┐live 2m36s┌") && card_top.contains("┐live 5m12s┌"), "dev bar shifted card top:\n{card_top}");

    // Hovering host 0 graph shows readout on bottom border while preserving `live 2m36s` on top border.
    let z0 = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(0)).expect("card 0 graph");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", z0.x + z0.w, z0.y + 1).as_bytes()));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let hovered_top = fleet::tests::screen_line(&s, 1);
    let all: String = (0..s.h).map(|y| fleet::tests::screen_line(&s, y)).collect::<Vec<_>>().join("\n");
    assert!(hovered_top.contains("┐live 2m36s┌"), "top span preserved under hover:\n{hovered_top}");
    assert!(all.contains("┆ ") && all.contains("CPU 42%") && all.contains("GPU 15%"), "hover readout:\n{all}");
}

/// TUI-5: until a window's history arrives, the graphs' label says so and
/// no energy or cost is given under its name.
/// F-17: the host's marks are asked for with a zoomed window, and shown on
/// its CPU graph; what a note says is hidden at privacy 1.
#[test]
fn marks_show_on_the_zoomed_cpu_graph() {
    use crate::proto::marks::{self, Mark, MarkKind};
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts.push(Host { name: "a".into(), addr: "/nonexistent".into(), ..Default::default() });
    let now = sys::now();
    let (mut peer, _) = attach_host_pipe(&mut st);
    send_host_greeting(&mut st, &mut peer, "a", Some(330), now);
    let (s, e, step) = recv_query(&mut peer).unwrap();
    send_history(&mut st, &mut peer, s, e, step, 330);
    let info = st.info.as_str().to_string();
    st.info.set(format!("{info}caps=changes,marks\n").as_bytes());
    st.zoom(1);
    st.refresh_zoom(80);
    let (s, e, step) = recv_query(&mut peer).unwrap();
    send_history(&mut st, &mut peer, s, e, step, 400);
    let mut text = String::new();
    // the middle of column 40 of 80
    let mid = st.z.start + (st.z.end - st.z.start) * 81 / 160;
    marks::write(&mut text, now, &[Mark::new(mid, MarkKind::Start).with_text("bedside 1"), Mark::new(mid, MarkKind::Note).with_text("new kernel")]);
    let mut b = Vec::new();
    let at = proto::begin(&mut b, resp::MARKS);
    b.extend_from_slice(text.as_bytes());
    proto::end(&mut b, at);
    peer.send(&b).unwrap();
    st.conn.as_mut().unwrap().fill(proto::ms(1000)).unwrap();
    st.drain_frames();
    assert_eq!(st.marks.len(), 2);
    // the note is shown before the daemon's own in the same column
    assert_eq!(st.mark_at(40, 80).map(|m| m.text.as_str()), Some("new kernel"));
    assert!(st.mark_at(10, 80).is_none() && st.mark_at(79, 80).is_none());
    let mut scr = Screen::default();
    scr.resize(160, 50);
    let mut draw = |st: &mut State| {
        scr.clear();
        st.draw(&mut scr);
        frame_text(&scr)
    };
    assert!(draw(&mut st).contains('▾'));
    let w = st.graphs.items.iter().find(|g| g.kind == GraphKind::Cpu).unwrap().w;
    let col = (0..w).find(|&c| st.mark_at(c, w).is_some()).unwrap();
    st.hover = Some(GraphHover { kind: GraphKind::Cpu, col });
    assert!(draw(&mut st).contains("new kernel"));
    st.privacy = 1;
    let t = draw(&mut st);
    assert!(t.contains('▾') && !t.contains("new kernel"));
    // another host's connection starts without them
    st.mode = Mode::Live;
    assert!(st.mark_at(40, 80).is_none());
}

#[test]
fn a_zoomed_window_is_marked_until_its_own_history_arrives() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    for n in ["a", "b"] {
        st.hosts.push(Host { name: n.into(), addr: "/nonexistent".into(), ..Default::default() });
    }
    st.host_i = 1;
    let now = sys::now();
    let (mut peer, _) = attach_host_pipe(&mut st);
    send_host_greeting(&mut st, &mut peer, "b", Some(330), now);
    let (s, e, step) = recv_query(&mut peer).unwrap();
    send_history(&mut st, &mut peer, s, e, step, 330);
    let info = st.info.as_str().to_string();
    st.info.set(format!("{info}price_per_kwh=0.5\n").as_bytes());
    let cost = |st: &State| st.cost_line(&Power::default()).map(|c| c.to_string()).unwrap_or_default();
    // live -> 1h: nothing zoomed to show yet
    st.zoom(1);
    st.refresh_zoom(80);
    let q1 = recv_query(&mut peer).unwrap();
    assert!(!st.zoomed());
    send_history(&mut st, &mut peer, q1.0, q1.1, q1.2, 400);
    assert!(st.zoomed() && &*st.zoom_label() == "zoom 1h" && cost(&st).contains("1h window: 0.00 kWh"), "{}", cost(&st));
    // 1h -> 1d -> 1w, quickly: the old window stays up, marked, until the
    // last one's answer
    st.zoom(1);
    st.refresh_zoom(80);
    st.zoom(1);
    assert!(st.zoomed() && &*st.zoom_label() == "loading 1w…");
    st.refresh_zoom(80);
    let (q2, q3) = (recv_query(&mut peer).unwrap(), recv_query(&mut peer).unwrap());
    assert!(!cost(&st).contains("kWh") && cost(&st).contains("loading"), "{}", cost(&st));
    send_history(&mut st, &mut peer, q2.0, q2.1, q2.2, 500);
    assert_eq!(&*st.zoom_label(), "loading 1w…", "the day's answer is not the week");
    send_history(&mut st, &mut peer, q3.0, q3.1, q3.2, 600);
    assert_eq!(&*st.zoom_label(), "zoom 1w");
    assert!(cost(&st).contains("1w window: "));
    // the same window again (every 30 s): not marked
    st.refresh_zoom(80);
    assert_eq!(&*st.zoom_label(), "zoom 1w");
    // a refused query does not leave the mark on for good
    st.zoom(-1);
    st.refresh_zoom(80);
    let mut err = Vec::new();
    let at = proto::begin(&mut err, resp::ERR);
    err.extend_from_slice(b"Busy");
    proto::end(&mut err, at);
    peer.send(&err).unwrap();
    peer.send(&err).unwrap();
    while st.z_out > 0 {
        assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        st.drain_frames();
    }
    assert!(!st.z_stale);
}

/// TUI-6: zooming in on the time under the pointer, and the go-to prompt.
#[test]
fn zoom_goes_to_the_hovered_column_and_to_a_typed_time() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let now = sys::now();
    st.hist_oldest = Some(now - 400 * 86400);
    let mut s = Screen::default();
    s.resize(160, 50);
    let week = 7 * 86400;
    let reset = |st: &mut State, s: &mut Screen| {
        (st.mode, st.offset, st.z_stale) = (Mode::W1, 0, false);
        (st.z.n, st.z.start, st.z.end) = (320, now - week, now);
        st.draw(s);
        st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::Cpu).expect("cpu graph")
    };
    // the middle of the window about `t`, to the width of a column
    let centred = |st: &State, t: i64, slack: i64| {
        let mid = sys::now() - st.offset - st.mode.span() / 2;
        assert!((mid - t).abs() <= slack, "{} from {t}", mid - t);
    };
    let g = reset(&mut st, &mut s);
    let (col, t) = (g.w / 4, now - week + week * (2 * (g.w as i64 / 4) + 1) / (2 * g.w as i64));
    let (x, y) = (g.x + col + 1, g.y + g.h / 2 + 1);
    let hover = format!("\x1b[<35;{x};{y}M");
    for how in ["\r", "+", "click"] {
        reset(&mut st, &mut s);
        if how == "click" {
            assert!(st.on_keys(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes()));
        } else {
            st.on_keys(hover.as_bytes());
            assert!(st.on_keys(how.as_bytes()));
        }
        assert!(st.mode == Mode::D1 && st.z_stale && st.hover.is_none(), "{how}: {:?}", st.mode);
        centred(&st, t, 5);
    }
    // the newest column: the window ends now, never later
    let g = reset(&mut st, &mut s);
    st.hover = Some(GraphHover { kind: GraphKind::Cpu, col: g.w - 1 });
    assert!(st.zoom_to_hover() && st.offset == 0);
    // live, or without a crosshair: a click and Enter change nothing
    reset(&mut st, &mut s);
    assert!(!st.on_keys(b"\r") && st.mode == Mode::W1);
    st.mode = Mode::Live;
    st.draw(&mut s);
    st.on_keys(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
    assert_eq!(st.mode, Mode::Live);
    // `@`: digits are text, not panel toggles; a wrong time keeps the prompt
    st.on_keys(b"@12x\r");
    st.draw(&mut s);
    let last = |s: &Screen| screen_row(s, s.h - 1);
    assert!(last(&s).contains("go to: 12x") && last(&s).contains("not a time"), "{}", last(&s));
    assert!(st.on_esc() && st.goto.is_none() && st.mode == Mode::Live);
    st.on_keys(b"@3h\r");
    assert!(st.goto.is_none() && st.mode == Mode::H1);
    centred(&st, now - 3 * 3600, 5);
    let day = sys::fmt_local(now - 30 * 86400)[..10].to_string();
    st.on_keys(format!("@{day}\r").as_bytes());
    let t0 = crate::tz::Zone::Local.parse_local(&day).unwrap();
    assert_eq!(st.mode, Mode::D1);
    centred(&st, t0 + 43200, 5);
    st.on_keys(b"@1999-01-01\r");
    assert!(st.goto.is_some() && st.status.contains("no history at 1999-01-01"), "{}", st.status);
    st.on_esc();
    // `--at`: the same from a fresh start, or at the level asked for
    for (text, zoom, mode, want) in
        [("3h", Mode::Live, Mode::H1, now - 3 * 3600), (day.as_str(), Mode::Live, Mode::D1, t0 + 43200), (day.as_str(), Mode::W1, Mode::W1, t0 + 43200)]
    {
        (st.mode, st.offset) = (zoom, 0);
        st.show_at(parse_at(text).unwrap(), true);
        assert_eq!(st.mode, mode, "{text}");
        centred(&st, want, 5);
    }
    assert!(parse_at("soon").unwrap_err().contains("not a time") && parse_at("2999-01-01").unwrap_err().contains("still to come"));
}

/// TUI-10: pasted text is typed into an open filter or dropped, and never
/// runs as keys.
#[test]
fn a_paste_never_runs_as_keys() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();
    s.resize(160, 50);
    st.draw(&mut s);
    let paste = |t: &str| format!("\x1b[200~{t}\x1b[201~").into_bytes();
    let before = (st.mode, st.panel_show, st.privacy);
    for t in ["q", "Q\x03", "12345678pf-b", "K\ry", "\x1bq", "\x1b[A\x1bOP+", "é名q"] {
        st.on_keys(&paste(t));
        assert!(!st.quit && (st.mode, st.panel_show, st.privacy) == before && st.view != View::Fleet && st.view != View::Ports, "{t:?}");
        assert!(st.pv.kill_confirm.is_none() && st.paste == Paste::None, "{t:?}");
    }
    // into the process filter: its first line
    st.on_keys(b"/");
    st.on_keys(&paste("post\x07gres\nq"));
    assert!(st.pv.filter == "postgres" && st.pv.filter_edit && !st.quit);
    // cut anywhere between reads
    st.on_esc();
    st.on_keys(b"/");
    let p = paste("ab");
    for b in &p {
        st.on_keys(std::slice::from_ref(b));
    }
    assert_eq!((st.pv.filter.as_str(), st.paste), ("ab", Paste::None));
    st.on_esc();
    // the ports filter and the go-to prompt
    st.on_keys(b"b");
    st.on_keys(&paste("o"));
    assert!(st.ports.filter.is_empty());
    st.on_keys(b"/");
    st.on_keys(&paste("ssh"));
    assert_eq!(st.ports.filter, "ssh");
    st.on_keys(b"\rb@");
    st.on_keys(&paste("2026-12-01"));
    assert_eq!(st.goto.as_deref(), Some("2026-12-01"));
    st.on_esc();
    // keys work again after it; an end that never comes holds them 5 s
    st.on_keys(b"p");
    assert_eq!(st.privacy, 1);
    st.on_keys(b"\x1b[200~p");
    st.on_keys(b"p");
    assert_eq!(st.privacy, 1);
    st.paste_ns = 1;
    if sys::mono_ns() > 6_000_000_000 {
        st.on_keys(b"p");
        assert_eq!(st.privacy, 2);
    }
}

/// TUI-13: samples that never came (the host slept) are gaps in the live
/// graphs, so a column's place still says its time.
#[test]
fn a_pause_in_the_samples_is_a_gap_in_the_graphs() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let info = st.info.as_str().to_string();
    let live = |st: &mut State, t: i64| {
        let mut p = Vec::new();
        p.extend_from_slice(&(t * 1000).to_le_bytes());
        p.extend_from_slice(&(st.dir.vals.len() as u16).to_le_bytes());
        for &v in &st.dir.vals {
            p.extend_from_slice(&(v as i32).to_le_bytes());
        }
        st.on_live(&p);
    };
    for (interval, step, late) in [("1", 1, 2), ("5", 5, 9), ("0.5", 1, 2)] {
        st.info.set(format!("{info}interval={interval}\n").as_bytes());
        st.h_cpu.clear();
        st.last_t = 0;
        let t = 1_700_000_000;
        live(&mut st, t);
        live(&mut st, t + step);
        // a late one is no gap
        live(&mut st, t + step + late);
        assert_eq!(st.h_cpu.len(), 3, "{interval}");
        // ten samples never came
        live(&mut st, t + step + late + 11 * step);
        assert_eq!(st.h_cpu.len(), 14, "{interval}");
        assert!((1..=10).all(|i| st.h_cpu.at(14, 13 - i).is_none()) && st.h_cpu.at(14, 13).is_some() && st.h_cpu.at(14, 2).is_some());
        // a night, or a clock set back: bounded
        live(&mut st, t + 50_000);
        assert_eq!(st.h_cpu.len(), HIST);
        live(&mut st, t);
        assert_eq!(st.h_cpu.len(), HIST);
    }
    // a daemon that does not say its interval: as before
    assert_eq!(missed(&Info::default(), 1000, 5000), 0);
}

/// TUI-12: every view, at every width from 1 to 260 and every height from
/// 1 to 80 (each with a few of the other, spread out, and every pair of the
/// small ones): no panic, and nothing drawn outside the screen.
#[cfg(feature = "storage")]
#[test]
fn every_view_draws_inside_the_screen_at_every_width_and_height() {
    let (_dir, cfg) = storage_cfg("tui-sweep");
    let mut sizes = Vec::new();
    for w in 1..=260usize {
        sizes.extend([(w * 37) % 80, (w * 11 + 23) % 80, (w * 53 + 5) % 80].map(|h| (w, h + 1)));
    }
    for h in 1..=80usize {
        sizes.extend([(h * 97) % 260, (h * 41 + 60) % 260].map(|w| (w + 1, h)));
    }
    for h in 1..=10 {
        sizes.extend((1..=48).step_by(2).map(|w| (w + h % 2, h)));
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

/// F-16: `O` opens the process page for a local process only and not in
/// privacy mode; the environment is there only after `e`, and nothing of
/// the page stays once it is closed.
#[cfg(unix)]
#[test]
fn the_process_page_is_local_and_shows_the_environment_only_when_asked() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.hosts = vec![Host::new("here", "/tmp/h.sock"), Host::new("there", "10.0.0.2:7777")];
    st.have_data = true;
    let pid = std::process::id() as i32;
    let press = |st: &mut State, k: &[u8]| {
        st.pv.want_procs = true;
        st.pv.selected_pid = Some(pid);
        st.on_keys(k)
    };
    let draw = |st: &mut State| {
        let mut s = Screen::default();
        s.resize(120, 40);
        st.draw(&mut s);
        s.back.iter().map(|c| c.ch).collect::<String>()
    };
    st.host_i = 1;
    assert!(press(&mut st, b"O") && st.overlay == Overlay::None && st.proc_page.is_none());
    (st.host_i, st.privacy) = (0, 1);
    assert!(press(&mut st, b"O") && st.overlay == Overlay::None && st.proc_page.is_none());
    st.privacy = 0;
    assert!(press(&mut st, b"O") && st.overlay == Overlay::Proc);
    let t = draw(&mut st);
    assert!(t.contains("CPU TIME") && !t.contains("PATH="));
    press(&mut st, b"f");
    let t = draw(&mut st);
    assert!(t.contains("OPEN") && !t.contains("PATH="));
    press(&mut st, b"e");
    let mut found = draw(&mut st).contains("PATH=");
    while !found && press(&mut st, b"\x1b[6~") {
        found = draw(&mut st).contains("PATH=");
    }
    assert!(found);
    // keys of the view below do nothing; a privacy level set elsewhere hides it
    assert!(!press(&mut st, b"\x1b[C") && !press(&mut st, b"p"));
    st.privacy = 1;
    assert!(!draw(&mut st).contains("PATH="));
    assert!(press(&mut st, b"q") && st.overlay == Overlay::None && st.proc_page.is_none());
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

    let draw_txt = |st: &mut State, w: usize, h: usize| {
        let mut s = Screen::default();
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h}");
        s.back.iter().map(|c| c.ch).collect::<String>()
    };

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

#[test]
fn solo_panel_zoom_works_for_every_panel_and_preserves_panel_toggles() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    let saved_toggles = st.panel_show;

    let draw_at = |st: &mut State, w: usize, h: usize| {
        let mut s = Screen::default();
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h} focus={:?}", st.focus_panel);
        (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n")
    };

    // Click `⁶proc` title tag on dashboard to zoom full-screen
    let _dash = draw_at(&mut st, 160, 40);
    let proc_hit = hit_of(&st, Act::FocusPanel(btop::BOX_PROCS)).expect("proc title hit");
    let mut s = Screen::default();
    s.resize(160, 40);
    st.draw(&mut s);
    assert!(click(&mut st, &mut s, proc_hit.x + 1, proc_hit.y));
    assert_eq!(st.focus_panel, Some(btop::BOX_PROCS));

    // Switch through every panel 1..=8 (including `8 gpu`, which is off by default in panel_show)
    for (k, expected) in [
        (b'1', btop::BOX_CPU),
        (b'2', btop::BOX_MEM),
        (b'3', btop::BOX_DISKS),
        (b'4', btop::BOX_NET),
        (b'5', btop::BOX_POWER),
        (b'6', btop::BOX_PROCS),
        (b'7', btop::BOX_SENSORS),
        (b'8', btop::BOX_GPU),
    ] {
        assert!(st.on_keys(&[k]), "key {}", k as char);
        assert_eq!(st.focus_panel, Some(expected));
        for (w, h) in [(160, 40), (90, 24), (44, 36)] {
            let txt = draw_at(&mut st, w, h);
            assert!(txt.contains(btop::BOX_NAMES[expected]), "panel {} missing at {w}x{h}", btop::BOX_NAMES[expected]);
        }
    }
    assert_eq!(st.panel_show, saved_toggles, "solo zoom must never mutate saved panel_show");

    // Pressing the active panel number again exits solo mode
    assert!(st.on_keys(b"8") && st.focus_panel.is_none());
    // `M` re-enters last focused panel; `]` and `[` step through available panels; `Esc` exits
    assert!(st.on_keys(b"M") && st.focus_panel == Some(btop::BOX_GPU));
    assert!(st.on_keys(b"]") && st.focus_panel == Some(btop::BOX_CPU));
    assert!(st.on_keys(b"[") && st.focus_panel == Some(btop::BOX_GPU));
    assert!(st.on_esc() && st.focus_panel.is_none());
}

#[test]
fn solo_sensors_scrolls_filters_sorts_and_respects_privacy() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    let mut payload = String::from("t=1\n\n");
    for i in 0..30 {
        let _ = writeln!(payload, "cpu\tCPU core {i:02}\tC\t{:.1}\t-", 40.0 + i as f64);
    }
    for i in 0..15 {
        let _ = writeln!(payload, "power\tRail {i:02}\tW\t{:.1}\t-", 2.0 + i as f64);
    }
    payload.push_str("fans\tSystem Fan\trpm\t1800\t5000\n");
    st.pv.on_sensors(payload.as_bytes());

    let draw_txt = |st: &mut State, w: usize, h: usize| {
        let mut s = Screen::default();
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h}");
        (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n")
    };

    // Zoom into `⁷sensors`
    assert!(st.on_keys(b"M") && st.on_keys(b"7"));
    assert_eq!(st.focus_panel, Some(btop::BOX_SENSORS));
    let top_page = draw_txt(&mut st, 90, 20);
    assert!(top_page.contains("46 sensors") && top_page.contains("CPU core 00") && !top_page.contains("System Fan"), "{top_page}");
    assert!(st.pv.sensor_total > st.pv.sensor_visible);

    // End key scrolls all the way down to reveal the last group (`power` / Rail 14)
    assert!(st.on_keys(b"\x1b[F"));
    let bot_page = draw_txt(&mut st, 90, 20);
    assert!(bot_page.contains("Rail 14") && bot_page.contains("16.0W"), "{bot_page}");

    // Home returns to top; `s` switches to hottest-first sort (CPU core 29 = 69°C on top)
    assert!(st.on_keys(b"\x1b[H") && st.pv.sensor_scroll == 0);
    assert!(st.on_keys(b"s") && st.pv.sensor_sort == panels::SensorSort::Value);
    let hot_page = draw_txt(&mut st, 90, 20);
    let p29 = hot_page.find("CPU core 29").expect("hottest core visible");
    let p00 = hot_page.find("CPU core 00");
    assert!(p00.is_none_or(|i| p29 < i), "hottest sensor should sort first:\n{hot_page}");

    // `/` filter finds System Fan directly; first Esc clears filter (stays in solo), second Esc exits solo
    assert!(st.on_keys(b"/fan\r"));
    assert!(!st.pv.sensor_filter_edit && st.pv.sensor_filter == "fan");
    let flt = draw_txt(&mut st, 90, 20);
    assert!(flt.contains("1/46") && flt.contains("System Fan") && !flt.contains("CPU core"), "{flt}");
    assert!(st.on_esc() && st.pv.sensor_filter.is_empty() && st.focus_panel == Some(btop::BOX_SENSORS));

    // Privacy 2 masks sensor labels
    st.privacy = 2;
    let priv_txt = draw_txt(&mut st, 90, 20);
    assert!(!priv_txt.contains("CPU core 29"), "{priv_txt}");
    st.privacy = 0;

    // Second Esc exits solo sensors back to dashboard
    assert!(st.on_esc() && st.focus_panel.is_none());
}

#[test]
fn solo_panel_review_edge_cases_mobile_filter_menu_and_unavailable_host() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    st.pv.on_sensors(b"t=1\n\ncpu\tCPU Die\tC\t52.0\t-\nfans\tSystem Fan\trpm\t1800\t5000\n");

    let draw_txt = |st: &mut State, w: usize, h: usize| {
        let mut s = Screen::default();
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h}");
        (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n")
    };

    // 1) Narrow 44x36 phone: live `/fan▏` prompt stays visible over the touch dock while typing,
    // and `/fan` stays visible in the top border after pressing Enter.
    assert!(st.on_keys(b"M") && st.on_keys(b"7"));
    assert_eq!(st.focus_panel, Some(btop::BOX_SENSORS));
    assert!(st.on_keys(b"/fan"));
    assert!(st.pv.sensor_filter_edit);
    let typing = draw_txt(&mut st, 44, 36);
    assert!(typing.contains("/fan▏"), "mobile filter prompt hidden:\n{typing}");
    assert!(st.on_keys(b"\r") && !st.pv.sensor_filter_edit);
    let kept = draw_txt(&mut st, 44, 36);
    assert!(kept.contains("/fan") && kept.contains("BACK") && kept.contains("PANEL"), "narrow header/dock wrong:\n{kept}");

    // 2) Touch Menu (`Overlay::Menu`) `Act::Key(b's')` toggles net_sync instead of solo sensor_sort.
    st.overlay = Overlay::Menu;
    let sort_before = st.pv.sensor_sort;
    let sync_before = st.net_sync;
    assert!(st.act(Act::Key(b's')));
    assert_eq!(st.pv.sensor_sort, sort_before, "menu `s` must not change solo sensor_sort");
    assert_ne!(st.net_sync, sync_before, "menu `s` must toggle net_sync");
    st.overlay = Overlay::None;

    // 3) Host without sensors while `focus_panel == Some(BOX_SENSORS)` behaves as dashboard:
    //    `s`/`/`/arrows do not hit solo sensors, `1` toggles panel_show[BOX_CPU], touch dock
    //    exits solo labels (`BACK`/`PANEL` absent), and `M` enters solo on an available panel.
    let no_sens = st.info.as_str().replace("sensors=1\n", "");
    st.info.set(no_sens.as_bytes());
    assert_eq!(st.active_focus_panel(st.has_power()), None);
    let sort_before = st.pv.sensor_sort;
    let sync_before = st.net_sync;
    assert!(st.on_keys(b"s"));
    assert_eq!(st.pv.sensor_sort, sort_before);
    assert_ne!(st.net_sync, sync_before);
    let cpu_before = st.panel_show[btop::BOX_CPU];
    assert!(st.on_keys(b"1"));
    assert_ne!(st.panel_show[btop::BOX_CPU], cpu_before, "1 should toggle CPU panel when focused panel is unavailable");
    assert!(st.on_keys(b"1"));
    let phone_dash = draw_txt(&mut st, 44, 36);
    assert!(!phone_dash.contains("BACK") && !phone_dash.contains("PANEL"), "touch dock stayed in solo mode:\n{phone_dash}");
    assert!(st.on_keys(b"M"));
    assert!(st.active_focus_panel(st.has_power()).is_some(), "M should focus an available panel");
}

#[test]
fn solo_sensors_groups_and_simple_detailed_mode() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    let payload = concat!(
        "t=1\n\n",
        "cpu\tPerformance Core 1\tC\t54.0\t-\n",
        "gpu\tGPU Core 1\tC\t48.0\t-\n",
        "fans\tSystem Fan\trpm\t1800\t5000\n",
        "other\tPower Manager Peak\tC\t44.0\t-\n",
        "other\tPower Manager 1\tC\t41.0\t-\n",
        "other\tDisplay Peak\tC\t31.0\t-\n",
        "other\tDisplay Zone 1\tC\t27.0\t-\n",
        "power\tSystem Total\tW\t14.5\t-\n",
        "power\tPower Manager Buck 1\tW\t0.35\t-\n",
        "power\tAux Power Rail 1\tW\t0.20\t-\n",
        "voltage\tDC Input\tV\t20.1\t-\n",
        "voltage\tCPU Core Rail 1\tV\t0.92\t-\n",
    );
    st.pv.on_sensors(payload.as_bytes());

    let draw_txt = |st: &mut State, w: usize, h: usize| {
        let mut s = Screen::default();
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h}");
        (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n")
    };

    // Enter solo sensors: Simple mode hides repetitive buck/rail/zone/numbered-PMU noise
    // while keeping Peak/Total/Core/Fan sensors.
    assert!(st.on_keys(b"M") && st.on_keys(b"7"));
    assert!(!st.pv.sensor_detailed);
    let simple = draw_txt(&mut st, 120, 30);
    assert!(simple.contains("Performance Core 1") && simple.contains("Power Manager Peak") && simple.contains("Display Peak"), "{simple}");
    assert!(!simple.contains("Power Manager Buck 1") && !simple.contains("Display Zone 1") && !simple.contains("CPU Core Rail 1"), "{simple}");
    assert!(simple.contains("simple") && simple.contains("[all:"), "{simple}");

    // Active `/` search finds detailed-only sensors even while in Simple mode
    assert!(st.on_keys(b"/buck\r"));
    let search = draw_txt(&mut st, 120, 30);
    assert!(search.contains("Power Manager Buck 1"), "{search}");
    assert!(st.on_esc() && st.pv.sensor_filter.is_empty() && st.focus_panel == Some(btop::BOX_SENSORS));

    // `d` toggles All mode so every detailed sensor is shown
    assert!(st.on_keys(b"d") && st.pv.sensor_detailed);
    let all_txt = draw_txt(&mut st, 120, 30);
    assert!(all_txt.contains("Power Manager Buck 1") && all_txt.contains("Display Zone 1") && all_txt.contains("CPU Core Rail 1"), "{all_txt}");

    // Click GPU group pill (`Act::SensorGroup(gpu_idx)`), then `g`/`G`, then Esc unwinds group -> solo
    let gpu_idx = st.pv.sensor_groups.iter().position(|g| g == "gpu").expect("gpu in sensor_groups") + 1;
    let gpu_hit = hit_of(&st, Act::SensorGroup(gpu_idx)).expect("gpu group pill hit");
    let mut s = Screen::default();
    s.resize(120, 30);
    st.draw(&mut s);
    assert!(click(&mut st, &mut s, gpu_hit.x + 1, gpu_hit.y));
    assert_eq!(st.pv.sensor_group.as_deref(), Some("gpu"));
    let gpu_only = draw_txt(&mut st, 120, 30);
    assert!(gpu_only.contains("GPU Core 1") && !gpu_only.contains("Performance Core 1"), "{gpu_only}");
    assert!(st.on_keys(b"g") && st.pv.sensor_group.as_deref() != Some("gpu"));
    assert!(st.on_keys(b"G") && st.pv.sensor_group.as_deref() == Some("gpu"));

    // Narrow & mobile viewports draw cleanly with zero clipping
    for (w, h) in [(90, 24), (44, 36)] {
        let _ = draw_txt(&mut st, w, h);
    }

    // First Esc resets group to `all`, second Esc exits solo
    assert!(st.on_esc() && st.pv.sensor_group.is_none() && st.focus_panel == Some(btop::BOX_SENSORS));
    assert!(st.on_esc() && st.focus_panel.is_none());
}

#[test]
fn solo_cpu_net_and_proc_expanded_layouts() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    // Populate GPU% and thread count on a process row to verify solo `⁶proc` extra columns
    if let Some(first) = st.pv.rows.first_mut() {
        first.gpu = Some(23.5);
        first.threads = 14;
    }

    let draw_txt = |st: &mut State, w: usize, h: usize| {
        let mut s = Screen::default();
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h} focus={:?}", st.focus_panel);
        (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n")
    };

    // 1) Solo `¹cpu`: telemetry strip renders cleanly at wide size and never clips when narrow
    assert!(st.on_keys(b"M") && st.on_keys(b"1"));
    let cpu_wide = draw_txt(&mut st, 160, 40);
    assert!(cpu_wide.contains("CPU Telemetry"), "{cpu_wide}");
    for (w, h) in [(90, 24), (44, 36)] {
        let _ = draw_txt(&mut st, w, h);
    }

    // 2) Solo `⁴net`: clickable per-interface table pins and unpins the interface
    assert!(st.on_keys(b"4"));
    let net_wide = draw_txt(&mut st, 160, 40);
    assert!(net_wide.contains("Interfaces") && net_wide.contains("IFACE"), "{net_wide}");
    let if_hit = hit_of(&st, Act::NetIface(0)).expect("net interface row hit");
    let mut s = Screen::default();
    s.resize(160, 40);
    st.draw(&mut s);
    assert!(click(&mut st, &mut s, if_hit.x + 1, if_hit.y));
    assert!(st.net_iface.is_some());
    assert!(click(&mut st, &mut s, if_hit.x + 1, if_hit.y));
    assert!(st.net_iface.is_none());
    for (w, h) in [(90, 24), (44, 36)] {
        let _ = draw_txt(&mut st, w, h);
    }

    // 3) Solo `⁶proc`: wide solo reveals Gpu% and Thr columns; narrow still draws without clipping
    assert!(st.on_keys(b"6"));
    let proc_wide = draw_txt(&mut st, 160, 40);
    assert!(proc_wide.contains("Gpu%") && proc_wide.contains("23.5") && proc_wide.contains("Thr") && proc_wide.contains("14"), "{proc_wide}");
    for (w, h) in [(90, 24), (44, 36)] {
        let _ = draw_txt(&mut st, w, h);
    }
}

#[test]
fn solo_net_ifaces_includes_vpn_virtual_non_overlapping_and_paged() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);

    // Populate 8 interfaces across every kind (ether, wifi, tailscale, vpn, virtual)
    // with 1.00 MiB/s (1024 KiB/s) rates, GiB totals, and 15-char IPv4 addresses.
    let if_specs: [(&str, &str, &str, f64, f64); 8] = [
        ("eno1", "ether", "192.168.100.101", 1024.0, 512.0),
        ("wlan0", "wifi", "192.168.100.102", 2048.0, 256.0),
        ("tailscale0", "tailscale", "100.100.100.100", 1024.0, 128.0),
        ("wg0", "vpn", "10.200.200.100", 1024.0, 64.0),
        ("wg1", "vpn", "10.200.201.100", 512.0, 32.0),
        ("br0", "virtual", "172.17.0.1", 1024.0, 16.0),
        ("bond0", "virtual", "172.18.0.1", 256.0, 8.0),
        ("vlan20", "virtual", "172.19.0.1", 128.0, 4.0),
    ];

    let mut info = st.info.as_str().to_string();
    let mut series: Vec<(String, i64)> = vec![("cpu".into(), 1000)];
    for &(name, kind, ip, rx_kib, tx_kib) in &if_specs {
        if name != "eno1" {
            info.push_str(&format!("if.{name}={kind}\n"));
        }
        info.push_str(&format!("addr.{name}={ip}\n"));
        for (suf, val) in [("rx", rx_kib), ("tx", tx_kib), ("rxtot", 12_500.0), ("txtot", 6_250.0)] {
            series.push((format!("n.{name}.{suf}"), (val * 100.0) as i64));
        }
    }
    st.info.set(info.as_bytes());
    st.dir.set_all(series.iter().map(|(n, _)| (n.as_str(), 100)));
    for (i, (_, v)) in series.iter().enumerate() {
        st.dir.vals[i] = *v;
    }

    // 1) All 8 recorded interfaces are enumerated in priority order, while aggregate
    //    traffic (`derive`) still sums ONLY physical (`ether` + `wifi`) interfaces.
    let listed = st.net_ifaces();
    assert_eq!(listed, vec!["eno1", "wlan0", "tailscale0", "wg0", "wg1", "br0", "bond0", "vlan20"]);
    let der = st.derive(&|n| st.dir.get(n));
    assert_eq!(der.rx, Some((1024.0 + 2048.0) * 1024.0));
    assert_eq!(der.tx, Some((512.0 + 256.0) * 1024.0));

    let draw_rows = |st: &mut State, w: usize, h: usize| -> Vec<String> {
        let mut s = Screen::default();
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h}");
        (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect()
    };

    assert!(st.on_keys(b"M") && st.on_keys(b"4"));

    // 2) Non-overlapping columns at critical widths: box width 64 => tbl.r.w = 62,
    //    66 => tbl.r.w = 64, 74 => tbl.r.w = 72, 80 => tbl.r.w = 78,
    //    88 => tbl.r.w = 86, plus wide (92, 120, 160).
    let _ = draw_rows(&mut st, 50, 36); // bare narrow mode: no clipping
    let _ = draw_rows(&mut st, 60, 36); // bare narrow mode (< BARE_BELOW=64): no clipping
    for w in [64, 66, 74, 80, 88, 92, 120, 160] {
        let rows = draw_rows(&mut st, w, 36);
        let wg0_row = rows.iter().find(|r| r.contains("wg0")).unwrap_or_else(|| panic!("wg0 missing at w={w}:\n{}", rows.join("\n")));
        assert!(wg0_row.contains("vpn"), "TYPE 'vpn' overwritten at w={w}: {wg0_row:?}");
        assert!(wg0_row.contains("1.00 MiB/s"), "RX rate overwritten at w={w}: {wg0_row:?}");
        assert!(wg0_row.contains("64.0 KiB/s"), "TX rate overwritten at w={w}: {wg0_row:?}");
        let ts_row = rows.iter().find(|r| r.contains("tailscale0")).unwrap_or_else(|| panic!("tailscale0 missing at w={w}"));
        assert!(ts_row.contains("tailscale ") || ts_row.contains("tailscale│"), "TYPE 'tailscale' overwritten at w={w}: {ts_row:?}");
        let br0_row = rows.iter().find(|r| r.contains("br0")).unwrap_or_else(|| panic!("br0 missing at w={w}"));
        assert!(br0_row.contains("virtual "), "TYPE 'virtual' overwritten at w={w}: {br0_row:?}");
        // When ADDR column is present, IPv4 text must have a space gap before RX/s
        if rows.iter().any(|r| r.contains("ADDR")) {
            let expected_ip = if w >= 92 { "10.200.200.100 " } else { "10.200.200.1" };
            assert!(wg0_row.contains(expected_ip), "ADDR overwritten or missing gap at w={w}: {wg0_row:?}");
            assert!(!wg0_row.contains("10.200.200.1.00"), "RX rate overwrote ADDR at w={w}: {wg0_row:?}");
        }
    }

    // 3) Clicking a `vpn` (`wg0`, idx 3) and `virtual` (`br0`, idx 5) row pins and unpins it.
    let mut s = Screen::default();
    s.resize(140, 36);
    st.draw(&mut s);
    let wg0_hit = hit_of(&st, Act::NetIface(3)).expect("wg0 row hit");
    assert!(click(&mut st, &mut s, wg0_hit.x + 1, wg0_hit.y));
    assert_eq!(st.net_iface.as_deref(), Some("wg0"));
    let br0_hit = hit_of(&st, Act::NetIface(5)).expect("br0 row hit");
    assert!(click(&mut st, &mut s, br0_hit.x + 1, br0_hit.y));
    assert_eq!(st.net_iface.as_deref(), Some("br0"));
    assert!(click(&mut st, &mut s, br0_hit.x + 1, br0_hit.y));
    assert_eq!(st.net_iface, None);

    // 4) Paging on a short viewport (90x20: footer=1 => box h=19 => in_.r.h=17 => solo_tbl_h=5 => 3 visible rows):
    //    cycling `i` to later interfaces pages the table so the pinned interface and its
    //    click target are revealed.
    let p1 = draw_rows(&mut st, 90, 20).join("\n");
    assert!(p1.contains("1-3/8") && p1.contains("eno1") && !p1.contains("vlan20"), "{p1}");
    assert!(hit_of(&st, Act::NetIface(7)).is_none());

    // Cycle `i` 8 times to reach `vlan20` (index 7)
    for _ in 0..8 {
        assert!(st.on_keys(b"i"));
    }
    assert_eq!(st.net_iface.as_deref(), Some("vlan20"));
    let p2 = draw_rows(&mut st, 90, 20).join("\n");
    assert!(p2.contains("6-8/8") && p2.contains("▸ vlan20"), "{p2}");
    let vlan_hit = hit_of(&st, Act::NetIface(7)).expect("paged vlan20 click target");
    let mut s2 = Screen::default();
    s2.resize(90, 20);
    st.draw(&mut s2);
    assert!(click(&mut st, &mut s2, vlan_hit.x + 1, vlan_hit.y));
    assert_eq!(st.net_iface, None, "clicking paged row should unpin vlan20");

    // Privacy level 2 preserves true 1-based interface numbering on later pages (`nic6..nic8`).
    st.net_iface = Some("vlan20".into());
    st.privacy = 2;
    let p2_priv = draw_rows(&mut st, 90, 20).join("\n");
    assert!(p2_priv.contains("▸ nic8") && !p2_priv.contains("nic1"), "{p2_priv}");
}
