use super::*;

// ---------------------------------------------------------------- quota evaluation

/// Effective tightest finite limits across a cgroup v2 ancestor chain.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CgroupLimits {
    /// Tightest finite non-zero `memory.max` (bytes).
    pub mem_max: Option<u64>,
    /// Tightest finite `memory.swap.max` (bytes; `Some(0)` means swap disabled).
    pub swap_max: Option<u64>,
    /// Tightest finite `cpu.max` (cores, `quota / period`).
    pub cpu_max: Option<f64>,
    /// Count of CPUs in `cpuset.cpus.effective`.
    pub cpuset_cpus: Option<usize>,
}

impl CgroupLimits {
    /// Tightest CPU core limit combining `cpu.max` and `cpuset.cpus.effective`.
    pub fn effective_cpu_limit(&self) -> Option<f64> {
        match (self.cpu_max, self.cpuset_cpus.map(|n| n as f64)) {
            (Some(q), Some(s)) => Some(q.min(s)),
            (Some(q), None) => Some(q),
            (None, Some(s)) => Some(s),
            (None, None) => None,
        }
    }

    /// Effective CPU limit only when strictly tighter than `host_cores`
    /// (or any finite positive limit if `host_cores == 0`).
    pub fn constrained_cpus(&self, host_cores: usize) -> Option<f64> {
        let lim = self.effective_cpu_limit()?;
        if !lim.is_finite() || lim <= 0.0 {
            return None;
        }
        if host_cores > 0 && lim >= host_cores as f64 {
            return None;
        }
        Some(lim)
    }

    /// Effective memory limit in bytes only when strictly tighter than
    /// `host_total_bytes` (or any non-zero limit if `host_total_bytes == 0`).
    pub fn constrained_mem_bytes(&self, host_total_bytes: u64) -> Option<u64> {
        let lim = self.mem_max.filter(|&v| v > 0)?;
        if host_total_bytes > 0 && lim >= host_total_bytes {
            return None;
        }
        Some(lim)
    }
}

/// Walk `ancestors` (leaf to root) and compute the tightest finite limits.
#[cfg(test)]
pub fn read_limits_from_ancestors(ancestors: &[PathBuf]) -> CgroupLimits {
    let mut lim = CgroupLimits::default();
    for dir in ancestors {
        if let Ok(s) = std::fs::read_to_string(dir.join("memory.max"))
            && let Some(v) = parse_cgroup_bytes_limit(&s).filter(|&v| v > 0)
        {
            lim.mem_max = Some(lim.mem_max.map_or(v, |cur| cur.min(v)));
        }
        if let Ok(s) = std::fs::read_to_string(dir.join("memory.swap.max"))
            && let Some(v) = parse_cgroup_bytes_limit(&s)
        {
            lim.swap_max = Some(lim.swap_max.map_or(v, |cur| cur.min(v)));
        }
        if let Ok(s) = std::fs::read_to_string(dir.join("cpu.max"))
            && let Some(v) = parse_cpu_max(&s)
        {
            lim.cpu_max = Some(lim.cpu_max.map_or(v, |cur| cur.min(v)));
        }
    }
    if let Some(leaf) = ancestors.first()
        && let Ok(s) = std::fs::read_to_string(leaf.join("cpuset.cpus.effective"))
    {
        lim.cpuset_cpus = parse_cpuset_count(&s);
    }
    lim
}

/// Container memory breakdown in MiB derived from cgroup v2 `memory.max`,
/// `memory.current`, and `memory.stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContainerMemMib {
    pub total: i64,
    pub used: i64,
    pub avail: i64,
    pub cache: i64,
    pub free: i64,
    pub wired: i64,
    pub app: i64,
}

/// Convert bytes to nearest MiB, clamped to `i64::MAX`.
pub fn bytes_to_mib(bytes: u64) -> i64 {
    (bytes.saturating_add(524_288) / 1_048_576).min(i64::MAX as u64) as i64
}

/// Compute container memory series (MiB) from effective `memory.max`,
/// `memory.current`, and optional `memory.stat`.
///
/// Matches Docker / Kubernetes cgroup v2 working-set accounting:
/// `used = clamp(current - inactive_file, 0, limit)` and `avail = total - used`.
/// Guarantees `0 <= used <= total`, `used + avail == total`, and `app + wired == used`.
pub fn compute_container_mem(limit_bytes: u64, current_bytes: u64, stat: Option<MemoryStat>) -> Option<ContainerMemMib> {
    if limit_bytes == 0 {
        return None;
    }
    let total = bytes_to_mib(limit_bytes);
    let st = stat.unwrap_or_default();
    let used_bytes = current_bytes.saturating_sub(st.inactive_file).min(limit_bytes);
    let cur = current_bytes.min(limit_bytes);
    let used = bytes_to_mib(used_bytes).min(total);
    let avail = total.saturating_sub(used);
    let free = bytes_to_mib(limit_bytes.saturating_sub(cur)).min(total);
    let cache = bytes_to_mib(st.cache().min(cur)).min(total);
    let wired = bytes_to_mib(st.wired().min(used_bytes)).min(used);
    let app = used.saturating_sub(wired);
    Some(ContainerMemMib { total, used, avail, cache, free, wired, app })
}

