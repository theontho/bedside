//! Storage health collector (F-13): ZFS pool state, Linux mdraid state, and
//! NVMe/SATA SMART health, wear, available spare, power-on hours, and error
//! counters.
//!
//! Pure parsers and unit tests compile on every platform; platform collectors
//! feed [`StorageHealth`] on Linux, macOS, and Windows.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

pub use super::smart_raw::SmartHealth;
#[cfg(target_os = "linux")]
use super::smart_raw::parse_smart_helper_line;
use crate::sensors::{write_row, write_text};
use crate::series::{Registry, Sample};
use std::fmt::Write as _;
use std::path::Path;

const MAX_ITEMS: usize = 32;
const ARRAY_REFRESH_NS: u64 = 60_000_000_000;
pub(crate) const SMART_REFRESH_NS: u64 = 300_000_000_000;
pub(crate) const ROT_SMART_REFRESH_NS: u64 = 1_800_000_000_000;

/// ZFS pool state read from `/proc/spl/kstat/zfs/<pool>/state`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZfsPool {
    pub raw_name: String,
    pub name: String,
    pub state_name: &'static str,
    /// `0 = ONLINE`, `1 = DEGRADED`, `2 = FAULTED`, `3 = OFFLINE`,
    /// `4 = UNAVAIL`, `5 = REMOVED`, `6 = SUSPENDED`, `7 = UNKNOWN`.
    pub state: i64,
}

/// Linux software RAID array state from `/proc/mdstat` and `/sys/block/<md>/md/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdArray {
    pub name: String,
    pub level: String,
    pub total: u32,
    pub active: u32,
    pub degraded: u32,
    pub state_name: &'static str,
    /// `0 = clean`, `1 = degraded`, `2 = syncing`, `3 = inactive`.
    pub state: i64,
}

#[derive(Default)]
struct ZfsEntry {
    pool: ZfsPool,
    id_state: u32,
    seen: bool,
}

#[derive(Default)]
struct MdEntry {
    arr: MdArray,
    id_state: u32,
    id_degraded: u32,
    seen: bool,
}

#[derive(Default)]
struct SmartEntry {
    data: SmartHealth,
    id_health: u32,
    id_wear: Option<u32>,
    id_spare: Option<u32>,
    id_err: Option<u32>,
    rotational: bool,
    seen: bool,
}

#[derive(Default)]
struct NvmeSysfsEntry {
    dev: String,
    unhealthy: i64,
    id_health: u32,
    seen: bool,
}

/// Cached storage-health state sampled by the daemon and surfaced in series,
/// `info`, and `sensors`.
#[derive(Default)]
pub struct StorageHealth {
    zfs: Vec<ZfsEntry>,
    md: Vec<MdEntry>,
    smart: Vec<SmartEntry>,
    nvme_sysfs: Vec<NvmeSysfsEntry>,
    last_array_ns: u64,
    last_smart_ns: u64,
    last_rot_ns: u64,
    pub note_smart: &'static str,
    #[cfg(target_os = "linux")]
    helper: linux_helper::SmartHelperClient,
}

// `ZfsPool`, `MdArray`, and `SmartEntry` implement Default via explicit impls where needed.
impl Default for ZfsPool {
    fn default() -> Self {
        ZfsPool { raw_name: String::new(), name: String::new(), state_name: "UNKNOWN", state: 7 }
    }
}

impl Default for MdArray {
    fn default() -> Self {
        MdArray { name: String::new(), level: String::new(), total: 0, active: 0, degraded: 0, state_name: "inactive", state: 3 }
    }
}

/// Map a ZFS pool `state` string to `(canonical_name, numeric_code)`.
pub fn parse_zfs_state(raw: &str) -> (&'static str, i64) {
    match raw.trim() {
        "ONLINE" => ("ONLINE", 0),
        "DEGRADED" => ("DEGRADED", 1),
        "FAULTED" => ("FAULTED", 2),
        "OFFLINE" => ("OFFLINE", 3),
        "UNAVAIL" => ("UNAVAIL", 4),
        "REMOVED" => ("REMOVED", 5),
        "SUSPENDED" => ("SUSPENDED", 6),
        _ => ("UNKNOWN", 7),
    }
}

