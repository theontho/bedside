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

/// Fixture data for the privacy tests: every name that identifies work
/// holds "zq" (or "/home/u"), so a frame that shows any of it is caught.
#[cfg(feature = "storage")]
const PRIVACY_SECRETS: [&str; 2] = ["zq", "/home/u"];

/// A host with programs started from a home directory, a filesystem mounted
/// in one, a dev build's branch and a status line naming a config file in a
/// home directory.
#[cfg(feature = "storage")]
pub(super) fn privacy_state(cfg: &Config) -> State<'_> {
    use crate::proto::{Conn, Stream};
    let mut st = fake_state(cfg, false);
    fake_panels(&mut st);
    st.build = crate::sys::Build { version: "0.3.0", dev: true, label: "zqbranch-feature", bar: "zqbranch-feature - 5abd27b", time: Some(1_765_565_760) };
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}fs.zqmount=/home/u/zqmount\n").as_bytes());
    // a filesystem mounted in a home directory (its label is its last part)
    st.dir.set("fs.zqmount.size", 1, 500_000);
    st.dir.set("fs.zqmount.used", 1, 120_000);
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
            assert!(s.frame_text().contains(shown), "{name}: {shown}\n{}", s.frame_text());
            st.privacy = lvl;
            for (w, h) in [(200, 55), (120, 40), (80, 24), (50, 30)] {
                s.resize(w, h);
                s.clear();
                st.draw(&mut s);
                let all = s.frame_text();
                for bad in PRIVACY_SECRETS {
                    assert!(!all.to_lowercase().contains(bad), "{name} at privacy {lvl}, {w}x{h}: {bad}\n{all}");
                }
            }
        }
        // the labels show in their place
        s.resize(200, 55);
        st.draw(&mut s);
        let all = s.frame_text();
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
    assert!(s.frame_text().starts_with("gpu-box · ports · 80 listening"), "{}", s.frame_text());
    assert!(hit_of(&st, Act::Key(b'b')).is_some(), "the footer's b back");
    // the filter takes every key, also the view's own and the global ones
    st.on_keys(b"/termshare");
    assert!(st.view == View::Ports && st.ports.filter == "termshare");
    st.draw(&mut s);
    assert!(s.frame_text().starts_with("gpu-box · ports · 24 of 80"), "{}", s.frame_text());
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
    assert!(s.frame_text().contains("listens tcp :22 · udp 127.0.0.1:5353"), "{}", s.frame_text());
    st.pv.detail = false;
    assert!(!st.want_ports());
}

fn fleet_hover_state(cfg: &Config) -> State<'_> {
    let hosts: Vec<Host> = (0..4).map(|i| Host { name: format!("node-{i}"), addr: format!("127.0.0.1:{}", 9000 + i), ..Default::default() }).collect();
    let mut st = State::new(cfg);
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
    st
}

#[test]
fn fleet_hover_motion_scroll_and_esc_clear() {
    let cfg = Config::default();
    let mut st = fleet_hover_state(&cfg);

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

    // Moving outside all Fleet graphs when not hovered triggers NO redraw.
    assert!(!st.on_keys(b"\x1b[<35;1;1M")); // dev bar row 0
    assert_eq!(st.hover, None);
    assert!(!st.on_keys(format!("\x1b[<35;1;{}M", s.h).as_bytes())); // footer row
    assert_eq!(st.hover, None);

    // Moving onto Host 0 graph triggers redraw; moving vertically in same column is a no-op!
    let col = z0.w / 2;
    let mx = z0.x + col + 1;
    let my1 = z0.y + 1;
    let my2 = z0.y + z0.h.min(2);
    assert!(st.on_keys(format!("\x1b[<35;{mx};{my1}M").as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::FleetCard(0), col }));
    assert!(!st.on_keys(format!("\x1b[<35;{mx};{my2}M").as_bytes()), "same (host, graph, col) must not trigger redraw");
    assert!(st.on_keys(format!("\x1b[<35;{};{my1}M", mx + 1).as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::FleetCard(0), col: col + 1 }));

    // Leaving all graphs clears hover cleanly (and moving again outside is a no-op).
    assert!(st.on_keys(b"\x1b[<35;1;1M"));
    assert_eq!(st.hover, None);
    assert!(!st.on_keys(b"\x1b[<35;2;1M"));

    // Wheel scroll scrolls mobile Fleet cards line by line AND clears stale hover;
    // both the 1-line scrolled view and a paged-down card are pixel-accurate!
    assert!(st.on_keys(format!("\x1b[<35;{mx};{my1}M").as_bytes()));
    assert!(st.hover.is_some());
    assert!(st.on_keys(b"\x1b[<65;10;5M"), "wheel down scrolls mobile Fleet cards by 1 line");
    assert_eq!(st.hover, None, "wheel scroll in Fleet must clear stale hover");
    st.draw(&mut s);
    let f_after_wheel = st.fleet.as_ref().unwrap();
    assert!(f_after_wheel.grid.line_mode);
    assert_eq!(f_after_wheel.scroll, 1, "mobile wheel down must scroll 1 line, not a full card");
    let z0_shifted = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(0)).expect("host 0 graph after 1-line scroll");
    assert_eq!(z0_shifted.y + 1, z0.y, "1-line scroll must shift graph zones up by exactly 1 row");
    // PageDown scrolls down into the later cards; hover on a newly scrolled-in card is pixel-accurate.
    assert!(st.on_keys(b"\x1b[6~"));
    st.draw(&mut s);
    let scrolled_first = st.fleet.as_ref().unwrap().grid.first;
    assert!(scrolled_first > 0, "Fleet PageDown should advance past host 0");
    let (vis_hi, vis_z) = st
        .graphs
        .items
        .iter()
        .copied()
        .find_map(|z| match z.kind {
            GraphKind::FleetCard(hi) if hi > 0 => Some((hi, z)),
            _ => None,
        })
        .expect("scrolled-in host card graph");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", vis_z.x + vis_z.w, vis_z.y + 1).as_bytes()));
    assert_eq!(st.hover, Some(GraphHover { kind: GraphKind::FleetCard(vis_hi), col: vis_z.w - 1 }));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let scrolled_txt = s.frame_text();
    let expect_cpu = format!("CPU {:.0}%", 20.0 + vis_hi as f64 * 15.0);
    assert!(scrolled_txt.contains("┆ ") && scrolled_txt.contains(&expect_cpu), "scrolled Fleet card hover expected {expect_cpu}:\n{scrolled_txt}");

    // Esc clears Fleet hover.
    assert!(st.on_esc());
    assert_eq!(st.hover, None);
}

