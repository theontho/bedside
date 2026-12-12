//! The storage page (`S` in the `?` overlay): disk use per category, growth,
//! retention, size budgets and the steady size they lead to. On the local
//! host the retention and budgets can be changed: ←/→ step through presets,
//! Enter writes the `[retention]` / `[budget]` keys into the config file
//! (nothing else in it changes) and asks the daemon to reload them. Remote
//! hosts are read-only (the network API never changes settings).
use super::btop::{Ctx, Rect, panel, tag, tag_r};
use super::input::{Act, Hits};
use super::term::{Screen, Style};
use super::ulen;
use crate::budget::{self, NAMES, Usage};
use crate::config::Storage;
use crate::sys;

/// Editable cells: retention and budget of raw, 1m, 15m, jobs, then the
/// total budget.
pub const ROWS: usize = 9;

const DAY: i64 = 86400;
const RET_PRESETS: [&[i64]; 4] =
    [&[1, 3, 7, 14, 30, 60, 90, 180, 365], &[30, 90, 180, 365, 730, 1095, 1825, 3650], &[365, 730, 1825, 3650, 7300], &[7, 30, 90, 180, 365, 730]];
const MB: u64 = 1 << 20;
/// Budget presets; None (off) comes first.
const BUDGET_PRESETS: [u64; 11] = [10 * MB, 25 * MB, 50 * MB, 100 * MB, 250 * MB, 500 * MB, 1024 * MB, 2048 * MB, 5120 * MB, 10240 * MB, 20480 * MB];

#[derive(Default)]
pub struct View {
    pub sel: usize,
    /// what the config file holds (local host only)
    pub base: Option<Storage>,
    /// the settings as edited, not yet saved
    pub edit: Option<Storage>,
    /// figures measured here when the daemon does not send them
    pub local_use: Option<[Usage; 5]>,
    pub msg: String,
    /// the daemon keeps its history in memory for this many seconds
    /// (`storage=memory`, built without storage): nothing to show or set
    pub memory: Option<i64>,
}

/// The preset after (dir > 0) or before `cur` in `p`.
fn step_in(p: &[i64], cur: i64, dir: i32) -> i64 {
    if dir > 0 { p.iter().copied().find(|&v| v > cur).unwrap_or(cur) } else { p.iter().rev().copied().find(|&v| v < cur).unwrap_or(cur) }
}

fn step_budget(cur: Option<u64>, dir: i32) -> Option<u64> {
    match (cur, dir > 0) {
        (None, true) => Some(BUDGET_PRESETS[0]),
        (None, false) => None,
        (Some(b), true) => Some(BUDGET_PRESETS.iter().copied().find(|&v| v > b).unwrap_or(b)),
        (Some(b), false) => BUDGET_PRESETS.iter().rev().copied().find(|&v| v < b),
    }
}

impl View {
    pub fn dirty(&self) -> bool {
        self.edit.is_some() && self.edit != self.base
    }

    pub fn select(&mut self, delta: i32) {
        self.sel = (self.sel as i32 + delta).rem_euclid(ROWS as i32) as usize;
    }

    /// Change the selected setting to the next (dir > 0) or previous preset.
    pub fn step(&mut self, dir: i32) -> bool {
        let Some(e) = self.edit.as_mut() else { return false };
        let before = *e;
        match self.sel {
            8 => e.budgets.total = step_budget(e.budgets.total, dir),
            s if s % 2 == 0 => {
                let c = s / 2;
                let p: Vec<i64> = RET_PRESETS[c].iter().map(|d| d * DAY).collect();
                e.retention[c] = step_in(&p, e.retention[c], dir);
            }
            s => e.budgets.cat[s / 2] = step_budget(e.budgets.cat[s / 2], dir),
        }
        *e != before
    }
}

/// "30 d", "90 m" for retentions that are not whole days.
fn fmt_ret(secs: i64) -> String {
    if secs % DAY == 0 { format!("{} d", secs / DAY) } else { format!("{} m", secs / 60) }
}

/// Short sizes for narrow columns: "9.6M", "1.0G", "800k".
fn short(b: f64) -> String {
    let s = sys::human_bytes(b);
    match s.split_once(' ') {
        Some((n, u)) => format!("{n}{}", &u[..1]).replace('B', ""),
        None => s,
    }
}

