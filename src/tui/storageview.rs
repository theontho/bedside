//! The storage page (`S` in the `?` overlay): the disk limit of the host
//! shown, on a slider with notches, and the rows it splits into ("every
//! 2 s", "every minute", "every 15 min"), each with how far back
//! it goes and what it uses, linked by its growth (the planner:
//! crate::storageplan). The limit opens on what is in use: ★auto (the
//! planner's) unless one was set. Last edit wins: `←`/`→` on the limit
//! scales every row by the same ratio (`a` gives everything back to the
//! planner); on a row (`tab` picks "goes back" or "uses") it sets that
//! row, the others stay, and the limit becomes their sum ("348M (set by
//! every 2 s 90 d)"); `a` there gives the row back to the planner within
//! the limit. Enter shows what changes and what goes at once; `y` writes
//! `[retention]` and `[budget]` (the daemon writes its own config file,
//! `u`; a daemon without `storage_cfg=1` on this machine has the file
//! written here and reloads it, `l`). Over TCP the page is read-only and
//! names the command to run on that host.
use super::btop::{Ctx, Rect, Reg, panel, tag, tag_r};
use super::input::{Act, Hits};
use super::sf;
use super::term::{Screen, Style};
use super::ulen;
use crate::budget::{self, NAMES, Usage};
use crate::storageplan::{self as sp, Choice, Input, NO_LIMIT, NOTCHES, RowVal, Total};
use std::path::PathBuf;

/// Selectable cells: the limit, then "goes back" and "uses" of each row
/// (`Act::StorageRow`: 0, then 1 + 2 × row + column).
pub const ROWS: usize = 7;

