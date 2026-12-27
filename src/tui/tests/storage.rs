use super::*;
use crate::storageplan::Total;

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

#[cfg(feature = "storage")]
#[test]
fn storage_page_edits_the_local_config_and_stays_inside() {
    let (dir, cfg) = storage_cfg("tui-storage");
    let mut st = fake_state(&cfg, false);
    let file = dir.0.join("config.toml");
    let initial = "# mine\nstyle = \"btop\"\n[retention]\nraw = 30   # a month\n";
    std::fs::write(&file, initial).unwrap();
    st.persist_cfg = Some(file.clone());
    assert!(st.on_keys(b"?S"));
    ensure_spacious_storage_fs(&mut st);
    assert!(st.overlay == Overlay::Storage && st.storage.editable());

    let mut s = Screen::default();
    s.resize(100, 30);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "disk limit ‹ 256M ★auto ›") && screen_has(&s, "30 days") && screen_has(&s, " set "));

    // Edit limit and two rows; limit becomes their sum.
    assert!(st.on_keys(b"\x1b[D") && st.storage.choice.unwrap().total == Total::Size(128 << 20));
    assert!(st.act(Act::StorageNotch(7)) && st.storage.choice.unwrap().total == Total::Size(1 << 30));
    assert!(st.on_keys(b"j+j\t-"));
    let p = st.storage.plan().unwrap();
    let sum: f64 = p.rows.iter().map(|r| r.proj).sum();
    let shown = Some(((sum / (1 << 20) as f64).ceil() as u64) << 20);
    assert_eq!(p.total, shown);

    // Enter -> confirm review; Esc cancels without writing; `y` before review frame or on clipped review writes nothing.
    assert!(st.on_keys(b"\r") && st.storage.confirm);
    assert!(st.on_esc() && !st.storage.confirm && std::fs::read_to_string(&file).unwrap() == initial);
    assert!(st.on_keys(b"\ry") && st.storage.confirm && std::fs::read_to_string(&file).unwrap() == initial);
    s.resize(60, 11);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "do not fit") && st.on_keys(b"y") && st.storage.confirm);

    // Full review frame -> `y` writes config preserving comments and marking auto rows.
    s.resize(100, 30);
    s.clear();
    st.draw(&mut s);
    assert!(st.on_keys(b"y") && st.storage.msg.starts_with("saved to"));
    let out = std::fs::read_to_string(&file).unwrap();
    assert!(out.starts_with("# mine\nstyle = \"btop\"\n[retention]\nraw = "), "{out}");
    assert!(out.contains(&format!("\ntotal = \"{}\"\n", crate::budget::fmt_size(shown.unwrap()))), "{out}");
    assert!(out.contains("\n15m = ") && out.contains("   # auto\n"), "{out}");
    assert!(!st.storage.dirty() && st.storage.choice.unwrap().set == [true, true, false]);
    assert!(st.on_keys(b"q") && st.overlay != Overlay::Storage);

    // Remote host is read-only and never edits the local config file.
    st.hosts.push(Host { name: "nas".into(), addr: "192.0.2.9:7777".into(), ..Default::default() });
    st.host_i = 1;
    let info = format!(
        "{}store.raw=9646899,2306867,2592000,,102\nstore.1m=2306867,207564,63072000,,31\nstore.15m=239718,6553,315360000,,6\nstore.total=12193484,2520984,,,139\n",
        st.info.as_str()
    );
    st.info.set(info.as_bytes());
    assert!(st.on_keys(b"?S") && !st.storage.editable());
    assert!(st.on_keys(b"+\ry") && std::fs::read_to_string(&file).unwrap() == out);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "read-only") && !screen_has(&s, "‹"));
    st.info.set(b"host=nas\n");
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "does not report storage"));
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

