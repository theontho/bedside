//! The mobile touch dock and the full-screen menu.

use super::*;

/// An opaque framed panel over whatever is below (overlays and tiles keep
/// their sides on bare narrow screens too).
pub(crate) fn panel(cx: &Ctx, s: &mut Screen, r: Rect, border: Ink, fill: Style) {
    for y in r.y..r.y + r.h {
        s.repeat(r.x, y, ' ', r.w, fill);
    }
    frame(&Ctx { bare: false, ..*cx }, s, r, border);
}

/// Draw one framed big button tile (`r.h >= 3`) with optional highlighted
/// keyboard shortcut prefix, centered label/subtitle, and full-tile tap hit.
#[allow(clippy::too_many_arguments)]
fn touch_tile(cx: &Ctx, s: &mut Screen, hits: &mut Hits, r: Rect, key: &str, label: &str, sub: Option<&str>, border: Ink, text_st: Style, act: Option<Act>) {
    if r.w < 4 || r.h < 3 {
        return;
    }
    let th = cx.th;
    let bg = cx.bg_ink();
    panel(cx, s, r, border, Style { fg: th.main_fg, bg, bold: false, dim: false });
    let inner_w = r.w.saturating_sub(2);
    let tst = Style { bg, ..text_st };
    let kst = Style { bg, ..cx.hi_st() };
    // the key, a gap and the label, centred on row cy
    let draw_line = |s: &mut Screen, cy: usize, label: &str| {
        if key.is_empty() {
            let l = cut(label, inner_w);
            s.text(r.x + 1 + inner_w.saturating_sub(ulen(l)) / 2, cy, l, tst, inner_w);
        } else {
            let kw = ulen(key);
            let gap = usize::from(!label.is_empty());
            let lw = ulen(label).min(inner_w.saturating_sub(kw + gap));
            let tot = kw + gap + lw;
            let x0 = r.x + 1 + inner_w.saturating_sub(tot) / 2;
            let k_cut = cut(key, inner_w);
            let used = s.text(x0, cy, k_cut, kst, inner_w);
            if lw > 0 {
                s.text(x0 + used + gap, cy, cut(label, lw), tst, inner_w.saturating_sub(used + gap));
            }
        }
    };
    if let Some(sub_s) = sub {
        if r.h >= 4 {
            let cy = r.y + (r.h - 2) / 2;
            draw_line(s, cy, label);
            let l2 = cut(sub_s, inner_w);
            s.text(r.x + 1 + inner_w.saturating_sub(ulen(l2)) / 2, cy + 1, l2, Style { fg: th.graph_text, bg, bold: false, dim: false }, inner_w);
        } else {
            draw_line(s, r.y + r.h / 2, &sf!(48, "{label}: {sub_s}"));
        }
    } else {
        draw_line(s, r.y + r.h / 2, label);
    }
    if let Some(a) = act {
        hits.add(r.x, r.y, r.w, r.h, a);
    }
}

