//! Time zones without a tz crate: this machine's zone (libc), UTC, fixed
//! offsets and IANA zones read from the tz database (TZif files, RFC 8536,
//! with their POSIX TZ footer rule). Answers the UTC offset at an instant,
//! local days (DST-correct), civil time, ISO 8601 times and local times
//! typed by the user.

use crate::sys::{Tm, local_tm};
use crate::timeutil::{civil_from_days, days_from_civil};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Where a client counts local days (`--tz` or config `tz`).
#[derive(Clone, Debug)]
pub enum View {
    /// each host's own time zone
    Host,
    /// this zone, for every host
    Zone(Zone),
}

impl View {
    /// `host`, or what [`Zone::parse`] takes (`local`, `UTC`, an IANA name
    /// such as `Asia/Kolkata`, an offset such as `+05:30`).
    pub fn parse(spec: &str) -> Result<View, String> {
        if spec.eq_ignore_ascii_case("host") {
            return Ok(View::Host);
        }
        Zone::parse(spec).map(View::Zone)
    }
}

static VIEW: OnceLock<View> = OnceLock::new();

/// The zone the TUI and reports show (`--tz`, else config `tz`); set once at start.
pub fn set_view(v: View) {
    let _ = VIEW.set(v);
}

/// The zone shown: this machine's (`local`) unless set.
pub fn view() -> View {
    VIEW.get().cloned().unwrap_or(View::Zone(Zone::Local))
}

/// Instants are clamped to what sys::local_tm accepts (years 0..9999), so
/// arithmetic on them and on offsets cannot overflow.
const MIN_T: i64 = -62_167_219_200 + 86400;
const MAX_T: i64 = 253_402_300_799 - 86400;
/// A TZif file is a few KiB; anything bigger is not one.
const MAX_FILE: u64 = 256 * 1024;
/// UTC offsets beyond this are refused (real ones stay within +-15 h).
const MAX_OFF: i32 = 25 * 3600;
const TZ_DIRS: [&str; 4] = ["/usr/share/zoneinfo", "/usr/lib/zoneinfo", "/usr/share/lib/zoneinfo", "/var/db/timezone/zoneinfo"];

fn clamp(t: i64) -> i64 {
    t.clamp(MIN_T, MAX_T)
}

/// A time zone: this machine's (via libc), UTC, a fixed offset in seconds
/// east of UTC, or an IANA zone's rules.
#[derive(Clone, Debug)]
pub enum Zone {
    Local,
    Utc,
    Fixed(i32),
    Tz(Arc<Rules>),
}

/// An IANA zone read from a TZif file: its transitions (64-bit data when the
/// file has it), local time types, and the POSIX TZ rule for instants after
/// the last transition.
#[derive(Debug)]
pub struct Rules {
    name: String,
    /// Transition instants, ascending.
    trans: Vec<i64>,
    /// The local time type each transition starts, an index into `types`.
    idx: Vec<u8>,
    /// (UTC offset in seconds east, is DST) of each local time type.
    types: Vec<(i32, bool)>,
    footer: Option<Posix>,
}

impl Rules {
    fn offset_at(&self, t: i64) -> i32 {
        let n = self.trans.partition_point(|&x| x <= t);
        // RFC 8536: the footer covers instants after the last transition, or
        // all of them when there are none; before the first, type 0.
        if n == self.trans.len()
            && let Some(p) = &self.footer
        {
            return p.offset_at(t);
        }
        match n {
            0 => self.types[0].0,
            n => self.types[self.idx[n - 1] as usize].0,
        }
    }
}

impl Zone {
    /// "local" (this machine's zone via libc), "UTC"/"utc"/"Z"/"GMT", a fixed
    /// offset "+05:30", "-08:00", "+0530", "+05", "UTC+05:30", "UTC-8", or an
    /// IANA name ("America/Los_Angeles", "Asia/Kolkata", "Etc/GMT+5") read from
    /// the tz database ($TZDIR, then /usr/share/zoneinfo, /usr/lib/zoneinfo,
    /// /usr/share/lib/zoneinfo, /var/db/timezone/zoneinfo). Names with "..",
    /// a leading '/' or characters other than [A-Za-z0-9/_+-] are refused.
    /// Err is a one-line message naming the spec and what is accepted.
    pub fn parse(spec: &str) -> Result<Zone, String> {
        let s = spec.trim();
        if s == "local" {
            return Ok(Zone::Local);
        }
        if ["UTC", "Z", "GMT"].iter().any(|u| s.eq_ignore_ascii_case(u)) {
            return Ok(Zone::Utc);
        }
        if let Some(off) = parse_offset(s) {
            return off.map(Zone::Fixed).ok_or_else(|| format!("bad UTC offset \"{spec}\": use +HH:MM, +HHMM or +HH, from -23:59 to +23:59"));
        }
        let accepted = "use local, UTC, an offset like +05:30 or an IANA name like America/Los_Angeles";
        if !valid_name(s) {
            return Err(format!("unknown time zone \"{spec}\": {accepted}"));
        }
        match load(s) {
            Ok(Some(r)) => Ok(Zone::Tz(Arc::new(r))),
            Ok(None) if tz_dirs().iter().any(|d| d.is_dir()) => Err(format!("unknown time zone \"{spec}\": {accepted}")),
            Ok(None) => Err(format!("time zone \"{spec}\": IANA names need a tz database, which this system lacks; use local, UTC or an offset like +05:30")),
            Err(e) => Err(format!("time zone \"{spec}\": {e}")),
        }
    }

    /// The zone an info answer describes: its IANA name when this machine's
    /// tz database knows it, else the fixed offset; None when neither.
    pub fn of_host(name: Option<&str>, offset: Option<i32>) -> Option<Zone> {
        if let Some(z) = name.filter(|n| n.trim() != "local").and_then(|n| Zone::parse(n).ok()) {
            return Some(z);
        }
        offset.filter(|o| o.unsigned_abs() <= MAX_OFF.unsigned_abs()).map(Zone::Fixed)
    }

    /// "local", "UTC", "+05:30" (with seconds, "+00:01:15", when the offset
    /// is not whole minutes), or the IANA name.
    pub fn label(&self) -> String {
        match self {
            Zone::Local => "local".into(),
            Zone::Utc => "UTC".into(),
            Zone::Fixed(o) => fmt_offset(*o),
            Zone::Tz(r) => r.name.clone(),
        }
    }

    /// UTC offset in seconds east at instant t.
    pub fn offset_at(&self, t: i64) -> i32 {
        let t = clamp(t);
        match self {
            Zone::Local => {
                // (in i64: a time the C library cannot convert, as on
                // Windows past 3000, can leave the fields unset)
                let tm = local_tm(t);
                let secs = i64::from(tm.hour) * 3600 + i64::from(tm.min) * 60 + i64::from(tm.sec);
                let local = days_from_civil(tm.year.into(), tm.mon.into(), tm.mday.into()).saturating_mul(86400).saturating_add(secs);
                local.saturating_sub(t).clamp(-i64::from(MAX_OFF), i64::from(MAX_OFF)) as i32
            }
            Zone::Utc => 0,
            Zone::Fixed(o) => *o,
            Zone::Tz(r) => r.offset_at(t),
        }
    }

    /// Civil time at t.
    pub fn civil(&self, t: i64) -> Tm {
        let t = clamp(t);
        if let Zone::Local = self {
            return local_tm(t);
        }
        let l = t + i64::from(self.offset_at(t));
        let (y, m, d) = civil_from_days(l.div_euclid(86400));
        let s = l.rem_euclid(86400) as u32;
        Tm { year: y as i32, mon: m as u32, mday: d as u32, hour: s / 3600, min: s / 60 % 60, sec: s % 60 }
    }

    /// "YYYY-MM-DD" of t's local day.
    #[cfg(test)]
    pub fn date(&self, t: i64) -> String {
        let c = self.civil(t);
        format!("{:04}-{:02}-{:02}", c.year, c.mon, c.mday)
    }

