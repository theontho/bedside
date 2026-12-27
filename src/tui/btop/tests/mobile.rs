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