/// Interactive storage modal opens and applies asynchronously without blocking
/// the UI thread, and discards stale replies on Esc/q close or host switch.
#[cfg(all(unix, feature = "storage"))]
#[test]
fn storage_modal_async_open_apply_and_stale_cancellation() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    // Keep the Unix socket path under `/tmp` so macOS stays well below its 104-byte `SUN_LEN`.
    let dir = std::path::PathBuf::from(format!("/tmp/bs-sa-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    crate::sys::mkdirp(&dir).unwrap();
    let dir = crate::store::TmpDir(dir);
    let sock = dir.0.join("s.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let gate_rx = Arc::new(std::sync::Mutex::new(gate_rx));
    let (req_tx, req_rx) = mpsc::channel::<u8>();
    let (sent_tx, sent_rx) = mpsc::channel::<()>();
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
                    let gate_rx = Arc::clone(&gate_rx);
                    let req_tx = req_tx.clone();
                    let sent_tx = sent_tx.clone();
                    std::thread::spawn(move || {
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
                                if cli.write_all(&resp_buf).is_err() {
                                    break;
                                }
                                continue;
                            }
                            let _ = req_tx.send(ty);
                            if gate_rx.lock().unwrap().recv().is_err() {
                                break;
                            }
                            if ty == proto::req::STORAGE {
                                let at = proto::begin(&mut resp_buf, resp::STORAGE);
                                resp_buf.extend_from_slice(payload.as_bytes());
                                proto::end(&mut resp_buf, at);
                            } else if ty == proto::req::SET_STORAGE {
                                proto::empty_frame(&mut resp_buf, resp::RELOADED);
                            } else {
                                proto::empty_frame(&mut resp_buf, resp::ERR);
                            }
                            let _ = cli.write_all(&resp_buf);
                            let _ = sent_tx.send(());
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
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

    let wait_wake = |r: &mut LocalStream| {
        let mut pfds = [sys::PollFd::read(r)];
        assert!(sys::poll(&mut pfds, 2000) > 0, "expected async wake");
        let mut wb = [0u8; 16];
        let _ = r.read(&mut wb);
    };

    // 1. Opening `? -> S` returns while the server is still gated (proves non-blocking) and draws "loading storage…".
    st.open_storage();
    assert_eq!(req_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), proto::req::STORAGE);
    assert_eq!((st.overlay, st.storage.busy, st.storage.editable()), (Overlay::Storage, Some("loading storage…"), false));
    let mut s = Screen::default();
    s.resize(100, 24);
    st.draw(&mut s);
    assert!(s.frame_text().contains("loading storage…"));

    // 2. Closing via Esc before the server replies discards the late reply.
    assert!(st.on_esc() && st.overlay == Overlay::None && st.storage.busy.is_none());
    gate_tx.send(()).unwrap();
    sent_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
    wait_wake(&mut wake_r);
    assert!(!st.poll_storage() && st.storage.input.is_none());

    // 3. Reopening and switching host before reply arrives discards the late reply.
    st.open_storage();
    assert_eq!(req_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), proto::req::STORAGE);
    st.switch_host(1);
    gate_tx.send(()).unwrap();
    sent_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
    wait_wake(&mut wake_r);
    assert!(!st.poll_storage() && st.storage.input.is_none());

    // 4. Reopening on host 0 completes asynchronously and supports non-blocking apply (`y`).
    st.host_i = 0;
    st.want_connect = false;
    st.open_storage();
    assert_eq!(req_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), proto::req::STORAGE);
    gate_tx.send(()).unwrap();
    assert!(st.wait_storage(2000) && st.storage.busy.is_none() && st.storage.editable());
    let mut wb = [0u8; 16];
    let _ = wake_r.read(&mut wb);

    assert!(st.on_keys(b"-\r") && st.storage.confirm);
    st.draw(&mut s);
    assert!(st.on_keys(b"y") && st.storage.busy == Some("applying…"));
    assert_eq!(req_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), proto::req::SET_STORAGE);
    gate_tx.send(()).unwrap();
    assert!(st.wait_storage(2000) && st.storage.busy.is_none() && st.storage.msg.starts_with("applied:"));

    stop.store(true, Ordering::Relaxed);
    drop(gate_tx);
    let _ = srv.join();
}