    /// The first instant of t's local day: local midnight, or the transition
    /// instant when a DST change skips midnight.
    #[cfg(test)]
    pub fn day_start(&self, t: i64) -> i64 {
        let c = self.civil(t);
        self.utc_of(c.year.into(), c.mon, c.mday, 0, 0, 0).min(clamp(t))
    }

    /// The first instant of the local day n calendar days after (n > 0) or
    /// before (n < 0) t's day. Counts calendar days, not 86400 s, so it is
    /// never off by one near DST changes.
    pub fn day_start_add(&self, t: i64, n: i64) -> i64 {
        let c = self.civil(t);
        let days = days_from_civil(c.year.into(), c.mon.into(), c.mday.into()) + n.clamp(-4_000_000, 4_000_000);
        let (y, m, d) = civil_from_days(days);
        self.utc_of(y, m as u32, d as u32, 0, 0, 0)
    }

    /// The UTC instant of a local civil time: the earlier one when it occurs
    /// twice (fall back), the first instant after the gap when it does not
    /// occur (spring forward). Years are clamped to 0..9999.
    pub fn utc_of(&self, y: i64, mon: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        let local =
            days_from_civil(y.clamp(0, 9999), i64::from(mon.clamp(1, 12)), i64::from(d)) * 86400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s);
        let local = clamp(local);
        // The instant is local minus an offset in effect within a day of it;
        // with at most one transition nearby, these are the candidates.
        let offs = [self.offset_at(local - 86400), self.offset_at(local), self.offset_at(local + 86400)];
        let cands = offs.map(|o| local - i64::from(o));
        let valid = cands.iter().zip(offs).filter(|&(&c, o)| self.offset_at(c) == o).map(|(&c, _)| c).min();
        if let Some(c) = valid {
            return c;
        }
        // A gap: the first instant whose local time is at or after `local`.
        let (mut lo, mut hi) = (*cands.iter().min().unwrap_or(&local), *cands.iter().max().unwrap_or(&local));
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if mid + i64::from(self.offset_at(mid)) >= local {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        lo
    }

    /// "2026-12-12T14:05:09-08:00": ISO 8601 / RFC 3339 with the offset,
    /// "+00:00" for UTC. An offset that is not whole minutes (local mean time
    /// before about 1900) is written with its seconds, "+00:01:15", so the
    /// time stays exact.
    pub fn iso(&self, t: i64) -> String {
        let c = self.civil(t);
        format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}", c.year, c.mon, c.mday, c.hour, c.min, c.sec, fmt_offset(self.offset_at(t)))
    }

    /// "YYYY-MM-DD" or "YYYY-MM-DD[T ]HH:MM[:SS]" read as civil time in this
    /// zone -> Unix seconds; None when malformed.
    pub fn parse_local(&self, s: &str) -> Option<i64> {
        let b = s.as_bytes();
        let n = |r: std::ops::Range<usize>| s.get(r).filter(|t| t.bytes().all(|c| c.is_ascii_digit()))?.parse::<u32>().ok();
        if !matches!(b.len(), 10 | 16 | 19) || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
        let (mut h, mut mi, mut se) = (0, 0, 0);
        if b.len() > 10 {
            if !matches!(b[10], b'T' | b' ') || b[13] != b':' {
                return None;
            }
            (h, mi) = (n(11..13)?, n(14..16)?);
            if b.len() == 19 {
                if b[16] != b':' {
                    return None;
                }
                se = n(17..19)?;
            }
        }
        let y = i64::from(y);
        if !(1..=12).contains(&mo) || d < 1 || i64::from(d) > month_len(y, mo.into()) || h > 23 || mi > 59 || se > 59 {
            return None;
        }
        Some(self.utc_of(y, mo, d, h, mi, se))
    }
}

/// Civil times of many instants in a row: the zone is asked once a minute,
/// whose seconds count up (but in a zone whose offset has odd seconds). A
/// change of offset inside a minute, which no zone has had since 1972,
/// shows from the next one on.
pub struct MinuteClock {
    zone: Zone,
    min: i64,
    tm: Tm,
    offset: String,
    whole: bool,
}

impl MinuteClock {
    pub fn new(zone: Zone) -> MinuteClock {
        MinuteClock { zone, min: i64::MIN, tm: Tm { year: 0, mon: 0, mday: 0, hour: 0, min: 0, sec: 0 }, offset: String::new(), whole: false }
    }

    /// The civil time at `t`.
    pub fn at(&mut self, t: i64) -> Tm {
        let min = t.div_euclid(60);
        let sec = t.rem_euclid(60) as u32;
        if !self.whole || min != self.min {
            self.tm = self.zone.civil(t);
            self.offset = fmt_offset(self.zone.offset_at(t));
            self.min = min;
            self.whole = self.tm.sec == sec;
            return self.tm;
        }
        Tm { sec, ..self.tm }
    }

    /// The UTC offset ("+05:30") at the last instant asked.
    pub fn offset(&self) -> &str {
        &self.offset
    }
}

/// "+05:30", "-08:00", or "+00:01:15" when not whole minutes.
fn fmt_offset(o: i32) -> String {
    let sign = if o < 0 { '-' } else { '+' };
    let a = o.unsigned_abs();
    if a.is_multiple_of(60) { format!("{sign}{:02}:{:02}", a / 3600, a / 60 % 60) } else { format!("{sign}{:02}:{:02}:{:02}", a / 3600, a / 60 % 60, a % 60) }
}

fn month_len(y: i64, m: i64) -> i64 {
    days_from_civil(y + m / 12, m % 12 + 1, 1) - days_from_civil(y, m, 1)
}

/// A fixed offset spec: None when `s` is not one, Some(None) when it is one
/// but malformed or out of range.
fn parse_offset(s: &str) -> Option<Option<i32>> {
    let body = match s.get(..3) {
        Some(p) if p.eq_ignore_ascii_case("UTC") || p.eq_ignore_ascii_case("GMT") => &s[3..],
        _ => s,
    };
    let sign = match body.as_bytes().first() {
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return None,
    };
    let r = &body[1..];
    let digits =
        |x: &str, n: std::ops::RangeInclusive<usize>| (n.contains(&x.len()) && x.bytes().all(|c| c.is_ascii_digit())).then(|| x.parse::<i32>().ok()).flatten();
    let hm = match r.split_once(':') {
        Some((h, m)) => digits(h, 1..=2).zip(digits(m, 2..=2)),
        None if r.len() == 4 => digits(r.get(..2)?, 2..=2).zip(digits(r.get(2..)?, 2..=2)),
        None => digits(r, 1..=2).map(|h| (h, 0)),
    };
    Some(hm.filter(|&(h, m)| h <= 23 && m <= 59).map(|(h, m)| sign * (h * 3600 + m * 60)))
}

/// An IANA-style name: [A-Za-z0-9/_+-], no "..", no leading '/'.
fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 255 && !s.starts_with('/') && !s.contains("..") && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"/_+-".contains(&c))
}

fn tz_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = crate::sys::getenv("TZDIR").into_iter().map(PathBuf::from).collect();
    v.extend(TZ_DIRS.iter().map(PathBuf::from));
    v
}

