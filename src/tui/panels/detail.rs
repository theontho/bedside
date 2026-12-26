use super::super::SBuf;
use super::*;

/// Click targets of the prompt `pos` drawn at (`x0`, `y`), as far as `w`
/// columns: the signal menu's entries ("2kill": a digit and its name, so the
/// pid in front is none), `y` and `n`, `+` and `-`.
pub(super) fn prompt_hits(hits: &mut super::super::input::Hits, pos: &str, menu: bool, x0: usize, y: usize, w: usize) {
    let mut bx = 0usize;
    for word in pos.split(' ') {
        let ww = ulen(word);
        if bx + ww > w {
            break;
        }
        match *word.as_bytes() {
            [k, c, ..] if menu && c.is_ascii_alphabetic() && (k == b'0' || procs::PAction::from_menu_key(k).is_some()) => {
                hits.add(x0 + bx, y, ww, 1, Act::Key(k));
            }
            [a, b'/', c, ..] if word == "y/n" || menu && a == b'+' => {
                hits.add(x0 + bx, y, 1, 1, Act::Key(a));
                hits.add(x0 + bx + 2, y, 1, 1, Act::Key(c));
            }
            _ => {}
        }
        bx += ww + 1;
    }
}

/// What the detail card shows besides the row.
pub(super) struct Detail<'a> {
    pub(super) mem_total: Option<f64>,
    pub(super) hist: Option<&'a VecDeque<(i64, f32)>>,
    pub(super) confirm: Option<(i32, procs::PAction)>,
    pub(super) menu: Option<i32>,
    pub(super) insp: Option<&'a procs::Inspect>,
    pub(super) wake_rate: Option<f64>,
    pub(super) local: bool,
    pub(super) cores: f64,
    /// macOS GPU %, 12-hour energy and sleep assertions ("" elsewhere)
    pub(super) extras: &'a str,
    /// the ports it listens on ("tcp :80 · udp :53"; "" for none)
    pub(super) ports: &'a str,
}

/// Bytes for the detail card: "1.2G", "-".
pub(super) fn bytes(cx: &btop::Ctx, v: Option<f64>) -> super::super::SBuf<24> {
    match v {
        Some(x) if x >= 0.5 => cx.human(x, ""),
        Some(_) => sf!(24, "0"),
        None => sf!(24, "-"),
    }
}

/// The inspector line: nice, descriptors, architecture, wakeups, memory split.
pub(super) fn inspect_line(cx: &btop::Ctx, d: &procs::Inspect, wake_rate: Option<f64>) -> String {
    use std::fmt::Write as _;
    let mut l = String::with_capacity(128);
    if let Some(n) = d.nice {
        #[cfg(windows)]
        let _ = write!(l, "priority {}", crate::win::procs::priority_name(n));
        #[cfg(unix)]
        let _ = write!(l, "nice {n}");
    }
    let sep = |l: &mut String| {
        if !l.is_empty() {
            l.push_str(" · ");
        }
    };
    if let Some(n) = d.fds {
        sep(&mut l);
        if sys::IS_WINDOWS {
            let _ = write!(l, "{n} handles");
        } else {
            let _ = write!(l, "{n} fds ({} sock {} file {} pipe)", d.sockets, d.files, d.pipes);
        }
    }
    if let Some(a) = d.arch {
        sep(&mut l);
        l.push_str(a);
    }
    if let Some(t) = d.threads {
        sep(&mut l);
        let _ = write!(l, "{t} thr");
    }
    if let Some(w) = d.idle_wakeups {
        sep(&mut l);
        match wake_rate {
            Some(r) => {
                let _ = write!(l, "{:.0} wakeups/s", r);
            }
            None => {
                let _ = write!(l, "{w} wakeups");
            }
        }
    }
    if let (Some(res), Some(fp)) = (d.resident, d.footprint) {
        sep(&mut l);
        let _ = write!(l, "res {} footprint {}", cx.human(res as f64, ""), cx.human(fp as f64, ""));
    } else if let Some(a) = d.anon {
        sep(&mut l);
        let _ = write!(l, "private {}", cx.human(a as f64, ""));
        if let Some(f) = d.file {
            let _ = write!(l, " file {}", cx.human(f as f64, ""));
        }
        if let Some(sh) = d.shmem {
            let _ = write!(l, " shared {}", cx.human(sh as f64, ""));
        }
        if let Some(sw) = d.swap.filter(|&x| x > 0) {
            sep(&mut l);
            let _ = write!(l, "swap {}", cx.human(sw as f64, ""));
        }
        if let Some(cm) = d.commit.filter(|&x| x > 0) {
            sep(&mut l);
            let _ = write!(l, "commit {}", cx.human(cm as f64, ""));
        }
        if let Some(res) = d.resident.filter(|&r| r > a) {
            sep(&mut l);
            let _ = write!(l, "res {}", cx.human(res as f64, ""));
        }
    }
    if let Some((v, i)) = d.ctx {
        sep(&mut l);
        let _ = write!(l, "ctxsw {v}/{i}");
    } else if let Some(c) = d.csw {
        sep(&mut l);
        let _ = write!(l, "ctxsw {c}");
    }
    l
}

