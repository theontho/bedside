//! The `?` help and options overlay.

use super::*;
use crate::sys::Build;

pub(crate) const HELP_OPT_COUNT: usize = 15;

/// The keys the `?` overlay lists: those of the view under it.
fn help_keys(st: &State) -> Vec<(&'static str, &'static str)> {
    let common = [("p  r  q", "privacy · reconnect · quit"), ("?  Esc", "close this help")];
    let mut k: Vec<(&str, &str)> = if st.view == View::Ports {
        vec![
            ("o  n", "sort: port · program (again: reverse)"),
            ("/  Esc", "filter as you type · clear the filter"),
            ("↑↓ PgUp/Dn", "scroll the sockets · Home/End"),
            ("b  Esc", "back to the host view"),
        ]
    } else if st.view == View::Fleet && st.fleet.as_ref().is_some_and(|f| f.period_on) {
        vec![
            ("d", "period: today · 7 · 30 days"),
            ("n w c", "sort: host · kWh · cost (again: reverse)"),
            ("<  >  click", "sort by the previous · next column · a heading"),
            ("/  Esc", "filter hosts by name · clear the filter"),
            ("e  1-9", "back to the hosts · open a host"),
            ("↑↓  Enter", "pick a host · open it"),
            ("f", "host view"),
            ("PgUp/Dn", "scroll the hosts"),
        ]
    } else if st.view == View::Fleet {
        let lay = st.fleet.as_ref().map_or("auto", |f| f.layout_name());
        vec![
            ("1-9", "open a host"),
            ("↑↓←→ Enter", "pick a host · open it"),
            (
                "v",
                if lay == "auto" {
                    "cards · table (now: by size)"
                } else if lay == "cards" {
                    "cards · table (now: cards)"
                } else {
                    "cards · table (now: table)"
                },
            ),
            ("n s c m w", "sort: host · state · CPU · memory · power"),
            ("g l u", "sort: GPU · load · uptime"),
            ("<  >  click", "sort by the previous · next column · a heading"),
            ("/  Esc", "filter hosts by name · clear the filter"),
            ("o  H  D", "offline hosts · manage hosts · disconnect/reconnect"),
            ("e  r", "energy/cost over a period · retry offline hosts"),
            ("f  Tab", "host view · next host"),
            ("PgUp/Dn", "scroll the hosts"),
        ]
    } else {
        vec![
            ("1-8", "toggle boxes (cpu mem disk net pwr proc sens gpu)"),
            ("M  [ ]  click", "full-screen one panel (scroll/filter sensors, proc…) · Esc back"),
            ("+/-  h/l", "zoom history + recorded top procs · scroll · L live"),
            ("@", "go to a date or time in the history"),
            ("hover", "inspect any graph; zoomed: click, Enter, + zoom in there"),
            ("Tab  f", "next host · fleet overview"),
            ("b", "listening ports view"),
            ("s  i  I", "net sync · cycle net NIC · disk I/O graph"),
            ("/  t  G  U  x", "proc filter · tree · group · cgroup units · fold"),
            ("Enter  K", if crate::sys::IS_WINDOWS { "proc detail+graph · end it (local only)" } else { "proc detail+graph · SIGTERM (local only)" }),
            ("X", if crate::sys::IS_WINDOWS { "proc menu: end · suspend · resume · priority" } else { "proc signal menu: KILL HUP STOP… 0 any · renice" }),
            ("O", "proc threads · files · environment (own, local only)"),
            ("Space u %", "proc pause · lazy sort · % mem"),
            ("o H C T", "proc only mine · no kthreads · CPU% · TIME+"),
            ("c m d n e V", "proc sort: cpu · mem · io · net · watts · gpu (hist)"),
        ]
    };
    k.extend(common);
    k
}

/// The bed of the bedside icon (docs/bedside.svg) as 16x8 pixels, drawn two
/// to a cell with half blocks: `W` wood, `w` dark wood, `P` pillow, `C`
/// mattress, `B`/`b` blanket top and side, `H` the heartbeat.
#[rustfmt::skip]
const LOGO_BED: [&str; 8] = [
    "WW..............",
    "WW..............",
    "WWPPP...........",
    "WWPPPBBBBBHBBBBB",
    "WWCCCbHHHHHbHHHb",
    "WWCCCbbbbbbHbbbb",
    "WWWWWWWWWWWWWWWW",
    "ww............ww",
];

