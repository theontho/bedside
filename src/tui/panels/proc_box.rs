use super::*;

// ---------------------------------------------------------------- drawing

/// A byte rate for a column headed "/s": "1.2M", "0".
pub(super) fn rate(cx: &btop::Ctx, v: Option<f64>) -> super::super::SBuf<24> {
    match v {
        None => sf!(24, "-"),
        Some(x) if x < 0.5 => sf!(24, "0"),
        Some(x) => cx.human(x, ""),
    }
}

/// The command line without what the name already says: arguments after
/// argv[0] when argv[0] is the program itself, else argv[0]'s base name and
/// the arguments.
pub fn args_tail<'a>(name: &str, args: &'a str) -> &'a str {
    // a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
    if args.starts_with('/') && !name.is_empty() {
        let mut pos = 0;
        while let Some(rel) = args[pos..].find(name) {
            let at = pos + rel;
            let end = at + name.len();
            if at > 0
                && args.as_bytes()[at - 1] == b'/'
                && (end == args.len() || args.as_bytes()[end] == b' ')
                && (!args[..at].contains(' ') || args[..at].contains(".app/"))
            {
                return args[end..].trim_start_matches(' ');
            }
            // the next match may start inside this one (one byte further)
            pos = at + args[at..].chars().next().map_or(1, char::len_utf8);
        }
    }
    let sp = args.find(' ').unwrap_or(args.len());
    let argv0 = &args[..sp];
    let Some(slash) = argv0.rfind('/') else { return args };
    let base = &argv0[slash + 1..];
    let rest = args[sp..].trim_start_matches(' ');
    // macOS truncates p_comm to 16 bytes
    if base == name || (name.len() >= 15 && base.starts_with(name)) {
        return rest;
    }
    &args[argv0.len() - base.len()..]
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Col {
    Pid,
    User,
    Cpu,
    Gpu,
    Mem,
    Disk,
    Net,
    Energy,
    Threads,
    Time,
}

pub(super) fn is_sort_col(c: Col, k: Key) -> bool {
    matches!(
        (k, c),
        (Key::Cpu, Col::Cpu) | (Key::Mem, Col::Mem) | (Key::Disk, Col::Disk) | (Key::Net, Col::Net) | (Key::Energy, Col::Energy) | (Key::Time, Col::Time)
    )
}

pub(super) fn sum_pair(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    if a.is_none() && b.is_none() { None } else { Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)) }
}

pub(super) fn row_rank(r: &procs::Row, k: Key) -> Option<f64> {
    match k {
        Key::Cpu => r.cpu,
        Key::Mem => r.mem,
        Key::Disk => sum_pair(r.rd, r.wr),
        Key::Net => sum_pair(r.rx, r.tx),
        Key::Energy => r.watts,
        Key::Time => r.time,
    }
}

pub(super) fn group_display_label<'a>(cx: &btop::Ctx, g: &'a GroupRollup<'_>) -> Cow<'a, str> {
    if g.id.is_cgroup { cx.cgroup(&g.id.key) } else { cx.program(&g.id.key, &g.agg.args) }
}

/// Cumulative CPU time as top's TIME+: "1:23.45" (minutes:seconds.hundredths)
/// under an hour, then "12h05m", then "3d04h".
pub fn fmt_time(secs: f64) -> super::super::SBuf<16> {
    let s = if secs.is_finite() && secs > 0.0 { secs } else { 0.0 };
    let cs = (s * 100.0) as u64;
    let whole = cs / 100;
    if whole < 3600 {
        sf!(16, "{}:{:02}.{:02}", whole / 60, whole % 60, cs % 100)
    } else if whole < 100 * 3600 {
        sf!(16, "{}h{:02}m", whole / 3600, whole % 3600 / 60)
    } else {
        sf!(16, "{}d{:02}h", whole / 86400, whole % 86400 / 3600)
    }
}

