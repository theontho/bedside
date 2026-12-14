//! The fleet for dozens of hosts: a table with one line per host (`v`, or
//! by itself when the cards do not fit), sorted by any column and filtered
//! by name (`/`), and the period view (`e`): energy at the wall and its cost
//! per host over today or the last 7 or 30 days.
//!
//! The period view asks each host once a minute for the power series over
//! the period (a `c` query in buckets of 15 min or more, tagged with its
//! start so its answer is told apart from the cards' history).
use super::super::{Power, SBuf, cut};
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
const FILTER_MAX: usize = 64;

/// Quick state filter in the fleet view (`S` cycles).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum StateFilter {
    #[default]
    All,
    Online,
    Down,
}

impl StateFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Online,
            Self::Online => Self::Down,
            Self::Down => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Online => "online",
            Self::Down => "down",
        }
    }
}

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

/// The energy at the wall over a period.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Energy {
    /// the period's start (the tag of the query)
    pub start: i64,
    pub wh: f64,
    /// seconds with power samples
    pub covered_s: f64,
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

/// `period_start` for one host: with `--tz host`, in the host's own zone
/// (its info's `tz`, else its offset).
pub(in crate::tui) fn host_period_start(info: &super::Info, days: u16, now: i64) -> i64 {
    match crate::tz::view() {
        crate::tz::View::Host => {
            let z = crate::tz::Zone::of_host(info.get("tz"), info.get("tz_offset").and_then(|o| o.trim().parse().ok())).unwrap_or(crate::tz::Zone::Local);
            z.day_start_add(now, -(days.max(1) as i64 - 1))
        }
        crate::tz::View::Zone(_) => period_start(days, now),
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
    let params =
        crate::energy::Params { baseline_watts: info.num("baseline_watts").unwrap_or(30.0), psu_efficiency: info.num("psu_efficiency").unwrap_or(0.9) };
    let names: Vec<String> = r.series.iter().map(|s| s.name.clone()).collect();
    let plan = crate::energy::WallPlan::new(&names, |nm| names.iter().position(|x| x == nm), params);
    let iv = interval_s.max(1) as f64;
    let step = r.step.max(1) as f64;
    let (mut j, mut cov) = (0.0, 0.0);
    for i in 0..r.nb as usize {
        let Some(wl) = plan.eval(|k| r.series[k].avg(i)) else { continue };
        let n = r.series.iter().filter_map(|s| s.buckets.get(i)).map(|b| b.n).max().unwrap_or(0);
        if n <= 0 || !wl.w.is_finite() {
            continue;
        }
        let c = (n as f64 * iv).min(step);
        j += wl.w * c;
        cov += c;
    }
    Energy { start, wh: j / 3600.0, covered_s: cov }
}

/// The period view's request to one host (live, handshake done): every
/// minute, and at once for another period.
pub(super) fn ask_period(h: &mut FHost, days: u16, now_ns: u64) {
    // the power series' names come with the directory
    if !(h.have && h.live_seen) {
        return;
    }
    let now = sys::now();
    let start = host_period_start(&h.info, days, now);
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
    OptText(Option<String>),
    Num(Option<f64>),
}

fn cmp_keys(a: &Key, b: &Key, rev: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a, b) {
        (Key::Text(x), Key::Text(y)) => {
            let o = x.to_lowercase().cmp(&y.to_lowercase());
            if rev { o.reverse() } else { o }
        }
        (Key::OptText(x), Key::OptText(y)) => match (x, y) {
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(&y.to_lowercase());
                if rev { o.reverse() } else { o }
            }
            (Some(_), None) => Less,
            (None, Some(_)) => Greater,
            (None, None) => Equal,
        },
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

/// `v` (host indices) sorted by `key`, ties in the hosts table's order.
fn sort_by_key(v: &mut [usize], key: impl Fn(usize) -> Key, rev: bool) {
    let keys: Vec<(usize, Key)> = v.iter().map(|&i| (i, key(i))).collect();
    let mut idx: Vec<usize> = (0..keys.len()).collect();
    idx.sort_by(|&a, &b| cmp_keys(&keys[a].1, &keys[b].1, rev).then(keys[a].0.cmp(&keys[b].0)));
    let out: Vec<usize> = idx.iter().map(|&k| keys[k].0).collect();
    v.copy_from_slice(&out);
}

/// The host's reported OS (`os=` in info), trimmed.
pub(super) fn host_os(h: &FHost) -> Option<&str> {
    h.info.get("os").map(str::trim).filter(|s| !s.is_empty())
}

/// Short OS label for table cells and card borders.
pub(super) fn os_short(os: &str) -> &str {
    if os.eq_ignore_ascii_case("macos") || os.eq_ignore_ascii_case("darwin") {
        "macOS"
    } else if os.eq_ignore_ascii_case("windows") {
        "win"
    } else if os.eq_ignore_ascii_case("linux") {
        "linux"
    } else {
        cut(os, 5)
    }
}

fn os_matches(host_os: &str, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let h = host_os.to_ascii_lowercase();
    if h.starts_with(&q) {
        return true;
    }
    if (h == "macos" || h == "darwin") && (matches!(q.as_str(), "mac" | "macos" | "osx" | "darwin") || (q.len() >= 3 && "darwin".starts_with(&q))) {
        return true;
    }
    if h == "windows" && matches!(q.as_str(), "win" | "windows") {
        return true;
    }
    h == "linux" && matches!(q.as_str(), "lin" | "linux")
}

fn is_down(h: &FHost) -> bool {
    matches!(h.state, HostState::Down | HostState::AuthFailed | HostState::Version(_))
}

fn state_matches(h: &FHost, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let rank = state_rank(h);
    let down = is_down(h);
    match q.as_str() {
        "live" | "online" | "up" => rank == 0,
        "down" | "offline" => down,
        "stale" | "quiet" => rank == 2,
        "conn" | "connecting" => rank == 1,
        "auth" => h.state == HostState::AuthFailed,
        "vers" | "version" => matches!(h.state, HostState::Version(_)),
        "idle" => h.state == HostState::Idle,
        "copy" => h.copy_shown(),
        "err" | "error" | "warn" | "trouble" => rank >= 2,
        _ => {
            let mut known = false;
            let mut matched = false;
            if "online".starts_with(&q) || "live".starts_with(&q) {
                known = true;
                matched |= rank == 0;
            }
            if "offline".starts_with(&q) || "down".starts_with(&q) {
                known = true;
                matched |= down;
            }
            if "connecting".starts_with(&q) {
                known = true;
                matched |= rank == 1;
            }
            if "stale".starts_with(&q) || "quiet".starts_with(&q) {
                known = true;
                matched |= rank == 2;
            }
            if "auth".starts_with(&q) {
                known = true;
                matched |= h.state == HostState::AuthFailed;
            }
            if "version".starts_with(&q) || "vers".starts_with(&q) {
                known = true;
                matched |= matches!(h.state, HostState::Version(_));
            }
            if "idle".starts_with(&q) {
                known = true;
                matched |= h.state == HostState::Idle;
            }
            if "copy".starts_with(&q) {
                known = true;
                matched |= h.copy_shown();
            }
            if known { matched } else { state_short(h).0.to_lowercase().starts_with(&q) }
        }
    }
}

/// Whether `h` matches the `/` query: structured tokens (`os:`, `tag:`/`#`,
/// `state:`/`is:`) plus free-text substring match on host name, OS and tags
/// (at privacy > 0, only the masked label and OS match so work names and
/// tags stay hidden).
fn matches_query(h: &FHost, raw: &str, privacy: u8) -> bool {
    let q = raw.trim();
    if q.is_empty() {
        return true;
    }
    let mut plain: Vec<&str> = Vec::new();
    for tok in q.split_whitespace() {
        let low = tok.to_ascii_lowercase();
        if let Some(val) = low.strip_prefix("os:") {
            if !val.is_empty() && !host_os(h).is_some_and(|os| os_matches(os, val)) {
                return false;
            }
        } else if let Some(val) = low.strip_prefix("tag:").or_else(|| low.strip_prefix('#')) {
            if privacy > 0 {
                return false;
            }
            let ok = if val.is_empty() { !h.tags.is_empty() } else { h.tags.iter().any(|t| t.to_lowercase().contains(val)) };
            if !ok {
                return false;
            }
        } else if let Some(val) = low.strip_prefix("state:").or_else(|| low.strip_prefix("is:")) {
            if !state_matches(h, val) {
                return false;
            }
        } else {
            plain.push(tok);
        }
    }
    if plain.is_empty() {
        return true;
    }
    let label = h.label(privacy).to_lowercase();
    if privacy > 0 {
        let joined = plain.join(" ").to_lowercase();
        if label.contains(&joined) {
            return true;
        }
        return plain.len() == 1 && plain[0].len() >= 3 && host_os(h).is_some_and(|os| os_matches(os, plain[0]));
    }
    let name = h.name.to_lowercase();
    plain.iter().all(|t| {
        let tl = t.to_lowercase();
        label.contains(&tl)
            || name.contains(&tl)
            || (tl.len() >= 3 && host_os(h).is_some_and(|os| os_matches(os, &tl)))
            || h.tags.iter().any(|tag| tag.to_lowercase().contains(&tl))
    })
}

/// Whether `h` passes both the quick filters (`O`, `t`, `S`) and the `/` query.
fn host_matches(f: &Fleet, h: &FHost, privacy: u8) -> bool {
    if let Some(os) = &f.os_filter
        && !host_os(h).is_some_and(|ho| os_matches(ho, os))
    {
        return false;
    }
    if let Some(tag) = &f.tag_filter {
        let want = tag.to_lowercase();
        if privacy > 0 || !h.tags.iter().any(|t| t.to_lowercase() == want) {
            return false;
        }
    }
    match f.state_filter {
        StateFilter::All => {}
        StateFilter::Online => {
            if state_rank(h) != 0 {
                return false;
            }
        }
        StateFilter::Down => {
            if !is_down(h) {
                return false;
            }
        }
    }
    matches_query(h, &f.filter, privacy)
}

/// The hosts to show: not hidden as duplicates, matching the filters, in
/// the order picked (the hosts table's without one).
pub(crate) fn order(f: &Fleet, privacy: u8) -> Vec<usize> {
    let mut v: Vec<usize> = (0..f.hosts.len()).filter(|&i| !f.hosts[i].dup && host_matches(f, &f.hosts[i], privacy)).collect();
    if let Some(c) = f.sort {
        let rows: Vec<Option<RowV>> = f.hosts.iter().map(|h| (!h.dup).then(|| row_v(h))).collect();
        sort_by_key(
            &mut v,
            |i| {
                let r = rows[i].as_ref().map_or(RowV::default(), |r| *r);
                match c {
                    Col::Host => Key::Text(f.hosts[i].label(privacy).into_owned()),
                    Col::Os => Key::OptText(host_os(&f.hosts[i]).map(|s| os_short(s).to_string())),
                    Col::State => Key::Num(Some(r.state as f64)),
                    Col::Cpu => Key::Num(r.cpu),
                    Col::Mem => Key::Num(r.mem),
                    Col::Power => Key::Num(r.watts),
                    Col::Cost => Key::Num(r.cost),
                    Col::Gpu => Key::Num(r.gpu),
                    Col::Load => Key::Num(r.load),
                    Col::Up => Key::Num(r.up),
                }
            },
            f.sort_rev,
        );
    }
    v
}

/// The period view's hosts, in its order.
fn porder(f: &Fleet, privacy: u8, days: u16, now: i64) -> Vec<(usize, PRow)> {
    let mut v: Vec<usize> = (0..f.hosts.len()).filter(|&i| !f.hosts[i].dup && host_matches(f, &f.hosts[i], privacy)).collect();
    let rows: Vec<PRow> = f.hosts.iter().map(|h| prow(h, host_period_start(&h.info, days, now))).collect();
    if let Some(c) = f.psort {
        sort_by_key(
            &mut v,
            |i| {
                let r = &rows[i];
                match c {
                    PCol::Host => Key::Text(f.hosts[i].label(privacy).into_owned()),
                    PCol::Kwh => Key::Num(r.kwh),
                    PCol::Watts => Key::Num(r.watts),
                    PCol::Cost => Key::Num(r.cost),
                    PCol::Hours => Key::Num(r.hours),
                }
            },
            f.psort_rev,
        );
    }
    v.into_iter().map(|i| (i, rows[i].clone())).collect()
}

// ------------------------------------------------------------- the table

/// The table's columns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Col {
    Host,
    Os,
    State,
    Cpu,
    Mem,
    Power,
    Cost,
    Gpu,
    Load,
    Up,
}