/// 3-row thumb-friendly bottom dock for narrow phone screens (`w < BARE_BELOW`).
/// Left = `f FLEET` (or `b PORTS`), Center = `≡ MENU`, Right = `Tab NEXT` (or `? HELP`).
pub(crate) fn draw_touch_dock(st: &State, cx: &Ctx, s: &mut Screen, y: usize, w: usize, hits: &mut Hits) {
    let h = s.h.saturating_sub(y);
    if h < 3 || w < 16 {
        return;
    }
    let th = cx.th;
    // the menu's name needs six columns; its sides get the rest
    let lw = (w * 28 / 100).max(7).min((w - 6) / 2);
    let rw = lw;
    let cw = w.saturating_sub(lw + rw);
    let lr = Rect { x: 0, y, w: lw, h: 3 };
    let cr = Rect { x: lw, y, w: cw, h: 3 };
    let rr = Rect { x: lw + cw, y, w: rw, h: 3 };
    let solo_active = st.active_focus_panel(st.has_power()).is_some();
    if solo_active {
        touch_tile(cx, s, hits, lr, "×", "BACK", None, th.hi_fg, cx.title_st(), Some(Act::UnfocusPanel));
    } else if st.hosts.len() > 1 {
        touch_tile(cx, s, hits, lr, "f", "FLEET", None, th.net_box, cx.title_st(), Some(Act::Key(b'f')));
    } else {
        touch_tile(cx, s, hits, lr, "b", "PORTS", None, th.net_box, cx.title_st(), Some(Act::Key(b'b')));
    }
    let scroll_ind = match (st.vscroll > 0, st.vscroll < st.vmax) {
        (true, true) => " ▲▼",
        (true, false) => " ▲",
        (false, true) => " ▼",
        _ => "",
    };
    let menu_lbl = if cw < 9 {
        sf!(48, "MENU")
    } else if !st.status.is_empty() {
        sf!(48, "≡ {}", cut(&cx.scrub(&st.status), cw.saturating_sub(4)))
    } else if st.mode != crate::tui::Mode::Live {
        sf!(48, "≡ MENU {}{scroll_ind}", st.mode.name())
    } else if !scroll_ind.is_empty() {
        sf!(48, "≡ MENU{scroll_ind}")
    } else {
        sf!(48, "≡  MENU")
    };
    touch_tile(cx, s, hits, cr, "", &menu_lbl, None, th.cpu_box, cx.hi_st(), Some(Act::TouchMenu));
    if solo_active {
        touch_tile(cx, s, hits, rr, "]", "PANEL", None, th.net_box, cx.title_st(), Some(Act::Key(b']')));
    } else if st.hosts.len() > 1 {
        touch_tile(cx, s, hits, rr, "Tab", "NEXT", None, th.net_box, cx.title_st(), Some(Act::Key(b'\t')));
    } else {
        touch_tile(cx, s, hits, rr, "?", "HELP", None, th.net_box, cx.title_st(), Some(Act::Key(b'?')));
    }
}

/// 3-row bottom dock for sub-views (`ports`, `fleet`) on mobile.
pub(crate) fn draw_subview_dock(cx: &Ctx, s: &mut Screen, back_key_lbl: &str, back_label: &str, back_key: u8, hits: &mut Hits) {
    if s.h < 6 || s.w < 16 {
        return;
    }
    let y = s.h - 3;
    let th = cx.th;
    let lw = s.w / 2;
    let rw = s.w - lw;
    touch_tile(cx, s, hits, Rect { x: 0, y, w: lw, h: 3 }, back_key_lbl, back_label, None, th.net_box, cx.title_st(), Some(Act::Key(back_key)));
    touch_tile(cx, s, hits, Rect { x: lw, y, w: rw, h: 3 }, "", "≡  MENU", None, th.cpu_box, cx.hi_st(), Some(Act::TouchMenu));
}

fn draw_touch_sec(v: &mut Screen, y: &mut usize, w: usize, th: &crate::tui::btheme::Theme, bg: Ink, title: &str) {
    v.text(1, *y, cut(title, w.saturating_sub(2)), Style { fg: th.graph_text, bg, bold: true, dim: false }, w.saturating_sub(1));
    *y += 1;
}

