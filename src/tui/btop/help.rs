//! The `?` help and options overlay.

use super::*;

pub(crate) const HELP_OPT_COUNT: usize = 16;

/// The keys the `?` overlay lists: those of the view under it.
fn help_keys(st: &State) -> Vec<(&'static str, &'static str)> {
    let common = [("p  r  q", "privacy · reconnect · quit"), ("?  Esc", "close this help")];
    let mut k: Vec<(&str, &str)> = if st.show_agents {
        vec![
            ("t c m n", "sort: tokens/min · CPU · memory · most recent"),
            ("d", "totals: today · yesterday · last 7 · last 30 days"),
            ("i", "tokens/min counts: all · input+output · output · ..."),
            ("↑↓ PgUp/Dn", "scroll the sessions · Home/End"),
            ("+/-  h/l", "zoom the history · scroll back/fwd · L live"),
            ("a  j", "back · jobs view"),
            ("f  1-9", if st.show_fleet { "this host's view · open a host" } else { "every host's agents (fleet)" }),
        ]
    } else if st.show_jobs {
        vec![
            ("↑↓ PgUp/Dn", "scroll the jobs · Home/End"),
            ("j  a", "back · agents view"),
            ("f  1-9", if st.show_fleet { "this host's view · open a host" } else { "every host's jobs (fleet)" }),
        ]
    } else if st.show_fleet {
        vec![("1-9", "open a host"), ("a  j", "every host's agents · jobs"), ("f  Tab", "host view · next host"), ("↑↓ PgUp/Dn", "scroll the hosts")]
    } else {
        vec![
            ("1-8", "toggle boxes (cpu mem disk net pwr proc sens gpu)"),
            ("+/-  h/l", "zoom history · scroll back/fwd · L live"),
            ("Tab  f", "next host · fleet overview"),
            ("j  a  b", "jobs · agents · btop/classic view"),
            ("s  i  I", "net sync · cycle net NIC · disk I/O graph"),
            ("/  t  x", "proc filter · tree · collapse children"),
            ("Enter  K", if crate::sys::IS_WINDOWS { "proc detail+graph · end it (local only)" } else { "proc detail+graph · SIGTERM (local only)" }),
            ("X", if crate::sys::IS_WINDOWS { "proc menu: end · suspend · resume · priority" } else { "proc signal menu: KILL HUP STOP CONT… · renice" }),
            ("Space v u", "proc pause · reverse · lazy sort · % mem"),
            ("o  C  T", "proc scope mine · CPU% 1/all cores · TIME+"),
            ("c m d n e", "proc sort: cpu · mem · io · net · watts"),
        ]
    };
    k.extend(common);
    k
}

