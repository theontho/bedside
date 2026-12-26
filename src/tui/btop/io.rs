//! The disks and network boxes.

use super::*;
use crate::tui::SBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiskKind {
    Fs,
    Swap,
    Bare,
}

struct DiskEnt<'a> {
    label: Cow<'a, str>,
    kind: DiskKind,
    size: f64,
    used: f64,
    ms: MaxSrc<'a>,
    rd_s: SumSrc<'a>,
    wr_s: SumSrc<'a>,
    has_io: bool,
    rd: f64,
    wr: f64,
    util: Option<f64>,
    /// swap: pages in and out a second
    paging: Option<(f64, f64)>,
    /// F-13: compact storage/SMART health badge (`(text, warn)`)
    health: Option<(SBuf<32>, bool)>,
}

impl<'a> DiskEnt<'a> {
    fn new(label: &'a str, kind: DiskKind) -> Self {
        DiskEnt {
            label: Cow::Borrowed(label),
            kind,
            size: 0.0,
            used: 0.0,
            ms: MaxSrc::default(),
            rd_s: SumSrc::default(),
            wr_s: SumSrc::default(),
            has_io: false,
            rd: 0.0,
            wr: 0.0,
            util: None,
            paging: None,
            health: None,
        }
    }
    /// Rows this entry takes in layout mode m (4: name, IO, Used, Free;
    /// 3: no Free; 2: name with rates, Used; 1: one line).
    fn rows(&self, m: usize) -> usize {
        match self.kind {
            DiskKind::Fs => m,
            DiskKind::Swap => {
                if m == 4 {
                    3
                } else if m >= 2 {
                    2
                } else {
                    1
                }
            }
            DiskKind::Bare => {
                if m >= 2 {
                    2
                } else {
                    1
                }
            }
        }
    }
}

fn dev_list<'a>(st: &'a State, label: &str) -> Option<&'a str> {
    st.info.get2("fs.", &sf!(96, "{label}.dev"))
}

/// Map a block device name (`nvme0n1`) to its NVMe controller SMART name (`nvme0`)
/// when appropriate, otherwise returning `dev`.
fn smart_dev_key(dev: &str) -> &str {
    if let Some(rest) = dev.strip_prefix("nvme")
        && let Some((ctrl, ns)) = rest.split_once('n')
        && !ctrl.is_empty()
        && ctrl.bytes().all(|b| b.is_ascii_digit())
        && !ns.is_empty()
        && ns.bytes().all(|b| b.is_ascii_digit())
    {
        return &dev[..4 + ctrl.len()];
    }
    dev
}

fn dev_health_badge(st: &State, devs: &[&str]) -> Option<(SBuf<32>, bool)> {
    let d = &st.dir;
    let mut saw_ok = false;
    let mut max_wear: Option<f64> = None;
    let mut any_err = false;
    let mut md_warn: Option<(SBuf<32>, bool)> = None;

    for &raw_dev in devs {
        if raw_dev.is_empty() {
            continue;
        }
        if let Some(md_info) = st.info.get2("md.", raw_dev) {
            let warn = !md_info.ends_with("clean");
            if warn || md_warn.is_none() {
                md_warn = Some((sf!(32, "md {}", md_info), warn));
            }
        }
        let k = smart_dev_key(raw_dev);
        let h_val = d.get(&sf!(96, "d.{k}.health")).or_else(|| d.get(&sf!(96, "d.{raw_dev}.health")));
        let s_info = st.info.get2("smart.", k).or_else(|| st.info.get2("smart.", raw_dev));
        if h_val.is_some_and(|v| v > 0.0) || s_info.is_some_and(|v| v.starts_with("warn")) {
            return Some((sf!(32, "SMART WARN"), true));
        }
        if d.get(&sf!(96, "d.{k}.err")).or_else(|| d.get(&sf!(96, "d.{raw_dev}.err"))).is_some_and(|v| v > 0.0) {
            any_err = true;
        }
        if let Some(w) = d.get(&sf!(96, "d.{k}.wear")).or_else(|| d.get(&sf!(96, "d.{raw_dev}.wear"))) {
            max_wear = Some(max_wear.map_or(w, |cur| cur.max(w)));
            saw_ok = true;
        }
        if h_val == Some(0.0) || s_info == Some("ok") {
            saw_ok = true;
        }
    }
    if any_err {
        return Some((max_wear.map_or_else(|| sf!(32, "SMART err"), |w| sf!(32, "{w:.0}%w !err")), true));
    }
    if let Some((_, true)) = &md_warn {
        return md_warn;
    }
    if let Some(w) = max_wear {
        let warn = w >= 90.0;
        return Some((if warn { sf!(32, "{w:.0}%w!") } else { sf!(32, "ok {w:.0}%w") }, warn));
    }
    if md_warn.is_some() {
        return md_warn;
    }
    saw_ok.then(|| (sf!(32, "ok"), false))
}

fn fs_health_badge(st: &State, label: &str, devs: &[&str]) -> Option<(SBuf<32>, bool)> {
    let zstate = st.info.get2("zfs.", label);
    if let Some(zs) = zstate
        && zs != "ONLINE"
    {
        return Some((sf!(32, "ZFS {zs}"), true));
    }
    let dev_badge = dev_health_badge(st, devs);
    if let Some((_, true)) = &dev_badge {
        return dev_badge;
    }
    if let Some(zs) = zstate {
        return Some((sf!(32, "ZFS {zs}"), false));
    }
    dev_badge
}