#[test]
fn mobile_fleet_finger_scroll_moves_line_by_line() {
    let cfg = Config::default();
    let mut st = fleet_hover_state(&cfg);
    let mut s = Screen::default();
    // Narrow phone viewport: mobile card line-scroll mode with 4 hosts.
    s.resize(45, 28);
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let g = st.fleet.as_ref().unwrap().grid;
    assert!(g.line_mode && g.scrolls() && g.card_h == fleet::MOBILE_CARD_MIN);
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 0);

    // 1-row finger drag moves exactly 1 terminal line (not 0 and not a whole card).
    assert!(st.on_keys(b"\x1b[<0;10;15M\x1b[<32;10;14M\x1b[<0;10;14m"));
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 1);
    assert_eq!(st.view, View::Fleet);

    // 4-row finger drag up advances by 4 more lines (total 5 lines).
    assert!(st.on_keys(b"\x1b[<0;10;16M\x1b[<32;10;12M\x1b[<0;10;12m"));
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 5);

    // 1 wheel down / wheel up moves 1 line each way.
    assert!(st.on_keys(b"\x1b[<65;10;10M"));
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 6);
    assert!(st.on_keys(b"\x1b[<64;10;10M"));
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 5);

    // At scroll=5 (host 0 occupies virtual rows 0..12, host 1 rows 12..24),
    // tapping the visible bottom half of host 0 opens host 0, and tapping host 1 opens host 1.
    st.draw(&mut s);
    let h0 = hit_of(&st, Act::Host(0)).expect("host 0 visible");
    let h1 = hit_of(&st, Act::Host(1)).expect("host 1 visible");
    assert_eq!(h0.h, fleet::MOBILE_CARD_MIN - 5);
    assert_eq!(h1.y, h0.y + h0.h);
    assert!(click(&mut st, &mut s, h1.x + 2, h1.y + 1));
    assert_eq!(st.view, View::Host);
    assert_eq!(st.host_i, 1);

    // Every single line offset renders with zero clipping.
    st.view = View::Fleet;
    let max_sc = st.fleet.as_ref().unwrap().grid.max_scroll();
    for sc in 0..=max_sc {
        st.fleet.as_mut().unwrap().scroll = sc;
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at mobile line scroll {sc}/{max_sc}");
    }

    // Resizing from mobile line-scroll (top of host 2) to a compact mobile
    // viewport (e.g. phone keyboard up) preserves host 2 at the top, and
    // resizing to a scrolling desktop 2-col card viewport maps host 2 to row 1
    // and back to host 2 on return to mobile.
    st.fleet.as_mut().unwrap().scroll = 2 * fleet::MOBILE_CARD_MIN;
    st.draw(&mut s);
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 2 * fleet::MOBILE_CARD_MIN);
    s.resize(45, 18);
    st.fleet.as_mut().unwrap().layout = fleet::table::Layout::Cards;
    st.draw(&mut s);
    let kg = st.fleet.as_ref().unwrap().grid;
    assert!(kg.line_mode && kg.card_h == fleet::CARD_MIN);
    assert_eq!(st.fleet.as_ref().unwrap().scroll, (2 * fleet::CARD_MIN).min(kg.max_scroll()));
    s.resize(45, 28);
    st.draw(&mut s);
    st.fleet.as_mut().unwrap().scroll = 2 * fleet::MOBILE_CARD_MIN;
    st.draw(&mut s);
    s.resize(80, 10);
    st.draw(&mut s);
    let dg = st.fleet.as_ref().unwrap().grid;
    assert!(!dg.line_mode && dg.scrolls() && dg.cols == 2 && dg.max_first() >= 1);
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 1);
    s.resize(45, 28);
    st.draw(&mut s);
    assert!(st.fleet.as_ref().unwrap().grid.line_mode);
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 2 * fleet::MOBILE_CARD_MIN);

    // End followed by Down in one input batch (before redraw) must select the
    // newly visible host at the bottom rather than jumping back to host 0.
    st.fleet.as_mut().unwrap().scroll = 0;
    st.fleet.as_mut().unwrap().drop_cursor();
    st.draw(&mut s);
    let max_sc = st.fleet.as_ref().unwrap().grid.max_scroll();
    assert!(st.on_keys(b"\x1b[F\x1b[B"));
    let expect_first = max_sc / fleet::MOBILE_CARD_MIN;
    assert_eq!(st.fleet.as_ref().unwrap().picked(), Some(expect_first));
    assert!(st.fleet.as_ref().unwrap().scroll >= expect_first * fleet::MOBILE_CARD_MIN);
}