/// Join `parts` with `sep`, keeping only complete non-empty parts that fit in
/// `w` cells (falling back to truncating the first part with `…` if it alone
/// exceeds `w`).
pub(super) fn join_fit(parts: &[&str], sep: &str, w: usize) -> String {
    let mut out = String::new();
    let sep_w = ulen(sep);
    let mut cur_w = 0usize;
    for &p in parts {
        if p.is_empty() {
            continue;
        }
        let pw = ulen(p);
        if out.is_empty() {
            if pw <= w {
                out.push_str(p);
                cur_w = pw;
            } else if w >= 2 {
                out.push_str(cut(p, w - 1));
                out.push('…');
                break;
            } else {
                out.push_str(cut(p, w));
                break;
            }
        } else if cur_w + sep_w + pw <= w {
            out.push_str(sep);
            out.push_str(p);
            cur_w += sep_w + pw;
        } else {
            break;
        }
    }
    out
}

/// Cut `text` to `w` cells, appending `…` when truncated and `w >= 2`.
pub(super) fn cut_ellip(text: &str, w: usize) -> Cow<'_, str> {
    if ulen(text) <= w {
        Cow::Borrowed(text)
    } else if w >= 2 {
        Cow::Owned(format!("{}…", cut(text, w - 1)))
    } else {
        Cow::Borrowed(cut(text, w))
    }
}