/// The TZif file of a (valid) zone name in the tz database.
fn find_file(name: &str) -> Option<PathBuf> {
    tz_dirs().into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// Read and parse a zone's TZif file: Ok(None) when no tz database has it.
fn load(name: &str) -> Result<Option<Rules>, String> {
    let Some(path) = find_file(name) else { return Ok(None) };
    let data = read_bounded(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_tzif(name, &data).map(Some).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut v = Vec::new();
    f.take(MAX_FILE + 1).read_to_end(&mut v).map_err(|e| e.to_string())?;
    if v.len() as u64 > MAX_FILE {
        return Err("larger than 256 KiB, not a TZif file".into());
    }
    Ok(v)
}

// ---------------------------------------------------------------- TZif

struct Counts {
    isut: usize,
    isstd: usize,
    leap: usize,
    time: usize,
    typ: usize,
    chars: usize,
}

impl Counts {
    /// Bytes of the data block after the header, with `tsize`-byte times.
    fn block_len(&self, tsize: usize) -> Option<usize> {
        let t = self.time.checked_mul(tsize + 1)?;
        let l = self.leap.checked_mul(tsize + 4)?;
        t.checked_add(self.typ.checked_mul(6)?)?.checked_add(self.chars)?.checked_add(l)?.checked_add(self.isstd)?.checked_add(self.isut)
    }
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], i: usize) -> Option<i64> {
    Some(i64::from_be_bytes(b.get(i..i + 8)?.try_into().ok()?))
}

/// A TZif header at `at`: (version byte, counts).
fn header(b: &[u8], at: usize) -> Result<(u8, Counts), String> {
    if b.len() < at.saturating_add(44) {
        return Err("truncated TZif header".into());
    }
    if b.get(at..at + 4) != Some(b"TZif") {
        return Err("not a TZif file".into());
    }
    let n = |k: usize| be32(b, at + 20 + 4 * k).map(|v| v as usize).ok_or("truncated TZif header");
    let version = *b.get(at + 4).ok_or("truncated TZif header")?;
    Ok((version, Counts { isut: n(0)?, isstd: n(1)?, leap: n(2)?, time: n(3)?, typ: n(4)?, chars: n(5)? }))
}

/// Parse a TZif file (versions 1 to 4; the 64-bit block and footer of
/// version 2 and later). Leap-second records are skipped.
fn parse_tzif(name: &str, b: &[u8]) -> Result<Rules, String> {
    let (version, c1) = header(b, 0)?;
    if version != 0 && version < b'2' {
        return Err(format!("unknown TZif version {version}"));
    }
    let v1_len = c1.block_len(4).ok_or("bad TZif counts")?;
    let (c, at, tsize) = if version >= b'2' {
        let at2 = 44usize.checked_add(v1_len).ok_or("bad TZif counts")?;
        let (_, c2) = header(b, at2)?;
        (c2, at2 + 44, 8) // header() checked at2 + 44 <= b.len()
    } else {
        (c1, 44, 4)
    };
    let len = c.block_len(tsize).ok_or("bad TZif counts")?;
    let end = at.checked_add(len).filter(|&e| e <= b.len()).ok_or("truncated TZif data")?;
    if c.typ == 0 || c.typ > 256 {
        return Err("bad TZif type count".into());
    }
    let mut trans = Vec::with_capacity(c.time);
    for k in 0..c.time {
        let t = if tsize == 8 { be64(b, at + 8 * k) } else { be32(b, at + 4 * k).map(|v| i64::from(v as i32)) };
        let t = t.ok_or("truncated TZif data")?;
        if trans.last().is_some_and(|&p| p >= t) {
            return Err("TZif transitions out of order".into());
        }
        trans.push(t);
    }
    let ia = at + c.time * tsize;
    let idx = b.get(ia..ia + c.time).ok_or("truncated TZif data")?.to_vec();
    if idx.iter().any(|&i| usize::from(i) >= c.typ) {
        return Err("bad TZif type index".into());
    }
    let ta = ia + c.time;
    let mut types = Vec::with_capacity(c.typ);
    for k in 0..c.typ {
        let p = ta + 6 * k;
        let off = be32(b, p).ok_or("truncated TZif data")? as i32;
        let dst = *b.get(p + 4).ok_or("truncated TZif data")?;
        if off.unsigned_abs() > MAX_OFF.unsigned_abs() || dst > 1 {
            return Err("bad TZif local time type".into());
        }
        types.push((off, dst == 1));
    }
    let footer = if version >= b'2' {
        let rest = &b[end..];
        if rest.first() != Some(&b'\n') {
            return Err("missing TZif footer".into());
        }
        let nl = rest[1..].iter().position(|&x| x == b'\n').ok_or("unterminated TZif footer")?;
        let s = std::str::from_utf8(&rest[1..1 + nl]).map_err(|_| "bad TZif footer")?;
        if s.is_empty() { None } else { Some(parse_posix(s).ok_or_else(|| format!("bad TZif footer \"{s}\""))?) }
    } else {
        None
    };
    Ok(Rules { name: name.to_string(), trans, idx, types, footer })
}

// ---------------------------------------------------------------- POSIX TZ rules

/// A POSIX TZ rule: the standard offset (seconds east) and the DST part.
#[derive(Clone, Debug, PartialEq)]
struct Posix {
    std: i32,
    dst: Option<Dst>,
}

/// DST: its offset (seconds east) and when it starts and ends (a day rule
/// and seconds after that day's midnight, local time before the change).
#[derive(Clone, Debug, PartialEq)]
struct Dst {
    off: i32,
    start: (DayRule, i32),
    end: (DayRule, i32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DayRule {
    /// Jn: day 1..=365, February 29 never counted.
    Julian1(u16),
    /// n: day 0..=365, February 29 counted.
    Julian0(u16),
    /// Mm.w.d: weekday d (0 = Sunday) of week w (5 = last) of month m.
    Mwd(u8, u8, u8),
}

impl DayRule {
    /// Days since 1970-01-01 of this rule's day in year y.
    fn day(self, y: i64) -> i64 {
        let jan1 = days_from_civil(y, 1, 1);
        match self {
            DayRule::Julian1(n) => {
                let leap = month_len(y, 2) == 29;
                jan1 + i64::from(n) - 1 + i64::from(leap && n >= 60)
            }
            DayRule::Julian0(n) => jan1 + i64::from(n),
            DayRule::Mwd(m, w, d) => {
                let (m, w, d) = (i64::from(m), i64::from(w), i64::from(d));
                let first = days_from_civil(y, m, 1);
                let len = month_len(y, m);
                // 1970-01-01 was a Thursday (4)
                let mut x = (d - (first + 4)).rem_euclid(7) + (w - 1) * 7;
                while x >= len {
                    x -= 7;
                }
                first + x
            }
        }
    }
}

impl Posix {
    fn offset_at(&self, t: i64) -> i32 {
        let Some(d) = &self.dst else { return self.std };
        let y = civil_from_days((t + i64::from(self.std)).div_euclid(86400)).0;
        // The last change at or before t among those of the years around it;
        // on a tie (DST all year) DST wins.
        let mut best: Option<(i64, bool)> = None;
        for yy in y - 1..=y + 1 {
            let start = d.start.0.day(yy) * 86400 + i64::from(d.start.1) - i64::from(self.std);
            let end = d.end.0.day(yy) * 86400 + i64::from(d.end.1) - i64::from(d.off);
            for ev in [(start, true), (end, false)] {
                if ev.0 <= t && best.is_none_or(|b| ev > b) {
                    best = Some(ev);
                }
            }
        }
        if best.is_some_and(|b| b.1) { d.off } else { self.std }
    }
}

struct Cur<'a> {
    b: &'a [u8],
    i: usize,
}

impl Cur<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        self.i += usize::from(hit);
        hit
    }

    /// 1 to `max` digits.
    fn num(&mut self, max: usize) -> Option<i32> {
        let start = self.i;
        while self.i - start < max && self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        std::str::from_utf8(&self.b[start..self.i]).ok().filter(|s| !s.is_empty())?.parse().ok()
    }

    /// A zone abbreviation: "PST" or "<+0530>".
    fn name(&mut self) -> Option<()> {
        let start = self.i;
        if self.eat(b'<') {
            while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'-') {
                self.i += 1;
            }
            return (self.i > start + 1 && self.eat(b'>')).then_some(());
        }
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.i += 1;
        }
        (self.i - start >= 3).then_some(())
    }

    /// [+-]hh[:mm[:ss]] in seconds, at most `max_h` hours.
    fn hms(&mut self, max_h: i32) -> Option<i32> {
        let sign = if self.eat(b'-') {
            -1
        } else {
            self.eat(b'+');
            1
        };
        let h = self.num(3).filter(|&h| h <= max_h)?;
        let mut v = h * 3600;
        if self.eat(b':') {
            v += self.num(2).filter(|&m| m < 60)? * 60;
            if self.eat(b':') {
                v += self.num(2).filter(|&s| s < 60)?;
            }
        }
        (v <= max_h * 3600).then_some(sign * v)
    }

    /// A day rule and its time ("/time", 02:00 by default; RFC 8536 allows
    /// -167 to 167 hours).
    fn rule(&mut self) -> Option<(DayRule, i32)> {
        let day = if self.eat(b'J') {
            DayRule::Julian1(self.num(3).filter(|n| (1..=365).contains(n))? as u16)
        } else if self.eat(b'M') {
            let m = self.num(2).filter(|n| (1..=12).contains(n))?;
            self.eat(b'.').then_some(())?;
            let w = self.num(1).filter(|n| (1..=5).contains(n))?;
            self.eat(b'.').then_some(())?;
            let d = self.num(1).filter(|n| (0..=6).contains(n))?;
            DayRule::Mwd(m as u8, w as u8, d as u8)
        } else {
            DayRule::Julian0(self.num(3).filter(|n| (0..=365).contains(n))? as u16)
        };
        let time = if self.eat(b'/') { self.hms(167)? } else { 7200 };
        Some((day, time))
    }
}