impl Col {
    pub const ALL: [Col; 10] = [Col::Host, Col::Os, Col::State, Col::Cpu, Col::Mem, Col::Power, Col::Cost, Col::Gpu, Col::Load, Col::Up];
    /// Kept first as the window narrows (the host always; the active sort column
    /// is promoted to the front in `draw_table`).
    const PRIORITY: [Col; 9] = [Col::Cpu, Col::Mem, Col::Power, Col::Gpu, Col::State, Col::Os, Col::Cost, Col::Load, Col::Up];

    pub(super) fn title(self) -> &'static str {
        match self {
            Col::Host => "host",
            Col::Os => "os",
            Col::State => "state",
            Col::Cpu => "cpu",
            Col::Mem => "mem",
            Col::Power => "power",
            Col::Cost => "cost",
            Col::Gpu => "gpu",
            Col::Load => "load",
            Col::Up => "up",
        }
    }

    /// Its sort key (the others: `<` `>` or a click on the heading).
    fn key(self) -> Option<u8> {
        Some(match self {
            Col::Host => b'n',
            Col::Os => b'o',
            Col::State => b's',
            Col::Cpu => b'c',
            Col::Mem => b'm',
            Col::Power => b'w',
            Col::Cost => b'$',
            Col::Gpu => b'g',
            Col::Load => b'l',
            Col::Up => b'u',
        })
    }

    fn width(self) -> usize {
        match self {
            Col::Host => 0,
            Col::Os => 5,
            Col::State => 6,
            Col::Cpu | Col::Mem | Col::Gpu => 5,
            Col::Power => 7,
            Col::Cost => 8,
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
            PCol::Watts | PCol::Hours => 7,
            PCol::Cost => 9,
        }
    }
}

