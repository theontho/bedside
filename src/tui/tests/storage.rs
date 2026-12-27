use super::*;
use crate::storageplan::{NO_LIMIT, Total};

/// A config whose data directory is a scratch one (the storage page
/// measures the local host's files), with a few days of files: raw hours,
/// 1m days and 15m weeks.
pub(super) fn storage_cfg(tag: &str) -> (crate::store::TmpDir, Config) {
    let dir = crate::store::TmpDir::new(tag);
    let data = dir.0.join("data");
    let now = sys::now();
    let put = |sub: &str, name: String, size: usize| {
        let d = data.join(sub);
        sys::mkdirp(&d).unwrap();
        // Sparse file with exact metadata().len(): budget::usage only stats sizes.
        std::fs::File::create(d.join(name)).unwrap().set_len(size as u64).unwrap();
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
        st.storage.choice = Some(crate::storageplan::Choice::current(input));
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
    // raw's 30 d by hand (90M) under ★auto: it keeps them, the others share the rest
    assert!(screen_has(&s, "disk limit ‹ 256M ★auto ›") && screen_has(&s, "★ 512M recommended"), "{}", s.frame_text());
    assert!(screen_has(&s, "30 days") && screen_has(&s, "90 MiB") && screen_has(&s, " set "), "raw: 3 MiB a day, 30 d by hand\n{}", s.frame_text());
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
    assert!(screen_has(&s, "disk limit ‹ 64M ›") && screen_has(&s, "unsaved"), "{}", s.frame_text());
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
    assert!(screen_has(&s, "(set by every minute ") && screen_has(&s, "unsaved"), "{}", s.frame_text());
    // Enter: the summary; Esc goes back to editing, q would discard it all
    assert!(st.on_keys(b"\r") && st.storage.confirm);
    s.clear();
    st.draw(&mut s);
    assert!(
        screen_has(&s, "apply to gpu-box:") && screen_has(&s, "disk limit: 256M ★auto → ") && screen_has(&s, "every minute: "),
        "summary\n{}",
        s.frame_text()
    );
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
    st.draw(&mut s);
    let default = s.frame_text();
    assert!(screen_has(&s, "disk limit ‹ 256M ★auto ›") && screen_has(&s, "auto caps at 256M (512M recommended for "), "{default}");
    assert!(screen_has(&s, "7 days") && screen_has(&s, "a limit, not reserved") && screen_has(&s, "goes back"), "{default}");
    assert_eq!(st.storage.choice.unwrap().total, Total::Auto);
    assert!(!st.storage.dirty());
    assert!(st.hits.has(Act::StorageNotch(5)) && screen_has(&s, "256M") && screen_has(&s, "512M"));
    // to 8G: every row at its ceiling, the limit stops below it
    assert!(st.act(Act::StorageNotch(10)));
    s.clear();
    st.draw(&mut s);
    let eight = s.frame_text();
    assert!(screen_has(&s, "1 year") && screen_has(&s, "50 years") && screen_has(&s, "every row at its ceiling"), "{eight}");
    assert!(st.on_keys(b"\r"));
    s.clear();
    st.draw(&mut s);
    let review = s.frame_text();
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

/// `storageview::View` caches `summary(i, &ch)` across repeated frames (such as
/// 1 s live ticks while the confirm review screen is open) and automatically
/// invalidates when edits or input facts change.
#[cfg(feature = "storage")]
#[test]
fn storage_summary_cache_computes_once_per_edit_and_matches_fresh_summary() {
    let (_dir, cfg) = storage_cfg("tui-storage-sumcache");
    let mut st = fake_state(&cfg, false);
    assert!(st.on_keys(b"?S"));
    ensure_spacious_storage_fs(&mut st);

    // Edit disk limit and open confirm review.
    assert!(st.on_keys(b"-"));
    assert!(st.on_keys(b"\r") && st.storage.confirm);
    let mut s = Screen::default();
    s.resize(100, 30);
    assert_eq!(st.storage.summary_computes(), 0);

    // 10 consecutive draws (previously 20 summary() calls!) compute summary() exactly ONCE.
    for _ in 0..10 {
        s.clear();
        st.draw(&mut s);
    }
    assert_eq!(st.storage.summary_computes(), 1, "confirm screen must compute summary once across idle ticks");
    let fresh1 = storageview::summary(st.storage.input.as_ref().unwrap(), st.storage.choice.as_ref().unwrap());
    let frame1 = s.frame_text();
    assert!(frame1.contains(&fresh1[0][..24]), "rendered review matches fresh summary:\n{frame1}");

    // Leave review, edit another notch, re-enter review -> recomputes exactly once more.
    assert!(st.on_keys(b"n-"));
    assert!(st.on_keys(b"\r") && st.storage.confirm);
    for _ in 0..10 {
        s.clear();
        st.draw(&mut s);
    }
    assert_eq!(st.storage.summary_computes(), 2, "new edit invalidates cache once");
    let fresh2 = storageview::summary(st.storage.input.as_ref().unwrap(), st.storage.choice.as_ref().unwrap());
    let frame2 = s.frame_text();
    assert!(frame2.contains(&fresh2[0][..24]), "updated review matches fresh summary:\n{frame2}");
    assert_ne!(fresh1, fresh2);

    // Direct mutation to input.now invalidates cache automatically even without helper calls.
    st.storage.input.as_mut().unwrap().now += 3600;
    s.clear();
    st.draw(&mut s);
    assert_eq!(st.storage.summary_computes(), 3);
}

/// Interactive storage modal opens and applies asynchronously without blocking
/// the UI thread, and discards stale replies on Esc/q close or host switch.
#[cfg(all(unix, feature = "storage"))]
#[test]
fn storage_modal_async_open_apply_and_stale_cancellation() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Keep the socket path short for macOS's 104-byte `SUN_LEN` limit under `$TMPDIR`.
    let dir = crate::store::TmpDir::new("sa");
    let sock = dir.0.join("s.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let now = sys::now();
    let storage_payload = format!(
        "now={now}\ndata=/tmp/d\nconfig=/tmp/c.toml\nfs.mount=/\nfs.size={}\nfs.free={}\n\
         store.raw=10485760,3145728,2592000,,10\nstore.1m=1048576,307200,63072000,,5\n\
         store.15m=102400,20480,315360000,,2\nstore.total=11636736,3473408,,268435456,17\n\
         auto=raw,1m,15m\nauto.retention=raw,1m,15m\nauto.total=1\ninterval_ms=1000\n",
        2u64 << 40,
        1u64 << 40
    );

    let srv = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut cli, _)) => {
                    let payload = storage_payload.clone();
                    std::thread::spawn(move || {
                        // macOS/BSD inherit `O_NONBLOCK` from the listening socket.
                        let _ = cli.set_nonblocking(false);
                        let _ = cli.set_read_timeout(Some(std::time::Duration::from_millis(500)));
                        let mut hdr = [0u8; 5];
                        while cli.read_exact(&mut hdr).is_ok() {
                            let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
                            let ty = hdr[4];
                            let mut body = vec![0u8; len.saturating_sub(1)];
                            if !body.is_empty() && cli.read_exact(&mut body).is_err() {
                                break;
                            }
                            let mut resp_buf = Vec::new();
                            if ty == b'a' {
                                crate::proto::auth::challenge_frame(&mut resp_buf, crate::proto::auth::Mode::Off, None);
                            } else if ty == proto::req::STORAGE {
                                std::thread::sleep(std::time::Duration::from_millis(120));
                                let at = proto::begin(&mut resp_buf, resp::STORAGE);
                                resp_buf.extend_from_slice(payload.as_bytes());
                                proto::end(&mut resp_buf, at);
                            } else if ty == proto::req::SET_STORAGE {
                                std::thread::sleep(std::time::Duration::from_millis(120));
                                proto::empty_frame(&mut resp_buf, resp::RELOADED);
                            } else {
                                proto::empty_frame(&mut resp_buf, resp::ERR);
                            }
                            if cli.write_all(&resp_buf).is_err() {
                                break;
                            }
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let cfg = Config { data_dir: dir.0.join("data"), config_path: dir.0.join("config.toml"), ..Config::default() };
    let mut st = fake_state(&cfg, false);
    let (mut wake_r, wake_w) = LocalStream::pair().unwrap();
    wake_r.set_nonblocking(true).unwrap();
    st.tty = true;
    st.wake = Some(wake_w);
    st.persist_cfg = Some(cfg.config_path.clone());
    st.hosts[0].addr = sock.to_string_lossy().into_owned();
    st.hosts.push(Host { name: "remote".into(), addr: "192.0.2.9:7777".into(), ..Default::default() });
    st.info.set(b"host=slow\ninterval=1\nstorage_cfg=1\n");

    // 1. Opening `? -> S` returns immediately (< 60 ms despite 120 ms server stall) and draws "loading storage…".
    let t0 = std::time::Instant::now();
    st.open_storage();
    assert!(t0.elapsed() < std::time::Duration::from_millis(60), "open_storage blocked UI thread: {:?}", t0.elapsed());
    assert_eq!(st.overlay, Overlay::Storage);
    assert_eq!(st.storage.busy, Some("loading storage…"));
    assert!(!st.storage.editable());
    let mut s = Screen::default();
    s.resize(100, 24);
    st.draw(&mut s);
    let loading_txt = s.frame_text();
    assert!(loading_txt.contains("loading storage…") && !loading_txt.contains("read-only"), "{loading_txt}");

    // 2. Closing via Esc before the reply arrives cancels the request and discards stale reply.
    assert!(st.on_esc() && st.overlay == Overlay::None && st.storage.busy.is_none());
    std::thread::sleep(std::time::Duration::from_millis(160));
    assert!(!st.poll_storage());
    assert!(st.storage.input.is_none(), "stale reply must be discarded after Esc");

    // 3. Reopening and switching host before reply arrives discards the stale reply.
    st.open_storage();
    assert_eq!(st.storage.busy, Some("loading storage…"));
    st.switch_host(1);
    std::thread::sleep(std::time::Duration::from_millis(160));
    assert!(!st.poll_storage());
    assert!(st.storage.input.is_none(), "stale reply must be discarded after host switch");

    // 4. Reopening on host 0 completes asynchronously, wakes pipe, and supports non-blocking apply (`y`).
    st.host_i = 0;
    st.want_connect = false;
    st.open_storage();
    assert!(st.wait_storage(2000), "async load reply applied");
    assert!(st.storage.busy.is_none() && st.storage.editable());
    let mut wb = [0u8; 16];
    let _ = wake_r.read(&mut wb);

    assert!(st.on_keys(b"-"));
    assert!(st.on_keys(b"\r") && st.storage.confirm);
    st.draw(&mut s);
    let t_apply = std::time::Instant::now();
    assert!(st.on_keys(b"y"));
    assert!(t_apply.elapsed() < std::time::Duration::from_millis(60), "storage_apply blocked UI thread: {:?}", t_apply.elapsed());
    assert_eq!(st.storage.busy, Some("applying…"));
    assert!(st.wait_storage(2000), "async apply reply applied");
    assert!(st.storage.busy.is_none() && st.storage.msg.starts_with("applied:"), "{}", st.storage.msg);

    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}
