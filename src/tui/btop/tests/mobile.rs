use super::*;

/// What the views without boxes and the touch dock show is masked too.
#[test]
fn the_ticker_and_the_touch_dock_mask_what_privacy_hides() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    for (w, h) in [(120, 5), (44, 42)] {
        s.resize(w, h);
        for privacy in [0, 1] {
            st.privacy = privacy;
            st.status = "failed: /home/u/zq".into();
            s.clear();
            st.draw(&mut s);
            assert_eq!(screen_has(&s, "/home/u"), privacy == 0, "{w}x{h} at privacy {privacy}");
        }
    }
    st.status.clear();
    st.net_iface = Some("eno1".into());
    st.overlay = Overlay::Menu;
    for (privacy, shown) in [(1, true), (2, false)] {
        st.privacy = privacy;
        s.resize(60, 80);
        s.clear();
        st.draw(&mut s);
        assert_eq!(screen_has(&s, "eno1"), shown, "privacy {privacy}");
        assert!(screen_has(&s, "NET IFACE"));
    }
}

/// The dock's middle tile keeps its name down to 16 columns.
#[test]
fn the_touch_dock_names_the_menu_at_every_width() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    for w in 16..64 {
        s.resize(w, 30);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert!(screen_has(&s, "MENU") && s.clipped == 0, "{w} columns:\n{}", screen_lines(&s).join("\n"));
    }
}

#[cfg(feature = "net")]
#[test]
fn mobile_bare_layout_and_keyboard_free_tap_targets() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "nas".into(), addr: "/nonexistent".into(), ..Default::default() });
    let mut s = Screen::default();
    for (w, h) in [(45, 49), (49, 45)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "{w}x{h}");
        // Borderless bare mode: top rule starts with '─', no side '│'
        assert_eq!(s.back[0].ch, '─', "{w}x{h}");
        assert_ne!(s.back[w].ch, '│', "{w}x{h}");
        // 3-row bottom dock exposes FLEET, MENU, and NEXT host tap zones
        let menu_hit = st.hits.items.iter().find(|t| t.act == Act::TouchMenu).expect("TouchMenu hit");
        assert!(menu_hit.w >= 15 && menu_hit.h == 3, "{w}x{h} {menu_hit:?}");
        assert!(st.hits.has(Act::Key(b'f')) && st.hits.has(Act::Key(b'\t')));
    }
    // Tap MENU -> full-screen big-button touch deck (zero clipping)
    assert!(st.act(Act::TouchMenu));
    assert!(st.overlay == Overlay::Menu);
    s.resize(45, 49);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "FLEET VIEW") && screen_has(&s, "CLOSE"));
    assert!(!screen_has(&s, "ALL OPTIONS"));
    let fleet_hit = st.hits.items.iter().find(|t| t.act == Act::MenuDo(b'f')).expect("fleet tile");
    assert!(fleet_hit.w >= 18 && fleet_hit.h >= 3, "{fleet_hit:?}");
    assert!(st.hits.has(Act::HelpOpt(0)) && st.hits.has(Act::HelpOpt(6)) && st.hits.has(Act::Quit));
    // Tap GRAPH STYLE inside touch menu -> auto-persists to config.toml!
    let dir = crate::store::TmpDir::new("tui-save");
    let cfg_file = dir.0.join("config.toml");
    std::fs::write(&cfg_file, "interval = 2\n").unwrap();
    st.persist_cfg = Some(cfg_file.clone());
    assert!(st.act(Act::HelpOpt(0)));
    assert_eq!(st.look.opts().graph_symbol, graph::Symbol::Block);
    let loaded = crate::config::load(Some(cfg_file.to_str().unwrap())).unwrap();
    assert_eq!(crate::tui::btheme::opts_from_entries(&loaded.btop_entries).0.graph_symbol, graph::Symbol::Block);
    assert_eq!(loaded.interval, 2);
    // Tap THEME -> next built-in palette, applied live and saved by name
    assert!(st.hits.has(Act::HelpOpt(12)));
    assert!(st.act(Act::HelpOpt(12)));
    assert_eq!(st.look.theme_name(), "dark");
    assert_eq!(st.look.theme().main_bg, btheme::DARK_THEME.main_bg);
    let loaded = crate::config::load(Some(cfg_file.to_str().unwrap())).unwrap();
    assert_eq!(btheme::resolve_theme(&loaded.theme_entries), btheme::DARK_THEME);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    // Tap FLEET VIEW -> closes menu and opens fleet view
    assert!(st.act(Act::MenuDo(b'f')));
    assert!(st.overlay != Overlay::Menu && st.view == View::Fleet);
    // Short phone viewport when on-screen keyboard pops up (45x20, 49x22):
    // stays Narrow with dock, and menu scrolls smoothly to reach all tiles!
    st.view = View::Host;
    st.overlay = Overlay::Menu;
    st.menu_scroll = 0;
    s.resize(45, 20);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(st.menu_vmax > 0);
    // Scroll down to bottom via swipe/wheel/PageDown nav
    while st.menu_scroll < st.menu_vmax {
        assert!(st.act(Act::Nav(crate::tui::Nav::PageDown)));
    }
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "PANELS") && st.hits.has(Act::HelpPanel(BOX_PROCS)));
}