/// Compact selected-process detail box: identity, state, threads, CPU graph,
/// memory bytes + %, I/O, energy and full command line; on taller boxes
/// cumulative totals (TIME+, disk and network bytes) and the inspector line
/// (local host: nice, open files and sockets, architecture, wakeups, memory
/// split).
pub(super) fn draw_detail(s: &mut Screen, g: Reg, row: &procs::Row, d: &Detail, hover: Option<GraphHover>, graphs: &mut GraphZones) -> Option<(i64, f64)> {
    let cx = g.cx;
    let w = g.r.w;
    if w < 12 || g.r.h < 3 {
        return None;
    }
    let st_ch = if row.state != '\0' { row.state } else { '-' };
    let shown = cx.program(&row.name, &row.args);
    let name: &str = &shown;
    // Reserve the right-hand prompt / close badge first so line 0 never overlaps it.
    let (right_txt, right_sty) = if let Some((kpid, act)) = d.confirm {
        let kp = sf!(64, " {} {kpid}? y/n ", act.label());
        if ulen(&kp) + 4 <= w { (Some(kp), cx.warn_st()) } else { (None, PLAIN) }
    } else if d.menu.is_some() {
        let kp = procs::MENU.1;
        if ulen(kp) + 8 <= w { (Some(sf!(64, "{kp}")), cx.warn_st()) } else { (None, PLAIN) }
    } else if w >= 16 {
        (Some(sf!(64, " ×")), cx.hi_st())
    } else {
        (None, PLAIN)
    };
    let right_w = right_txt.as_ref().map_or(0, |t| ulen(t));
    let left_w = w.saturating_sub(right_w);
    let id_part = sf!(64, "{} pid {}", name, row.pid);
    let st_part = sf!(16, "state {st_ch}");
    let ppid_part = if row.ppid > 0 { sf!(16, "ppid {}", row.ppid) } else { sf!(16, "") };
    let thr_part = if row.threads > 0 { sf!(16, "thr {}", row.threads) } else { sf!(16, "") };
    let user_part = if cx.privacy == 0 && !row.user.is_empty() { sf!(24, "{}", row.user) } else { sf!(24, "") };
    let cg_part = if g.r.h < 6 && !row.cgroup.is_empty() {
        let shown = cx.cgroup(&row.cgroup);
        if let Some(svc) = shown.strip_prefix("svc:") { sf!(64, "service {svc}") } else { sf!(64, "cgroup {shown}") }
    } else {
        sf!(64, "")
    };
    let l0 = if w >= 56 {
        join_fit(&[&id_part, &ppid_part, &st_part, &thr_part, &user_part, &cg_part], " ", left_w)
    } else {
        join_fit(&[&id_part, &st_part, &ppid_part, &thr_part, &user_part, &cg_part], " ", left_w)
    };
    g.text(s, 0, 0, &l0, cx.title_st());
    if let Some(rt) = right_txt {
        g.text_r(s, w, 0, &rt, right_sty);
    }
    // Line 1: metrics + per-process CPU% sparkline (parts dropped cleanly when narrow)
    let mem_s = match (row.mem, d.mem_total) {
        (Some(m), Some(tot)) => sf!(32, "{} ({:.1}%)", cx.human(m, ""), m / tot * 100.0),
        (Some(m), None) => sf!(32, "{}", cx.human(m, "")),
        _ => sf!(32, "-"),
    };
    let cpu_s = cpu_shown(cx.o, row.cpu, d.cores).map_or_else(|| sf!(16, "-"), |c| sf!(16, "{:.1}%", c));
    let p_cpu = sf!(24, "CPU {cpu_s}");
    let p_mem = sf!(40, "MEM {mem_s}");
    let p_io = if row.rd.is_some() || row.wr.is_some() { sf!(32, "io {}/{}", rate(cx, row.rd), rate(cx, row.wr)) } else { sf!(32, "") };
    let p_w = row.watts.map_or_else(|| sf!(16, ""), |wt| sf!(16, "{:.2}W", wt));
    // short cards have no totals line: TIME+ goes here when it fits
    let p_t = match row.time {
        Some(t) if g.r.h < 6 => sf!(24, "time {}", fmt_time(t)),
        _ => sf!(24, ""),
    };
    let l1 = if w >= 56 {
        let head = sf!(64, "{p_cpu}  {p_mem}");
        join_fit(&[&head, &p_io, &p_w, &p_t], " ", w)
    } else {
        join_fit(&[&p_cpu, &p_mem, &p_io, &p_w, &p_t], " ", w)
    };
    let x1 = g.text(s, 0, 1, &l1, PLAIN);
    let mut hovered: Option<(i64, f64)> = None;
    if let Some(h) = d.hist
        && !h.is_empty()
        && w > x1 + 6
    {
        let sw = (w - x1 - 2).min(h.len()).min(24);
        let start = h.len() - sw;
        let top = h.iter().skip(start).fold(10.0f32, |m, &(_, x)| m.max(x));
        let x0 = w - sw;
        for i in 0..sw {
            let v = h[start + i].1;
            let lvl = if v > 0.0 { ((v / top * 8.0).round() as usize).clamp(1, 8) } else { 0 };
            g.put(s, x0 + i, 1, BLOCKS[lvl], cx.pct_style(Some(v.min(100.0) as f64)));
        }
        let kind = GraphKind::ProcHist(row.pid);
        graphs.add(g.r.x + x0, g.r.y + 1, sw, 1, kind);
        if let Some(col) = hover.and_then(|hv| hv.col_for(kind, sw)) {
            graph::draw_crosshair(s, g.r.x + x0, g.r.y + 1, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
            let (sample_ts, raw_f32) = h[start + col];
            let raw = f64::from(raw_f32);
            let shown = cpu_shown(cx.o, Some(raw), d.cores).unwrap_or(raw);
            hovered = Some((sample_ts, shown));
        }
    }
    // Line 2: full command line (when privacy == 0)
    if g.r.h >= 3 {
        let hidden;
        let cmd = if cx.privacy > 0 {
            hidden = sf!(96, "{name} (arguments hidden by privacy mode)");
            &*hidden
        } else if !row.args.is_empty() {
            &row.args
        } else {
            name
        };
        g.text(s, 0, 2, &cut_ellip(cmd, w), cx.inactive());
    }
    let mut y = 3;
    if g.r.h >= 6 {
        // totals since the process started
        let p_time = sf!(24, "TIME+ {}", row.time.map_or_else(|| sf!(16, "-"), fmt_time));
        let p_rd = if row.rdtot.is_some() || row.wrtot.is_some() { sf!(32, "read {}", bytes(cx, row.rdtot)) } else { sf!(32, "") };
        let p_wr = if row.rdtot.is_some() || row.wrtot.is_some() { sf!(32, "written {}", bytes(cx, row.wrtot)) } else { sf!(32, "") };
        let p_net =
            if row.rxtot.is_some() || row.txtot.is_some() { sf!(40, "net rx {} tx {}", bytes(cx, row.rxtot), bytes(cx, row.txtot)) } else { sf!(40, "") };
        let sep = if w >= 56 { "  " } else { " " };
        let l = join_fit(&[&p_time, &p_rd, &p_wr, &p_net], sep, w);
        g.text(s, 0, y, &l, PLAIN);
        y += 1;
        let il = match d.insp {
            Some(ins) => inspect_line(cx, ins, d.wake_rate),
            None if d.local => "reading…".to_string(),
            None if sys::IS_WINDOWS => "handles and priority: local host only".to_string(),
            None => "open files, sockets and nice: local host only".to_string(),
        };
        let il_parts: Vec<&str> = il.split(" · ").collect();
        let il_fit = if il_parts.len() > 1 { join_fit(&il_parts, " · ", w) } else { cut_ellip(&il, w).into_owned() };
        g.text(s, 0, y, &il_fit, cx.gtext());
        y += 1;
    }
    if g.r.h > y + 1 && !d.ports.is_empty() {
        let lp = sf!(160, "listens {}", d.ports);
        g.text(s, 0, y, &cut_ellip(&lp, w), cx.title_st());
        y += 1;
    }
    if g.r.h > y + 1 && !d.extras.is_empty() {
        // GPU %, VRAM, and macOS Activity Monitor fields: 12-hour energy, sleep assertions
        let parts: Vec<&str> = d.extras.split(" · ").collect();
        let fit = if parts.len() > 1 { join_fit(&parts, " · ", w) } else { cut_ellip(d.extras, w).into_owned() };
        g.text(s, 0, y, &fit, PLAIN);
        y += 1;
    }
    if g.r.h > y {
        let hints: &[&str] = if d.local && sys::IS_WINDOWS {
            &["X menu", "K end", "Enter close", "/ filter", "G grp", "t tree", "x fold", "o mine", "C cpu%", "T time", "u lazy", "Space pause", "% mem"]
        } else if d.local {
            &[
                "X signal", "K term", "Enter close", "O threads, files", "/ filter", "G grp", "t tree", "x fold", "o mine", "C cpu%", "T time", "u lazy",
                "Space pause", "% mem",
            ]
        } else {
            &["Enter close", "/ filter", "G grp", "t tree", "x fold", "o mine", "C cpu%", "T time", "u lazy", "Space pause", "% mem"]
        };
        g.text(s, 0, y, &join_fit(hints, " · ", w), cx.gtext());
    }
    hovered
}

/// Detail card for a selected process group in Group mode: group identity,
/// member count, threads, summed CPU/mem/disk/net/watts/GPU/VRAM, cumulative
/// totals, and top member PIDs.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_group_detail(
    s: &mut Screen,
    g: Reg,
    grp: &GroupRollup<'_>,
    sort_key: Key,
    mem_total: Option<f64>,
    cores: f64,
    extras: &str,
    expanded: bool,
    partial: Option<(usize, usize)>,
) {
    let cx = g.cx;
    let w = g.r.w;
    if w < 12 || g.r.h < 3 {
        return;
    }
    let row = &grp.agg;
    let shown = group_display_label(cx, grp);
    let right_txt = (w >= 16).then_some(" ×");
    let left_w = w.saturating_sub(right_txt.map_or(0, ulen));
    let id_part = if grp.count == 1 { sf!(80, "{} (1 proc)", shown) } else { sf!(80, "{} ({} procs)", shown, grp.count) };
    let thr_part = if row.threads > 0 { sf!(16, "thr {}", row.threads) } else { sf!(16, "") };
    let user_part = if cx.privacy == 0 && !row.user.is_empty() { sf!(24, "{}", row.user) } else { sf!(24, "") };
    let kind_part = match (grp.id.is_cgroup, partial) {
        (true, Some((n, _))) => sf!(24, "cgroup top-{n}"),
        (false, Some((n, _))) => sf!(24, "app top-{n}"),
        (true, None) => sf!(24, "cgroup"),
        (false, None) => sf!(24, "app"),
    };
    let l0 = join_fit(&[&id_part, &thr_part, &user_part, &kind_part], " ", left_w);
    g.text(s, 0, 0, &l0, cx.title_st());
    if let Some(rt) = right_txt {
        g.text_r(s, w, 0, rt, cx.hi_st());
    }
    // Line 1: summed live metrics
    let mem_s = match (row.mem, mem_total) {
        (Some(m), Some(tot)) => sf!(32, "{} ({:.1}%)", cx.human(m, ""), m / tot * 100.0),
        (Some(m), None) => sf!(32, "{}", cx.human(m, "")),
        _ => sf!(32, "-"),
    };
    let cpu_s = cpu_shown(cx.o, row.cpu, cores).map_or_else(|| sf!(16, "-"), |c| sf!(16, "{:.1}%", c));
    let p_cpu = sf!(24, "CPU {cpu_s}");
    let p_mem = sf!(40, "MEM {mem_s}");
    let p_io = if row.rd.is_some() || row.wr.is_some() { sf!(32, "io {}/{}", rate(cx, row.rd), rate(cx, row.wr)) } else { sf!(32, "") };
    let p_net = if row.rx.is_some() || row.tx.is_some() { sf!(32, "net {}/{}", rate(cx, row.rx), rate(cx, row.tx)) } else { sf!(32, "") };
    let p_w = row.watts.map_or_else(|| sf!(16, ""), |wt| sf!(16, "{:.2}W", wt));
    let p_t = match row.time {
        Some(t) if g.r.h < 6 => sf!(24, "time {}", fmt_time(t)),
        _ => sf!(24, ""),
    };
    let l1 = if w >= 56 {
        let head = sf!(64, "{p_cpu}  {p_mem}");
        join_fit(&[&head, &p_io, &p_net, &p_w, &p_t], " ", w)
    } else {
        join_fit(&[&p_cpu, &p_mem, &p_io, &p_net, &p_w, &p_t], " ", w)
    };
    g.text(s, 0, 1, &l1, PLAIN);

    // Format a member PID snippet ("1001 python3 45.0%") respecting privacy.
    let fmt_member = |m: &procs::Row| -> SBuf<96> {
        let mn = cx.program(&m.name, &m.args);
        let metric: Option<SBuf<32>> = match sort_key {
            Key::Mem => m.mem.map(|v| sf!(32, "{}", cx.human(v, ""))),
            Key::Disk => sum_pair(m.rd, m.wr).map(|v| sf!(32, "{}/s", rate(cx, Some(v)))),
            Key::Net => sum_pair(m.rx, m.tx).map(|v| sf!(32, "{}/s", rate(cx, Some(v)))),
            Key::Energy => m.watts.map(|v| sf!(32, "{v:.2}W")),
            Key::Time => m.time.map(|v| sf!(32, "{}", fmt_time(v))),
            Key::Cpu => cpu_shown(cx.o, m.cpu, cores).map(|v| sf!(32, "{v:.1}%")),
        };
        match metric {
            Some(met) => sf!(96, "{} {} {}", m.pid, mn, met),
            None => sf!(96, "{} {}", m.pid, mn),
        }
    };
    let format_members_line = |prefix: &str, slice: &[&procs::Row], total_remaining_after: usize| -> (String, usize) {
        let mut out = String::from(prefix);
        let mut cur_w = ulen(prefix);
        let mut shown_cnt = 0usize;
        for (i, m) in slice.iter().enumerate() {
            let item = fmt_member(m);
            let left_after = slice.len().saturating_sub(i + 1) + total_remaining_after;
            let more_tag = if left_after > 0 { sf!(16, " (+{left_after})") } else { sf!(16, "") };
            let more_w = ulen(&more_tag);
            let sep = if shown_cnt > 0 { " · " } else { "" };
            let need = ulen(sep) + ulen(&item);
            if shown_cnt == 0 {
                let budget = w.saturating_sub(cur_w + more_w);
                if ulen(&item) <= budget {
                    out.push_str(&item);
                    cur_w += ulen(&item);
                } else {
                    let cut_it = cut_ellip(&item, w.saturating_sub(cur_w));
                    out.push_str(&cut_it);
                    shown_cnt += 1;
                    break;
                }
                shown_cnt += 1;
            } else if cur_w + need + more_w <= w {
                out.push_str(sep);
                out.push_str(&item);
                cur_w += need;
                shown_cnt += 1;
            } else {
                break;
            }
        }
        let hidden = slice.len().saturating_sub(shown_cnt) + total_remaining_after;
        if hidden > 0 {
            let more = sf!(16, " (+{hidden})");
            if cur_w + ulen(&more) <= w {
                out.push_str(&more);
            }
        }
        (out, shown_cnt)
    };

    // Line 2: top member PIDs
    let mut members_shown = 0usize;
    if g.r.h >= 3 {
        let (line, n) = format_members_line("pids: ", &grp.members, 0);
        members_shown = n;
        g.text(s, 0, 2, &cut_ellip(&line, w), cx.inactive());
    }
    let mut y = 3;
    if g.r.h >= 6 {
        let p_time = sf!(24, "TIME+ {}", row.time.map_or_else(|| sf!(16, "-"), fmt_time));
        let p_rd = if row.rdtot.is_some() || row.wrtot.is_some() { sf!(32, "read {}", bytes(cx, row.rdtot)) } else { sf!(32, "") };
        let p_wr = if row.rdtot.is_some() || row.wrtot.is_some() { sf!(32, "written {}", bytes(cx, row.wrtot)) } else { sf!(32, "") };
        let p_net =
            if row.rxtot.is_some() || row.txtot.is_some() { sf!(40, "net rx {} tx {}", bytes(cx, row.rxtot), bytes(cx, row.txtot)) } else { sf!(40, "") };
        let sep = if w >= 56 { "  " } else { " " };
        let l = join_fit(&[&p_time, &p_rd, &p_wr, &p_net], sep, w);
        g.text(s, 0, y, &l, PLAIN);
        y += 1;
        if members_shown < grp.members.len() {
            let (line, _) = format_members_line("more: ", &grp.members[members_shown..], 0);
            g.text(s, 0, y, &cut_ellip(&line, w), cx.gtext());
        } else {
            let kind = if grp.id.is_cgroup { "cgroup" } else { "program" };
            let summary = match partial {
                Some((n, tot)) => sf!(80, "{kind} rollup (top {n}/{tot} procs) · {} threads", row.threads),
                None => sf!(80, "{kind} rollup · {} processes · {} threads", grp.count, row.threads),
            };
            g.text(s, 0, y, &cut_ellip(&summary, w), cx.gtext());
        }
        y += 1;
    }
    if g.r.h > y + 1 && !extras.is_empty() {
        let parts: Vec<&str> = extras.split(" · ").collect();
        let fit = if parts.len() > 1 { join_fit(&parts, " · ", w) } else { cut_ellip(extras, w).into_owned() };
        g.text(s, 0, y, &fit, PLAIN);
        y += 1;
    }
    if g.r.h > y {
        let fold = if expanded { "x fold" } else { "x expand" };
        let hints: &[&str] = &[fold, "Enter close", "G flat", "/ filter", "o mine", "C cpu%", "T time", "u lazy", "Space pause", "% mem"];
        g.text(s, 0, y, &join_fit(hints, " · ", w), cx.gtext());
    }
}