/// Parse a POSIX TZ string: `std offset [dst [offset] [,start[/time],end[/time]]]`.
/// A DST part without dates gets the US rule (M3.2.0,M11.1.0), as glibc does.
fn parse_posix(s: &str) -> Option<Posix> {
    let mut p = Cur { b: s.as_bytes(), i: 0 };
    p.name()?;
    // POSIX offsets are west of UTC
    let std = -p.hms(24)?;
    if p.peek().is_none() {
        return Some(Posix { std, dst: None });
    }
    p.name()?;
    let off = if matches!(p.peek(), Some(b'+' | b'-' | b'0'..=b'9')) { -p.hms(24)? } else { std + 3600 };
    let (start, end) = if p.eat(b',') {
        let start = p.rule()?;
        p.eat(b',').then_some(())?;
        (start, p.rule()?)
    } else {
        ((DayRule::Mwd(3, 2, 0), 7200), (DayRule::Mwd(11, 1, 0), 7200))
    };
    if p.peek().is_some() {
        return None;
    }
    Some(Posix { std, dst: Some(Dst { off, start, end }) })
}

/// The fuzz target `tzif`: `data` as a zone file, then as a POSIX TZ rule.
/// A zone that loads gives sane offsets, and times that read back, at any
/// instant.
#[cfg(any(test, fuzzing))]
pub fn fuzz_input(data: &[u8]) {
    let sane = |o: i32| assert!(o.unsigned_abs() <= MAX_OFF.unsigned_abs(), "offset {o}");
    if let Some(p) = std::str::from_utf8(data).ok().and_then(parse_posix) {
        for t in [MIN_T, 0, 1_800_000_000, MAX_T] {
            sane(p.offset_at(t));
        }
    }
    let Ok(r) = parse_tzif("fuzz", data) else { return };
    let mut at = vec![i64::MIN, MIN_T, 0, 1_772_953_200, 1_800_000_000, MAX_T, i64::MAX];
    at.extend(r.trans.iter().take(64).flat_map(|&t| [t.saturating_sub(1), t]));
    let z = Zone::Tz(Arc::new(r));
    for t in at {
        sane(z.offset_at(t));
        let c = z.civil(t);
        assert!(c.hour < 24 && c.min < 60 && c.sec < 60 && (1..=12).contains(&c.mon) && (1..=31).contains(&c.mday), "{c:?}");
        // the clock, asked earlier in the same minute (and at the same offset)
        let (t, mut clock) = (clamp(t), MinuteClock::new(z.clone()));
        let first = t - t.rem_euclid(60);
        if z.offset_at(first) == z.offset_at(t) {
            clock.at(first);
        }
        let k = clock.at(t);
        assert_eq!((k.year, k.mon, k.mday, k.hour, k.min, k.sec), (c.year, c.mon, c.mday, c.hour, c.min, c.sec));
        let _ = (z.iso(t), z.day_start_add(t, 1), z.day_start_add(t, i64::MIN));
        assert!(z.parse_local("2026-03-08T02:30:00").is_some());
    }
}

/// Zone files and rules for the fuzz target.
#[cfg(all(test, feature = "storage"))]
pub fn fuzz_seeds() -> Vec<Vec<u8>> {
    let mut v = vec![tests::slim("PST8PDT,M3.2.0,M11.1.0"), tests::slim("<+0530>-5:30"), tests::slim("")];
    // version 1: 32-bit times, no footer
    let mut v1 = tests::slim("");
    v1[4] = 0;
    v1.truncate(44 + 6 + 4);
    v.push(v1);
    // two transitions between two types
    let mut two = Vec::new();
    for size in [4usize, 8] {
        two.extend(b"TZif2");
        two.extend([0u8; 15]);
        for n in [0u32, 0, 0, 2, 2, 8] {
            two.extend(n.to_be_bytes());
        }
        for t in [1_772_953_200i64, 1_793_512_800] {
            two.extend(&t.to_be_bytes()[8 - size..]);
        }
        two.extend([1, 0]);
        for (off, dst) in [(-18000i32, 0u8), (-14400, 1)] {
            two.extend(off.to_be_bytes());
            two.extend([dst, 4 * dst]);
        }
        two.extend(b"EST\0EDT\0");
    }
    two.extend(b"\nEST5EDT,M3.2.0,M11.1.0\n");
    v.push(two);
    v.push(b"NZST-12NZDT,M9.5.0,M4.1.0/3".to_vec());
    v
}

// ---------------------------------------------------------------- the machine's zone

/// The name of the zone a zoneinfo path names: the part after "zoneinfo/",
/// without a "posix/" or "right/" prefix; None when it is not a valid name.
#[cfg(unix)]
fn name_of_path(p: &str) -> Option<String> {
    let n = &p[p.rfind("zoneinfo/")? + 9..];
    let n = n.strip_prefix("posix/").or_else(|| n.strip_prefix("right/")).unwrap_or(n);
    valid_name(n).then(|| n.to_string())
}