fn clean_label(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max));
    for ch in s.chars() {
        if out.len() >= max {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

/// Discover ZFS pools under `root` (normally `/proc/spl/kstat/zfs`).
pub fn scan_zfs_at(root: &Path) -> Vec<ZfsPool> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort();
    let mut out = Vec::new();
    for raw_name in names {
        if out.len() >= MAX_ITEMS {
            break;
        }
        let state_path = root.join(&raw_name).join("state");
        let Ok(text) = std::fs::read_to_string(&state_path) else { continue };
        let name = clean_label(&raw_name, 48);
        if name.is_empty() {
            continue;
        }
        let (state_name, state) = parse_zfs_state(&text);
        out.push(ZfsPool { raw_name, name, state_name, state });
    }
    out
}

/// Parse `/proc/mdstat` into software RAID array summaries.
pub fn parse_mdstat(text: &str) -> Vec<MdArray> {
    let mut out = Vec::new();
    let mut cur: Option<MdArray> = None;
    for line in text.lines() {
        if let Some((head, rest)) = line.split_once(" : ")
            && !line.starts_with(char::is_whitespace)
        {
            let head = head.trim();
            if !head.starts_with("md") {
                continue;
            }
            if let Some(prev) = cur.take() {
                out.push(prev);
                if out.len() >= MAX_ITEMS {
                    return out;
                }
            }
            let name = clean_label(head, 32);
            if name.is_empty() {
                continue;
            }
            let mut toks = rest.split_ascii_whitespace();
            let active_kw = toks.next().unwrap_or("");
            let level = toks.find(|t| t.starts_with("raid") || *t == "linear" || *t == "multipath").unwrap_or("md").to_string();
            let (state_name, state) = if active_kw == "active" { ("clean", 0) } else { ("inactive", 3) };
            cur = Some(MdArray { name, level, total: 0, active: 0, degraded: 0, state_name, state });
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(arr) = cur.take() {
                out.push(arr);
                if out.len() >= MAX_ITEMS {
                    return out;
                }
            }
            continue;
        }
        let Some(arr) = cur.as_mut() else { continue };
        // Look for `[N/M]` and `[UU_]` tokens on the status line.
        for tok in trimmed.split_ascii_whitespace() {
            if let Some(inner) = tok.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                if let Some((a, b)) = inner.split_once('/')
                    && let (Ok(total), Ok(active)) = (a.parse::<u32>(), b.parse::<u32>())
                {
                    arr.total = total;
                    arr.active = active;
                    arr.degraded = total.saturating_sub(active);
                    if arr.degraded > 0 && arr.state == 0 {
                        arr.state_name = "degraded";
                        arr.state = 1;
                    }
                } else if !inner.is_empty() && inner.bytes().all(|b| matches!(b, b'U' | b'_')) {
                    let down = inner.bytes().filter(|&b| b == b'_').count() as u32;
                    let total = inner.len() as u32;
                    if arr.total == 0 {
                        arr.total = total;
                        arr.active = total.saturating_sub(down);
                    }
                    arr.degraded = arr.degraded.max(down);
                    if down > 0 && arr.state == 0 {
                        arr.state_name = "degraded";
                        arr.state = 1;
                    }
                }
            }
        }
        if (trimmed.contains("recovery =") || trimmed.contains("resync =") || trimmed.contains("reshape =")) && arr.state == 0 {
            arr.state_name = "syncing";
            arr.state = 2;
        }
    }
    if let Some(last) = cur
        && out.len() < MAX_ITEMS
    {
        out.push(last);
    }
    out
}

/// Read Linux mdraid arrays from `mdstat` (`/proc/mdstat`), refining degraded and
/// sync status from `sys_block/<md>/md/` when readable.
pub fn scan_md_at(mdstat: &Path, sys_block: &Path) -> Vec<MdArray> {
    let Ok(text) = std::fs::read_to_string(mdstat) else { return Vec::new() };
    let mut list = parse_mdstat(&text);
    for arr in &mut list {
        let md_dir = sys_block.join(&arr.name).join("md");
        if let Ok(deg) = std::fs::read_to_string(md_dir.join("degraded"))
            && let Ok(d) = deg.trim().parse::<u32>()
        {
            arr.degraded = d;
            if d > 0 && arr.state != 3 {
                arr.state_name = "degraded";
                arr.state = 1;
            }
        }
        if let Ok(sa) = std::fs::read_to_string(md_dir.join("sync_action")) {
            let sa = sa.trim();
            if !matches!(sa, "" | "idle" | "frozen") && arr.state == 0 {
                arr.state_name = "syncing";
                arr.state = 2;
            }
        }
        if let Ok(st) = std::fs::read_to_string(md_dir.join("array_state"))
            && matches!(st.trim(), "inactive" | "clear" | "broken")
        {
            arr.state_name = "inactive";
            arr.state = 3;
        }
    }
    list
}

