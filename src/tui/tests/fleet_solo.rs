use super::*;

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

/// Fixture data for the privacy tests: every name that identifies work
/// holds "zq" (or "/home/u"), so a frame that shows any of it is caught.
const PRIVACY_SECRETS: [&str; 2] = ["zq", "/home/u"];

/// A host with programs started from a home directory, a filesystem mounted
/// in one, a dev build's branch and a status line naming a config file in a
/// home directory.
pub(super) fn privacy_state(cfg: &Config) -> State<'_> {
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