/// "bedside" in an 8-pixel-tall face, one string of rows per letter.
const LOGO_GLYPHS: [(char, [&str; 8]); 5] = [
    ('b', ["##...", "##...", "##...", "####.", "##.##", "##.##", "##.##", "####."]),
    ('e', [".....", ".....", ".....", ".###.", "##.##", "#####", "##...", ".####"]),
    ('d', ["...##", "...##", "...##", ".####", "##.##", "##.##", "##.##", ".####"]),
    ('s', [".....", ".....", ".....", ".####", "##...", ".###.", "...##", "####."]),
    ('i', ["..", "##", "..", "##", "##", "##", "##", "##"]),
];

/// Rows of the help banner: a margin, the half-block art, the version (and a
/// development build's label under it) and a margin above the lists.
fn banner_h(b: &Build) -> usize {
    7 + usize::from(b.label().is_some())
}
/// Columns of the help banner: bed, gap, wordmark.
const BANNER_W: usize = 16 + 3 + 38;
/// Rows of the compact banner for phone widths: the bed with the name,
/// version and label as text beside it.
const BANNER_SMALL_H: usize = 6;
/// Columns of the compact banner: bed, gap, text.
fn banner_small_w(b: &Build) -> usize {
    16 + 2 + small_text_w(b)
}
/// The compact banner's text: `bedside`, the version, and up to 16 columns
/// of the label.
fn small_text_w(b: &Build) -> usize {
    let ver = 1 + b.version_text().len();
    8.max(ver).max(b.label().map_or(0, |l| ulen(l).min(16)))
}

/// The bedside banner at the top of the `?` overlay, like btop's logo: the
/// bed icon and the name in pixel letters shaded orange to blue, the version
/// under the name's right end. `small` keeps the bed and puts the name and
/// version beside it as text, for phone widths.
fn draw_banner(s: &mut Screen, rg: Reg, bg: Ink, small: bool, build: &Build) {
    const WOOD: (u8, u8, u8) = (0xef, 0x8f, 0x2a);
    const BLUE: (u8, u8, u8) = (0x4d, 0x86, 0xf0);
    let ink = |(r, g, b): (u8, u8, u8)| Ink::rgb(r, g, b);
    let mut px = [[None::<Ink>; BANNER_W]; 8];
    for (y, row) in LOGO_BED.iter().enumerate() {
        for (x, c) in row.chars().enumerate() {
            px[y][x] = match c {
                'W' => Some(ink(WOOD)),
                'w' => Some(Ink::rgb(0xc4, 0x6f, 0x18)),
                'P' => Some(Ink::rgb(0xff, 0xff, 0xff)),
                'C' => Some(Ink::rgb(0xf6, 0xea, 0xd6)),
                'B' => Some(Ink::rgb(0x7a, 0xa6, 0xf4)),
                'b' => Some(ink(BLUE)),
                'H' => Some(Ink::rgb(0xff, 0xff, 0xff)),
                _ => None,
            };
        }
    }
    let mut x0 = 19;
    for ch in (if small { "" } else { "bedside" }).chars() {
        let Some((_, g)) = LOGO_GLYPHS.iter().find(|(c, _)| *c == ch) else { continue };
        for (y, row) in g.iter().enumerate() {
            for (dx, c) in row.chars().enumerate() {
                if c == '#' {
                    let t = (x0 + dx - 19) as f32 / 37.0;
                    let m = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
                    px[y][x0 + dx] = Some(Ink::rgb(m(WOOD.0, BLUE.0), m(WOOD.1, BLUE.1), m(WOOD.2, BLUE.2)));
                }
            }
        }
        x0 += g[0].len() + 1;
    }
    let left = (rg.r.w - if small { banner_small_w(build) } else { BANNER_W }) / 2;
    for (cy, pair) in px.chunks(2).enumerate() {
        for (x, (&top, &bot)) in pair[0].iter().zip(&pair[1]).enumerate() {
            let (ch, fg, cbg) = match (top, bot) {
                (Some(t), Some(b)) => ('▀', t, b),
                (Some(t), None) => ('▀', t, bg),
                (None, Some(b)) => ('▄', b, bg),
                (None, None) => continue,
            };
            rg.put(s, left + x, 1 + cy, ch, Style { fg, bg: cbg, bold: false, dim: false });
        }
    }
    // `v0.3.0`, or `v0.3.0dev` with `dev` in the theme's highlight and the
    // branch (commit, build time) under it
    let ver = sf!(24, "v{}", build.version);
    let mark = if build.dev { Build::DEV_MARK } else { "" };
    let (x, y) = if small { (left + 18, 3) } else { (left + BANNER_W - ulen(&ver) - mark.len(), 5) };
    if small {
        rg.text(s, x, 2, "bedside", Style { bold: true, ..rg.cx.title_st() });
    }
    let n = rg.text(s, x, y, &ver, rg.cx.gtext());
    rg.text(s, x + n, y, mark, rg.cx.hi_st());
    // the branch can name the work: not at privacy 1 and above
    if let Some(l) = build.label().filter(|_| rg.cx.privacy == 0) {
        let dim = Style { dim: true, ..rg.cx.gtext() };
        let fit = |w: usize| if ulen(l) > w { format!("{}…", cut(l, w - 1)) } else { l.to_string() };
        if small {
            rg.text(s, x, y + 1, &fit(small_text_w(build)), dim);
        } else {
            rg.text_r(s, left + BANNER_W, y + 1, &fit(BANNER_W - 19), dim);
        }
    }
}

