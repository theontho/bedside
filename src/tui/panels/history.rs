use super::*;

pub(super) fn hovered_history_ts(st: &State) -> Option<i64> {
    let GraphHover { kind, col } = st.hover?;
    if st.z.end <= st.z.start {
        return None;
    }
    let z = st.graphs.items.iter().find(|z| z.kind == kind && z.w > 0)?;
    let span = st.z.end - st.z.start;
    let c = col.min(z.w - 1) as i64;
    Some(st.z.start + span.saturating_mul(c) / z.w as i64)
}

pub(super) fn top_proc_score(sort: u8, p: &crate::proto::top_procs::TopProc) -> f64 {
    match sort {
        1 => p.mem.unwrap_or(0) as f64,
        2 => p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0)) as f64,
        3 => f64::from(p.gpu.unwrap_or(0.0)) * 1e6 + p.gpu_mem.unwrap_or(0) as f64,
        _ => f64::from(p.cpu.unwrap_or(0.0)),
    }
}

pub(super) fn fmt_hhmm(t: i64) -> super::super::SBuf<8> {
    let tm = crate::tz::Zone::Local.civil(t);
    sf!(8, "{:02}:{:02}", tm.hour, tm.min)
}

pub(super) fn draw_hist_top_border(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, col: Ink, left_tag: &str, has_cgroups: bool) {
    let mut left_end = 10usize;
    left_end += btop::tag(cx, s, r, left_end, 0, col, &[(left_tag, cx.title_st())], false);
    let mut end = r.w.saturating_sub(1);
    for (label, key, active) in
        [("Vgpu", b'V', st.pv.hist_sort == 3), ("disk", b'd', st.pv.hist_sort == 2), ("mem", b'm', st.pv.hist_sort == 1), ("cpu", b'c', st.pv.hist_sort == 0)]
    {
        let (ks, rest) = label.split_at(1);
        let arrow = if active { "▼" } else { "" };
        let rtxt = sf!(12, "{rest}{arrow}");
        let segs: [Seg; 2] = [(ks, cx.hi_st()), (&rtxt, if active { cx.title_st() } else { cx.inactive() })];
        if end < left_end + btop::tag_width(&segs) {
            break;
        }
        let w = btop::tag_r(cx, s, r, end, 0, col, &segs, false);
        if w == 0 {
            break;
        }
        st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(key));
        end -= w;
    }
    if has_cgroups {
        let segs: [Seg; 2] = [("U", cx.hi_st()), ("nits", cx.inactive())];
        if end > left_end + btop::tag_width(&segs) {
            let w = btop::tag_r(cx, s, r, end, 0, col, &segs, false);
            if w > 0 {
                st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'U'));
                end -= w;
            }
        }
    }
    let live_segs: [Seg; 2] = [("L", cx.hi_st()), ("ive", cx.inactive())];
    if end > left_end + btop::tag_width(&live_segs) {
        let w = btop::tag_r(cx, s, r, end, 0, col, &live_segs, false);
        if w > 0 {
            st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'L'));
        }
    }
}

/// One aggregated `(user, name)` row across all recorded `top_hist` snapshots.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TopHistAggRow {
    pub(crate) user: String,
    pub(crate) name: String,
    pub(crate) seen: usize,
    pub(crate) cpu_peak: Option<f32>,
    pub(crate) mem_peak: Option<u64>,
    pub(crate) disk_peak: Option<u64>,
    pub(crate) gpu_peak: Option<f32>,
    pub(crate) score: f64,
    pub(crate) peak_t: i64,
}

/// Cached summary of `State::top_hist` so zoomed redraws and mouse hovers do
/// not rescan or re-aggregate up to `2048 x 32` rows on every frame.
#[derive(Default)]
pub(crate) struct TopHistCache {
    key: (usize, usize, Option<i64>, Option<i64>),
    has_gpu: Option<bool>,
    timestamps_sorted: Option<bool>,
    agg_sort: Option<u8>,
    agg_rows: Vec<TopHistAggRow>,
}