/// Where a change goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Src {
    /// nowhere: read-only
    #[default]
    None,
    /// the daemon on this local socket writes its own config file (`u`)
    Daemon(String),
    /// this config file, written here, then `l` to the local daemon
    /// (None: no file to write, as in `--dump`)
    File(Option<PathBuf>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct UsageKey {
    files: usize,
    bytes: u64,
    oldest: i64,
    per_day_bits: Option<u64>,
    retention: i64,
    budget: Option<u64>,
}

#[derive(Clone, PartialEq)]
struct SummaryKey {
    choice: Choice,
    now: i64,
    marks: crate::config::StorageAuto,
    raw_every_bits: u64,
    fs: Option<sp::Fs>,
    usage: [UsageKey; 4],
    cat_lens: Option<[usize; 3]>,
}

impl SummaryKey {
    fn of(input: &Input, choice: Choice) -> Self {
        SummaryKey {
            choice,
            now: input.now,
            marks: input.marks,
            raw_every_bits: input.raw_every.to_bits(),
            fs: input.fs.clone(),
            usage: input.usage.map(|u| UsageKey {
                files: u.files,
                bytes: u.bytes,
                oldest: u.oldest,
                per_day_bits: u.per_day.map(f64::to_bits),
                retention: u.retention,
                budget: u.budget,
            }),
            cat_lens: input.cats.as_ref().map(|cats| [cats[0].files.len(), cats[1].files.len(), cats[2].files.len()]),
        }
    }
}

#[derive(Default)]
struct SummaryCache {
    key: Option<SummaryKey>,
    lines: Vec<String>,
    #[cfg(test)]
    computes: usize,
}

#[derive(Default)]
pub struct View {
    /// 0: the limit; 1..=3: the rows
    pub row: usize,
    /// in a row: 0 "goes back", 1 "uses"
    pub col: usize,
    /// what the host's files and filesystem look like (None: only the
    /// daemon's info, over TCP)
    pub input: Option<Input>,
    /// the settings as edited (None: read-only)
    pub choice: Option<Choice>,
    pub src: Src,
    /// showing what Enter would apply; `y` writes it
    pub confirm: bool,
    pub msg: String,
    /// background load or apply in flight (None: idle)
    pub busy: Option<&'static str>,
    /// the daemon keeps its history in memory for this many seconds
    /// (`storage=memory`, built without storage): nothing to show or set
    pub memory: Option<i64>,
    /// the last frame showed every line of the review: `y` may apply it
    pub review_fits: std::cell::Cell<bool>,
    /// cached `summary(input, ch)` lines invalidated automatically when
    /// facts/choice change (avoids recomputing twice per frame on confirm ticks)
    summary_cache: std::cell::RefCell<SummaryCache>,
}

impl View {
    pub fn editable(&self) -> bool {
        self.busy.is_none() && self.choice.is_some() && self.input.is_some() && self.src != Src::None
    }

    pub fn invalidate_summary(&mut self) {
        self.summary_cache.get_mut().key = None;
    }

    pub(super) fn cached_summary(&self, input: &Input, ch: &Choice) -> std::cell::Ref<'_, [String]> {
        let key = SummaryKey::of(input, *ch);
        {
            let mut cache = self.summary_cache.borrow_mut();
            if cache.key.as_ref() != Some(&key) {
                cache.lines = summary(input, ch);
                cache.key = Some(key);
                #[cfg(test)]
                {
                    cache.computes += 1;
                }
            }
        }
        std::cell::Ref::map(self.summary_cache.borrow(), |c| c.lines.as_slice())
    }

    #[cfg(test)]
    pub(crate) fn summary_computes(&self) -> usize {
        self.summary_cache.borrow().computes
    }

    pub fn dirty(&self) -> bool {
        self.input.as_ref().zip(self.choice.as_ref()).is_some_and(|(i, c)| sp::changes(i, c))
    }

    /// The plan for the settings as edited.
    #[cfg(test)]
    pub fn plan(&self) -> Option<sp::Plan> {
        Some(sp::plan(self.input.as_ref()?, self.choice.as_ref()?))
    }

    pub fn select(&mut self, delta: i32) {
        if !self.confirm {
            self.row = (self.row as i32 + delta).clamp(0, 3) as usize;
        }
    }

    /// Tab: a row's "goes back" or its "uses".
    pub fn toggle_col(&mut self) {
        if !self.confirm && self.row > 0 {
            self.col ^= 1;
        }
    }

    /// The cell `idx` (`Act::StorageRow`).
    pub fn select_cell(&mut self, idx: usize) {
        if idx == 0 {
            self.row = 0;
        } else {
            self.row = 1 + (idx - 1) / 2;
            self.col = (idx - 1) % 2;
        }
    }

    pub fn cell(&self) -> usize {
        if self.row == 0 { 0 } else { 1 + 2 * (self.row - 1) + self.col }
    }

    /// The selected value one notch up (dir > 0) or down: the limit (every
    /// row scaled with it), or a row's "goes back" or "uses" (the limit
    /// then their sum). An edge the limit cannot pass goes to `msg`.
    pub fn step(&mut self, dir: i32) -> bool {
        if self.confirm || !self.editable() {
            return false;
        }
        let Some(input) = self.input.as_ref() else { return false };
        let Some(ch) = self.choice.as_mut() else { return false };
        let before = *ch;
        let p = sp::plan(input, ch);
        match self.row {
            0 => {
                if let Some(m) = ch.set_limit(input, sp::step_total(p.total, dir)) {
                    self.msg = m;
                }
            }
            r => {
                let c = r - 1;
                let v =
                    if self.col == 0 { sp::step_days(c, p.rows[c].days, dir).map(RowVal::Days) } else { sp::step_size(p.rows[c].proj, dir).map(RowVal::Size) };
                if let Some(v) = v {
                    ch.edit_row(input, c, v);
                }
            }
        }
        *ch != before
    }

    /// The limit on notch `i` (`NO_LIMIT`: no limit), every row scaled.
    pub fn set_notch(&mut self, i: usize) -> bool {
        if self.confirm || !self.editable() || i > NO_LIMIT {
            return false;
        }
        self.row = 0;
        let (Some(input), Some(ch)) = (self.input.as_ref(), self.choice.as_mut()) else { return false };
        let before = *ch;
        let m = ch.set_limit(input, sp::total_at(i));
        self.msg = m.unwrap_or_default();
        *ch != before
    }

    /// `a`: the limit to ★auto (everything the planner's), or a row back
    /// to the planner within the limit.
    pub fn auto(&mut self) -> bool {
        if self.confirm || !self.editable() {
            return false;
        }
        let (Some(input), Some(ch)) = (self.input.as_ref(), self.choice.as_mut()) else { return false };
        let before = *ch;
        match self.row {
            0 => {
                ch.set_limit(input, Total::Auto);
            }
            r => ch.row_auto(input, r - 1),
        }
        self.msg.clear();
        *ch != before
    }
}

