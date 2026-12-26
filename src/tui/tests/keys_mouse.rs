use super::*;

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
    // in Live mode mark_at reports nothing
    st.mode = Mode::Live;
    assert!(st.mark_at(40, 80).is_none());
}

/// TUI-5: until a window's history arrives, the graphs' label says so and
/// no energy or cost is given under its name.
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

/// TUI-063: Overlay::Menu must not leak keys to hidden process prompts/filters
/// or the ports view behind the full-screen menu.
#[test]
fn touch_menu_blocks_hidden_proc_and_ports_prompts_and_keys() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    st.pv.want_procs = true;

    // 1) Hidden proc filter + signal menu behind Overlay::Menu
    st.pv.filter_edit = true;
    st.pv.filter = "rust".into();
    st.pv.sig_menu = Some(42);
    st.overlay = Overlay::Menu;

    // Tapping `p` (PRIVACY) toggles privacy instead of typing 'p' into hidden filter
    assert!(st.act(Act::Key(b'p')));
    assert_eq!(st.privacy, 1);
    assert_eq!(st.pv.filter, "rust");
    assert_eq!(st.pv.sig_menu, Some(42));

    // Tapping `+` / `-` (ZOOM) zooms instead of arming a hidden process renice confirmation
    assert!(st.act(Act::Key(b'-')));
    assert_eq!(st.mode, Mode::H1);
    assert!(st.pv.kill_confirm.is_none());

    // Tapping `o` (PROC SCOPE) / `G` (PROC GROUP) toggles settings cleanly without mutating filter
    let scope_before = st.pv.scope_mine;
    let grp_before = st.pv.grouped;
    assert!(st.act(Act::Key(b'o')));
    assert_ne!(st.pv.scope_mine, scope_before);
    assert_eq!(st.pv.filter, "rust");
    assert!(st.act(Act::Key(b'G')));
    assert_ne!(st.pv.grouped, grp_before);
    assert_eq!(st.pv.filter, "rust");

    // Non-menu process keys (`K`, `X`, `t`, `j`, `k`, `/`) do not leak behind Overlay::Menu
    st.pv.filter_edit = false;
    st.pv.sig_menu = None;
    let tree_before = st.pv.tree;
    assert!(!st.on_keys(b"t"));
    assert_eq!(st.pv.tree, tree_before);
    assert!(!st.on_keys(b"/"));
    assert!(!st.pv.filter_edit);
    assert!(!st.on_keys(b"X"));
    assert!(st.pv.sig_menu.is_none());

    // 2) Hidden ports filter behind Overlay::Menu
    st.view = View::Ports;
    st.ports.filter_edit = true;
    st.ports.filter = "ssh".into();
    assert!(st.act(Act::Key(b'p')));
    assert_eq!(st.privacy, 2);
    assert_eq!(st.ports.filter, "ssh");
    assert!(!st.on_keys(b"n"));
    assert_eq!(st.ports.filter, "ssh");
}

/// TUI-064: Overlay::Help and Overlay::Storage block CSI nav keys and mouse drags
/// from scrolling underlying views; Overlay::Menu blocks Left/Right/Shift-Tab.
#[test]
fn overlays_block_csi_nav_drags_and_menu_horizontal_keys() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "remote".into(), addr: "127.0.0.1:9999".into(), ..Default::default() });
    st.view = View::Ports;
    st.ports.scroll.layout(50, 10);
    st.ports.scroll.first = 10;

    for ov in [Overlay::Help, Overlay::Storage] {
        st.overlay = ov;
        assert!(!st.on_keys(b"\x1b[5~"), "PgUp leaked through {ov:?}");
        assert!(!st.on_keys(b"\x1b[6~"), "PgDn leaked through {ov:?}");
        assert!(!st.on_keys(b"\x1b[1;2A"), "Shift+Up leaked through {ov:?}");
        assert!(!st.on_keys(b"\x1b[1;2B"), "Shift+Down leaked through {ov:?}");
        // Mouse press + drag must not scroll ports behind modal
        let _ = st.on_keys(b"\x1b[<0;5;5M\x1b[<32;5;2M\x1b[<0;5;2m");
        assert_eq!(st.ports.scroll.first, 10, "drag scrolled ports behind {ov:?}");
    }

    // Overlay::Menu blocks Left/Right/Shift-Tab
    st.view = View::Host;
    st.mode = Mode::H1;
    st.offset = 3600;
    st.overlay = Overlay::Menu;
    assert!(!st.on_keys(b"\x1b[D"));
    assert!(!st.on_keys(b"\x1b[C"));
    assert!(!st.on_keys(b"\x1b[Z"));
    assert_eq!(st.offset, 3600);
    assert_eq!(st.host_i, 0);
}

/// TUI-036 & TUI-028: sub-hour zoom scrollback offsets show `-30m` instead of `-0h`
/// in both the zoomed footer and the touch menu history header.
#[test]
fn subhour_scroll_offset_formats_minutes_in_footer_and_touch_menu() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.mode = Mode::H1;
    st.offset = 1800; // 30 minutes
    let mut s = Screen::default();
    s.resize(120, 30);
    st.draw(&mut s);
    let foot = screen_row(&s, s.h - 1);
    assert!(foot.contains("1h -30m") && !foot.contains("-0h"), "footer: {foot}");

    st.overlay = Overlay::Menu;
    s.resize(44, 36);
    s.clear();
    st.draw(&mut s);
    let menu = frame_text(&s);
    assert!(menu.contains("HISTORY · 1h -30m") && !menu.contains("-0h"), "touch menu:\n{menu}");
}

/// TUI-080 & TUI-111: Ctrl+C quits while editing the process filter, and an extreme
/// negative `history.oldest.*` timestamp does not overflow in `history_reach`.
#[test]
fn ctrl_c_quits_in_proc_filter_and_negative_oldest_saturates() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    st.pv.want_procs = true;
    st.pv.filter_edit = true;
    assert!(st.on_keys(&[3]));
    assert!(st.quit, "Ctrl+C must quit even while editing process filter");

    st.hist_oldest = Some(i64::MIN);
    assert!(st.history_reach() > 0);
}