/// Map `/sys/class/nvme/nvmeN/state` to `0` (`live`) or `1` (otherwise).
pub fn parse_nvme_sysfs_state(raw: &str) -> i64 {
    i64::from(raw.trim() != "live")
}

/// Scan `/sys/class/nvme/nvmeN/state` for unprivileged controller liveness.
pub fn scan_nvme_sysfs_at(root: &Path) -> Vec<(String, i64)> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut devs: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    devs.sort();
    let mut out = Vec::new();
    for dev in devs {
        if out.len() >= MAX_ITEMS {
            break;
        }
        let Ok(st) = std::fs::read_to_string(root.join(&dev).join("state")) else { continue };
        let clean = clean_label(&dev, 32);
        if !clean.is_empty() {
            out.push((clean, parse_nvme_sysfs_state(&st)));
        }
    }
    out
}

impl StorageHealth {
    fn unique_zfs_label(entries: &[ZfsEntry], base: &str) -> String {
        if !entries.iter().any(|e| e.pool.name == base) {
            return base.to_string();
        }
        for suffix in 2u32..=64 {
            let sfx = format!("-{suffix}");
            let stem_len = 48usize.saturating_sub(sfx.len());
            let stem = crate::sys::str_prefix(base, stem_len);
            let cand = format!("{stem}{sfx}");
            if !entries.iter().any(|e| e.pool.name == cand) {
                return cand;
            }
        }
        base.to_string()
    }

    fn update_zfs(&mut self, reg: &mut Registry, pools: Vec<ZfsPool>) {
        for e in &mut self.zfs {
            e.seen = false;
        }
        for mut p in pools {
            if let Some(e) = self.zfs.iter_mut().find(|e| e.pool.raw_name == p.raw_name) {
                p.name = e.pool.name.clone();
                e.pool = p;
                e.seen = true;
            } else if self.zfs.len() < MAX_ITEMS {
                p.name = Self::unique_zfs_label(&self.zfs, &p.name);
                let id_state = reg.add(&format!("zfs.{}.state", p.name), 1);
                self.zfs.push(ZfsEntry { pool: p, id_state, seen: true });
            }
        }
    }

    fn update_md(&mut self, reg: &mut Registry, arrays: Vec<MdArray>) {
        for e in &mut self.md {
            e.seen = false;
        }
        for a in arrays {
            if let Some(e) = self.md.iter_mut().find(|e| e.arr.name == a.name) {
                e.arr = a;
                e.seen = true;
            } else if self.md.len() < MAX_ITEMS {
                let id_state = reg.add(&format!("md.{}.state", a.name), 1);
                let id_degraded = reg.add(&format!("md.{}.degraded", a.name), 1);
                self.md.push(MdEntry { arr: a, id_state, id_degraded, seen: true });
            }
        }
    }

    fn update_smart(&mut self, reg: &mut Registry, items: Vec<(SmartHealth, bool)>, keep_rotational: bool) {
        for e in &mut self.smart {
            if !(keep_rotational && e.rotational) {
                e.seen = false;
            }
        }
        for (sh, rotational) in items {
            if let Some(e) = self.smart.iter_mut().find(|e| e.data.dev == sh.dev) {
                if sh.wear_pct.is_some() && e.id_wear.is_none() {
                    e.id_wear = Some(reg.add(&format!("d.{}.wear", sh.dev), 1));
                }
                if sh.avail_spare.is_some() && e.id_spare.is_none() {
                    e.id_spare = Some(reg.add(&format!("d.{}.spare", sh.dev), 1));
                }
                if sh.media_errors.is_some() && e.id_err.is_none() {
                    e.id_err = Some(reg.add(&format!("d.{}.err", sh.dev), 1));
                }
                e.data = sh;
                e.rotational = rotational;
                e.seen = true;
            } else if self.smart.len() < MAX_ITEMS {
                let id_health = reg.add(&format!("d.{}.health", sh.dev), 1);
                let id_wear = sh.wear_pct.map(|_| reg.add(&format!("d.{}.wear", sh.dev), 1));
                let id_spare = sh.avail_spare.map(|_| reg.add(&format!("d.{}.spare", sh.dev), 1));
                let id_err = sh.media_errors.map(|_| reg.add(&format!("d.{}.err", sh.dev), 1));
                self.smart.push(SmartEntry { data: sh, id_health, id_wear, id_spare, id_err, rotational, seen: true });
            }
        }
    }