/// The page over `s` (a framed panel like the `?` overlay). `figs` is the
/// use as the daemon reports it (`store.*` in its info), else `local_use`.
pub fn draw(v: &View, cx: &Ctx, s: &mut Screen, hits: &mut Hits, host: &str, local: bool, figs: Option<[Usage; 5]>) {
    hits.clear();
    if s.w < 24 || s.h < 8 {
        // the page still takes the keys: say so rather than draw nothing
        if s.w > 0 && s.h > 0 {
            let y = s.h / 2;
            s.repeat(0, y, ' ', s.w, Style::PLAIN);
            s.text(0, y, "storage: too small · q closes", Style::BOLD, s.w);
        }
        return;
    }
    let th = cx.th;
    let mw = s.w.saturating_sub(if s.w < 56 { 2 } else { 4 }).min(96);
    let mh = s.h.saturating_sub(2).min(12);
    let r = Rect { x: (s.w - mw) / 2, y: (s.h - mh) / 2, w: mw, h: mh };
    let bg = cx.bg_ink();
    let fill = Style { fg: th.main_fg, bg, bold: false, dim: false };
    panel(cx, s, r, th.mem_box, fill);
    tag(cx, s, r, 2, 0, th.mem_box, &[("S", cx.hi_st()), (" storage · ", cx.title_st()), (super::cut(host, mw.saturating_sub(26)), fill)], false);
    let cw = tag_r(cx, s, r, r.w - 1, 0, th.mem_box, &[("×", cx.hi_st()), (" close", cx.gtext())], false);
    if cw > 0 {
        hits.add(r.x + r.w - 1 - cw, r.y, cw, 1, Act::Key(b'q'));
    }
    let in_ = cx.reg(r).sub(1, 1, r.w.saturating_sub(2), r.h.saturating_sub(2));
    let (w, h) = (in_.r.w, in_.r.h);
    if h < 4 {
        return;
    }
    if w < 34 {
        in_.text(s, 0, 0, super::cut("a wider window shows storage", w), cx.gtext());
        return;
    }
    if let Some(secs) = v.memory {
        // a live-only daemon: read-only, whichever host
        let lines = [
            format!("memory only: this daemon keeps the last {} min of samples in memory", secs / 60),
            "nothing is written to disk: no files, retention or budgets to set".to_string(),
            "(a daemon built without the storage feature)".to_string(),
        ];
        for (y, l) in lines.iter().enumerate().take(h.saturating_sub(1)) {
            in_.text(s, 0, y, super::cut(l, w), if y == 0 { fill } else { cx.gtext() });
        }
        in_.text(s, 0, h - 1, "q", cx.hi_st());
        in_.text(s, 1, h - 1, " close", fill);
        hits.add(in_.r.x, in_.r.y + h - 1, 7, 1, Act::Key(b'q'));
        return;
    }
    let figs = figs.or(v.local_use);
    let Some(u) = figs else {
        in_.text(s, 0, 0, super::cut("this host's daemon does not report storage use", w), cx.gtext());
        return;
    };
    // settings shown: the edited ones locally, else what the daemon uses
    let ret = |c: usize| v.edit.map_or(u[c].retention, |e| e.retention[c]);
    let bud = |c: usize| match v.edit {
        Some(e) if c == 4 => e.budgets.total,
        Some(e) => e.budgets.cat[c],
        None => u[c].budget,
    };
    let changed = |row: usize| match (v.edit, v.base) {
        (Some(e), Some(b)) => match row {
            8 => e.budgets.total != b.budgets.total,
            r if r % 2 == 0 => e.retention[r / 2] != b.retention[r / 2],
            r => e.budgets.cat[r / 2] != b.budgets.cat[r / 2],
        },
        _ => false,
    };
    // columns: name, used, per day, retention, budget, projection
    let wide = w >= 66;
    let (x_used, x_day, x_ret, x_bud) = if wide { (16, 27, 37, 48) } else { (14, 14, 23, 33) };
    let x_proj = x_bud + 2;
    let head = cx.gtext();
    in_.text_r(s, x_used, 0, "used", head);
    if wide {
        in_.text_r(s, x_day, 0, "per day", head);
    }
    in_.text_r(s, x_ret, 0, "keep", head);
    in_.text_r(s, x_bud, 0, "budget", head);
    if w > x_proj + 6 {
        in_.text(s, x_proj, 0, "steady size → fits?", head);
    }
    let footer = if h >= 9 { 3 } else { 2 };
    let rows_h = h.saturating_sub(footer);
    let sel_st = Style { fg: th.title, bg, bold: true, dim: false };
    let mut steady_sum: Option<f64> = None;
    for (i, x) in u.iter().enumerate() {
        let y = 1 + i;
        if y >= rows_h {
            break;
        }
        let name = if i == 4 { "total" } else { NAMES[i] };
        in_.text(s, 0, y, name, if i == 4 { cx.title_st() } else { fill });
        let ws = |b: f64| if wide { sys::human_bytes(b) } else { short(b) };
        in_.text_r(s, x_used, y, &ws(x.bytes as f64), fill);
        if wide {
            in_.text_r(s, x_day, y, &x.per_day.map_or("-".into(), ws), fill);
        }
        let mut cell = |s: &mut Screen, row: usize, end: usize, txt: &str| {
            let sel = v.sel == row && local;
            let txt = if changed(row) { format!("{txt}*") } else { txt.to_string() };
            let txt = if sel { format!("‹{txt}›") } else { txt };
            in_.text_r(s, end + usize::from(sel), y, &txt, if sel { sel_st } else { fill });
            if local {
                hits.add(in_.r.x + end.saturating_sub(9), in_.r.y + y, 10, 1, Act::StorageRow(row));
            }
        };
        if i < 4 {
            cell(s, 2 * i, x_ret, &fmt_ret(ret(i)));
        }
        let b = bud(i);
        let row = if i == 4 { 8 } else { 2 * i + 1 };
        cell(s, row, x_bud, &b.map_or("off".into(), |b| if wide { sys::human_bytes(b as f64) } else { short(b as f64) }));
        // projection with the settings as shown
        let steady = if i == 4 { steady_sum } else { x.per_day.map(|d| d * ret(i) as f64 / DAY as f64) };
        if i < 4
            && let Some(st) = steady
        {
            steady_sum = Some(steady_sum.unwrap_or(0.0) + st);
        }
        if w > x_proj + 6 {
            let mut p = steady.map_or("-".to_string(), |st| format!("~{}", if wide { sys::human_bytes(st) } else { short(st) }));
            match (b, steady) {
                (Some(b), Some(st)) if st > b as f64 => {
                    if i == 4 {
                        p.push_str(", trims all");
                    } else if let Some(d) = x.per_day.filter(|d| *d > 0.0) {
                        p.push_str(&format!(", holds ~{} d", (b as f64 / d).floor() as i64));
                    }
                }
                (Some(_), Some(_)) => p.push_str(", fits"),
                _ => {}
            }
            in_.text(s, x_proj, y, super::cut(&p, w - x_proj), cx.gtext());
        }
    }
    // footer: keys, then the last message or what saving does
    let fy = h - footer;
    if local {
        let keys: [(&str, &str, Act); 4] =
            [("↑↓", " pick  ", Act::Key(b'k')), ("←→", " change  ", Act::Key(b'+')), ("Enter", " save  ", Act::Key(b'\r')), ("q", " close", Act::Key(b'q'))];
        let mut x = 0;
        for (k, l, a) in keys {
            if x + ulen(k) + ulen(l) > w {
                break;
            }
            let x0 = x;
            x += in_.text(s, x, fy + footer - 2, k, cx.hi_st());
            x += in_.text(s, x, fy + footer - 2, l, fill);
            hits.add(in_.r.x + x0, in_.r.y + fy + footer - 2, x - x0, 1, a);
        }
        let note = if !v.msg.is_empty() {
            v.msg.clone()
        } else if v.dirty() {
            "unsaved: Enter writes config.toml and reloads the daemon".to_string()
        } else {
            "the daemon applies these at its next hourly retention pass".to_string()
        };
        in_.text(s, 0, fy + footer - 1, super::cut(&note, w), cx.gtext());
    } else {
        in_.text(s, 0, fy + footer - 2, super::cut("read-only: set [retention] and [budget] in that host's config.toml", w), cx.gtext());
        in_.text(s, 0, fy + footer - 1, "q", cx.hi_st());
        in_.text(s, 1, fy + footer - 1, " close", fill);
        hits.add(in_.r.x, in_.r.y + fy + footer - 1, 7, 1, Act::Key(b'q'));
    }
    if footer == 3 {
        // a line about the rule, when there is room
        let rule = "over budget: oldest whole files go first; total trims the tier furthest through its retention";
        in_.text(s, 0, fy, super::cut(rule, w), Style { dim: true, ..cx.gtext() });
    }
}