impl TopHistCache {
    pub(crate) fn clear(&mut self) {
        self.key = (0, 0, None, None);
        self.has_gpu = None;
        self.timestamps_sorted = None;
        self.agg_sort = None;
        self.agg_rows = Vec::new();
    }

    fn sync(&mut self, snaps: &[crate::proto::top_procs::TopSnapshot]) {
        let key = (snaps.as_ptr() as usize, snaps.len(), snaps.first().map(|s| s.t), snaps.last().map(|s| s.t));
        if self.key != key {
            self.key = key;
            self.has_gpu = None;
            self.timestamps_sorted = None;
            self.agg_sort = None;
            self.agg_rows.clear();
        }
    }

    pub(crate) fn has_gpu(&mut self, snaps: &[crate::proto::top_procs::TopSnapshot]) -> bool {
        self.sync(snaps);
        *self.has_gpu.get_or_insert_with(|| snaps.iter().any(|sn| sn.procs.iter().any(|p| p.gpu.is_some())))
    }

    pub(crate) fn nearest_idx(&mut self, snaps: &[crate::proto::top_procs::TopSnapshot], ht: i64) -> Option<usize> {
        if snaps.is_empty() {
            return None;
        }
        self.sync(snaps);
        let sorted = *self.timestamps_sorted.get_or_insert_with(|| snaps.windows(2).all(|w| w[0].t < w[1].t));
        if sorted {
            let pos = snaps.partition_point(|snap| snap.t < ht);
            if pos == 0 {
                Some(0)
            } else if pos == snaps.len() {
                Some(snaps.len() - 1)
            } else if snaps[pos - 1].t.abs_diff(ht) <= snaps[pos].t.abs_diff(ht) {
                Some(pos - 1)
            } else {
                Some(pos)
            }
        } else {
            snaps.iter().enumerate().min_by_key(|(_, snap)| snap.t.abs_diff(ht)).map(|(i, _)| i)
        }
    }

    pub(crate) fn aggregate(&mut self, snaps: &[crate::proto::top_procs::TopSnapshot], sort: u8) -> (&[TopHistAggRow], bool) {
        self.sync(snaps);
        if self.agg_sort != Some(sort) {
            let mut map: HashMap<(&str, &str), usize, sys::FastBuildHasher> = HashMap::default();
            let mut rows: Vec<TopHistAggRow> = Vec::new();
            let mut any_gpu = false;
            for snap in snaps {
                for p in &snap.procs {
                    if p.gpu.is_some() {
                        any_gpu = true;
                    }
                    let sc = top_proc_score(sort, p);
                    let ri = if let Some(&idx) = map.get(&(p.user.as_str(), p.name.as_str())) {
                        idx
                    } else {
                        let idx = rows.len();
                        map.insert((p.user.as_str(), p.name.as_str()), idx);
                        rows.push(TopHistAggRow {
                            user: p.user.clone(),
                            name: p.name.clone(),
                            seen: 0,
                            cpu_peak: None,
                            mem_peak: None,
                            disk_peak: None,
                            gpu_peak: None,
                            score: -1.0,
                            peak_t: snap.t,
                        });
                        idx
                    };
                    let e = &mut rows[ri];
                    e.seen += 1;
                    if let Some(c) = p.cpu {
                        e.cpu_peak = Some(e.cpu_peak.map_or(c, |m| m.max(c)));
                    }
                    if let Some(m) = p.mem {
                        e.mem_peak = Some(e.mem_peak.map_or(m, |cur| cur.max(m)));
                    }
                    if p.rd.is_some() || p.wr.is_some() {
                        let d = p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0));
                        e.disk_peak = Some(e.disk_peak.map_or(d, |cur| cur.max(d)));
                    }
                    if let Some(g) = p.gpu {
                        e.gpu_peak = Some(e.gpu_peak.map_or(g, |cur| cur.max(g)));
                    }
                    if sc > e.score {
                        e.score = sc;
                        e.peak_t = snap.t;
                    }
                }
            }
            rows.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| b.seen.cmp(&a.seen)));
            self.has_gpu = Some(any_gpu);
            self.agg_rows = rows;
            self.agg_sort = Some(sort);
        }
        let has_gpu = *self.has_gpu.get_or_insert(false);
        (&self.agg_rows, has_gpu)
    }
}