/// Compute container swap `(total_mib, used_mib)` when cgroup v2 constrains
/// swap (`swap_max <= host_swap_total_bytes`). Returns `None` if unconstrained.
pub fn compute_container_swap(swap_max_bytes: Option<u64>, swap_current_bytes: Option<u64>, host_swap_total_bytes: u64) -> Option<(i64, i64)> {
    let max_b = swap_max_bytes?;
    if max_b > host_swap_total_bytes {
        return None;
    }
    if max_b == 0 {
        return Some((0, 0));
    }
    let cur_b = swap_current_bytes?.min(max_b);
    let total = bytes_to_mib(max_b);
    let used = bytes_to_mib(cur_b).min(total);
    Some((total, used))
}

/// Container CPU utilization (%) derived from two cgroup v2 `cpu.stat`
/// readings over `dt_s` seconds, normalized against `effective_cpus`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContainerCpu {
    pub busy: f64,
    pub usr: f64,
    pub sys: f64,
}

/// Compute container CPU percentages from `prev` -> `cur` `cpu.stat` over `dt_s`
/// seconds against `effective_cpus` cores.
///
/// Returns `None` on non-positive/non-finite `dt_s` or `effective_cpus`, or on
/// a backwards counter (reset / recreated cgroup). Clamps `busy` to `[0.0, 100.0]`
/// and splits `usr` / `sys` proportionally so `usr + sys <= busy`.
pub fn compute_container_cpu(prev: parse::CpuStat, cur: parse::CpuStat, dt_s: f64, effective_cpus: f64) -> Option<ContainerCpu> {
    if !dt_s.is_finite() || dt_s <= 0.0 || !effective_cpus.is_finite() || effective_cpus <= 0.0 {
        return None;
    }
    let d_usage = cur.usage_us.checked_sub(prev.usage_us)?;
    let capacity_us = effective_cpus * dt_s * 1e6;
    if !capacity_us.is_finite() || capacity_us <= 0.0 {
        return None;
    }
    let busy = ((d_usage as f64 / capacity_us) * 100.0).clamp(0.0, 100.0);
    let d_user = cur.user_us.saturating_sub(prev.user_us) as f64;
    let d_sys = cur.system_us.saturating_sub(prev.system_us) as f64;
    let split_sum = d_user + d_sys;
    let (usr, sys) = if split_sum > 0.0 {
        let u = (busy * (d_user / split_sum)).clamp(0.0, busy);
        let s = (busy - u).clamp(0.0, busy);
        (u, s)
    } else {
        (0.0, 0.0)
    };
    Some(ContainerCpu { busy, usr, sys })
}

/// Format a finite positive CPU core quota cleanly for the `cgroup.cpu_quota`
/// info key (e.g. `2.0` -> `"2"`, `1.5` -> `"1.5"`, `0.25` -> `"0.25"`).
pub fn format_cpu_quota(cores: f64) -> String {
    let raw = if cores < 0.01 { format!("{cores:.4}") } else { format!("{:.2}", (cores * 100.0).round() / 100.0) };
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "0" { format!("{cores}") } else { trimmed.to_string() }
}

// ---------------------------------------------------------------- live handle

pub(super) fn open_file(path: &Path) -> Option<File> {
    File::open(path).ok()
}

pub(super) fn pread_str<'a>(f: &Option<File>, buf: &'a mut [u8]) -> Option<&'a str> {
    let bytes = pread_one(f.as_ref()?, buf)?;
    std::str::from_utf8(bytes).ok()
}