#[test]
fn scroll_speed_matches_across_mobile_screens_and_uses_desktop_speed_on_desktop() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    // Add enough hosts to scroll Fleet table, Fleet period, and Fleet cards.
    for i in 1..30 {
        st.hosts.push(Host { name: format!("h{i}"), addr: "/nonexistent-h".into(), ..Default::default() });
    }
    let now = sys::now();
    let mut fl = fleet::Fleet::new(&st.hosts);
    for i in 0..st.hosts.len() {
        fleet::tests::seed_hover_host(&mut fl, i, if i % 2 == 0 { b'g' } else { b'n' }, (i as u32) + 1, now, 25.0, 10.0);
    }
    st.fleet = Some(Box::new(fl));
    // Add enough ports and sensors so Ports view and Solo Sensors scroll too.
    st.ports.on_ports(super::fixtures::GPU_PORTS.as_bytes());
    let mut sensors_buf = String::from("t=1000\n\n");
    for i in 0..30 {
        sensors_buf.push_str(&format!("cpu\tCore {i:02}\t°C\t{:.1}\t-\n", 40.0 + i as f64));
    }
    st.pv.on_sensors(sensors_buf.as_bytes());

    let mut s = Screen::default();

    // --- MOBILE (45x28): every screen scrolls by MOBILE_WHEEL_LINES (1) per wheel/swipe ---
    s.resize(45, 28);

    // 1. Mobile Host view page
    st.view = View::Host;
    st.vscroll = 0;
    st.draw(&mut s);
    assert!(st.vmax > 5);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.vscroll, input::MOBILE_WHEEL_LINES, "mobile host page must scroll 1 line");

    // 2. Mobile Solo Sensors
    st.focus_panel = Some(btop::BOX_SENSORS);
    st.pv.sensor_scroll = 0;
    st.draw(&mut s);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.pv.sensor_scroll, input::MOBILE_WHEEL_LINES, "mobile solo sensors must scroll 1 line");
    st.focus_panel = None;

    // 3. Mobile Ports view
    st.view = View::Ports;
    st.draw(&mut s);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.ports.scroll.first, input::MOBILE_WHEEL_LINES, "mobile ports must scroll 1 line");

    // 4. Mobile Fleet cards (line_mode)
    st.view = View::Fleet;
    st.fleet.as_mut().unwrap().layout = fleet::table::Layout::Cards;
    st.fleet.as_mut().unwrap().scroll = 0;
    st.draw(&mut s);
    assert!(st.fleet.as_ref().unwrap().grid.line_mode);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.fleet.as_ref().unwrap().scroll, input::MOBILE_WHEEL_LINES, "mobile fleet cards must scroll 1 line");

    // 5. Mobile Fleet table
    st.fleet.as_mut().unwrap().layout = fleet::table::Layout::Auto;
    st.draw(&mut s);
    assert!(st.fleet.as_ref().unwrap().table_on);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.fleet.as_ref().unwrap().tscroll.first, input::MOBILE_WHEEL_LINES, "mobile fleet table must scroll 1 line");

    // 6. Mobile Touch Menu opened from both Fleet and Host views
    for v in [View::Fleet, View::Host] {
        st.view = v;
        st.overlay = Overlay::Menu;
        st.menu_scroll = 0;
        st.draw(&mut s);
        if st.menu_vmax > 0 {
            assert!(st.on_keys(b"\x1b[<65;10;5M"));
            assert_eq!(st.menu_scroll, input::MOBILE_WHEEL_LINES, "mobile touch menu from {v:?} must scroll 1 line");
        }
        st.overlay = Overlay::None;
    }

    // --- DESKTOP (80x24): desktop-friendly WHEEL_LINES (3) on line views, 1 card row on cards ---
    s.resize(80, 24);

    // 1. Desktop Host view page -> WHEEL_LINES (3)
    st.view = View::Host;
    st.vscroll = 0;
    st.draw(&mut s);
    assert!(st.vmax > 5);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.vscroll, input::WHEEL_LINES, "desktop host page must scroll WHEEL_LINES");

    // 2. Desktop Solo Sensors -> WHEEL_LINES (3)
    st.focus_panel = Some(btop::BOX_SENSORS);
    st.pv.sensor_scroll = 0;
    st.draw(&mut s);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.pv.sensor_scroll, input::WHEEL_LINES, "desktop solo sensors must scroll WHEEL_LINES");
    st.focus_panel = None;

    // 3. Desktop Ports view -> WHEEL_LINES (3)
    st.view = View::Ports;
    st.ports.scroll.first = 0;
    st.draw(&mut s);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.ports.scroll.first, input::WHEEL_LINES, "desktop ports must scroll WHEEL_LINES");

    // 4. Desktop Fleet table -> WHEEL_LINES (3)
    st.view = View::Fleet;
    st.fleet.as_mut().unwrap().layout = fleet::table::Layout::Auto;
    st.fleet.as_mut().unwrap().tscroll.first = 0;
    st.draw(&mut s);
    assert!(st.fleet.as_ref().unwrap().table_on);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.fleet.as_ref().unwrap().tscroll.first, input::WHEEL_LINES, "desktop fleet table must scroll WHEEL_LINES");

    // 5. Desktop Fleet cards -> 1 card row per wheel notch
    st.fleet.as_mut().unwrap().layout = fleet::table::Layout::Cards;
    st.fleet.as_mut().unwrap().scroll = 0;
    st.draw(&mut s);
    assert!(!st.fleet.as_ref().unwrap().grid.line_mode);
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.fleet.as_ref().unwrap().scroll, 1, "desktop fleet cards must scroll 1 card row");
}

