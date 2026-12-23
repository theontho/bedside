//! The fleet for dozens of hosts: a table with one line per host (`v`, or
//! by itself when the cards do not fit), sorted by any column and filtered
//! by name (`/`), and the period view (`e`): energy at the wall and its cost
//! per host over today or the last 7 or 30 days.
//!
//! The period view asks each host once a minute for the power series over
//! the period (a `c` query in buckets of 15 min or more, tagged with its
//! start so its answer is told apart from the cards' history).
use super::super::SBuf;
use super::*;

/// How often the period view asks each host.
pub(crate) const PERIOD_EVERY_NS: u64 = 60_000_000_000;
/// Answers asked for and not come yet (`FHost::pending`).
pub(crate) const PEND_ENERGY: u8 = 4;
/// The name that tags the period view's power query: "~period.<start>"
/// (no series has it; the daemon echoes it back).
const TAG: &str = "~period.";
/// Buckets of the power query at most (15 min each, or longer).
const ENERGY_BUCKETS: u64 = 1500;
/// The longest filter typed.
const FILTER_MAX: usize = 32;

/// Cards or the table.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Layout {
    /// the cards while every host fits without scrolling, else the table
    #[default]
    Auto,
    Cards,
    Table,
}

impl Layout {
    fn name(self) -> &'static str {
        match self {
            Layout::Auto => "auto",
            Layout::Cards => "cards",
            Layout::Table => "table",
        }
    }
}

/// Whether to show the table: always or never when picked, else when the
/// cards of `n` hosts would not even fit at `CARD_MIN` (or none matches
/// the filter). On mobile viewports, cards keep a taller `MOBILE_CARD_MIN`
/// and scroll on overflow instead of immediately flipping to the table.
pub fn use_table(l: Layout, w: usize, h: usize, n: usize) -> bool {
    match l {
        Layout::Cards => false,
        Layout::Table => true,
        Layout::Auto => n == 0 || super::grid_for_min(w, h, n, 0, super::CARD_MIN).scrolls(),
    }
}

/// The energy at the wall over a period (or GPU board energy alone when
/// `gpu_only` is true, so the period view never presents GPU-only kWh as
/// whole-host energy).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Energy {
    /// the period's start (the tag of the query)
    pub start: i64,
    pub wh: f64,
    /// seconds with power samples
    pub covered_s: f64,
    /// true when any bucket used a software or battery-calibrated power model
    pub estimated: bool,
    /// true when only discrete GPU board power was measured (no host/CPU rail)
    pub gpu_only: bool,
}

// ------------------------------------------------------------- periods

/// The local midnight that starts the last `days` calendar days, today
/// included, in the zone shown (`--tz`; this machine's for `host`). Counted
/// in calendar days, so a 23- or 25-hour day on the way does not land on
/// the wrong day.
pub fn period_start(days: u16, now: i64) -> i64 {
    let view = crate::tz::view();
    let z = match &view {
        crate::tz::View::Zone(z) => z,
        crate::tz::View::Host => &crate::tz::Zone::Local,
    };
    z.day_start_add(now, -(days.max(1) as i64 - 1))
}

/// `period_start` for one host: with `--tz host`, in the host's own `zone`
/// (looked up when its info came; this machine's without one).
pub(in crate::tui) fn host_period_start(zone: Option<&crate::tz::Zone>, days: u16, now: i64) -> i64 {
    match (crate::tz::view(), zone) {
        (crate::tz::View::Host, Some(z)) => z.day_start_add(now, -(days.max(1) as i64 - 1)),
        _ => period_start(days, now),
    }
}

/// "today", "last 7 days".
fn period_label(days: u16) -> String {
    if days <= 1 { "today".into() } else { format!("last {days} days") }
}

/// Buckets of 15 min or a multiple, at most ENERGY_BUCKETS of them.
pub fn energy_step(span: i64) -> u32 {
    let per = (span.max(1) as u64).div_ceil(ENERGY_BUCKETS);
    (per.div_ceil(900) * 900).clamp(900, 86400 * 30) as u32
}

/// The start of the period an answer was asked for, from its tag.
pub(super) fn period_tag(r: &proto::RFrame) -> Option<i64> {
    r.series.iter().find_map(|s| s.name.strip_prefix(TAG)?.parse().ok())
}

/// The energy at the wall in a power query's answer, by the rules of
/// `summary` (the whole Mac, or the measured parts plus a baseline over
/// the PSU's efficiency); a bucket counts for the time its samples cover.
pub(super) fn on_energy(h: &mut FHost, r: &proto::RFrame, start: i64) {
    h.energy = Some(energy_of(&h.info, h.interval_s, r, start));
}

/// The energy at the wall in a power query's answer from a host with this
/// info and sampling interval.
pub(super) fn energy_of(info: &super::Info, interval_s: u32, r: &proto::RFrame, start: i64) -> Energy {
    let params = crate::energy::Params {
        baseline_watts: info.num("baseline_watts").unwrap_or(30.0),
        psu_efficiency: info.num("psu_efficiency").unwrap_or(0.9),
        model: info.get("power_method") == Some("model"),
        power_est: info.get("power_est").and_then(crate::energy::PowerEst::parse_info),
        power_est_gpu: info.get("power_est.gpu").and_then(crate::energy::PowerEst::parse_gpu_info).unwrap_or(0.0),
    };
    let names: Vec<String> = r.series.iter().map(|s| s.name.clone()).collect();
    let plan = crate::energy::WallPlan::new(&names, |nm| names.iter().position(|x| x == nm), params);
    let (mut host_j, mut host_cov, mut estimated) = (0.0, 0.0, false);
    let (mut gpu_j, mut gpu_cov) = (0.0, 0.0);
    for i in 0..r.nb as usize {
        let c = crate::energy::answer_secs(r, i, interval_s);
        if c <= 0.0 {
            continue;
        }
        if plan.has_non_gpu_power(|k| r.series[k].avg(i)) {
            let Some(wl) = plan.eval(|k| r.series[k].avg(i)) else { continue };
            if !wl.w.is_finite() {
                continue;
            }
            host_j += wl.w * c;
            host_cov += c;
            estimated |= wl.method.is_model();
        } else if let Some(gw) = plan.gpu_sum(|k| r.series[k].avg(i)).filter(|w| w.is_finite()) {
            gpu_j += gw * c;
            gpu_cov += c;
        }
    }
    if host_cov > 0.0 {
        Energy { start, wh: host_j / 3600.0, covered_s: host_cov, estimated, gpu_only: false }
    } else if gpu_cov > 0.0 {
        Energy { start, wh: gpu_j / 3600.0, covered_s: gpu_cov, estimated: false, gpu_only: true }
    } else {
        Energy { start, wh: 0.0, covered_s: 0.0, estimated: false, gpu_only: false }
    }
}

/// The period view's request to one host (live, handshake done): every
/// minute, and at once for another period.
pub(super) fn ask_period(h: &mut FHost, days: u16, now_ns: u64) {
    // the power series' names come with the directory
    if !(h.have && h.live_seen) {
        return;
    }
    let now = sys::now();
    let start = host_period_start(h.zone.as_ref(), days, now);
    if h.period_req_ns != 0 && now_ns.saturating_sub(h.period_req_ns) < PERIOD_EVERY_NS && h.period_start == start {
        return;
    }
    let Some(cn) = h.conn.as_mut() else { return };
    h.period_req_ns = now_ns;
    h.period_start = start;
    let mut b = Vec::with_capacity(256);
    let mut names = crate::energy::inputs(&h.dir.names);
    if !names.is_empty() {
        names.push(format!("{TAG}{start}"));
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let stop = now.max(start + 1);
        proto::query_frame(&mut b, start, stop, energy_step(stop - start), &refs);
        if cn.send(&b).is_ok() {
            h.pending |= PEND_ENERGY;
        }
    }
}

// ------------------------------------------------------------- order

/// A sort key: text sorts A to Z, numbers largest first; a missing value
/// sorts last either way.
enum Key {
    Text(String),
    Num(Option<f64>),
}

fn cmp_keys(a: &Key, b: &Key, rev: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a, b) {
        (Key::Text(x), Key::Text(y)) => {
            let o = x.to_lowercase().cmp(&y.to_lowercase());
            if rev { o.reverse() } else { o }
        }
        (Key::Num(x), Key::Num(y)) => match (x, y) {
            (Some(x), Some(y)) => {
                let o = y.total_cmp(x);
                if rev { o.reverse() } else { o }
            }
            (Some(_), None) => Less,
            (None, Some(_)) => Greater,
            (None, None) => Equal,
        },
        _ => Equal,
    }
}

/// Group visible host indices `v` so multi-boot siblings (2+ visible hosts
/// sharing the same non-empty `machine`) are always contiguous.
///
/// - When `sort` is `None`, each cluster is anchored at its first occurrence in
///   `v`, with live host(s) first, then standby/other, then disconnected
///   (preserving original order as tie-breaker).
/// - When `sort` is `Some((key_fn, rev))`, clusters are sorted as atomic units
///   by their lead/active member's sort key (preserving primary sort order
///   while keeping siblings adjacent).
fn cluster_visible(f: &Fleet, v: Vec<usize>, sort: Option<(&dyn Fn(usize) -> Key, bool)>) -> Vec<usize> {
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for &hi in &v {
        let m = f.hosts[hi].machine.as_str();
        if !m.is_empty() {
            *counts.entry(m).or_insert(0) += 1;
        }
    }
    let prio = |hi: usize| -> u8 {
        let h = &f.hosts[hi];
        if h.is_live() {
            0
        } else if !h.is_disconnected() {
            1
        } else {
            2
        }
    };
    let mut used = vec![false; v.len()];
    let mut units: Vec<Vec<usize>> = Vec::with_capacity(v.len());
    for i in 0..v.len() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let hi = v[i];
        let m = f.hosts[hi].machine.as_str();
        if m.is_empty() || counts.get(m).copied().unwrap_or(0) < 2 {
            units.push(vec![hi]);
            continue;
        }
        let mut group = vec![hi];
        for j in (i + 1)..v.len() {
            if !used[j] && f.hosts[v[j]].machine == m {
                used[j] = true;
                group.push(v[j]);
            }
        }
        if let Some((key_fn, rev)) = sort {
            let keys: Vec<(usize, Key)> = group.iter().map(|&idx| (idx, key_fn(idx))).collect();
            let mut perm: Vec<usize> = (0..keys.len()).collect();
            perm.sort_unstable_by(|&a, &b| {
                prio(keys[a].0).cmp(&prio(keys[b].0)).then_with(|| cmp_keys(&keys[a].1, &keys[b].1, rev)).then(keys[a].0.cmp(&keys[b].0))
            });
            group = perm.into_iter().map(|p| keys[p].0).collect();
        } else {
            group.sort_unstable_by(|&a, &b| prio(a).cmp(&prio(b)).then(a.cmp(&b)));
        }
        units.push(group);
    }
    if let Some((key_fn, rev)) = sort {
        let keyed: Vec<(Vec<usize>, Key, usize)> = units
            .into_iter()
            .map(|u| {
                let rep = key_fn(u[0]);
                let anchor = u.iter().copied().min().unwrap_or(0);
                (u, rep, anchor)
            })
            .collect();
        let mut perm: Vec<usize> = (0..keyed.len()).collect();
        perm.sort_unstable_by(|&a, &b| cmp_keys(&keyed[a].1, &keyed[b].1, rev).then(keyed[a].2.cmp(&keyed[b].2)));
        let mut out = Vec::with_capacity(v.len());
        for p in perm {
            out.extend_from_slice(&keyed[p].0);
        }
        return out;
    }
    let mut out = Vec::with_capacity(v.len());
    for u in units {
        out.extend_from_slice(&u);
    }
    out
}

/// Whether the host's name (as shown at this privacy level; at 0 also the
/// name in the hosts table) holds the filter, case ignored.
fn matches(h: &FHost, needle: &str, privacy: u8) -> bool {
    if needle.is_empty() {
        return true;
    }
    if h.label(privacy).to_lowercase().contains(needle) {
        return true;
    }
    privacy == 0 && h.name.to_lowercase().contains(needle)
}

/// The hosts to show: not hidden as duplicates, not folded into the compact
/// offline strip, matching the filter, in the order picked (the hosts table's
/// without one), with multi-boot siblings always kept contiguous.
pub(crate) fn order(f: &Fleet, privacy: u8) -> Vec<usize> {
    let needle = f.filter.to_lowercase();
    let folded = f.folded_hosts();
    let v: Vec<usize> = (0..f.hosts.len()).filter(|&i| !f.hosts[i].dup && !folded.contains(&i) && matches(&f.hosts[i], &needle, privacy)).collect();
    if let Some(c) = f.sort {
        let rows: Vec<Option<RowV>> = f.hosts.iter().enumerate().map(|(i, h)| (!h.dup).then(|| row_v_in(f, i, h))).collect();
        let key_fn = |i: usize| {
            let r = rows[i].as_ref().map_or(RowV::default(), |r| *r);
            match c {
                Col::Host => Key::Text(f.hosts[i].label(privacy).into_owned()),
                Col::State => Key::Num(Some(r.state as f64)),
                Col::Cpu => Key::Num(r.cpu),
                Col::Mem => Key::Num(r.mem),
                Col::Power => Key::Num(r.watts),
                Col::Gpu => Key::Num(r.gpu),
                Col::Load => Key::Num(r.load),
                Col::Up => Key::Num(r.up),
            }
        };
        cluster_visible(f, v, Some((&key_fn, f.sort_rev)))
    } else {
        cluster_visible(f, v, None)
    }
}