/// One host's values in the table.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct RowV {
    /// 0 live, 1 connecting or loading, 2 quiet, 3 down, 4 auth failed
    pub state: u8,
    pub cpu: Option<f64>,
    pub mem: Option<f64>,
    pub watts: Option<f64>,
    /// estimated live wall energy cost per day (in the host's currency)
    pub cost: Option<f64>,
    pub gpu: Option<f64>,
    pub load: Option<f64>,
    pub up: Option<f64>,
}

/// Live daily energy cost at the wall, matching `State::cost_line`.
fn daily_cost_from_power(h: &FHost, pw: &Power) -> Option<f64> {
    let price = h.info.num("price_per_kwh")?;
    let t = pw.total?;
    let whole = pw.label == "whole Mac";
    let base = h.info.num("baseline_watts").unwrap_or(30.0);
    let eff = h.info.num("psu_efficiency").unwrap_or(0.9).clamp(0.1, 1.0);
    let wall = if whole { t } else { (t + base) / eff };
    let day = wall * 24.0 / 1000.0 * price;
    day.is_finite().then_some(day)
}

/// Live daily energy cost and currency symbol for a host, if available.
pub(super) fn daily_cost_of(h: &FHost) -> Option<(f64, &str)> {
    if !h.have || h.copy_shown() {
        return None;
    }
    let pw = power_of(&h.info, &|n| h.dir.get(n));
    let day = daily_cost_from_power(h, &pw)?;
    Some((day, h.info.get("currency").unwrap_or("$")))
}

pub(super) fn cost_day_str(cur: &str, v: f64) -> SBuf<24> {
    if v >= 100.0 { sf!(24, "{cur}{v:.0}/d") } else { sf!(24, "{cur}{v:.2}/d") }
}

fn state_rank(h: &FHost) -> u8 {
    match h.state {
        HostState::AuthFailed | HostState::Version(_) => 4,
        HostState::Down => 3,
        HostState::Live if h.have && h.live_seen => {
            let age = sys::mono_ns().saturating_sub(h.last_frame_ns) / 1_000_000_000;
            if age > 2 * h.interval_s as u64 { 2 } else { 0 }
        }
        HostState::Idle if h.have => 0,
        _ => 1,
    }
}