fn adj_hist_cpu(c: Option<f32>, per_core: bool, cores: f64) -> Option<f64> {
    c.map(|v| if per_core || cores <= 1.0 { f64::from(v) } else { f64::from(v) / cores })
}

fn draw_top_history_snapshot(st: &mut State, cx: &btop::Ctx, s: &mut Screen, in_: Reg, ni: usize, cores: f64) {
    let w_ = in_.r.w;
    let h_ = in_.r.h - 1;
    let per_core = cx.o.proc_per_core;
    let has_gpu = st.top_hist_cache.has_gpu(&st.top_hist);
    let mut rows: Vec<&crate::proto::top_procs::TopProc> = st.top_hist[ni].procs.iter().collect();
    rows.sort_by(|a, b| top_proc_score(st.pv.hist_sort, b).total_cmp(&top_proc_score(st.pv.hist_sort, a)));
    st.pv.view_len = rows.len();
    if st.pv.scroll > st.pv.max_scroll() {
        st.pv.scroll = st.pv.max_scroll();
    }
    let show_pid = w_ >= 31;
    let show_mem = w_ >= 22;
    let show_user = cx.privacy == 0 && w_ >= 64;
    let show_gpu = w_ >= 48 && (st.pv.hist_sort == 3 || has_gpu);
    let show_disk = w_ >= 44;
    let fixed =
        usize::from(show_pid) * 8 + usize::from(show_user) * 10 + 7 + usize::from(show_mem) * 8 + usize::from(show_disk) * 8 + usize::from(show_gpu) * 7;
    let nw = w_.saturating_sub(fixed);

    let mut x = 0;
    if show_pid {
        in_.text(s, x, 0, "Pid", cx.title_st());
        x += 8;
    }
    if show_user {
        in_.text(s, x, 0, "User", cx.title_st());
        x += 10;
    }
    in_.text(s, x, 0, cut("Command", nw.saturating_sub(1)), cx.title_st());
    x += nw;
    if show_gpu {
        in_.text_r(s, x + 7, 0, "Gpu%", cx.title_st());
        x += 7;
    }
    if show_disk {
        in_.text_r(s, x + 8, 0, "Disk/s", cx.title_st());
        x += 8;
    }
    if show_mem {
        in_.text_r(s, x + 8, 0, "Mem", cx.title_st());
        x += 8;
    }
    in_.text_r(s, x + 7, 0, "Cpu%", cx.title_st());

    for (ri, p) in rows.iter().skip(st.pv.scroll).take(h_).enumerate() {
        let y = 1 + ri;
        let mut rx = 0;
        if show_pid {
            in_.text(s, rx, y, &sf!(12, "{}", p.pid), cx.inactive());
            rx += 8;
        }
        if show_user {
            let u = if p.user.is_empty() { "-" } else { &p.user };
            in_.text(s, rx, y, cut(u, 9), PLAIN);
            rx += 10;
        }
        let pname = cx.program(if p.name.is_empty() { "?" } else { &p.name }, "");
        in_.text(s, rx, y, cut(&pname, nw.saturating_sub(1)), PLAIN);
        rx += nw;
        if show_gpu {
            let gt = p.gpu.map_or_else(|| sf!(10, "-"), |g| sf!(10, "{g:.1}"));
            in_.text_r(s, rx + 7, y, &gt, PLAIN);
            rx += 7;
        }
        if show_disk {
            let dt = if p.rd.is_none() && p.wr.is_none() { sf!(24, "-") } else { rate(cx, Some(p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0)) as f64)) };
            in_.text_r(s, rx + 8, y, &dt, PLAIN);
            rx += 8;
        }
        if show_mem {
            let mt = p.mem.map_or_else(|| sf!(24, "-"), |m| cx.human(m as f64, ""));
            in_.text_r(s, rx + 8, y, &mt, PLAIN);
            rx += 8;
        }
        let cpu = adj_hist_cpu(p.cpu, per_core, cores);
        let ct = cpu.map_or_else(|| sf!(10, "-"), |c| sf!(10, "{c:.1}"));
        in_.text_r(s, rx + 7, y, &ct, cx.pct_style(cpu));
    }
}