/// Process detail card extras line: GPU %, VRAM, macOS 12h energy / sleep
/// assertions, and (on Linux) the process's normalized cgroup / systemd unit.
pub(super) fn detail_extras(cx: &btop::Ctx, row: &procs::Row, e12span: f64) -> String {
    let mut parts = mac_extras(row, e12span);
    if !row.cgroup.is_empty() {
        let shown = cx.cgroup(&row.cgroup);
        if !parts.is_empty() {
            parts.push_str(" · ");
        }
        if let Some(svc) = shown.strip_prefix("svc:") {
            parts.push_str("service ");
            parts.push_str(svc);
        } else {
            parts.push_str("cgroup ");
            parts.push_str(&shown);
        }
    }
    parts
}

/// Metric columns shared between flat/tree process rows and group/member rows
/// (starts at `x0` right after the Pid+Name columns).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_metric_cols(
    s: &mut Screen,
    table_in: Reg,
    want: &[(Col, usize, bool); 10],
    on: &[bool; 10],
    x0: usize,
    y: usize,
    row: &procs::Row,
    pv: &PanelState,
    cores: f64,
    mem_total_bytes: Option<f64>,
    selected: bool,
) {
    let cx = table_in.cx;
    let mut x = x0;
    for (i, c) in want.iter().enumerate() {
        if !on[i] || c.0 == Col::Pid {
            continue;
        }
        let cw = c.1;
        match c.0 {
            Col::User => {
                table_in.text(s, x, y, cut(&row.user, cw - 1), cx.inactive());
            }
            Col::Cpu => {
                let c = cpu_shown(cx.o, row.cpu, cores);
                let t = match c {
                    Some(v) if v >= 100.0 => sf!(24, "{:.0}", v),
                    Some(v) => sf!(24, "{:.1}", v),
                    None => sf!(24, "-"),
                };
                table_in.text_r(s, x + cw, y, &t, cx.pct_style(c.map(|v| v.min(100.0))));
            }
            Col::Gpu => {
                let t = match row.gpu {
                    Some(v) if v >= 100.0 => sf!(16, "{:.0}", v),
                    Some(v) => sf!(16, "{:.1}", v),
                    None => sf!(16, "-"),
                };
                table_in.text_r(s, x + cw, y, &t, cx.pct_style(row.gpu.map(|v| v.min(100.0))));
            }
            Col::Threads => {
                let t = if row.threads > 0 { sf!(16, "{}", row.threads) } else { sf!(16, "-") };
                table_in.text_r(s, x + cw, y, &t, cx.gtext());
            }
            Col::Time => {
                let t = row.time.map_or_else(|| sf!(16, "-"), fmt_time);
                table_in.text_r(s, x + cw, y, &t, if is_sort_col(Col::Time, pv.key) { cx.title_st() } else { PLAIN });
            }
            Col::Mem => {
                let t = match row.mem {
                    Some(v) if pv.mem_pct => match mem_total_bytes {
                        Some(tot) => sf!(24, "{:.1}%", v / tot * 100.0),
                        None => cx.human(v, ""),
                    },
                    Some(v) => cx.human(v, ""),
                    None => sf!(24, "-"),
                };
                table_in.text_r(s, x + cw, y, &t, if selected { cx.title_st() } else { PLAIN });
            }
            Col::Disk => {
                let t = if row.rd.is_none() && row.wr.is_none() { sf!(24, "-") } else { rate(cx, Some(row.rd.unwrap_or(0.0) + row.wr.unwrap_or(0.0))) };
                table_in.text_r(s, x + cw, y, &t, PLAIN);
            }
            Col::Net => {
                let t = if row.rx.is_none() && row.tx.is_none() { sf!(24, "-") } else { rate(cx, Some(row.rx.unwrap_or(0.0) + row.tx.unwrap_or(0.0))) };
                table_in.text_r(s, x + cw, y, &t, PLAIN);
            }
            Col::Energy => {
                let t = match row.watts {
                    Some(v) if v >= 10.0 => sf!(24, "{:.1}", v),
                    Some(v) => sf!(24, "{:.2}", v),
                    None => sf!(24, "-"),
                };
                table_in.text_r(s, x + cw, y, &t, PLAIN);
            }
            Col::Pid => {}
        }
        x += cw;
    }
}