/// CLDR `windowsZones.xml` default (`territory="001"`) mapping from Windows
/// `TimeZoneKeyName` to canonical IANA time zone names, sorted by key for
/// binary search.
const WINDOWS_ZONES: &[(&str, &str)] = &[
    ("AUS Central Standard Time", "Australia/Darwin"),
    ("AUS Eastern Standard Time", "Australia/Sydney"),
    ("Afghanistan Standard Time", "Asia/Kabul"),
    ("Alaskan Standard Time", "America/Anchorage"),
    ("Alberta Standard Time", "America/Edmonton"),
    ("Aleutian Standard Time", "America/Adak"),
    ("Altai Standard Time", "Asia/Barnaul"),
    ("Arab Standard Time", "Asia/Riyadh"),
    ("Arabian Standard Time", "Asia/Dubai"),
    ("Arabic Standard Time", "Asia/Baghdad"),
    ("Argentina Standard Time", "America/Argentina/Buenos_Aires"),
    ("Astrakhan Standard Time", "Europe/Astrakhan"),
    ("Atlantic Standard Time", "America/Halifax"),
    ("Aus Central W. Standard Time", "Australia/Eucla"),
    ("Azerbaijan Standard Time", "Asia/Baku"),
    ("Azores Standard Time", "Atlantic/Azores"),
    ("Bahia Standard Time", "America/Bahia"),
    ("Bangladesh Standard Time", "Asia/Dhaka"),
    ("Belarus Standard Time", "Europe/Minsk"),
    ("Bougainville Standard Time", "Pacific/Bougainville"),
    ("British Columbia Standard Time", "America/Vancouver"),
    ("Canada Central Standard Time", "America/Regina"),
    ("Cape Verde Standard Time", "Atlantic/Cape_Verde"),
    ("Caucasus Standard Time", "Asia/Yerevan"),
    ("Cen. Australia Standard Time", "Australia/Adelaide"),
    ("Central America Standard Time", "America/Guatemala"),
    ("Central Asia Standard Time", "Asia/Bishkek"),
    ("Central Brazilian Standard Time", "America/Cuiaba"),
    ("Central Europe Standard Time", "Europe/Budapest"),
    ("Central European Standard Time", "Europe/Warsaw"),
    ("Central Pacific Standard Time", "Pacific/Guadalcanal"),
    ("Central Standard Time", "America/Chicago"),
    ("Central Standard Time (Mexico)", "America/Mexico_City"),
    ("Chatham Islands Standard Time", "Pacific/Chatham"),
    ("China Standard Time", "Asia/Shanghai"),
    ("Coordinated Universal Time", "UTC"),
    ("Cuba Standard Time", "America/Havana"),
    ("Dateline Standard Time", "Etc/GMT+12"),
    ("E. Africa Standard Time", "Africa/Nairobi"),
    ("E. Australia Standard Time", "Australia/Brisbane"),
    ("E. Europe Standard Time", "Europe/Chisinau"),
    ("E. South America Standard Time", "America/Sao_Paulo"),
    ("Easter Island Standard Time", "Pacific/Easter"),
    ("Eastern Standard Time", "America/New_York"),
    ("Eastern Standard Time (Mexico)", "America/Cancun"),
    ("Egypt Standard Time", "Africa/Cairo"),
    ("Ekaterinburg Standard Time", "Asia/Yekaterinburg"),
    ("FLE Standard Time", "Europe/Kyiv"),
    ("Fiji Standard Time", "Pacific/Fiji"),
    ("GMT Standard Time", "Europe/London"),
    ("GTB Standard Time", "Europe/Bucharest"),
    ("Georgian Standard Time", "Asia/Tbilisi"),
    ("Greenland Standard Time", "America/Nuuk"),
    ("Greenwich Standard Time", "Atlantic/Reykjavik"),
    ("Haiti Standard Time", "America/Port-au-Prince"),
    ("Hawaiian Standard Time", "Pacific/Honolulu"),
    ("India Standard Time", "Asia/Kolkata"),
    ("Iran Standard Time", "Asia/Tehran"),
    ("Israel Standard Time", "Asia/Jerusalem"),
    ("Jordan Standard Time", "Asia/Amman"),
    ("Kaliningrad Standard Time", "Europe/Kaliningrad"),
    ("Kamchatka Standard Time", "Asia/Kamchatka"),
    ("Korea Standard Time", "Asia/Seoul"),
    ("Libya Standard Time", "Africa/Tripoli"),
    ("Line Islands Standard Time", "Pacific/Kiritimati"),
    ("Lord Howe Standard Time", "Australia/Lord_Howe"),
    ("Magadan Standard Time", "Asia/Magadan"),
    ("Magallanes Standard Time", "America/Punta_Arenas"),
    ("Manitoba Standard Time", "America/Winnipeg"),
    ("Marquesas Standard Time", "Pacific/Marquesas"),
    ("Mauritius Standard Time", "Indian/Mauritius"),
    ("Mid-Atlantic Standard Time", "Etc/GMT+2"),
    ("Middle East Standard Time", "Asia/Beirut"),
    ("Montevideo Standard Time", "America/Montevideo"),
    ("Morocco Standard Time", "Africa/Casablanca"),
    ("Mountain Standard Time", "America/Denver"),
    ("Mountain Standard Time (Mexico)", "America/Mazatlan"),
    ("Myanmar Standard Time", "Asia/Yangon"),
    ("N. Central Asia Standard Time", "Asia/Novosibirsk"),
    ("Namibia Standard Time", "Africa/Windhoek"),
    ("Nepal Standard Time", "Asia/Kathmandu"),
    ("New Zealand Standard Time", "Pacific/Auckland"),
    ("Newfoundland Standard Time", "America/St_Johns"),
    ("Norfolk Standard Time", "Pacific/Norfolk"),
    ("North Asia East Standard Time", "Asia/Irkutsk"),
    ("North Asia Standard Time", "Asia/Krasnoyarsk"),
    ("North Korea Standard Time", "Asia/Pyongyang"),
    ("Omsk Standard Time", "Asia/Omsk"),
    ("Pacific SA Standard Time", "America/Santiago"),
    ("Pacific Standard Time", "America/Los_Angeles"),
    ("Pacific Standard Time (Mexico)", "America/Tijuana"),
    ("Pakistan Standard Time", "Asia/Karachi"),
    ("Paraguay Standard Time", "America/Asuncion"),
    ("Qyzylorda Standard Time", "Asia/Qyzylorda"),
    ("Romance Standard Time", "Europe/Paris"),
    ("Russia Time Zone 10", "Asia/Srednekolymsk"),
    ("Russia Time Zone 11", "Asia/Kamchatka"),
    ("Russia Time Zone 3", "Europe/Samara"),
    ("Russian Standard Time", "Europe/Moscow"),
    ("SA Eastern Standard Time", "America/Cayenne"),
    ("SA Pacific Standard Time", "America/Bogota"),
    ("SA Western Standard Time", "America/La_Paz"),
    ("SE Asia Standard Time", "Asia/Bangkok"),
    ("Saint Pierre Standard Time", "America/Miquelon"),
    ("Sakhalin Standard Time", "Asia/Sakhalin"),
    ("Samoa Standard Time", "Pacific/Apia"),
    ("Sao Tome Standard Time", "Africa/Sao_Tome"),
    ("Saratov Standard Time", "Europe/Saratov"),
    ("Singapore Standard Time", "Asia/Singapore"),
    ("South Africa Standard Time", "Africa/Johannesburg"),
    ("South Sudan Standard Time", "Africa/Juba"),
    ("Sri Lanka Standard Time", "Asia/Colombo"),
    ("Sudan Standard Time", "Africa/Khartoum"),
    ("Syria Standard Time", "Asia/Damascus"),
    ("Taipei Standard Time", "Asia/Taipei"),
    ("Tasmania Standard Time", "Australia/Hobart"),
    ("Tocantins Standard Time", "America/Araguaina"),
    ("Tokyo Standard Time", "Asia/Tokyo"),
    ("Tomsk Standard Time", "Asia/Tomsk"),
    ("Tonga Standard Time", "Pacific/Tongatapu"),
    ("Transbaikal Standard Time", "Asia/Chita"),
    ("Turkey Standard Time", "Europe/Istanbul"),
    ("Turks And Caicos Standard Time", "America/Grand_Turk"),
    ("US Eastern Standard Time", "America/Indiana/Indianapolis"),
    ("US Mountain Standard Time", "America/Phoenix"),
    ("UTC", "UTC"),
    ("UTC+12", "Etc/GMT-12"),
    ("UTC+13", "Etc/GMT-13"),
    ("UTC-02", "Etc/GMT+2"),
    ("UTC-08", "Etc/GMT+8"),
    ("UTC-09", "Etc/GMT+9"),
    ("UTC-11", "Etc/GMT+11"),
    ("Ulaanbaatar Standard Time", "Asia/Ulaanbaatar"),
    ("Venezuela Standard Time", "America/Caracas"),
    ("Vladivostok Standard Time", "Asia/Vladivostok"),
    ("Volgograd Standard Time", "Europe/Volgograd"),
    ("W. Australia Standard Time", "Australia/Perth"),
    ("W. Central Africa Standard Time", "Africa/Lagos"),
    ("W. Europe Standard Time", "Europe/Berlin"),
    ("W. Mongolia Standard Time", "Asia/Hovd"),
    ("West Asia Standard Time", "Asia/Tashkent"),
    ("West Bank Standard Time", "Asia/Hebron"),
    ("West Pacific Standard Time", "Pacific/Port_Moresby"),
    ("Yakutsk Standard Time", "Asia/Yakutsk"),
    ("Yukon Standard Time", "America/Whitehorse"),
];

/// Map a Windows `TimeZoneKeyName` (e.g. `"Pacific Standard Time"`) to its
/// canonical CLDR IANA time zone name (e.g. `"America/Los_Angeles"`).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_tz_to_iana(win_key: &str) -> Option<&'static str> {
    let key = win_key.trim();
    if key.is_empty() {
        return None;
    }
    WINDOWS_ZONES.binary_search_by_key(&key, |&(k, _)| k).ok().map(|i| WINDOWS_ZONES[i].1)
}