#[test]
fn top_alert_bar_explains_selects_cycles_dismisses_and_respects_privacy() {
    let cfg = Config::default();
    let mut st = fleet_hover_state(&cfg);
    // Give node-1 a !DISK alert (D:\ at 95.5%) and node-2 a !SMART + !HELPER alert.
    {
        let fl = st.fleet.as_mut().unwrap();
        let h1_info = "host=win-minipc\nfs.d=D:\\\ninterval=1\n";
        let h2_info = "host=nas-box\nsmart.nvme0=warn(0x04)\nnote.helper=stale (/Library/PrivilegedHelperTools/bedside)\ninterval=1\n";
        fleet::tests::seed_alert_host(fl, 1, h1_info, &[("fs.d.used", 371_685), ("fs.d.size", 389_120), ("fs.d.avail", 17_435)]);
        fleet::tests::seed_alert_host(fl, 2, h2_info, &[]);
    }

    let mut s = Screen::default();
    // 1. Desktop Fleet cards with DEV bar: DEV on row 0, alert bar on row 1,
    // explaining node-1's !DISK with mount, %, used/size, and free space.
    s.resize(120, 28);
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let r0 = s.row_text(0);
    let r1 = s.row_text(1);
    assert!(r0.contains("DEV"), "expected DEV bar on row 0:\n{r0}");
    assert!(
        r1.contains("!DISK") && r1.contains("win-minipc") && r1.contains("D:\\") && r1.contains("95.5%") && r1.contains("1/3 ! ▸") && r1.contains("Esc ×"),
        "expected alert bar on row 1:\n{r1}"
    );

    // 2. Clicking !SMART badge on node-2 selects node-2's alert into the top bar
    // WITHOUT opening node-2 into Host view!
    let a2 = hit_of(&st, Act::Alert(2)).expect("node-2 alert badge must be clickable");
    assert!(click(&mut st, &mut s, a2.x + 1, a2.y));
    assert_eq!(st.view, View::Fleet, "clicking !ALERT badge must not switch to Host view");
    st.draw(&mut s);
    let r1 = s.row_text(1);
    assert!(r1.contains("!SMART") && r1.contains("nas-box") && r1.contains("nvme0: warn(0x04)"), "expected nas-box SMART in alert bar:\n{r1}");

    // 3. Clicking the same badge again cycles node-2's second alert (!HELPER).
    let a2 = hit_of(&st, Act::Alert(2)).expect("node-2 alert badge");
    assert!(click(&mut st, &mut s, a2.x + 1, a2.y));
    st.draw(&mut s);
    let r1 = s.row_text(1);
    assert!(r1.contains("!HELPER") && r1.contains("stale"), "expected nas-box HELPER on second click:\n{r1}");

    // 4. Clicking `1/3 ▸` or pressing `!` cycles across all active alerts.
    let next_hit = hit_of(&st, Act::AlertNext).expect("cycle hit on multi-alert bar");
    assert!(click(&mut st, &mut s, next_hit.x, next_hit.y));
    st.draw(&mut s);
    assert!(s.row_text(1).contains("!DISK"), "expected wrap back to !DISK:\n{}", s.row_text(1));

    // 5. Privacy 1 scrubs hostnames, drive paths, device names, and helper paths.
    st.privacy = 1;
    st.draw(&mut s);
    let p_disk = s.row_text(1);
    assert!(p_disk.contains("!DISK") && p_disk.contains("host 2") && !p_disk.contains("win-minipc") && !p_disk.contains("D:\\"), "{p_disk}");
    assert!(st.on_keys(b"!"));
    st.draw(&mut s);
    let p_smart = s.row_text(1);
    assert!(p_smart.contains("!SMART") && !p_smart.contains("nvme0") && !p_smart.contains("nas-box"), "{p_smart}");
    assert!(st.on_keys(b"!"));
    st.draw(&mut s);
    let p_hlp = s.row_text(1);
    assert!(p_hlp.contains("!HELPER") && !p_hlp.contains("PrivilegedHelperTools"), "{p_hlp}");
    st.privacy = 0;

    // 6. Clicking `×` or pressing `Esc` dismisses the alert bar (stays hidden
    // on redraw); clicking `!DISK` or pressing `!` brings it right back.
    let dismiss = hit_of(&st, Act::AlertDismiss).expect("dismiss hit on alert bar");
    assert!(click(&mut st, &mut s, dismiss.x, dismiss.y));
    st.draw(&mut s);
    assert!(!s.row_text(1).contains("!HELPER") && !s.row_text(1).contains("!DISK"), "bar must stay dismissed:\n{}", s.row_text(1));
    let a1 = hit_of(&st, Act::Alert(1)).expect("node-1 alert badge");
    assert!(click(&mut st, &mut s, a1.x + 1, a1.y));
    st.draw(&mut s);
    assert!(s.row_text(1).contains("!DISK"));
    assert!(st.on_esc());
    st.draw(&mut s);
    assert!(!s.row_text(1).contains("!DISK"));

    // 7. Fleet table also exposes clickable !ALERT cells on warning rows,
    // and narrow mobile viewports draw cleanly with zero clipping.
    st.fleet.as_mut().unwrap().layout = fleet::table::Layout::Table;
    assert!(st.on_keys(b"!"));
    for (w, h) in [(100, 24), (45, 28), (40, 20)] {
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "alert bar clipped at {w}x{h}");
        assert!(hit_of(&st, Act::Alert(1)).is_some() || w < 45);
    }

    // 8. Host view shows the top alert bar automatically for the current host
    // (on row 0 when not a dev build).
    st.build.dev = false;
    st.view = View::Host;
    st.have_data = true;
    st.info.set(b"host=win-minipc\nfs.d=D:\\\n");
    st.dir.set("fs.d.used", 1, 371_685);
    st.dir.set("fs.d.size", 1, 389_120);
    st.dir.set("fs.d.avail", 1, 17_435);
    st.alert_bar = AlertBar::Auto;
    s.resize(90, 24);
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let h0 = s.row_text(0);
    assert!(h0.contains("!DISK") && h0.contains("D:\\") && h0.contains("95.5%"), "expected host alert bar on row 0:\n{h0}");

    // 9. Dual-boot standby sibling (expected offline while its OS sibling is
    // live) must NEVER trigger `!DOWN` in Cards, Table, `o` (show_offline), or
    // Period view (`e`), even if `reconnect_at_ns == 0` or a retry is pending.
    let mb_hosts = vec![
        Host { name: "local".into(), addr: "/nonexistent-0".into(), ..Default::default() },
        Host { name: "win-minipc".into(), addr: "127.0.0.1:9101".into(), machine: "minipc".into(), ..Default::default() },
        Host { name: "lin-minipc".into(), addr: "127.0.0.1:9102".into(), machine: "minipc".into(), ..Default::default() },
        Host { name: "rpi4".into(), addr: "127.0.0.1:9103".into(), disconnected: true, ..Default::default() },
    ];
    let mut st2 = State::new(&cfg);
    st2.build.dev = false;
    st2.hosts = mb_hosts;
    let mut fl2 = fleet::Fleet::new(&st2.hosts);
    let now = sys::now();
    fleet::tests::seed_hover_host(&mut fl2, 0, b'n', 1, now, 10.0, 0.0);
    fleet::tests::seed_hover_host(&mut fl2, 1, b'g', 1, now, 30.0, 10.0);
    fleet::tests::seed_alert_host(
        &mut fl2,
        1,
        "host=win-minipc\nfs.d=D:\\\ninterval=1\n",
        &[("fs.d.used", 371_685), ("fs.d.size", 389_120), ("fs.d.avail", 17_435)],
    );
    fleet::tests::seed_down_host(&mut fl2, 2, 0);
    st2.fleet = Some(Box::new(fl2));
    st2.view = View::Fleet;
    s.resize(110, 24);
    for (label, setup) in [
        (
            "cards",
            (|f: &mut fleet::Fleet| {
                f.period_on = false;
                f.layout = fleet::table::Layout::Cards;
                f.show_offline = false;
            }) as fn(&mut fleet::Fleet),
        ),
        ("show_offline", |f| {
            f.period_on = false;
            f.layout = fleet::table::Layout::Cards;
            f.show_offline = true;
        }),
        ("table", |f| {
            f.period_on = false;
            f.layout = fleet::table::Layout::Table;
            f.show_offline = true;
        }),
        ("period", |f| {
            f.period_on = true;
            f.show_offline = false;
        }),
    ] {
        setup(st2.fleet.as_mut().unwrap());
        st2.alert_bar = AlertBar::Auto;
        s.clipped = 0;
        st2.draw(&mut s);
        assert_eq!(s.clipped, 0, "{label}");
        let top = s.row_text(0);
        assert!(top.contains("!DISK") && top.contains("win-minipc"), "{label}: expected only win-minipc !DISK:\n{top}");
        assert!(!top.contains("!DOWN") && !top.contains("lin-minipc") && !top.contains("rpi4"), "{label}: unexpected standby/disconnected alert:\n{top}");
        assert!(st2.fleet.as_ref().unwrap().host_alerts(2, 0, false, btheme::TempScale::Celsius).is_empty(), "{label}: standby sibling must have no alerts");
        assert!(st2.fleet.as_ref().unwrap().host_alerts(3, 0, false, btheme::TempScale::Celsius).is_empty(), "{label}: disconnected host must have no alerts");
        if label == "period" {
            let foot = s.row_text(s.h - 1);
            assert!(foot.contains("3 hosts") && !foot.contains("4 hosts"), "period footer should match visible hosts:\n{foot}");
        }
    }

    // 10. Startup race: if one dual-boot OS fails (`Down`) while its sibling is
    // still `Connecting`, suppress `!DOWN` and fold the failed sibling so the
    // dialing sibling holds the single slot. Only when BOTH OSes are `Down`
    // does `!DOWN` appear — and with `reconnect_at_ns == 0` it must report
    // `unreachable`, never fabricating `retrying in 1s`.
    {
        let f2 = st2.fleet.as_mut().unwrap();
        f2.period_on = false;
        f2.layout = fleet::table::Layout::Cards;
        f2.show_offline = false;
        fleet::tests::seed_connecting_host(f2, 1);
        fleet::tests::seed_down_host(f2, 2, 0);
        assert_eq!(f2.folded_hosts(), vec![2, 3], "failed sibling folds while other OS is still connecting");
        assert!(f2.all_alerts(0, false, btheme::TempScale::Celsius).is_empty(), "no !DOWN while dual-boot sibling is still connecting");

        // Both OSes down -> genuine box outage, honest `unreachable` (no `retrying in 1s`).
        fleet::tests::seed_down_host(f2, 1, 0);
        let alerts = f2.all_alerts(0, false, btheme::TempScale::Celsius);
        assert_eq!(alerts.len(), 1, "expected 1 alert for the visible down host: {alerts:?}");
        assert_eq!(alerts[0].2.badge, "!DOWN");
        assert_eq!(alerts[0].2.reason, "unreachable");
        assert!(!alerts[0].2.reason.contains("retrying in 1s"));
    }

    // 11. Leaving Fleet remembers online multi-boot OSes so Tab / Shift-Tab
    // skips expected-offline dual-boot siblings (`lin-minipc`), opening that
    // sibling directly stays in quiet standby (0 dials, 0 reconnect timers),
    // and reopening Fleet skips dialing standby siblings until the active OS
    // fails.
    {
        fleet::tests::seed_hover_host(st2.fleet.as_mut().unwrap(), 1, b'g', 1, now, 30.0, 10.0);
        fleet::tests::seed_down_host(st2.fleet.as_mut().unwrap(), 2, 0);
        st2.view = View::Fleet;
        st2.toggle_fleet();
        assert_eq!(st2.view, View::Host);
        assert_eq!(st2.standby_sibling(2), Some(1));
        assert_eq!(st2.standby_sibling(1), None);

        // Tab cycles 0 -> 1 -> 0, skipping both standby `lin-minipc` (2) and disconnected `rpi4` (3).
        st2.host_i = 0;
        assert!(st2.on_keys(b"\t"));
        assert_eq!(st2.host_i, 1);
        assert!(st2.on_keys(b"\t"));
        assert_eq!(st2.host_i, 0);
        assert!(st2.on_keys(b"\x1b[Z"));
        assert_eq!(st2.host_i, 1);

        // Directly selecting the standby sibling in Host view must NOT dial or
        // schedule reconnect retries, and reports standby cleanly.
        st2.host_i = 2;
        st2.connect_host();
        assert!(!st2.connecting && st2.reconnect_at_ns == 0, "standby sibling must not dial or arm retry timer");
        assert!(st2.conn_status().contains("standby") && st2.conn_status().contains("win-minipc"), "{}", st2.conn_status());

        // Pressing `r` on a standby host explicitly clears standby and probes it.
        assert!(st2.on_keys(b"r"));
        assert!(st2.want_connect && st2.standby_sibling(2).is_none());

        // Re-record win-minipc online, reopen Fleet: Fleet dials win-minipc (1)
        // and leaves lin-minipc (2) in paused standby without dialing it, and
        // folds lin-minipc even if it retained cached data (`have = true`) from
        // an earlier session while win-minipc is still Connecting.
        st2.note_host_online(1);
        fleet::tests::seed_hover_host(st2.fleet.as_mut().unwrap(), 2, b'n', 1, now, 10.0, 0.0);
        if cfg!(feature = "net") {
            st2.toggle_fleet();
        } else {
            let f2 = st2.fleet.as_mut().unwrap();
            f2.sync_known_online(&st2.machine_online);
            f2.open();
            st2.view = View::Fleet;
        }
        let f2 = st2.fleet.as_ref().unwrap();
        assert_eq!(f2.hosts_len(), 4);
        assert!(!f2.host_is_connecting_or_live(2), "reopening Fleet must not dial known standby sibling");
        assert!(f2.host_is_connecting_or_live(1), "reopening Fleet must dial the known active sibling");
        assert!(f2.folded_hosts().contains(&2), "remembered standby sibling stays folded while active sibling dials");

        // 12. Alert-bar lifecycle edge cases:
        // - Filtering Fleet immediately updates `all_alerts` on the same frame.
        // - Sorting order changes do NOT reopen a dismissed alert bar.
        // - Dismissing, clearing all alerts, and having the same alert recur
        //   reopens the bar automatically.
        // - If a pinned host's alert clears, the bar falls back to remaining alerts.
        // - Host view surfaces `!AUTH`/`!VERS` even when `have_data == false`.
        let f2 = st2.fleet.as_mut().unwrap();
        fleet::tests::seed_hover_host(f2, 0, b'n', 1, now, 10.0, 0.0);
        fleet::tests::seed_hover_host(f2, 1, b'g', 1, now, 90.0, 10.0);
        fleet::tests::seed_alert_host(f2, 0, "host=local\nnote.helper=stale\ninterval=1\n", &[]);
        fleet::tests::seed_alert_host(
            f2,
            1,
            "host=win-minipc\nfs.d=D:\\\ninterval=1\n",
            &[("fs.d.used", 371_685), ("fs.d.size", 389_120), ("fs.d.avail", 17_435)],
        );
        f2.filter = "local".into();
        let filtered = f2.all_alerts(0, false, btheme::TempScale::Celsius);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, 0);
        f2.filter.clear();

        // Dismiss with 2 alerts, reverse sort order -> still dismissed!
        st2.alert_bar = AlertBar::Auto;
        assert!(st2.on_esc());
        st2.fleet.as_mut().unwrap().sort = Some(fleet::table::Col::Cpu);
        st2.draw(&mut s);
        assert!(s.row_text(0).starts_with('╭') && !s.row_text(0).contains("Esc ×"), "sort reorder must not reopen dismissed bar:\n{}", s.row_text(0));

        // Clear all alerts -> draw reconciles dismissal -> same alerts recur -> bar returns!
        fleet::tests::seed_alert_host(st2.fleet.as_mut().unwrap(), 0, "host=local\ninterval=1\n", &[]);
        fleet::tests::seed_alert_host(st2.fleet.as_mut().unwrap(), 1, "host=win-minipc\ninterval=1\n", &[("fs.d.used", 100), ("fs.d.size", 1000)]);
        st2.draw(&mut s);
        assert_eq!(st2.alert_bar, AlertBar::Auto);
        fleet::tests::seed_alert_host(st2.fleet.as_mut().unwrap(), 0, "host=local\nnote.helper=stale\ninterval=1\n", &[]);
        fleet::tests::seed_alert_host(
            st2.fleet.as_mut().unwrap(),
            1,
            "host=win-minipc\nfs.d=D:\\\ninterval=1\n",
            &[("fs.d.used", 371_685), ("fs.d.size", 389_120), ("fs.d.avail", 17_435)],
        );
        st2.draw(&mut s);
        assert!(s.row_text(0).contains("!DISK") || s.row_text(0).contains("!HELPER"), "recurring alert must reopen bar:\n{}", s.row_text(0));

        // Pin host 1, clear host 1's alert -> bar falls back to host 0's !HELPER.
        st2.alert_bar = AlertBar::Pinned { host_idx: 1, alert_idx: 0 };
        fleet::tests::seed_alert_host(st2.fleet.as_mut().unwrap(), 1, "host=win-minipc\ninterval=1\n", &[("fs.d.used", 100), ("fs.d.size", 1000)]);
        st2.draw(&mut s);
        assert!(s.row_text(0).contains("!HELPER"), "clearing pinned host must fall back to remaining alert:\n{}", s.row_text(0));

        // Host view surfaces `!AUTH` and `!VERS` even without `have_data`.
        st2.toggle_fleet();
        st2.host_i = 1;
        st2.have_data = false;
        st2.alert_bar = AlertBar::Auto;
        st2.auth_err = Some("token rejected".into());
        st2.draw(&mut s);
        assert!(s.row_text(0).contains("!AUTH") && s.row_text(0).contains("token rejected"), "{}", s.row_text(0));
        st2.auth_err = None;
        st2.version_err = Some(proto::VERSION + 1);
        st2.draw(&mut s);
        assert!(s.row_text(0).contains("!VERS"), "{}", s.row_text(0));
        st2.version_err = None;
    }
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

    // Click `⁶proc` title tag on dashboard to zoom full-screen
    let _dash = draw_txt(&mut st, 160, 40);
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
            let txt = draw_txt(&mut st, w, h);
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
fn solo_net_ifaces_includes_vpn_virtual_non_overlapping_and_paged() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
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

    // 1) All 8 interfaces are listed, while aggregate traffic sums ONLY physical (ether + wifi) NICs.
    assert_eq!(st.net_ifaces(), vec!["eno1", "wlan0", "tailscale0", "wg0", "wg1", "br0", "bond0", "vlan20"]);
    let der = st.derive(&|n| st.dir.get(n));
    assert_eq!((der.rx, der.tx), (Some((1024.0 + 2048.0) * 1024.0), Some((512.0 + 256.0) * 1024.0)));

    // 2) Solo net table renders vpn/virtual rows and clicking pins/unpins an interface.
    assert!(st.on_keys(b"M") && st.on_keys(b"4"));
    let mut s = Screen::default();
    s.resize(140, 36);
    st.draw(&mut s);
    let wg0_hit = hit_of(&st, Act::NetIface(3)).expect("wg0 row hit");
    assert!(click(&mut st, &mut s, wg0_hit.x + 1, wg0_hit.y) && st.net_iface.as_deref() == Some("wg0"));
    assert!(click(&mut st, &mut s, wg0_hit.x + 1, wg0_hit.y) && st.net_iface.is_none());

    // 3) Paging on a short viewport reveals later interfaces + privacy 2 keeps 1-based numbering (`nic8`).
    let p1 = draw_rows(&mut st, 90, 20).join("\n");
    assert!(p1.contains("1-3/8") && !p1.contains("vlan20") && hit_of(&st, Act::NetIface(7)).is_none());
    for _ in 0..8 {
        assert!(st.on_keys(b"i"));
    }
    assert_eq!(st.net_iface.as_deref(), Some("vlan20"));
    let p2 = draw_rows(&mut st, 90, 20).join("\n");
    assert!(p2.contains("6-8/8") && p2.contains("▸ vlan20"), "{p2}");
    let vlan_hit = hit_of(&st, Act::NetIface(7)).expect("paged vlan20 click target");
    s.resize(90, 20);
    st.draw(&mut s);
    assert!(click(&mut st, &mut s, vlan_hit.x + 1, vlan_hit.y) && st.net_iface.is_none());

    st.net_iface = Some("vlan20".into());
    st.privacy = 2;
    let p2_priv = draw_rows(&mut st, 90, 20).join("\n");
    assert!(p2_priv.contains("▸ nic8") && !p2_priv.contains("nic1"), "{p2_priv}");
}