#[test]
fn mobile_graphs_are_tall_and_layout_is_clean() {
    let cfg = Config::default();
    let mut s = Screen::default();
    for mac in [false, true] {
        let mut st = fake_state_extras(&cfg, mac);
        fake_panels(&mut st);
        st.info.set(st.info.as_str().replace("host=mac\n", "host=MacBookPro\n").as_bytes());
        for gpu_box in [None, Some(true)] {
            st.panel_show[BOX_GPU] = gpu_box;
            for (w, h) in [(40, 36), (44, 42), (56, 46)] {
                let p = plan_with(w, h, st.box_opts(st.has_power()));
                assert!(p.cpu.h >= 20, "{w}x{h} cpu.h={}", p.cpu.h);
                if gpu_box == Some(true) {
                    assert!(p.gpu.h >= 12, "{w}x{h} gpu.h={}", p.gpu.h);
                }
                s.resize(w, h);
                s.clear();
                s.clipped = 0;
                st.vscroll = 0;
                st.draw(&mut s);
                assert_eq!(s.clipped, 0, "{w}x{h} mac={mac} gpu_box={gpu_box:?}");
                if w == 44 && mac {
                    assert!(screen_has(&s, "MacBookPro"), "full host name at {w}x{h}");
                }
                // Scroll down so net_box (and gpu_box when on) is visible at 56x46
                if w == 56 && h == 46 {
                    let mut found_net = false;
                    let mut found_gpu = false;
                    loop {
                        s.clear();
                        s.clipped = 0;
                        st.draw(&mut s);
                        assert_eq!(s.clipped, 0);
                        assert!(!screen_has(&s, "┘upload└"), "floating net box in bare mode");
                        assert!(!screen_has(&s, "┐download┌"), "floating net box in bare mode");
                        if screen_has(&s, "⁴net") {
                            found_net = true;
                        }
                        if screen_has(&s, "⁸gpu") {
                            found_gpu = true;
                        }
                        if st.vscroll >= st.vmax {
                            break;
                        }
                        st.vscroll += 1;
                    }
                    assert!(found_net);
                    assert_eq!(found_gpu, gpu_box == Some(true));
                }
            }
        }
        // Monotonic allocation: growing from 40x91 to 40x92 never shrinks any panel
        st.panel_show[BOX_GPU] = Some(true);
        let o = st.box_opts(st.has_power());
        let p91 = plan_with(40, 91, o);
        let p92 = plan_with(40, 92, o);
        assert!(p92.gpu.h >= p91.gpu.h && p92.gpu.h >= 12, "p91.gpu={} p92.gpu={}", p91.gpu.h, p92.gpu.h);
    }

    // core_summary_fit preserves max core label when no core >= 90%
    let mut st = fake_state(&cfg, true);
    for v in &mut st.dir.vals {
        *v = (*v).min(60);
    }
    assert!(core_summary_fit(&st, 10, 20).contains("max E"));
    assert_eq!(&*cpu::core_label(&st, 0), "E0");
    assert_eq!(&*cpu::core_label(&st, 1), "E1");
    assert_eq!(&*cpu::core_label(&st, 2), "P2");

    // Homogeneous CPU keeps C0..CN and max cN
    let linux_st = fake_state(&cfg, false);
    assert_eq!(&*cpu::core_label(&linux_st, 0), "C0");
    assert!(core_summary_fit(&linux_st, 8, 40).contains("max c"));

    // 3-tier Apple Silicon (E / S / P) shows E/S/P core labels, S% in summary, and two cluster breaks
    st.info.set(b"host=mac-mini-m6\nos=macos\ncpu=Apple M6\ncores=12\ncores.e=6\ncores.s=2\ngpu.m0=Apple M6 GPU\n");
    assert_eq!(&*cpu::core_label(&st, 5), "E5");
    assert_eq!(&*cpu::core_label(&st, 6), "S6");
    assert_eq!(&*cpu::core_label(&st, 7), "S7");
    assert_eq!(&*cpu::core_label(&st, 8), "P8");
    assert_eq!(&*cpu::core_label(&st, 11), "P11");
    for (k, v) in [("cpu.e", 12), ("cpu.p", 34), ("cpu.s", 88)] {
        if let Some(&idx) = st.dir.map.get(k) {
            st.dir.vals[idx] = v;
        } else {
            let idx = st.dir.names.len();
            st.dir.names.push(k.into());
            st.dir.scales.push(1);
            st.dir.vals.push(v);
            st.dir.map.insert(k.into(), idx);
        }
    }
    let sum3 = core_summary_fit(&st, 10, 80);
    assert!(sum3.contains("E 12% S 88% P 34%"), "{sum3}");

    // Per-tier CPU clocks, Apple ANE/media detail, and unified memory bandwidth
    for (k, v, sc) in [
        ("cpu.mhz", 1800, 1),
        ("cpu.e.mhz", 1000, 1),
        ("cpu.s.mhz", 3200, 1),
        ("cpu.p.mhz", 2400, 1),
        ("ane.u", 42, 1),
        ("p.ane", 18, 10),
        ("media.enc", 15, 1),
        ("media.dec", 30, 1),
        ("mem.bw", 968, 10),
    ] {
        if let Some(&idx) = st.dir.map.get(k) {
            st.dir.vals[idx] = v;
            st.dir.scales[idx] = sc;
        } else {
            let idx = st.dir.names.len();
            st.dir.names.push(k.into());
            st.dir.scales.push(sc);
            st.dir.vals.push(v);
            st.dir.map.insert(k.into(), idx);
        }
    }
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, true, 56, 8), "E 1.0 S 3.2 P 2.4 GHz");
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, true, 24, 8), "1.8 GHz");
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, false, 56, 8), "");
    let mut ms = Screen::default();
    ms.resize(120, 48);
    st.draw(&mut ms);
    let rendered = screen_lines(&ms).join("\n");
    assert!(rendered.contains("E 1.0 S 3.2 P 2.4 GHz"), "per-tier clocks:\n{rendered}");
    assert!(rendered.contains("ANE 42% 1.8W") && rendered.contains("enc 15% dec 30%"), "ANE/media detail:\n{rendered}");
    assert!(rendered.contains("96.8 GB/s"), "mem.bw tag:\n{rendered}");
    let mut wr = CoreWrap::new(80, &[(0, Some('E')), (6, Some('S')), (8, Some('P'))]);
    let mut seps = Vec::new();
    let mut tags = Vec::new();
    for i in 0..12 {
        let (_, sx, tag, _) = wr.place(i, 2);
        if sx.is_some() {
            seps.push(i);
        }
        if let Some((_, ch)) = tag {
            tags.push((i, ch));
        }
    }
    assert_eq!(seps, vec![6, 8]);
    assert_eq!(tags, vec![(0, 'E'), (6, 'S'), (8, 'P')]);
}