/// Process CPU% as shown: of one core, or (proc_per_core off) of the whole
/// machine (`cores` logical CPUs).
pub(super) fn cpu_shown(o: &btheme::Opts, v: Option<f64>, cores: f64) -> Option<f64> {
    if o.proc_per_core || cores <= 1.0 { v } else { v.map(|x| x / cores) }
}

/// The process box: a header row and one row per process, sorted by the
/// chosen key; the sort keys the host offers are tags in the top border,
/// the scroll position in the bottom one.
/// Top-border badges (active filter/mode flags on the left) and interactive
/// sort/mode tags (`cpu`/`mem`/…/`Units`/`-hist`/`Grp`/`tree`/`own` on the right).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_proc_border_tags(
    pv: &PanelState,
    info: &Info,
    hits: &mut super::super::input::Hits,
    cx: &btop::Ctx,
    s: &mut Screen,
    r: Rect,
    col: Ink,
    has_cgroups: bool,
) {
    let mut left_end = 10usize;
    if pv.filter_edit || !pv.filter.is_empty() {
        let max_f = r.w.saturating_sub(left_end + 4);
        let ftxt = if pv.filter_edit {
            let full = sf!(56, "/{}_", pv.filter);
            if ulen(&full) <= max_f {
                full
            } else if max_f >= 4 {
                // Keep the tail while typing so the user sees what they just entered.
                let keep = max_f - 3; // "/…<tail>_"
                let tail: String = pv.filter.chars().rev().take(keep).collect::<Vec<_>>().into_iter().rev().collect();
                sf!(56, "/…{tail}_")
            } else {
                sf!(56, "/_")
            }
        } else {
            let full = sf!(56, "/{}", pv.filter);
            if ulen(&full) <= max_f {
                full
            } else if max_f >= 3 {
                sf!(56, "/{}…", cut(&pv.filter, max_f - 2))
            } else {
                sf!(56, "/")
            }
        };
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[(&ftxt, cx.hi_st())], false);
    }
    if pv.paused {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("paused", cx.warn_st())], false);
    }
    if pv.tree && r.w >= btop::BARE_BELOW {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("tree", cx.title_st())], false);
    }
    if pv.grouped && r.w >= btop::BARE_BELOW {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("grp", cx.title_st())], false);
    }
    if pv.sticky {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("lazy", cx.title_st())], false);
    }
    if pv.scope_mine && r.w >= btop::BARE_BELOW {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("mine", cx.title_st())], false);
    }
    if pv.hide_kernel && r.w >= btop::BARE_BELOW {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("no kthreads", cx.title_st())], false);
    }
    // a bare box has no bottom border to say it on
    if let Some(tot) = pv.partial_total_procs().filter(|_| cx.bare && pv.selects()) {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[(&sf!(32, "top {}/{tot}", pv.top_rows()), cx.gtext())], false);
    }
    // sort keys, right-aligned in the top border: "cpu" with its hotkey
    // letter lit (TIME+ is "Time", for T), as "Io" and "sync" are;
    // narrower: "c▼ m d"; narrower still: only the active key.
    let arrow = if pv.reverse { "▲" } else { "▼" };
    let mut full_w = 0;
    let mut short_w = 0;
    for (i, k) in procs::KEYS.iter().enumerate() {
        if !has_key(info, *k) {
            continue;
        }
        let act = usize::from(pv.key == *k);
        full_w += 2 + KEY_NAMES[i].len() + act;
        short_w += 2 + 1 + act;
    }
    let mode = if full_w + left_end <= r.w {
        2
    } else if short_w + left_end <= r.w {
        1
    } else {
        0
    };
    let mut end = r.w.saturating_sub(1);
    for i in (0..SORT_KEYS.len()).rev() {
        let k = procs::KEYS[i];
        if !has_key(info, k) {
            continue;
        }
        let active = pv.key == k;
        if mode == 0 && !active {
            continue;
        }
        let kb = [SORT_KEYS[i]];
        let ks = std::str::from_utf8(&kb).unwrap_or("?");
        let name =
            if mode == 2 { sf!(16, "{}{}", &KEY_NAMES[i][1..], if active { arrow } else { "" }) } else { sf!(16, "{}", if active { arrow } else { "" }) };
        let segs: [Seg; 2] = [(ks, cx.hi_st()), (&name, if active { cx.title_st() } else { cx.inactive() })];
        if end < left_end + btop::tag_width(&segs) {
            break;
        }
        let w = btop::tag_r(cx, s, r, end, 0, col, &segs, false);
        if w == 0 {
            break;
        }
        // a click on the tag sorts as its key does
        hits.add(r.x + end - w, r.y, w, 1, Act::Key(SORT_KEYS[i]));
        end -= w;
    }
    if has_cgroups {
        let full: [Seg; 2] = [("U", cx.hi_st()), ("nits", cx.inactive())];
        let short: [Seg; 1] = [("U", cx.hi_st())];
        let segs: &[Seg] = if end > left_end + btop::tag_width(&full) {
            &full
        } else if end > left_end + btop::tag_width(&short) {
            &short
        } else {
            &[]
        };
        if !segs.is_empty() {
            let w = btop::tag_r(cx, s, r, end, 0, col, segs, false);
            if w > 0 {
                hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'U'));
                end -= w;
            }
        }
    }
    if info.serves_top_procs() {
        let full: [Seg; 2] = [("-", cx.hi_st()), ("hist", cx.inactive())];
        let short: [Seg; 1] = [("-", cx.hi_st())];
        let segs: &[Seg] = if end > left_end + btop::tag_width(&full) {
            &full
        } else if end > left_end + btop::tag_width(&short) {
            &short
        } else {
            &[]
        };
        if !segs.is_empty() {
            let w = btop::tag_r(cx, s, r, end, 0, col, segs, false);
            if w > 0 {
                hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'-'));
                end -= w;
            }
        }
    }
    // Tappable `Grp`, `tree` and `own` (scope) tags when room permits, lit
    // like `Io` and `sync`; only the key letter when the name won't fit.
    // (The order reverses with the active sort key, tapped again.)
    for (name, on) in [("Grp", pv.grouped), ("tree", pv.tree), ("own", pv.scope_mine)] {
        let (ks, rest) = name.split_at(1);
        let rest_st = if on { cx.title_st() } else { cx.inactive() };
        let full: [Seg; 2] = [(ks, cx.hi_st()), (rest, rest_st)];
        let short: [Seg; 1] = [(ks, if on { cx.hi_st() } else { cx.inactive() })];
        let segs: &[Seg] = if end > left_end + btop::tag_width(&full) {
            &full
        } else if end > left_end + btop::tag_width(&short) {
            &short
        } else {
            break;
        };
        let w = btop::tag_r(cx, s, r, end, 0, col, segs, false);
        if w == 0 {
            break;
        }
        hits.add(r.x + end - w, r.y, w, 1, Act::Key(ks.as_bytes()[0]));
        end -= w;
    }
}

