//! Hosts settings overlay (`H` in `?` help or fleet view): inspect every
//! configured host's state and disconnect or manually reconnect remote hosts
//! (auto-saved as `disconnected = true` in `config.toml`).

use super::btop::{Ctx, Rect, Seg, panel, tag, tag_r, tag_width};
use super::draw::ListScroll;
use super::input::{Act, Hits, Nav};
use super::term::{Screen, Style};
use super::{cut, sf, ulen};

#[derive(Default)]
pub(crate) struct View {
    pub sel: usize,
    pub scroll: ListScroll,
    pub msg: String,
}

impl View {
    pub(crate) fn select(&mut self, delta: isize, len: usize) {
        if len == 0 {
            self.sel = 0;
            return;
        }
        let cur = self.sel.min(len - 1) as isize;
        self.sel = (cur + delta).rem_euclid(len as isize) as usize;
    }

    pub(crate) fn nav(&mut self, n: Nav, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let old = self.sel.min(len - 1);
        let page = self.scroll.room().max(1);
        self.sel = match n {
            Nav::Up => old.saturating_sub(1),
            Nav::Down => (old + 1).min(len - 1),
            Nav::PageUp => old.saturating_sub(page),
            Nav::PageDown => (old + page).min(len - 1),
            Nav::Home => 0,
            Nav::End => len - 1,
        };
        self.sel != old
    }
}