    fn update_nvme_sysfs(&mut self, reg: &mut Registry, items: Vec<(String, i64)>) {
        for e in &mut self.nvme_sysfs {
            e.seen = false;
        }
        for (dev, unhealthy) in items {
            if self.smart.iter().any(|s| s.seen && s.data.dev == dev) {
                continue;
            }
            if let Some(e) = self.nvme_sysfs.iter_mut().find(|e| e.dev == dev) {
                e.unhealthy = unhealthy;
                e.seen = true;
            } else if self.nvme_sysfs.len() < MAX_ITEMS {
                let id_health = reg.add(&format!("d.{dev}.health"), 1);
                self.nvme_sysfs.push(NvmeSysfsEntry { dev, unhealthy, id_health, seen: true });
            }
        }
    }

    /// Emit all cached storage-health series into `s`.
    fn write_sample(&self, s: &mut Sample) {
        for e in self.zfs.iter().filter(|e| e.seen) {
            s.set(e.id_state, e.pool.state);
        }
        for e in self.md.iter().filter(|e| e.seen) {
            s.set(e.id_state, e.arr.state);
            s.set(e.id_degraded, i64::from(e.arr.degraded));
        }
        for e in self.smart.iter().filter(|e| e.seen) {
            s.set(e.id_health, i64::from(!e.data.healthy));
            if let (Some(id), Some(v)) = (e.id_wear, e.data.wear_pct) {
                s.set(id, i64::from(v));
            }
            if let (Some(id), Some(v)) = (e.id_spare, e.data.avail_spare) {
                s.set(id, i64::from(v));
            }
            if let (Some(id), Some(v)) = (e.id_err, e.data.media_errors) {
                s.set(id, v.min(2_000_000_000) as i64);
            }
        }
        for e in self.nvme_sysfs.iter().filter(|e| e.seen) {
            if !self.smart.iter().any(|s| s.seen && s.data.dev == e.dev) {
                s.set(e.id_health, e.unhealthy);
            }
        }
    }

    /// Replace cached SMART entries (used when a platform collector merges
    /// synchronous NVMe reads with an asynchronous SATA background poller).
    #[cfg(any(windows, test))]
    pub fn set_smart(&mut self, reg: &mut Registry, items: Vec<(SmartHealth, bool)>, keep_rotational: bool) {
        self.update_smart(reg, items, keep_rotational);
    }

    /// Emit all cached storage-health series into `s`.
    #[cfg(any(windows, test))]
    pub fn record_sample(&self, s: &mut Sample) {
        self.write_sample(s);
    }

    /// Refresh due arrays/SMART via `read_smart(include_rotational)` and write
    /// all cached series into `s`.
    #[cfg(any(target_os = "macos", test))]
    pub fn sample_with(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64, read_smart: impl FnOnce(bool) -> Vec<(SmartHealth, bool)>) {
        if self.last_smart_ns == 0 || now_ns.saturating_sub(self.last_smart_ns) >= SMART_REFRESH_NS {
            self.last_smart_ns = now_ns.max(1);
            let include_rot = self.last_rot_ns == 0 || now_ns.saturating_sub(self.last_rot_ns) >= ROT_SMART_REFRESH_NS;
            if include_rot {
                self.last_rot_ns = now_ns.max(1);
            }
            let items = read_smart(include_rot);
            self.update_smart(reg, items, !include_rot);
        }
        self.write_sample(s);
    }