fn draw_top_history_aggregate(st: &mut State, cx: &btop::Ctx, s: &mut Screen, in_: Reg, cores: f64) {
    let w_ = in_.r.w;
    let h_ = in_.r.h - 1;
    let per_core = cx.o.proc_per_core;
    let hist_sort = st.pv.hist_sort;
    let (row_len, has_gpu) = {
        let (rows, has_gpu) = st.top_hist_cache.aggregate(&st.top_hist, hist_sort);
        (rows.len(), has_gpu)
    };
    st.pv.view_len = row_len;
    if st.pv.scroll > st.pv.max_scroll() {
        st.pv.scroll = st.pv.max_scroll();
    }
    let scroll = st.pv.scroll;
    let (rows, _) = st.top_hist_cache.aggregate(&st.top_hist, hist_sort);

    let show_user = cx.privacy == 0 && w_ >= 74;
    let show_seen = w_ >= 60;
    let show_gpu = w_ >= 50 && (hist_sort == 3 || has_gpu);
    let show_disk = w_ >= 44;
    let show_mem = w_ >= 22;
    let show_at = w_ >= 38;
    let fixed = usize::from(show_user) * 10
        + usize::from(show_seen) * 5
        + usize::from(show_gpu) * 7
        + usize::from(show_disk) * 8
        + usize::from(show_mem) * 8
        + 7
        + usize::from(show_at) * 6;
    let nw = w_.saturating_sub(fixed);

    let mut x = 0;
    if show_user {
        in_.text(s, x, 0, "User", cx.title_st());
        x += 10;
    }
    in_.text(s, x, 0, cut("Command (peak)", nw.saturating_sub(1)), cx.title_st());
    x += nw;
    if show_seen {
        in_.text_r(s, x + 5, 0, "Seen", cx.title_st());
        x += 5;
    }
    if show_gpu {
        in_.text_r(s, x + 7, 0, "Gpu%", cx.title_st());
        x += 7;
    }
    if show_disk {
        in_.text_r(s, x + 8, 0, "Disk/s", cx.title_st());
        x += 8;
    }
    if show_mem {
        in_.text_r(s, x + 8, 0, "Mem", cx.title_st());
        x += 8;
    }
    in_.text_r(s, x + 7, 0, "Cpu%", cx.title_st());
    x += 7;
    if show_at {
        in_.text_r(s, x + 6, 0, "At", cx.title_st());
    }

    for (ri, rrow) in rows.iter().skip(scroll).take(h_).enumerate() {
        let y = 1 + ri;
        let mut rx = 0;
        if show_user {
            let u = if rrow.user.is_empty() { "-" } else { rrow.user.as_str() };
            in_.text(s, rx, y, cut(u, 9), PLAIN);
            rx += 10;
        }
        let pname = cx.program(if rrow.name.is_empty() { "?" } else { rrow.name.as_str() }, "");
        in_.text(s, rx, y, cut(&pname, nw.saturating_sub(1)), PLAIN);
        rx += nw;
        if show_seen {
            in_.text_r(s, rx + 5, y, &sf!(8, "{}", rrow.seen), cx.inactive());
            rx += 5;
        }
        if show_gpu {
            let gt = rrow.gpu_peak.map_or_else(|| sf!(10, "-"), |g| sf!(10, "{g:.1}"));
            in_.text_r(s, rx + 7, y, &gt, PLAIN);
            rx += 7;
        }
        if show_disk {
            let dt = rrow.disk_peak.map_or_else(|| sf!(24, "-"), |d| rate(cx, Some(d as f64)));
            in_.text_r(s, rx + 8, y, &dt, PLAIN);
            rx += 8;
        }
        if show_mem {
            let mt = rrow.mem_peak.map_or_else(|| sf!(24, "-"), |m| cx.human(m as f64, ""));
            in_.text_r(s, rx + 8, y, &mt, PLAIN);
            rx += 8;
        }
        let cpu = adj_hist_cpu(rrow.cpu_peak, per_core, cores);
        let ct = cpu.map_or_else(|| sf!(10, "-"), |c| sf!(10, "{c:.1}"));
        in_.text_r(s, rx + 7, y, &ct, cx.pct_style(cpu));
        rx += 7;
        if show_at {
            in_.text_r(s, rx + 6, y, &fmt_hhmm(rrow.peak_t), cx.inactive());
        }
    }
}