#[test]
fn mobile_44x42_procs_detail_and_sensors_audit() {
    let cfg = Config::default();
    let mut s = Screen::default();
    for mac in [false, true] {
        let mut st = fake_state_extras(&cfg, mac);
        fake_panels(&mut st);
        st.pv.rows[0].time = Some(125.5);
        st.pv.rows[0].rdtot = Some(12_345_678.0);
        st.pv.rows[0].wrtot = Some(9_876_543.0);
        for (w, h) in [(44, 42), (40, 36), (50, 30), (160, 50)] {
            // Scroll to the bottom of the host page where procs + sensors live.
            s.resize(w, h);
            st.vscroll = usize::MAX;
            st.pv.detail = false;
            st.pv.tree = false;
            st.pv.scope_mine = false;
            st.pv.filter.clear();
            st.pv.filter_edit = false;
            st.pv.sig_menu = None;
            st.pv.kill_confirm = None;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "procs+sensors {w}x{h} mac={mac}");
            assert!(screen_has(&s, "⁶proc"), "proc box visible at {w}x{h}");
            assert!(screen_has(&s, "⁷sensors"), "sensors box visible at {w}x{h}");
            assert!(screen_has(&s, "sshd-session"), "proc rows visible at {w}x{h}");
            if w == 44 && h == 42 {
                // fake_panels has 9 sensor groups; MOBILE_TALL_H[7] = 9 (8 inner rows) -> +1 more indicator
                assert!(screen_has(&s, "+1 more"), "sensors overflow indicator at 44x42:\n{}", screen_lines(&s).join("\n"));
            }

            // Long filter badge must stay visible (truncated on narrow screens) instead of vanishing.
            st.pv.filter = "very-long-process-filter-string-for-mobile".into();
            st.pv.filter_edit = true;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "long filter {w}x{h}");
            if w < BARE_BELOW {
                assert!(screen_has(&s, "/…"), "long filter truncated cleanly at {w}x{h}:\n{}", screen_lines(&s).join("\n"));
            } else {
                assert!(screen_has(&s, "/very-long-process-filter"), "full filter at {w}x{h}");
            }
            st.pv.filter.clear();
            st.pv.filter_edit = false;

            // Tree + scope_mine on narrow screens must not duplicate `tree` / `mine` tags.
            st.pv.tree = true;
            st.pv.scope_mine = true;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "tree+mine {w}x{h}");
            if w < BARE_BELOW {
                let proc_hdr = screen_lines(&s).into_iter().find(|l| l.contains("⁶proc")).unwrap();
                assert!(!proc_hdr.contains("┐mine┌"), "no duplicate mine tag at {w}x{h}: {proc_hdr}");
            }
            st.pv.tree = false;
            st.pv.scope_mine = false;

            // Process detail card (compact in stacked 44x42, tall in preset 1 / desktop).
            st.pv.selected_pid = Some(st.pv.rows[0].pid);
            st.pv.detail = true;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "proc detail {w}x{h}");
            let lines = screen_lines(&s);
            let joined = lines.join("\n");
            assert!(joined.contains("sshd-session pid 1000"), "{w}x{h}:\n{joined}");
            assert!(joined.contains("CPU ") && joined.contains("MEM "), "{w}x{h}:\n{joined}");
            if w < BARE_BELOW {
                // Line 0 keeps × cleanly separated; hint line never ends with a dangling separator.
                let l0 = lines.iter().find(|l| l.contains("sshd-session pid 1000")).unwrap();
                assert!(l0.ends_with("×"), "close mark intact at {w}x{h}: {l0:?}");
                let hint = lines.iter().find(|l| l.contains("Enter close")).unwrap();
                assert!(!hint.trim_end().ends_with('·'), "no dangling separator at {w}x{h}: {hint:?}");
            }

            // Signal menu (`X`) and kill confirm (`K`) on bare mobile screens render inline with tap hits.
            st.pv.sig_menu = Some(st.pv.rows[0].pid);
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "sig menu {w}x{h}");
            assert!(
                screen_has(&s, if sys::IS_WINDOWS { "1end" } else { "1term" }) || (!sys::IS_WINDOWS && screen_has(&s, "1trm")),
                "sig menu visible at {w}x{h}:\n{}",
                screen_lines(&s).join("\n")
            );
            assert!(st.hits.has(Act::Key(b'1')) && st.hits.has(Act::Key(b'+')) && st.hits.has(Act::Key(b'-')), "tappable sig menu entries and +/- at {w}x{h}");
            if !sys::IS_WINDOWS {
                assert!(st.hits.has(Act::Key(b'6')), "tappable 6cont at {w}x{h}");
            }
            st.pv.sig_menu = None;
            st.pv.kill_confirm = Some((st.pv.rows[0].pid, crate::procs::PAction::Signal(15, "SIGTERM")));
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "kill confirm {w}x{h}");
            assert!(screen_has(&s, "y/n"), "kill confirm visible at {w}x{h}");
            assert!(st.hits.has(Act::Key(b'y')) && st.hits.has(Act::Key(b'n')), "tappable y/n at {w}x{h}");
            st.pv.kill_confirm = None;
        }
        // Preset 1 (cpu+proc) gives a tall detail card (dh = 6) at 44x42 with totals + inspector line.
        st.apply_preset(1);
        st.pv.detail = true;
        st.vscroll = usize::MAX;
        s.resize(44, 42);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "tall detail 44x42 mac={mac}");
        assert!(screen_has(&s, "TIME+ 2:05.50"), "tall detail totals at 44x42:\n{}", screen_lines(&s).join("\n"));
    }

    // Sensors expanded mode (few groups so readings fit) at 44x42 and 50x30.
    let mut st = fake_state_extras(&cfg, false);
    fake_panels(&mut st);
    st.pv.on_sensors(b"t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ncpu\tk10temp Tccd2\tC\t65.00\ngpu\tRTX 3090 temperature\tC\t55\n");
    for (w, h) in [(44, 42), (40, 36), (50, 30)] {
        s.resize(w, h);
        st.vscroll = usize::MAX;
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "sensors expanded {w}x{h}");
        assert!(screen_has(&s, "k10temp Tctl") && screen_has(&s, "72°C"), "expanded readings at {w}x{h}:\n{}", screen_lines(&s).join("\n"));
    }
}