pub(crate) struct RowInfo {
    pub idx: usize,
    pub name: String,
    pub addr: String,
    pub machine: String,
    pub status: String,
    pub disconnected: bool,
    pub is_local: bool,
    pub live: bool,
    pub warn: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cols {
    show_addr: bool,
    host_w: usize,
    addr_w: usize,
    status_w: usize,
    act_w: usize,
    x_host: usize,
    x_addr: usize,
    x_status: usize,
    x_act: usize,
}

/// Compute non-overlapping column widths and x-offsets for the `H` Hosts modal.
///
/// Widens `status_w` up to 24 cols when space allows so dual-boot status labels
/// like `"standby (win-minipc)"` and `"standby (lin-minipc)"` render unclipped
/// without squeezing `Host` or `Address` below readable minimums.
fn layout_cols(w: usize, privacy: u8) -> Cols {
    let act_w = if w >= 35 { 12 } else { (w / 3).clamp(6, 12) };
    // Require enough room for readable Host (>=15), Address (>=14), and full
    // dual-boot standby status (>=22) plus 2-col marker, 3 gaps, and Action (12).
    let show_addr = privacy == 0 && w >= 68;
    let (host_w, addr_w, status_w) = if show_addr {
        let avail = w.saturating_sub(5 + act_w);
        let status_w = avail.saturating_sub(34).clamp(22, 24);
        let rem = avail.saturating_sub(status_w);
        let addr_w = (rem / 2).clamp(14, 24);
        let host_w = rem.saturating_sub(addr_w);
        (host_w, addr_w, status_w)
    } else if w >= 35 {
        let avail = w.saturating_sub(4 + act_w);
        let status_w = avail.saturating_sub(14).clamp(11, 24);
        let host_w = avail.saturating_sub(status_w);
        (host_w, 0, status_w)
    } else {
        let avail = w.saturating_sub(4 + act_w);
        let status_w = (avail / 2).min(11);
        let host_w = avail.saturating_sub(status_w);
        (host_w, 0, status_w)
    };
    let x_host = 2;
    let x_addr = if show_addr { x_host + host_w + 1 } else { 0 };
    let x_status = if show_addr { x_addr + addr_w + 1 } else { x_host + host_w + 1 };
    let x_act = w.saturating_sub(act_w);
    Cols { show_addr, host_w, addr_w, status_w, act_w, x_host, x_addr, x_status, x_act }
}

/// Draw the centered `H` Hosts settings modal over `s`, registering click/tap
/// hit targets on every remote host row so desktop and phone/Rex users can
/// disconnect or reconnect with one click/tap.
pub(crate) fn draw(v: &View, rows: &[RowInfo], cx: &Ctx, s: &mut Screen, hits: &mut Hits) {
    hits.clear();
    if s.w < 24 || s.h < 8 {
        return;
    }
    let th = cx.th;
    let mw = s.w.saturating_sub(if s.w < 56 { 2 } else { 4 }).min(96);
    let has_msg = !v.msg.is_empty();
    let want_h = rows.len().max(1) + 5 + usize::from(has_msg);
    let mh = s.h.saturating_sub(2).min(want_h).max(7);
    let r = Rect { x: (s.w - mw) / 2, y: (s.h - mh) / 2, w: mw, h: mh };
    let bg = cx.bg_ink();
    let fill = Style { fg: th.main_fg, bg, bold: false, dim: false };
    panel(cx, s, r, th.net_box, fill);

    let close_segs: &[Seg] = if r.w >= 28 { &[("×", cx.hi_st()), (" close", cx.gtext())] } else { &[("×", cx.hi_st())] };
    let cw = tag_r(cx, s, r, r.w - 1, 0, th.net_box, close_segs, false);
    if cw > 0 {
        hits.add(r.x + r.w - 1 - cw, r.y, cw, 1, Act::Key(b'H'));
    }
    let full_title: [Seg; 2] = [("H", cx.hi_st()), (" hosts · disconnect / reconnect", cx.title_st())];
    let short_title: [Seg; 2] = [("H", cx.hi_st()), (" hosts", cx.title_st())];
    let title_segs: &[Seg] = if 2 + tag_width(&full_title) < r.w.saturating_sub(1 + cw) { &full_title } else { &short_title };
    tag(cx, s, r, 2, 0, th.net_box, title_segs, false);

    let in_ = cx.reg(r).sub(1, 1, r.w.saturating_sub(2), r.h.saturating_sub(2));
    if in_.r.w < 16 || in_.r.h < 4 {
        return;
    }
    let footer_rows = 2 + usize::from(has_msg);
    let head = in_.r.h >= footer_rows + 2;
    let y0 = usize::from(head);
    let list_h = in_.r.h.saturating_sub(y0 + footer_rows);
    let w = in_.r.w;

    // Column layout: host, optional addr (only at privacy 0 when wide), status, action
    let cols = layout_cols(w, cx.privacy);
    let Cols { show_addr, host_w, addr_w, status_w, act_w, x_host, x_addr, x_status, x_act } = cols;

    if head {
        let hst = Style { bg, ..cx.gtext() };
        in_.text(s, x_host, 0, cut("Host", host_w), hst);
        if show_addr {
            in_.text(s, x_addr, 0, cut("Address", addr_w), hst);
        }
        in_.text(s, x_status, 0, cut("Status", status_w), hst);
        in_.text_r(s, w, 0, cut("Action", act_w), hst);
    }

    let sel = if rows.is_empty() { 0 } else { v.sel.min(rows.len() - 1) };
    let mut first = v.scroll.layout(rows.len(), list_h);
    if sel < first {
        first = sel;
    } else if list_h > 0 && sel >= first + list_h {
        first = sel + 1 - list_h;
    }

    if rows.is_empty() && list_h > 0 {
        in_.text(s, 2, y0, "no remote hosts configured in [hosts]", Style { bg, ..cx.gtext() });
    }
    for (k, row) in rows.iter().enumerate().skip(first).take(list_h) {
        let y = y0 + k - first;
        let picked = k == sel;
        let mark_st = if picked { Style { fg: th.hi_fg, bg, bold: true, dim: false } } else { fill };
        let name_st = if picked {
            Style { fg: th.hi_fg, bg, bold: true, dim: false }
        } else if row.disconnected {
            Style { fg: th.graph_text, bg, bold: false, dim: true }
        } else {
            Style { fg: th.title, bg, bold: false, dim: false }
        };
        let stat_st = if row.live {
            Style { bg, ..cx.pct_style(Some(0.0)) }
        } else if row.warn {
            Style { bg, ..cx.warn_st() }
        } else {
            Style { fg: th.graph_text, bg, bold: false, dim: row.disconnected }
        };
        in_.text(s, 0, y, if picked { "▸ " } else { "  " }, mark_st);
        let disp_name = if cx.privacy == 0 && !row.machine.is_empty() && ulen(&row.name) + ulen(&row.machine) + 3 <= host_w {
            sf!(64, "{} ({})", row.name, row.machine)
        } else {
            sf!(64, "{}", row.name)
        };
        in_.text(s, x_host, y, cut(&disp_name, host_w), name_st);
        if show_addr {
            in_.text(s, x_addr, y, cut(&row.addr, addr_w), Style { fg: th.graph_text, bg, bold: false, dim: row.disconnected });
        }
        in_.text(s, x_status, y, cut(&row.status, status_w), stat_st);

        let (act_txt, act_st) = if row.is_local {
            ("(local)", Style { fg: th.graph_text, bg, bold: false, dim: true })
        } else if row.disconnected {
            ("[Reconnect]", Style { fg: th.hi_fg, bg, bold: true, dim: false })
        } else if picked {
            ("[Disconnect]", Style { fg: th.title, bg, bold: true, dim: false })
        } else {
            ("[Disconnect]", Style { fg: th.graph_text, bg, bold: false, dim: false })
        };
        if x_act < w {
            in_.text_r(s, w, y, cut(act_txt, w.saturating_sub(x_act)), act_st);
        }
        if !row.is_local {
            hits.add(in_.r.x, in_.r.y + y, w, 1, Act::HostToggle(row.idx));
        }
    }

    let mut fy = y0 + list_h;
    if has_msg && fy < in_.r.h {
        in_.text(s, 0, fy, cut(&cx.scrub(&v.msg), w), Style { bg, ..cx.hi_st() });
        fy += 1;
    }
    if fy < in_.r.h {
        for x in 0..w {
            in_.put(s, x, fy, '─', cx.div_st());
        }
        fy += 1;
    }
    if fy < in_.r.h {
        let mut x = 0;
        let items: [(&str, &str, Option<Act>); 4] = if w >= 56 {
            [
                ("Enter", " disconnect/reconnect  ", Some(Act::Key(b'\r'))),
                ("r", " retry offline  ", Some(Act::Key(b'r'))),
                ("↑↓", " select  ", None),
                ("Esc", " close", Some(Act::Key(b'H'))),
            ]
        } else {
            [("Enter", " toggle ", Some(Act::Key(b'\r'))), ("r", " retry ", Some(Act::Key(b'r'))), ("", "", None), ("Esc", " back", Some(Act::Key(b'H')))]
        };
        for &(k, lbl, act) in &items {
            let tw = ulen(k) + ulen(lbl);
            if tw == 0 || x + tw > w {
                continue;
            }
            let x0 = x;
            x += in_.text(s, x, fy, k, Style { bg, ..cx.hi_st() });
            x += in_.text(s, x, fy, lbl, fill);
            if let Some(a) = act {
                hits.add(in_.r.x + x0, in_.r.y + fy, (ulen(k) + ulen(lbl.trim_end())).max(2), 1, a);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen_lines(s: &Screen) -> Vec<String> {
        (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>()).collect()
    }

    fn sample_rows() -> Vec<RowInfo> {
        vec![
            RowInfo {
                idx: 0,
                name: "local".into(),
                addr: "/tmp/bedside.sock".into(),
                machine: String::new(),
                status: "local".into(),
                disconnected: false,
                is_local: true,
                live: true,
                warn: false,
            },
            RowInfo {
                idx: 1,
                name: "lin-minipc".into(),
                addr: "100.86.204.19:7777".into(),
                machine: "minipc".into(),
                status: "standby (win-minipc)".into(),
                disconnected: false,
                is_local: false,
                live: false,
                warn: false,
            },
            RowInfo {
                idx: 2,
                name: "win-minipc".into(),
                addr: "100.77.201.81:7777".into(),
                machine: "minipc".into(),
                status: "standby (lin-minipc)".into(),
                disconnected: false,
                is_local: false,
                live: false,
                warn: false,
            },
            RowInfo {
                idx: 3,
                name: "mac-mini-m6".into(),
                addr: "100.101.111.42:7777".into(),
                machine: String::new(),
                status: "live".into(),
                disconnected: false,
                is_local: false,
                live: true,
                warn: false,
            },
            RowInfo {
                idx: 4,
                name: "rpi4-hermes".into(),
                addr: "100.121.233.80:7777".into(),
                machine: String::new(),
                status: "disconnected".into(),
                disconnected: true,
                is_local: false,
                live: false,
                warn: false,
            },
        ]
    }

    #[test]
    fn layout_cols_no_overlap_across_all_widths() {
        for privacy in [0u8, 1, 2] {
            for w in 16..=120 {
                let c = layout_cols(w, privacy);
                assert_eq!(c.x_host, 2, "w={w} privacy={privacy}");
                assert!(c.host_w > 0, "w={w} privacy={privacy}");
                assert!(c.status_w > 0, "w={w} privacy={privacy}");
                assert!(c.act_w >= 6, "w={w} privacy={privacy}");
                assert_eq!(c.x_act + c.act_w, w, "w={w} privacy={privacy}");
                if c.show_addr {
                    assert_eq!(privacy, 0, "w={w}");
                    assert!(c.host_w >= 14, "w={w}: host_w={}", c.host_w);
                    assert!(c.addr_w >= 14, "w={w}: addr_w={}", c.addr_w);
                    assert!(c.status_w >= 22, "w={w}: status_w={}", c.status_w);
                    assert_eq!(c.x_addr, c.x_host + c.host_w + 1, "w={w}");
                    assert_eq!(c.x_status, c.x_addr + c.addr_w + 1, "w={w}");
                } else {
                    assert_eq!(c.addr_w, 0, "w={w} privacy={privacy}");
                    assert_eq!(c.x_status, c.x_host + c.host_w + 1, "w={w} privacy={privacy}");
                }
                assert!(c.x_status + c.status_w < c.x_act, "overlap at w={w} privacy={privacy}: {c:?}");
            }
        }
    }

    #[test]
    fn standby_status_renders_unclipped_on_wide_and_medium_widths() {
        let v = View::default();
        let rows = sample_rows();
        let cx = Ctx::DEFAULT;

        // Wide (100x24 and 120x24): full host (machine), full address, full standby status, full action.
        for (sw, sh) in [(100, 24), (120, 24)] {
            let mut s = Screen::default();
            s.resize(sw, sh);
            let mut hits = Hits::default();
            draw(&v, &rows, &cx, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "{sw}x{sh}");
            let out = screen_lines(&s).join("\n");
            assert!(out.contains("Address"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("lin-minipc (minipc)"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("100.86.204.19:7777"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("standby (win-minipc) "), "{sw}x{sh}:\n{out}");
            assert!(out.contains("standby (lin-minipc) "), "{sw}x{sh}:\n{out}");
            assert!(out.contains("[Disconnect]"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("[Reconnect]"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("(local)"), "{sw}x{sh}:\n{out}");
        }

        // Standard 80-col terminal: address still visible and standby status unclipped with gap before Action.
        {
            let mut s = Screen::default();
            s.resize(80, 24);
            let mut hits = Hits::default();
            draw(&v, &rows, &cx, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "80x24");
            let out = screen_lines(&s).join("\n");
            assert!(out.contains("Address"), "80x24:\n{out}");
            assert!(out.contains("standby (win-minipc) "), "80x24:\n{out}");
            assert!(out.contains("standby (lin-minipc) "), "80x24:\n{out}");
            assert!(out.contains("[Disconnect]"), "80x24:\n{out}");
        }

        // Medium (60x24 and 64x24): Address hidden so standby status renders completely unclipped.
        for (sw, sh) in [(60, 24), (64, 24)] {
            let mut s = Screen::default();
            s.resize(sw, sh);
            let mut hits = Hits::default();
            draw(&v, &rows, &cx, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "{sw}x{sh}");
            let out = screen_lines(&s).join("\n");
            assert!(!out.contains("Address"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("standby (win-minipc) "), "{sw}x{sh}:\n{out}");
            assert!(out.contains("standby (lin-minipc) "), "{sw}x{sh}:\n{out}");
            assert!(out.contains("[Disconnect]"), "{sw}x{sh}:\n{out}");
        }
    }

    #[test]
    fn narrow_and_privacy_layouts_do_not_overlap() {
        let v = View::default();
        let rows = sample_rows();

        // Narrow/mobile widths stay clean, clipped == 0, and preserve column separation.
        for (sw, sh) in [(44, 16), (36, 16), (24, 12)] {
            let mut s = Screen::default();
            s.resize(sw, sh);
            let mut hits = Hits::default();
            draw(&v, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "{sw}x{sh}");
            let out = screen_lines(&s).join("\n");
            assert!(out.contains("Host"), "{sw}x{sh}:\n{out}");
            assert!(!out.contains("Address"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("lin-"), "{sw}x{sh}:\n{out}");
        }

        // Privacy >= 1 hides Address and machine suffix while keeping standby status unclipped.
        let mut s = Screen::default();
        s.resize(100, 24);
        let mut hits = Hits::default();
        let priv_cx = Ctx { privacy: 1, ..Ctx::DEFAULT };
        draw(&v, &rows, &priv_cx, &mut s, &mut hits);
        assert_eq!(s.clipped, 0);
        let out = screen_lines(&s).join("\n");
        assert!(!out.contains("Address"), "{out}");
        assert!(!out.contains("(minipc)"), "{out}");
        assert!(out.contains("standby (win-minipc) "), "{out}");
        assert!(out.contains("[Disconnect]"), "{out}");
    }
}
