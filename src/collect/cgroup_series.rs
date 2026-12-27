//! Linux per-cgroup / systemd unit historical series (F-6, opt-in via `[cgroups]`).
//!
//! Records sparse historical series (`cg.<label>.cpu`, `cg.<label>.mem`,
//! `cg.<label>.r`, `cg.<label>.w`) at `[cgroups] every` seconds for configured
//! systemd units, explicit cgroup v2 paths, and optional `auto_top` discovery.
//!
//! Pure parsers, unit resolution, and fixture tests compile and run on every
//! platform; live `/sys/fs/cgroup` sampling runs on Linux daemons.

use super::cgroup::{bytes_to_mib, normalize_cgroup_label, validate_cgroup_relpath};
use super::parse::{next_field, parse_cpu_stat, parse_u64_bytes};
use crate::config::Cgroups;
use crate::series::{Registry, Sample};
use crate::sys::{FileExt as _, MetadataExt as _};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::File;
use std::path::{Path, PathBuf};

/// Maximum distinct cgroups tracked simultaneously (128 series worst case).
pub const MAX_CGROUPS: usize = 32;
const AUTO_DISCOVER_NS: u64 = 60_000_000_000;
const MAX_SCAN_DIRS: usize = 256;
const MAX_SLICE_SUBDIRS: usize = 64;

/// Sum `rbytes` and `wbytes` across all block devices in a cgroup v2 `io.stat` file.
pub fn parse_io_stat(text: &str) -> (u64, u64) {
    let mut r_total: u64 = 0;
    let mut w_total: u64 = 0;
    for mut line in text.as_bytes().split(|&b| b == b'\n') {
        // First token is `maj:min`
        let Some(_) = next_field(&mut line) else { continue };
        while let Some(tok) = next_field(&mut line) {
            if let Some(val) = tok.strip_prefix(b"rbytes=").and_then(parse_u64_bytes) {
                r_total = r_total.saturating_add(val);
            } else if let Some(val) = tok.strip_prefix(b"wbytes=").and_then(parse_u64_bytes) {
                w_total = w_total.saturating_add(val);
            }
        }
    }
    (r_total, w_total)
}

/// Sanitize a cgroup v2 relative path into a series-safe label (`[a-z0-9_-]`, max 32 chars).
pub fn sanitize_cg_label(relpath: &str) -> String {
    let base = normalize_cgroup_label(relpath).unwrap_or_else(|| relpath.trim_matches('/').to_string());
    let stem = base
        .strip_suffix(".service")
        .or_else(|| base.strip_suffix(".scope"))
        .or_else(|| base.strip_suffix(".slice"))
        .filter(|s| !s.is_empty())
        .unwrap_or(&base);

    let mut out = String::with_capacity(stem.len().min(32));
    let mut prev_sep = true;
    for ch in stem.chars() {
        if out.len() >= 32 {
            break;
        }
        let mapped = match ch {
            'A'..='Z' => Some(ch.to_ascii_lowercase()),
            'a'..='z' | '0'..='9' | '-' => Some(ch),
            _ => None,
        };
        if let Some(c) = mapped {
            out.push(c);
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() { "cgroup".to_string() } else { trimmed }
}

fn valid_unit_token(unit: &str) -> bool {
    !unit.is_empty() && unit.len() <= 128 && !unit.contains('/') && !unit.contains('\\') && !unit.contains('\0') && !unit.contains("..")
}

/// Resolve a systemd unit name (`postgresql` or `postgresql.service`) to its
/// relative cgroup v2 path under `cgroup_root` (`/system.slice/postgresql.service`).
pub fn resolve_unit_path(cgroup_root: &Path, unit: &str) -> Option<String> {
    if !valid_unit_token(unit) {
        return None;
    }
    let mut candidates = Vec::with_capacity(2);
    candidates.push(unit.to_string());
    if !unit.contains('.') {
        candidates.push(format!("{unit}.service"));
    }

    for cand in &candidates {
        for rel in [format!("/system.slice/{cand}"), format!("/{cand}"), format!("/machine.slice/{cand}")] {
            let trimmed = rel.trim_start_matches('/');
            if cgroup_root.join(trimmed).is_dir() {
                return Some(rel);
            }
        }
    }

    for parent in ["system.slice", "user.slice"] {
        let Ok(rd) = std::fs::read_dir(cgroup_root.join(parent)) else { continue };
        let mut subs: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".slice") && valid_unit_token(n))
            .take(MAX_SLICE_SUBDIRS)
            .collect();
        subs.sort();
        for sub in subs {
            for cand in &candidates {
                let rel = format!("/{parent}/{sub}/{cand}");
                if cgroup_root.join(parent).join(&sub).join(cand).is_dir() {
                    return Some(rel);
                }
            }
        }
    }
    None
}