#[test]
fn mobile_44x42_help_audit() {
    let cfg = Config::default();
    let mut st = fake_state_extras(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();

    // Help modal across mobile and tiny viewports (with GPU box available -> 8 panels).
    st.overlay = Overlay::Help;
    for (w, h) in [(44, 42), (40, 36), (50, 30), (44, 18), (30, 18), (24, 12)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "help {w}x{h}");
        let lines = screen_lines(&s);
        let top = lines.iter().find(|l| l.contains("? help")).unwrap_or_else(|| panic!("no help title at {w}x{h}:\n{}", lines.join("\n")));
        assert!(top.contains('×'), "close tag intact without overlap at {w}x{h}: {top:?}");
        if w == 44 && h == 42 {
            assert!(screen_has(&s, "1cpu") && screen_has(&s, "8gpu"), "all 8 panels at 44x42:\n{}", lines.join("\n"));
            assert!(st.hits.has(Act::HelpPanel(BOX_GPU)));
        }
        if w == 40 && h == 36 {
            // Compact 2-char panel labels keep 8gpu visible and tappable at 40 cols.
            assert!(screen_has(&s, "1cp") && screen_has(&s, "8gp"), "all 8 compact panels at 40x36:\n{}", lines.join("\n"));
            assert!(st.hits.has(Act::HelpPanel(BOX_GPU)));
        }
        if w == 44 && h == 18 {
            // Short viewport scrolls options and shows range indicator.
            assert!(screen_has(&s, "1-11/") || screen_has(&s, "1-12/"), "scroll range at 44x18:\n{}", lines.join("\n"));
        }
        // every option and every key can be scrolled to
        let mut all = String::new();
        for _ in 0..st.help_rows {
            s.clear();
            st.draw(&mut s);
            all.push_str(&screen_lines(&s).join("\n"));
            assert!(st.on_keys(b"\x1b[B"));
        }
        assert_eq!((s.clipped, st.help_sel), (0, 0), "back at the top at {w}x{h}");
        for want in ["Graph", "Follow", "Keys", "Space u", "reconnect", "close this"] {
            assert!(all.contains(want), "{want} at {w}x{h}");
        }
    }
    st.overlay = Overlay::None;
}