    /// Linux refresh: ZFS/mdraid/NVMe sysfs every 60 s, NVMe/SSD SMART every
    /// 5 min, rotational SATA SMART every 30 min (direct ioctl or `bedside-smart`).
    #[cfg(target_os = "linux")]
    pub fn sample_linux(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64) {
        if self.last_smart_ns == 0 || now_ns.saturating_sub(self.last_smart_ns) >= SMART_REFRESH_NS {
            self.last_smart_ns = now_ns.max(1);
            let include_rot = self.last_rot_ns == 0 || now_ns.saturating_sub(self.last_rot_ns) >= ROT_SMART_REFRESH_NS;
            if include_rot {
                self.last_rot_ns = now_ns.max(1);
            }
            let (mut items, denied) = super::smart_raw::linux_ioctl::scan_smart(include_rot);
            if denied {
                if let Some(helper_items) = self.helper.query(now_ns, include_rot) {
                    for sh in helper_items {
                        if !items.iter().any(|existing| existing.dev == sh.dev) {
                            items.push(sh);
                        }
                    }
                    self.note_smart = "";
                } else {
                    self.note_smart = "SMART is root-only; install bedside-smart with cap_dac_read_search,cap_sys_rawio,cap_sys_admin (see INSTALL.md)";
                }
            } else {
                self.note_smart = "";
            }
            let tagged: Vec<(SmartHealth, bool)> = items
                .into_iter()
                .map(|sh| {
                    let rot = std::fs::read_to_string(format!("/sys/block/{}/queue/rotational", sh.dev)).ok().is_some_and(|v| v.trim() == "1");
                    (sh, rot)
                })
                .collect();
            self.update_smart(reg, tagged, !include_rot);
        }
        if self.last_array_ns == 0 || now_ns.saturating_sub(self.last_array_ns) >= ARRAY_REFRESH_NS {
            self.last_array_ns = now_ns.max(1);
            self.update_zfs(reg, scan_zfs_at(Path::new("/proc/spl/kstat/zfs")));
            self.update_md(reg, scan_md_at(Path::new("/proc/mdstat"), Path::new("/sys/block")));
            self.update_nvme_sysfs(reg, scan_nvme_sysfs_at(Path::new("/sys/class/nvme")));
        }
        self.write_sample(s);
    }

    #[cfg(not(target_os = "linux"))]
    pub fn has_sensors(&self) -> bool {
        self.zfs.iter().any(|e| e.seen) || self.md.iter().any(|e| e.seen) || self.smart.iter().any(|e| e.seen)
    }

    /// Cached SMART temperature (°C) for `dev`, when present and currently seen.
    #[cfg(any(windows, test))]
    pub fn smart_temp(&self, dev: &str) -> Option<i32> {
        self.smart.iter().find(|e| e.seen && e.data.dev == dev).and_then(|e| e.data.temp_c)
    }

    /// Emit `zfs.<pool>`, `md.<name>`, `smart.<dev>`, and `note.smart` lines.
    pub fn info(&self, out: &mut String) {
        for e in self.zfs.iter().filter(|e| e.seen) {
            let _ = writeln!(out, "zfs.{}={}", e.pool.name, e.pool.state_name);
        }
        for e in self.md.iter().filter(|e| e.seen) {
            let _ = writeln!(out, "md.{}={} {}/{} {}", e.arr.name, e.arr.level, e.arr.active, e.arr.total, e.arr.state_name);
        }
        for e in self.smart.iter().filter(|e| e.seen) {
            if e.data.healthy {
                let _ = writeln!(out, "smart.{}=ok", e.data.dev);
            } else {
                let _ = writeln!(out, "smart.{}=warn(0x{:02x})", e.data.dev, e.data.critical_warning);
            }
        }
        if !self.note_smart.is_empty() {
            let _ = writeln!(out, "note.smart={}", self.note_smart);
        }
    }