/// `text` in lines of at most `w` columns, broken at spaces.
fn wrap(text: &str, w: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    for word in text.split(' ') {
        let last = out.last_mut().unwrap();
        if !last.is_empty() && ulen(last) + 1 + ulen(word) > w {
            out.push(word.to_string());
        } else {
            if !last.is_empty() {
                last.push(' ');
            }
            last.push_str(word);
        }
    }
    out
}

/// The keys as lines for `w` columns, each with its entry: `(entry, key,
/// text)`, the key beside the text or, in a narrow column, above it.
fn key_lines(keys: &[(&'static str, &'static str)], w: usize) -> (usize, Vec<(usize, &'static str, String)>) {
    let dx = if w < 34 { 2 } else { keys.iter().map(|(k, _)| ulen(k)).max().unwrap_or(9) + 1 };
    let mut v = Vec::new();
    for (i, &(k, desc)) in keys.iter().enumerate() {
        let mut k = k;
        if dx == 2 {
            v.push((i, std::mem::take(&mut k), String::new()));
        }
        v.extend(wrap(desc, w - dx).into_iter().map(|t| (i, std::mem::take(&mut k), t)));
    }
    (dx, v)
}

/// The first of `n` lines shown in `h` rows so that line `last` is.
fn first_line(last: usize, n: usize, h: usize) -> usize {
    (last + 1).saturating_sub(h).min(n.saturating_sub(h))
}

/// "3-12/40" when not all `n` lines fit in `h` rows.
fn range_label(first: usize, n: usize, h: usize) -> crate::tui::SBuf<16> {
    if n > h { sf!(16, "{}-{}/{n}", first + 1, (first + h).min(n)) } else { crate::tui::SBuf::new() }
}

/// Draw the centered `?` Help, Live Options, Panels & Layout Presets modal
/// over `s`, registering tap/click hits for every option, panel and action so
/// phone/Rex users never need a keyboard. Under 64 columns the keys follow
/// the options in one list. Returns how many rows the selection steps
/// through: the options, and the keys when they need scrolling.
pub(crate) fn draw_help_overlay(st: &State, cx: &Ctx, s: &mut Screen, hits: &mut Hits) -> usize {
    hits.clear();
    if s.w < 24 || s.h < 10 {
        return HELP_OPT_COUNT;
    }
    let th = cx.th;
    let mw = s.w.saturating_sub(if s.w < 56 { 2 } else { 4 }).min(110);
    // title, every option, divider, panels row (host view), actions row
    let host_view = st.view == View::Host;
    let keys = help_keys(st);
    let split = mw >= 66;
    let (dx, klines) = key_lines(&keys, if split { mw - 3 - ((mw - 2) / 2).min(44) } else { mw - 2 });
    // one list: the options, "Keys" and the keys
    let list_h = if split { HELP_OPT_COUNT.max(klines.len()) } else { HELP_OPT_COUNT + 1 + klines.len() };
    let want_h = list_h + 1 + 3 + 2 - usize::from(!host_view);
    // the banner only when it fits beside a full list of options; a compact
    // one (bed and plain name) on phone widths
    let room = |w: usize, h: usize| mw >= w + 2 && s.h.saturating_sub(2) >= want_h + h;
    let build = &st.build;
    let banner = if room(BANNER_W, banner_h(build)) {
        Some((banner_h(build), false))
    } else if room(banner_small_w(build), BANNER_SMALL_H) {
        Some((BANNER_SMALL_H, true))
    } else {
        None
    };
    let want_h = want_h + banner.map_or(0, |(h, _)| h);
    let mh = s.h.saturating_sub(2).min(want_h);
    let r = Rect { x: (s.w - mw) / 2, y: (s.h - mh) / 2, w: mw, h: mh };
    let bg = cx.bg_ink();
    let fill = Style { fg: th.main_fg, bg, bold: false, dim: false };
    panel(cx, s, r, th.cpu_box, fill);
    let close_segs: &[Seg] = if r.w >= 28 { &[("×", cx.hi_st()), (" close", cx.gtext())] } else { &[("×", cx.hi_st())] };
    let cw = tag_r(cx, s, r, r.w - 1, 0, th.cpu_box, close_segs, false);
    if cw > 0 {
        hits.add(r.x + r.w - 1 - cw, r.y, cw, 1, Act::Key(b'?'));
    }
    let full_title: [Seg; 2] = [("?", cx.hi_st()), (" help & options", cx.title_st())];
    let short_title: [Seg; 2] = [("?", cx.hi_st()), (" help", cx.title_st())];
    let title_segs: &[Seg] = if 2 + tag_width(&full_title) < r.w.saturating_sub(1 + cw) { &full_title } else { &short_title };
    tag(cx, s, r, 2, 0, th.cpu_box, title_segs, false);
    let mut in_ = cx.reg(r).sub(1, 1, r.w.saturating_sub(2), r.h.saturating_sub(2));
    if let Some((bh, small)) = banner {
        draw_banner(s, in_.sub(0, 0, in_.r.w, bh), bg, small, build);
        in_ = in_.sub(0, bh, in_.r.w, in_.r.h - bh);
    }
    if in_.r.w < 10 || in_.r.h < 4 {
        return HELP_OPT_COUNT;
    }
    let bo = cx.o;
    let onoff = |b: bool| if b { "on" } else { "off" };
    let rate_lbl = btheme::rate_label(bo.update_ms, st.interval_s);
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
    ];
    // Reserve bottom 4 rows when room: divider, tappable Panels row, Presets/Actions row
    let show_panels_row = host_view && in_.r.h >= 15;
    let footer_rows = if show_panels_row { 3 } else { 2 };
    let body_h = in_.r.h.saturating_sub(footer_rows);
    let vis_rows = body_h.saturating_sub(1);
    let rows = if split && klines.len() <= vis_rows { HELP_OPT_COUNT } else { HELP_OPT_COUNT + keys.len() };
    let help_sel = st.help_sel.min(rows - 1);
    // a selected key only scrolls: its name is marked
    let key_st = |i: usize| if help_sel == HELP_OPT_COUNT + i { Style { fg: th.title, bg, bold: true, dim: false } } else { fill };
    if split {
        // the options need about 40 columns; the keys get the rest
        let rw = (in_.r.w / 2).min(44);
        let lw = in_.r.w - rw - 1;
        for y in 0..body_h {
            in_.put(s, lw, y, '│', cx.div_st());
        }
        let last = klines.iter().rposition(|l| HELP_OPT_COUNT + l.0 == help_sel).unwrap_or(0);
        let kfirst = first_line(last, klines.len(), vis_rows);
        in_.text(s, 0, 0, "Keys", cx.title_st());
        in_.sub(0, 0, lw - 1, 1).text_r(s, lw - 1, 0, &range_label(kfirst, klines.len(), vis_rows), cx.gtext());
        for (y, (i, k, text)) in klines.iter().skip(kfirst).take(vis_rows).enumerate() {
            in_.text(s, 0, 1 + y, k, cx.hi_st());
            in_.text(s, dx, 1 + y, cut(text, lw - dx), key_st(*i));
        }
        let rg = in_.sub(lw + 2, 0, rw.saturating_sub(1), body_h);
        let first = first_line(help_sel.min(HELP_OPT_COUNT - 1), opts.len(), vis_rows);
        let scroll_ind = range_label(first, opts.len(), vis_rows);
        let hdr_room = rg.r.w.saturating_sub(if scroll_ind.is_empty() { 0 } else { ulen(&scroll_ind) + 1 });
        rg.text(s, 0, 0, cut("Options (auto-saved on change)", hdr_room), cx.title_st());
        if !scroll_ind.is_empty() && ulen(&scroll_ind) < rg.r.w {
            rg.text_r(s, rg.r.w, 0, &scroll_ind, cx.gtext());
        }
        for (idx, &(name, val)) in opts.iter().enumerate().skip(first) {
            let y = 1 + idx - first;
            if y >= rg.r.h {
                break;
            }
            let sel = idx == help_sel;
            let nst = if sel { Style { fg: th.hi_fg, bg, bold: true, dim: false } } else { fill };
            let vst = if sel { Style { fg: th.title, bg, bold: true, dim: false } } else { Style { fg: th.graph_text, bg, bold: false, dim: false } };
            let max_vw = rg.r.w.saturating_sub(8);
            let val_s = cut(val, max_vw);
            let name_room = rg.r.w.saturating_sub(2 + ulen(val_s) + 1);
            rg.text(s, 0, y, if sel { "▸ " } else { "  " }, nst);
            rg.text(s, 2, y, cut(name, name_room), nst);
            rg.text_r(s, rg.r.w, y, val_s, vst);
            hits.add(rg.r.x, rg.r.y + y, rg.r.w, 1, Act::HelpOpt(idx));
        }
    } else {
        // after the options a "Keys" line and the keys
        let total = opts.len() + 1 + klines.len();
        let last = if help_sel < opts.len() { help_sel } else { opts.len() + 1 + klines.iter().rposition(|l| opts.len() + l.0 == help_sel).unwrap_or(0) };
        let first = first_line(last, total, vis_rows);
        let scroll_ind = range_label(first, total, vis_rows);
        let hdr = if in_.r.w >= 26 + ulen(&scroll_ind) { "Options (tap; auto-saved)" } else { "Options" };
        let hdr_room = in_.r.w.saturating_sub(if scroll_ind.is_empty() { 0 } else { ulen(&scroll_ind) + 1 });
        in_.text(s, 0, 0, cut(hdr, hdr_room), cx.title_st());
        if !scroll_ind.is_empty() && ulen(&scroll_ind) < in_.r.w {
            in_.text_r(s, in_.r.w, 0, &scroll_ind, cx.gtext());
        }
        for (idx, &(name, val)) in opts.iter().enumerate().skip(first) {
            let y = 1 + idx - first;
            if y >= body_h {
                break;
            }
            let sel = idx == help_sel;
            let nst = if sel { cx.hi_st() } else { fill };
            let max_vw = in_.r.w.saturating_sub(8);
            let val_s = cut(val, max_vw);
            let name_room = in_.r.w.saturating_sub(2 + ulen(val_s) + 1);
            in_.text(s, 0, y, if sel { "▸ " } else { "  " }, nst);
            in_.text(s, 2, y, cut(name, name_room), nst);
            in_.text_r(s, in_.r.w, y, val_s, if sel { cx.title_st() } else { cx.gtext() });
            hits.add(in_.r.x, in_.r.y + y, in_.r.w, 1, Act::HelpOpt(idx));
        }
        for y in opts.len().max(first)..(first + vis_rows).min(total) {
            let at = 1 + y - first;
            let Some((i, k, text)) = (y - opts.len()).checked_sub(1).map(|l| &klines[l]) else {
                in_.text(s, 0, at, "Keys", cx.title_st());
                continue;
            };
            in_.text(s, 0, at, k, cx.hi_st());
            in_.text(s, dx, at, cut(text, in_.r.w.saturating_sub(dx)), key_st(*i));
        }
    }
    // Divider
    let py = body_h;
    if py < in_.r.h {
        for x in 0..in_.r.w {
            in_.put(s, x, py, '─', cx.div_st());
        }
    }
    // Tappable panels row: "1cpu 2mem 3dsk 4net 5pwr 6prc 7sns 8gpu" (tightens on < 39 cols so all panels fit)
    if show_panels_row && py + 1 < in_.r.h {
        let pnames_long = ["cpu", "mem", "dsk", "net", "pwr", "prc", "sns", "gpu"];
        let pnames_short = ["cp", "me", "dk", "nt", "pw", "pr", "sn", "gp"];
        let pnames_tiny = ["", "", "", "", "", "", "", ""];
        let bo = st.box_opts(st.has_power());
        let vis = bo.visible();
        let av = bo.avail();
        let shown_cnt = (0..BOX_COUNT).filter(|&i| i != BOX_GPU || av[i]).count();
        let need = |lbl_w: usize| shown_cnt * (1 + lbl_w) + shown_cnt.saturating_sub(1);
        let pnames: &[&str; BOX_COUNT] = if need(3) <= in_.r.w {
            &pnames_long
        } else if need(2) <= in_.r.w {
            &pnames_short
        } else {
            &pnames_tiny
        };
        let mut x = 0;
        for (i, nm) in pnames.iter().enumerate() {
            if i == BOX_GPU && !av[i] {
                continue;
            }
            let tw = 1 + ulen(nm);
            if x + tw > in_.r.w {
                break;
            }
            let st_on = if vis[i] { cx.title_st() } else { cx.inactive() };
            in_.text(s, x, py + 1, &sf!(4, "{}", i + 1), if vis[i] { cx.hi_st() } else { cx.inactive() });
            if !nm.is_empty() {
                in_.text(s, x + 1, py + 1, nm, st_on);
            }
            hits.add(in_.r.x + x, in_.r.y + py + 1, tw, 1, Act::HelpPanel(i));
            x += tw + 1;
        }
    }
    // Bottom presets & actions row (every item clickable)
    let fy = in_.r.h - 1;
    let mut x = 0;
    let items: [(&str, &str, Act); 7] = if in_.r.w >= 72 {
        [
            ("0", " def  ", Act::Key(b'0')),
            ("1", " cpu+proc  ", Act::Key(b'1')),
            ("2", " sys  ", Act::Key(b'2')),
            ("p", " priv  ", Act::Key(b'p')),
            ("H", " hosts  ", Act::Key(b'H')),
            ("S", " storage  ", Act::Key(b'S')),
            ("q", " quit", Act::Quit),
        ]
    } else {
        [
            ("0", "def ", Act::Key(b'0')),
            ("1", "c+p ", Act::Key(b'1')),
            ("2", "sys ", Act::Key(b'2')),
            ("", "priv ", Act::Key(b'p')),
            ("H", "hosts ", Act::Key(b'H')),
            ("S", "disk ", Act::Key(b'S')),
            ("", "quit", Act::Quit),
        ]
    };
    for &(k, lbl, act) in &items {
        // the storage page needs the storage feature; hosts needs remote hosts
        if !cfg!(feature = "storage") && act == Act::Key(b'S') {
            continue;
        }
        if (!cfg!(feature = "net") || st.hosts.len() <= 1) && act == Act::Key(b'H') {
            continue;
        }
        let tw = ulen(k) + ulen(lbl);
        if x + tw > in_.r.w {
            break;
        }
        let x0 = x;
        x += in_.text(s, x, fy, k, cx.hi_st());
        x += in_.text(s, x, fy, lbl, fill);
        let hit_w = (ulen(k) + ulen(lbl.trim_end())).max(2);
        hits.add(in_.r.x + x0, in_.r.y + fy, hit_w, 1, act);
    }
    rows
}