/// Group header row name cell: `[▸][+/-]<label> (<count>) [<extra>]`.
#[allow(clippy::too_many_arguments)]
pub(super) fn group_row_name(s: &mut Screen, in_: Reg, x: usize, y: usize, w: usize, grp: &GroupRollup<'_>, selected: bool, expanded: bool) {
    let cx = in_.cx;
    if w < 2 {
        return;
    }
    let mut nx = x;
    let mut avail = w;
    if selected && avail >= 2 {
        in_.put(s, nx, y, '▸', cx.hi_st());
        nx += 1;
        avail -= 1;
    }
    if grp.count > 1 && avail >= 4 {
        in_.put(s, nx, y, if expanded { '-' } else { '+' }, cx.hi_st());
        nx += 1;
        avail -= 1;
    }
    let shown = group_display_label(cx, grp);
    let cnt = sf!(16, " ({})", grp.count);
    let cnt_w = ulen(&cnt);
    let name_sty = if selected { cx.hi_st() } else { PLAIN };
    if avail > cnt_w + 2 {
        let label_budget = avail.saturating_sub(cnt_w + 1);
        let label = cut_ellip(&shown, label_budget);
        let nw = in_.text(s, nx, y, &label, name_sty);
        let cw = in_.text(s, nx + nw, y, &cnt, cx.title_st());
        let used = nw + cw;
        let room = avail.saturating_sub(used + 2);
        if room >= 6 {
            let extra = if let Some(vram) = grp.agg.gpu_mem {
                match grp.agg.gpu {
                    Some(g) => sf!(32, "gpu {:.0}% {}", g, cx.human(vram as f64, "")),
                    None => sf!(32, "vram {}", cx.human(vram as f64, "")),
                }
            } else if let Some(g) = grp.agg.gpu.filter(|&g| g >= 0.5) {
                sf!(32, "gpu {:.0}%", g)
            } else if grp.agg.threads > 0 {
                sf!(32, "{} thr", grp.agg.threads)
            } else {
                sf!(32, "")
            };
            if !extra.is_empty() {
                in_.text(s, nx + used + 1, y, cut(&extra, room), cx.inactive());
            }
        }
    } else {
        let label = cut_ellip(&shown, avail.saturating_sub(1).max(1));
        in_.text(s, nx, y, &label, name_sty);
    }
}