pub(super) fn row_v(h: &FHost) -> RowV {
    let mut r = RowV { state: state_rank(h), ..RowV::default() };
    // a host shown from the collector's copy has no current values
    if !h.have || h.copy_shown() {
        return r;
    }
    let d = &h.dir;
    r.cpu = d.get("cpu");
    r.mem = ram_pct(&|n| d.get(n));
    let pw = power_of(&h.info, &|n| d.get(n));
    r.watts = pw.total;
    r.cost = daily_cost_from_power(h, &pw);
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
fn state_short(h: &FHost) -> (SBuf<16>, bool) {
    match h.state {
        HostState::Live if h.have && h.live_seen => {
            let age = sys::mono_ns().saturating_sub(h.last_frame_ns) / 1_000_000_000;
            if age > 2 * h.interval_s as u64 { (sf!(16, "{age}s"), true) } else { (sf!(16, "live"), false) }
        }
        HostState::Live | HostState::Connecting => (sf!(16, "conn"), false),
        HostState::AuthFailed => (sf!(16, "auth"), true),
        HostState::Version(_) => (sf!(16, "vers"), true),
        HostState::Down => (sf!(16, "down"), true),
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

/// A host's name cell: a state dot, its number (1-9) and its name.
fn host_cell(cx: &Ctx, s: &mut Screen, y: usize, cw: usize, h: &FHost) {
    let (_, warn) = state_short(h);
    let live = h.state == HostState::Live && h.have && h.live_seen && !warn;
    let dot = if live {
        cx.pct_style(Some(0.0))
    } else if warn {
        cx.warn_st()
    } else {
        cx.inactive()
    };
    s.text(0, y, "●", dot, cw);
    let num = SUPERSCRIPT.get(h.idx).copied().unwrap_or(" ");
    s.text(1, y, num, cx.hi_st(), cw.saturating_sub(1));
    let name = h.label(cx.privacy);
    s.text(2, y, &name, cx.title_st(), cw.saturating_sub(3));
    // figures from the collector's copy of a host that does not answer
    let x = 2 + ulen(&name);
    if h.copy_shown() && x + 7 < cw {
        s.text(x, y, " (copy)", cx.gtext(), cw - x);
    }
}

/// The table: a heading, one line per host, the footer.
pub(super) fn draw_table(f: &mut Fleet, cx: &Ctx, s: &mut Screen, status: &str, mut hits: Option<&mut Hits>, order: &[usize]) {
    let (w, hh) = (s.w, view_h(s));
    if w < 8 || hh == 0 {
        return;
    }
    let footer = hh >= 3;
    let head = hh >= 2;
    let y0 = usize::from(head);
    let room = hh - y0 - usize::from(footer);
    let mark_w = |h: &FHost| if h.copy_shown() { 7 } else { 0 };
    let host_want = order.iter().map(|&i| ulen(&f.hosts[i].label(cx.privacy)) + mark_w(&f.hosts[i])).max().unwrap_or(4).clamp(4, 28) + 3;
    let mut prio = Col::PRIORITY;
    if let Some(sc) = f.sort
        && let Some(pos) = prio.iter().position(|&c| c == sc)
    {
        prio[..=pos].rotate_right(1);
    }
    let (cols, spare) = fit(w, host_want, &prio, &Col::ALL, Col::width, Col::Host);
    // the rest: each host's CPU history
    let spark = (spare >= 13).then(|| (w - spare + 1, (spare - 1).min(60)));
    if head {
        for &(c, x, cw) in &cols {
            let i = Col::ALL.iter().position(|&k| k == c).unwrap_or(0);
            heading(cx, s, 0, x, cw, c.title(), (f.sort == Some(c)).then_some(f.sort_rev), c == Col::Host, i, &mut hits);
        }
        if let Some((x, sw)) = spark {
            s.text(x, 0, "cpu history", Style::DIM, sw);
        }
    }
    let first = f.tscroll.layout(order.len(), room);
    let shown = room.min(order.len() - first);
    if order.is_empty() && room > 0 {
        let m = empty_msg(f, cx.privacy);
        s.text(0, y0, &m, Style::DIM, w);
    }
    for (k, &hi) in order[first..first + shown].iter().enumerate() {
        let y = y0 + k;
        let h = &f.hosts[hi];
        let r = row_v(h);
        for &(c, x, cw) in &cols {
            let (txt, st): (SBuf<24>, Style) = match c {
                Col::Host => {
                    host_cell(cx, s, y, cw, h);
                    continue;
                }
                Col::Os => match host_os(h) {
                    Some(os) => (sf!(24, "{}", os_short(os)), cx.gtext()),
                    None => (sf!(24, "-"), Style::DIM),
                },
                Col::State => {
                    let (t, warn) = state_short(h);
                    (sf!(24, "{t}"), if warn { cx.warn_st() } else { cx.gtext() })
                }
                Col::Cpu => (pct(r.cpu), cx.pct_style(r.cpu)),
                Col::Mem => (pct(r.mem), cx.pct_style(r.mem)),
                Col::Gpu => (pct(r.gpu), cx.pct_style(r.gpu)),
                Col::Power => (r.watts.map_or(sf!(24, "-"), |v| sf!(24, "{}", watts_str(v))), if r.watts.is_some() { Style::PLAIN } else { Style::DIM }),
                Col::Cost => {
                    let cur = h.info.get("currency").unwrap_or("$");
                    (r.cost.map_or(sf!(24, "-"), |v| cost_day_str(cur, v)), if r.cost.is_some() { Style::PLAIN } else { Style::DIM })
                }
                Col::Load => (r.load.map_or(sf!(24, "-"), |l| if l >= 100.0 { sf!(24, "{l:.0}") } else { sf!(24, "{l:.1}") }), Style::PLAIN),
                Col::Up => (r.up.map_or(sf!(24, "-"), |u| sf!(24, "{}", up_str(u))), cx.gtext()),
            };
            let tl = ulen(&txt).min(cw);
            s.text(x + cw - tl, y, &txt, st, tl);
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
        }
        if let Some(ht) = hits.as_deref_mut() {
            ht.add(0, y, w, 1, Act::Host(h.idx));
        }
    }
    if footer {
        let fy = hh - 1;
        let (ab, bb) = more_counts(first, shown, order.len());
        let more = [Hint::act(&ab, Act::Nav(Nav::PageUp)), Hint::act(&bb, Act::Nav(Nav::PageDown))];
        if let Some(fl) = filter_hint(f) {
            let segs = [Hint::new(&fl).styled(cx.hi_st()), Hint::new("os: tag: state:"), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 2, hits);
        } else if !status.is_empty() {
            let segs = [Hint::new(status).styled(cx.warn_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 1, hits);
        } else {
            let sb = sort_hint(f);
            let hb = count_hint(f, order.len(), cx.privacy);
            let filtered = f.has_filter();
            // past the fleet's MAX_HOSTS: counted, never shown
            let mb = if f.extra > 0 { sf!(32, "+{} not shown", f.extra) } else { sf!(32, "") };
            let lb = if f.layout == Layout::Auto { "v cards" } else { "v auto" };
            let segs = [
                Hint::new("q quits"),
                Hint::new(if filtered { &hb } else { "" }).styled(cx.hi_st()),
                Hint::act("f host view", Act::Key(b'f')),
                Hint::act("e periods", Act::Key(b'e')),
                Hint::act(lb, Act::Key(b'v')),
                Hint::act("/ filter", Act::Key(b'/')),
                Hint::act("O os", Act::Key(b'O')),
                Hint::act("t tag", Act::Key(b't')),
                Hint::act("S state", Act::Key(b'S')),
                Hint::new(if filtered { "" } else { &hb }),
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

/// Compact summary of all active filters (e.g. `os:linux #gpu /box`).
pub(super) fn filter_summary(f: &Fleet, privacy: u8) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(os) = &f.os_filter {
        parts.push(format!("os:{}", os_short(os)));
    }
    if let Some(tag) = &f.tag_filter {
        if privacy == 0 {
            parts.push(format!("#{tag}"));
        } else {
            parts.push("#tag".into());
        }
    }
    if f.state_filter != StateFilter::All {
        parts.push(format!("state:{}", f.state_filter.label()));
    }
    if !f.filter.is_empty() {
        if privacy == 0 {
            parts.push(format!("/{}", f.filter));
        } else {
            parts.push("/filter".into());
        }
    }
    parts.join(" ")
}

/// Message shown when zero hosts are visible (table, cards, or period view).
pub(super) fn empty_msg(f: &Fleet, privacy: u8) -> SBuf<96> {
    if !f.has_filter() {
        sf!(96, "no hosts")
    } else if privacy == 0 && f.os_filter.is_none() && f.tag_filter.is_none() && f.state_filter == StateFilter::All {
        sf!(96, "no host matches \"{}\" (Esc clears)", f.filter)
    } else {
        sf!(96, "no host matches {} (Esc clears)", filter_summary(f, privacy))
    }
}

/// "12 hosts", or "3 of 12 hosts · os:linux #gpu" with active filters.
pub(super) fn count_hint(f: &Fleet, shown: usize, privacy: u8) -> SBuf<96> {
    let all = f.hosts.iter().filter(|h| !h.dup).count();
    if !f.has_filter() { sf!(96, "{all} hosts") } else { sf!(96, "{shown} of {all} hosts · {}", filter_summary(f, privacy)) }
}

/// Highlighted sort badge when a sort column is active (empty when "as listed").
pub(super) fn active_sort_hint(f: &Fleet) -> SBuf<32> {
    match f.sort {
        Some(c) => sf!(32, "sort {}{}", c.title(), if f.sort_rev { "▲" } else { "▼" }),
        None => SBuf::new(),
    }
}

/// Full sort hint at the trailing end of the footer.
pub(super) fn sort_hint(f: &Fleet) -> SBuf<64> {
    let by = match f.sort {
        Some(c) => sf!(24, "{}{}", c.title(), if f.sort_rev { "▲" } else { "▼" }),
        None => sf!(24, "as listed"),
    };
    sf!(64, "sort {by} (n o s c m w $ g < > R)")
}

// ------------------------------------------------------------- the period view

/// One host's values over the period.
#[derive(Clone, Default, Debug)]
pub(super) struct PRow {
    pub kwh: Option<f64>,
    pub watts: Option<f64>,
    pub cost: Option<f64>,
    pub cur: String,
    pub hours: Option<f64>,
}

fn prow(h: &FHost, start: i64) -> PRow {
    let mut r = PRow { cur: h.info.get("currency").unwrap_or("$").to_string(), ..PRow::default() };
    if let Some(e) = h.energy.filter(|e| e.start == start) {
        r.kwh = Some(e.wh / 1000.0);
        r.hours = Some(e.covered_s / 3600.0);
        r.watts = (e.covered_s > 0.0).then(|| e.wh * 3600.0 / e.covered_s);
        r.cost = h.info.num("price_per_kwh").map(|p| e.wh / 1000.0 * p);
    }
    r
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

/// The period view: a title with the period, a heading, a line per host,
/// the fleet's totals and the footer.
pub(super) fn draw_period(f: &mut Fleet, cx: &Ctx, s: &mut Screen, status: &str, mut hits: Option<&mut Hits>) {
    let (w, hh) = (s.w, view_h(s));
    if w < 8 || hh == 0 {
        return;
    }
    let days = f.period_days();
    let now = sys::now();
    f.refresh_copies(Some(days));
    let rows = porder(f, cx.privacy, days, now);
    let tx = super::super::view_title(s, "fleet", " · energy, cost · ", 0);
    s.text(tx, 0, &period_label(days), cx.hi_st(), w.saturating_sub(tx));
    let footer = hh >= 4;
    let head = hh >= 3;
    let total = hh >= 6 && rows.len() > 1;
    let y0 = 1 + usize::from(head);
    let room = hh.saturating_sub(y0 + usize::from(footer) + usize::from(total));
    let host_want =
        rows.iter().map(|(i, _)| ulen(&f.hosts[*i].label(cx.privacy)) + if f.hosts[*i].copy_shown() { 7 } else { 0 }).max().unwrap_or(4).clamp(4, 28) + 3;
    let (cols, _) = fit(w, host_want, &PCol::PRIORITY, &PCol::ALL, PCol::width, PCol::Host);
    if head {
        for &(c, x, cw) in &cols {
            let i = PCol::ALL.iter().position(|&k| k == c).unwrap_or(0);
            heading(cx, s, 1, x, cw, c.title(), (f.psort == Some(c)).then_some(f.psort_rev), c == PCol::Host, i, &mut hits);
        }
    }
    let first = f.pscroll.layout(rows.len(), room);
    let shown = room.min(rows.len() - first);
    if rows.is_empty() && room > 0 {
        let m = empty_msg(f, cx.privacy);
        s.text(0, y0, &m, Style::DIM, w);
    }
    let cell = |s: &mut Screen, c: PCol, x: usize, y: usize, cw: usize, r: &PRow, pend: u8| {
        let wait = |bit: u8| if pend & bit != 0 { sf!(24, "…") } else { sf!(24, "-") };
        let (txt, st): (SBuf<24>, Style) = match c {
            PCol::Host => return,
            PCol::Kwh => (r.kwh.map_or(wait(PEND_ENERGY), kwh_str), cx.warn_st()),
            PCol::Watts => (r.watts.map_or(wait(PEND_ENERGY), |v| sf!(24, "{}", watts_str(v))), Style::PLAIN),
            PCol::Hours => (r.hours.map_or(wait(PEND_ENERGY), |v| if v < 10.0 { sf!(24, "{v:.1}h") } else { sf!(24, "{v:.0}h") }), cx.gtext()),
            PCol::Cost => (r.cost.map_or(if r.kwh.is_some() { sf!(24, "-") } else { wait(PEND_ENERGY) }, |v| cur_str(&r.cur, v)), Style::PLAIN),
        };
        let st = if &*txt == "-" || &*txt == "…" { Style::DIM } else { st };
        let tl = ulen(&txt).min(cw);
        s.text(x + cw - tl, y, &txt, st, tl);
    };
    for (k, (hi, r)) in rows[first..first + shown].iter().enumerate() {
        let y = y0 + k;
        let h = &f.hosts[*hi];
        for &(c, x, cw) in &cols {
            if c == PCol::Host {
                host_cell(cx, s, y, cw, h);
            } else {
                cell(s, c, x, y, cw, r, h.pending);
            }
        }
        if let Some(ht) = hits.as_deref_mut() {
            ht.add(0, y, w, 1, Act::Host(h.idx));
        }
    }
    if total {
        let y = hh - 1 - usize::from(footer);
        let sum = |g: &dyn Fn(&PRow) -> Option<f64>| rows.iter().filter_map(|(_, r)| g(r)).reduce(|a, b| a + b);
        let curs: Vec<&str> = rows.iter().filter(|(_, r)| r.cost.is_some()).map(|(_, r)| r.cur.as_str()).collect();
        let one_cur = curs.windows(2).all(|p| p[0] == p[1]);
        let t = PRow {
            kwh: sum(&|r| r.kwh),
            watts: sum(&|r| r.watts),
            cost: if one_cur { sum(&|r| r.cost) } else { None },
            cur: curs.first().copied().unwrap_or("$").to_string(),
            hours: None,
        };
        for &(c, x, cw) in &cols {
            if c == PCol::Host {
                let l = sf!(32, "Σ {} hosts", rows.len());
                let l = if ulen(&l) <= cw { l } else { sf!(32, "Σ {}", rows.len()) };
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
        let (ab, bb) = more_counts(first, shown, rows.len());
        let more = [Hint::act(&ab, Act::Nav(Nav::PageUp)), Hint::act(&bb, Act::Nav(Nav::PageDown))];
        if let Some(fl) = filter_hint(f) {
            let segs = [Hint::new(&fl).styled(cx.hi_st()), Hint::new("os: tag: state:"), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 2, hits);
        } else if !status.is_empty() {
            let segs = [Hint::new(status).styled(cx.warn_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 1, hits);
        } else {
            let by = match f.psort {
                Some(c) => sf!(24, "{}{}", c.title(), if f.psort_rev { "▲" } else { "▼" }),
                None => sf!(24, "as listed"),
            };
            let sb = sf!(64, "sort {by} (n w c $ < > R)");
            let hb = count_hint(f, rows.len(), cx.privacy);
            let filtered = f.has_filter();
            let segs = [
                Hint::act("e back", Act::Key(b'e')),
                Hint::new(if filtered { &hb } else { "" }).styled(cx.hi_st()),
                Hint::new("q quits"),
                Hint::act("d period", Act::Key(b'd')),
                Hint::act("/ filter", Act::Key(b'/')),
                Hint::act("O os", Act::Key(b'O')),
                Hint::act("t tag", Act::Key(b't')),
                Hint::act("S state", Act::Key(b'S')),
                Hint::new(&sb),
                Hint::new(if filtered { "" } else { &hb }),
                more[0],
                more[1],
            ];
            super::super::input::hint_line(s, fy, w, &segs, segs.len() - 2, hits);
        }
    }
}

// ------------------------------------------------------------- keys

impl Fleet {
    /// True when any search query or quick filter is active.
    pub fn has_filter(&self) -> bool {
        !self.filter.is_empty() || self.os_filter.is_some() || self.tag_filter.is_some() || self.state_filter != StateFilter::All
    }

    fn reset_scroll(&mut self) {
        self.tscroll = Default::default();
        self.pscroll = Default::default();
        self.scroll = 0;
    }

    fn cycle_os_filter(&mut self) {
        let mut oses: Vec<String> = Vec::new();
        for h in self.hosts.iter().filter(|h| !h.dup) {
            if let Some(os) = host_os(h) {
                let norm = os.to_ascii_lowercase();
                if !oses.contains(&norm) {
                    oses.push(norm);
                }
            }
        }
        oses.sort();
        if oses.is_empty() {
            oses.extend(["linux", "macos", "windows"].into_iter().map(String::from));
        }
        self.os_filter = match &self.os_filter {
            None => oses.into_iter().next(),
            Some(cur) => match oses.iter().position(|x| x.eq_ignore_ascii_case(cur)) {
                Some(i) if i + 1 < oses.len() => Some(oses[i + 1].clone()),
                _ => None,
            },
        };
        self.reset_scroll();
    }

    fn cycle_tag_filter(&mut self) -> bool {
        let mut tags: Vec<String> = Vec::new();
        for h in self.hosts.iter().filter(|h| !h.dup) {
            for t in &h.tags {
                let norm = t.to_lowercase();
                if !norm.is_empty() && !tags.contains(&norm) {
                    tags.push(norm);
                }
            }
        }
        tags.sort();
        if tags.is_empty() {
            if self.tag_filter.take().is_some() {
                self.reset_scroll();
                return true;
            }
            return false;
        }
        self.tag_filter = match &self.tag_filter {
            None => tags.into_iter().next(),
            Some(cur) => {
                let cur_low = cur.to_lowercase();
                match tags.iter().position(|x| *x == cur_low) {
                    Some(i) if i + 1 < tags.len() => Some(tags[i + 1].clone()),
                    _ => None,
                }
            }
        };
        self.reset_scroll();
        true
    }

    fn reverse_sort(&mut self) {
        if self.period_on {
            if self.psort.is_some() {
                self.psort_rev = !self.psort_rev;
            } else {
                self.psort = Some(PCol::Host);
                self.psort_rev = true;
            }
        } else if self.sort.is_some() {
            self.sort_rev = !self.sort_rev;
        } else {
            self.sort = Some(Col::Host);
            self.sort_rev = true;
        }
    }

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
                0x20..=0x7e if self.filter.len() < FILTER_MAX => self.filter.push(k as char),
                _ => {}
            }
            self.reset_scroll();
            return true;
        }
        match k {
            b'/' => {
                self.filter_edit = true;
                true
            }
            b'O' => {
                self.cycle_os_filter();
                true
            }
            b't' | b'T' => self.cycle_tag_filter(),
            b'S' => {
                self.state_filter = self.state_filter.next();
                self.reset_scroll();
                true
            }
            b'R' => {
                self.reverse_sort();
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
            b'$' if self.period_on => {
                let i = PCol::ALL.iter().position(|&c| c == PCol::Cost).unwrap_or(0);
                self.sort_col(i as u8)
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

    /// Stop typing the filter and drop all active filters (Esc).
    pub fn end_filter(&mut self) -> bool {
        let had = self.filter_edit || self.has_filter();
        self.filter_edit = false;
        self.filter.clear();
        self.os_filter = None;
        self.tag_filter = None;
        self.state_filter = StateFilter::All;
        if had {
            self.reset_scroll();
        }
        had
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
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert!(f.table_on);
        assert!(line(&s, 0).contains("host") && line(&s, 0).contains("cpu"), "{}", all(&s));
        // v: the cards (they scroll), v again: back to choosing by size
        assert!(f.on_key(b'v'));
        assert_eq!(f.layout, Layout::Cards);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert!(!f.table_on && f.grid.scrolls());
        f.on_key(b'v');
        assert_eq!(f.layout, Layout::Auto);
        // a filter that leaves few hosts: cards again
        f.filter = "host-0".into();
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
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
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", Some(&mut hits));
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
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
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
            h.energy = Some(Energy { start, wh: 1000.0 * (i + 1) as f64, covered_s: 36000.0 });
        }
        assert!(f.on_key(b'e'));
        assert!(f.period_on);
        f.on_key(b'w');
        let mut s = Screen::default();
        for (w, h) in [(40, 12), (80, 24), (120, 40), (200, 60), (300, 80), (8, 1), (20, 3), (30, 5)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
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
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert!(line(&s, 0).contains("last 7 days") && !line(&s, 2).contains("30.0"), "{}", all(&s));
        f.on_key(b'd');
        f.on_key(b'd');
        assert_eq!(f.period_days(), 1, "1, 7, 30 and around");
        // e: back to the table or cards
        assert!(f.on_key(b'e'));
        assert!(!f.period_on);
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
        h.conn = Some(Conn::new(Stream::Local(a)));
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
    fn fleet_filter_by_os_tag_state_and_structured_tokens() {
        let list = vec![
            CfgHost { name: "gpu-box".into(), addr: "/x".into(), tags: vec!["gpu".into(), "prod".into()], ..Default::default() },
            CfgHost { name: "macbook".into(), addr: "/x".into(), tags: vec!["dev".into()], ..Default::default() },
            CfgHost { name: "winbox".into(), addr: "/x".into(), tags: vec!["gpu".into(), "lab".into()], ..Default::default() },
            CfgHost { name: "nas-down".into(), addr: "/x".into(), tags: vec!["prod".into(), "storage".into()], ..Default::default() },
        ];
        let mut f = Fleet::new(&list);
        live(&mut f, 0, "gpu-box", 60.0, 40.0, Some(200.0));
        f.hosts[0].info.set(b"host=gpu-box\nos=linux\nprice_per_kwh=0.3\n");
        live(&mut f, 1, "macbook", 15.0, 70.0, Some(20.0));
        f.hosts[1].info.set(b"host=macbook\nos=macos\nprice_per_kwh=0.5\n");
        live(&mut f, 2, "winbox", 85.0, 55.0, Some(150.0));
        f.hosts[2].info.set(b"host=winbox\nos=windows\nprice_per_kwh=0.2\n");
        f.hosts[3].state = HostState::Down;
        f.hosts[3].info.set(b"host=nas-down\nos=linux\n");

        // structured os: tokens (and aliases)
        f.filter = "os:linux".into();
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box", "nas-down"]);
        f.filter = "os:mac".into();
        assert_eq!(names(&f, &order(&f, 0)), ["macbook"]);
        f.filter = "os:win".into();
        assert_eq!(names(&f, &order(&f, 0)), ["winbox"]);

        // structured tag: and # shorthand, plus plain-text tag and OS matching
        f.filter = "tag:gpu".into();
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box", "winbox"]);
        f.filter = "#prod".into();
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box", "nas-down"]);
        f.filter = "storage".into();
        assert_eq!(names(&f, &order(&f, 0)), ["nas-down"]);
        f.filter = "linux gpu".into();
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box"]);
        // short substring "in" must not spuriously match linux/windows OS names
        f.filter = "in".into();
        assert_eq!(names(&f, &order(&f, 0)), ["winbox"]);

        // structured state: tokens combined with os:/tag:
        f.filter = "state:online".into();
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box", "macbook", "winbox"]);
        f.filter = "state:down".into();
        assert_eq!(names(&f, &order(&f, 0)), ["nas-down"]);
        f.filter = "os:linux state:online".into();
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box"]);
        f.filter = "os:linux #prod state:down".into();
        assert_eq!(names(&f, &order(&f, 0)), ["nas-down"]);

        // privacy >= 1 hides tags from tag:/# and plain-text queries, but keeps os:
        f.filter = "tag:gpu".into();
        assert!(order(&f, 1).is_empty());
        f.filter = "storage".into();
        assert!(order(&f, 1).is_empty());
        f.filter = "os:macos".into();
        assert_eq!(order(&f, 1), [1]);

        // quick filter cycling: O (OS), t (tag), S (state), Esc (end_filter)
        f.filter.clear();
        assert!(f.on_key(b'O'));
        assert_eq!(f.os_filter.as_deref(), Some("linux"));
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box", "nas-down"]);
        assert!(f.on_key(b'O'));
        assert_eq!(f.os_filter.as_deref(), Some("macos"));
        assert_eq!(names(&f, &order(&f, 0)), ["macbook"]);
        assert!(f.on_key(b'O'));
        assert_eq!(f.os_filter.as_deref(), Some("windows"));
        assert!(f.on_key(b'O'));
        assert_eq!(f.os_filter, None);

        // t cycles sorted configured tags: dev, gpu, lab, prod, storage
        assert!(f.on_key(b't'));
        assert_eq!(f.tag_filter.as_deref(), Some("dev"));
        assert_eq!(names(&f, &order(&f, 0)), ["macbook"]);
        assert!(f.on_key(b't'));
        assert_eq!(f.tag_filter.as_deref(), Some("gpu"));
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box", "winbox"]);

        // S cycles state: All -> Online -> Down -> All, combining with tag_filter
        assert!(f.on_key(b'S'));
        assert_eq!(f.state_filter, StateFilter::Online);
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-box", "winbox"]);
        assert!(f.on_key(b'S'));
        assert_eq!(f.state_filter, StateFilter::Down);
        assert!(order(&f, 0).is_empty(), "no down host has tag gpu");

        // Esc clears all quick filters and search query
        assert!(f.end_filter());
        assert!(!f.has_filter());
        assert_eq!(order(&f, 0).len(), 4);

        // Regression tests for Unicode tag cycling, privacy redaction/blocking, and stale vs down parity:
        let mut f2 = Fleet::new(&[
            CfgHost { name: "paris".into(), addr: "/x".into(), tags: vec!["Équipe".into()], ..Default::default() },
            CfgHost { name: "stale-box".into(), addr: "/x".into(), tags: vec!["prod".into()], ..Default::default() },
            CfgHost { name: "down-box".into(), addr: "/x".into(), tags: vec!["prod".into()], ..Default::default() },
        ]);
        live(&mut f2, 0, "paris", 10.0, 20.0, None);
        live(&mut f2, 1, "stale-box", 10.0, 20.0, None);
        // stale live connection (rank 2): last frame older than 2 * interval_s
        f2.hosts[1].last_frame_ns = f2.hosts[1].last_frame_ns.saturating_sub(10_000_000_000);
        f2.hosts[2].state = HostState::Down;

        // Unicode tag `Équipe` cycles cleanly to `équipe` and still matches its host
        assert!(f2.on_key(b't'));
        assert_eq!(f2.tag_filter.as_deref(), Some("prod"));
        assert!(f2.on_key(b't'));
        assert_eq!(f2.tag_filter.as_deref(), Some("équipe"));
        assert_eq!(names(&f2, &order(&f2, 0)), ["paris"]);
        // quick tag filter is blocked at privacy > 0 (no membership leak)
        assert!(order(&f2, 1).is_empty());
        assert_eq!(filter_summary(&f2, 1), "#tag");
        assert!(f2.on_key(b't'));
        assert_eq!(f2.tag_filter, None);

        // saved `/` filter is redacted in filter_summary and empty_msg at privacy > 0
        f2.filter = "#customer-secret".into();
        assert_eq!(filter_summary(&f2, 1), "/filter");
        assert!(!empty_msg(&f2, 1).contains("customer-secret") && empty_msg(&f2, 1).contains("/filter"));
        f2.filter.clear();

        // quick `S` Down filter matches exact same set as `/state:down` (excludes stale)
        f2.state_filter = StateFilter::Down;
        let quick_down = names(&f2, &order(&f2, 0));
        f2.state_filter = StateFilter::All;
        f2.filter = "state:down".into();
        let query_down = names(&f2, &order(&f2, 0));
        assert_eq!(quick_down, ["down-box"]);
        assert_eq!(quick_down, query_down);
    }

    #[test]
    fn fleet_sort_by_os_cost_and_reverse_key_r_including_narrow_table_and_period_view() {
        let mut f = fleet(4);
        live(&mut f, 0, "mac-m1", 20.0, 50.0, Some(30.0));
        // whole Mac: wall = 30W -> 30*24/1000 * 0.50 = $0.36/d
        f.hosts[0].dir.set_all([("cpu", 1), ("mem.total", 1), ("mem.used", 1), ("p.sys", 1)].into_iter());
        f.hosts[0].dir.vals = vec![20, 1000, 500, 30];
        f.hosts[0].info.set(b"host=mac-m1\nos=macos\nprice_per_kwh=0.50\ncurrency=$\n");

        live(&mut f, 1, "gpu-lin", 80.0, 40.0, Some(240.0));
        // (240 + 30) / 0.9 = 300W -> 300*24/1000 * 0.40 = $2.88/d
        f.hosts[1].info.set(b"host=gpu-lin\nos=linux\nprice_per_kwh=0.40\ncurrency=$\n");

        live(&mut f, 2, "win-pc", 50.0, 70.0, Some(150.0));
        // (150 + 30) / 0.9 = 200W -> 200*24/1000 * 0.25 = $1.20/d
        f.hosts[2].info.set(b"host=win-pc\nos=windows\nprice_per_kwh=0.25\ncurrency=$\n");

        // host 3: no price and no OS -> sorts last on both Cost and OS regardless of reverse
        live(&mut f, 3, "mystery", 10.0, 10.0, Some(10.0));
        f.hosts[3].info.set(b"host=mystery\n");

        // sort by daily energy cost ($): gpu-lin ($2.88) > win-pc ($1.20) > mac-m1 ($0.36) > mystery (None)
        assert!(f.on_key(b'$'));
        assert_eq!(f.sort, Some(Col::Cost));
        assert!(!f.sort_rev);
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-lin", "win-pc", "mac-m1", "mystery"]);

        // R reverses order while keeping missing values last
        assert!(f.on_key(b'R'));
        assert!(f.sort_rev);
        assert_eq!(names(&f, &order(&f, 0)), ["mac-m1", "win-pc", "gpu-lin", "mystery"]);

        // sort by OS (o): linux < macOS < win, missing last
        assert!(f.on_key(b'o'));
        assert_eq!(f.sort, Some(Col::Os));
        assert!(!f.sort_rev);
        assert_eq!(names(&f, &order(&f, 0)), ["gpu-lin", "mac-m1", "win-pc", "mystery"]);
        assert!(f.on_key(b'R'));
        assert_eq!(names(&f, &order(&f, 0)), ["win-pc", "mac-m1", "gpu-lin", "mystery"]);

        // narrow table promotes active sort column (Cost / Os) so its heading stays visible
        f.layout = Layout::Table;
        f.on_key(b'$');
        let mut s = Screen::default();
        s.resize(40, 12);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert!(line(&s, 0).contains("cost▼"), "{}", all(&s));
        assert!(line(&s, 1).contains("gpu-lin") && line(&s, 1).contains("$2.88/d"), "{}", all(&s));

        // period view honors OS filter, $ cost sort, and R reverse
        let start = period_start(1, sys::now());
        f.hosts[0].energy = Some(Energy { start, wh: 2000.0, covered_s: 36000.0 }); // $1.00
        f.hosts[1].energy = Some(Energy { start, wh: 5000.0, covered_s: 36000.0 }); // $2.00
        f.hosts[2].energy = Some(Energy { start, wh: 1000.0, covered_s: 36000.0 }); // $0.25
        assert!(f.on_key(b'e'));
        assert!(f.on_key(b'$'));
        assert_eq!(f.psort, Some(PCol::Cost));
        let po = porder(&f, 0, 1, sys::now());
        assert_eq!(names(&f, &po.iter().map(|(i, _)| *i).collect::<Vec<_>>()), ["gpu-lin", "mac-m1", "win-pc", "mystery"]);
        assert!(f.on_key(b'R'));
        let po = porder(&f, 0, 1, sys::now());
        assert_eq!(names(&f, &po.iter().map(|(i, _)| *i).collect::<Vec<_>>()), ["win-pc", "mac-m1", "gpu-lin", "mystery"]);
        f.os_filter = Some("linux".into());
        let po = porder(&f, 0, 1, sys::now());
        assert_eq!(names(&f, &po.iter().map(|(i, _)| *i).collect::<Vec<_>>()), ["gpu-lin"]);
    }
}