/// Read an entire kernfs file via `pread` up to `max_bytes` and pass its UTF-8
/// text to `f_parse` without allocating on the common <= 511-byte fast path.
/// Returns `None` if the file exceeds `max_bytes` so callers never parse
/// truncated CPU lists.
pub(super) fn with_pread_untruncated_utf8<T>(f: &File, max_bytes: usize, f_parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    const SMALL: usize = 512;
    let mut small = [0u8; SMALL];
    if max_bytes < SMALL {
        let bytes = pread_one(f, &mut small[..max_bytes + 1])?;
        if bytes.len() > max_bytes {
            return None;
        }
        return f_parse(std::str::from_utf8(bytes).ok()?);
    }
    let bytes = pread_one(f, &mut small)?;
    if bytes.len() < SMALL {
        return f_parse(std::str::from_utf8(bytes).ok()?);
    }
    let mut big = vec![0u8; max_bytes + 1];
    let bytes = pread_all(f, &mut big)?;
    if bytes.len() > max_bytes {
        return None;
    }
    f_parse(std::str::from_utf8(bytes).ok()?)
}

#[cfg(test)]
pub(super) fn pread_untruncated_utf8(f: &File, max_bytes: usize) -> Option<String> {
    with_pread_untruncated_utf8(f, max_bytes, |s| Some(s.to_string()))
}

pub(super) struct AncestorFiles {
    pub(super) dir: PathBuf,
    pub(super) f_mem_max: Option<File>,
    pub(super) f_swap_max: Option<File>,
    pub(super) f_cpu_max: Option<File>,
}

impl AncestorFiles {
    pub(super) fn open(dir: PathBuf) -> Self {
        let f_mem_max = open_file(&dir.join("memory.max"));
        let f_swap_max = open_file(&dir.join("memory.swap.max"));
        let f_cpu_max = open_file(&dir.join("cpu.max"));
        AncestorFiles { dir, f_mem_max, f_swap_max, f_cpu_max }
    }

    pub(super) fn reopen_missing(&mut self) {
        if self.f_mem_max.is_none() {
            self.f_mem_max = open_file(&self.dir.join("memory.max"));
        }
        if self.f_swap_max.is_none() {
            self.f_swap_max = open_file(&self.dir.join("memory.swap.max"));
        }
        if self.f_cpu_max.is_none() {
            self.f_cpu_max = open_file(&self.dir.join("cpu.max"));
        }
    }
}

/// Active container cgroup v2 sampler with pre-opened kernfs handles so
/// sampling and periodic limit refreshes (e.g. `docker update`) issue only
/// `pread` calls without opening files on every tick.
pub struct ContainerCgroup {
    pub(super) ancestors: Vec<AncestorFiles>,
    pub(super) f_mem_current: Option<File>,
    pub(super) f_mem_stat: Option<File>,
    pub(super) f_swap_current: Option<File>,
    pub(super) f_cpu_stat: Option<File>,
    pub(super) f_cpuset_eff: Option<File>,
    pub(super) limits: CgroupLimits,
    pub(super) cpu_prev: Option<parse::CpuStat>,
    /// only cgroup v1 (or a hybrid of the two) is mounted: no limit is read
    pub v1: bool,
}

impl ContainerCgroup {
    /// Detect a container cgroup v2 environment on the live Linux system.
    pub fn detect() -> Option<Self> {
        Self::detect_at(Path::new("/"), Path::new("/proc"), Path::new("/sys/fs/cgroup"))
    }

    /// Detect a container cgroup v2 environment under custom roots (for tests).
    pub fn detect_at(fs_root: &Path, proc_root: &Path, cgroup_root: &Path) -> Option<Self> {
        let dirs = detect_container_cgroup(fs_root, proc_root, cgroup_root)?;
        let leaf = dirs.first()?.clone();
        let ancestors: Vec<AncestorFiles> = dirs.into_iter().map(AncestorFiles::open).collect();
        let mut cg = ContainerCgroup {
            ancestors,
            f_mem_current: open_file(&leaf.join("memory.current")),
            f_mem_stat: open_file(&leaf.join("memory.stat")),
            f_swap_current: open_file(&leaf.join("memory.swap.current")),
            f_cpu_stat: open_file(&leaf.join("cpu.stat")),
            f_cpuset_eff: open_file(&leaf.join("cpuset.cpus.effective")),
            limits: CgroupLimits::default(),
            cpu_prev: None,
            // every v2 mount has the file at its root
            v1: !cgroup_root.join("cgroup.controllers").exists(),
        };
        cg.refresh_limits();
        Some(cg)
    }

    pub fn limits(&self) -> CgroupLimits {
        self.limits
    }