/// Views, host switching, and history zoom/scroll sections of the touch menu.
#[allow(clippy::too_many_arguments)]
fn draw_touch_views_and_history(
    st: &State,
    cx: &Ctx,
    v: &mut Screen,
    hits: &mut Hits,
    host: &str,
    w: usize,
    half: usize,
    r_w: usize,
    row_h: usize,
    sm_h: usize,
    y: &mut usize,
) {
    let th = cx.th;
    let bg = cx.bg_ink();

    // 1. Views & Host switching
    draw_touch_sec(v, y, w, th, bg, "VIEWS & HOSTS");
    let fl_sub = if st.view == View::Fleet { Some("active") } else { Some("all hosts") };
    touch_tile(
        cx,
        v,
        hits,
        Rect { x: 0, y: *y, w: half, h: row_h },
        "f",
        "FLEET VIEW",
        fl_sub,
        if st.view == View::Fleet { th.hi_fg } else { th.net_box },
        cx.title_st(),
        Some(Act::MenuDo(b'f')),
    );
    let h_sub = sf!(24, "{}/{} {}", st.host_i + 1, st.hosts.len().max(1), cut(host, 12));
    touch_tile(cx, v, hits, Rect { x: half, y: *y, w: r_w, h: row_h }, "Tab", "NEXT HOST", Some(&h_sub), th.net_box, cx.title_st(), Some(Act::MenuDo(b'\t')));
    *y += row_h;

    touch_tile(
        cx,
        v,
        hits,
        Rect { x: 0, y: *y, w: half, h: row_h },
        "b",
        "PORTS",
        if st.view == View::Ports { Some("active") } else { Some("listening") },
        if st.view == View::Ports { th.hi_fg } else { th.mem_box },
        cx.title_st(),
        Some(Act::MenuDo(b'b')),
    );
    touch_tile(cx, v, hits, Rect { x: half, y: *y, w: r_w, h: row_h }, "?", "HELP", Some("keys & options"), th.mem_box, cx.title_st(), Some(Act::MenuDo(b'?')));
    *y += row_h;

    // 2. History Zoom & Scroll
    let hist_hdr =
        if st.offset > 0 { sf!(40, "HISTORY · {} {}", st.mode.name(), crate::tui::fmt_offset(st.offset)) } else { sf!(40, "HISTORY · {}", st.mode.name()) };
    draw_touch_sec(v, y, w, th, bg, &hist_hdr);
    let q = w / 4;
    let q4 = w - 3 * q;
    touch_tile(cx, v, hits, Rect { x: 0, y: *y, w: q, h: sm_h }, "+", "ZOOM", None, th.cpu_box, cx.title_st(), Some(Act::Key(b'+')));
    touch_tile(cx, v, hits, Rect { x: q, y: *y, w: q, h: sm_h }, "-", "ZOOM", None, th.cpu_box, cx.title_st(), Some(Act::Key(b'-')));
    touch_tile(cx, v, hits, Rect { x: 2 * q, y: *y, w: q, h: sm_h }, "h", "◀", None, th.cpu_box, cx.title_st(), Some(Act::Key(b'h')));
    if st.mode != crate::tui::Mode::Live && st.offset == 0 {
        touch_tile(cx, v, hits, Rect { x: 3 * q, y: *y, w: q4, h: sm_h }, "L", "LIVE", None, th.hi_fg, cx.title_st(), Some(Act::MenuDo(b'L')));
    } else {
        touch_tile(cx, v, hits, Rect { x: 3 * q, y: *y, w: q4, h: sm_h }, "l", "▶", None, th.cpu_box, cx.title_st(), Some(Act::Key(b'l')));
    }
    *y += sm_h;
}

struct TouchTileSpec<'a> {
    key: &'a str,
    title: &'a str,
    sub: &'a str,
    border: Ink,
    act: Act,
}