fn read_candidate_score(dir: &Path) -> Option<u64> {
    let mem_text = std::fs::read_to_string(dir.join("memory.current")).ok();
    let cpu_text = std::fs::read_to_string(dir.join("cpu.stat")).ok();
    if mem_text.is_none() && cpu_text.is_none() {
        return None;
    }
    let mem = mem_text.as_deref().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0);
    let usage_us = cpu_text.as_deref().map_or(0, |s| parse_cpu_stat(s).usage_us);
    if mem == 0 && usage_us == 0 {
        return None;
    }
    Some((mem >> 20).saturating_add(usage_us / 1_000_000))
}

/// Discover up to `limit` active cgroup v2 workloads under standard slices/runtimes,
/// ranked by combined memory footprint (MiB) and cumulative CPU seconds.
pub fn discover_auto_top(cgroup_root: &Path, limit: usize, exclude: &HashSet<String>) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let mut candidates: Vec<(u64, String)> = Vec::new();
    let mut scanned = 0usize;

    for root in ["system.slice", "machine.slice", "docker", "kubepods.slice"] {
        let Ok(rd) = std::fs::read_dir(cgroup_root.join(root)) else { continue };
        let mut children: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| !n.starts_with('.')).collect();
        children.sort();
        for child in children {
            if scanned >= MAX_SCAN_DIRS {
                break;
            }
            let child_dir = cgroup_root.join(root).join(&child);
            if !child_dir.is_dir() {
                continue;
            }
            scanned += 1;
            if child.ends_with(".slice") {
                if let Ok(sub_rd) = std::fs::read_dir(&child_dir) {
                    let mut subs: Vec<String> = sub_rd.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| !n.starts_with('.')).collect();
                    subs.sort();
                    for sub in subs {
                        if scanned >= MAX_SCAN_DIRS {
                            break;
                        }
                        let sub_dir = child_dir.join(&sub);
                        if !sub_dir.is_dir() || sub.ends_with(".slice") {
                            continue;
                        }
                        scanned += 1;
                        let rel = format!("/{root}/{child}/{sub}");
                        if exclude.contains(&rel) {
                            continue;
                        }
                        if let Some(score) = read_candidate_score(&sub_dir) {
                            candidates.push((score, rel));
                        }
                    }
                }
                continue;
            }
            let rel = format!("/{root}/{child}");
            if exclude.contains(&rel) {
                continue;
            }
            if let Some(score) = read_candidate_score(&child_dir) {
                candidates.push((score, rel));
            }
        }
        if scanned >= MAX_SCAN_DIRS {
            break;
        }
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    candidates.into_iter().take(limit).map(|(_, rel)| rel).collect()
}