/// Compute which process table columns stay visible for width `w_`, dropping
/// lower-priority non-sort columns until `NAME_MIN` fits, and return `(on, name_w)`.
pub(super) fn fit_proc_columns(want: &[(Col, usize, bool); 10], w_: usize, sort_key: Key) -> ([bool; 10], usize) {
    let mut on: [bool; 10] = want.map(|x| x.2);
    const NAME_MIN: usize = 14;
    const DROP_ORDER: [Col; 9] = [Col::Threads, Col::Gpu, Col::Time, Col::User, Col::Net, Col::Disk, Col::Energy, Col::Pid, Col::Mem];
    loop {
        let used: usize = want.iter().zip(on).filter(|(_, o)| *o).map(|(x, _)| x.1).sum();
        if used + NAME_MIN <= w_ {
            break;
        }
        let mut dropped = false;
        'd: for dc in DROP_ORDER {
            for (i, x) in want.iter().enumerate() {
                if x.0 == dc && on[i] && !is_sort_col(dc, sort_key) {
                    on[i] = false;
                    dropped = true;
                    break 'd;
                }
            }
        }
        if !dropped {
            break;
        }
    }
    let fixed: usize = want.iter().zip(on).filter(|(_, o)| *o).map(|(x, _)| x.1).sum();
    (on, w_.saturating_sub(fixed))
}