/// Auto-saved settings grid section of the touch menu.
#[allow(clippy::too_many_arguments)]
fn draw_touch_settings(st: &State, cx: &Ctx, v: &mut Screen, hits: &mut Hits, w: usize, half: usize, r_w: usize, row_h: usize, y: &mut usize) {
    let th = cx.th;
    let bg = cx.bg_ink();
    let bo = cx.o;
    let onoff = |b: bool| if b { "on" } else { "off" };
    let pick = |cond: bool, on_col: Ink, off_col: Ink| if cond { on_col } else { off_col };
    let tile = |key, title, sub, border, act| TouchTileSpec { key, title, sub, border, act };

    draw_touch_sec(v, y, w, th, bg, "SETTINGS (auto-saved)");

    let rate_sub = btheme::rate_label(bo.update_ms, st.interval_s);
    let d_sub = if st.disk_io_mode { "I/O graphs" } else { "space bars" };
    let n_sub = match st.net_iface.as_deref() {
        None => "all NICs",
        Some(_) if cx.privacy >= 2 => "one NIC",
        Some(n) => n,
    };
    let sz_sub = if bo.base_10_sizes { "base-10 (kB)" } else { "base-2 (KiB)" };
    let disc_n = st.hosts.iter().skip(1).filter(|h| h.disconnected).count();
    let h_sub = if disc_n > 0 { sf!(24, "{disc_n} disconnected") } else { sf!(24, "{} configured", st.hosts.len().saturating_sub(1)) };
    let pc_sub = if bo.proc_per_core { "of one core" } else { "of all cores" };
    let sc_sub = if st.pv.scope_mine { "my processes" } else { "all users" };
    let pv_sub = match cx.privacy {
        0 => "off",
        1 => "hide names",
        _ => "hide all",
    };
    let grp_sub = if st.pv.grouped { "by cgroup/app" } else { "individual" };

    let hosts_tile =
        (cfg!(feature = "net") && st.hosts.len() > 1).then(|| tile("H", "HOSTS", &h_sub, pick(disc_n > 0, th.hi_fg, th.net_box), Act::MenuDo(b'H')));

    let rows: [(TouchTileSpec<'_>, Option<TouchTileSpec<'_>>); 11] = [
        (
            tile("", "SAMPLE RATE", &rate_sub, pick(bo.update_ms > 0, th.hi_fg, th.cpu_box), Act::HelpOpt(11)),
            Some(tile("", "GRAPH STYLE", bo.graph_symbol.as_str(), th.mem_box, Act::HelpOpt(0))),
        ),
        (
            tile("I", "DISKS MODE", d_sub, pick(st.disk_io_mode, th.hi_fg, th.mem_box), Act::Key(b'I')),
            Some(tile("i", "NET IFACE", n_sub, pick(st.net_iface.is_some(), th.hi_fg, th.net_box), Act::Key(b'i'))),
        ),
        (
            tile("s", "NET SYNC", onoff(st.net_sync), pick(st.net_sync, th.hi_fg, th.net_box), Act::Key(b's')),
            Some(tile("", "TEMP UNIT", bo.temp_scale.as_str(), th.net_box, Act::HelpOpt(2))),
        ),
        (tile("", "SIZE UNITS", sz_sub, th.net_box, Act::HelpOpt(3)), Some(tile("", "CPU UPPER", bo.cpu_upper.as_str(), th.cpu_box, Act::HelpOpt(6)))),
        (
            tile("", "CPU LOWER", bo.cpu_lower.as_str(), th.cpu_box, Act::HelpOpt(7)),
            Some(tile("", "CPU SINGLE", onoff(bo.single_graph), pick(bo.single_graph, th.hi_fg, th.cpu_box), Act::HelpOpt(8))),
        ),
        (
            tile("", "16-COLOR TTY", onoff(bo.low_color), pick(bo.low_color, th.hi_fg, th.div_line), Act::HelpOpt(1)),
            Some(tile("", "ROUNDED BOX", onoff(bo.rounded), th.div_line, Act::HelpOpt(4))),
        ),
        (tile("", "THEME", st.look.theme_name(), th.hi_fg, Act::HelpOpt(12)), Some(tile("", "THEME BG", onoff(bo.background), th.div_line, Act::HelpOpt(5)))),
        (tile("", "VIM KEYS j/k", onoff(bo.vim_keys), pick(bo.vim_keys, th.hi_fg, th.div_line), Act::HelpOpt(10)), hosts_tile),
        (
            tile("C", "PROC CPU%", pc_sub, pick(bo.proc_per_core, th.proc_box, th.hi_fg), Act::HelpOpt(13)),
            Some(tile("o", "PROC SCOPE", sc_sub, pick(st.pv.scope_mine, th.hi_fg, th.proc_box), Act::Key(b'o'))),
        ),
        (
            tile("p", "PRIVACY", pv_sub, pick(cx.privacy > 0, th.hi_fg, th.div_line), Act::Key(b'p')),
            Some(tile("G", "PROC GROUP", grp_sub, pick(st.pv.grouped, th.hi_fg, th.proc_box), Act::Key(b'G'))),
        ),
        (
            tile("r", "RECONNECT", "refresh daemon", th.div_line, Act::MenuDo(b'r')),
            Some(tile("0", "RESET PANELS", "show defaults", th.div_line, Act::Key(b'0'))),
        ),
    ];

    let title_st = cx.title_st();
    for (left, right) in rows {
        touch_tile(cx, v, hits, Rect { x: 0, y: *y, w: half, h: row_h }, left.key, left.title, Some(left.sub), left.border, title_st, Some(left.act));
        if let Some(rt) = right {
            touch_tile(cx, v, hits, Rect { x: half, y: *y, w: r_w, h: row_h }, rt.key, rt.title, Some(rt.sub), rt.border, title_st, Some(rt.act));
        }
        *y += row_h;
    }
}