fn is_cgroup2_fs(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
        // SAFETY: statfs is plain old data; c is NUL-terminated.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        #[allow(clippy::unnecessary_cast)]
        let ok = unsafe { libc::statfs(c.as_ptr(), &mut st) } == 0 && st.f_type as i64 == libc::CGROUP2_SUPER_MAGIC as i64;
        ok
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

enum ReadStatus {
    /// File did not exist when probed and has no pending retry.
    #[cfg_attr(not(unix), allow(dead_code))]
    Absent,
    /// Successfully read `usize` bytes into the reusable buffer.
    Ok(usize),
    /// Open handle errored (e.g. `ENODEV` on removed cgroup) or retry open failed.
    Error,
}

const CG_INIT_BUF: usize = 4096;
const CG_MAX_BUF: usize = 256 * 1024;

/// Loop `read_at` from offset 0 until EOF (`Ok(0)`), growing `buf` proactively
/// whenever remaining space drops below 1 KiB (up to `CG_MAX_BUF`).
///
/// Linux `cgroup2` `seq_file` interfaces (such as `io.stat` with many block
/// devices) stop each `pread` at a line boundary strictly `< 4096` bytes, so
/// treating `len < buf.len()` on a single read as EOF silently truncates data
/// past 4 KiB.
fn pread_into_with(mut read_at: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>, buf: &mut Vec<u8>) -> Option<usize> {
    if buf.len() < CG_INIT_BUF {
        buf.resize(CG_INIT_BUF, 0);
    }
    let mut total = 0usize;
    loop {
        if buf.len().saturating_sub(total) < 1024 && buf.len() < CG_MAX_BUF {
            buf.resize((buf.len() * 2).min(CG_MAX_BUF), 0);
        }
        if total >= buf.len() {
            break;
        }
        match read_at(&mut buf[total..], total as u64) {
            Ok(0) => break,
            Ok(k) => total += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(total)
}

fn pread_into(f: &File, buf: &mut Vec<u8>) -> Option<usize> {
    pread_into_with(|dst, off| f.read_at(dst, off), buf)
}

fn read_cg_file(slot: &mut Option<File>, retry: &mut bool, dir: &Path, name: &str, is_cgroupfs: bool, buf: &mut Vec<u8>) -> ReadStatus {
    #[cfg(not(unix))]
    {
        let _ = (slot, retry, is_cgroupfs);
        let Ok(f) = File::open(dir.join(name)) else { return ReadStatus::Error };
        match pread_into(&f, buf) {
            Some(n) => ReadStatus::Ok(n),
            None => ReadStatus::Error,
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if !is_cgroupfs
            && let Some(f) = slot.as_ref()
            && f.metadata().map_or(true, |m| m.nlink() == 0)
        {
            *slot = None;
            *retry = true;
        }
        if slot.is_none() {
            if !*retry {
                return ReadStatus::Absent;
            }
            match File::open(dir.join(name)) {
                Ok(f) => {
                    *slot = Some(f);
                    *retry = false;
                }
                Err(_) => return ReadStatus::Error,
            }
        }
        let f = slot.as_ref().expect("opened above");
        match pread_into(f, buf) {
            Some(n) => ReadStatus::Ok(n),
            None => {
                *slot = None;
                *retry = true;
                ReadStatus::Error
            }
        }
    }
}

struct CgEntry {
    relpath: String,
    dir: PathBuf,
    label: String,
    configured: bool,
    dir_ino: Option<u64>,
    f_cpu: Option<File>,
    f_mem: Option<File>,
    f_io: Option<File>,
    probed: bool,
    retry_cpu: bool,
    retry_mem: bool,
    retry_io: bool,
    id_cpu: Option<u32>,
    id_mem: Option<u32>,
    id_r: Option<u32>,
    id_w: Option<u32>,
    prev_cpu: Option<(u64, u64)>,
    prev_io: Option<(u64, u64, u64)>,
    active: bool,
}

impl CgEntry {
    fn clear_handles(&mut self) {
        self.f_cpu = None;
        self.f_mem = None;
        self.f_io = None;
        self.probed = false;
        self.retry_cpu = false;
        self.retry_mem = false;
        self.retry_io = false;
    }

    fn open_missing(&mut self) {
        #[cfg(unix)]
        {
            if self.f_cpu.is_none() {
                self.f_cpu = File::open(self.dir.join("cpu.stat")).ok();
            }
            if self.f_mem.is_none() {
                self.f_mem = File::open(self.dir.join("memory.current")).ok();
            }
            if self.f_io.is_none() {
                self.f_io = File::open(self.dir.join("io.stat")).ok();
            }
        }
        self.probed = true;
        self.retry_cpu = false;
        self.retry_mem = false;
        self.retry_io = false;
    }
}

/// Stateful sampler for per-cgroup historical series (`cg.<label>.*`).
pub struct CgroupSeries {
    cgroup_root: PathBuf,
    is_cgroupfs: bool,
    cfg: Cgroups,
    every_ns: u64,
    last_sample_ns: u64,
    last_discover_ns: u64,
    entries: Vec<CgEntry>,
    label_cache: std::collections::HashMap<String, String, crate::sys::FastBuildHasher>,
    read_buf: Vec<u8>,
}

impl CgroupSeries {
    /// Create a live sampler backed by `/sys/fs/cgroup`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn new(cfg: Cgroups) -> Self {
        Self::new_at(PathBuf::from("/sys/fs/cgroup"), cfg)
    }

    /// Create a sampler rooted at a custom directory (for tests).
    pub fn new_at(cgroup_root: PathBuf, cfg: Cgroups) -> Self {
        let every_secs = u64::from(cfg.every.max(2));
        let is_cgroupfs = is_cgroup2_fs(&cgroup_root);
        Self {
            cgroup_root,
            is_cgroupfs,
            cfg,
            every_ns: every_secs * 1_000_000_000,
            last_sample_ns: 0,
            last_discover_ns: 0,
            entries: Vec::new(),
            label_cache: std::collections::HashMap::default(),
            read_buf: vec![0u8; 4096],
        }
    }

    fn unique_label(entries: &[CgEntry], label_cache: &std::collections::HashMap<String, String, crate::sys::FastBuildHasher>, base: &str) -> String {
        let used = |cand: &str| entries.iter().any(|e| e.label == cand) || label_cache.values().any(|v| v == cand);
        if !used(base) {
            return base.to_string();
        }
        for suffix in 2u32..=128 {
            let sfx = format!("-{suffix}");
            let stem_len = 32usize.saturating_sub(sfx.len());
            let stem = crate::sys::str_prefix(base, stem_len);
            let cand = format!("{stem}{sfx}");
            if !used(&cand) {
                return cand;
            }
        }
        base.to_string()
    }

    fn ensure_entry(
        cgroup_root: &Path,
        entries: &mut Vec<CgEntry>,
        label_cache: &mut std::collections::HashMap<String, String, crate::sys::FastBuildHasher>,
        relpath: &str,
        configured: bool,
    ) {
        if let Some(existing) = entries.iter_mut().find(|e| e.relpath == relpath) {
            existing.configured |= configured;
            return;
        }
        if entries.len() >= MAX_CGROUPS {
            return;
        }
        let label = if let Some(cached) = label_cache.get(relpath) {
            cached.clone()
        } else {
            let base = sanitize_cg_label(relpath);
            let lbl = Self::unique_label(entries, label_cache, &base);
            if label_cache.len() < 256 {
                label_cache.insert(relpath.to_string(), lbl.clone());
            }
            lbl
        };
        let dir = cgroup_root.join(relpath.trim_start_matches('/'));
        entries.push(CgEntry {
            relpath: relpath.to_string(),
            dir,
            label,
            configured,
            dir_ino: None,
            f_cpu: None,
            f_mem: None,
            f_io: None,
            probed: false,
            retry_cpu: false,
            retry_mem: false,
            retry_io: false,
            id_cpu: None,
            id_mem: None,
            id_r: None,
            id_w: None,
            prev_cpu: None,
            prev_io: None,
            active: false,
        });
    }

    fn refresh_targets(&mut self) {
        let mut exclude = HashSet::new();
        let mut configured_paths = Vec::new();
        for p in &self.cfg.paths {
            if let Some(norm) = validate_cgroup_relpath(p)
                && norm != "/"
                && exclude.insert(norm.clone())
            {
                configured_paths.push(norm);
            }
        }
        for u in &self.cfg.units {
            if let Some(rel) = resolve_unit_path(&self.cgroup_root, u)
                && rel != "/"
                && exclude.insert(rel.clone())
            {
                configured_paths.push(rel);
            }
        }
        let auto_paths = if self.cfg.auto_top > 0 { discover_auto_top(&self.cgroup_root, self.cfg.auto_top as usize, &exclude) } else { Vec::new() };
        let keep: HashSet<&str> = configured_paths.iter().chain(auto_paths.iter()).map(String::as_str).collect();
        self.entries.retain(|e| keep.contains(e.relpath.as_str()));
        for e in &mut self.entries {
            e.configured = exclude.contains(e.relpath.as_str());
            match std::fs::metadata(&e.dir) {
                Ok(m) if m.is_dir() => {
                    let ino = m.ino();
                    if e.dir_ino != Some(ino) {
                        e.clear_handles();
                        e.dir_ino = Some(ino);
                        e.prev_cpu = None;
                        e.prev_io = None;
                    } else if e.probed {
                        // Pick up newly delegated controllers without reopening live handles.
                        e.open_missing();
                    }
                }
                _ => {
                    e.clear_handles();
                    e.dir_ino = None;
                    e.active = false;
                    e.prev_cpu = None;
                    e.prev_io = None;
                }
            }
        }
        for norm in &configured_paths {
            Self::ensure_entry(&self.cgroup_root, &mut self.entries, &mut self.label_cache, norm, true);
        }
        for rel in &auto_paths {
            Self::ensure_entry(&self.cgroup_root, &mut self.entries, &mut self.label_cache, rel, false);
        }
    }

    /// Sample configured and auto-discovered cgroups if `every_ns` has elapsed.
    /// Emits sparse values only on due ticks.
    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64) {
        if self.last_sample_ns != 0 && now_ns.saturating_sub(self.last_sample_ns) < self.every_ns {
            return;
        }
        self.last_sample_ns = now_ns.max(1);

        if self.last_discover_ns == 0 || now_ns.saturating_sub(self.last_discover_ns) >= AUTO_DISCOVER_NS {
            self.last_discover_ns = now_ns.max(1);
            self.refresh_targets();
        }

        let is_cgroupfs = self.is_cgroupfs;
        for entry in &mut self.entries {
            if !is_cgroupfs || !entry.probed {
                match std::fs::metadata(&entry.dir) {
                    Ok(m) if m.is_dir() => {
                        let ino = m.ino();
                        if entry.dir_ino != Some(ino) {
                            entry.clear_handles();
                            entry.dir_ino = Some(ino);
                            entry.prev_cpu = None;
                            entry.prev_io = None;
                        }
                        if !entry.probed {
                            entry.open_missing();
                        }
                    }
                    _ => {
                        entry.clear_handles();
                        entry.dir_ino = None;
                        entry.active = false;
                        entry.prev_cpu = None;
                        entry.prev_io = None;
                        continue;
                    }
                }
            }

            let mut any_metric = false;
            let mut any_err = false;

            match read_cg_file(&mut entry.f_cpu, &mut entry.retry_cpu, &entry.dir, "cpu.stat", is_cgroupfs, &mut self.read_buf) {
                ReadStatus::Ok(n) => {
                    if let Ok(cpu_text) = std::str::from_utf8(&self.read_buf[..n]) {
                        let st = parse_cpu_stat(cpu_text);
                        if st.usage_us > 0 || entry.prev_cpu.is_some() {
                            if let Some((prev, prev_ns)) = entry.prev_cpu
                                && now_ns > prev_ns
                                && st.usage_us >= prev
                            {
                                let dt_s = (now_ns - prev_ns) as f64 / 1e9;
                                let pct = ((st.usage_us - prev) as f64 / (dt_s * 1e6) * 100.0).min(100_000.0);
                                let id = *entry.id_cpu.get_or_insert_with(|| reg.add(&format!("cg.{}.cpu", entry.label), 10));
                                s.set_f(id, 10, pct);
                            }
                            entry.prev_cpu = Some((st.usage_us, now_ns));
                            any_metric = true;
                        }
                    }
                }
                ReadStatus::Error => any_err = true,
                ReadStatus::Absent => {}
            }

            match read_cg_file(&mut entry.f_mem, &mut entry.retry_mem, &entry.dir, "memory.current", is_cgroupfs, &mut self.read_buf) {
                ReadStatus::Ok(n) => {
                    if let Ok(mem_text) = std::str::from_utf8(&self.read_buf[..n])
                        && let Ok(bytes) = mem_text.trim().parse::<u64>()
                    {
                        let id = *entry.id_mem.get_or_insert_with(|| reg.add(&format!("cg.{}.mem", entry.label), 1));
                        s.set(id, bytes_to_mib(bytes));
                        any_metric = true;
                    }
                }
                ReadStatus::Error => any_err = true,
                ReadStatus::Absent => {}
            }

            match read_cg_file(&mut entry.f_io, &mut entry.retry_io, &entry.dir, "io.stat", is_cgroupfs, &mut self.read_buf) {
                ReadStatus::Ok(n) => {
                    if let Ok(io_text) = std::str::from_utf8(&self.read_buf[..n]) {
                        let (rbytes, wbytes) = parse_io_stat(io_text);
                        if rbytes > 0 || wbytes > 0 || entry.prev_io.is_some() {
                            if let Some((pr, pw, prev_ns)) = entry.prev_io
                                && now_ns > prev_ns
                                && rbytes >= pr
                                && wbytes >= pw
                            {
                                let dt_s = (now_ns - prev_ns) as f64 / 1e9;
                                let r_kib = (rbytes - pr) as f64 / (dt_s * 1024.0);
                                let w_kib = (wbytes - pw) as f64 / (dt_s * 1024.0);
                                let id_r = *entry.id_r.get_or_insert_with(|| reg.add(&format!("cg.{}.r", entry.label), 1));
                                let id_w = *entry.id_w.get_or_insert_with(|| reg.add(&format!("cg.{}.w", entry.label), 1));
                                s.set_f(id_r, 1, r_kib);
                                s.set_f(id_w, 1, w_kib);
                            }
                            entry.prev_io = Some((rbytes, wbytes, now_ns));
                            any_metric = true;
                        }
                    }
                }
                ReadStatus::Error => any_err = true,
                ReadStatus::Absent => {}
            }

            if any_err && is_cgroupfs {
                match std::fs::metadata(&entry.dir) {
                    Ok(m) if m.is_dir() => {
                        let ino = m.ino();
                        if entry.dir_ino != Some(ino) {
                            // Cgroup was removed and recreated at the same path; drop stale
                            // handles and baselines so the next tick primes cleanly.
                            entry.clear_handles();
                            entry.dir_ino = Some(ino);
                            entry.prev_cpu = None;
                            entry.prev_io = None;
                        }
                    }
                    _ => {
                        entry.clear_handles();
                        entry.dir_ino = None;
                        entry.active = false;
                        entry.prev_cpu = None;
                        entry.prev_io = None;
                        continue;
                    }
                }
            }

            entry.active = any_metric || entry.configured;
        }
    }

    /// Emit `cg.<label>=<relpath>` info lines for all active tracked cgroups.
    pub fn info(&self, out: &mut String) {
        for e in self.entries.iter().filter(|e| e.active) {
            let _ = writeln!(out, "cg.{}={}", e.label, e.relpath);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    #[test]
    fn failed_cpu_or_io_read_does_not_inflate_next_rate() {
        let root = TmpDir::new("cg-per-counter-ts");
        let u = root.0.join("system.slice/worker.service");
        std::fs::create_dir_all(&u).unwrap();
        std::fs::write(u.join("cpu.stat"), "usage_usec 1000000\n").unwrap();
        std::fs::write(u.join("memory.current"), (64u64 << 20).to_string()).unwrap();
        std::fs::write(u.join("io.stat"), "8:0 rbytes=102400 wbytes=204800\n").unwrap();

        let cfg = Cgroups { paths: vec!["/system.slice/worker.service".into()], every: 10, ..Default::default() };
        let mut cs = CgroupSeries::new_at(root.0.clone(), cfg);
        let mut reg = Registry::new();

        // Tick 1 (t=10s): prime CPU & IO baselines.
        let mut s1 = Sample::new();
        cs.sample(&mut reg, &mut s1, 10_000_000_000);

        // Tick 2 (t=20s): cpu.stat and io.stat temporarily missing while memory.current succeeds.
        std::fs::remove_file(u.join("cpu.stat")).unwrap();
        std::fs::remove_file(u.join("io.stat")).unwrap();
        let mut s2 = Sample::new();
        cs.sample(&mut reg, &mut s2, 20_000_000_000);

        // Tick 3 (t=30s): 20s elapsed since baseline; +20s CPU = 100.0%, +204800 B read = 10 KiB/s.
        std::fs::write(u.join("cpu.stat"), "usage_usec 21000000\n").unwrap();
        std::fs::write(u.join("io.stat"), "8:0 rbytes=307200 wbytes=409600\n").unwrap();
        let mut s3 = Sample::new();
        cs.sample(&mut reg, &mut s3, 30_000_000_000);

        assert_eq!(reg.find("cg.worker.cpu").map(|id| s3.get(id)), Some(1000));
        assert_eq!(reg.find("cg.worker.r").map(|id| s3.get(id)), Some(10));
        assert_eq!(reg.find("cg.worker.w").map(|id| s3.get(id)), Some(10));
    }

    #[test]
    fn parse_io_stat_sums_multiple_devices_and_ignores_noise() {
        let text = "\
8:0 rbytes=1048576 wbytes=2097152 rios=10 wios=20 dbytes=0 dios=0
259:0 rbytes=524288 wbytes=1048576 rios=5 wios=12
bad line without numbers
";
        assert_eq!(parse_io_stat(text), (1_572_864, 3_145_728));
        assert_eq!(parse_io_stat(""), (0, 0));
    }

    #[test]
    fn sanitize_cg_label_strips_suffixes_and_dots() {
        assert_eq!(sanitize_cg_label("/system.slice/postgresql.service"), "postgresql");
        assert_eq!(sanitize_cg_label("/system.slice/system-postgresql.slice/postgresql@16.service"), "postgresql_16");
        assert_eq!(sanitize_cg_label("/docker/0123456789abcdef0123456789abcdef"), "docker_0123456789ab");
        assert_eq!(sanitize_cg_label("/app/worker.1.foo"), "worker_1_foo");
        assert_eq!(sanitize_cg_label("/"), "cgroup");
    }

    #[test]
    fn resolve_unit_path_finds_direct_shorthand_and_templated_units() {
        let root = TmpDir::new("resolve");
        std::fs::create_dir_all(root.0.join("system.slice/postgresql.service")).unwrap();
        std::fs::create_dir_all(root.0.join("system.slice/system-worker.slice/worker@42.service")).unwrap();

        assert_eq!(resolve_unit_path(&root.0, "postgresql"), Some("/system.slice/postgresql.service".to_string()));
        assert_eq!(resolve_unit_path(&root.0, "postgresql.service"), Some("/system.slice/postgresql.service".to_string()));
        assert_eq!(resolve_unit_path(&root.0, "worker@42"), Some("/system.slice/system-worker.slice/worker@42.service".to_string()));
        assert_eq!(resolve_unit_path(&root.0, "missing.service"), None);
        assert_eq!(resolve_unit_path(&root.0, "../evil"), None);
        assert_eq!(resolve_unit_path(&root.0, "a/b"), None);
    }

    #[test]
    fn cgroup_series_samples_cpu_mem_io_and_handles_restart_and_collisions() {
        let root = TmpDir::new("sample");
        let u1 = root.0.join("system.slice/app.service");
        let u2 = root.0.join("app.service");
        std::fs::create_dir_all(&u1).unwrap();
        std::fs::create_dir_all(&u2).unwrap();

        std::fs::write(u1.join("cpu.stat"), "usage_usec 1000000\n").unwrap();
        std::fs::write(u1.join("memory.current"), (256u64 << 20).to_string()).unwrap();
        std::fs::write(u1.join("io.stat"), "8:0 rbytes=102400 wbytes=204800\n").unwrap();

        std::fs::write(u2.join("cpu.stat"), "usage_usec 500000\n").unwrap();
        std::fs::write(u2.join("memory.current"), (64u64 << 20).to_string()).unwrap();

        let cfg = Cgroups { paths: vec!["/system.slice/app.service".into(), "/app.service".into()], every: 10, ..Default::default() };
        let mut cs = CgroupSeries::new_at(root.0.clone(), cfg);
        let mut reg = Registry::new();

        // First sample: registers mem immediately, primes CPU and IO deltas.
        let mut s1 = Sample::new();
        cs.sample(&mut reg, &mut s1, 10_000_000_000);
        assert_eq!(reg.find("cg.app.mem").map(|id| s1.get(id)), Some(256));
        assert_eq!(reg.find("cg.app-2.mem").map(|id| s1.get(id)), Some(64));
        assert!(reg.find("cg.app.cpu").is_none());

        // Intermediate tick before 10 s: sparse (nothing emitted).
        let mut s_mid = Sample::new();
        cs.sample(&mut reg, &mut s_mid, 15_000_000_000);
        assert!(s_mid.vals.is_empty());

        // Second due tick at +10 s: +5s CPU (50%), +100 KiB read -> 10 KiB/s, +200 KiB write -> 20 KiB/s.
        std::fs::write(u1.join("cpu.stat"), "usage_usec 6000000\n").unwrap();
        std::fs::write(u1.join("memory.current"), (300u64 << 20).to_string()).unwrap();
        std::fs::write(u1.join("io.stat"), "8:0 rbytes=204800 wbytes=409600\n").unwrap();

        let mut s2 = Sample::new();
        cs.sample(&mut reg, &mut s2, 20_000_000_000);
        assert_eq!(reg.find("cg.app.cpu").map(|id| s2.get(id)), Some(500)); // 50.0% * 10
        assert_eq!(reg.find("cg.app.mem").map(|id| s2.get(id)), Some(300));
        assert_eq!(reg.find("cg.app.r").map(|id| s2.get(id)), Some(10));
        assert_eq!(reg.find("cg.app.w").map(|id| s2.get(id)), Some(20));

        let mut info = String::new();
        cs.info(&mut info);
        assert!(info.contains("cg.app=/system.slice/app.service\n"), "{info}");
        assert!(info.contains("cg.app-2=/app.service\n"), "{info}");

        // Unit disappears then restarts with lower counter: resets cleanly without spike.
        std::fs::remove_dir_all(&u1).unwrap();
        let mut s3 = Sample::new();
        cs.sample(&mut reg, &mut s3, 30_000_000_000);
        let mut info2 = String::new();
        cs.info(&mut info2);
        assert!(!info2.contains("cg.app="), "{info2}");

        std::fs::create_dir_all(&u1).unwrap();
        std::fs::write(u1.join("cpu.stat"), "usage_usec 100000\n").unwrap();
        std::fs::write(u1.join("memory.current"), (32u64 << 20).to_string()).unwrap();
        let mut s4 = Sample::new();
        cs.sample(&mut reg, &mut s4, 40_000_000_000);
        // Only mem emitted on restart prime tick (cpu delta reset).
        let cpu_id = reg.find("cg.app.cpu").unwrap();
        assert_eq!(s4.get(cpu_id), crate::series::MISSING);
        assert_eq!(s4.get(reg.find("cg.app.mem").unwrap()), 32);
    }

    #[test]
    fn discover_auto_top_ranks_and_caps_candidates() {
        let root = TmpDir::new("autotop");
        for (name, mib, cpu_s) in [("alpha.service", 100u64, 5u64), ("beta.service", 800, 10), ("gamma.service", 300, 50), ("idle.service", 0, 0)] {
            let d = root.0.join("system.slice").join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("memory.current"), (mib << 20).to_string()).unwrap();
            std::fs::write(d.join("cpu.stat"), format!("usage_usec {}\n", cpu_s * 1_000_000)).unwrap();
        }
        let mut excl = HashSet::new();
        excl.insert("/system.slice/beta.service".to_string());
        let top = discover_auto_top(&root.0, 2, &excl);
        assert_eq!(top, vec!["/system.slice/gamma.service".to_string(), "/system.slice/alpha.service".to_string()]);
    }

    #[test]
    fn auto_top_reconciles_rotating_workloads_without_exhausting_slots() {
        let root = TmpDir::new("rotate");
        let cfg = Cgroups { every: 2, auto_top: 1, ..Default::default() };
        let mut cs = CgroupSeries::new_at(root.0.clone(), cfg);
        let mut reg = Registry::new();
        for i in 0..40usize {
            let name = format!("job{i}.service");
            let d = root.0.join("system.slice").join(&name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("memory.current"), (((i + 1) as u64 * 100) << 20).to_string()).unwrap();
            std::fs::write(d.join("cpu.stat"), format!("usage_usec {}\n", (i + 1) * 1_000_000)).unwrap();
            let mut s = Sample::new();
            // Advance by AUTO_DISCOVER_NS so every iteration refreshes targets.
            cs.sample(&mut reg, &mut s, (i as u64 + 1) * AUTO_DISCOVER_NS);
        }
        let mut info = String::new();
        cs.info(&mut info);
        assert!(info.contains("cg.job39=/system.slice/job39.service\n"), "{info}");
        assert!(!info.contains("cg.job0="), "{info}");
        assert_eq!(info.lines().count(), 1, "{info}");
    }

    #[test]
    fn persistent_fds_reuse_open_handles_and_recover_from_recreation_and_large_io_stat() {
        let root = TmpDir::new("cg-persist");
        let u = root.0.join("system.slice/db.service");
        std::fs::create_dir_all(&u).unwrap();
        std::fs::write(u.join("cpu.stat"), "usage_usec 1000000\n").unwrap();
        std::fs::write(u.join("memory.current"), (128u64 << 20).to_string()).unwrap();
        // >4 KiB io.stat (100 devices) to exercise buffer growth + pread_all fallback.
        let mut io1 = String::new();
        let mut io2 = String::new();
        for d in 0..100u64 {
            let _ = writeln!(io1, "259:{d} rbytes=1024 wbytes=2048 rios=1 wios=1 dbytes=0 dios=0");
            let _ = writeln!(io2, "259:{d} rbytes=2048 wbytes=4096 rios=2 wios=2 dbytes=0 dios=0");
        }
        assert!(io1.len() > 4096);
        std::fs::write(u.join("io.stat"), &io1).unwrap();

        let cfg = Cgroups { paths: vec!["/system.slice/db.service".into()], every: 10, ..Default::default() };
        let mut cs = CgroupSeries::new_at(root.0.clone(), cfg);
        let mut reg = Registry::new();

        // Tick 1: opens persistent handles and primes baselines.
        let mut s1 = Sample::new();
        cs.sample(&mut reg, &mut s1, 10_000_000_000);
        assert_eq!(reg.find("cg.db.mem").map(|id| s1.get(id)), Some(128));
        #[cfg(unix)]
        let fds_before = {
            use std::os::fd::AsRawFd;
            let e = &cs.entries[0];
            (e.f_cpu.as_ref().unwrap().as_raw_fd(), e.f_mem.as_ref().unwrap().as_raw_fd(), e.f_io.as_ref().unwrap().as_raw_fd())
        };

        // Tick 2: update in place; same FDs are reused via pread without reopening.
        std::fs::write(u.join("cpu.stat"), "usage_usec 3000000\n").unwrap();
        std::fs::write(u.join("memory.current"), (256u64 << 20).to_string()).unwrap();
        std::fs::write(u.join("io.stat"), &io2).unwrap();
        let mut s2 = Sample::new();
        cs.sample(&mut reg, &mut s2, 20_000_000_000);
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let e = &cs.entries[0];
            let fds_after = (e.f_cpu.as_ref().unwrap().as_raw_fd(), e.f_mem.as_ref().unwrap().as_raw_fd(), e.f_io.as_ref().unwrap().as_raw_fd());
            assert_eq!(fds_after, fds_before, "expected persistent FDs to be reused across ticks");
        }
        assert_eq!(reg.find("cg.db.cpu").map(|id| s2.get(id)), Some(200)); // +2s / 10s = 20.0%
        assert_eq!(reg.find("cg.db.mem").map(|id| s2.get(id)), Some(256));
        assert_eq!(reg.find("cg.db.r").map(|id| s2.get(id)), Some(10)); // 100 * 1 KiB / 10s = 10 KiB/s
        assert_eq!(reg.find("cg.db.w").map(|id| s2.get(id)), Some(20)); // 100 * 2 KiB / 10s = 20 KiB/s

        // Remove and recreate directory between ticks (new inode): resets baselines cleanly.
        std::fs::remove_dir_all(&u).unwrap();
        std::fs::create_dir_all(&u).unwrap();
        std::fs::write(u.join("cpu.stat"), "usage_usec 500000\n").unwrap();
        std::fs::write(u.join("memory.current"), (48u64 << 20).to_string()).unwrap();
        let mut s3 = Sample::new();
        cs.sample(&mut reg, &mut s3, 30_000_000_000);
        assert_eq!(s3.get(reg.find("cg.db.cpu").unwrap()), crate::series::MISSING);
        assert_eq!(s3.get(reg.find("cg.db.mem").unwrap()), 48);
    }

    /// Regression test for Linux cgroup2 `seq_file` multi-chunk reads where
    /// each `pread` stops at a line boundary strictly `< 4096` bytes:
    /// `pread_into_with` must keep reading until `Ok(0)` (EOF) and never
    /// silently truncate `io.stat` entries past 4 KiB.
    #[test]
    fn pread_into_reads_seq_file_short_chunks_past_4k_to_eof() {
        // Build a ~10 KiB `io.stat` payload with 160 block devices.
        let mut payload = String::new();
        for i in 0..160u64 {
            let _ = writeln!(payload, "259:{i} rbytes={} wbytes={} rios=1 wios=1 dbytes=0 dios=0", 1024 * (i + 1), 2048 * (i + 1));
        }
        assert!(payload.len() > 8192, "payload len={}", payload.len());
        let bytes = payload.as_bytes();

        // Simulate Linux `seq_file`: each read stops at the last `\n` within
        // 4096 bytes (strictly < 4096 bytes per call!) until EOF.
        let mut calls = 0usize;
        let mut buf = Vec::new();
        let got_len = pread_into_with(
            |dst, off| {
                calls += 1;
                let off = off as usize;
                if off >= bytes.len() {
                    return Ok(0);
                }
                let rem = &bytes[off..];
                let cap = dst.len().min(4096).min(rem.len());
                let chunk_len = if cap < rem.len() {
                    // Stop at the last newline strictly before 4096 (seq_file line boundary).
                    rem[..cap].iter().rposition(|&b| b == b'\n').map_or(cap, |p| p + 1)
                } else {
                    cap
                };
                dst[..chunk_len].copy_from_slice(&rem[..chunk_len]);
                Ok(chunk_len)
            },
            &mut buf,
        )
        .unwrap();

        assert!(calls >= 4, "expected multiple short seq_file chunks + EOF, got {calls} calls");
        assert_eq!(&buf[..got_len], bytes, "seq_file short chunks must not be truncated");
        let (r, w) = parse_io_stat(std::str::from_utf8(&buf[..got_len]).unwrap());
        let expected_r: u64 = (1..=160).map(|i| 1024 * i).sum();
        let expected_w: u64 = (1..=160).map(|i| 2048 * i).sum();
        assert_eq!((r, w), (expected_r, expected_w));
    }
}