/// Draw the process table column header row.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_proc_table_header(
    s: &mut Screen,
    table_in: Reg,
    cx: &btop::Ctx,
    pv: &PanelState,
    want: &[(Col, usize, bool); 10],
    on: &[bool; 10],
    name_w: usize,
    grouped: bool,
    any_args: bool,
    per_core: bool,
) {
    let mut x = 0;
    let hs = cx.title_st();
    let prog = if grouped {
        "Group"
    } else if cx.privacy == 0 && any_args && name_w >= 18 {
        "Program  Command"
    } else {
        "Program"
    };
    if !on[0] {
        table_in.text(s, 0, 0, prog, hs);
        x = name_w;
    }
    for (i, c) in want.iter().enumerate() {
        if !on[i] {
            continue;
        }
        if c.0 == Col::Pid {
            table_in.text_r(s, x + c.1 - 1, 0, "Pid", hs);
            x += c.1;
            table_in.text(s, x, 0, prog, hs);
            x += name_w;
            continue;
        }
        let label = match c.0 {
            Col::User => "User",
            Col::Cpu => {
                if per_core {
                    "Cpu%"
                } else {
                    "Cpu%Σ"
                }
            }
            Col::Gpu => "Gpu%",
            Col::Threads => "Thr",
            Col::Time => "TIME+",
            Col::Mem => {
                if pv.mem_pct {
                    "Mem%"
                } else {
                    "Mem"
                }
            }
            Col::Disk => "Disk/s",
            Col::Net => "Net/s",
            Col::Energy => {
                if pv.hdr.energy_est {
                    "W est"
                } else {
                    "Watts"
                }
            }
            Col::Pid => "",
        };
        if c.0 == Col::User {
            table_in.text(s, x, 0, label, hs);
        } else {
            table_in.text_r(s, x + c.1, 0, label, if is_sort_col(c.0, pv.key) { cx.hi_st() } else { hs });
        }
        x += c.1;
    }
}