/// F-1: Render recorded top processes in the process box whenever history zoom is active.
pub(super) fn draw_top_history_box(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, in_: Reg, col: Ink, has_cgroups: bool) {
    let hover_t = hovered_history_ts(st);
    let nearest_idx = hover_t.and_then(|ht| st.top_hist_cache.nearest_idx(&st.top_hist, ht));
    let left_tag =
        if let Some(ni) = nearest_idx { sf!(32, "hist {}", fmt_hhmm(st.top_hist[ni].t)) } else { sf!(32, "hist {} ({})", st.mode.name(), st.top_hist.len()) };
    draw_hist_top_border(st, cx, s, r, col, &left_tag, has_cgroups);

    if in_.r.w < 14 || in_.r.h < 2 {
        return;
    }
    st.pv.custom_view_len = true;
    st.pv.visible = in_.r.h - 1;

    if st.top_hist.is_empty() {
        st.pv.view_len = 0;
        st.pv.scroll = 0;
        let msg = if st.z_stale || st.top_hist_out > 0 { "loading recorded process history…" } else { "no recorded process snapshots in this window" };
        in_.text_mid(s, msg, cx.inactive());
        return;
    }

    let cores = st.info.num("cores").unwrap_or(1.0);
    if let Some(ni) = nearest_idx {
        draw_top_history_snapshot(st, cx, s, in_, ni, cores);
    } else {
        draw_top_history_aggregate(st, cx, s, in_, cores);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CgCacheKey {
    dir_rev: u64,
    val_rev: u64,
    info_rev: u64,
    z_rev: u64,
    tracks_len: usize,
    z_n: usize,
    z_start: i64,
    z_end: i64,
    zoomed: bool,
    sort: u8,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CgRow {
    label: String,
    cpu: Option<f64>,
    mem: Option<f64>,
    disk: Option<f64>,
    path: String,
    cpu_track: Option<usize>,
}

#[derive(Default)]
pub(super) struct CgCache {
    key: Option<CgCacheKey>,
    rows: Vec<CgRow>,
    #[cfg(test)]
    pub(super) builds: usize,
}

impl CgCache {
    pub(super) fn clear(&mut self) {
        self.key = None;
        self.rows.clear();
    }
}

fn build_cg_rows(st: &State, zoomed: bool, sort: u8) -> Vec<CgRow> {
    struct CgAccum<'a> {
        label: &'a str,
        cpu: Option<f64>,
        mem: Option<f64>,
        rd: Option<f64>,
        wr: Option<f64>,
        path: Option<&'a str>,
        cpu_track: Option<usize>,
    }

    let mut by_lbl: HashMap<&str, usize, sys::FastBuildHasher> = HashMap::default();
    let mut acc: Vec<CgAccum<'_>> = Vec::new();

    for (di, name) in st.dir.names.iter().enumerate() {
        let Some(rest) = name.strip_prefix("cg.") else { continue };
        let Some((lbl, suffix)) = rest.rsplit_once('.') else { continue };
        let idx = *by_lbl.entry(lbl).or_insert_with(|| {
            let idx = acc.len();
            acc.push(CgAccum { label: lbl, cpu: None, mem: None, rd: None, wr: None, path: None, cpu_track: None });
            idx
        });
        let row = &mut acc[idx];
        match suffix {
            "cpu" => {
                let ti = st.tracks.find(name);
                row.cpu_track = ti;
                row.cpu = if zoomed { ti.and_then(|ti| super::super::last_z(&st.tracks.z[ti])) } else { st.dir.val_at(di) };
            }
            "mem" => {
                row.mem = if zoomed { st.tracks.find(name).and_then(|ti| super::super::last_z(&st.tracks.z[ti])) } else { st.dir.val_at(di) };
            }
            "r" => {
                row.rd = if zoomed { st.tracks.find(name).and_then(|ti| super::super::last_z(&st.tracks.z[ti])) } else { st.dir.val_at(di) };
            }
            "w" => {
                row.wr = if zoomed { st.tracks.find(name).and_then(|ti| super::super::last_z(&st.tracks.z[ti])) } else { st.dir.val_at(di) };
            }
            _ => {}
        }
    }

    if !acc.is_empty() {
        for (k, v) in st.info.iter() {
            if let Some(lbl) = k.strip_prefix("cg.")
                && let Some(&idx) = by_lbl.get(lbl)
                && acc[idx].path.is_none()
            {
                acc[idx].path = Some(v);
            }
        }
    }

    let mut rows: Vec<CgRow> = acc
        .into_iter()
        .map(|a| {
            let disk = if a.rd.is_some() || a.wr.is_some() { Some(a.rd.unwrap_or(0.0) + a.wr.unwrap_or(0.0)) } else { None };
            CgRow { label: a.label.to_string(), cpu: a.cpu, mem: a.mem, disk, path: a.path.unwrap_or("").to_string(), cpu_track: a.cpu_track }
        })
        .collect();

    rows.sort_by(|a, b| {
        let key_val = |r: &CgRow| match sort {
            1 => r.mem.unwrap_or(-1.0),
            2 => r.disk.unwrap_or(-1.0),
            _ => r.cpu.unwrap_or(-1.0),
        };
        key_val(b).total_cmp(&key_val(a)).then_with(|| a.label.cmp(&b.label))
    });
    rows
}

/// F-6: Render `[cgroups]` per-unit/per-cgroup historical series inside the process box.
pub(super) fn draw_cgroups_box(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, in_: Reg, col: Ink) {
    let mut left_end = 10usize;
    let ltag = if st.zoomed() { sf!(24, "units {}", st.mode.name()) } else { sf!(24, "units") };
    left_end += btop::tag(cx, s, r, left_end, 0, col, &[(&ltag, cx.title_st())], false);
    let mut end = r.w.saturating_sub(1);
    for (label, key, active) in
        [("disk", b'd', st.pv.hist_sort == 2), ("mem", b'm', st.pv.hist_sort == 1), ("cpu", b'c', st.pv.hist_sort == 0 || st.pv.hist_sort == 3)]
    {
        let (ks, rest) = label.split_at(1);
        let arrow = if active { "▼" } else { "" };
        let rtxt = sf!(12, "{rest}{arrow}");
        let segs: [Seg; 2] = [(ks, cx.hi_st()), (&rtxt, if active { cx.title_st() } else { cx.inactive() })];
        if end < left_end + btop::tag_width(&segs) {
            break;
        }
        let w = btop::tag_r(cx, s, r, end, 0, col, &segs, false);
        if w == 0 {
            break;
        }
        st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(key));
        end -= w;
    }
    let usegs: [Seg; 2] = [("U", cx.hi_st()), ("nits", cx.title_st())];
    if end > left_end + btop::tag_width(&usegs) {
        let w = btop::tag_r(cx, s, r, end, 0, col, &usegs, false);
        if w > 0 {
            st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'U'));
        }
    }

    if in_.r.w < 14 || in_.r.h < 2 {
        return;
    }
    let zoomed = st.zoomed();
    let sort = match st.pv.hist_sort {
        1 => 1,
        2 => 2,
        _ => 0,
    };
    let key = CgCacheKey {
        dir_rev: st.dir.rev(),
        val_rev: st.dir.val_rev(),
        info_rev: st.info.rev(),
        z_rev: st.tracks.z_rev(),
        tracks_len: st.tracks.names.len(),
        z_n: st.z.n,
        z_start: st.z.start,
        z_end: st.z.end,
        zoomed,
        sort,
    };
    if st.pv.cg_cache.key != Some(key) {
        st.pv.cg_cache.rows = build_cg_rows(st, zoomed, sort);
        st.pv.cg_cache.key = Some(key);
        #[cfg(test)]
        {
            st.pv.cg_cache.builds += 1;
        }
    }

    st.pv.custom_view_len = true;
    st.pv.visible = in_.r.h - 1;
    st.pv.view_len = st.pv.cg_cache.rows.len();
    if st.pv.scroll > st.pv.max_scroll() {
        st.pv.scroll = st.pv.max_scroll();
    }
    if st.pv.cg_cache.rows.is_empty() {
        in_.text_mid(s, "no cgroup series recorded", cx.inactive());
        return;
    }

    let w_ = in_.r.w;
    let h_ = in_.r.h - 1;
    let show_spark = w_ >= 44;
    let show_disk = w_ >= 38;
    let show_mem = w_ >= 22;
    let show_path = cx.privacy == 0 && w_ >= 64;
    let path_w = if show_path { (w_ / 3).min(28) } else { 0 };
    let spark_w = if show_spark { 8 } else { 0 };
    let fixed = usize::from(show_spark) * (spark_w + 1) + usize::from(show_disk) * 9 + usize::from(show_mem) * 8 + 7 + path_w;
    let lw = w_.saturating_sub(fixed);

    let mut x = 0;
    in_.text(s, x, 0, cut("Unit / Cgroup", lw.saturating_sub(1)), cx.title_st());
    x += lw;
    if show_spark {
        in_.text(s, x, 0, "History", cx.title_st());
        x += spark_w + 1;
    }
    if show_disk {
        in_.text_r(s, x + 9, 0, "Disk/s", cx.title_st());
        x += 9;
    }
    if show_mem {
        in_.text_r(s, x + 8, 0, "Mem", cx.title_st());
        x += 8;
    }
    in_.text_r(s, x + 7, 0, "Cpu%", cx.title_st());
    x += 7;
    if show_path {
        in_.text(s, x + 1, 0, "Path", cx.title_st());
    }

    let z_len = st.z.n;
    for (ri, rrow) in st.pv.cg_cache.rows.iter().skip(st.pv.scroll).take(h_).enumerate() {
        let y = 1 + ri;
        let mut rx = 0;
        let lbl = cx.cgroup(&rrow.label);
        in_.text(s, rx, y, cut(&lbl, lw.saturating_sub(1)), PLAIN);
        rx += lw;
        if show_spark {
            let src = match rrow.cpu_track {
                Some(ti) if zoomed => btop::BSrc::Zoom(&st.tracks.z[ti]),
                Some(ti) => btop::BSrc::Hist(&st.tracks.hist[ti]),
                None => btop::BSrc::None,
            };
            let n = if zoomed { z_len.max(spark_w) } else { spark_w };
            let top = src.max(n).max(100.0);
            for c in 0..spark_w {
                let sample_i = if n <= spark_w { c } else { c * n / spark_w };
                let ch = src.at(n, sample_i).map_or(' ', |v| super::super::BLOCKS[((v / top).clamp(0.0, 1.0) * 8.0).round() as usize]);
                in_.put(s, rx + c, y, ch, cx.pct_style(rrow.cpu));
            }
            rx += spark_w + 1;
        }
        if show_disk {
            let dt = rrow.disk.map_or_else(|| sf!(24, "-"), |d| rate(cx, Some(d * 1024.0)));
            in_.text_r(s, rx + 9, y, &dt, PLAIN);
            rx += 9;
        }
        if show_mem {
            let mt = rrow.mem.map_or_else(|| sf!(24, "-"), |m| cx.mib(m));
            in_.text_r(s, rx + 8, y, &mt, PLAIN);
            rx += 8;
        }
        let ct = rrow.cpu.map_or_else(|| sf!(10, "-"), |c| sf!(10, "{c:.1}"));
        in_.text_r(s, rx + 7, y, &ct, cx.pct_style(rrow.cpu));
        rx += 7;
        if show_path && !rrow.path.is_empty() {
            in_.text(s, rx + 1, y, cut(&rrow.path, path_w.saturating_sub(1)), cx.inactive());
        }
    }
}