/// Resolve the Windows machine zone from an optional `TZ` environment value,
/// `DynamicDaylightTimeDisabled`, and the `TimeZoneKeyName` / `StandardName`
/// returned by `GetDynamicTimeZoneInformation`.
///
/// Windows UCRT `localtime_s` does not interpret IANA zone names or Windows
/// zone keys in `$TZ`, so any non-empty `$TZ` override leaves `tz=` unset and
/// lets clients fall back to `tz_offset` (matching `localtime_s`). Likewise,
/// when automatic DST is disabled (`dst_disabled == true`), omitting `tz=`
/// keeps clients on the fixed standard offset instead of applying DST rules.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_zone_name_from(tz_env: Option<&str>, key: Option<&str>, std_name: Option<&str>, dst_disabled: bool) -> Option<String> {
    if tz_env.is_some_and(|raw| !raw.trim().is_empty()) || dst_disabled {
        return None;
    }
    key.and_then(windows_tz_to_iana).or_else(|| std_name.and_then(windows_tz_to_iana)).map(str::to_string)
}

/// This machine's IANA zone name: on Unix, `$TZ` when it names one (a leading
/// `:` is stripped; a path containing `zoneinfo/` gives the part after it),
/// else the target of the `/etc/localtime` symlink after `.../zoneinfo/`, else
/// `/etc/timezone`'s first line (Debian); on Windows, the `TimeZoneKeyName`
/// from `GetDynamicTimeZoneInformation` mapped via CLDR `windowsZones.xml`
/// (omitted when `$TZ` is set or automatic DST is disabled so clients use the
/// exact `tz_offset` reported by UCRT `localtime_s`). None when unknown.
pub fn machine_zone_name() -> Option<String> {
    #[cfg(windows)]
    {
        let tz_env = crate::sys::getenv("TZ");
        if tz_env.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            return None;
        }
        // SAFETY: plain old data; zeroed DYNAMIC_TIME_ZONE_INFORMATION is valid.
        let mut info: crate::win::ffi::DYNAMIC_TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: valid out-pointer to DYNAMIC_TIME_ZONE_INFORMATION.
        if unsafe { crate::win::ffi::GetDynamicTimeZoneInformation(&mut info) } == crate::win::ffi::TIME_ZONE_ID_INVALID {
            return None;
        }
        let key = crate::win::from_wide(&info.TimeZoneKeyName);
        let std_name = crate::win::from_wide(&info.StandardName);
        windows_zone_name_from(None, Some(&key), Some(&std_name), info.DynamicDaylightTimeDisabled != 0)
    }
    #[cfg(unix)]
    {
        if let Some(tz) = crate::sys::getenv("TZ") {
            let tz = tz.strip_prefix(':').unwrap_or(&tz);
            if tz != "/etc/localtime" {
                if tz.contains("zoneinfo/") {
                    return name_of_path(tz);
                }
                return (valid_name(tz) && find_file(tz).is_some()).then(|| tz.to_string());
            }
        }
        if let Ok(target) = std::fs::read_link("/etc/localtime") {
            return name_of_path(&target.to_string_lossy());
        }
        let line = crate::sys::read_small("/etc/timezone")?;
        let name = line.lines().next()?.trim();
        valid_name(name).then(|| name.to_string())
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn tzset();
}