/// Panel toggle grid (keys 1-8) at the bottom of the scrollable touch menu.
fn draw_touch_panels(st: &State, cx: &Ctx, v: &mut Screen, hits: &mut Hits, w: usize, sm_h: usize, y: &mut usize) {
    let th = cx.th;
    let bg = cx.bg_ink();
    let bo = st.box_opts(st.has_power());
    draw_touch_sec(v, y, w, th, bg, if bo.has_gpu { "PANELS (keys 1-8)" } else { "PANELS (keys 1-7)" });
    let vis = bo.visible();
    let q = w / 4;
    let q4 = w - 3 * q;
    let row1 = [(0, "1", "CPU"), (1, "2", "MEM"), (2, "3", "DISK"), (3, "4", "NET")];
    for (col_i, (bi, k, nm)) in row1.into_iter().enumerate() {
        let tw = if col_i == 3 { q4 } else { q };
        let on = vis[bi];
        touch_tile(
            cx,
            v,
            hits,
            Rect { x: col_i * q, y: *y, w: tw, h: sm_h },
            k,
            nm,
            None,
            if on { th.cpu_box } else { th.div_line },
            if on { cx.title_st() } else { cx.inactive() },
            Some(Act::HelpPanel(bi)),
        );
    }
    *y += sm_h;
    let row2 = [(4, "5", "PWR"), (5, "6", "PROC"), (6, "7", "SENS")];
    for (col_i, (bi, k, nm)) in row2.into_iter().enumerate() {
        let on = vis[bi];
        touch_tile(
            cx,
            v,
            hits,
            Rect { x: col_i * q, y: *y, w: q, h: sm_h },
            k,
            nm,
            None,
            if on { th.cpu_box } else { th.div_line },
            if on { cx.title_st() } else { cx.inactive() },
            Some(Act::HelpPanel(bi)),
        );
    }
    if bo.has_gpu {
        let on = vis[BOX_GPU];
        touch_tile(
            cx,
            v,
            hits,
            Rect { x: 3 * q, y: *y, w: q4, h: sm_h },
            "8",
            "GPU",
            None,
            if on { th.cpu_box } else { th.div_line },
            if on { cx.title_st() } else { cx.inactive() },
            Some(Act::HelpPanel(BOX_GPU)),
        );
    } else {
        touch_tile(cx, v, hits, Rect { x: 3 * q, y: *y, w: q4, h: sm_h }, "0", "ALL", None, th.div_line, cx.title_st(), Some(Act::Key(b'0')));
    }
}