    /// Re-read `memory.max`, `memory.swap.max`, `cpu.max`, and
    /// `cpuset.cpus.effective` via `pread` to pick up live quota changes
    /// (`docker update --memory` / `--cpus`) without reopening files.
    pub fn refresh_limits(&mut self) {
        let mut lim = CgroupLimits::default();
        let mut buf = [0u8; 64];
        for anc in &self.ancestors {
            if let Some(s) = pread_str(&anc.f_mem_max, &mut buf)
                && let Some(v) = parse_cgroup_bytes_limit(s).filter(|&v| v > 0)
            {
                lim.mem_max = Some(lim.mem_max.map_or(v, |cur| cur.min(v)));
            }
            if let Some(s) = pread_str(&anc.f_swap_max, &mut buf)
                && let Some(v) = parse_cgroup_bytes_limit(s)
            {
                lim.swap_max = Some(lim.swap_max.map_or(v, |cur| cur.min(v)));
            }
            if let Some(s) = pread_str(&anc.f_cpu_max, &mut buf)
                && let Some(v) = parse_cpu_max(s)
            {
                lim.cpu_max = Some(lim.cpu_max.map_or(v, |cur| cur.min(v)));
            }
        }
        if let Some(f) = &self.f_cpuset_eff {
            lim.cpuset_cpus = with_pread_untruncated_utf8(f, 65_536, parse_cpuset_count);
        }
        self.limits = lim;
    }

    /// Attempt to open any cgroup files that were absent at startup (called
    /// on the 60 s rescan), then refresh limits.
    pub fn reopen_missing(&mut self) {
        for anc in &mut self.ancestors {
            anc.reopen_missing();
        }
        if let Some(leaf) = self.ancestors.first().map(|a| a.dir.clone()) {
            if self.f_mem_current.is_none() {
                self.f_mem_current = open_file(&leaf.join("memory.current"));
            }
            if self.f_mem_stat.is_none() {
                self.f_mem_stat = open_file(&leaf.join("memory.stat"));
            }
            if self.f_swap_current.is_none() {
                self.f_swap_current = open_file(&leaf.join("memory.swap.current"));
            }
            if self.f_cpu_stat.is_none() {
                self.f_cpu_stat = open_file(&leaf.join("cpu.stat"));
            }
            if self.f_cpuset_eff.is_none() {
                self.f_cpuset_eff = open_file(&leaf.join("cpuset.cpus.effective"));
            }
        }
        self.refresh_limits();
    }

    /// Whether cgroup v2 CPU quota accounting should replace host `/proc/stat`
    /// total CPU percentages on this tick.
    pub fn tracks_cpu_quota(&self, host_cores: usize) -> bool {
        self.f_cpu_stat.is_some() && self.limits.constrained_cpus(host_cores).is_some()
    }

    /// Read `cpu.stat` (keeping `cpu_prev` warm even when unconstrained so a
    /// live `docker update --cpus` takes effect with zero missed ticks) and
    /// compute container CPU percentages when constrained below `host_cores`.
    pub fn sample_cpu(&mut self, dt_s: f64, host_cores: usize) -> Option<ContainerCpu> {
        let mut buf = [0u8; 512];
        let text = pread_str(&self.f_cpu_stat, &mut buf)?;
        let cur = parse::parse_cpu_stat(text);
        let prev = self.cpu_prev.replace(cur)?;
        let eff = self.limits.constrained_cpus(host_cores)?;
        compute_container_cpu(prev, cur, dt_s, eff)
    }

    /// Sample container memory breakdown when `memory.max` is strictly tighter
    /// than `host_mem_total_bytes`.
    pub fn sample_mem(&self, host_mem_total_bytes: u64, buf: &mut [u8]) -> Option<ContainerMemMib> {
        let limit_bytes = self.limits.constrained_mem_bytes(host_mem_total_bytes)?;
        let mut cur_buf = [0u8; 64];
        let current_bytes = parse::parse_u64(pread_str(&self.f_mem_current, &mut cur_buf)?.trim())?;
        let stat = self.f_mem_stat.as_ref().and_then(|f| pread_one(f, buf)).and_then(|b| std::str::from_utf8(b).ok()).map(parse_memory_stat);
        compute_container_mem(limit_bytes, current_bytes, stat)
    }

    /// Sample container swap `(total_mib, used_mib)` when `memory.swap.max` is
    /// finite and `<= host_swap_total_bytes`.
    pub fn sample_swap(&self, host_swap_total_bytes: u64) -> Option<(i64, i64)> {
        let max_b = self.limits.swap_max?;
        if max_b == 0 {
            return compute_container_swap(Some(0), None, host_swap_total_bytes);
        }
        let mut cur_buf = [0u8; 64];
        let cur_b = pread_str(&self.f_swap_current, &mut cur_buf).and_then(|s| parse::parse_u64(s.trim()));
        compute_container_swap(Some(max_b), cur_b, host_swap_total_bytes)
    }
}
