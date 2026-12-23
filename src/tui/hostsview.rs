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
    let act_w = 12usize; // "[Disconnect]"
    let show_addr = cx.privacy == 0 && w >= 62;
    let status_w = if w >= 48 { 16 } else { 11 };
    let addr_w = if show_addr { ((w.saturating_sub(act_w + status_w + 6)) / 2).clamp(14, 24) } else { 0 };
    let host_w = w.saturating_sub(2 + act_w + status_w + addr_w + usize::from(show_addr) + 2).max(8);

    let x_host = 2;
    let x_addr = x_host + host_w + 1;
    let x_status = if show_addr { x_addr + addr_w + 1 } else { x_host + host_w + 1 };
    let x_act = w.saturating_sub(act_w);

    if head {
        let hst = Style { bg, ..cx.gtext() };
        in_.text(s, x_host, 0, cut("Host", host_w), hst);
        if show_addr {
            in_.text(s, x_addr, 0, cut("Address", addr_w), hst);
        }
        in_.text(s, x_status, 0, cut("Status", status_w), hst);
        in_.text_r(s, w, 0, "Action", hst);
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