/// Full-screen big-button touch menu panel opened by tapping `≡ MENU` on mobile.
/// Scrollable via swipe/drag/wheel, arrows, or the pinned ▲/▼ dock buttons so
/// every tile stays reachable even when an on-screen phone keyboard halves the
/// terminal height.
pub(crate) fn draw_touch_menu(st: &mut State, cx: &Ctx, s: &mut Screen) {
    st.hits.clear();
    st.menu_vmax = 0;
    st.menu_page = 0;
    if s.w < 20 || s.h < 10 {
        return;
    }
    let th = cx.th;
    let bg = cx.bg_ink();
    let fill = crate::tui::term::Cell { ch: ' ', st: Style { fg: th.main_fg, bg, bold: false, dim: false } };
    s.back.fill(fill);
    let w = s.w;
    let h = s.h;
    // one line of text each: single height like every one-line tile
    let bot_h = 3;
    let body_y = 1usize;
    let bot_y = h.saturating_sub(bot_h);
    let body_h = bot_y.saturating_sub(body_y);
    if body_h < 3 {
        return;
    }

    // Virtual menu body height: keep 4-row tiles for all subtitle cards (menu scrolls cleanly)
    let row_h = 4usize;
    let sm_h = 3usize;
    // 4 section labels + 13 row_h tile rows (2 views + 11 settings) + 3 sm_h tile rows
    let total_h = 4 + 13 * row_h + 3 * sm_h;

    st.menu_vmax = total_h.saturating_sub(body_h);
    st.menu_page = body_h;
    st.menu_scroll = st.menu_scroll.min(st.menu_vmax);

    // Draw all menu tiles into off-screen `vscr` (zero clipping), then blit
    // the visible slice [menu_scroll .. menu_scroll + body_h] into `s`.
    let mut v = std::mem::take(&mut st.vscr);
    v.resize_grid(w, total_h);
    v.back.fill(fill);
    v.clipped = 0;

    let mut hits = std::mem::take(&mut st.hits);
    hits.dy = st.menu_scroll;
    hits.clip_h = body_h;

    let host = st.host_name().into_owned();
    let half = w / 2;
    let r_w = w - half;
    let mut y = 0usize;

    draw_touch_views_and_history(st, cx, &mut v, &mut hits, &host, w, half, r_w, row_h, sm_h, &mut y);
    draw_touch_settings(st, cx, &mut v, &mut hits, w, half, r_w, row_h, &mut y);
    draw_touch_panels(st, cx, &mut v, &mut hits, w, sm_h, &mut y);

    // Shift body hits down by body_y and reset clip window for pinned dock
    for item in &mut hits.items {
        item.y += body_y;
    }
    hits.dy = 0;
    hits.clip_h = usize::MAX;
    s.clipped += v.clipped;

    // Blit visible body rows into s
    let copy_h = body_h.min(total_h.saturating_sub(st.menu_scroll));
    let src_off = st.menu_scroll * w;
    let dst_off = body_y * w;
    s.back[dst_off..dst_off + copy_h * w].copy_from_slice(&v.back[src_off..src_off + copy_h * w]);
    st.vscr = v;

    // Pinned Header (row 0)
    let hdr = sf!(64, " ≡ MENU · {} · {}", host, st.mode.name());
    s.text(0, 0, cut(&hdr, w), Style { fg: th.title, bg, bold: true, dim: false }, w);
    if st.menu_vmax > 0 {
        let ind = match (st.menu_scroll > 0, st.menu_scroll < st.menu_vmax) {
            (true, true) => "▲▼ ",
            (true, false) => "▲ ",
            (false, true) => "▼ ",
            _ => "",
        };
        if !ind.is_empty() && w > ulen(ind) + 8 {
            s.text(w - ulen(ind), 0, ind, Style { fg: th.hi_fg, bg, bold: true, dim: false }, ulen(ind));
        }
    }

    // Pinned Bottom bar: giant CLOSE MENU (2/3) + QUIT (1/3); body scrolls via swipe/wheel
    let close_w = (w * 2) / 3;
    touch_tile(cx, s, &mut hits, Rect { x: 0, y: bot_y, w: close_w, h: bot_h }, "Esc", "CLOSE MENU", None, th.cpu_box, cx.title_st(), Some(Act::TouchMenu));
    touch_tile(cx, s, &mut hits, Rect { x: close_w, y: bot_y, w: w - close_w, h: bot_h }, "q", "QUIT", None, th.proc_box, cx.warn_st(), Some(Act::Quit));
    st.hits = hits;
}