/// Draw the optional group or single-process detail pane above the table,
/// returning the remaining table region and any hovered history sample.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_proc_detail_pane<'a>(
    pv: &PanelState,
    ports_data: Option<&crate::proto::listening::Listening>,
    hits: &mut super::super::input::Hits,
    graphs: &mut GraphZones,
    cx: &btop::Ctx,
    s: &mut Screen,
    in_: Reg<'a>,
    col: Ink,
    grouped: bool,
    groups: &[GroupRollup<'_>],
    partial_total: Option<usize>,
    mem_total_bytes: Option<f64>,
    cores: f64,
    st_local: bool,
    hover: Option<GraphHover>,
) -> (Reg<'a>, Option<(i64, f64)>) {
    if grouped
        && pv.detail
        && in_.r.h >= 8
        && let Some(ref sg) = pv.selected_group
        && let Some(sel_grp) = groups.iter().find(|g| g.id == *sg)
    {
        let extras = mac_extras(&sel_grp.agg, pv.hdr.e12span);
        let mut dh = if in_.r.h >= 14 { 6usize } else { 4 };
        if !extras.is_empty() && in_.r.h >= dh + 10 {
            dh += 1;
        }
        let dg = in_.sub(0, 0, in_.r.w, dh);
        let expanded = sel_grp.count > 1 && pv.expanded_groups.contains(&sel_grp.id);
        let partial = partial_total.map(|tot| (pv.top_rows(), tot));
        draw_group_detail(s, dg, sel_grp, pv.key, mem_total_bytes, cores, &extras, expanded, partial);
        hits.add(dg.r.x, dg.r.y, dg.r.w, 1, Act::Key(b'\r'));
        for x in 0..in_.r.w {
            in_.put(s, x, dh, '─', btop::st_(col));
        }
        return (in_.sub(0, dh + 1, in_.r.w, in_.r.h - dh - 1), None);
    }
    if !grouped
        && pv.detail
        && in_.r.h >= 8
        && let Some(spid) = pv.selected_pid
        && let Some(sel) = pv.rows.iter().find(|r| r.pid == spid)
    {
        // the ports it listens on (the daemon's `t` answers)
        let ports = ports_data.map(|l| super::super::portsview::ports_of(cx, l, spid as u32)).unwrap_or_default();
        let extras = detail_extras(cx, sel, pv.hdr.e12span);
        // two more lines (totals, inspector) when the box is tall enough,
        // plus one each for ports and GPU/energy/cgroup extras on taller boxes
        let mut dh = if in_.r.h >= 14 { 6usize } else { 4 };
        if !ports.is_empty() && in_.r.h >= dh + 10 {
            dh += 1;
        }
        if !extras.is_empty() && in_.r.h >= dh + 10 {
            dh += 1;
        }
        let dg = in_.sub(0, 0, in_.r.w, dh);
        let insp = pv.insp.as_ref().filter(|(p, _, _)| *p == spid).map(|(_, _, d)| d);
        let dd = Detail {
            mem_total: mem_total_bytes,
            hist: pv.proc_hist.get(&spid),
            confirm: pv.kill_confirm,
            menu: pv.sig_menu,
            insp,
            wake_rate: pv.wake_rate,
            local: st_local,
            cores,
            extras: &extras,
            ports: &ports,
        };
        let proc_hover = draw_detail(s, dg, sel, &dd, hover, graphs);
        // Tapping the detail header closes it without needing Enter/Esc
        hits.add(dg.r.x, dg.r.y, dg.r.w, 1, Act::Key(b'\r'));
        // the hint line's "X signal" opens the signal menu (touch users)
        if st_local && dg.r.w >= 10 {
            hits.add(dg.r.x, dg.r.y + dh - 1, 8, 1, Act::Key(b'X'));
        }
        for x in 0..in_.r.w {
            in_.put(s, x, dh, '─', btop::st_(col));
        }
        return (in_.sub(0, dh + 1, in_.r.w, in_.r.h - dh - 1), proc_hover);
    }
    (in_, None)
}