/// The `store.*` lines of a daemon's info, when all five are there.
pub fn from_info(get: impl Fn(&str) -> Option<String>) -> Option<[Usage; 5]> {
    let mut u: [Usage; 5] = Default::default();
    for (i, slot) in u.iter_mut().enumerate() {
        let name = if i == 4 { "total" } else { NAMES[i] };
        *slot = budget::parse_info(&get(&format!("store.{name}"))?)?;
    }
    Some(u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_step_and_stop_at_the_ends() {
        assert_eq!(step_in(&[7, 14, 30], 20, 1), 30);
        assert_eq!(step_in(&[7, 14, 30], 20, -1), 14);
        assert_eq!(step_in(&[7, 14, 30], 30, 1), 30);
        assert_eq!(step_budget(None, 1), Some(10 * MB));
        assert_eq!(step_budget(Some(10 * MB), -1), None);
        assert_eq!(step_budget(Some(300 * MB), -1), Some(250 * MB));
        assert_eq!(step_budget(Some(20480 * MB), 1), Some(20480 * MB));
        assert_eq!(short(9.6 * 1048576.0), "9.6M");
        assert_eq!(short(512.0), "512");
        let mut v = View { edit: Some(Storage::of(&crate::config::Config::default())), ..View::default() };
        v.base = v.edit;
        assert!(!v.dirty());
        v.sel = 0;
        assert!(v.step(1));
        assert_eq!(v.edit.unwrap().retention[0], 60 * DAY);
        v.select(-1);
        assert_eq!(v.sel, 8);
        assert!(v.step(1));
        assert_eq!(v.edit.unwrap().budgets.total, Some(10 * MB));
        assert!(v.dirty());
    }
}