/// TUI-078: Privacy level 1 in `draw_cgroups_box` must mask cgroup labels AND omit raw
/// cgroup paths instead of printing `rrow.path` alongside `group 1`.
#[test]
fn cgroups_box_hides_raw_path_at_privacy_1() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    let mut info = st.info.as_str().to_string();
    info.push_str("cg.secret-db=/system.slice/docker-secret-db-99.scope\n");
    st.info.set(info.as_bytes());
    st.dir.set("cg.secret-db.cpu", 10, 420);
    st.dir.set("cg.secret-db.mem", 1, 512);
    st.tracks.sync(&st.dir.names);
    st.pv.units_mode = true;
    st.focus_panel = Some(btop::BOX_PROCS);

    st.privacy = 0;
    let p0 = draw_txt(&mut st, 120, 24);
    assert!(p0.contains("secret-db") && p0.contains("/system.slice/docker-secret"), "privacy 0 should show cgroup path:\n{p0}");

    st.privacy = 1;
    let p1 = draw_txt(&mut st, 120, 24);
    assert!(p1.contains("group 1"), "privacy 1 should show anonymized group label:\n{p1}");
    assert!(!p1.contains("secret-db") && !p1.contains("/system.slice") && !p1.contains("docker-secret"), "privacy 1 leaked raw cgroup path:\n{p1}");
}