/// Draw the process box's bottom border (or inline prompt on bare phone screens)
/// and return the width reserved on the left of the bottom border.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_proc_footer(
    pv: &PanelState,
    hits: &mut super::super::input::Hits,
    cx: &btop::Ctx,
    s: &mut Screen,
    r: Rect,
    col: Ink,
    prompt_in: Reg,
    prompt_y: usize,
    bare_prompt: bool,
    has_prompt: bool,
    h_: usize,
    grouped: bool,
    groups: &[GroupRollup<'_>],
    n_rows: usize,
    partial_total: Option<usize>,
) -> usize {
    if bare_prompt {
        let pos = pv.prompt(prompt_in.r.w).unwrap_or_else(super::super::SBuf::new);
        prompt_in.text(s, 0, prompt_y, cut(&pos, prompt_in.r.w), cx.warn_st());
        prompt_hits(hits, &pos, pv.sig_menu.is_some(), prompt_in.r.x, prompt_in.r.y + prompt_y, prompt_in.r.w);
        return 0;
    }
    if cx.bare || r.h < 3 {
        return 0;
    }
    let total = pv.total();
    let first = (pv.scroll + 1).min(n_rows);
    let last = (pv.scroll + h_ - 1).min(n_rows);
    let pos = if let Some(p) = pv.prompt(usize::MAX) {
        p
    } else if grouped {
        let n_grp = groups.len();
        let n_prc: usize = groups.iter().map(|g| g.count).sum();
        match (total > h_ - 1, partial_total) {
            (true, Some(tot)) => sf!(64, "↑↓ {first}-{last}/{total} (top {}/{tot})", pv.top_rows()),
            (false, Some(tot)) => sf!(64, "{n_grp} groups (top {}/{tot} procs)", pv.top_rows()),
            (true, None) => sf!(64, "↑↓ {first}-{last}/{total} ({n_grp} grp)"),
            (false, None) => sf!(64, "{n_grp} groups ({n_prc} procs)"),
        }
    } else {
        let top = match partial_total {
            Some(tot) if pv.selects() => sf!(32, " (top {}/{tot})", pv.top_rows()),
            _ => super::super::SBuf::new(),
        };
        if total > h_ - 1 { sf!(64, "↑↓ {first}-{last}/{total}{top}") } else { sf!(64, "{total} processes{top}") }
    };
    let psty = if has_prompt { cx.warn_st() } else { cx.gtext() };
    let w1 = btop::tag(cx, s, r, 2, r.h - 1, col, &[(&pos, psty)], true);
    // touch: each menu entry / y / n of the prompt is tappable
    if has_prompt && w1 > 0 {
        // tag: corner, bracket, then the text
        prompt_hits(hits, &pos, pv.sig_menu.is_some(), r.x + 3, r.y + r.h - 1, usize::MAX);
    }
    if pv.hdr.unreadable > 0 {
        let t = sf!(48, "{} other users' not readable", pv.hdr.unreadable);
        if 2 + w1 + ulen(&t) + 6 <= r.w {
            btop::tag_r(cx, s, r, r.w.saturating_sub(1), r.h - 1, col, &[(&t, cx.inactive())], true);
        }
    }
    w1
}