/// The period view's hosts, in its order (keeping multi-boot siblings contiguous).
fn porder(f: &Fleet, privacy: u8, days: u16, now: i64) -> Vec<(usize, PRow)> {
    let needle = f.filter.to_lowercase();
    let v: Vec<usize> = (0..f.hosts.len()).filter(|&i| !f.hosts[i].dup && matches(&f.hosts[i], &needle, privacy)).collect();
    let rows: Vec<PRow> = f.hosts.iter().map(|h| prow(h, host_period_start(h.zone.as_ref(), days, now))).collect();
    let ordered = if let Some(c) = f.psort {
        let key_fn = |i: usize| {
            let r = &rows[i];
            match c {
                PCol::Host => Key::Text(f.hosts[i].label(privacy).into_owned()),
                PCol::Kwh => Key::Num(r.kwh),
                PCol::Watts => Key::Num(r.watts),
                PCol::Cost => Key::Num(r.cost),
                PCol::Hours => Key::Num(r.hours),
            }
        };
        cluster_visible(f, v, Some((&key_fn, f.psort_rev)))
    } else {
        cluster_visible(f, v, None)
    };
    ordered.into_iter().map(|i| (i, rows[i].clone())).collect()
}

// ------------------------------------------------------------- the table

/// The table's columns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Col {
    Host,
    State,
    Cpu,
    Mem,
    Power,
    Gpu,
    Load,
    Up,
}

impl Col {
    pub const ALL: [Col; 8] = [Col::Host, Col::State, Col::Cpu, Col::Mem, Col::Power, Col::Gpu, Col::Load, Col::Up];
    /// Kept first as the window narrows (the host always).
    const PRIORITY: [Col; 7] = [Col::Cpu, Col::Mem, Col::Power, Col::Gpu, Col::State, Col::Load, Col::Up];

    fn title(self) -> &'static str {
        match self {
            Col::Host => "host",
            Col::State => "state",
            Col::Cpu => "cpu",
            Col::Mem => "mem",
            Col::Power => "power",
            Col::Gpu => "gpu",
            Col::Load => "load",
            Col::Up => "up",
        }
    }

    /// Its sort key (the others: `<` `>` or a click on the heading).
    fn key(self) -> Option<u8> {
        Some(match self {
            Col::Host => b'n',
            Col::State => b's',
            Col::Cpu => b'c',
            Col::Mem => b'm',
            Col::Power => b'w',
            Col::Gpu => b'g',
            Col::Load => b'l',
            Col::Up => b'u',
        })
    }

    fn width(self) -> usize {
        match self {
            Col::Host => 0,
            Col::State => 6,
            Col::Cpu | Col::Mem | Col::Gpu => 5,
            Col::Power => 8,
            Col::Load | Col::Up => 6,
        }
    }
}

/// The period view's columns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PCol {
    Host,
    Kwh,
    Watts,
    Cost,
    Hours,
}

impl PCol {
    pub const ALL: [PCol; 5] = [PCol::Host, PCol::Kwh, PCol::Watts, PCol::Cost, PCol::Hours];
    const PRIORITY: [PCol; 4] = [PCol::Kwh, PCol::Cost, PCol::Watts, PCol::Hours];

    fn title(self) -> &'static str {
        match self {
            PCol::Host => "host",
            PCol::Kwh => "kWh",
            PCol::Watts => "avg W",
            PCol::Cost => "cost",
            PCol::Hours => "hours",
        }
    }

    fn key(self) -> Option<u8> {
        Some(match self {
            PCol::Host => b'n',
            PCol::Kwh => b'w',
            PCol::Cost => b'c',
            _ => return None,
        })
    }

    fn width(self) -> usize {
        match self {
            PCol::Host => 0,
            PCol::Kwh => 8,
            PCol::Watts => 8,
            PCol::Hours => 7,
            PCol::Cost => 9,
        }
    }
}

/// One host's values in the table.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct RowV {
    /// 0 live, 1 connecting/standby/disconnected, 2 quiet, 3 down, 4 auth failed
    pub state: u8,
    pub cpu: Option<f64>,
    pub mem: Option<f64>,
    pub watts: Option<f64>,
    pub watts_est: bool,
    pub watts_gpu_only: bool,
    pub gpu: Option<f64>,
    pub load: Option<f64>,
    pub up: Option<f64>,
}

fn state_rank(h: &FHost, sibling_live: bool) -> u8 {
    if h.is_disconnected() || (!h.is_live() && sibling_live) {
        return 1;
    }
    match h.state {
        HostState::AuthFailed | HostState::Version(_) => 4,
        HostState::Down => 3,
        HostState::Live if h.have && h.live_seen => {
            let age = sys::mono_ns().saturating_sub(h.last_frame_ns) / 1_000_000_000;
            if age > 2 * h.interval_s as u64 || super::health_alert(h).is_some() { 2 } else { 0 }
        }
        HostState::Idle if h.have => 0,
        _ => 1,
    }
}

pub(super) fn row_v_in(f: &Fleet, hi: usize, h: &FHost) -> RowV {
    let sibling_live = !h.is_live() && f.sibling_online(hi).is_some();
    let mut r = RowV { state: state_rank(h, sibling_live), ..RowV::default() };
    // a host shown from the collector's copy has no current values
    if !h.have || h.copy_shown() {
        return r;
    }
    let d = &h.dir;
    r.cpu = d.get("cpu");
    r.mem = ram_pct(&|n| d.get(n));
    let pw = power_of(&h.info, &|n| d.get(n));
    r.watts = pw.total;
    r.watts_est = pw.estimated;
    r.watts_gpu_only = pw.is_gpu_only();
    r.gpu = gpus_of(&h.info).filter_map(|g| d.get(&sf!(32, "{}.u", g.prefix))).reduce(f64::max);
    r.load = d.get("load1");
    if let Some(boot) = h.info.num("boot") {
        let now = if h.last_t > 0 { h.last_t } else { sys::now() };
        let up = now as f64 - boot;
        if (0.0..1e10).contains(&up) {
            r.up = Some(up);
        }
    }
    r
}

/// "12d", "5h", "42m".
fn up_str(s: f64) -> SBuf<16> {
    let s = s as i64;
    if s >= 86400 {
        sf!(16, "{}d", s / 86400)
    } else if s >= 3600 {
        sf!(16, "{}h", s / 3600)
    } else {
        sf!(16, "{}m", s / 60)
    }
}

/// The state column: (text, warn).
fn state_short(h: &FHost, sibling_live: bool) -> (SBuf<16>, bool) {
    if h.is_disconnected() {
        return (sf!(16, "disc"), false);
    }
    if !h.is_live() && sibling_live {
        return (sf!(16, "other"), false);
    }
    match h.state {
        HostState::Live if h.have && h.live_seen => {
            let age = sys::mono_ns().saturating_sub(h.last_frame_ns) / 1_000_000_000;
            if age > 2 * h.interval_s as u64 {
                (sf!(16, "{age}s"), true)
            } else if let Some((_, short)) = super::health_alert(h) {
                (sf!(16, "{short}"), true)
            } else {
                (sf!(16, "live"), false)
            }
        }
        HostState::Live | HostState::Connecting => (sf!(16, "conn"), false),
        HostState::AuthFailed => (sf!(16, "auth"), true),
        HostState::Version(_) => (sf!(16, "vers"), true),
        HostState::Down => (sf!(16, "down"), true),
        HostState::Disconnected => (sf!(16, "disc"), false),
        HostState::Idle => (sf!(16, "idle"), false),
    }
}

/// Which columns fit in `w`: (column, x, width) for the given ones (in
/// priority order after the host), the host column taking what is left
/// up to `host_want`; then the room left over (for a graph).
fn fit<C: Copy + PartialEq>(w: usize, host_want: usize, order: &[C], all: &[C], width: impl Fn(C) -> usize, host: C) -> (Vec<(C, usize, usize)>, usize) {
    let host_min = host_want.min(10);
    let mut used = host_min;
    let mut on: Vec<C> = Vec::new();
    for &c in order {
        if used + 1 + width(c) <= w {
            used += 1 + width(c);
            on.push(c);
        }
    }
    let host_w = (host_min + w.saturating_sub(used)).min(host_want).min(w);
    let mut out = vec![(host, 0, host_w)];
    let mut x = host_w;
    for &c in all {
        if c != host && on.contains(&c) {
            out.push((c, x + 1, width(c)));
            x += 1 + width(c);
        }
    }
    (out, w.saturating_sub(x))
}

/// A heading: right-aligned (but the host's), with ▼ or ▲ on the sorted
/// column; clickable.
#[allow(clippy::too_many_arguments)]
fn heading(cx: &Ctx, s: &mut Screen, y: usize, x: usize, cw: usize, title: &str, sorted: Option<bool>, left: bool, i: usize, hits: &mut Option<&mut Hits>) {
    let t = match sorted {
        Some(rev) => sf!(24, "{title}{}", if rev { "▲" } else { "▼" }),
        None => sf!(24, "{title}"),
    };
    let tl = ulen(&t).min(cw);
    let tx = if left { x } else { x + cw - tl };
    let st = if sorted.is_some() { cx.hi_st() } else { Style::DIM };
    s.text(tx, y, &t, st, tl);
    if let Some(ht) = hits.as_deref_mut() {
        ht.add(x, y, cw, 1, Act::FleetSort(i as u8));
    }
}

/// `txt` right-aligned in the cell. A value too wide for it shows as "###":
/// its first digits alone would read as another, smaller value.
fn value_cell(s: &mut Screen, x: usize, y: usize, cw: usize, txt: &str, st: Style) {
    let tl = ulen(txt);
    if tl > cw {
        return s.repeat(x, y, '#', cw, st);
    }
    s.text(x + cw - tl, y, txt, st, tl);
}

/// Desired width of a host's name column including any tree prefix, copy mark,
/// or multi-boot badge.
fn host_cell_want(h: &FHost, meta: GroupMeta, privacy: u8) -> usize {
    use super::super::hostsview::ClusterPos;
    let base = ulen(&h.label(privacy));
    let prefix = if meta.vis_pos != ClusterPos::None { 2 } else { 0 };
    let copy_w = if h.copy_shown() { 7 } else { 0 };
    let badge_w = if !h.copy_shown() && meta.group_len >= 2 && (meta.vis_pos == ClusterPos::First || meta.vis_pos == ClusterPos::None) {
        if privacy == 0 && !h.machine.is_empty() {
            // " [machine · N OS]"
            ulen(&h.machine) + 10
        } else {
            // " [multi-boot · N OS]"
            20
        }
    } else {
        0
    };
    base + prefix + copy_w.max(badge_w)
}

/// A host's name cell: a state dot (an arrow on the host picked with the
/// arrow keys), its number (1-9), optional multi-boot tree connector, its name,
/// and optional `(copy)` or multi-boot badge.
#[allow(clippy::too_many_arguments)]
fn host_cell(cx: &Ctx, s: &mut Screen, y: usize, cw: usize, h: &FHost, sibling_live: bool, picked: bool, meta: GroupMeta, top_visible: bool) {
    use super::super::hostsview::{ClusterPos, cluster_badge};
    let (_, warn) = state_short(h, sibling_live);
    let live = h.state == HostState::Live && h.have && h.live_seen && !warn;
    let dot = if live {
        cx.pct_style(Some(0.0))
    } else if warn {
        cx.warn_st()
    } else {
        cx.inactive()
    };
    s.text(0, y, if picked { "▶" } else { "●" }, dot, cw);
    let num = SUPERSCRIPT.get(h.idx).copied().unwrap_or(" ");
    s.text(1, y, num, cx.hi_st(), cw.saturating_sub(1));
    let (glyph, prefix_w) = match meta.vis_pos {
        ClusterPos::None => ("", 0),
        ClusterPos::First => {
            if cw >= 12 {
                ("┌ ", 2)
            } else {
                ("┌", 1)
            }
        }
        ClusterPos::Mid => {
            if cw >= 12 {
                ("├ ", 2)
            } else {
                ("├", 1)
            }
        }
        ClusterPos::Last => {
            if cw >= 12 {
                ("└ ", 2)
            } else {
                ("└", 1)
            }
        }
    };
    if prefix_w > 0 && cw > 2 {
        s.text(2, y, glyph, st_(cx.th.net_box), cw.saturating_sub(2));
    }
    let name_x = 2 + prefix_w;
    let name = h.label(cx.privacy);
    let name_room = cw.saturating_sub(name_x);
    let nw = s.text(name_x, y, &name, if picked { cx.hi_st() } else { cx.title_st() }, name_room);
    let x = name_x + nw;
    if h.copy_shown() && x + 7 <= cw {
        s.text(x, y, " (copy)", cx.gtext(), cw - x);
    } else if meta.group_len >= 2 {
        let show_badge = match meta.vis_pos {
            ClusterPos::None | ClusterPos::First => true,
            ClusterPos::Mid | ClusterPos::Last => top_visible,
        };
        if show_badge && let Some(badge) = cluster_badge(cx.privacy, &h.machine, meta.group_len, cw.saturating_sub(x)) {
            s.text(x, y, &badge, cx.gtext(), cw.saturating_sub(x));
        }
    }
}