/// Whether `[btop] disks_filter` shows the filesystem `label`, mounted on
/// `mount`: it names either of them.
pub(super) fn disks_filter_allows(filter: &str, label: &str, mount: &str) -> bool {
    let f = filter.trim();
    if f.is_empty() {
        return true;
    }
    let (exclude, rest) = match f.strip_prefix("exclude=") {
        Some(r) => (true, r),
        None => (false, f),
    };
    fn norm(p: &str) -> &str {
        if p.starts_with('/') { p.trim_end_matches('/') } else { "-" }
    }
    // without the mount point in the info: the root by its label
    let mount = norm(if mount.is_empty() && label == "root" { "/" } else { mount });
    let mut any = false;
    let mut matched = false;
    for tok in rest.split_whitespace() {
        any = true;
        if label == tok || (tok.starts_with('/') && norm(tok) == mount) {
            matched = true;
            break;
        }
    }
    if !any {
        return true;
    }
    if exclude { !matched } else { matched }
}

pub(super) fn disk_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, hits: &mut Hits, graphs: &mut GraphZones) {
    let d = &st.dir;
    let col = cx.th.mem_box;
    let in_ = box_(cx, s, r, col, BOX_DISKS, "disks");
    if in_.r.w < 12 || in_.r.h == 0 {
        return;
    }
    // top-right `Io` toggle tag (clickable -> 'I')
    let io_st = if st.disk_io_mode { cx.title_st() } else { cx.inactive() };
    let tw = tag_r(cx, s, r, r.w - 1, 0, col, &[("I", cx.hi_st()), ("o", io_st)], false);
    if tw > 0 {
        hits.add(r.x + r.w - 1 - tw, r.y, tw, 1, Act::Key(b'I'));
    }
    // all disks present in series directory
    let disks: Vec<&str> = d.disks().map(|(_, dev)| dev).collect();
    if st.disk_io_mode && !disks.is_empty() {
        disk_io_graphs(st, s, r, in_, &disks, hits, graphs);
        return;
    }
    const MAX_ENTS: usize = 24;
    let mut ents: Vec<DiskEnt> = Vec::new();
    let only_disk = if disks.len() == 1 { Some(disks[0]) } else { None };
    let filter = st.look.text().disks_filter.as_str();
    // the disks of filesystems the filter leaves out
    let mut left_out: Vec<&str> = Vec::new();
    for name in &d.names {
        if ents.len() + 2 >= MAX_ENTS {
            break;
        }
        let Some(label) = name.strip_prefix("fs.").and_then(|x| x.strip_suffix(".size")) else { continue };
        if !disks_filter_allows(filter, label, st.info.get2("fs.", label).unwrap_or("")) {
            left_out.extend(dev_list(st, label).or(only_disk).unwrap_or("").split(','));
            continue;
        }
        let mut e = DiskEnt::new(label, DiskKind::Fs);
        e.size = d.get(name).unwrap_or(0.0);
        e.used = d.get(&sf!(96, "fs.{label}.used")).unwrap_or(0.0);
        let devs_raw = dev_list(st, label).or(only_disk).unwrap_or("");
        let dev_vec: Vec<&str> = devs_raw.split(',').filter(|x| !x.is_empty()).collect();
        e.health = fs_health_badge(st, label, &dev_vec);
        for &dev in &dev_vec {
            let src = track(st, &sf!(96, "d.{dev}.u"));
            if matches!(src, BSrc::None) {
                continue;
            }
            e.ms.push(src);
            e.rd_s.push(track(st, &sf!(96, "d.{dev}.r")));
            e.wr_s.push(track(st, &sf!(96, "d.{dev}.w")));
            e.has_io = true;
            e.rd += d.get(&sf!(96, "d.{dev}.r")).unwrap_or(0.0);
            e.wr += d.get(&sf!(96, "d.{dev}.w")).unwrap_or(0.0);
        }
        ents.push(e);
    }
    let swap_total = d.get("swap.total").unwrap_or(0.0);
    if cx.o.swap_disk && swap_total > 0.0 {
        let mut e = DiskEnt::new("swap", DiskKind::Swap);
        e.size = swap_total;
        e.used = d.get("swap.used").unwrap_or(0.0);
        e.paging = d.get("swap.in").zip(d.get("swap.out"));
        ents.push(e);
    }
    // disks under no listed filesystem get an I/O entry
    for &dev in &disks {
        if ents.len() == MAX_ENTS {
            break;
        }
        let claimed = ents.iter().any(|e| e.kind == DiskKind::Fs && dev_list(st, &e.label).or(only_disk).unwrap_or("").split(',').any(|x| x == dev));
        if claimed || left_out.contains(&dev) {
            continue;
        }
        let mut e = DiskEnt::new(dev, DiskKind::Bare);
        e.has_io = true;
        e.health = dev_health_badge(st, &[dev]);
        e.ms.push(track(st, &sf!(96, "d.{dev}.u")));
        e.rd_s.push(track(st, &sf!(96, "d.{dev}.r")));
        e.wr_s.push(track(st, &sf!(96, "d.{dev}.w")));
        e.rd = d.get(&sf!(96, "d.{dev}.r")).unwrap_or(0.0);
        e.wr = d.get(&sf!(96, "d.{dev}.w")).unwrap_or(0.0);
        e.util = d.get(&sf!(96, "d.{dev}.u"));
        ents.push(e);
    }
    if ents.is_empty() {
        in_.text(s, 0, 0, "no filesystems", PLAIN);
        return;
    }
    // the most detailed mode that fits every entry
    let mut mode = 4;
    while mode > 1 {
        if ents.iter().map(|e| e.rows(mode)).sum::<usize>() <= in_.r.h {
            break;
        }
        mode -= 1;
    }
    let mut y = 0;
    for (ei, e) in ents.iter_mut().enumerate() {
        if y >= in_.r.h {
            break;
        }
        if e.kind != DiskKind::Swap
            && let Cow::Owned(m) = crate::tui::masked(cx.privacy, 2, "disk", ei + 1, &e.label)
        {
            e.label = Cow::Owned(m);
        } else if e.kind == DiskKind::Fs
            && cx.privacy == 1
            && let Some(mount) = st.info.get2("fs.", &e.label)
            && let Cow::Owned(m) = cx.anon.mount(cx.privacy, mount)
        {
            // mounted in a home directory: its name can name the work
            e.label = Cow::Owned(m);
        }
        let g = in_.sub(0, y, in_.r.w, e.rows(mode));
        y += e.rows(mode);
        disk_entry(st, s, r, g, e, ei, mode, hits, graphs);
    }
    if y < in_.r.h && cx.privacy < 2 {
        let mut line = SBuf::<160>::new();
        let mut warn = false;
        for (k, v) in st.info.iter() {
            if let Some(pool) = k.strip_prefix("zfs.") {
                let shown = ents.iter().any(|e| e.kind == DiskKind::Fs && e.label == pool);
                if !shown {
                    if !line.is_empty() {
                        let _ = line.write_str(" · ");
                    }
                    let _ = write!(line, "ZFS {pool}:{v}");
                    warn |= v != "ONLINE";
                }
            } else if let Some(arr) = k.strip_prefix("md.") {
                let shown = ents.iter().any(|e| {
                    (e.kind == DiskKind::Bare && e.label == arr)
                        || (e.kind == DiskKind::Fs && dev_list(st, &e.label).unwrap_or("").split(',').any(|d| d == arr))
                });
                if !shown {
                    if !line.is_empty() {
                        let _ = line.write_str(" · ");
                    }
                    let _ = write!(line, "md {arr}:{v}");
                    warn |= !v.ends_with("clean");
                }
            }
        }
        if !line.is_empty() {
            in_.text(s, 0, y, cut(&line, in_.r.w), if warn { cx.warn_st() } else { cx.gtext() });
        } else if !st.info.iter().any(|(k, _)| k.starts_with("smart."))
            && let Some(note) = st.info.get("note.smart")
        {
            in_.text(s, 0, y, cut(note, in_.r.w), cx.inactive());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn disk_entry(st: &State, s: &mut Screen, box_r: Rect, g: Reg, e: &DiskEnt, ei: usize, mode: usize, hits: &mut Hits, graphs: &mut GraphZones) {
    let cx = g.cx;
    let w = g.r.w;
    let lw = ulen(&e.label).clamp(4, 12).min(w.saturating_sub(5).max(4));
    let pct = (e.size > 0.0).then(|| 100.0 * e.used / e.size);
    let pt = pct_txt(pct, "");
    let label = cut(&e.label, lw);
    if mode == 1 {
        // name [ok 8%w] ■■■■ 45% 420G/1.9T   (or: name IO ⣀⣤ ▼1M ▲2M 12%)
        g.text(s, 0, 0, label, cx.title_st());
        if e.kind == DiskKind::Bare {
            return io_line(st, s, box_r, g, lw + 1, e, ei, true, hits, graphs);
        }
        let tail = sf!(40, "{}/{}", cx.mib(e.used), cx.mib(e.size));
        let mut mx = lw + 1;
        let mut badge_shown = false;
        if let Some((btxt, warn)) = &e.health
            && cx.privacy < 2
            && w > mx + ulen(btxt) + 1 + 6 + 5 + ulen(&tail) + 1
        {
            mx += g.text(s, mx, 0, btxt, if *warn { cx.warn_st() } else { cx.gtext() }) + 1;
            badge_shown = true;
        }
        if !badge_shown && matches!(&e.health, Some((_, true))) && w > lw + 26 {
            g.text(s, ulen(label), 0, "!", cx.warn_st());
        }
        let tw = ulen(&tail);
        let pct_end = if w > mx + 5 + tw { w - tw - 1 } else { w };
        let room = pct_end.saturating_sub(mx + 5);
        if room > 0 {
            g.meter_g(s, mx, 0, room, pct, cx.th.used);
        }
        if pct_end >= mx + ulen(&pt) {
            g.text_r(s, pct_end, 0, &pt, cx.pct_style(pct));
        } else if w > mx {
            g.text_r(s, w, 0, cut(&pt, w.saturating_sub(mx)), cx.pct_style(pct));
        }
        if pct_end < w {
            g.text_r(s, w, 0, &tail, PLAIN);
        }
        return;
    }
    // header: "name [ok 8%w] ── ▼1.2M ▲300K ── 1.81T"
    g.text(s, 0, 0, label, cx.title_st());
    let size_s = if e.kind == DiskKind::Bare { sf!(24, "") } else { cx.mib(e.size) };
    let mut x = ulen(label) + 1;
    let dash_end = if size_s.is_empty() { w } else { w.saturating_sub(ulen(&size_s) + 1) };
    let end = dash_end;
    let rates = if let Some((pi, po)) = e.paging {
        sf!(48, " in {}/s out {}/s ", rate_n(pi), rate_n(po))
    } else if e.has_io && cx.o.io_stat {
        sf!(48, " ▼{} ▲{} ", cx.human(e.rd * 1024.0, ""), cx.human(e.wr * 1024.0, ""))
    } else {
        sf!(48, "")
    };
    let rx = end.saturating_sub(ulen(&rates));
    let badge_limit = if rates.is_empty() { dash_end } else { rx };
    if let Some((btxt, warn)) = &e.health
        && cx.privacy < 2
        && x + ulen(btxt) + 2 <= badge_limit
    {
        x += g.text(s, x, 0, btxt, if *warn { cx.warn_st() } else { cx.gtext() });
        x += 1;
    }
    while x < dash_end {
        g.put(s, x, 0, '─', cx.div_st());
        x += 1;
    }
    if !rates.is_empty() && rx > lw + 2 {
        g.text(s, rx, 0, &rates, PLAIN);
    }
    if !size_s.is_empty() {
        g.text_r(s, w, 0, &size_s, PLAIN);
    }
    let mut y = 1;
    // IO row (modes 3 and 4)
    if (mode >= 3 || e.kind == DiskKind::Bare) && e.has_io && y < g.r.h {
        io_line(st, s, box_r, g.sub(0, y, w, 1), 0, e, ei, false, hits, graphs);
        y += 1;
    }
    if e.kind == DiskKind::Bare {
        return;
    }
    // Used / Free
    let rows_left = g.r.h.saturating_sub(y);
    let th = cx.th;
    let fields = [("Used:", e.used, th.used), ("Free:", (e.size - e.used).max(0.0), th.free)];
    for &(l, v, grad) in &fields[..rows_left.min(2)] {
        let fp = (e.size > 0.0).then(|| 100.0 * v / e.size);
        let vs = cx.mib(v);
        g.text(s, 1, y, l, PLAIN);
        g.text_r(s, 11, y, &pct_txt(fp, ""), cx.pct_style(fp));
        let mx = 12;
        if w > mx + ulen(&vs) + 2 {
            g.meter_g(s, mx, y, w - mx - ulen(&vs) - 1, fp, grad);
        }
        g.text_r(s, w, y, &vs, PLAIN);
        y += 1;
    }
}

/// " IO% ⣀⣀⣤⣶" (and with `rates`: "▼1M ▲2M 12%" at the end).
#[allow(clippy::too_many_arguments)]
fn io_line(st: &State, s: &mut Screen, box_r: Rect, g: Reg, x0: usize, e: &DiskEnt, ei: usize, rates: bool, hits: &mut Hits, graphs: &mut GraphZones) {
    let cx = g.cx;
    let w = g.r.w;
    let tail = if rates {
        let u = e.util.map_or_else(|| sf!(8, ""), |v| sf!(8, "{v:3.0}%"));
        sf!(48, "▼{} ▲{} {u}", cx.human(e.rd * 1024.0, ""), cx.human(e.wr * 1024.0, ""))
    } else {
        sf!(48, "")
    };
    let tx = w.saturating_sub(ulen(&tail));
    if !tail.is_empty() && tx > x0 + 1 {
        g.text_r(s, w, 0, &tail, PLAIN);
    }
    if x0 + 1 < w {
        g.text(s, x0 + 1, 0, cut("IO%", w.saturating_sub(x0 + 1)), PLAIN);
    }
    let gx = x0 + 5;
    let gend = if tail.is_empty() { w.saturating_sub(1) } else { tx.saturating_sub(1) };
    if gend > gx + 2 {
        let gw = gend - gx;
        g.graph_at(s, gx, 0, gw, 1, &e.ms, spark_opts(cx, cx.th.cpu));
        let kind = GraphKind::DiskUtil(ei);
        graphs.add(g.r.x + gx, g.r.y, gw, 1, kind);
        if let Some(col) = st.hover_col(kind, gw) {
            graph::draw_crosshair(s, g.r.x + gx, g.r.y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
            let rd_scaled = (!e.rd_s.is_empty()).then_some(ScaleSrc(&e.rd_s, 1024.0));
            let wr_scaled = (!e.wr_s.is_empty()).then_some(ScaleSrc(&e.wr_s, 1024.0));
            draw_disk_util_hover(
                &mut HoverCtx { st, cx, s, r: box_r, w: gw, col, hits, graphs },
                &e.label,
                &e.ms,
                rd_scaled.as_ref().map(|x| x as &dyn Src),
                wr_scaled.as_ref().map(|x| x as &dyn Src),
            );
        }
    }
}

/// Mirrored Read ▲ / Write ▼ throughput graphs per disk (`I` toggle / `io_mode`).
fn disk_io_graphs(st: &State, s: &mut Screen, box_r: Rect, in_: Reg, disks: &[&str], hits: &mut Hits, graphs: &mut GraphZones) {
    let cx = in_.cx;
    let d = &st.dir;
    let th = cx.th;
    let max_show = (in_.r.h / 2).max(1).min(disks.len());
    let per = (in_.r.h / max_show).max(1);
    let cols = cx.o.graph_symbol.cols();
    let mut y = 0;
    for (di, &dev) in disks.iter().take(max_show).enumerate() {
        let h = if di + 1 == max_show { in_.r.h.saturating_sub(y) } else { per };
        if h == 0 || y >= in_.r.h {
            break;
        }
        let g = in_.sub(0, y, in_.r.w, h);
        y += h;
        let lbl = crate::tui::masked(cx.privacy, 2, "disk", di + 1, dev);
        let rd = d.get(&sf!(96, "d.{dev}.r")).unwrap_or(0.0) * 1024.0;
        let wr = d.get(&sf!(96, "d.{dev}.w")).unwrap_or(0.0) * 1024.0;
        let util = d.get(&sf!(96, "d.{dev}.u"));
        let u_s = util.map_or_else(|| sf!(8, ""), |u| sf!(8, " {u:.0}%"));
        let rates = sf!(64, " ▲{} ▼{}{u_s}", cx.rate(rd), cx.rate(wr));
        let lw = ulen(&lbl).min(g.r.w.saturating_sub(ulen(&rates) + 1));
        g.text(s, 0, 0, cut(&lbl, lw), cx.title_st());
        for x in lw..g.r.w.saturating_sub(ulen(&rates)) {
            g.put(s, x, 0, '─', cx.div_st());
        }
        g.text_r(s, g.r.w, 0, &rates, PLAIN);
        if h <= 1 {
            continue;
        }
        let gh = h - 1;
        let up_h = gh.div_ceil(2);
        let dn_h = gh - up_h;
        let rd_src = ScaleSrc(track(st, &sf!(96, "d.{dev}.r")), 1024.0);
        let wr_src = ScaleSrc(track(st, &sf!(96, "d.{dev}.w")), 1024.0);
        let n = g.r.w * cols;
        let top = cx.nice_rate((rd_src.max(n) as f64).max(wr_src.max(n) as f64));
        g.graph_at(s, 0, 1, g.r.w, up_h, &rd_src, graph::Opts { top, dir: graph::Dir::Up, grad: th.available, ..graph::Opts::default() });
        if dn_h > 0 {
            g.graph_at(s, 0, 1 + up_h, g.r.w, dn_h, &wr_src, graph::Opts { top, dir: graph::Dir::Down, grad: th.used, ..graph::Opts::default() });
        }
        if g.r.w > 8 {
            g.text(s, 0, 1, &cx.human(top, "/s"), cx.gtext());
        }
        let kind = GraphKind::DiskIo(di);
        graphs.add(g.r.x, g.r.y + 1, g.r.w, gh, kind);
        if let Some(col) = st.hover_col(kind, g.r.w) {
            graph::draw_crosshair(s, g.r.x, g.r.y + 1, gh, col, cx.th.hi_fg, cx.o.graph_symbol);
            let util_src = track(st, &sf!(96, "d.{dev}.u"));
            draw_disk_io_hover(&mut HoverCtx { st, cx, s, r: box_r, w: g.r.w, col, hits, graphs }, &lbl, &rd_src, &wr_src, &util_src);
        }
    }
}

fn draw_net_border_tags(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, best: &str, pinned: bool, hits: &mut Hits) {
    let col = cx.th.net_box;
    let d = &st.dir;
    // title: "┐192.168.1.5┌" after the name; right: "┐sync┌┐en0┌"
    let mut x = 2 + tag_width(&[("⁴", PLAIN), ("net", PLAIN)]);
    let ip = if best.is_empty() || cx.privacy > 0 { "" } else { st.info.get2("addr.", best).unwrap_or("") };
    x += tag(cx, s, r, x, 0, col, &[(ip, cx.title_st())], false);
    let mut end = r.w - 1;
    if cx.privacy < 2 && !best.is_empty() {
        let if_st = if pinned { cx.hi_st() } else { cx.title_st() };
        let tw = tag_r(cx, s, r, end, 0, col, &[(best, if_st)], false);
        if tw > 0 {
            hits.add(r.x + end - tw, r.y, tw, 1, Act::Key(b'i'));
            end = end.saturating_sub(tw);
        }
    }
    let sync_st = if st.net_sync { cx.title_st() } else { cx.inactive() };
    if end > x + 8 {
        let tw = tag_r(cx, s, r, end, 0, col, &[("s", cx.hi_st()), ("ync", sync_st)], false);
        if tw > 0 {
            hits.add(r.x + end - tw, r.y, tw, 1, Act::Key(b's'));
        }
    }

    let mut ts_w = 0;
    if let Some((ts_rx, ts_tx)) = st.vpn_rates()
        && !cx.bare
    {
        let tl = sf!(80, "{} ▼{} ▲{}", crate::tui::vpn_label(cx.privacy), cx.rate(ts_rx), cx.rate(ts_tx));
        ts_w = tag_r(cx, s, r, r.w - 1, r.h - 1, col, &[(&tl, cx.gtext())], true);
    }
    // Wi-Fi PHY on the bottom border when the shown interface is Wi-Fi:
    // "-54dBm snr 38 · 866Mb/s", the signal coloured by quality
    if !cx.bare
        && st.iface_kind(best) == "wifi"
        && let Some(rssi) = d.get("wifi.rssi")
    {
        let sig = sf!(24, "{rssi:.0}dBm");
        let sig_st = if rssi >= -60.0 {
            st_(cx.th.cpu.s)
        } else if rssi >= -70.0 {
            st_(cx.th.cpu.m)
        } else {
            cx.warn_st()
        };
        let mut rest = SBuf::<64>::new();
        if let Some(n) = d.get("wifi.noise") {
            let _ = write!(rest, " snr {:.0}", rssi - n);
        }
        if let Some(rate) = d.get("wifi.rate").filter(|&x| x > 0.0) {
            let _ = write!(rest, " · {:.0}Mb/s", rate);
        }
        if let Some(cca) = d.get("wifi.cca") {
            let _ = write!(rest, " · cca {cca:.0}%");
        }
        if let Some(ch) = st.info.get("wifi.channel").filter(|s| !s.is_empty() && cx.privacy < 2) {
            let _ = write!(rest, " · {ch}");
        }
        let parts = [(&*sig, sig_st), (&*rest, cx.gtext())];
        if 2 + tag_width(&parts) + ts_w + 1 < r.w {
            tag(cx, s, r, 2, r.h - 1, col, &parts, true);
        } else {
            // Fall back to RSSI + SNR + rate (without channel/cca) before dropping to RSSI alone.
            let mut short = SBuf::<40>::new();
            if let Some(n) = d.get("wifi.noise") {
                let _ = write!(short, " snr {:.0}", rssi - n);
            }
            if let Some(rate) = d.get("wifi.rate").filter(|&x| x > 0.0) {
                let _ = write!(short, " · {:.0}Mb/s", rate);
            }
            let sparts = [(&*sig, sig_st), (&*short, cx.gtext())];
            if 2 + tag_width(&sparts) + ts_w + 1 < r.w {
                tag(cx, s, r, 2, r.h - 1, col, &sparts, true);
            } else if 2 + tag_width(&parts[..1]) + ts_w + 1 < r.w {
                tag(cx, s, r, 2, r.h - 1, col, &parts[..1], true);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_net_rates(
    cx: &Ctx,
    s: &mut Screen,
    graph_in: Reg,
    side: bool,
    gw: usize,
    ib_w: usize,
    gh_total: usize,
    info_rows: usize,
    rx: f64,
    tx: f64,
    rx_max: f64,
    tx_max: f64,
    rx_tot: Option<f64>,
    tx_tot: Option<f64>,
    zoomed: bool,
) {
    let th = cx.th;
    if side {
        // "▼ 5.97 KiB/s (0.05 Mbps)" / "▼ Top: …" / "▼ Total: …", then ▲
        let per = if graph_in.r.h >= 10 {
            3
        } else if graph_in.r.h >= 8 {
            2
        } else {
            1
        };
        let gap = usize::from(graph_in.r.h >= 2 * per + 3);
        let bh = 2 * per + gap + 2;
        let br = Rect { x: graph_in.r.x + gw, y: graph_in.r.y + graph_in.r.h.saturating_sub(bh) / 2, w: ib_w, h: bh.min(graph_in.r.h) };
        frame(cx, s, br, th.div_line);
        tag(cx, s, br, 2, 0, th.div_line, &[("download", cx.title_st())], false);
        tag(cx, s, br, 2, br.h - 1, th.div_line, &[("upload", cx.title_st())], true);
        let g = cx.reg(br).sub(1, 1, br.w - 2, br.h.saturating_sub(2));
        net_info(s, g, 0, per, "▼", th.download.e, rx, rx_max, rx_tot, zoomed);
        net_info(s, g, per + gap, per, "▲", th.upload.e, tx, tx_max, tx_tot, zoomed);
    } else if info_rows > 0 {
        let y0 = gh_total;
        graph_in.text(s, 0, y0, &sf!(96, "▼ {}  ▲ {}", cx.rate(rx), cx.rate(tx)), PLAIN);
        if info_rows > 1 {
            let t2 = match rx_tot {
                Some(rt) => sf!(96, "Total ▼ {} ▲ {}", cx.mib(rt), cx.mib(tx_tot.unwrap_or(0.0))),
                None => sf!(96, "Top ▼ {} ▲ {}", cx.rate(rx_max), cx.rate(tx_max)),
            };
            graph_in.text(s, 0, y0 + 1, &t2, PLAIN);
        }
    }
}

pub(super) fn net_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, solo: bool, hits: &mut Hits, graphs: &mut GraphZones) {
    let d = &st.dir;
    let th = cx.th;
    let col = th.net_box;
    let in_ = box_(cx, s, r, col, BOX_NET, "net");
    if in_.r.w < 10 || in_.r.h < 2 {
        return;
    }
    // pinned interface (`i` key / `[btop] net_iface`), or summed physical interfaces
    let pinned = st.net_iface.as_deref().filter(|ifn| d.has(&sf!(96, "n.{ifn}.rx")));
    let mut best = pinned.unwrap_or("");
    let mut best_tot = -1.0;
    let (mut rx_tot, mut tx_tot) = (None::<f64>, None::<f64>);
    if let Some(ifn) = pinned {
        rx_tot = d.get(&sf!(96, "n.{ifn}.rxtot"));
        tx_tot = d.get(&sf!(96, "n.{ifn}.txtot"));
    } else {
        for name in &d.names {
            let Some(ifn) = name.strip_prefix("n.").and_then(|x| x.strip_suffix(".rxtot")) else { continue };
            if !matches!(st.iface_kind(ifn), "ether" | "wifi") {
                continue;
            }
            let rt = d.get(name).unwrap_or(0.0);
            let tt = d.get(&sf!(96, "n.{ifn}.txtot")).unwrap_or(0.0);
            rx_tot = Some(rx_tot.unwrap_or(0.0) + rt);
            tx_tot = Some(tx_tot.unwrap_or(0.0) + tt);
            if rt + tt > best_tot {
                best_tot = rt + tt;
                best = ifn;
            }
        }
    }
    draw_net_border_tags(st, cx, s, r, best, pinned.is_some(), hits);

    let der = st.derive(&|n| d.get(n));
    let zoomed = st.zoomed();
    let z = &st.z;
    let rx_all = pick(st, &st.h_rx, &z.rx[..z.n]);
    let tx_all = pick(st, &st.h_tx, &z.tx[..z.n]);
    let rx_one = pinned.map(|ifn| ScaleSrc(track(st, &sf!(96, "n.{ifn}.rx")), 1024.0));
    let tx_one = pinned.map(|ifn| ScaleSrc(track(st, &sf!(96, "n.{ifn}.tx")), 1024.0));
    let rx_src: &dyn Src = match &rx_one {
        Some(o) => o,
        None => &rx_all,
    };
    let tx_src: &dyn Src = match &tx_one {
        Some(o) => o,
        None => &tx_all,
    };
    // In full-screen solo `⁴net`, reserve the bottom section for a clickable per-interface breakdown table.
    let ifaces = if solo { st.net_ifaces() } else { Vec::new() };
    let solo_tbl_h = if solo && !cx.bare && !ifaces.is_empty() && in_.r.w >= 48 && in_.r.h >= 14 { (ifaces.len() + 2).min((in_.r.h / 3).max(3)) } else { 0 };
    let graph_in = in_.sub(0, 0, in_.r.w, in_.r.h.saturating_sub(solo_tbl_h));

    let ib_w = 27;
    let side = !cx.bare && graph_in.r.w >= ib_w + 20 && graph_in.r.h >= 6;
    let info_rows = if side { 0 } else { graph_in.r.h.saturating_sub(2).min(2) };
    let gw = if side { graph_in.r.w - ib_w } else { graph_in.r.w };
    let gh_total = graph_in.r.h - info_rows;
    let up_h = gh_total.div_ceil(2);
    let dn_h = gh_total - up_h;
    let n = gw * cx.o.graph_symbol.cols();
    let rx_max = rx_src.max(n) as f64;
    let tx_max = tx_src.max(n) as f64;
    let bo = cx.o;
    let mut rtop = if !bo.net_auto && bo.net_download_mbit > 0 { bo.net_download_mbit as f64 * 125_000.0 } else { cx.nice_rate(rx_max) };
    let mut ttop = if !bo.net_auto && bo.net_upload_mbit > 0 { bo.net_upload_mbit as f64 * 125_000.0 } else { cx.nice_rate(tx_max) };
    if st.net_sync {
        rtop = rtop.max(ttop);
        ttop = rtop;
    }
    graph_in.graph_at(s, 0, 0, gw, up_h, rx_src, graph::Opts { top: rtop, dir: graph::Dir::Up, grad: th.download, ..graph::Opts::default() });
    graph_in.graph_at(s, 0, up_h, gw, dn_h, tx_src, graph::Opts { top: ttop, dir: graph::Dir::Down, grad: th.upload, ..graph::Opts::default() });
    if gw > 8 {
        graph_in.text(s, 0, 0, &cx.human(rtop, ""), cx.gtext());
        if dn_h > 0 {
            graph_in.text(s, 0, gh_total - 1, &cx.human(ttop, ""), cx.gtext());
        }
    }
    graphs.add(graph_in.r.x, graph_in.r.y, gw, gh_total, GraphKind::Net);
    if let Some(col) = st.hover_col(GraphKind::Net, gw) {
        graph::draw_crosshair(s, graph_in.r.x, graph_in.r.y, gh_total, col, cx.th.hi_fg, cx.o.graph_symbol);
        draw_net_hover(&mut HoverCtx { st, cx, s, r, w: gw, col, hits, graphs }, rx_src, tx_src);
    }
    let rx = pinned.map_or_else(|| der.rx.unwrap_or(0.0), |ifn| d.get(&sf!(96, "n.{ifn}.rx")).unwrap_or(0.0) * 1024.0);
    let tx = pinned.map_or_else(|| der.tx.unwrap_or(0.0), |ifn| d.get(&sf!(96, "n.{ifn}.tx")).unwrap_or(0.0) * 1024.0);
    draw_net_rates(cx, s, graph_in, side, gw, ib_w, gh_total, info_rows, rx, tx, rx_max, tx_max, rx_tot, tx_tot, zoomed);
    if solo_tbl_h > 0 {
        let tbl = in_.sub(0, in_.r.h - solo_tbl_h, in_.r.w, solo_tbl_h);
        draw_solo_net_ifaces(st, cx, s, tbl, &ifaces, pinned, hits);
    }
}

/// Clickable per-interface breakdown table at the bottom of solo `⁴net`.
fn draw_solo_net_ifaces(st: &State, cx: &Ctx, s: &mut Screen, tbl: Reg, ifaces: &[String], pinned: Option<&str>, hits: &mut Hits) {
    let d = &st.dir;
    let w = tbl.r.w;
    let rate_w = 12usize;
    let tot_w = 10usize;
    let kind_w = 9usize;
    let min_if_w = 10usize;
    let rates_need = 1 + rate_w + 1 + rate_w; // sep + RX/s + sep + TX/s
    let min_w = min_if_w + 1 + kind_w + rates_need;
    if tbl.r.h < 3 || w < min_w {
        return;
    }

    let max_rows = tbl.r.h - 2;
    let pinned_idx = pinned.and_then(|p| ifaces.iter().position(|x| x == p));
    let start = if ifaces.len() > max_rows { pinned_idx.map_or(0, |pi| (pi / max_rows) * max_rows).min(ifaces.len() - max_rows) } else { 0 };
    let end = (start + max_rows).min(ifaces.len());

    let range = if ifaces.len() > max_rows { sf!(24, " {}-{}/{}", start + 1, end, ifaces.len()) } else { sf!(24, "") };
    let range_w = ulen(&range);
    let hdr_max = w.saturating_sub(range_w);
    let hdr = if hdr_max >= 44 { "── Interfaces (click row or press i to pin) " } else { "── Interfaces (click or i to pin) " };
    let used = tbl.text(s, 0, 0, cut(hdr, hdr_max), cx.title_st());
    for x in used..hdr_max {
        tbl.put(s, x, 0, '─', st_(cx.th.div_line));
    }
    if range_w > 0 {
        tbl.text_r(s, w, 0, &range, cx.gtext());
    }

    let if_w = (w / 4).clamp(min_if_w, 14).min(w - (1 + kind_w + rates_need));
    let x_if = 0;
    let x_kind = x_if + if_w + 1;
    let left_end = x_kind + kind_w;

    // Reserve both rate columns + separators first, then enable totals when
    // they fit without colliding, then give ADDR whatever width remains.
    let totals_need = 1 + tot_w + 1 + tot_w; // sep + TOTAL RX + sep + TOTAL TX
    let show_tot = left_end + rates_need + totals_need <= w;
    let mut cur_end = w;
    let (x_tot_tx_end, x_tot_rx_end) = if show_tot {
        let tx_e = cur_end;
        cur_end -= tot_w + 1;
        let rx_e = cur_end;
        cur_end -= tot_w + 1;
        (tx_e, rx_e)
    } else {
        (0, 0)
    };
    let x_tx_end = cur_end;
    let x_rx_end = x_tx_end - (rate_w + 1);
    let x_rx_start = x_rx_end - rate_w;

    let x_addr = left_end + 1;
    let addr_avail = x_rx_start.saturating_sub(x_addr + 1);
    let show_addr = cx.privacy == 0 && addr_avail >= 12;
    let addr_w = if show_addr { addr_avail.min(24) } else { 0 };

    let hst = cx.gtext();
    tbl.text(s, x_if, 1, cut("IFACE", if_w), hst);
    tbl.text(s, x_kind, 1, cut("TYPE", kind_w), hst);
    if show_addr {
        tbl.text(s, x_addr, 1, cut("ADDR", addr_w), hst);
    }
    tbl.text_r(s, x_rx_end, 1, "▼ RX/s", hst);
    tbl.text_r(s, x_tx_end, 1, "▲ TX/s", hst);
    if show_tot {
        tbl.text_r(s, x_tot_rx_end, 1, "▼ TOTAL", hst);
        tbl.text_r(s, x_tot_tx_end, 1, "▲ TOTAL", hst);
    }

    for (row, (idx, ifn)) in ifaces.iter().enumerate().skip(start).take(max_rows).enumerate() {
        let y = 2 + row;
        let is_pinned = pinned == Some(ifn.as_str());
        let name_lbl = if cx.privacy >= 2 {
            sf!(32, "{}nic{}", if is_pinned { "▸ " } else { "  " }, idx + 1)
        } else {
            sf!(32, "{}{}", if is_pinned { "▸ " } else { "  " }, ifn)
        };
        let nst = if is_pinned { cx.hi_st() } else { PLAIN };
        tbl.text(s, x_if, y, cut(&name_lbl, if_w), nst);
        let kind = st.iface_kind(ifn);
        let kind_lbl = if kind == "tailscale" && cx.privacy > 0 {
            crate::tui::vpn_label(cx.privacy)
        } else if kind.is_empty() {
            "-"
        } else {
            kind
        };
        tbl.text(s, x_kind, y, cut(kind_lbl, kind_w), cx.gtext());
        if show_addr {
            let ip = st.info.get2("addr.", ifn).unwrap_or("-");
            tbl.text(s, x_addr, y, cut(ip, addr_w), cx.gtext());
        }
        let irx = d.get(&sf!(96, "n.{ifn}.rx")).unwrap_or(0.0) * 1024.0;
        let itx = d.get(&sf!(96, "n.{ifn}.tx")).unwrap_or(0.0) * 1024.0;
        let rxs = cx.rate(irx);
        let txs = cx.rate(itx);
        tbl.text_r(s, x_rx_end, y, cut(&rxs, rate_w), st_(cx.th.download.e));
        tbl.text_r(s, x_tx_end, y, cut(&txs, rate_w), st_(cx.th.upload.e));
        if show_tot {
            let rtot = d.get(&sf!(96, "n.{ifn}.rxtot")).map_or_else(|| sf!(24, "-"), |m| cx.mib(m));
            let ttot = d.get(&sf!(96, "n.{ifn}.txtot")).map_or_else(|| sf!(24, "-"), |m| cx.mib(m));
            tbl.text_r(s, x_tot_rx_end, y, cut(&rtot, tot_w), cx.gtext());
            tbl.text_r(s, x_tot_tx_end, y, cut(&ttot, tot_w), cx.gtext());
        }
        hits.add(tbl.r.x, tbl.r.y + y, tbl.r.w, 1, Act::NetIface(idx));
    }
}

#[allow(clippy::too_many_arguments)]
fn net_info(s: &mut Screen, g: Reg, y: usize, rows: usize, arrow: &str, col: Ink, now: f64, top: f64, total: Option<f64>, zoomed: bool) {
    let cx = g.cx;
    if rows == 0 || y >= g.r.h {
        return;
    }
    g.text(s, 0, y, arrow, st_(col));
    g.text(s, 2, y, &sf!(64, "{} ({})", cx.rate(now), mbps(now)), PLAIN);
    if rows > 1 && y + 1 < g.r.h {
        g.text(s, 0, y + 1, arrow, st_(col));
        g.text(s, 2, y + 1, if zoomed { "Peak:" } else { "Top:" }, PLAIN);
        g.text_r(s, g.r.w, y + 1, &cx.rate(top), PLAIN);
    }
    if rows > 2
        && y + 2 < g.r.h
        && let Some(tt) = total
    {
        g.text(s, 0, y + 2, arrow, st_(col));
        g.text(s, 2, y + 2, "Total:", PLAIN);
        g.text_r(s, g.r.w, y + 2, &cx.mib(tt), PLAIN);
    }
}