pub(crate) fn proc_box(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, solo: bool) {
    let loading = st.loading_msg();
    st.pv.want_procs = true;
    st.pv.custom_view_len = false;
    // the wheel over the box scrolls the list
    st.procs_on_screen = st.hits.add(r.x, r.y, r.w, r.h, Act::Procs);
    let col = cx.th.proc_box;
    let in_ = btop::box_(cx, s, r, col, btop::BOX_PROCS, "proc");
    let has_cgroups = st.dir.names.iter().any(|n| n.starts_with("cg."));
    if st.pv.units_mode && has_cgroups {
        draw_cgroups_box(st, cx, s, r, in_, col);
        return;
    }
    if st.mode != super::super::Mode::Live && st.info.serves_top_procs() {
        draw_top_history_box(st, cx, s, r, in_, col, has_cgroups);
        return;
    }
    let mem_total_bytes = st.dir.get("mem.total").map(|m| m * 1048576.0).filter(|&b| b > 0.0);
    let st_local = st.is_local_host();
    let hover = st.hover;
    st.pv.refresh_inspect(st_local);
    let pv = &mut st.pv;
    let info = &st.info;
    draw_proc_border_tags(pv, info, &mut st.hits, cx, s, r, col, has_cgroups);
    if in_.r.w < 14 || in_.r.h < 2 {
        return;
    }
    if !pv.have_procs {
        let m = loading.as_deref().unwrap_or("loading…");
        in_.text_mid(s, m, PLAIN);
        return;
    }
    if pv.scope_mine {
        pv.me();
    }
    let cores = info.num("cores").unwrap_or(1.0);
    let per_core = cx.o.proc_per_core;
    let grouped = pv.grouped;
    let view = if grouped { Vec::new() } else { PanelState::view_of(&pv.rows, pv, cx) };
    let groups = if grouped { PanelState::groups_of(&pv.rows, pv, cx) } else { Vec::new() };
    let mut glines: Vec<GroupLine<'_>> = Vec::new();
    if grouped {
        pv.view_pids.clear();
        pv.view_groups.clear();
        pv.view_group_lines.clear();
        pv.view_line_groups.clear();
        for (gi, g) in groups.iter().enumerate() {
            pv.view_groups.push(g.id.clone());
            pv.view_group_lines.push(glines.len());
            let expanded = g.count > 1 && pv.expanded_groups.contains(&g.id);
            glines.push(GroupLine::Header { group_idx: gi, expanded });
            pv.view_line_groups.push(g.id.clone());
            if expanded {
                for (mi, &m) in g.members.iter().enumerate() {
                    glines.push(GroupLine::Member { row: m, is_last: mi + 1 == g.members.len() });
                    pv.view_line_groups.push(g.id.clone());
                }
            }
        }
        pv.view_len = glines.len();
        if let Some(ref sg) = pv.selected_group
            && let Some(pos) = glines.iter().position(|it| matches!(it, GroupLine::Header { group_idx, .. } if groups[*group_idx].id == *sg))
        {
            if pos < pv.scroll {
                pv.scroll = pos;
            } else if pv.visible > 0 && pos >= pv.scroll + pv.visible {
                pv.scroll = pos + 1 - pv.visible;
            }
        }
    } else {
        pv.view_pids.clear();
        pv.view_pids.extend(view.iter().map(|vr| vr.row.pid));
        pv.view_groups.clear();
        pv.view_group_lines.clear();
        pv.view_line_groups.clear();
        pv.view_len = view.len();
        // Follow selected PID across refreshes
        if let Some(spid) = pv.selected_pid
            && let Some(pos) = pv.view_pids.iter().position(|&p| p == spid)
        {
            if pos < pv.scroll {
                pv.scroll = pos;
            } else if pv.visible > 0 && pos >= pv.scroll + pv.visible {
                pv.scroll = pos + 1 - pv.visible;
            }
        }
    }
    let partial_total = pv.partial_total_procs();
    let (mut table_in, proc_hover) = draw_proc_detail_pane(
        pv,
        st.ports.data.as_ref(),
        &mut st.hits,
        &mut st.graphs,
        cx,
        s,
        in_,
        col,
        grouped,
        &groups,
        partial_total,
        mem_total_bytes,
        cores,
        st_local,
        hover,
    );
    let prompt_in = table_in;
    let has_prompt = pv.kill_confirm.is_some() || pv.sig_menu.is_some() || pv.sig_edit.is_some();
    let bare_prompt = cx.bare && has_prompt && table_in.r.h >= 3;
    let prompt_y = prompt_in.r.h.saturating_sub(1);
    if bare_prompt {
        table_in = table_in.sub(0, 0, table_in.r.w, table_in.r.h - 1);
    }
    let w_ = table_in.r.w;
    let h_ = table_in.r.h;
    if h_ < 2 {
        return;
    }
    pv.visible = h_ - 1;
    if pv.scroll > pv.max_scroll() {
        pv.scroll = pv.max_scroll();
    }
    let hdr = pv.hdr;
    let has = |k: Key| hdr.keys[k as usize];
    // command lines come only where the daemon's proc_args allows
    let any_args = pv.rows.iter().any(|r| !r.args.is_empty());
    let net_data = pv.rows.iter().any(|r| r.rx.is_some() || r.tx.is_some());
    let gpu_data = pv.rows.iter().any(|r| r.gpu.is_some());
    let thr_data = pv.rows.iter().any(|r| r.threads > 0);
    // columns (right to left priority: what is dropped first when narrow).
    // Full-screen solo `⁶proc` reveals Gpu% and Thr columns when width allows.
    let want: [(Col, usize, bool); 10] = [
        (Col::Pid, 8, !grouped), // Linux pids reach 7 digits; omitted in Group mode
        (Col::User, 9, cx.privacy == 0 && w_ >= 66),
        (Col::Cpu, 6, true),
        (Col::Gpu, 6, solo && gpu_data && w_ >= 88),
        (Col::Mem, 7, true),
        (Col::Disk, 8, has(Key::Disk)),
        (Col::Net, 8, has(Key::Net) && (net_data || pv.key == Key::Net)),
        (Col::Energy, 7, has(Key::Energy)),
        (Col::Threads, 5, solo && !grouped && thr_data && w_ >= 104),
        // TIME+ only when sorting by it or on wide boxes (earlier in solo)
        (Col::Time, 10, has(Key::Time) && (pv.key == Key::Time || w_ >= if solo { 86 } else { 100 })),
    ];
    let (on, name_w) = fit_proc_columns(&want, w_, pv.key);
    draw_proc_table_header(s, table_in, cx, pv, &want, &on, name_w, grouped, any_args, per_core);
    // rows
    let mut y = 1;
    let mut ri = pv.scroll;
    if grouped {
        while y < h_ && ri < glines.len() {
            match glines[ri] {
                GroupLine::Header { group_idx, expanded } => {
                    let grp = &groups[group_idx];
                    let selected = pv.selected_group.as_ref() == Some(&grp.id);
                    st.hits.add(table_in.r.x, table_in.r.y + y, table_in.r.w, 1, Act::ProcGroup(group_idx));
                    group_row_name(s, table_in, 0, y, name_w, grp, selected, expanded);
                    draw_metric_cols(s, table_in, &want, &on, name_w, y, &grp.agg, pv, cores, mem_total_bytes, selected);
                }
                GroupLine::Member { row, is_last } => {
                    st.hits.add(table_in.r.x, table_in.r.y + y, table_in.r.w, 1, Act::ProcRow(row.pid));
                    group_member_name(s, table_in, 0, y, name_w, row, is_last);
                    draw_metric_cols(s, table_in, &want, &on, name_w, y, row, pv, cores, mem_total_bytes, false);
                }
            }
            y += 1;
            ri += 1;
        }
        if glines.is_empty() {
            table_in.text(s, 0, 1, cut(&pv.nothing_shown(), w_), cx.inactive());
        }
    } else {
        while y < h_ && ri < view.len() {
            let vr = &view[ri];
            let row = &vr.row;
            let selected = pv.selected_pid == Some(row.pid);
            st.hits.add(table_in.r.x, table_in.r.y + y, table_in.r.w, 1, Act::ProcRow(row.pid));
            let mut x = 0;
            if !on[0] {
                proc_name(s, table_in, 0, y, name_w, vr, selected);
                x = name_w;
            } else {
                let cw = want[0].1;
                table_in.text_r(s, cw - 1, y, &sf!(24, "{}", row.pid), if selected { cx.hi_st() } else { cx.gtext() });
                x += cw;
                proc_name(s, table_in, x, y, name_w, vr, selected);
                x += name_w;
            }
            draw_metric_cols(s, table_in, &want, &on, x, y, row, pv, cores, mem_total_bytes, selected);
            y += 1;
            ri += 1;
        }
        if view.is_empty() {
            table_in.text(s, 0, 1, cut(&pv.nothing_shown(), w_), cx.inactive());
        }
    }
    let n_rows = if grouped { glines.len() } else { view.len() };
    let bottom_left_keep =
        draw_proc_footer(pv, &mut st.hits, cx, s, r, col, prompt_in, prompt_y, bare_prompt, has_prompt, h_, grouped, &groups, n_rows, partial_total);
    if let Some((sample_ts, cpu_pct)) = proc_hover
        && !has_prompt
    {
        btop::hover::draw_proc_hist_hover(cx, s, r, sample_ts, cpu_pct, bottom_left_keep, &mut st.hits, &st.graphs);
    }
}