/// Expanded member row name cell under a group header: `  ├─ <pid> <name>`.
pub(super) fn group_member_name(s: &mut Screen, in_: Reg, x: usize, y: usize, w: usize, row: &procs::Row, is_last: bool) {
    let cx = in_.cx;
    if w < 4 {
        return;
    }
    let pfx = if is_last { " └─ " } else { " ├─ " };
    let pw = in_.text(s, x, y, cut(pfx, w), cx.gtext());
    let mut nx = x + pw;
    let mut avail = w.saturating_sub(pw);
    if avail < 2 {
        return;
    }
    let pid_s = sf!(16, "{} ", row.pid);
    if ulen(&pid_s) + 2 < avail {
        let dw = in_.text(s, nx, y, &pid_s, cx.gtext());
        nx += dw;
        avail = avail.saturating_sub(dw);
    }
    let shown = cx.program(&row.name, &row.args);
    let name: &str = if row.name.is_empty() { "?" } else { &shown };
    in_.text(s, nx, y, cut(name, avail.saturating_sub(1).max(1)), cx.inactive());
}

/// Per-process GPU (all platforms) and macOS Activity Monitor fields for the
/// detail card: GPU %, VRAM, energy over the daemon's 12-hour ledger ("12h",
/// or the shorter time it has run), and what sleep its power assertions prevent.
pub(crate) fn mac_extras(row: &procs::Row, e12span: f64) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let sep = |s: &mut String| {
        if !s.is_empty() {
            s.push_str(" · ");
        }
    };
    if let Some(g) = row.gpu {
        let _ = write!(out, "GPU {g:.1}%");
    }
    if let Some(v) = row.gpu_mem {
        sep(&mut out);
        let _ = write!(out, "VRAM {}", crate::textfmt::human_bytes(v as f64));
    }
    if let Some(j) = row.e12
        && e12span > 0.0
    {
        sep(&mut out);
        let wh = j / 3600.0;
        if e12span >= 12.0 * 3600.0 - 60.0 {
            let _ = write!(out, "12h energy ");
        } else if e12span >= 3600.0 {
            let _ = write!(out, "{:.0}h energy ", (e12span / 3600.0).floor());
        } else {
            let _ = write!(out, "{:.0}m energy ", (e12span / 60.0).max(1.0).floor());
        }
        if wh >= 0.1 {
            let _ = write!(out, "{wh:.1} Wh");
        } else {
            let _ = write!(out, "{j:.0} J");
        }
    }
    if !row.sleep.is_empty() {
        sep(&mut out);
        let _ = write!(out, "preventing {}", crate::appenergy::describe_codes(&row.sleep));
    }
    out
}