    /// Emit `"drives"` sensor rows for ZFS pools, mdraid arrays, and SMART drives.
    pub fn write_sensors(&self, out: &mut String) {
        for e in self.zfs.iter().filter(|e| e.seen) {
            write_text(out, "drives", &format!("ZFS {}", e.pool.name), e.pool.state_name);
        }
        for e in self.md.iter().filter(|e| e.seen) {
            write_text(out, "drives", &format!("md {}", e.arr.name), &format!("{} {}/{} {}", e.arr.level, e.arr.active, e.arr.total, e.arr.state_name));
        }
        for e in self.smart.iter().filter(|e| e.seen) {
            let status = if e.data.healthy { "ok".to_string() } else { format!("warn(0x{:02x})", e.data.critical_warning) };
            write_text(out, "drives", &format!("{} health", e.data.dev), &status);
            if let Some(t) = e.data.temp_c {
                write_row(out, "drives", &format!("{} temp", e.data.dev), "C", Some(f64::from(t)), None);
            }
            if let Some(wear) = e.data.wear_pct {
                write_row(out, "drives", &format!("{} wear", e.data.dev), "%", Some(f64::from(wear)), Some(100.0));
            }
            if let Some(spare) = e.data.avail_spare {
                write_row(out, "drives", &format!("{} spare", e.data.dev), "%", Some(f64::from(spare)), Some(100.0));
            }
            if let Some(hours) = e.data.power_on_hours {
                write_row(out, "drives", &format!("{} power-on", e.data.dev), "h", Some(hours as f64), None);
            }
            if let Some(err) = e.data.media_errors {
                write_row(out, "drives", &format!("{} media errors", e.data.dev), "", Some(err as f64), None);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_helper {
    use super::{SmartHealth, parse_smart_helper_line};
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    const RETRY_NS: u64 = 300_000_000_000;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Sig {
        dev: u64,
        ino: u64,
        mode: u32,
        size: u64,
        ctime: (i64, i64),
    }

    fn sig(p: &Path) -> Option<Sig> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p).ok()?;
        Some(Sig { dev: m.dev(), ino: m.ino(), mode: m.mode(), size: m.size(), ctime: (m.ctime(), m.ctime_nsec()) })
    }

    fn helper_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(exe) = std::fs::read_link("/proc/self/exe")
            && let Some(dir) = exe.parent()
        {
            paths.push(dir.join("bedside-smart"));
        }
        paths.push(PathBuf::from("/usr/local/bin/bedside-smart"));
        paths.push(PathBuf::from("/usr/bin/bedside-smart"));
        paths
    }

    struct ChildProc {
        child: Child,
        to: ChildStdin,
        from: ChildStdout,
        pending: Vec<u8>,
        line: Vec<u8>,
    }

    impl ChildProc {
        fn spawn(path: &Path) -> Option<Self> {
            let mut child = Command::new(path).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
            let to = child.stdin.take()?;
            let from = child.stdout.take()?;
            Some(ChildProc { child, to, from, pending: Vec::with_capacity(256), line: Vec::with_capacity(256) })
        }

        fn read_line(&mut self) -> Option<&str> {
            let deadline = crate::sys::mono_ns() + 1_000_000_000;
            loop {
                if let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
                    self.line.clear();
                    self.line.extend_from_slice(&self.pending[..nl]);
                    let rem = self.pending.len() - (nl + 1);
                    self.pending.copy_within(nl + 1.., 0);
                    self.pending.truncate(rem);
                    return std::str::from_utf8(&self.line).ok().map(|s| s.trim_matches([' ', '\r']));
                }
                if self.pending.len() >= 65536 {
                    return None;
                }
                let rem_ns = deadline.saturating_sub(crate::sys::mono_ns());
                if rem_ns == 0 {
                    return None;
                }
                let ms = (rem_ns / 1_000_000).clamp(1, 1000) as i32;
                let mut pfd = crate::sys::PollFd { fd: self.from.as_raw_fd(), events: crate::sys::POLLIN, revents: 0 };
                if crate::sys::poll(std::slice::from_mut(&mut pfd), ms) <= 0 {
                    return None;
                }
                let mut tmp = [0u8; 4096];
                match self.from.read(&mut tmp) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => self.pending.extend_from_slice(&tmp[..n]),
                }
            }
        }
    }

    impl Drop for ChildProc {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[derive(Default)]
    pub struct SmartHelperClient {
        proc: Option<ChildProc>,
        paths: Vec<PathBuf>,
        sigs: Vec<Option<Sig>>,
        next_check_ns: u64,
    }

    impl SmartHelperClient {
        pub fn query(&mut self, now_ns: u64, include_rotational: bool) -> Option<Vec<SmartHealth>> {
            let cmd = if include_rotational { b"S\n" } else { b"s\n" };
            if let Some(p) = &mut self.proc {
                if p.to.write_all(cmd).is_ok()
                    && p.to.flush().is_ok()
                    && let Some(line) = p.read_line()
                    && let Some(items) = parse_smart_helper_line(line)
                    && !items.is_empty()
                {
                    return Some(items);
                }
                self.proc = None;
                self.sigs.clear();
            }
            if self.paths.is_empty() {
                self.paths = helper_paths();
                self.sigs = vec![None; self.paths.len()];
            }
            if self.next_check_ns != 0 && now_ns < self.next_check_ns {
                return None;
            }
            self.next_check_ns = now_ns.saturating_add(RETRY_NS);
            let cur_sigs: Vec<Option<Sig>> = self.paths.iter().map(|p| sig(p)).collect();
            if cur_sigs == self.sigs && self.sigs.iter().any(Option::is_some) {
                return None;
            }
            self.sigs = cur_sigs;
            for p in &self.paths {
                if !p.exists() {
                    continue;
                }
                let Some(mut cp) = ChildProc::spawn(p) else { continue };
                if cp.to.write_all(cmd).is_ok()
                    && cp.to.flush().is_ok()
                    && let Some(line) = cp.read_line()
                    && let Some(items) = parse_smart_helper_line(line)
                    && !items.is_empty()
                {
                    self.proc = Some(cp);
                    return Some(items);
                }
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    #[test]
    fn zfs_pool_states_scan_and_sanitize() {
        let dir = TmpDir::new("zfs-health");
        std::fs::create_dir_all(dir.0.join("nas")).unwrap();
        std::fs::write(dir.0.join("nas/state"), "ONLINE\n").unwrap();
        std::fs::create_dir_all(dir.0.join("tank.2")).unwrap();
        std::fs::write(dir.0.join("tank.2/state"), "DEGRADED\n").unwrap();
        std::fs::create_dir_all(dir.0.join("arcstats_dir")).unwrap(); // no state file

        let pools = scan_zfs_at(&dir.0);
        assert_eq!(
            pools,
            vec![
                ZfsPool { raw_name: "nas".into(), name: "nas".into(), state_name: "ONLINE", state: 0 },
                ZfsPool { raw_name: "tank.2".into(), name: "tank_2".into(), state_name: "DEGRADED", state: 1 },
            ]
        );
    }

    #[test]
    fn mdstat_and_sys_block_parse() {
        let mdstat = "\
Personalities : [raid1] [raid6] [raid5] [raid4]
md0 : active raid1 sdb1[1] sda1[0]
      1953383360 blocks super 1.2 [2/2] [UU]

md1 : active raid5 sdc1[0] sdd1[1] sde1[3](F)
      3906764800 blocks super 1.2 [3/2] [UU_]
      [==>..................]  recovery = 12.3% (240000/1953382400) finish=10.5min speed=50000K/sec

md2 : inactive sdg1[0](S)
      100000 blocks super 1.2

unused devices: <none>
";
        let dir = TmpDir::new("md-health");
        let mdstat_path = dir.0.join("mdstat");
        std::fs::write(&mdstat_path, mdstat).unwrap();
        let sys_block = dir.0.join("block");
        std::fs::create_dir_all(sys_block.join("md0/md")).unwrap();
        std::fs::write(sys_block.join("md0/md/degraded"), "0\n").unwrap();
        std::fs::write(sys_block.join("md0/md/sync_action"), "idle\n").unwrap();
        std::fs::write(sys_block.join("md0/md/array_state"), "clean\n").unwrap();

        let arrs = scan_md_at(&mdstat_path, &sys_block);
        assert_eq!(arrs.len(), 3);
        assert_eq!(arrs[0], MdArray { name: "md0".into(), level: "raid1".into(), total: 2, active: 2, degraded: 0, state_name: "clean", state: 0 });
        assert_eq!(arrs[1], MdArray { name: "md1".into(), level: "raid5".into(), total: 3, active: 2, degraded: 1, state_name: "degraded", state: 1 });
        assert_eq!(arrs[2], MdArray { name: "md2".into(), level: "md".into(), total: 0, active: 0, degraded: 0, state_name: "inactive", state: 3 });
    }

    #[test]
    fn storage_health_records_series_info_and_sensors() {
        let mut reg = Registry::new();
        let mut s = Sample::new();
        let mut sh = StorageHealth::default();
        sh.update_zfs(&mut reg, vec![ZfsPool { raw_name: "nas".into(), name: "nas".into(), state_name: "ONLINE", state: 0 }]);
        sh.update_md(&mut reg, vec![MdArray { name: "md0".into(), level: "raid1".into(), total: 2, active: 1, degraded: 1, state_name: "degraded", state: 1 }]);
        sh.sample_with(&mut reg, &mut s, 1_000_000_000, |_| {
            vec![(
                SmartHealth {
                    dev: "nvme0".into(),
                    healthy: false,
                    critical_warning: 0x04,
                    temp_c: Some(41),
                    wear_pct: Some(12),
                    avail_spare: Some(95),
                    power_on_hours: Some(500),
                    media_errors: Some(2),
                },
                false,
            )]
        });

        let get = |name: &str| reg.find(name).map(|id| s.get(id));
        assert_eq!(get("zfs.nas.state"), Some(0));
        assert_eq!(get("md.md0.state"), Some(1));
        assert_eq!(get("md.md0.degraded"), Some(1));
        assert_eq!(get("d.nvme0.health"), Some(1));
        assert_eq!(get("d.nvme0.wear"), Some(12));
        assert_eq!(get("d.nvme0.spare"), Some(95));
        assert_eq!(get("d.nvme0.err"), Some(2));
        assert_eq!(sh.smart_temp("nvme0"), Some(41));
        assert_eq!(sh.smart_temp("disk1"), None);

        // Verify direct set_smart + record_sample path used by Windows async SMART poller
        let mut s2 = Sample::new();
        sh.set_smart(
            &mut reg,
            vec![(
                SmartHealth {
                    dev: "disk1".into(),
                    healthy: true,
                    critical_warning: 0,
                    temp_c: Some(36),
                    wear_pct: Some(5),
                    avail_spare: None,
                    power_on_hours: Some(200),
                    media_errors: Some(0),
                },
                false,
            )],
            false,
        );
        sh.record_sample(&mut s2);
        assert_eq!(reg.find("d.disk1.health").map(|id| s2.get(id)), Some(0));
        assert_eq!(reg.find("d.disk1.wear").map(|id| s2.get(id)), Some(5));
        assert_eq!(reg.find("d.disk1.err").map(|id| s2.get(id)), Some(0));
        assert_eq!(sh.smart_temp("disk1"), Some(36));
        assert_eq!(sh.smart_temp("nvme0"), None);
        // Restore nvme0 entry so assertions below remain unchanged
        sh.set_smart(
            &mut reg,
            vec![(
                SmartHealth {
                    dev: "nvme0".into(),
                    healthy: false,
                    critical_warning: 0x04,
                    temp_c: Some(41),
                    wear_pct: Some(12),
                    avail_spare: Some(95),
                    power_on_hours: Some(500),
                    media_errors: Some(2),
                },
                false,
            )],
            false,
        );

        let mut info = String::new();
        sh.info(&mut info);
        assert!(info.contains("zfs.nas=ONLINE\n"), "{info}");
        assert!(info.contains("md.md0=raid1 1/2 degraded\n"), "{info}");
        assert!(info.contains("smart.nvme0=warn(0x04)\n"), "{info}");

        let mut sens = String::new();
        sh.write_sensors(&mut sens);
        assert!(sens.contains("drives\tZFS nas\t\tONLINE"), "{sens}");
        assert!(sens.contains("drives\tmd md0\t\traid1 1/2 degraded"), "{sens}");
        assert!(sens.contains("drives\tnvme0 health\t\twarn(0x04)"), "{sens}");
        assert!(sens.contains("drives\tnvme0 temp\tC\t41.00"), "{sens}");
        assert!(sens.contains("drives\tnvme0 wear\t%\t12\t100"), "{sens}");
        assert!(sens.contains("drives\tnvme0 spare\t%\t95\t100"), "{sens}");
        assert!(sens.contains("drives\tnvme0 power-on\th\t500"), "{sens}");
        assert!(sens.contains("drives\tnvme0 media errors\t\t2"), "{sens}");
    }

    #[test]
    fn zfs_sanitized_label_collisions_keep_distinct_pools() {
        let mut reg = Registry::new();
        let mut s = Sample::new();
        let mut sh = StorageHealth::default();
        sh.update_zfs(
            &mut reg,
            vec![
                ZfsPool { raw_name: "tank.2".into(), name: "tank_2".into(), state_name: "DEGRADED", state: 1 },
                ZfsPool { raw_name: "tank_2".into(), name: "tank_2".into(), state_name: "ONLINE", state: 0 },
            ],
        );
        sh.write_sample(&mut s);
        assert_eq!(reg.find("zfs.tank_2.state").map(|id| s.get(id)), Some(1));
        assert_eq!(reg.find("zfs.tank_2-2.state").map(|id| s.get(id)), Some(0));
        let mut info = String::new();
        sh.info(&mut info);
        assert!(info.contains("zfs.tank_2=DEGRADED\n") && info.contains("zfs.tank_2-2=ONLINE\n"), "{info}");
    }
}