/// Draw the centered `?` Help, Live Options, Panels & Layout Presets modal
/// over `s`, registering tap/click hits for every option, panel and action so
/// phone/Rex users never need a keyboard.
pub(crate) fn draw_help_overlay(st: &State, cx: &Ctx, s: &mut Screen, hits: &mut Hits) {
    hits.clear();
    if s.w < 24 || s.h < 10 {
        return;
    }
    let th = cx.th;
    let mw = s.w.saturating_sub(if s.w < 56 { 2 } else { 4 }).min(110);
    // title, every option, divider, panels row (host view), actions row
    let host_view = !st.show_agents && !st.show_jobs && !st.show_fleet;
    let want_h = HELP_OPT_COUNT + 1 + 3 + 2 - usize::from(!host_view);
    let mh = s.h.saturating_sub(2).min(want_h);
    let r = Rect { x: (s.w - mw) / 2, y: (s.h - mh) / 2, w: mw, h: mh };
    let bg = cx.bg_ink();
    let fill = Style { fg: th.main_fg, bg, bold: false, dim: false };
    panel(cx, s, r, th.cpu_box, fill);
    tag(cx, s, r, 2, 0, th.cpu_box, &[("?", cx.hi_st()), (" help & options", cx.title_st())], false);
    let cw = tag_r(cx, s, r, r.w - 1, 0, th.cpu_box, &[("×", cx.hi_st()), (" close", cx.gtext())], false);
    if cw > 0 {
        hits.add(r.x + r.w - 1 - cw, r.y, cw, 1, Act::Key(b'?'));
    }
    let in_ = cx.reg(r).sub(1, 1, r.w.saturating_sub(2), r.h.saturating_sub(2));
    if in_.r.w < 10 || in_.r.h < 4 {
        return;
    }
    let bo = cx.o;
    let onoff = |b: bool| if b { "on" } else { "off" };
    let rate_lbl = btheme::rate_label(bo.update_ms, st.interval_s);
    let tok_lbl = btheme::rate_label_tok(bo.rate_skip);
    let opts: [(&str, &str); HELP_OPT_COUNT] = [
        ("Graph symbol", bo.graph_symbol.as_str()),
        ("16-color TTY", onoff(bo.low_color)),
        ("Temp scale", bo.temp_scale.as_str()),
        ("Base-10 sizes", onoff(bo.base_10_sizes)),
        ("Rounded boxes", onoff(bo.rounded)),
        ("Theme bg", onoff(bo.background)),
        ("CPU upper", bo.cpu_upper.as_str()),
        ("CPU lower", bo.cpu_lower.as_str()),
        ("CPU single", onoff(bo.single_graph)),
        ("Disk I/O mode", onoff(st.disk_io_mode)),
        ("Vim keys j/k", onoff(bo.vim_keys)),
        ("Sample rate", &rate_lbl),
        ("Theme", st.look.theme_name()),
        ("Proc CPU%", if bo.proc_per_core { "1 core" } else { "all cores" }),
        ("Follow btop", onoff(st.look.following())),
        ("Agent tok/min", &tok_lbl),
    ];
    // Reserve bottom 4 rows when room: divider, tappable Panels row, Presets/Actions row
    let show_panels_row = host_view && in_.r.h >= 15;
    let footer_rows = if show_panels_row { 3 } else { 2 };
    let body_h = in_.r.h.saturating_sub(footer_rows);
    let split = in_.r.w >= 64;
    if split {
        // the options need about 40 columns; the keys get the rest
        let rw = (in_.r.w / 2).min(44);
        let lw = in_.r.w - rw - 1;
        for y in 0..body_h {
            in_.put(s, lw, y, '│', cx.div_st());
        }
        let keys = help_keys(st);
        let dx = (keys.iter().map(|(k, _)| ulen(k)).max().unwrap_or(9) + 1).min(lw / 3).max(1);
        in_.text(s, 0, 0, "Keys", cx.title_st());
        for (idx, &(k, desc)) in keys.iter().enumerate() {
            let y = 1 + idx;
            if y >= body_h {
                break;
            }
            in_.text(s, 0, y, k, cx.hi_st());
            if lw > dx {
                in_.text(s, dx, y, cut(desc, lw - dx), fill);
            }
        }
        let rg = in_.sub(lw + 2, 0, rw.saturating_sub(1), body_h);
        rg.text(s, 0, 0, "Options (auto-saved on change)", cx.title_st());
        // a short window scrolls the list to keep the selected one shown
        let first = st.help_sel.saturating_sub(rg.r.h.saturating_sub(2));
        for (idx, &(name, val)) in opts.iter().enumerate().skip(first) {
            let y = 1 + idx - first;
            if y >= rg.r.h {
                break;
            }
            let sel = idx == st.help_sel;
            let nst = if sel { Style { fg: th.hi_fg, bg, bold: true, dim: false } } else { fill };
            let vst = if sel { Style { fg: th.title, bg, bold: true, dim: false } } else { Style { fg: th.graph_text, bg, bold: false, dim: false } };
            rg.text(s, 0, y, if sel { "▸ " } else { "  " }, nst);
            rg.text(s, 2, y, name, nst);
            rg.text_r(s, rg.r.w, y, val, vst);
            hits.add(rg.r.x, rg.r.y + y, rg.r.w, 1, Act::HelpOpt(idx));
        }
    } else {
        in_.text(s, 0, 0, "Options (tap; auto-saved)", cx.title_st());
        let first = st.help_sel.saturating_sub(body_h.saturating_sub(2));
        for (idx, &(name, val)) in opts.iter().enumerate().skip(first) {
            let y = 1 + idx - first;
            if y >= body_h {
                break;
            }
            let sel = idx == st.help_sel;
            let nst = if sel { cx.hi_st() } else { fill };
            in_.text(s, 0, y, if sel { "▸ " } else { "  " }, nst);
            in_.text(s, 2, y, name, nst);
            in_.text_r(s, in_.r.w, y, val, if sel { cx.title_st() } else { cx.gtext() });
            hits.add(in_.r.x, in_.r.y + y, in_.r.w, 1, Act::HelpOpt(idx));
        }
    }
    // Divider
    let py = body_h;
    if py < in_.r.h {
        for x in 0..in_.r.w {
            in_.put(s, x, py, '─', cx.div_st());
        }
    }
    // Tappable panels row: "1cpu 2mem 3dsk 4net 5pwr 6prc 7sns 8gpu"
    if show_panels_row && py + 1 < in_.r.h {
        let pnames = ["cpu", "mem", "dsk", "net", "pwr", "prc", "sns", "gpu"];
        let bo = st.box_opts(st.has_power());
        let vis = bo.visible(kind_of(s.w, s.h));
        let av = bo.avail();
        let mut x = 0;
        for (i, nm) in pnames.iter().enumerate() {
            if i == BOX_GPU && !av[i] {
                continue;
            }
            let tag_s = sf!(8, "{}{nm}", i + 1);
            let tw = ulen(&tag_s);
            if x + tw > in_.r.w {
                break;
            }
            let st_on = if vis[i] { cx.title_st() } else { cx.inactive() };
            in_.text(s, x, py + 1, &sf!(4, "{}", i + 1), if vis[i] { cx.hi_st() } else { cx.inactive() });
            in_.text(s, x + 1, py + 1, nm, st_on);
            hits.add(in_.r.x + x, in_.r.y + py + 1, tw, 1, Act::HelpPanel(i));
            x += tw + 1;
        }
    }
    // Bottom presets & actions row (every item clickable)
    let fy = in_.r.h - 1;
    let mut x = 0;
    let items: [(&str, &str, Act); 7] = if in_.r.w >= 66 {
        [
            ("0", " def  ", Act::Key(b'0')),
            ("1", " cpu+proc  ", Act::Key(b'1')),
            ("2", " sys  ", Act::Key(b'2')),
            ("b", " view  ", Act::Key(b'b')),
            ("p", " priv  ", Act::Key(b'p')),
            ("S", " storage  ", Act::Key(b'S')),
            ("q", " quit", Act::Quit),
        ]
    } else {
        [
            ("0", "def ", Act::Key(b'0')),
            ("1", "c+p ", Act::Key(b'1')),
            ("2", "sys ", Act::Key(b'2')),
            ("", "view ", Act::Key(b'b')),
            ("", "priv ", Act::Key(b'p')),
            ("S", "disk ", Act::Key(b'S')),
            ("", "quit", Act::Quit),
        ]
    };
    for &(k, lbl, act) in &items {
        let tw = ulen(k) + ulen(lbl);
        if x + tw > in_.r.w {
            break;
        }
        let x0 = x;
        x += in_.text(s, x, fy, k, cx.hi_st());
        x += in_.text(s, x, fy, lbl, fill);
        hits.add(in_.r.x + x0, in_.r.y + fy, (x - x0).saturating_sub(1).max(2), 1, act);
    }
}