/// Ask libc to re-read the zone (tzset) after the machine's zone changed.
/// A no-op on Windows.
pub fn reload_local() {
    // SAFETY: tzset takes no arguments and only refreshes libc's zone state.
    #[cfg(unix)]
    unsafe {
        tzset()
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An IANA zone, or None (skip the test) when this machine's tz database
    /// lacks it.
    fn zone(name: &str) -> Option<Zone> {
        if !valid_name(name) || find_file(name).is_none() {
            return None;
        }
        Some(Zone::parse(name).unwrap())
    }

    fn utc(s: &str) -> i64 {
        crate::timeutil::parse_iso(s).unwrap()
    }

    #[test]
    fn los_angeles_dst_days() {
        let Some(z) = zone("America/Los_Angeles") else { return };
        assert_eq!(z.label(), "America/Los_Angeles");
        let noon = z.parse_local("2026-03-08T12:00").unwrap();
        assert_eq!(noon, utc("2026-03-08T19:00:00Z"));
        let s = z.day_start(noon);
        assert_eq!(s, utc("2026-03-08T08:00:00Z"));
        assert_eq!(z.day_start_add(noon, 1) - s, 23 * 3600);
        assert_eq!(z.day_start_add(z.day_start_add(noon, 1), -1), s);
        let nov = z.parse_local("2026-11-01 12:00:00").unwrap();
        assert_eq!(z.day_start_add(nov, 1) - z.day_start(nov), 25 * 3600);
        assert_eq!(z.date(nov), "2026-11-01");
        assert_eq!(z.offset_at(utc("2026-07-01T00:00:00Z")), -7 * 3600);
        assert_eq!(z.offset_at(utc("2026-12-12T22:05:09Z")), -8 * 3600);
        assert_eq!(z.iso(utc("2026-12-12T22:05:09Z")), "2026-12-12T14:05:09-08:00");
        // a week of calendar days across the change
        assert_eq!(z.day_start_add(z.parse_local("2026-03-05").unwrap(), 7), z.parse_local("2026-03-12").unwrap());
    }

    #[test]
    fn gap_and_overlap() {
        let Some(z) = zone("America/Los_Angeles") else { return };
        // 02:30 does not exist on 2026-03-08: the first instant after the gap (03:00 PDT)
        assert_eq!(z.utc_of(2026, 3, 8, 2, 30, 0), utc("2026-03-08T10:00:00Z"));
        // 01:30 occurs twice on 2026-11-01: the earlier, PDT
        assert_eq!(z.utc_of(2026, 11, 1, 1, 30, 0), utc("2026-11-01T08:30:00Z"));
        assert_eq!(z.utc_of(2026, 11, 1, 2, 30, 0), utc("2026-11-01T10:30:00Z"));
    }

    #[test]
    fn far_future_uses_the_footer() {
        let Some(z) = zone("America/Los_Angeles") else { return };
        assert_eq!(z.offset_at(utc("2090-07-01T00:00:00Z")), -7 * 3600);
        assert_eq!(z.offset_at(utc("2090-01-15T00:00:00Z")), -8 * 3600);
        // 2090-03-12 is the second Sunday of March
        let d = z.parse_local("2090-03-12T12:00").unwrap();
        assert_eq!(z.day_start_add(d, 1) - z.day_start(d), 23 * 3600);
        assert_eq!(z.day_start(d), utc("2090-03-12T08:00:00Z"));
    }

    #[test]
    fn half_and_quarter_hour_zones() {
        if let Some(z) = zone("Asia/Kolkata") {
            let t = utc("2026-12-12T06:00:00Z");
            assert_eq!(z.offset_at(t), 19800);
            assert_eq!(z.day_start(t), utc("2026-12-11T18:30:00Z"));
            assert_eq!(z.iso(t), "2026-12-12T11:30:00+05:30");
        }
        if let Some(z) = zone("Asia/Kathmandu") {
            assert_eq!(z.offset_at(utc("2026-12-12T06:00:00Z")), 20700);
        }
        if let Some(z) = zone("Australia/Lord_Howe") {
            assert_eq!(z.offset_at(utc("2026-01-15T00:00:00Z")), 39600);
            assert_eq!(z.offset_at(utc("2026-07-15T00:00:00Z")), 37800);
            assert_eq!(z.offset_at(utc("2090-01-15T00:00:00Z")), 39600);
            assert_eq!(z.offset_at(utc("2090-07-15T00:00:00Z")), 37800);
            // 2026-04-05 ends DST at 02:00 -> 01:30: a 24.5 h day
            let d = z.parse_local("2026-04-05T12:00").unwrap();
            assert_eq!(z.day_start_add(d, 1) - z.day_start(d), 24 * 3600 + 1800);
        }
        if let Some(z) = zone("Etc/GMT+5") {
            assert_eq!(z.offset_at(0), -5 * 3600);
        }
    }

    #[test]
    fn midnight_skipped() {
        // Cuba's DST starts at 00:00 -> 01:00 (2026-03-08)
        let Some(z) = zone("America/Havana") else { return };
        let noon = z.parse_local("2026-03-08T12:00").unwrap();
        let s = z.day_start(noon);
        assert_eq!(s, utc("2026-03-08T05:00:00Z"));
        let c = z.civil(s);
        assert_eq!((c.mday, c.hour, c.min), (8, 1, 0));
        assert_eq!(z.date(s), "2026-03-08");
        assert_eq!(z.date(s - 1), "2026-03-07");
        assert_eq!(z.day_start_add(z.day_start(noon - 86400), 1), s);
        assert_eq!(z.parse_local("2026-03-08"), Some(s));
    }

    #[test]
    fn london_iso() {
        let Some(z) = zone("Europe/London") else { return };
        assert_eq!(z.iso(utc("2026-07-01T12:00:00Z")), "2026-07-01T13:00:00+01:00");
        assert_eq!(z.iso(utc("2026-01-15T12:00:00Z")), "2026-01-15T12:00:00+00:00");
    }

    #[test]
    fn fixed_and_utc() {
        let u = Zone::parse("UTC").unwrap();
        assert!(matches!(u, Zone::Utc));
        for s in ["utc", "Z", "GMT"] {
            assert!(matches!(Zone::parse(s), Ok(Zone::Utc)), "{s}");
        }
        assert_eq!(u.label(), "UTC");
        assert_eq!(u.iso(1_800_000_000), "2027-01-15T08:00:00+00:00");
        assert_eq!(u.day_start(1_800_000_000), 1_800_000_000 - 8 * 3600);
        for (s, o) in [("+05:30", 19800), ("-08:00", -28800), ("+0530", 19800), ("+05", 18000), ("UTC+05:30", 19800), ("UTC-8", -28800), ("GMT+1", 3600)] {
            match Zone::parse(s) {
                Ok(Zone::Fixed(x)) => assert_eq!(x, o, "{s}"),
                other => panic!("{s}: {other:?}"),
            }
        }
        let f = Zone::Fixed(19800);
        assert_eq!(f.label(), "+05:30");
        assert_eq!(Zone::Fixed(-28800).label(), "-08:00");
        assert_eq!(Zone::Fixed(75).label(), "+00:01:15");
        let t = utc("2026-12-12T20:00:00Z");
        assert_eq!(f.date(t), "2026-12-13");
        assert_eq!(f.day_start(t), utc("2026-12-12T18:30:00Z"));
        assert_eq!(f.day_start_add(t, -2), utc("2026-12-10T18:30:00Z"));
        assert_eq!(f.iso(t), "2026-12-13T01:30:00+05:30");
    }

    #[test]
    fn parse_errors() {
        for s in ["../etc/passwd", "/etc/passwd", "Not/AZone", "+25:00", "+5:3", "UTC+", "America/Los Angeles", "", "+VERSION"] {
            let e = Zone::parse(s).unwrap_err();
            assert!(e.contains(&format!("\"{s}\"")), "{e}");
            assert!(!e.contains('\n'));
        }
    }

    #[test]
    fn of_host() {
        assert!(matches!(Zone::of_host(Some("UTC"), Some(3600)), Some(Zone::Utc)));
        assert!(matches!(Zone::of_host(Some("No/SuchZone"), Some(3600)), Some(Zone::Fixed(3600))));
        assert!(Zone::of_host(None, Some(i32::MIN)).is_none(), "no overflow on a bad offset");
        assert!(matches!(Zone::of_host(None, Some(-18000)), Some(Zone::Fixed(-18000))));
        assert!(Zone::of_host(Some("No/SuchZone"), None).is_none());
        assert!(Zone::of_host(None, Some(999_999)).is_none());
        if zone("Asia/Kolkata").is_some() {
            assert_eq!(Zone::of_host(Some("Asia/Kolkata"), Some(0)).unwrap().label(), "Asia/Kolkata");
        }
    }

    #[test]
    fn parse_local_round_trips() {
        let mut zones = vec![Zone::Utc, Zone::Fixed(-34200), Zone::Local];
        zones.extend(["America/Los_Angeles", "Asia/Kolkata", "Europe/London"].into_iter().filter_map(zone));
        for z in &zones {
            for s in ["2026-12-12T14:05:09", "2026-06-30T23:59:59", "2000-02-29T00:00:00", "1999-01-01T12:34:56"] {
                let t = z.parse_local(s).unwrap();
                assert_eq!(&z.iso(t)[..19], s, "{}", z.label());
                assert_eq!(z.parse_local(&s.replace('T', " ")), Some(t));
                assert_eq!(z.parse_local(&s[..16]), z.parse_local(&format!("{}:00", &s[..16])));
                assert_eq!(z.date(t), s[..10]);
            }
            for bad in
                ["2026-02-30", "2026-13-01", "2026-12-12T24:00", "2026-12-12T12:60", "2026-12-12X12:00", "2026-1-12", "+026-12-12", "2026-12-12T12:00:0", ""]
            {
                assert_eq!(z.parse_local(bad), None, "{bad}");
            }
        }
    }

    #[test]
    fn local_is_consistent() {
        let z = Zone::Local;
        assert_eq!(z.label(), "local");
        let mut t = 1_700_000_000;
        while t < 1_900_000_000 {
            let s = z.day_start(t);
            assert!(s <= t && t < z.day_start_add(t, 1), "{t}");
            assert_eq!(z.date(s), z.date(t));
            assert_ne!(z.date(s - 1), z.date(t));
            assert_eq!(z.day_start_add(z.day_start_add(t, 1), -1), s);
            t += 86400 * 3 + 3607;
        }
    }

    #[test]
    fn extremes_do_not_overflow() {
        let mut zones = vec![Zone::Utc, Zone::Fixed(-86000), Zone::Fixed(86000), Zone::Local];
        zones.extend(zone("America/Los_Angeles"));
        for z in &zones {
            for t in [i64::MIN, i64::MAX, MIN_T, MAX_T, 0] {
                let _ = (z.iso(t), z.day_start(t), z.day_start_add(t, i64::MAX), z.day_start_add(t, i64::MIN), z.offset_at(t));
            }
            let _ = z.utc_of(i64::MAX, u32::MAX, u32::MAX, u32::MAX, u32::MAX, u32::MAX);
            let _ = z.utc_of(i64::MIN, 0, 0, 0, 0, 0);
        }
    }

    /// A TZif v2 file with no transitions, type 0 at UTC, and a footer.
    pub(super) fn slim(footer: &str) -> Vec<u8> {
        let mut v = Vec::new();
        for _ in 0..2 {
            v.extend(b"TZif2");
            v.extend([0u8; 15]);
            for n in [0u32, 0, 0, 0, 1, 4] {
                v.extend(n.to_be_bytes());
            }
            v.extend(0i32.to_be_bytes());
            v.extend([0, 0]);
            v.extend(b"UTC\0");
        }
        v.push(b'\n');
        v.extend(footer.as_bytes());
        v.push(b'\n');
        v
    }

    /// Every fuzz seed but the last (a rule) is a zone file.
    #[cfg(feature = "storage")]
    #[test]
    fn fuzz_seeds_load() {
        let s = fuzz_seeds();
        for (i, b) in s.iter().enumerate() {
            assert_eq!(parse_tzif("x", b).is_ok(), i + 1 < s.len(), "seed {i}");
        }
        let z = Zone::Tz(Arc::new(parse_tzif("x", &s[4]).unwrap()));
        assert_eq!((z.offset_at(1_772_953_199), z.offset_at(1_772_953_200), z.offset_at(1_793_512_800)), (-18000, -14400, -18000));
        // the clock follows the change inside the minutes it keeps
        let mut c = MinuteClock::new(z.clone());
        for t in 1_772_953_100..1_772_953_300 {
            let (a, b) = (c.at(t), z.civil(t));
            assert_eq!((a.hour, a.min, a.sec), (b.hour, b.min, b.sec), "{t}");
            assert_eq!(c.offset(), &z.iso(t)[19..]);
        }
    }

    #[test]
    fn slim_file_with_footer() {
        let r = parse_tzif("Test/Slim", &slim("<+0530>-5:30")).unwrap();
        let z = Zone::Tz(Arc::new(r));
        for t in [MIN_T, 0, 1_800_000_000, MAX_T] {
            assert_eq!(z.offset_at(t), 19800);
        }
        assert_eq!(z.label(), "Test/Slim");
        let r = parse_tzif("Test/Slim", &slim("")).unwrap();
        assert_eq!(Zone::Tz(Arc::new(r)).offset_at(0), 0);
        // a v1 file (no footer)
        let mut v1 = slim("");
        v1[4] = 0;
        v1.truncate(44 + 6 + 4);
        assert_eq!(Zone::Tz(Arc::new(parse_tzif("x", &v1).unwrap())).offset_at(0), 0);
    }

    #[test]
    fn posix_rules() {
        let us = parse_posix("PST8PDT,M3.2.0,M11.1.0").unwrap();
        assert_eq!(us, parse_posix("PST8PDT").unwrap());
        assert_eq!(us.offset_at(utc("2026-03-08T09:59:59Z")), -28800);
        assert_eq!(us.offset_at(utc("2026-03-08T10:00:00Z")), -25200);
        assert_eq!(us.offset_at(utc("2026-11-01T08:59:59Z")), -25200);
        assert_eq!(us.offset_at(utc("2026-11-01T09:00:00Z")), -28800);
        // no zone is more than a day off (the fuzzer's TTZ-24:2)
        assert!(parse_posix("AAA-24").is_some() && parse_posix("AAA-24:02").is_none() && parse_posix("AAA-1BBB24:00:01").is_none());
        // southern hemisphere, times past 24 h and negative ones
        let nz = parse_posix("NZST-12NZDT,M9.5.0,M4.1.0/3").unwrap();
        assert_eq!(nz.offset_at(utc("2026-01-15T00:00:00Z")), 13 * 3600);
        assert_eq!(nz.offset_at(utc("2026-07-15T00:00:00Z")), 12 * 3600);
        let gl = parse_posix("<-02>2<-01>,M3.5.0/-1,M10.5.0/0").unwrap();
        assert_eq!(gl.offset_at(utc("2026-07-01T00:00:00Z")), -3600);
        assert_eq!(gl.offset_at(utc("2026-01-01T00:00:00Z")), -7200);
        // DST all year
        let all = parse_posix("EST5EDT,0/0,J365/25").unwrap();
        for t in ["2026-01-01T00:00:00Z", "2026-01-01T05:00:00Z", "2026-07-01T00:00:00Z", "2026-12-31T23:59:59Z", "2028-12-31T12:00:00Z"] {
            assert_eq!(all.offset_at(utc(t)), -4 * 3600, "{t}");
        }
        let j = parse_posix("XXX0YYY,J60/0,300").unwrap();
        // J60 is March 1 even in a leap year
        assert_eq!(j.offset_at(utc("2028-02-29T12:00:00Z")), 0);
        assert_eq!(j.offset_at(utc("2028-03-01T12:00:00Z")), 3600);
        for bad in ["", "P", "PST", "PST8PDT,M3.2.0", "PST8PDT,M13.2.0,M11.1.0", "<+05", "UTC0x", "PST8PDT,M3.2.0/168,M11.1.0", "PST99"] {
            assert_eq!(parse_posix(bad), None, "{bad}");
        }
    }

    #[test]
    fn garbage_tzif_does_not_panic() {
        let mut seeds = vec![slim("<+0530>-5:30"), slim("PST8PDT,M3.2.0,M11.1.0")];
        for name in ["America/Los_Angeles", "Australia/Lord_Howe"] {
            if let Some(p) = find_file(name) {
                seeds.push(read_bounded(&p).unwrap());
            }
        }
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let probe = |b: &[u8]| {
            if let Ok(r) = parse_tzif("x", b) {
                let z = Zone::Tz(Arc::new(r));
                for t in [i64::MIN, -1, 0, 1_800_000_000, i64::MAX] {
                    let _ = (z.iso(t), z.day_start(t));
                }
            }
        };
        for seed in &seeds {
            for n in 0..seed.len().min(400) {
                probe(&seed[..n]);
            }
            probe(&seed[..seed.len() - 1]);
            for _ in 0..300 {
                let mut b = seed.clone();
                for _ in 0..1 + next() % 8 {
                    let i = (next() % b.len() as u64) as usize;
                    b[i] = next() as u8;
                }
                probe(&b);
            }
        }
        for _ in 0..2000 {
            let len = (next() % 24) as usize;
            let s: String = (0..len).map(|_| b"PSTDE<>+-0123456789,.:/JM"[(next() % 25) as usize] as char).collect();
            if let Some(p) = parse_posix(&s) {
                let _ = p.offset_at(next() as i64 % MAX_T);
            }
        }
    }

    #[test]
    fn machine_zone_name_is_a_name() {
        if let Some(n) = machine_zone_name() {
            assert!(valid_name(&n), "{n}");
        }
        reload_local();
    }

    #[test]
    fn windows_tz_table_is_sorted_and_valid() {
        for w in WINDOWS_ZONES.windows(2) {
            assert!(w[0].0 < w[1].0, "out of order: {:?} >= {:?}", w[0].0, w[1].0);
        }
        for &(win, iana) in WINDOWS_ZONES {
            assert_eq!(windows_tz_to_iana(win), Some(iana), "{win}");
            assert!(valid_name(iana), "{win} -> {iana}");
        }
        assert_eq!(windows_tz_to_iana("Pacific Standard Time"), Some("America/Los_Angeles"));
        assert_eq!(windows_tz_to_iana("Eastern Standard Time"), Some("America/New_York"));
        assert_eq!(windows_tz_to_iana("GMT Standard Time"), Some("Europe/London"));
        assert_eq!(windows_tz_to_iana("W. Europe Standard Time"), Some("Europe/Berlin"));
        assert_eq!(windows_tz_to_iana("India Standard Time"), Some("Asia/Kolkata"));
        assert_eq!(windows_tz_to_iana("Tokyo Standard Time"), Some("Asia/Tokyo"));
        assert_eq!(windows_tz_to_iana("AUS Eastern Standard Time"), Some("Australia/Sydney"));
        assert_eq!(windows_tz_to_iana("UTC"), Some("UTC"));
        assert_eq!(windows_tz_to_iana("Coordinated Universal Time"), Some("UTC"));
        assert_eq!(windows_tz_to_iana(""), None);
        assert_eq!(windows_tz_to_iana("Unknown Zone"), None);

        // Any non-empty $TZ override on Windows is omitted so clients stay aligned
        // with UCRT `localtime_s` (`tz_offset`), and disabled dynamic DST is omitted
        // so fixed-offset overrides do not gain summer DST transitions.
        assert_eq!(windows_zone_name_from(Some("America/Chicago"), Some("UTC"), None, false), None);
        assert_eq!(windows_zone_name_from(Some(":Europe/Paris"), Some("UTC"), None, false), None);
        assert_eq!(windows_zone_name_from(Some("Pacific Standard Time"), Some("UTC"), None, false), None);
        assert_eq!(windows_zone_name_from(Some("PST8PDT,M3.2.0,M11.1.0"), Some("Pacific Standard Time"), None, false), None);
        assert_eq!(windows_zone_name_from(Some("   "), Some("Pacific Standard Time"), None, false).as_deref(), Some("America/Los_Angeles"));
        assert_eq!(windows_zone_name_from(None, Some("Pacific Standard Time"), None, true), None);
        assert_eq!(windows_zone_name_from(None, Some(""), Some("GMT Standard Time"), false).as_deref(), Some("Europe/London"));
        assert_eq!(windows_zone_name_from(None, Some("Unknown"), Some("Unknown"), false), None);
    }
}