/// `l` in lines of at most `w` columns, broken at spaces; the lines after
/// the first are indented.
pub(super) fn wrap(l: &str, w: usize) -> Vec<String> {
    let w = w.max(8);
    let mut out = Vec::new();
    let mut cur = String::new();
    for word in l.split(' ') {
        let n = cur.chars().count();
        let pre = if out.is_empty() { 0 } else { 4 };
        if n > pre && n + 1 + word.chars().count() > w {
            out.push(std::mem::take(&mut cur));
        }
        if cur.is_empty() {
            cur = if out.is_empty() { String::new() } else { "    ".into() };
        } else {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    out.push(cur);
    out.into_iter().map(|l| super::cut(&l, w).to_string()).collect()
}

/// The lines Enter shows: each change, and what goes at once.
pub fn summary(input: &Input, ch: &Choice) -> Vec<String> {
    // against the settings as they are, not replanned for today's growth
    if !sp::changes(input, ch) {
        return vec!["nothing changes".into()];
    }
    let (old_p, new_p) = (sp::plan_now(input), sp::plan(input, ch));
    let names = sp::tier_names(input);
    let del = sp::deletions(input, &new_p);
    let mut out = Vec::new();
    let h = crate::textfmt::human_bytes;
    if sp::total_changes(input, &new_p, ch) {
        let (was, now) = (sp::current_total_text(input), new_p.total_text(ch, &names));
        out.push(format!("disk limit: {was} → {now}; levels off at ~{} → ~{} (a limit, not reserved)", h(old_p.steady), h(new_p.steady)));
    }
    let status = |r: &sp::Row| if r.set { "set" } else { "auto" };
    for (c, name) in names.iter().enumerate() {
        let (o, n) = (&old_p.rows[c], &new_p.rows[c]);
        let mut parts = Vec::new();
        let (ob, nb) = (sp::goes_back_text(o.days), sp::goes_back_text(n.days));
        if ob != nb {
            parts.push(format!("goes back {ob} → {nb}"));
        }
        let (ou, nu) = (sp::uses_text(o.proj), sp::uses_text(n.proj));
        if ou != nu {
            parts.push(format!("uses {ou} → {nu}"));
        }
        if o.set != n.set {
            parts.push(format!("{} → {}", status(o), status(n)));
        }
        if let Some(d) = del.map(|d| d[c]).filter(|d| d.files > 0) {
            parts.push(sp::deleted_line(&d, input.now));
        }
        if !parts.is_empty() {
            out.push(format!("{name}: {}", parts.join("; ")));
        }
    }
    if out.is_empty() {
        out.push("the same values, written as they are: the daemon stops replanning them".into());
    } else if del.is_some_and(|d| d.iter().all(|d| d.files == 0)) {
        out.push("nothing is deleted at once".into());
    }
    out
}

/// The limit's cell ("256M ★auto", "348M", "no limit") and what follows
/// it ("(set by every 2 s 90 d)").
fn limit_text(p: &sp::Plan, ch: &Choice, names: &[String; 3]) -> (String, String) {
    let full = p.total_text(ch, names);
    match full.find(" (") {
        Some(i) => (full[..i].to_string(), full[i + 1..].to_string()),
        None => (full, String::new()),
    }
}

/// Draw the Enter confirmation/review summary inside the storage page.
#[allow(clippy::too_many_arguments)]
fn draw_review(v: &View, cx: &Ctx, s: &mut Screen, hits: &mut Hits, in_: super::btop::Reg, host: &str, input: &Input, ch: &Choice, fill: Style, mut y: usize) {
    let (w, h) = (in_.r.w, in_.r.h);
    let foot = h - 2;
    let mut lines = Vec::new();
    for l in v.cached_summary(input, ch).iter() {
        lines.extend(wrap(l, w - 3));
    }
    let fits = y + 1 + lines.len() <= foot;
    v.review_fits.set(fits);
    if fits {
        in_.text(s, 1, y, super::cut(&format!("apply to {host}:"), w - 1), cx.title_st());
        y += 1;
        for l in &lines {
            in_.text(s, if l.starts_with(' ') { 1 } else { 3 }, y, l, fill);
            y += 1;
        }
    } else {
        let msg = "the changes do not fit this window: make it larger to review them, or run bedside storage --dry-run on the host";
        for l in wrap(msg, w - 1).into_iter().take(foot.saturating_sub(y)) {
            in_.text(s, 1, y, &l, fill);
            y += 1;
        }
    }
    let what = match &v.src {
        Src::Daemon(_) => "the daemon writes its config file and reloads",
        Src::File(Some(_)) => "writes config.toml and reloads the daemon",
        _ => "--dump: nothing is written",
    };
    let keys: &[(&str, &str, Act)] =
        if fits { &[("y", " apply  ", Act::Key(b'y')), ("n", " back", Act::Key(b'n'))] } else { &[("n", " back", Act::Key(b'n'))] };
    let mut x = 1;
    for &(k, l, a) in keys {
        let x0 = x;
        x += in_.text(s, x, foot, k, cx.hi_st());
        x += in_.text(s, x, foot, l, fill);
        hits.add(in_.r.x + x0, in_.r.y + foot, x - x0, 1, a);
    }
    in_.text(s, 1, foot + 1, super::cut(what, w - 1), cx.gtext());
}

/// Draw the storage limit slider (marks above, bar with knob + ∞, notch labels
/// below) and register clickable/draggable notch hitboxes.
#[allow(clippy::too_many_arguments)]
fn draw_slider(
    cx: &Ctx,
    s: &mut Screen,
    hits: &mut Hits,
    in_: super::btop::Reg,
    p: &sp::Plan,
    rec: &sp::Rec,
    used: f64,
    sel_st: Style,
    marks: bool,
    labels: bool,
    edit: bool,
    y: &mut usize,
) {
    let w = in_.r.w;
    let th = cx.th;
    let bg = cx.bg_ink();
    let bw = w - 4;
    let xs = |pos: f64| 1 + ((pos / NO_LIMIT as f64) * (bw - 1) as f64).round() as usize;
    let knob = xs(sp::slider_pos(p.total.map(|t| t as f64)));
    let mark_row = *y;
    if marks {
        let use_st = Style { fg: th.used.e, bg, bold: true, dim: false };
        let st_st = Style { fg: th.cached.e, bg, bold: true, dim: false };
        let rec_st = Style { fg: th.hi_fg, bg, bold: true, dim: false };
        let r = budget::fmt_size(rec.bytes());
        let items = [
            (xs(rec.notch as f64), '★', format!("★ {r} recommended"), rec_st),
            (xs(sp::slider_pos(Some(used))), '▼', "▼ now".to_string(), use_st),
            (xs(sp::slider_pos(Some(p.steady))), '◆', "◆ settles".to_string(), st_st),
        ];
        let mut taken = vec![false; w + 1];
        for (gx, g, _, st) in &items {
            in_.put(s, *gx, *y, *g, *st);
            taken[*gx] = true;
        }
        for (gx, _, label, st) in &items {
            let n = ulen(label);
            if gx + n < w && (gx + 1..gx + n + 1).all(|x| !taken[x]) {
                in_.text(s, *gx, *y, label, *st);
                for t in &mut taken[*gx..gx + n + 1] {
                    *t = true;
                }
            }
        }
        *y += 1;
    }
    let notch_x: Vec<usize> = (0..=NO_LIMIT).map(|i| xs(i as f64)).collect();
    for x in 1..=bw {
        let (ch_, st) = if x == knob {
            ('●', Style { fg: th.title, bg, bold: true, dim: false })
        } else if x < knob {
            ('━', Style { fg: th.cpu.at(x as f64 / bw as f64), bg, bold: false, dim: false })
        } else if notch_x.contains(&x) {
            ('┼', cx.inactive())
        } else {
            ('─', cx.inactive())
        };
        in_.put(s, x, *y, ch_, st);
    }
    in_.text(s, bw + 2, *y, "∞", if p.total.is_none() { sel_st } else { cx.gtext() });
    *y += 1;
    if labels {
        // the limit's and the recommended notch first, then the ends,
        // then the rest left to right, each only where it does not touch
        // another
        let sel_notch = p.total.and_then(|t| NOTCHES.iter().rposition(|&n| n <= t));
        let mut order: Vec<usize> = sel_notch.into_iter().chain([rec.notch, 0, NO_LIMIT - 1]).chain(0..NO_LIMIT).collect();
        order.dedup();
        let mut taken = vec![false; w + 2];
        for i in order {
            let l = budget::fmt_size(NOTCHES[i]);
            let n = ulen(&l);
            let x0 = (notch_x[i] + 1).saturating_sub(n.div_ceil(2)).max(1).min(w.saturating_sub(n));
            if (x0.saturating_sub(1)..(x0 + n + 1).min(w + 1)).any(|x| taken[x]) {
                continue;
            }
            for t in &mut taken[x0..x0 + n] {
                *t = true;
            }
            let st = if Some(i) == sel_notch {
                sel_st
            } else if i == rec.notch {
                cx.hi_st()
            } else {
                cx.gtext()
            };
            in_.text(s, x0, *y, &l, st);
        }
        *y += 1;
    }
    if edit {
        // a click or drag along the slider picks the notch nearest it
        let rows = (mark_row, *y - mark_row);
        for i in 0..=NO_LIMIT {
            let lo = if i == 0 { 0 } else { (notch_x[i - 1] + notch_x[i]) / 2 + 1 };
            let hi = if i == NO_LIMIT { w } else { (notch_x[i] + notch_x[i + 1]) / 2 + 1 };
            hits.add(in_.r.x + lo, in_.r.y + rows.0, hi - lo, rows.1, Act::StorageNotch(i));
        }
    }
}

/// Draw the storage page's bottom message line and interactive key legend.
#[allow(clippy::too_many_arguments)]
fn draw_footer(
    v: &View,
    cx: &Ctx,
    s: &mut Screen,
    hits: &mut Hits,
    in_: super::btop::Reg,
    fill: Style,
    dim: Style,
    edit: bool,
    wide: bool,
    msg_line: bool,
    msg_y: usize,
    keys_y: usize,
) {
    let w = in_.r.w;
    if edit {
        if msg_line {
            let (l, st) = if !v.msg.is_empty() {
                (cx.scrub(&v.msg).into_owned(), cx.warn_st())
            } else if v.dirty() {
                ("unsaved: Enter shows what changes before anything is written".to_string(), cx.gtext())
            } else if v.row == 0 {
                ("←→ scales every row · a row edit sets the limit".to_string(), dim)
            } else {
                ("a row's two values follow its growth · a gives it back".to_string(), dim)
            };
            in_.text(s, 1, msg_y, super::cut(&l, w - 1), st);
        }
        let all: [(&str, &str, Act); 6] = [
            ("←→", " change  ", Act::Key(b'+')),
            ("↑↓", " row  ", Act::Key(b'j')),
            ("tab", " goes back/uses  ", Act::Key(b'\t')),
            ("a", " auto  ", Act::Key(b'a')),
            ("Enter", " review & apply  ", Act::Key(b'\r')),
            ("q", " close", Act::Key(b'q')),
        ];
        // narrow (a phone): the cells are tapped, so the keys that apply
        let few: [(&str, &str, Act); 4] =
            [("←→", " set  ", Act::Key(b'+')), ("a", " auto  ", Act::Key(b'a')), ("Enter", " apply  ", Act::Key(b'\r')), ("q", " close", Act::Key(b'q'))];
        let keys: &[(&str, &str, Act)] = if wide { &all } else { &few };
        let mut x = 1;
        for &(k, l, a) in keys {
            if x + ulen(k) + ulen(l) > w {
                continue;
            }
            let x0 = x;
            x += in_.text(s, x, keys_y, k, cx.hi_st());
            x += in_.text(s, x, keys_y, l, fill);
            hits.add(in_.r.x + x0, in_.r.y + keys_y, x - x0, 1, a);
        }
    } else if let Some(busy) = v.busy {
        if msg_line {
            in_.text(s, 1, msg_y, super::cut(busy, w - 1), cx.hi_st());
            in_.text(s, 1, keys_y, "q", cx.hi_st());
            in_.text(s, 2, keys_y, " close", fill);
            hits.add(in_.r.x + 1, in_.r.y + keys_y, 7, 1, Act::Key(b'q'));
        } else {
            in_.text(s, 1, keys_y, super::cut(busy, w - 1), cx.hi_st());
        }
    } else {
        let msg = cx.scrub(&v.msg);
        let why = if v.msg.is_empty() { "read-only over TCP" } else { &msg };
        let line = format!("{why} · on that host: bedside storage --target auto");
        if msg_line {
            in_.text(s, 1, msg_y, super::cut(&line, w - 1), cx.gtext());
            in_.text(s, 1, keys_y, "q", cx.hi_st());
            in_.text(s, 2, keys_y, " close", fill);
            hits.add(in_.r.x + 1, in_.r.y + keys_y, 7, 1, Act::Key(b'q'));
        } else {
            in_.text(s, 1, keys_y, super::cut(&line, w - 1), cx.gtext());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_storage_cell(
    v: &View,
    s: &mut Screen,
    hits: &mut Hits,
    in_: Reg,
    edit: bool,
    roomy: bool,
    fill: Style,
    sel_st: Style,
    end: usize,
    y: usize,
    idx: usize,
    txt: &str,
) {
    let sel = edit && v.cell() == idx && !v.confirm;
    let shown = if roomy { sf!(48, "‹ {txt} ›") } else { sf!(48, "‹{txt}›") };
    let n = ulen(&shown);
    let x = end.saturating_sub(n);
    if sel {
        in_.text(s, x, y, &shown, sel_st);
        hits.add(in_.r.x + x, in_.r.y + y, 1, 1, Act::Key(b'-'));
        hits.add(in_.r.x + x + n.saturating_sub(1), in_.r.y + y, 1, 1, Act::Key(b'+'));
        hits.add(in_.r.x + x + 1, in_.r.y + y, n.saturating_sub(2), 1, Act::StorageRow(idx));
    } else {
        let pad = if roomy { 2 } else { 1 };
        in_.text(s, x + pad, y, txt, fill);
        if edit {
            hits.add(in_.r.x + x, in_.r.y + y, n, 1, Act::StorageRow(idx));
        }
    }
}

fn draw_storage_note(s: &mut Screen, in_: Reg, input: &Input, ch: &Choice, p: &sp::Plan, rec: &sp::Rec, y: usize) {
    let cx = in_.cx;
    let dim = Style { dim: true, ..cx.gtext() };
    let w = in_.r.w;
    let (l, st) = if let Some(m) = p.below_minimum().or_else(|| p.over_limit()) {
        (m, cx.warn_st())
    } else {
        // a filesystem mounted in a home directory: "fs 1" at privacy
        let on = input.fs.as_ref().map_or(String::new(), |f| format!(" for {}", cx.anon.mount(cx.privacy, &f.mount)));
        let r = budget::fmt_size(rec.bytes());
        let why = match ch.total {
            Total::Auto if rec.auto_capped() => format!("auto caps at {} ({r} recommended{on})", budget::fmt_size(sp::AUTO_CAP)),
            Total::Auto => format!("★auto is the recommended {r}{on}"),
            _ => format!("★ {r} recommended{on}"),
        };
        let l = format!("a limit, not reserved · {why}");
        (if ulen(&l) < w { l } else { why }, dim)
    };
    in_.text(s, 1, y, super::cut(&l, w - 1), st);
}

#[allow(clippy::too_many_arguments)]
fn draw_storage_rows(
    v: &View,
    cx: &Ctx,
    s: &mut Screen,
    hits: &mut Hits,
    in_: Reg,
    names: &[String; 3],
    p: &sp::Plan,
    edit: bool,
    roomy: bool,
    header: bool,
    fill: Style,
    sel_st: Style,
    dim: Style,
    msg_y: usize,
    y: &mut usize,
) {
    let w = in_.r.w;
    let (rg, ru) = if roomy { (28, 42) } else { (24, w.min(36)) };
    let xstat = ru + 3;
    let status = xstat + 4 <= w;
    if header {
        in_.text(s, 1, *y, "detail", dim);
        in_.text_r(s, rg - usize::from(roomy) - 1, *y, "goes back", dim);
        in_.text_r(s, ru - usize::from(roomy) - 1, *y, "uses", dim);
        *y += 1;
    }
    for (c, name) in names.iter().enumerate() {
        if *y >= msg_y {
            break;
        }
        let row = &p.rows[c];
        let sel_row = edit && v.row == c + 1;
        if sel_row {
            in_.put(s, 0, *y, '▶', cx.title_st());
        }
        in_.text(s, 1, *y, super::cut(name, rg.saturating_sub(13).max(12)), if sel_row { cx.title_st() } else { fill });
        draw_storage_cell(v, s, hits, in_, edit, roomy, fill, sel_st, rg, *y, 1 + 2 * c, &sp::goes_back_text(row.days));
        let u = if row.estimated { sf!(32, "~{}", sp::uses_text(row.proj)) } else { sf!(32, "{}", sp::uses_text(row.proj)) };
        draw_storage_cell(v, s, hits, in_, edit, roomy, fill, sel_st, ru, *y, 2 + 2 * c, &u);
        if status {
            in_.text(s, xstat, *y, if row.set { "set" } else { "auto" }, if row.set { fill } else { dim });
        }
        *y += 1;
    }
}

/// The page over `s` (a framed panel like the `?` overlay). `figs` is the
/// use as the daemon reports it (`store.*` in its info), for a page
/// without its own figures (over TCP).
pub fn draw(v: &View, cx: &Ctx, s: &mut Screen, hits: &mut Hits, host: &str, figs: Option<([Usage; 4], bool)>, now: i64) {
    hits.clear();
    if s.w < 24 || s.h < 8 {
        if s.w > 0 && s.h > 0 {
            let y = s.h / 2;
            s.repeat(0, y, ' ', s.w, Style::PLAIN);
            s.text(0, y, "storage: too small · q closes", Style::BOLD, s.w);
        }
        return;
    }
    let th = cx.th;
    let mw = if s.w <= 84 { s.w } else { (s.w - 4).min(100) };
    let review = match (&v.input, v.choice) {
        (Some(i), Some(ch)) if v.confirm && v.editable() => {
            let lw = mw.saturating_sub(5);
            v.cached_summary(i, &ch).iter().map(|l| wrap(l, lw).len()).sum::<usize>() + 6
        }
        _ => 0,
    };
    let mh = s.h.saturating_sub(2).min(review.max(15));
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
    let close = |s: &mut Screen, hits: &mut Hits, y: usize| {
        in_.text(s, 1, y, "q", cx.hi_st());
        in_.text(s, 2, y, " close", fill);
        hits.add(in_.r.x + 1, in_.r.y + y, 7, 1, Act::Key(b'q'));
    };
    if let Some(secs) = v.memory {
        let l0 = sf!(96, "memory only: this daemon keeps the last {} min of samples in memory", secs / 60);
        let lines = [&*l0, "nothing is written to disk: no files, retention or budgets to set", "(a daemon built without the storage feature)"];
        for (y, l) in lines.iter().enumerate().take(h.saturating_sub(1)) {
            in_.text(s, 1, y, super::cut(l, w - 1), if y == 0 { fill } else { cx.gtext() });
        }
        close(s, hits, h - 1);
        return;
    }
    let tmp;
    let input: &Input = match (&v.input, figs) {
        (Some(i), _) => i,
        (None, _) if v.busy.is_some() => {
            in_.text(s, 1, 0, super::cut(v.busy.unwrap_or("loading storage…"), w - 1), cx.gtext());
            close(s, hits, h - 1);
            return;
        }
        (None, Some((u, auto))) => {
            tmp = Input::from_usage(u, auto, now);
            &tmp
        }
        (None, None) => {
            in_.text(s, 1, 0, super::cut("this host's daemon does not report storage use", w - 1), cx.gtext());
            if !v.msg.is_empty() {
                in_.text(s, 1, 1, super::cut(&cx.scrub(&v.msg), w - 1), cx.gtext());
            }
            close(s, hits, h - 1);
            return;
        }
    };
    let edit = v.editable();
    let ch = v.choice.unwrap_or_else(|| {
        let mut c = Choice::literal(input);
        if input.marks.total {
            c.total = Total::Auto;
        }
        c
    });
    let mut p = sp::plan(input, &ch);
    if v.choice.is_none() {
        let set = Choice::current(input).set;
        for (r, s) in p.rows.iter_mut().zip(set) {
            r.set = s;
        }
    }
    let rec = sp::recommend(input);
    let names = sp::tier_names(input);
    let wide = w >= 70;
    let roomy = w >= 50;
    let sel_st = Style { fg: th.title, bg, bold: true, dim: false };
    let dim = Style { dim: true, ..cx.gtext() };
    let spare = h.saturating_sub(6);
    let (note, header, marks, msg_line, gap, labels) = (spare >= 1, spare >= 2, spare >= 3, spare >= 4, spare >= 5, spare >= 6 && w >= 76);
    let mut y = 0;
    let mut x = 1 + in_.text(s, 1, y, "disk limit ", cx.title_st());
    let (lim, by) = limit_text(&p, &ch, &names);
    if edit && v.cell() == 0 {
        let shown = if roomy { sf!(48, "‹ {lim} ›") } else { sf!(48, "‹{lim}›") };
        let end = x + ulen(&shown);
        draw_storage_cell(v, s, hits, in_, edit, roomy, fill, sel_st, end, y, 0, &lim);
        x = end;
    } else {
        let n = in_.text(s, x, y, &lim, fill);
        if edit {
            hits.add(in_.r.x + x, in_.r.y + y, n, 1, Act::StorageRow(0));
        }
        x += n;
    }
    if !by.is_empty() && x + 2 < w {
        x += 1 + in_.text(s, x + 1, y, super::cut(&by, w - x - 1), fill);
    }
    let used = input.usage[3].bytes as f64;
    let h_ = crate::textfmt::human_bytes;
    let sum = if wide && by.is_empty() {
        sf!(64, "   using {} now · levels off at ~{}", h_(used), h_(p.steady))
    } else {
        sf!(64, "  {} now · ~{}", h_(used), h_(p.steady))
    };
    if x + ulen(&sum) <= w {
        in_.text(s, x, y, &sum, cx.gtext());
    }
    y += 1;
    if v.confirm && edit {
        draw_review(v, cx, s, hits, in_, host, input, &ch, fill, y);
        return;
    }
    draw_slider(cx, s, hits, in_, &p, &rec, used, sel_st, marks, labels, edit, &mut y);
    if note {
        draw_storage_note(s, in_, input, &ch, &p, &rec, y);
        y += 1;
    }
    if gap {
        y += 1;
    }
    let keys_y = h - 1;
    let msg_y = keys_y - usize::from(msg_line);
    draw_storage_rows(v, cx, s, hits, in_, &names, &p, edit, roomy, header, fill, sel_st, dim, msg_y, &mut y);
    draw_footer(v, cx, s, hits, in_, fill, dim, edit, wide, msg_line, msg_y, keys_y);
}

/// The `store.*` lines of a daemon's info, when all four are there, and
/// whether its total is auto (`store.limit=auto`).
pub fn from_info(get: impl Fn(&str) -> Option<String>) -> Option<([Usage; 4], bool)> {
    let mut u: [Usage; 4] = Default::default();
    for (i, slot) in u.iter_mut().enumerate() {
        let name = if i == 3 { "total" } else { NAMES[i] };
        *slot = budget::parse_info(&get(&format!("store.{name}"))?)?;
    }
    Some((u, get("store.limit").as_deref() == Some("auto")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86400;
    const MB: u64 = 1 << 20;

    fn input() -> Input {
        let mut u: [Usage; 4] = Default::default();
        let pd = [3.0 * MB as f64, 300.0 * 1024.0, 20.0 * 1024.0];
        for c in 0..3 {
            u[c] = Usage { files: 10, bytes: (pd[c] * 5.0) as u64, oldest: 0, per_day: Some(pd[c]), retention: sp::default_retention()[c], budget: None };
            u[3].bytes += u[c].bytes;
        }
        // the daemon's auto total: the recommended 512M capped
        u[3].budget = Some(256 * MB);
        let mut i = Input::from_usage(u, true, 1_796_601_600);
        i.fs = Some(sp::Fs { mount: "/".into(), size: 2 << 40, free: 1 << 40 });
        i.raw_every = 2.0;
        i
    }

    fn view() -> View {
        let i = input();
        let c = Choice::current(&i);
        View { input: Some(i), choice: Some(c), src: Src::File(None), ..View::default() }
    }

    #[test]
    fn keys_edit_the_limit_and_the_rows() {
        let mut v = view();
        assert!(v.editable() && !v.dirty());
        assert_eq!(v.choice.unwrap().total, Total::Auto);
        // the limit up a notch: every row twice what auto gave it
        let before = v.plan().unwrap().rows.map(|r| r.proj);
        assert!(v.step(1) && v.choice.unwrap().total == Total::Size(512 * MB));
        let after = v.plan().unwrap().rows.map(|r| r.proj);
        assert!((0..3).all(|c| (after[c] - 2.0 * before[c]).abs() <= MB as f64), "{before:?} {after:?}");
        assert!(v.step(-1) && v.choice.unwrap() == Choice::auto() && !v.dirty(), "back onto auto");
        assert!(v.set_notch(4));
        assert_eq!(v.choice.unwrap().total, Total::Size(128 * MB));
        assert!(!v.set_notch(4));
        assert!(v.dirty());
        // far down: the limit stops where every row is at its minimum
        assert!(v.set_notch(0));
        assert!(v.msg.starts_with("disk limit can't go below "), "{}", v.msg);
        v.msg.clear();
        // a: ★auto again
        assert!(v.auto() && v.choice.unwrap() == Choice::auto());
        // every 2 s goes back one notch further: 14 days (its week under auto)
        v.select(1);
        assert_eq!(v.plan().unwrap().rows[0].days.round(), 7.0);
        assert!(v.step(1));
        let p = v.plan().unwrap();
        assert_eq!((p.rows[0].retention, p.rows[0].set), (14 * DAY, true));
        assert!((p.rows[0].proj / MB as f64 - 42.0).abs() < 0.01);
        let sum: f64 = p.rows.iter().map(|r| r.proj).sum();
        assert_eq!(p.total, Some(((sum / MB as f64).ceil() as u64) * MB), "the limit is the sum");
        // its "uses" a notch up: 64M, 21 days
        v.toggle_col();
        assert_eq!(v.cell(), 2);
        assert!(v.step(1));
        let p = v.plan().unwrap();
        assert_eq!((p.rows[0].budget, p.rows[0].days.round()), (Some(64 * MB), 21.0));
        // a: the row back to the planner, the limit as it is
        let t = p.total;
        assert!(v.auto());
        let p = v.plan().unwrap();
        assert_eq!((p.total, p.rows[0].set), (t, false));
        v.select_cell(5);
        assert_eq!((v.row, v.col), (3, 0));
        // read-only: nothing moves
        v.src = Src::None;
        assert!(!v.step(1) && !v.set_notch(0) && !v.auto());
    }

    #[test]
    fn the_summary_says_what_changes() {
        let v = view();
        let i = v.input.as_ref().unwrap();
        let base = v.choice.unwrap();
        assert_eq!(summary(i, &base), ["nothing changes"]);
        // a row edit: the limit up to the sum, that row's values
        let mut ch = base;
        ch.edit_row(i, 0, RowVal::Days(90 * DAY));
        let l = summary(i, &ch);
        assert!(l[0].starts_with("disk limit: 256M ★auto → ") && l[0].contains(" (set by every 2 s 90 d); levels off at ~"), "{l:?}");
        assert!(l.iter().any(|x| x.starts_with("every 2 s: goes back 30 days → 90 days; uses 90 MiB → 270 MiB; auto → set")), "{l:?}");
        // a limit edit: every row scaled
        let mut ch = base;
        ch.set_limit(i, Total::Size(128 * MB));
        let l = summary(i, &ch);
        assert!(l[0].starts_with("disk limit: 256M ★auto → 128M; "), "{l:?}");
        assert!(l.iter().any(|x| x.starts_with("every minute: goes back ")), "{l:?}");
    }
}