/// Program name, then (privacy off, room left) its command line dimmed.
/// Privacy 1 hides command lines and users and keeps the last part of a
/// program's path ("process 3" for one in a home directory), 2 numbers
/// every program ("process 3", the same number while the TUI runs).
#[allow(clippy::too_many_arguments)]
pub(super) fn proc_name(s: &mut Screen, in_: Reg, x: usize, y: usize, w: usize, vr: &ViewRow<'_>, selected: bool) {
    let cx = in_.cx;
    if w < 2 {
        return;
    }
    let row = &vr.row;
    let mut nx = x;
    let mut avail = w;
    if selected && avail >= 2 {
        in_.put(s, nx, y, '▸', cx.hi_st());
        nx += 1;
        avail -= 1;
    }
    if !vr.prefix.is_empty() {
        let pw = ulen(&vr.prefix).min(avail.saturating_sub(2));
        if pw > 0 {
            in_.text(s, nx, y, cut(&vr.prefix, pw), cx.gtext());
            nx += pw;
            avail = avail.saturating_sub(pw);
        }
    }
    if vr.has_children && avail >= 3 {
        let mark = if vr.collapsed_n > 0 { '+' } else { '-' };
        in_.put(s, nx, y, mark, cx.hi_st());
        nx += 1;
        avail -= 1;
    }
    let shown = cx.program(&row.name, &row.args);
    let name: &str = if row.name.is_empty() { "?" } else { &shown };
    let nw = ulen(name).min(avail.saturating_sub(1));
    in_.text(s, nx, y, cut(name, nw), if selected { cx.hi_st() } else { PLAIN });
    if vr.collapsed_n > 0 {
        let tag = sf!(16, " [+{}]", vr.collapsed_n);
        let tw = ulen(&tag);
        if nw + tw < avail {
            in_.text(s, nx + nw, y, &tag, cx.title_st());
        }
        return;
    }
    if cx.privacy > 0 || row.args.is_empty() {
        return;
    }
    let room = avail.saturating_sub(nw + 2);
    if room < 6 {
        return;
    }
    let tail = args_tail(&row.name, &row.args);
    if !tail.is_empty() {
        in_.text(s, nx + nw + 1, y, cut(tail, room), cx.inactive());
    }
}