fn spark_span_ms(h: &FHost, sw: usize, symbol_cols: usize) -> Option<u64> {
    if sw == 0 || symbol_cols == 0 {
        return None;
    }
    if h.copy_shown() {
        let plotted = (sw * symbol_cols).min(h.h_cpu.len());
        return (plotted > 0).then(|| (plotted as u64).saturating_mul(60_000));
    }
    h.have.then(|| (sw * symbol_cols) as u64 * h.live_interval_ms())
}

fn table_spark_span_ms(f: &Fleet, order: &[usize], sw: usize, symbol_cols: usize) -> Option<u64> {
    let mut same: Option<u64> = None;
    for &hi in order {
        let Some(ms) = spark_span_ms(&f.hosts[hi], sw, symbol_cols) else { continue };
        match same {
            None => same = Some(ms),
            Some(prev) if prev == ms => {}
            Some(_) => return None,
        }
    }
    same
}

/// The table: a heading, one line per host, optional offline strip, the footer.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_table(
    f: &mut Fleet,
    cx: &Ctx,
    s: &mut Screen,
    status: &str,
    mut hits: Option<&mut Hits>,
    hover: Option<GraphHover>,
    mut graphs: Option<&mut GraphZones>,
    order: &[usize],
    folded: &[usize],
) {
    let (w, hh) = (s.w, view_h(s));
    if w < 8 || hh == 0 {
        return;
    }
    let footer = hh >= 3;
    let head = hh >= 2;
    let has_strip = !folded.is_empty() && hh >= 5;
    let y0 = usize::from(head);
    let room = hh - y0 - usize::from(footer) - usize::from(has_strip);
    let metas = super::group_meta(f, order);
    let has_group = metas.iter().any(|m| m.group_len >= 2);
    let host_cap = if has_group { 34 } else { 28 };
    let host_want = order.iter().enumerate().map(|(slot, &i)| host_cell_want(&f.hosts[i], metas[slot], cx.privacy)).max().unwrap_or(4).clamp(4, host_cap) + 3;
    let (cols, spare) = fit(w, host_want, &Col::PRIORITY, &Col::ALL, Col::width, Col::Host);
    // the rest: each host's CPU history
    let spark = (spare >= 13).then(|| (w - spare + 1, (spare - 1).min(60)));
    if head {
        for &(c, x, cw) in &cols {
            let i = Col::ALL.iter().position(|&k| k == c).unwrap_or(0);
            heading(cx, s, 0, x, cw, c.title(), (f.sort == Some(c)).then_some(f.sort_rev), c == Col::Host, i, &mut hits);
        }
        if let Some((x, sw)) = spark {
            if let Some(ms) = table_spark_span_ms(f, order, sw, cx.o.graph_symbol.cols()) {
                let lbl = sf!(32, "cpu history ({})", crate::tui::live_span_str(ms));
                let hdr = if ulen(&lbl) <= sw { &*lbl } else { "cpu history" };
                s.text(x, 0, hdr, Style::DIM, sw);
            } else {
                s.text(x, 0, "cpu history", Style::DIM, sw);
            }
        }
    }
    f.shown.clear();
    f.shown.extend_from_slice(order);
    let first = f.tscroll.layout(order.len(), room);
    let shown = room.min(order.len() - first);
    if order.is_empty() && room > 0 {
        let m = if f.filter.is_empty() { sf!(64, "no hosts") } else { sf!(64, "no host matches \"{}\"", f.filter) };
        s.text(0, y0, &m, Style::DIM, w);
    }
    for (k, &hi) in order[first..first + shown].iter().enumerate() {
        let y = y0 + k;
        let h = &f.hosts[hi];
        let meta = metas[first + k];
        let sibling_live = !h.is_live() && f.sibling_online(hi).is_some();
        let r = row_v_in(f, hi, h);
        for &(c, x, cw) in &cols {
            let (txt, st): (SBuf<24>, Style) = match c {
                Col::Host => {
                    host_cell(cx, s, y, cw, h, sibling_live, f.cursor == Some(h.idx), meta, k == 0);
                    continue;
                }
                Col::State => {
                    let (t, warn) = state_short(h, sibling_live);
                    (sf!(24, "{t}"), if warn { cx.warn_st() } else { cx.gtext() })
                }
                Col::Cpu => (pct(r.cpu), cx.pct_style(r.cpu)),
                Col::Mem => (pct(r.mem), cx.pct_style(r.mem)),
                Col::Gpu => (pct(r.gpu), cx.pct_style(r.gpu)),
                Col::Power => match r.watts {
                    Some(v) if r.watts_gpu_only => (sf!(24, "GPU {}", super::super::watts_str(v)), cx.gtext()),
                    Some(v) => (sf!(24, "{}", watts_est_str(v, r.watts_est)), Style::PLAIN),
                    None => (sf!(24, "-"), Style::DIM),
                },
                Col::Load => (r.load.map_or(sf!(24, "-"), |l| if l >= 100.0 { sf!(24, "{l:.0}") } else { sf!(24, "{l:.1}") }), Style::PLAIN),
                Col::Up => (r.up.map_or(sf!(24, "-"), |u| sf!(24, "{}", up_str(u))), cx.gtext()),
            };
            value_cell(s, x, y, cw, &txt, st);
        }
        // a host that does not answer: the history of the collector's copy
        if let Some((x, sw)) = spark
            && (h.have || h.copy_shown())
        {
            let g = cx.reg(Rect { x, y, w: sw, h: 1 });
            g.graph_at(
                s,
                0,
                0,
                sw,
                1,
                &h.h_cpu,
                graph::Opts { top: 100.0, color: ColorBy::Value, grad: cx.th.cpu, baseline: Some(cx.th.inactive_fg), ..graph::Opts::default() },
            );
            let kind = GraphKind::FleetTableCpu(h.idx);
            if let Some(gz) = graphs.as_deref_mut() {
                gz.add(x, y, sw, 1, kind);
            }
            if let Some(hcol) = hover.and_then(|hv| hv.col_for(kind, sw)) {
                graph::draw_crosshair(s, x, y, 1, hcol, cx.th.hi_fg, cx.o.graph_symbol);
                if head {
                    let (last_t, iv_ms) = h.hover_time_anchor();
                    let host_lbl = h.label(cx.privacy);
                    btop::hover::draw_fleet_table_hover(cx, s, x, w.saturating_sub(x), sw, hcol, &host_lbl, last_t, iv_ms, &h.h_cpu);
                }
            }
        }
        if let Some(ht) = hits.as_deref_mut() {
            ht.add(0, y, w, 1, Act::Host(h.idx));
        }
    }
    if has_strip {
        let sy = if footer { hh - 2 } else { hh - 1 };
        super::draw_offline_strip(f, folded, cx, s, sy, hits.as_deref_mut());
    }
    if footer {
        let fy = hh - 1;
        let (ab, bb) = more_counts(first, shown, order.len());
        let more = [Hint::act(&ab, Act::Nav(Nav::PageUp)), Hint::act(&bb, Act::Nav(Nav::PageDown))];
        if let Some(fl) = filter_hint(f) {
            let segs = [Hint::new(&fl).styled(cx.hi_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 1, hits);
        } else if !status.is_empty() {
            let segs = [Hint::new(status).styled(cx.warn_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 1, hits);
        } else {
            let sb = sort_hint(f);
            let hb = count_hint(f, order.len());
            // past the fleet's MAX_HOSTS: counted, never shown
            let mb = if f.extra > 0 { sf!(32, "+{} not shown", f.extra) } else { sf!(32, "") };
            let lb = if f.layout == Layout::Auto { "v cards" } else { "v auto" };
            let cb = if f.cursor.is_some() { "Enter opens" } else { "↑↓ pick a host" };
            let off_n = f.offline_count();
            let ob = if !folded.is_empty() {
                sf!(24, "o offline ({})", folded.len())
            } else if f.show_offline && off_n > 0 {
                sf!(24, "o hide offline")
            } else {
                sf!(24, "")
            };
            let segs = [
                Hint::new("q quits"),
                Hint::new(if f.filter.is_empty() { "" } else { &hb }).styled(cx.hi_st()),
                Hint::act("f host view", Act::Key(b'f')),
                Hint::act("e periods", Act::Key(b'e')),
                Hint::act(lb, Act::Key(b'v')),
                Hint::act(&ob, Act::Key(b'o')),
                Hint::act("H hosts", Act::Key(b'H')),
                Hint::act("/ filter", Act::Key(b'/')),
                Hint::new(cb),
                Hint::new(if f.filter.is_empty() { &hb } else { "" }),
                Hint::new(&mb),
                Hint::new(&sb),
                more[0],
                more[1],
            ];
            super::super::input::hint_line(s, fy, w, &segs, segs.len() - 2, hits);
        }
    }
}

/// Rows for the table or the period view (`State::draw_view` already
/// left the phone's touch dock out of the screen it draws on).
pub(super) fn view_h(s: &Screen) -> usize {
    s.h
}

fn pct(v: Option<f64>) -> SBuf<24> {
    v.map_or(sf!(24, "-"), |p| sf!(24, "{p:.0}%"))
}

/// "▲ 3 more", "▼ 12 more" (empty when there is nothing that way).
fn more_counts(first: usize, shown: usize, n: usize) -> (SBuf<24>, SBuf<24>) {
    let below = n.saturating_sub(first + shown);
    (if first > 0 { sf!(24, "▲ {first} more") } else { sf!(24, "") }, if below > 0 { sf!(24, "▼ {below} more") } else { sf!(24, "") })
}

/// The footer while typing a filter, or while one is set.
pub(super) fn filter_hint(f: &Fleet) -> Option<SBuf<96>> {
    if f.filter_edit { Some(sf!(96, "/{}▏ Enter keeps · Esc clears", f.filter)) } else { None }
}

/// "12 hosts", or "3 of 12 hosts · /gpu" with a filter.
pub(super) fn count_hint(f: &Fleet, shown: usize) -> SBuf<64> {
    let all = f.hosts.iter().filter(|h| !h.dup).count();
    if f.filter.is_empty() { sf!(64, "{all} hosts") } else { sf!(64, "{shown} of {all} hosts · /{}", f.filter) }
}

/// "sort cpu▼ (n c m w g < >)".
pub(super) fn sort_hint(f: &Fleet) -> SBuf<64> {
    let by = match f.sort {
        Some(c) => sf!(24, "{}{}", c.title(), if f.sort_rev { "▲" } else { "▼" }),
        None => sf!(24, "as listed"),
    };
    sf!(64, "sort {by} (n c m w g < >)")
}

// ------------------------------------------------------------- the period view

/// One host's values over the period.
#[derive(Clone, Default, Debug)]
pub(super) struct PRow {
    pub kwh: Option<f64>,
    pub watts: Option<f64>,
    pub watts_est: bool,
    pub gpu_only: bool,
    pub cost: Option<f64>,
    pub cur: String,
    pub hours: Option<f64>,
}

fn prow(h: &FHost, start: i64) -> PRow {
    let mut r = PRow { cur: h.info.get("currency").unwrap_or("$").to_string(), watts_est: h.info.get("power_method") == Some("model"), ..PRow::default() };
    if let Some(e) = h.energy.filter(|e| e.start == start) {
        r.kwh = (e.covered_s > 0.0).then_some(e.wh / 1000.0);
        r.hours = (e.covered_s > 0.0).then_some(e.covered_s / 3600.0);
        r.watts = (e.covered_s > 0.0).then(|| e.wh * 3600.0 / e.covered_s);
        r.gpu_only = e.gpu_only;
        if e.gpu_only {
            r.watts_est = false;
            r.cost = None;
        } else {
            r.watts_est |= e.estimated;
            r.cost = r.kwh.and_then(|k| h.info.num("price_per_kwh").map(|p| k * p));
        }
    }
    r
}

fn gpu_kwh_str(k: f64) -> SBuf<24> {
    if k < 10.0 {
        sf!(24, "GPU {k:.2}")
    } else if k < 100.0 {
        sf!(24, "GPU {k:.1}")
    } else {
        sf!(24, "GPU {k:.0}")
    }
}

fn kwh_str(k: f64) -> SBuf<24> {
    if k < 1.0 {
        sf!(24, "{k:.3}")
    } else if k < 10.0 {
        sf!(24, "{k:.2}")
    } else if k < 100.0 {
        sf!(24, "{k:.1}")
    } else {
        sf!(24, "{k:.0}")
    }
}

fn cur_str(cur: &str, v: f64) -> SBuf<24> {
    if v >= 100.0 { sf!(24, "{cur}{v:.0}") } else { sf!(24, "{cur}{v:.2}") }
}

/// One displayed row in the Fleet period view (`e`): either a configured host
/// or a physical-machine subtotal row immediately following a multi-boot group
/// with `>= 2` visible hosts.
pub(super) enum PeriodItem {
    Host { hi: usize, row: PRow, meta: GroupMeta },
    Rollup { machine: String, group_ord: usize, member_count: usize, row: PRow, mixed_cur: bool, pending: u8 },
}

/// Compute the physical-machine energy/cost rollup across the visible OS
/// profiles of one multi-boot `machine` group.
///
/// - Whole-host energy (`kwh`), cost (`cost`), and covered time (`hours`) are
///   summed across non-`gpu_only` members (never mixing GPU-only board energy
///   into whole-host totals).
/// - Average watts (`watts`) is the time-weighted physical average
///   `total_kwh * 1000.0 / total_hours`, matching a single physical box running
///   mutually exclusive OSes over the period rather than summing each OS's
///   individual average draw.
/// - When every member with data is `gpu_only`, produces a GPU-only rollup
///   with `cost = None`.
/// - Returns `(rollup_row, mixed_currency)`.
pub(super) fn period_rollup(members: &[&PRow]) -> (PRow, bool) {
    let full: Vec<&PRow> = members.iter().copied().filter(|r| !r.gpu_only && r.kwh.is_some()).collect();
    if !full.is_empty() {
        let kwh: f64 = full.iter().filter_map(|r| r.kwh).sum();
        let hours: f64 = full.iter().filter_map(|r| r.hours).sum();
        let watts = (hours > 0.0).then(|| kwh * 1000.0 / hours);
        let watts_est = full.iter().any(|r| r.watts_est);
        let curs: Vec<&str> = full.iter().filter(|r| r.cost.is_some()).map(|r| r.cur.as_str()).collect();
        let one_cur = curs.windows(2).all(|p| p[0] == p[1]);
        let cost = if one_cur { full.iter().filter_map(|r| r.cost).reduce(|a, b| a + b) } else { None };
        let cur = curs.first().copied().unwrap_or("$").to_string();
        return (PRow { kwh: Some(kwh), watts, watts_est, gpu_only: false, cost, cur, hours: (hours > 0.0).then_some(hours) }, !one_cur);
    }
    let gpu: Vec<&PRow> = members.iter().copied().filter(|r| r.gpu_only && r.kwh.is_some()).collect();
    if !gpu.is_empty() {
        let kwh: f64 = gpu.iter().filter_map(|r| r.kwh).sum();
        let hours: f64 = gpu.iter().filter_map(|r| r.hours).sum();
        let watts = (hours > 0.0).then(|| kwh * 1000.0 / hours);
        return (PRow { kwh: Some(kwh), watts, watts_est: false, gpu_only: true, cost: None, cur: "$".into(), hours: (hours > 0.0).then_some(hours) }, false);
    }
    (PRow::default(), false)
}

/// Build the display rows for the Fleet period view (`e`), inserting a
/// physical-machine subtotal row right after each contiguous multi-boot group
/// with `>= 2` visible hosts.
pub(super) fn period_items(f: &Fleet, rows: &[(usize, PRow)]) -> Vec<PeriodItem> {
    use super::super::hostsview::ClusterPos;
    let porder_idx: Vec<usize> = rows.iter().map(|&(i, _)| i).collect();
    let metas = super::group_meta(f, &porder_idx);
    let mut items = Vec::with_capacity(rows.len());
    let mut group_ord = 0usize;
    let mut i = 0;
    while i < rows.len() {
        let run = metas[i].vis_len;
        if run >= 2 {
            group_ord += 1;
            let machine = f.hosts[rows[i].0].machine.clone();
            let mut member_rows: Vec<&PRow> = Vec::with_capacity(run);
            let mut pending = 0u8;
            for p in 0..run {
                let (hi, ref r) = rows[i + p];
                let mut meta = metas[i + p];
                // Keep the tree connector open (`├`) on the last OS row so the
                // subtotal row closes the cluster with `└`.
                meta.vis_pos = if p == 0 { ClusterPos::First } else { ClusterPos::Mid };
                member_rows.push(r);
                pending |= f.hosts[hi].pending;
                items.push(PeriodItem::Host { hi, row: r.clone(), meta });
            }
            let (rollup_row, mixed_cur) = period_rollup(&member_rows);
            items.push(PeriodItem::Rollup { machine, group_ord, member_count: run, row: rollup_row, mixed_cur, pending });
            i += run;
        } else {
            let (hi, ref r) = rows[i];
            items.push(PeriodItem::Host { hi, row: r.clone(), meta: metas[i] });
            i += 1;
        }
    }
    items
}

/// Compute the Fleet grand total row strictly from the actual host `rows`
/// (NEVER over `PeriodItem::Rollup` rows, guaranteeing zero double-counting).
///
/// Whole-host `kWh` and `cost` sum over all non-`gpu_only` host rows.
/// Fleet `avg W` sums standalone hosts' average watts plus each multi-boot
/// physical machine's time-weighted average watts (so two mutually-exclusive
/// OSes on one computer contribute one physical machine's power draw rather
/// than double-counting simultaneous watts).
///
/// Returns `(total_row, full_host_count, one_currency)`.
pub(super) fn fleet_period_total(f: &Fleet, rows: &[(usize, PRow)]) -> (PRow, usize, bool) {
    let full_entries: Vec<(usize, &PRow)> = rows.iter().filter(|(_, r)| !r.gpu_only).map(|(i, r)| (*i, r)).collect();
    let n_host = full_entries.len();
    let kwh = full_entries.iter().filter_map(|(_, r)| r.kwh).reduce(|a, b| a + b);
    let curs: Vec<&str> = full_entries.iter().filter(|(_, r)| r.cost.is_some()).map(|(_, r)| r.cur.as_str()).collect();
    let one_cur = curs.windows(2).all(|p| p[0] == p[1]);
    let cost = if one_cur { full_entries.iter().filter_map(|(_, r)| r.cost).reduce(|a, b| a + b) } else { None };
    let cur = curs.first().copied().unwrap_or("$").to_string();

    // Physical-machine average watts: group non-empty `machine` siblings so a
    // single multi-boot computer contributes its time-weighted average watts
    // (`sum_kwh * 1000 / sum_hours`) instead of summing OS averages.
    let mut watts_sum: Option<f64> = None;
    let mut add_w = |w: f64| {
        watts_sum = Some(watts_sum.unwrap_or(0.0) + w);
    };
    let mut by_machine: std::collections::HashMap<&str, Vec<&PRow>> = std::collections::HashMap::new();
    for &(hi, r) in &full_entries {
        let m = f.hosts[hi].machine.as_str();
        if m.is_empty() {
            if let Some(w) = r.watts {
                add_w(w);
            }
        } else {
            by_machine.entry(m).or_default().push(r);
        }
    }
    for members in by_machine.values() {
        if members.len() >= 2 {
            let (rollup, _) = period_rollup(members);
            if let Some(w) = rollup.watts {
                add_w(w);
            }
        } else if let Some(w) = members[0].watts {
            add_w(w);
        }
    }

    (PRow { kwh, watts: watts_sum, watts_est: false, gpu_only: false, cost, cur, hours: None }, n_host, one_cur)
}

/// Desired width of a multi-boot rollup row's label in the host column.
fn rollup_cell_want(machine: &str, group_ord: usize, member_count: usize, privacy: u8) -> usize {
    let label =
        if privacy == 0 && !machine.is_empty() { format!("Σ {machine} ({member_count} OS)") } else { format!("Σ machine {group_ord} ({member_count} OS)") };
    4 + ulen(&label)
}

/// Format a physical-machine rollup label that fits in `room`, never leaking
/// raw `machine` names when `privacy >= 1`.
fn rollup_label(privacy: u8, machine: &str, group_ord: usize, member_count: usize, room: usize) -> Option<String> {
    if room == 0 {
        return None;
    }
    let candidates: [Option<String>; 4] = if privacy == 0 && !machine.is_empty() {
        [Some(format!("Σ {machine} ({member_count} OS)")), Some(format!("Σ {machine}")), Some(format!("Σ {member_count} OS")), Some("Σ".into())]
    } else {
        [
            Some(format!("Σ machine {group_ord} ({member_count} OS)")),
            Some(format!("Σ machine {group_ord}")),
            Some(format!("Σ {member_count} OS")),
            Some("Σ".into()),
        ]
    };
    candidates.into_iter().flatten().find(|c| ulen(c) <= room)
}

/// The period view: a title with the period, a heading, a line per host (with
/// physical-machine rollup rows for multi-boot groups), the fleet's totals and
/// the footer.
pub(super) fn draw_period(f: &mut Fleet, cx: &Ctx, s: &mut Screen, status: &str, mut hits: Option<&mut Hits>) {
    let (w, hh) = (s.w, view_h(s));
    if w < 8 || hh == 0 {
        return;
    }
    let days = f.period_days();
    let now = sys::now();
    f.refresh_copies(Some(days));
    let rows = porder(f, cx.privacy, days, now);
    let items = period_items(f, &rows);
    let tx = super::super::view_title(s, "fleet", " · energy, cost · ", 0);
    s.text(tx, 0, &period_label(days), cx.hi_st(), w.saturating_sub(tx));
    let footer = hh >= 4;
    let head = hh >= 3;
    let total = hh >= 6 && rows.len() > 1;
    let y0 = 1 + usize::from(head);
    let room = hh.saturating_sub(y0 + usize::from(footer) + usize::from(total));
    let has_group = items.iter().any(|it| matches!(it, PeriodItem::Rollup { .. }) || matches!(it, PeriodItem::Host { meta, .. } if meta.group_len >= 2));
    let host_cap = if has_group { 34 } else { 28 };
    let host_want = items
        .iter()
        .map(|it| match it {
            PeriodItem::Host { hi, meta, .. } => host_cell_want(&f.hosts[*hi], *meta, cx.privacy),
            PeriodItem::Rollup { machine, group_ord, member_count, .. } => rollup_cell_want(machine, *group_ord, *member_count, cx.privacy),
        })
        .max()
        .unwrap_or(4)
        .clamp(4, host_cap)
        + 3;
    let (cols, _) = fit(w, host_want, &PCol::PRIORITY, &PCol::ALL, PCol::width, PCol::Host);
    if head {
        for &(c, x, cw) in &cols {
            let i = PCol::ALL.iter().position(|&k| k == c).unwrap_or(0);
            heading(cx, s, 1, x, cw, c.title(), (f.psort == Some(c)).then_some(f.psort_rev), c == PCol::Host, i, &mut hits);
        }
    }
    f.shown.clear();
    f.p_host_row.clear();
    for (row_idx, it) in items.iter().enumerate() {
        if let PeriodItem::Host { hi, .. } = it {
            f.shown.push(*hi);
            f.p_host_row.push(row_idx);
        }
    }
    let first = f.pscroll.layout(items.len(), room);
    let shown = room.min(items.len() - first);
    if rows.is_empty() && room > 0 {
        let m = if f.filter.is_empty() { sf!(64, "no hosts") } else { sf!(64, "no host matches \"{}\"", f.filter) };
        s.text(0, y0, &m, Style::DIM, w);
    }
    let cell = |s: &mut Screen, c: PCol, x: usize, y: usize, cw: usize, r: &PRow, pend: u8| {
        let wait = |bit: u8| if pend & bit != 0 { sf!(24, "…") } else { sf!(24, "-") };
        let (txt, st): (SBuf<24>, Style) = match c {
            PCol::Host => return,
            PCol::Kwh => match r.kwh {
                Some(k) if r.gpu_only => (gpu_kwh_str(k), cx.gtext()),
                Some(k) if r.watts_est => (sf!(24, "≈{}", kwh_str(k)), cx.warn_st()),
                Some(k) => (kwh_str(k), cx.warn_st()),
                None => (wait(PEND_ENERGY), cx.warn_st()),
            },
            PCol::Watts => match r.watts {
                Some(v) if r.gpu_only => (sf!(24, "GPU {}", super::super::watts_str(v)), cx.gtext()),
                Some(v) => (sf!(24, "{}", watts_est_str(v, r.watts_est)), Style::PLAIN),
                None => (wait(PEND_ENERGY), Style::PLAIN),
            },
            PCol::Hours => (r.hours.map_or(wait(PEND_ENERGY), |v| if v < 10.0 { sf!(24, "{v:.1}h") } else { sf!(24, "{v:.0}h") }), cx.gtext()),
            PCol::Cost => (
                r.cost.map_or(if r.kwh.is_some() { sf!(24, "-") } else { wait(PEND_ENERGY) }, |v| {
                    if r.watts_est { sf!(24, "≈{}", cur_str(&r.cur, v)) } else { cur_str(&r.cur, v) }
                }),
                Style::PLAIN,
            ),
        };
        let st = if &*txt == "-" || &*txt == "…" { Style::DIM } else { st };
        value_cell(s, x, y, cw, &txt, st);
    };
    for (k, item) in items[first..first + shown].iter().enumerate() {
        let y = y0 + k;
        match item {
            PeriodItem::Host { hi, row: r, meta } => {
                let h = &f.hosts[*hi];
                let sibling_live = !h.is_live() && f.sibling_online(*hi).is_some();
                for &(c, x, cw) in &cols {
                    if c == PCol::Host {
                        host_cell(cx, s, y, cw, h, sibling_live, f.cursor == Some(h.idx), *meta, k == 0);
                    } else {
                        cell(s, c, x, y, cw, r, h.pending);
                    }
                }
                if let Some(ht) = hits.as_deref_mut() {
                    ht.add(0, y, w, 1, Act::Host(h.idx));
                }
            }
            PeriodItem::Rollup { machine, group_ord, member_count, row: r, mixed_cur, pending } => {
                for &(c, x, cw) in &cols {
                    if c == PCol::Host {
                        let (glyph, prefix_w) = if cw >= 12 { ("└ ", 2) } else { ("└", 1) };
                        if cw > 2 {
                            s.text(2, y, glyph, st_(cx.th.net_box), cw.saturating_sub(2));
                        }
                        let lbl_x = 2 + prefix_w;
                        let lbl_room = cw.saturating_sub(lbl_x);
                        if let Some(lbl) = rollup_label(cx.privacy, machine, *group_ord, *member_count, lbl_room) {
                            s.text(lbl_x, y, &lbl, Style { bold: true, ..cx.gtext() }, lbl_room);
                        }
                    } else if c == PCol::Cost && *mixed_cur {
                        s.text(x + cw.saturating_sub(5), y, "mixed", Style::DIM, cw.min(5));
                    } else {
                        cell(s, c, x, y, cw, r, *pending);
                    }
                }
            }
        }
    }
    if total {
        let y = hh - 1 - usize::from(footer);
        let (t, n_host, one_cur) = fleet_period_total(f, &rows);
        for &(c, x, cw) in &cols {
            if c == PCol::Host {
                let l = if n_host < rows.len() { sf!(32, "Σ {n_host}/{} hosts", rows.len()) } else { sf!(32, "Σ {} hosts", rows.len()) };
                let l = if ulen(&l) <= cw { l } else { sf!(32, "Σ {n_host}") };
                s.text(0, y, &l, Style::BOLD, cw);
            } else if c == PCol::Cost && !one_cur {
                s.text(x + cw.saturating_sub(5), y, "mixed", Style::DIM, cw.min(5));
            } else if c != PCol::Hours {
                cell(s, c, x, y, cw, &t, 0);
            }
        }
    }
    if footer {
        let fy = hh - 1;
        let (ab, bb) = more_counts(first, shown, items.len());
        let more = [Hint::act(&ab, Act::Nav(Nav::PageUp)), Hint::act(&bb, Act::Nav(Nav::PageDown))];
        if let Some(fl) = filter_hint(f) {
            let segs = [Hint::new(&fl).styled(cx.hi_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 1, hits);
        } else if !status.is_empty() {
            let segs = [Hint::new(status).styled(cx.warn_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 1, hits);
        } else {
            let by = match f.psort {
                Some(c) => sf!(24, "{}{}", c.title(), if f.psort_rev { "▲" } else { "▼" }),
                None => sf!(24, "as listed"),
            };
            let sb = sf!(64, "sort {by} (n w c < >)");
            let hb = count_hint(f, rows.len());
            let segs = [
                Hint::act("e back", Act::Key(b'e')),
                Hint::new(if f.filter.is_empty() { "" } else { &hb }).styled(cx.hi_st()),
                Hint::new("q quits"),
                Hint::act("d period", Act::Key(b'd')),
                Hint::act("/ filter", Act::Key(b'/')),
                Hint::new(&sb),
                Hint::new(if f.filter.is_empty() { &hb } else { "" }),
                more[0],
                more[1],
            ];
            super::super::input::hint_line(s, fy, w, &segs, segs.len() - 2, hits);
        }
    }
}

// ------------------------------------------------------------- keys

impl Fleet {
    /// A key in the fleet's cards, table or period view; false when it is
    /// not one of theirs (the caller goes on with it).
    pub fn on_key(&mut self, k: u8) -> bool {
        if self.filter_edit {
            match k {
                3 => return false,
                8 | 127 => {
                    self.filter.pop();
                }
                b'\r' | b'\n' => self.filter_edit = false,
                0x1b => {
                    self.end_filter();
                }
                _ => {
                    if let Some(c) = self.typed.push(k).filter(|_| self.filter.len() < FILTER_MAX) {
                        self.filter.push(c);
                    }
                }
            }
            self.tscroll = Default::default();
            self.pscroll = Default::default();
            self.scroll = 0;
            return true;
        }
        match k {
            b'/' => {
                self.filter_edit = true;
                true
            }
            b'e' => {
                self.period_on = !self.period_on;
                true
            }
            b'd' if self.period_on => {
                self.pperiod = (self.pperiod + 1) % 3;
                self.pscroll = Default::default();
                true
            }
            b'v' if !self.period_on => {
                self.layout = match self.layout {
                    Layout::Auto if self.table_on => Layout::Cards,
                    Layout::Auto => Layout::Table,
                    _ => Layout::Auto,
                };
                true
            }
            b'o' if !self.period_on => {
                self.show_offline = !self.show_offline;
                self.scroll = 0;
                self.tscroll = Default::default();
                true
            }
            b'<' | b'>' => {
                let back = k == b'<';
                if self.period_on {
                    self.psort = step_col(self.psort, &PCol::ALL, back);
                    self.psort_rev = false;
                } else {
                    self.sort = step_col(self.sort, &Col::ALL, back);
                    self.sort_rev = false;
                }
                true
            }
            _ => {
                let i = if self.period_on { PCol::ALL.iter().position(|c| c.key() == Some(k)) } else { Col::ALL.iter().position(|c| c.key() == Some(k)) };
                match i {
                    Some(i) => self.sort_col(i as u8),
                    None => false,
                }
            }
        }
    }

    /// Stop typing the filter and drop it (Esc).
    pub fn end_filter(&mut self) -> bool {
        let had = self.filter_edit || !self.filter.is_empty();
        self.filter_edit = false;
        self.filter.clear();
        had
    }

    /// The arrow keys: move the cursor to the host that way, scrolling as
    /// needed; the first press puts it on the first host in view. Left and
    /// right work between cards side by side.
    pub fn move_cursor(&mut self, (dx, dy): (isize, isize)) -> bool {
        let n = self.shown.len();
        if n == 0 {
            return false;
        }
        let list = self.period_on || self.table_on;
        let (cols, first, rows_on) = if list {
            let sc = if self.period_on { &self.pscroll } else { &self.tscroll };
            (1, sc.shown_first(), sc.room())
        } else {
            (self.grid.cols.max(1), self.scroll, self.grid.vis)
        };
        if list && dx != 0 {
            return false;
        }
        let row_of = |p: usize| -> usize { if self.period_on { self.p_host_row.get(p).copied().unwrap_or(p) } else { p / cols } };
        let in_view = |p: usize| (first..first + rows_on.max(1)).contains(&row_of(p));
        let at = self.cursor.and_then(|c| self.shown.iter().position(|&i| i == c));
        let to = match at.filter(|&p| in_view(p)) {
            None => {
                if self.period_on {
                    (0..n).find(|&p| row_of(p) >= first).unwrap_or(n - 1)
                } else {
                    (first * cols).min(n - 1)
                }
            }
            Some(p) => {
                let d = dx + dy * cols as isize;
                match p.checked_add_signed(d) {
                    Some(q) if q < n => q,
                    // down from above a last row that is not full
                    Some(_) if dy > 0 && p / cols < (n - 1) / cols => n - 1,
                    _ => return false,
                }
            }
        };
        self.cursor = Some(self.shown[to]);
        let row = row_of(to);
        let top = if row < first {
            row
        } else if row >= first + rows_on.max(1) {
            row + 1 - rows_on.max(1)
        } else {
            first
        };
        if self.period_on {
            self.pscroll.first = top;
        } else if self.table_on {
            self.tscroll.first = top;
        } else {
            self.scroll = top;
        }
        true
    }

    /// Enter: the host to open, the cursor's or the only one shown.
    pub fn picked(&self) -> Option<usize> {
        match self.shown[..] {
            [only] => Some(only),
            _ => self.cursor.filter(|c| self.shown.contains(c)),
        }
    }

    /// Esc: drop the cursor.
    pub fn drop_cursor(&mut self) -> bool {
        self.cursor.take().is_some()
    }

    /// Sort by column `i` of the view shown; the same column again turns
    /// the order around.
    pub fn sort_col(&mut self, i: u8) -> bool {
        let i = i as usize;
        if self.period_on {
            let Some(&c) = PCol::ALL.get(i) else { return false };
            if self.psort == Some(c) {
                self.psort_rev = !self.psort_rev;
            } else {
                self.psort = Some(c);
                self.psort_rev = false;
            }
        } else {
            let Some(&c) = Col::ALL.get(i) else { return false };
            if self.sort == Some(c) {
                self.sort_rev = !self.sort_rev;
            } else {
                self.sort = Some(c);
                self.sort_rev = false;
            }
        }
        true
    }

    /// Scroll the cards (by rows), the table or the period view.
    pub fn nav(&mut self, n: Nav) -> bool {
        if self.period_on {
            return self.pscroll.nav(n);
        }
        if self.table_on {
            return self.tscroll.nav(n);
        }
        let g = self.grid;
        if !g.scrolls() {
            return false;
        }
        let step = match n {
            Nav::Up | Nav::Down => 1,
            Nav::PageUp | Nav::PageDown => g.vis.max(2) - 1,
            Nav::Home | Nav::End => g.rows,
        };
        let old = self.scroll;
        self.scroll = match n {
            Nav::Up | Nav::PageUp | Nav::Home => self.scroll.saturating_sub(step),
            Nav::Down | Nav::PageDown | Nav::End => (self.scroll + step).min(g.max_first()),
        };
        self.scroll != old
    }

    /// The rows a drag moves by one step: a card row, or a line.
    pub fn drag_row_h(&self) -> usize {
        if self.period_on || self.table_on { 1 } else { self.grid.row_h(0).max(1) }
    }

    /// The layout picked, for the help.
    pub fn layout_name(&self) -> &'static str {
        self.layout.name()
    }
}

/// The next (or previous) column to sort by, through "as listed" (None).
fn step_col<C: Copy + PartialEq>(cur: Option<C>, all: &[C], back: bool) -> Option<C> {
    let n = all.len() + 1;
    let i = cur.and_then(|c| all.iter().position(|&x| x == c)).map_or(0, |i| i + 1);
    let j = if back { (i + n - 1) % n } else { (i + 1) % n };
    (j > 0).then(|| all[j - 1])
}

// ------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet(n: usize) -> Fleet {
        let list: Vec<CfgHost> = (0..n).map(|i| CfgHost { name: format!("h{i:02}"), addr: "/nonexistent".into(), ..Default::default() }).collect();
        Fleet::new(&list)
    }

    /// A live host with these CPU, memory and power values.
    fn live(f: &mut Fleet, i: usize, name: &str, cpu: f64, mem_pct: f64, watts: Option<f64>) {
        let h = &mut f.hosts[i];
        let names = ["cpu", "mem.total", "mem.used", "p.pkg", "load1"];
        h.dir.set_all(names.iter().map(|&n| (n, 1)));
        h.dir.vals = vec![cpu as i64, 1000, (mem_pct * 10.0) as i64, watts.map_or(crate::codec::MISSING, |w| w as i64), 2];
        h.info.set(format!("host={name}\nboot={}\n", sys::now() - 3 * 86400).as_bytes());
        h.have = true;
        h.live_seen = true;
        h.state = HostState::Live;
        h.last_frame_ns = sys::mono_ns();
    }

    fn names(f: &Fleet, o: &[usize]) -> Vec<String> {
        o.iter().map(|&i| f.hosts[i].label(0).into_owned()).collect()
    }

    fn line(s: &Screen, y: usize) -> String {
        s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect()
    }

    fn all(s: &Screen) -> String {
        (0..s.h).map(|y| line(s, y) + "\n").collect()
    }

    #[test]
    fn table_sorts_by_any_column_missing_values_last_and_turns_around() {
        let mut f = fleet(5);
        live(&mut f, 0, "alpha", 10.0, 50.0, Some(40.0));
        live(&mut f, 1, "Bravo", 90.0, 20.0, None);
        live(&mut f, 2, "charlie", 50.0, 80.0, Some(300.0));
        // 3: down, 4: never answered
        f.hosts[3].state = HostState::Down;
        f.hosts[3].info.set(b"host=delta\n");
        assert_eq!(names(&f, &order(&f, 0)), ["alpha", "Bravo", "charlie", "delta", "h04"], "as listed");
        assert!(f.on_key(b'c'));
        assert_eq!(names(&f, &order(&f, 0)), ["Bravo", "charlie", "alpha", "delta", "h04"], "busiest first, no value last");
        assert!(f.on_key(b'c'));
        assert_eq!(names(&f, &order(&f, 0)), ["alpha", "charlie", "Bravo", "delta", "h04"], "again: the other way, no value still last");
        f.on_key(b'w');
        assert_eq!(names(&f, &order(&f, 0))[..3], ["charlie", "alpha", "Bravo"]);
        f.on_key(b'm');
        assert_eq!(names(&f, &order(&f, 0))[..3], ["charlie", "alpha", "Bravo"]);
        f.on_key(b'n');
        assert_eq!(names(&f, &order(&f, 0)), ["alpha", "Bravo", "charlie", "delta", "h04"], "names A to Z, case ignored");
        f.on_key(b's');
        assert_eq!(names(&f, &order(&f, 0))[0], "delta", "trouble first");
        // < > step through every column and back to the hosts table's order
        f.sort = None;
        for c in Col::ALL {
            assert!(f.on_key(b'>'));
            assert_eq!(f.sort, Some(c));
        }
        f.on_key(b'>');
        assert_eq!(f.sort, None);
        f.on_key(b'<');
        assert_eq!(f.sort, Some(Col::Up));
        // a click on a heading sorts by it
        assert!(f.sort_col(Col::ALL.iter().position(|&c| c == Col::Gpu).unwrap() as u8));
        assert_eq!(f.sort, Some(Col::Gpu));
        assert!(!f.sort_col(99));
    }

    #[test]
    fn filter_by_name_typed_after_slash_esc_clears_and_privacy_hides_real_names() {
        let mut f = fleet(4);
        live(&mut f, 0, "gpu-box", 10.0, 50.0, None);
        live(&mut f, 1, "nas", 10.0, 50.0, None);
        live(&mut f, 2, "GPU-two", 10.0, 50.0, None);
        assert!(f.on_key(b'/'));
        for &k in b"gpux" {
            assert!(f.on_key(k));
        }
        assert!(order(&f, 0).is_empty());
        f.on_key(127);
        assert!(f.on_key(b'\r'));
        assert!(!f.filter_edit);
        // letters beyond ASCII too
        let kept = std::mem::take(&mut f.filter);
        "/Zü\r".bytes().for_each(|k| assert!(f.on_key(k)));
        assert_eq!(std::mem::replace(&mut f.filter, kept), "Zü");
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box", "GPU-two"]);
        // typed keys are the filter's while it is typed, not sort keys
        f.on_key(b'/');
        f.on_key(b'c');
        assert_eq!(f.sort, None);
        assert_eq!(f.filter, "gpuc");
        assert!(f.end_filter());
        assert!(f.filter.is_empty() && !f.filter_edit);
        assert_eq!(order(&f, 0).len(), 4);
        // at privacy 1 only the masked names match
        f.filter = "gpu".into();
        assert!(order(&f, 1).is_empty());
        f.filter = "host 2".into();
        assert_eq!(order(&f, 1), [1]);
        // the hosts table's name matches too (before the daemon's comes)
        f.filter = "h03".into();
        assert_eq!(order(&f, 0), [3]);
    }

    #[test]
    fn auto_switches_to_the_table_when_the_cards_do_not_fit_v_forces_either() {
        // a few hosts fit as cards; forty do not
        assert!(!use_table(Layout::Auto, 120, 40, 4));
        assert!(use_table(Layout::Auto, 120, 40, 40));
        assert!(use_table(Layout::Auto, 40, 12, 4));
        assert!(!use_table(Layout::Cards, 40, 12, 40));
        assert!(use_table(Layout::Table, 300, 80, 1));
        assert!(use_table(Layout::Auto, 120, 40, 0), "nothing matches: the table says so");
        // mobile phone viewports keep scrolling Cards for modest fleets and still switch to Table when huge
        assert!(!use_table(Layout::Auto, 44, 39, 4));
        assert!(!use_table(Layout::Auto, 44, 39, 6));
        assert!(use_table(Layout::Auto, 44, 39, 30));
        let mut f = fleet(40);
        for i in 0..40 {
            live(&mut f, i, &format!("host-{i:02}"), i as f64, 30.0, Some(50.0));
        }
        let mut s = Screen::default();
        s.resize(120, 40);
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(f.table_on);
        assert!(line(&s, 0).contains("host") && line(&s, 0).contains("cpu"), "{}", all(&s));
        // v: the cards (they scroll), v again: back to choosing by size
        assert!(f.on_key(b'v'));
        assert_eq!(f.layout, Layout::Cards);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(!f.table_on && f.grid.scrolls());
        f.on_key(b'v');
        assert_eq!(f.layout, Layout::Auto);
        // a filter that leaves few hosts: cards again
        f.filter = "host-0".into();
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(!f.table_on, "{}", all(&s));
    }

    #[test]
    fn table_lines_sorted_clickable_scrolled_and_inside_the_screen_at_every_size() {
        let mut f = fleet(60);
        for i in 0..60 {
            if i % 7 == 3 {
                f.hosts[i].state = HostState::Down;
                continue;
            }
            live(&mut f, i, &format!("host-{i:02}"), (i * 13 % 100) as f64, 40.0, Some(20.0 + i as f64));
        }
        f.layout = Layout::Table;
        f.on_key(b'c');
        let mut s = Screen::default();
        for (w, h) in [(40, 12), (60, 20), (80, 24), (120, 40), (200, 60), (300, 80), (8, 1), (20, 2), (30, 3), (12, 5)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            let mut hits = Hits::default();
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", Some(&mut hits), None, None);
            assert_eq!(s.clipped, 0, "{w}x{h}");
            if h >= 3 && w >= 40 {
                let txt = all(&s);
                assert!(line(&s, 0).contains("cpu▼"), "{w}x{h}\n{txt}");
                // the busiest host first: host-23 has 99%
                assert!(line(&s, 1).contains("host-23") && line(&s, 1).contains("99%"), "{w}x{h}\n{txt}");
                // (a phone-sized screen leaves the touch dock 3 rows)
                let vh = view_h(&s);
                assert_eq!(vh - 2 < 60, line(&s, vh - 1).contains("▼ ") && line(&s, vh - 1).contains("more"), "{w}x{h}\n{txt}");
                assert_eq!(hits.at(3, 1), Some(Act::Host(23)));
                assert_eq!(hits.at(1, 0), Some(Act::FleetSort(0)));
            }
            if w >= 300 {
                assert!(line(&s, 0).contains("cpu history") && line(&s, 0).contains("up"), "{}", line(&s, 0));
            }
        }
        // scrolling to the end shows the last host and nothing below
        s.resize(80, 24);
        assert!(f.nav(Nav::End));
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(line(&s, 23).contains("▲") && !line(&s, 23).contains("▼"), "{}", all(&s));
        assert!(!f.nav(Nav::Down));
    }

    /// The local date of `t`.
    fn day(t: i64) -> (i32, u32, u32) {
        let tm = sys::local_tm(t);
        (tm.year, tm.mon, tm.mday)
    }

    /// Every hour of a year, DST changes included (run with TZ set to a
    /// zone that has them, e.g. America/New_York, or Australia/Lord_Howe,
    /// whose change is 30 minutes): the period starts at the local
    /// midnight of the right calendar day. Regression: the start was the
    /// clock time subtracted, an hour off on a change day (noon in New
    /// York on 2026-03-08 gave 23:00 the day before).
    #[test]
    fn period_start_is_the_local_midnight_through_dst_changes() {
        let base = sys::now();
        for h in 0..366 * 24 {
            for t in [base + h * 3600, base + h * 3600 + 1800] {
                for days in [1u16, 2, 7] {
                    let st = period_start(days, t);
                    let tm = sys::local_tm(st);
                    assert_eq!((tm.hour, tm.min, tm.sec), (0, 0, 0), "{days}d at {t}: starts {st}");
                    assert_ne!(day(st - 1), day(st), "{days}d at {t}");
                    // days - 1 whole days later (noon of that day): today
                    assert_eq!(day(st + (days as i64 - 1) * 86400 + 12 * 3600), day(t), "{days}d at {t}");
                }
            }
        }
    }

    #[test]
    fn period_start_is_local_midnight_days_back() {
        let now = sys::now();
        let t0 = period_start(1, now);
        assert!(t0 <= now && now - t0 < 86400 + 3600);
        let tm = sys::local_tm(t0);
        assert_eq!((tm.hour, tm.min, tm.sec), (0, 0, 0));
        let t7 = period_start(7, now);
        assert!((t0 - t7 - 6 * 86400).abs() <= 3600, "{t0} {t7}");
        assert_eq!(energy_step(86400), 900);
        assert_eq!(energy_step(30 * 86400), 1800);
        assert!(energy_step(3650 * 86400) as i64 * ENERGY_BUCKETS as i64 >= 3650 * 86400);
        assert_eq!(energy_step(0), 900);
    }

    /// A power query's answer as the daemon sends it: `p.pkg` at `w` watts
    /// in every bucket (each with `n` samples), and the tag.
    fn energy_answer(start: i64, step: u32, nb: usize, w: f64, n: i32) -> proto::RFrame {
        let bk = proto::Bucket { n, min: 0, avg: (w * 10.0) as i32, max: 0 };
        let series = vec![
            proto::RSeries::new("p.pkg", 10, vec![bk; nb]),
            proto::RSeries::new(format!("{TAG}{start}"), 1, vec![proto::Bucket { n: 0, min: 0, avg: 0, max: 0 }; nb]),
        ];
        proto::RFrame::new(start, step, nb as u32, "15m", series)
    }

    #[test]
    fn energy_at_the_wall_from_a_tagged_power_query() {
        let mut f = fleet(1);
        live(&mut f, 0, "box", 1.0, 1.0, Some(60.0));
        let h = &mut f.hosts[0];
        h.info.set(b"host=box\nbaseline_watts=30\npsu_efficiency=0.9\nprice_per_kwh=0.5\ncurrency=EUR\n");
        // 4 buckets of 15 min, full (900 samples a second apart): 1 hour of
        // (60 + 30) / 0.9 = 100 W
        let r = energy_answer(1000, 900, 4, 60.0, 900);
        assert_eq!(period_tag(&r), Some(1000));
        on_energy(h, &r, 1000);
        let e = h.energy.unwrap();
        assert!((e.wh - 100.0).abs() < 1e-6 && (e.covered_s - 3600.0).abs() < 1e-6, "{e:?}");
        let r = prow(h, 1000);
        assert!((r.kwh.unwrap() - 0.1).abs() < 1e-9);
        assert!((r.cost.unwrap() - 0.05).abs() < 1e-9);
        assert!((r.watts.unwrap() - 100.0).abs() < 1e-6);
        // another period's energy is not shown for this one
        assert!(prow(h, 2000).kwh.is_none());
        // half-covered buckets count half
        on_energy(h, &energy_answer(1000, 900, 4, 60.0, 450), 1000);
        assert!((h.energy.unwrap().wh - 50.0).abs() < 1e-6);
        // hours sampled every 300 s, before the interval became 1 s, count
        // whole, as the daemon says what each bucket covers
        let mut r = energy_answer(1000, 900, 4, 60.0, 3);
        r.series[0].secs = vec![900; 4];
        on_energy(h, &r, 1000);
        assert!((h.energy.unwrap().wh - 100.0).abs() < 1e-6);
        // the cards' history query carries no tag
        let mut plain = energy_answer(1000, 1, 4, 60.0, 1);
        plain.series.pop();
        assert_eq!(period_tag(&plain), None);
    }

    #[test]
    fn period_view_lines_totals_and_keys_at_every_size() {
        let mut f = fleet(30);
        let start = period_start(1, sys::now());
        for i in 0..30 {
            live(&mut f, i, &format!("host-{i:02}"), 5.0, 30.0, Some(50.0));
            let h = &mut f.hosts[i];
            h.info.set(format!("host=host-{i:02}\nprice_per_kwh=0.25\ncurrency=$\n").as_bytes());
            h.energy = Some(Energy { start, wh: 1000.0 * (i + 1) as f64, covered_s: 36000.0, estimated: false, gpu_only: false });
        }
        assert!(f.on_key(b'e'));
        assert!(f.period_on);
        f.on_key(b'w');
        let mut s = Screen::default();
        for (w, h) in [(40, 12), (80, 24), (120, 40), (200, 60), (300, 80), (8, 1), (20, 3), (30, 5)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
            assert_eq!(s.clipped, 0, "{w}x{h}");
            if h >= 6 && w >= 40 {
                let txt = all(&s);
                assert!(line(&s, 0).contains("today"), "{txt}");
                assert!(line(&s, 1).contains("kWh▼"), "{txt}");
                assert!(line(&s, 2).contains("host-29") && line(&s, 2).contains("30.0"), "the most energy first\n{txt}");
                // the fleet's total: 1+2+...+30 = 465 kWh, at 0.25 = $116
                assert!(line(&s, h - 2).contains("Σ 30 hosts") && line(&s, h - 2).contains("465"), "{txt}");
                if w >= 80 {
                    assert!(line(&s, h - 2).contains("$116") && line(&s, 2).contains("$7.50"), "{txt}");
                }
            }
        }
        // d: the next period (7 days): nothing for it yet
        assert!(f.on_key(b'd'));
        assert_eq!(f.period_days(), 7);
        s.resize(120, 40);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(line(&s, 0).contains("last 7 days") && !line(&s, 2).contains("30.0"), "{}", all(&s));
        f.on_key(b'd');
        f.on_key(b'd');
        assert_eq!(f.period_days(), 1, "1, 7, 30 and around");
        // e: back to the table or cards
        assert!(f.on_key(b'e'));
        assert!(!f.period_on);
    }

    /// TUI-4: every host opens from the keyboard, past the ninth too.
    #[test]
    fn the_cursor_reaches_every_host_in_cards_table_and_period_view() {
        let n = 30;
        let mut f = fleet(n);
        for i in 0..n {
            live(&mut f, i, &format!("host-{i:02}"), 5.0, 30.0, Some(50.0));
        }
        let mut s = Screen::default();
        s.resize(200, 20);
        for view in ["cards", "table", "period"] {
            (f.layout, f.period_on) = (if view == "cards" { Layout::Cards } else { Layout::Table }, view == "period");
            let frame = |f: &mut Fleet, s: &mut Screen| {
                s.clear();
                let mut hits = Hits::default();
                draw(f, &Ctx::DEFAULT, s, "", Some(&mut hits), None, None);
                (0..s.h).map(|y| line(s, y)).collect::<Vec<_>>().join("\n")
            };
            assert!(!frame(&mut f, &mut s).contains('▶'), "{view}: no cursor until an arrow is pressed");
            assert_eq!(f.picked(), None);
            let step = if view == "cards" { [(1, 0), (-1, 0)] } else { [(0, 1), (0, -1)] };
            for want in 0..n {
                assert!(f.move_cursor(step[0]), "{view} {want}");
                assert_eq!(f.picked(), Some(want), "{view}");
                let t = frame(&mut f, &mut s);
                // on screen, marked
                let row = t.lines().find(|l| l.contains('▶')).unwrap_or_else(|| panic!("{view} {want}\n{t}"));
                assert!(row.contains(&format!("host-{want:02}")), "{view} {want}\n{t}");
            }
            assert!(!f.move_cursor(step[0]), "{view}: the last host");
            for want in (0..n - 1).rev() {
                assert!(f.move_cursor(step[1]));
                frame(&mut f, &mut s);
                assert_eq!(f.picked(), Some(want), "{view}");
            }
            assert!(!f.move_cursor(step[1]));
            // scrolled away: the next arrow starts with what is in view
            assert!(f.nav(Nav::End));
            frame(&mut f, &mut s);
            assert!(f.move_cursor((0, 1)) && f.picked().is_some_and(|p| p > 0));
            assert!(f.drop_cursor() && !f.drop_cursor());
            f.nav(Nav::Home);
        }
        // a filter that leaves one host: Enter opens it
        f.filter = "host-17".into();
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(f.picked(), Some(17));
    }

    /// X-15: a value too wide for its column is never shown as its first
    /// digits.
    #[test]
    fn a_value_too_wide_for_its_column_shows_as_hashes() {
        let mut f = fleet(1);
        live(&mut f, 0, "box", 1234567.0, 30.0, Some(50.0));
        f.layout = Layout::Table;
        let mut s = Screen::default();
        s.resize(80, 6);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let t = line(&s, 1);
        assert!(t.contains(" ##### ") && !t.contains("123"), "{t}");
        assert!(t.contains("30%"), "{t}");
        f.period_on = true;
        f.hosts[0].info.set(b"host=box\nprice_per_kwh=9e9\ncurrency=CHF\n");
        f.hosts[0].energy = Some(Energy { start: period_start(1, sys::now()), wh: 5000.0, covered_s: 3600.0, estimated: false, gpu_only: false });
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let t = line(&s, 2);
        assert!(t.contains("#########") && !t.contains("CHF") && t.contains("5.00"), "{t}");
    }

    /// TUI-7: the zone is looked up when the info comes, and only for
    /// `--tz host`.
    #[test]
    fn a_hosts_zone_is_kept_from_its_info() {
        let mut f = fleet(1);
        let h = &mut f.hosts[0];
        h.on_info(b"host=box\ntz_offset=19800\n", true);
        assert_eq!(h.zone.as_ref().map(|z| z.offset_at(0)), Some(19800));
        h.on_info(b"host=box\ntz_offset=3600\n", true);
        assert_eq!(h.zone.as_ref().map(|z| z.offset_at(0)), Some(3600));
        h.on_info(b"host=box\n", true);
        assert!(h.zone.is_none());
        h.on_info(b"host=box\ntz_offset=3600\n", false);
        assert!(h.zone.is_none(), "every host in one zone: none looked up");
    }

    #[test]
    fn period_requests_ask_once_a_minute_and_at_once_for_another_period() {
        use std::io::Read;
        let mut f = fleet(1);
        live(&mut f, 0, "box", 5.0, 30.0, Some(50.0));
        let (a, mut srv) = crate::sys::LocalStream::pair().unwrap();
        srv.set_read_timeout(Some(std::time::Duration::from_millis(300))).unwrap();
        let h = &mut f.hosts[0];
        h.info.set(b"host=box\n");
        h.conn = Some(Conn::new(proto::Stream::Local(a)));
        f.open = true;
        let read = |srv: &mut crate::sys::LocalStream| {
            let mut got = Vec::new();
            let mut b = [0u8; 4096];
            while let Ok(n) = srv.read(&mut b) {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&b[..n]);
            }
            // the request types, in order
            let mut tys = Vec::new();
            let mut i = 0;
            while i + 5 <= got.len() {
                let len = u32::from_le_bytes(got[i..i + 4].try_into().unwrap()) as usize;
                tys.push(got[i + 4]);
                i += 4 + len;
            }
            tys
        };
        f.period_on = true;
        f.set_sub(Sub::Period);
        assert_eq!(read(&mut srv), [proto::req::QUERY]);
        assert_eq!(f.hosts[0].pending, PEND_ENERGY);
        f.set_sub(Sub::Period);
        assert!(read(&mut srv).is_empty(), "not again within the minute");
        f.on_key(b'd');
        f.set_sub(Sub::Period);
        assert_eq!(read(&mut srv), [proto::req::QUERY], "another period: at once");
        // the cards and table ask for nothing
        f.period_on = false;
        f.table_on = true;
        f.set_sub(Sub::Cards);
        assert!(read(&mut srv).is_empty());
    }

    #[test]
    fn table_cpu_history_header_shows_uniform_span_and_stays_crisp_when_mixed() {
        let mut f = fleet(2);
        live(&mut f, 0, "linux-1", 20.0, 30.0, Some(40.0));
        live(&mut f, 1, "linux-2", 50.0, 40.0, Some(60.0));
        f.hosts[0].info.set(b"host=linux-1\ninterval=1\n");
        f.hosts[1].info.set(b"host=linux-2\ninterval=1\n");
        f.layout = Layout::Table;

        let mut s = Screen::default();
        s.resize(160, 12);
        let mut gz = GraphZones::default();
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut gz));
        assert_eq!(s.clipped, 0);
        let tz0 = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetTableCpu(0)).expect("table sparkline");
        let want_braille = format!("cpu history ({})", crate::tui::live_span_str((tz0.w * 2) as u64 * 1000));
        assert!(line(&s, 0).contains(&want_braille), "uniform 1s braille expected {want_braille}:\n{}", line(&s, 0));

        // Block mode halves sample span.
        let blk_o = crate::tui::btheme::Opts { graph_symbol: graph::Symbol::Block, ..crate::tui::btheme::Opts::DEFAULT };
        let blk_cx = Ctx { o: &blk_o, ..Ctx::DEFAULT };
        s.clear();
        draw(&mut f, &blk_cx, &mut s, "", None, None, None);
        let want_blk = format!("cpu history ({})", crate::tui::live_span_str(tz0.w as u64 * 1000));
        assert!(line(&s, 0).contains(&want_blk), "uniform 1s block expected {want_blk}:\n{}", line(&s, 0));

        // Mixed intervals (1s + 2s) keep header crisp without a misleading single span.
        f.hosts[1].info.set(b"host=mac-2\ninterval=2\n");
        f.hosts[1].interval_s = 2;
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let mixed_hdr = line(&s, 0);
        assert!(mixed_hdr.contains("cpu history") && !mixed_hdr.contains("cpu history ("), "mixed intervals:\n{mixed_hdr}");

        // Hovering a table row sparkline cleanly replaces the header with the hover readout.
        f.hosts[1].info.set(b"host=linux-2\ninterval=1\n");
        f.hosts[1].interval_s = 1;
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetTableCpu(0), col: tz0.w - 1 }), None);
        assert_eq!(s.clipped, 0);
        let hover_hdr = line(&s, 0);
        assert!(hover_hdr.contains("┆ ") && hover_hdr.contains("linux-1") && !hover_hdr.contains("cpu history"), "table hover:\n{hover_hdr}");
    }

    /// Issue #311: GPU-only power is qualified in fleet cards, table and period
    /// view, and excluded from whole-host fleet Σ energy totals.
    #[test]
    fn gpu_only_power_is_qualified_and_excluded_from_host_totals() {
        let mut f = fleet(2);
        // Host 0: whole-host power (p.sys = 100 W)
        let h0 = &mut f.hosts[0];
        h0.dir.set_all([("cpu", 1), ("mem.total", 1), ("mem.used", 1), ("p.sys", 1)].into_iter());
        h0.dir.vals = vec![25, 16000, 8000, 100];
        h0.info.set(b"host=mac-mini\nprice_per_kwh=0.50\ncurrency=$\n");
        h0.have = true;
        h0.live_seen = true;
        h0.state = HostState::Live;
        h0.last_frame_ns = sys::mono_ns();

        // Host 1: GPU-only power (g0.pw = 133 W, no CPU/system rail)
        let h1 = &mut f.hosts[1];
        h1.dir.set_all([("cpu", 1), ("mem.total", 1), ("mem.used", 1), ("g0.u", 1), ("g0.pw", 1)].into_iter());
        h1.dir.vals = vec![40, 64000, 20000, 60, 133];
        h1.info.set(b"host=minipc\nos=windows\ngpu.g0=RTX 3090\nprice_per_kwh=0.50\ncurrency=$\n");
        h1.have = true;
        h1.live_seen = true;
        h1.state = HostState::Live;
        h1.last_frame_ns = sys::mono_ns();

        // 1. Cards: ↯GPU 133W (not bare ↯133W)
        f.layout = Layout::Cards;
        let mut s = Screen::default();
        s.resize(120, 24);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let cards = all(&s);
        assert!(cards.contains("↯100W") && cards.contains("↯GPU 133W"), "cards:\n{cards}");

        // 2. Table: GPU 133W (not bare 133W)
        f.layout = Layout::Table;
        s.resize(120, 10);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let tbl = all(&s);
        assert!(tbl.contains("GPU 133W") && tbl.contains("100W"), "table:\n{tbl}");

        // 3. Period energy_of: GPU-only buckets compute true GPU board Wh (no baseline inflation) and set gpu_only
        let start = period_start(1, sys::now());
        let mk_rf = |name: &str, watts: f64| {
            let mut r = energy_answer(start, 900, 4, watts, 900);
            r.series[0].name = name.into();
            r
        };
        let e_full = energy_of(&f.hosts[0].info, 1, &mk_rf("p.sys", 100.0), start);
        let e_gpu = energy_of(&f.hosts[1].info, 1, &mk_rf("g0.pw", 50.0), start);
        assert!(!e_full.gpu_only && (e_full.wh - 100.0).abs() < 1e-6, "{e_full:?}");
        assert!(e_gpu.gpu_only && (e_gpu.wh - 50.0).abs() < 1e-6, "GPU-only Wh should not add baseline/PSU: {e_gpu:?}");

        // GPU board power + battery discharge (no CPU/system rail): WallPlan::eval
        // picks GPU before battery fallback, so period energy must still be gpu_only.
        let mut r_gpu_batt = mk_rf("g0.pw", 50.0);
        let mut batt_s = mk_rf("batt.w", -30.0).series.remove(0);
        batt_s.name = "batt.w".into();
        r_gpu_batt.series.push(batt_s);
        let e_gpu_batt = energy_of(&f.hosts[1].info, 1, &r_gpu_batt, start);
        assert!(e_gpu_batt.gpu_only && (e_gpu_batt.wh - 50.0).abs() < 1e-6, "{e_gpu_batt:?}");

        f.hosts[0].energy = Some(e_full);
        f.hosts[1].energy = Some(e_gpu);
        f.period_on = true;
        s.resize(100, 10);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let per = all(&s);
        // GPU-only row is qualified with GPU 0.05 / GPU 50W and no host cost; Σ sums only the 1 full host (0.100 kWh, 100W, $0.05)
        assert!(per.contains("GPU 0.05") && per.contains("GPU 50W"), "period GPU row:\n{per}");
        assert!(per.contains("Σ 1/2 hosts") && per.contains("0.100") && per.contains("$0.05"), "period Σ total:\n{per}");
    }

    #[test]
    fn multiboot_3boot_table_stays_clustered_across_sorts_renders_brackets_and_respects_privacy() {
        let hs = vec![
            CfgHost { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() },
            CfgHost { name: "arch-ws".into(), addr: "127.0.0.1:1".into(), machine: "ws".into(), ..Default::default() },
            CfgHost { name: "nas".into(), addr: "127.0.0.1:2".into(), ..Default::default() },
            CfgHost { name: "win-ws".into(), addr: "127.0.0.1:3".into(), machine: "ws".into(), disconnected: true, ..Default::default() },
            CfgHost { name: "rpi".into(), addr: "127.0.0.1:4".into(), ..Default::default() },
            CfgHost { name: "ubu-ws".into(), addr: "127.0.0.1:5".into(), machine: "ws".into(), ..Default::default() },
            CfgHost { name: "solo".into(), addr: "127.0.0.1:6".into(), machine: "lone".into(), ..Default::default() },
        ];
        let mut f = Fleet::new(&hs);
        live(&mut f, 0, "local", 15.0, 40.0, Some(10.0));
        live(&mut f, 2, "nas", 20.0, 30.0, Some(25.0));
        live(&mut f, 4, "rpi", 90.0, 50.0, Some(5.0));
        live(&mut f, 5, "ubu-ws", 60.0, 70.0, Some(80.0));
        live(&mut f, 6, "solo", 5.0, 10.0, Some(12.0));
        f.hosts[1].state = HostState::Down; // standby

        // With `o` OFF: only ubu-ws is visible (arch-ws + win-ws folded); no dangling bracket in table.
        assert_eq!(order(&f, 0), vec![0, 2, 4, 5, 6]);
        f.layout = Layout::Table;
        let mut s = Screen::default();
        s.resize(120, 14);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let tbl_off = all(&s);
        assert!(!tbl_off.contains('┌') && !tbl_off.contains('├') && !tbl_off.contains('└'), "no dangling bracket when folded:\n{tbl_off}");
        assert!(tbl_off.contains("ubu-ws [ws · 3 OS]"), "folded table shows group badge:\n{tbl_off}");
        assert!(!tbl_off.contains("lone"), "single-host machine gets no multi-boot badge:\n{tbl_off}");

        // With `o` ON: separated 3-boot entries cluster at first occurrence (1), live first -> standby -> disc.
        f.show_offline = true;
        assert_eq!(order(&f, 0), vec![0, 5, 1, 3, 2, 4, 6]);

        // Sort by CPU descending: rpi (90%) -> [ubu-ws (60%), arch-ws, win-ws] -> nas (20%) -> local (15%) -> solo (5%)
        f.sort = Some(Col::Cpu);
        f.sort_rev = false;
        assert_eq!(order(&f, 0), vec![4, 5, 1, 3, 2, 0, 6]);

        // Sort by CPU ascending: solo (5%) -> local (15%) -> nas (20%) -> [ubu-ws (60%), arch-ws, win-ws] -> rpi (90%)
        f.sort_rev = true;
        assert_eq!(order(&f, 0), vec![6, 0, 2, 5, 1, 3, 4]);

        // Sort by State: cluster uses live lead member's state (0), stays contiguous.
        f.sort = Some(Col::State);
        f.sort_rev = false;
        let by_state = order(&f, 0);
        let pos_ubu = by_state.iter().position(|&x| x == 5).unwrap();
        assert_eq!(&by_state[pos_ubu..pos_ubu + 3], &[5, 1, 3], "siblings stay adjacent under state sort: {by_state:?}");

        // Render wide & narrow table with brackets ┌ / ├ / └ and verify zero clipping.
        f.sort = None;
        for (w, h) in [(120, 14), (80, 14), (44, 12)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
            assert_eq!(s.clipped, 0, "table clipped at {w}x{h}");
            let txt = all(&s);
            assert!(txt.contains('┌') && txt.contains('├') && txt.contains('└'), "missing brackets at {w}x{h}:\n{txt}");
        }
        s.resize(120, 14);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let tbl_on = all(&s);
        assert!(tbl_on.contains("┌ ubu-ws [ws · 3 OS]"), "{tbl_on}");
        assert!(tbl_on.contains("├ arch-ws"), "{tbl_on}");
        assert!(tbl_on.contains("└ win-ws"), "{tbl_on}");

        // Privacy >= 1 hides raw machine name "ws" while keeping brackets and generic multi-boot badge.
        s.clear();
        draw(&mut f, &Ctx { privacy: 1, ..Ctx::DEFAULT }, &mut s, "", None, None, None);
        let tbl_priv = all(&s);
        assert!(!tbl_priv.contains("ws") && !tbl_priv.contains("ubu"), "{tbl_priv}");
        assert!(tbl_priv.contains("┌ host 6 [multi-boot · 3 OS]"), "{tbl_priv}");
        assert!(tbl_priv.contains("├ host 2") && tbl_priv.contains("└ host 4"), "{tbl_priv}");
    }

    #[test]
    fn period_multiboot_rollups_math_no_double_counting_privacy_and_cursor() {
        let hs = vec![
            CfgHost { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() },
            CfgHost { name: "win-minipc".into(), addr: "127.0.0.1:1".into(), machine: "minipc".into(), ..Default::default() },
            CfgHost { name: "nas".into(), addr: "127.0.0.1:2".into(), ..Default::default() },
            CfgHost { name: "lin-minipc".into(), addr: "127.0.0.1:3".into(), machine: "minipc".into(), ..Default::default() },
        ];
        let mut f = Fleet::new(&hs);
        let start = period_start(1, sys::now());
        live(&mut f, 0, "local", 10.0, 20.0, Some(10.0));
        live(&mut f, 1, "win-minipc", 30.0, 40.0, Some(100.0));
        live(&mut f, 2, "nas", 15.0, 30.0, Some(20.0));
        live(&mut f, 3, "lin-minipc", 20.0, 25.0, Some(50.0));
        for (i, nm) in [(0, "local"), (1, "win-minipc"), (2, "nas"), (3, "lin-minipc")] {
            f.hosts[i].info.set(format!("host={nm}\nprice_per_kwh=0.50\ncurrency=$\n").as_bytes());
        }
        // local: 10h @ 10W = 100 Wh (0.100 kWh, $0.05)
        f.hosts[0].energy = Some(Energy { start, wh: 100.0, covered_s: 10.0 * 3600.0, estimated: false, gpu_only: false });
        // win-minipc: 6h @ 100W = 600 Wh (0.600 kWh, $0.30)
        f.hosts[1].energy = Some(Energy { start, wh: 600.0, covered_s: 6.0 * 3600.0, estimated: false, gpu_only: false });
        // nas: 10h @ 20W = 200 Wh (0.200 kWh, $0.10)
        f.hosts[2].energy = Some(Energy { start, wh: 200.0, covered_s: 10.0 * 3600.0, estimated: false, gpu_only: false });
        // lin-minipc: 4h @ 50W = 200 Wh (0.200 kWh, $0.10)
        f.hosts[3].energy = Some(Energy { start, wh: 200.0, covered_s: 4.0 * 3600.0, estimated: false, gpu_only: false });

        // 1. Direct math check:
        //    minipc rollup: 0.600 + 0.200 = 0.800 kWh, $0.30 + $0.10 = $0.40, 6 + 4 = 10h, weighted avg W = 800 / 10 = 80W (NOT 150W!).
        //    Fleet grand total: 0.100 + 0.600 + 0.200 + 0.200 = 1.100 kWh (ZERO double-counting!),
        //    cost = $0.55 (NOT $0.95!), avg W = 10 + 80 + 20 = 110W (NOT 180W!).
        let rows = porder(&f, 0, 1, sys::now());
        let items = period_items(&f, &rows);
        assert_eq!(items.len(), 5, "4 hosts + 1 rollup row");
        match &items[3] {
            PeriodItem::Rollup { machine, member_count, row, mixed_cur, .. } => {
                assert_eq!(machine, "minipc");
                assert_eq!(*member_count, 2);
                assert!(!mixed_cur);
                assert!((row.kwh.unwrap() - 0.8).abs() < 1e-9, "{row:?}");
                assert!((row.watts.unwrap() - 80.0).abs() < 1e-6, "time-weighted avg W = 80W: {row:?}");
                assert!((row.cost.unwrap() - 0.4).abs() < 1e-9, "{row:?}");
                assert!((row.hours.unwrap() - 10.0).abs() < 1e-9, "{row:?}");
            }
            _ => panic!("expected Rollup row at index 3"),
        }
        let (tot, n_host, one_cur) = fleet_period_total(&f, &rows);
        assert_eq!(n_host, 4);
        assert!(one_cur);
        assert!((tot.kwh.unwrap() - 1.1).abs() < 1e-9, "grand total must not double-count: {tot:?}");
        assert!((tot.cost.unwrap() - 0.55).abs() < 1e-9, "grand total cost must not double-count: {tot:?}");
        assert!((tot.watts.unwrap() - 110.0).abs() < 1e-6, "grand total physical watts = 10 + 80 + 20: {tot:?}");

        // 2. Rendered Period view at wide, medium, narrow widths (clipped == 0).
        f.period_on = true;
        let mut s = Screen::default();
        for (w, h) in [(100, 14), (72, 14), (44, 12)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            let mut hits = Hits::default();
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", Some(&mut hits), None, None);
            assert_eq!(s.clipped, 0, "period rollup clipped at {w}x{h}");
        }
        s.resize(100, 14);
        s.clear();
        let mut hits = Hits::default();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", Some(&mut hits), None, None);
        let txt = all(&s);
        assert!(txt.contains("┌ win-minipc [minipc · 2 OS]"), "{txt}");
        assert!(txt.contains("├ lin-minipc"), "{txt}");
        assert!(txt.contains("└ Σ minipc (2 OS)") && txt.contains("0.800") && txt.contains("80W") && txt.contains("$0.40"), "{txt}");
        assert!(txt.contains("Σ 4 hosts") && txt.contains("1.10") && txt.contains("110W") && txt.contains("$0.55"), "{txt}");
        // Rollup row at screen row y = 2 + 3 = 5 is NOT clickable as a single host.
        assert_eq!(hits.at(5, 5), None, "rollup row must not register a host click target");
        assert_eq!(hits.at(5, 6), Some(Act::Host(2)), "nas row below rollup clicks host 2");

        // 3. Cursor skips rollup row cleanly and reaches every real host in Period view.
        assert!(f.move_cursor((0, 1)) && f.picked() == Some(0));
        assert!(f.move_cursor((0, 1)) && f.picked() == Some(1));
        assert!(f.move_cursor((0, 1)) && f.picked() == Some(3));
        assert!(f.move_cursor((0, 1)) && f.picked() == Some(2));
        assert!(!f.move_cursor((0, 1)));

        // 4. Privacy >= 1 hides raw machine name ("minipc") in rollup row, using generic "Σ machine 1 (2 OS)".
        s.clear();
        draw(&mut f, &Ctx { privacy: 1, ..Ctx::DEFAULT }, &mut s, "", None, None, None);
        let ptxt = all(&s);
        assert!(!ptxt.contains("minipc") && !ptxt.contains("win-") && !ptxt.contains("lin-"), "privacy 1 leaked:\n{ptxt}");
        assert!(ptxt.contains("Σ machine 1 (2 OS)"), "privacy 1 rollup label:\n{ptxt}");

        // 5. Filtering down to 1 host of a multi-boot group omits the rollup row (< 2 visible hosts).
        f.filter = "win-minipc".into();
        let filtered_rows = porder(&f, 0, 1, sys::now());
        let filtered_items = period_items(&f, &filtered_rows);
        assert_eq!(filtered_items.len(), 1, "single visible sibling gets no rollup row");
        f.filter.clear();

        // 6. Edge cases: mixed currency in a group, mixed gpu_only + full, all-gpu_only, and estimated watts.
        let r_usd = PRow { kwh: Some(0.5), watts: Some(100.0), watts_est: true, gpu_only: false, cost: Some(0.25), cur: "$".into(), hours: Some(5.0) };
        let r_eur = PRow { kwh: Some(0.5), watts: Some(50.0), watts_est: false, gpu_only: false, cost: Some(0.15), cur: "€".into(), hours: Some(10.0) };
        let (mix_r, mixed_cur) = period_rollup(&[&r_usd, &r_eur]);
        assert!(mixed_cur && mix_r.cost.is_none() && mix_r.watts_est);
        assert!((mix_r.kwh.unwrap() - 1.0).abs() < 1e-9);
        assert!((mix_r.watts.unwrap() - (1000.0 / 15.0)).abs() < 1e-6);

        let r_gpu = PRow { kwh: Some(0.4), watts: Some(100.0), watts_est: false, gpu_only: true, cost: None, cur: "$".into(), hours: Some(4.0) };
        let (no_mix, _) = period_rollup(&[&r_usd, &r_gpu]);
        assert!(!no_mix.gpu_only && (no_mix.kwh.unwrap() - 0.5).abs() < 1e-9, "never mix GPU-only into whole-host rollup");
        let (all_gpu, _) = period_rollup(&[&r_gpu, &r_gpu]);
        assert!(all_gpu.gpu_only && all_gpu.cost.is_none() && (all_gpu.kwh.unwrap() - 0.8).abs() < 1e-9);
    }
}
