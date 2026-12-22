//! Linux container detection and cgroup v2 CPU/memory quota awareness.
//!
//! Compiled on all platforms (without Linux-only syscalls) so the parsing,
//! hierarchy walking, container detection, and quota evaluation fixture tests
//! run on macOS, Linux, and Windows alike.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use super::parse;
use crate::sys::{pread_all, pread_one};
use std::fs::File;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------- parsers

/// Parse a cgroup v2 byte limit file (`memory.max` or `memory.swap.max`).
/// Returns `None` for `"max"` (unlimited), empty, or malformed input.
/// Returns `Some(0)` for `"0"` (valid for `memory.swap.max`; callers checking
/// `memory.max` require `limit > 0`).
pub fn parse_cgroup_bytes_limit(text: &str) -> Option<u64> {
    let tok = text.trim();
    if tok.is_empty() || tok == "max" {
        return None;
    }
    tok.parse::<u64>().ok()
}

/// Parse a cgroup v2 `cpu.max` file (`"<quota> <period>"`).
/// Returns effective CPU cores (`quota / period`) when finite and positive, or
/// `None` for `"max <period>"`, zero quota, zero period, or malformed input.
pub fn parse_cpu_max(text: &str) -> Option<f64> {
    let mut f = parse::fields(text.trim());
    let quota_s = f.next()?;
    let period_s = f.next()?;
    if f.next().is_some() || quota_s == "max" {
        return None;
    }
    let quota: u64 = quota_s.parse().ok()?;
    let period: u64 = period_s.parse().ok()?;
    if quota == 0 || period == 0 {
        return None;
    }
    let cores = quota as f64 / period as f64;
    (cores.is_finite() && cores > 0.0).then_some(cores)
}

fn parse_cpuset_part(part: &str) -> Option<(u32, u32)> {
    let part = part.trim();
    if part.is_empty() {
        return None;
    }
    if let Some((a, b)) = part.split_once('-') {
        let start: u32 = a.parse().ok()?;
        let end: u32 = b.parse().ok()?;
        if start > end || end >= 65_536 {
            return None;
        }
        Some((start, end))
    } else {
        let cpu: u32 = part.parse().ok()?;
        if cpu >= 65_536 {
            return None;
        }
        Some((cpu, cpu))
    }
}

fn count_merged_ranges(ranges: &mut [(u32, u32)]) -> Option<usize> {
    if ranges.is_empty() {
        return None;
    }
    ranges.sort_unstable();
    let mut count: usize = 0;
    let mut cur = ranges[0];
    for &(s, e) in &ranges[1..] {
        if s <= cur.1.saturating_add(1) {
            cur.1 = cur.1.max(e);
        } else {
            count = count.saturating_add((cur.1 - cur.0) as usize + 1);
            cur = (s, e);
        }
    }
    count = count.saturating_add((cur.1 - cur.0) as usize + 1);
    (count > 0).then_some(count)
}

/// Parse a Linux CPU list (such as `cpuset.cpus.effective`, e.g. `"0-3,8,10-11"`).
/// Returns the count of distinct CPUs, or `None` if empty or malformed.
/// Uses a small stack buffer for up to 16 comma-separated segments (zero heap
/// allocations on common container configs) and spills to a `Vec` for sparse lists.
pub fn parse_cpuset_count(text: &str) -> Option<usize> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains(',') {
        let (s, e) = parse_cpuset_part(trimmed)?;
        return Some((e - s) as usize + 1);
    }
    let mut stack = [(0u32, 0u32); 16];
    let mut len = 0usize;
    let mut spill: Option<Vec<(u32, u32)>> = None;
    for part in trimmed.split(',') {
        let range = parse_cpuset_part(part)?;
        if let Some(vec) = &mut spill {
            vec.push(range);
        } else if len < stack.len() {
            stack[len] = range;
            len += 1;
        } else {
            let mut v = Vec::with_capacity(32);
            v.extend_from_slice(&stack);
            v.push(range);
            spill = Some(v);
        }
    }
    if let Some(mut vec) = spill { count_merged_ranges(&mut vec) } else { count_merged_ranges(&mut stack[..len]) }
}

/// Selected fields from cgroup v2 `memory.stat` (bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryStat {
    pub anon: u64,
    pub file: u64,
    pub inactive_file: u64,
    pub slab_reclaimable: u64,
    pub slab_unreclaimable: u64,
    pub kernel_stack: u64,
    pub pagetables: u64,
    pub percpu: u64,
}

impl MemoryStat {
    /// Unreclaimable kernel memory in bytes, matching `MemInfo::wired()`.
    pub fn wired(&self) -> u64 {
        self.slab_unreclaimable.saturating_add(self.kernel_stack).saturating_add(self.pagetables).saturating_add(self.percpu)
    }

    /// Page cache + reclaimable slab in bytes, matching host `mem.cache`.
    pub fn cache(&self) -> u64 {
        self.file.saturating_add(self.slab_reclaimable)
    }
}

/// Parse cgroup v2 `memory.stat` (`key value` lines, bytes).
/// Matches keys before parsing numbers so unused lines skip `u64` parsing.
pub fn parse_memory_stat(text: &str) -> MemoryStat {
    let mut st = MemoryStat::default();
    for line in text.as_bytes().split(|&b| b == b'\n') {
        let mut line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(k) = parse::next_field(&mut line) else { continue };
        let slot = match k {
            b"anon" => &mut st.anon,
            b"file" => &mut st.file,
            b"inactive_file" => &mut st.inactive_file,
            b"slab_reclaimable" => &mut st.slab_reclaimable,
            b"slab_unreclaimable" => &mut st.slab_unreclaimable,
            b"kernel_stack" => &mut st.kernel_stack,
            b"pagetables" => &mut st.pagetables,
            b"percpu" => &mut st.percpu,
            _ => continue,
        };
        if let Some(v) = parse::next_field(&mut line).and_then(parse::parse_u64_bytes) {
            *slot = v;
        }
    }
    st
}

// ---------------------------------------------------------------- path & container detection

/// Validate and normalize a cgroup v2 relative path (`/` or `/a/b/c`).
/// Rejects paths not starting with `/`, `.` / `..` traversal components,
/// NUL bytes, and backslashes.
pub fn validate_cgroup_relpath(raw: &str) -> Option<String> {
    if !raw.starts_with('/') || raw.contains('\0') || raw.contains('\\') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() { Some("/".to_string()) } else { Some(format!("/{}", parts.join("/"))) }
}

/// Parse and validate the unified cgroup v2 path (`0::<path>`) from
/// `/proc/<pid>/cgroup`.
pub fn parse_cgroup_v2_relpath(text: &str) -> Option<String> {
    let raw = parse::cgroup_v2_path(text)?;
    validate_cgroup_relpath(raw)
}

/// Maximum UTF-8 byte length of a normalized process cgroup/unit label.
pub const MAX_CGROUP_LABEL_LEN: usize = crate::proto::procs::MAX_CGROUP_LEN;

fn runtime_scope_id<'a>(seg: &'a str, prefix: &str) -> Option<&'a str> {
    seg.strip_prefix(prefix).and_then(|s| s.strip_suffix(".scope")).filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn is_runtime_scope(seg: &str, prefix: &str) -> bool {
    runtime_scope_id(seg, prefix).is_some()
}

fn short_id(id: &str) -> &str {
    crate::sys::str_prefix(id, 12)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Unescape systemd `\xHH` sequences (most commonly `\x2d` for `-`) into
/// printable non-separator ASCII characters.
fn unescape_systemd_unit(s: &str) -> String {
    if !s.contains("\\x") {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1] == b'x'
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 2]), hex_val(bytes[i + 3]))
        {
            let v = (hi << 4) | lo;
            if (0x21..=0x7e).contains(&v) && v != b'/' && v != b'\\' {
                out.push(v as char);
                i += 4;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap_or('?');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_random_instance_suffix(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if s.bytes().all(|b| b.is_ascii_hexdigit()) && (s.len() >= 6 || s.bytes().any(|b| b.is_ascii_digit())) {
        return true;
    }
    false
}

fn is_uuid_suffix(parts: &[&str]) -> bool {
    parts.len() >= 5
        && [8, 4, 4, 4, 12].iter().zip(parts[parts.len() - 5..].iter()).all(|(&len, seg)| seg.len() == len && seg.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn clean_app_scope(seg: &str) -> Option<String> {
    let raw = seg.strip_prefix("app-")?.strip_suffix(".scope")?;
    let unescaped = unescape_systemd_unit(raw);
    let mut base = unescaped.as_str();
    let parts: Vec<&str> = base.split('-').collect();
    if parts.len() > 5 && is_uuid_suffix(&parts) {
        let trim_len = 36 + 1; // "-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"
        if base.len() > trim_len {
            base = &base[..base.len() - trim_len];
        }
    } else if let Some((head, tail)) = base.rsplit_once('-')
        && !head.is_empty()
        && is_random_instance_suffix(tail)
    {
        base = head;
    }
    // Only strip a launcher prefix when its trailing `-` was a literal
    // separator in `raw` (not an escaped `\x2d` belonging to the app ID,
    // such as `app-sway\x2dnotification\x2dcenter-1a2b3c4d.scope`).
    if let Some(rest) =
        ["flatpak-", "Hyprland-", "hyprland-", "sway-", "niri-", "uwsm-"].into_iter().find_map(|p| raw.starts_with(p).then(|| base.strip_prefix(p)).flatten())
        && !rest.is_empty()
    {
        base = rest;
    } else if let Some(rest) = ["gnome-", "kde-"].into_iter().find_map(|p| raw.starts_with(p).then(|| base.strip_prefix(p)).flatten())
        && rest.contains('.')
    {
        base = rest;
    }
    (!base.is_empty()).then(|| base.to_string())
}

fn sanitize_cgroup_label(raw: &str) -> Option<String> {
    let mut clean = String::with_capacity(raw.len().min(MAX_CGROUP_LABEL_LEN));
    for c in raw.chars() {
        let ch = if c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c) { ' ' } else { c };
        clean.push(ch);
    }
    let trimmed = clean.trim();
    if trimmed.is_empty() || trimmed == "-" {
        return None;
    }
    let capped = crate::sys::str_prefix(trimmed, MAX_CGROUP_LABEL_LEN).trim_end();
    if capped.is_empty() || capped == "-" { None } else { Some(capped.to_string()) }
}

fn is_plain_container_id(seg: &str) -> bool {
    !seg.is_empty() && !seg.ends_with(".slice") && !seg.ends_with(".service") && !seg.ends_with(".scope")
}

/// Normalize a raw cgroup v2 path (from `0::<path>` in `/proc/<pid>/cgroup`)
/// into a concise, sanitized, length-capped human-readable label:
/// - Docker: `docker-<id>.scope` / `/docker/<id>` -> `docker:<short12>`
/// - Podman: `libpod-<id>.scope` / `/podman/<id>` -> `podman:<short12>`
/// - Containerd / K8s: `cri-containerd-<id>.scope` / `/containerd/<id>` -> `ctr:<short12>`
/// - CRI-O: `crio-<id>.scope` -> `crio:<short12>`
/// - LXC / systemd-nspawn: `lxc.payload.<name>` / `machine-<name>.scope` -> `lxc:<name>` / `nspawn:<name>`
/// - Systemd units: `foo.service` -> `foo.service`, `session-2.scope` -> `session-2.scope`,
///   `app-org.mozilla.firefox-<id>.scope` -> `org.mozilla.firefox`
/// - Root `/` or invalid path -> `None`
pub fn normalize_cgroup_label(relpath: &str) -> Option<String> {
    let relpath = relpath.trim_end_matches(['\r', '\n']);
    if !relpath.starts_with('/') || relpath.contains('\0') {
        return None;
    }
    let mut segs: Vec<&str> = Vec::new();
    for seg in relpath.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return None;
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        return None;
    }

    let mut in_kubepods = false;
    for (i, &seg) in segs.iter().enumerate() {
        if let Some(id) = runtime_scope_id(seg, "docker-") {
            return sanitize_cgroup_label(&format!("docker:{}", short_id(id)));
        }
        if seg == "docker"
            && let Some(&next) = segs.get(i + 1)
            && is_plain_container_id(next)
        {
            return sanitize_cgroup_label(&format!("docker:{}", short_id(next)));
        }
        if let Some(id) = runtime_scope_id(seg, "libpod-").or_else(|| runtime_scope_id(seg, "libpod-conmon-")) {
            return sanitize_cgroup_label(&format!("podman:{}", short_id(id)));
        }
        if seg == "podman"
            && let Some(&next) = segs.get(i + 1)
            && is_plain_container_id(next)
        {
            return sanitize_cgroup_label(&format!("podman:{}", short_id(next)));
        }
        if let Some(id) = runtime_scope_id(seg, "cri-containerd-") {
            return sanitize_cgroup_label(&format!("ctr:{}", short_id(id)));
        }
        if seg == "containerd"
            && let Some(&next) = segs.get(i + 1)
            && is_plain_container_id(next)
        {
            return sanitize_cgroup_label(&format!("ctr:{}", short_id(next)));
        }
        if let Some(id) = runtime_scope_id(seg, "crio-").or_else(|| runtime_scope_id(seg, "crio-conmon-")) {
            return sanitize_cgroup_label(&format!("crio:{}", short_id(id)));
        }
        if let Some(name) = seg.strip_prefix("lxc.payload.")
            && !name.is_empty()
        {
            return sanitize_cgroup_label(&format!("lxc:{}", unescape_systemd_unit(name)));
        }
        if seg == "lxc"
            && let Some(&next) = segs.get(i + 1)
            && is_plain_container_id(next)
        {
            return sanitize_cgroup_label(&format!("lxc:{}", unescape_systemd_unit(next)));
        }
        if let Some(raw_name) = seg.strip_prefix("machine-").and_then(|s| s.strip_suffix(".scope")) {
            let name = unescape_systemd_unit(raw_name);
            if let Some(lxc_name) = name.strip_prefix("lxc-")
                && !lxc_name.is_empty()
            {
                return sanitize_cgroup_label(&format!("lxc:{lxc_name}"));
            }
            if !name.is_empty() {
                return sanitize_cgroup_label(&format!("nspawn:{name}"));
            }
        }
        if seg == "kubepods" || seg == "kubepods.slice" || (seg.starts_with("kubepods-") && seg.ends_with(".slice")) {
            in_kubepods = true;
        }
    }

    if in_kubepods && let Some(&id) = segs.iter().rev().find(|s| (12..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())) {
        return sanitize_cgroup_label(&format!("ctr:{}", short_id(id)));
    }

    // No container matched: prefer the deepest systemd `.service` or `.scope`
    // (skipping a trailing `init.scope` when nested under a parent `.service`,
    // such as `user@1000.service/init.scope`).
    let has_service = segs.iter().any(|s| s.ends_with(".service"));
    for &seg in segs.iter().rev() {
        if seg == "init.scope" && has_service {
            continue;
        }
        if seg.starts_with("app-")
            && seg.ends_with(".scope")
            && let Some(clean) = clean_app_scope(seg)
        {
            return sanitize_cgroup_label(&clean);
        }
        if let Some(rest) = seg.strip_prefix("tmux-spawn-").and_then(|s| s.strip_suffix(".scope")) {
            let parts: Vec<&str> = rest.split('-').collect();
            if parts.len() == 5 && is_uuid_suffix(&parts) {
                return Some("tmux".to_string());
            }
        }
        if seg.ends_with(".service") || seg.ends_with(".scope") {
            return sanitize_cgroup_label(&unescape_systemd_unit(seg));
        }
    }

    // Fall back to the leaf segment (e.g. `agents.slice`, custom cgroup).
    let leaf = unescape_systemd_unit(segs[segs.len() - 1]);
    sanitize_cgroup_label(&leaf)
}

/// Parse `/proc/<pid>/cgroup` contents and normalize the unified v2 cgroup
/// path (`0::<path>`) into a concise display label.
pub fn parse_proc_cgroup_label(text: &str) -> Option<String> {
    let raw = parse::cgroup_v2_path(text)?;
    normalize_cgroup_label(raw)
}

/// Whether a single cgroup path segment identifies a container runtime scope
/// or slice (and never a bare-metal systemd service/user slice such as
/// `docker-bedside.service`).
pub fn is_container_cgroup_segment(seg: &str) -> bool {
    matches!(seg, "docker" | "kubepods" | "lxc" | "containerd" | "podman" | "kubepods.slice")
        || (seg.starts_with("kubepods-") && seg.ends_with(".slice"))
        || is_runtime_scope(seg, "docker-")
        || is_runtime_scope(seg, "cri-containerd-")
        || is_runtime_scope(seg, "crio-")
        || is_runtime_scope(seg, "libpod-")
        || seg.strip_prefix("lxc.payload.").is_some_and(|name| !name.is_empty())
        || (seg.ends_with(".scope") && (seg.starts_with("machine-lxc") || seg.starts_with("machine-rkt")))
}

/// Whether normalized cgroup path `ancestor` equals or is a parent directory
/// of normalized cgroup path `descendant`.
fn is_cgroup_ancestor(ancestor: &str, descendant: &str) -> bool {
    ancestor == "/" || descendant == ancestor || (descendant.starts_with(ancestor) && descendant.as_bytes().get(ancestor.len()) == Some(&b'/'))
}

/// Whether any segment of a normalized cgroup path matches a container runtime.
pub fn has_container_cgroup_segment(relpath: &str) -> bool {
    relpath.split('/').any(|seg| !seg.is_empty() && is_container_cgroup_segment(seg))
}

/// Strip a trailing `/init.scope` segment so a systemd-managed container's
/// PID 1 resolves to the container root cgroup instead of PID 1's own scope.
pub fn strip_init_scope(relpath: &str) -> &str {
    if relpath == "/init.scope" { "/" } else { relpath.strip_suffix("/init.scope").unwrap_or(relpath) }
}

/// When a systemd slice (`system.slice`, `user.slice`, `app.slice`, `init.scope`)
/// appears *after* a container runtime segment (systemd running inside a
/// container under `--cgroupns=host`), truncate to the container cgroup root.
pub fn strip_inner_systemd_slice(relpath: &str) -> String {
    let segs: Vec<&str> = relpath.split('/').filter(|s| !s.is_empty()).collect();
    let Some(last_container) = segs.iter().rposition(|s| is_container_cgroup_segment(s)) else {
        return relpath.to_string();
    };
    let mut end = segs.len();
    for (i, &seg) in segs.iter().enumerate().skip(last_container + 1) {
        if matches!(seg, "init.scope" | "system.slice" | "user.slice" | "app.slice") {
            end = i;
            break;
        }
    }
    if end == 0 { "/".to_string() } else { format!("/{}", segs[..end].join("/")) }
}

/// Whether a NUL-separated `/proc/1/environ` buffer contains a non-empty
/// `container=` variable (the systemd / OCI / LXC / Podman convention).
pub fn has_container_env_var(environ: &[u8]) -> bool {
    environ.split(|&b| b == 0).any(|entry| entry.strip_prefix(b"container=").is_some_and(|val| !val.is_empty()))
}

/// Resolve a validated cgroup `relpath` under `cgroup_root` without following
/// symlinks, returning the ancestor chain from leaf up to `cgroup_root`
/// inclusive (`[leaf, ..., cgroup_root]`).
///
/// Returns `None` if `relpath` is invalid, any component is a symlink, or any
/// directory along the path does not exist.
pub fn resolve_cgroup_ancestors(cgroup_root: &Path, relpath: &str) -> Option<Vec<PathBuf>> {
    let clean = validate_cgroup_relpath(relpath)?;
    if !cgroup_root.is_dir() {
        return None;
    }
    let mut chain = vec![cgroup_root.to_path_buf()];
    let mut cur = cgroup_root.to_path_buf();
    for seg in clean.split('/').filter(|s| !s.is_empty()) {
        cur.push(seg);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
        chain.push(cur.clone());
    }
    chain.reverse();
    Some(chain)
}

fn is_plain_host_slice(relpath: &str) -> bool {
    let first = relpath.split('/').find(|s| !s.is_empty()).unwrap_or("");
    matches!(first, "init.scope" | "system.slice" | "user.slice" | "app.slice")
}

/// The standard marks of a container: `/.dockerenv`, `/run/.containerenv`,
/// `/run/systemd/container`, or a `container=<val>` entry in PID 1's
/// environment.
pub fn has_container_marker(fs_root: &Path, proc_root: &Path) -> bool {
    fs_root.join(".dockerenv").exists()
        || fs_root.join("run/.containerenv").exists()
        || std::fs::read_to_string(fs_root.join("run/systemd/container")).ok().is_some_and(|s| !s.trim().is_empty())
        || std::fs::read(proc_root.join("1/environ")).ok().is_some_and(|b| has_container_env_var(&b))
}

/// Detect whether the process is running inside a Linux container and, if so,
/// return the container's cgroup v2 ancestor chain (leaf first, ending at
/// `cgroup_root`).
///
/// Bare-metal and VM hosts always return `None`, even when bedside runs inside
/// a resource-limited systemd service (`bedside.service`) or slice
/// (`agents.slice`), because:
/// 1. On the host root cgroup, Linux marks `memory.max` and `cpu.max` as
///    `CFTYPE_NOT_ON_ROOT`, so neither file exists at `/sys/fs/cgroup/`.
/// 2. Host PID 1 (`/proc/1/cgroup`) sits at `/` or `/init.scope` with no
///    container runtime path segment and no container marker files.
pub fn detect_container_cgroup(fs_root: &Path, proc_root: &Path, cgroup_root: &Path) -> Option<Vec<PathBuf>> {
    if !cgroup_root.is_dir() {
        return None;
    }

    // Signal 1: `memory.max` or `cpu.max` directly at `cgroup_root` proves
    // we are inside a private cgroup v2 namespace (Docker 20.10+, containerd,
    // CRI-O, Kubernetes, Podman, LXC/Incus).
    let in_cgroup_ns = cgroup_root.join("memory.max").is_file() || cgroup_root.join("cpu.max").is_file();

    let pid1_rel = std::fs::read_to_string(proc_root.join("1/cgroup")).ok().and_then(|s| parse_cgroup_v2_relpath(&s));
    let self_rel = std::fs::read_to_string(proc_root.join("self/cgroup")).ok().and_then(|s| parse_cgroup_v2_relpath(&s));

    let pid1_trimmed = pid1_rel.as_deref().map(|rel| strip_inner_systemd_slice(strip_init_scope(rel)));
    let self_trimmed = self_rel.as_deref().map(|rel| strip_inner_systemd_slice(strip_init_scope(rel)));
    let pid1_contains_self = match (pid1_trimmed.as_deref(), self_rel.as_deref()) {
        (Some(p1), Some(s)) => is_cgroup_ancestor(p1, s),
        (Some(_), None) => true,
        (None, _) => false,
    };

    if in_cgroup_ns {
        if pid1_contains_self
            && let Some(ref trimmed) = pid1_trimmed
            && let Some(chain) = resolve_cgroup_ancestors(cgroup_root, trimmed)
        {
            return Some(chain);
        }
        if let Some(ref trimmed) = self_trimmed
            && let Some(chain) = resolve_cgroup_ancestors(cgroup_root, trimmed)
        {
            return Some(chain);
        }
        return Some(vec![cgroup_root.to_path_buf()]);
    }

    // Host cgroup namespace (`--cgroupns=host`): require explicit container
    // evidence so bare-metal hosts never activate container overrides.

    // Signal 2: PID 1's cgroup path contains a container runtime segment.
    // Only use PID 1's root when it is an ancestor of `self_rel`; under
    // Kubernetes `shareProcessNamespace: true` + host cgroupns, PID 1 is the
    // pause container while bedside lives in a sibling container cgroup.
    if pid1_contains_self
        && let Some(ref rel) = pid1_rel
        && has_container_cgroup_segment(rel)
        && let Some(ref trimmed) = pid1_trimmed
        && let Some(chain) = resolve_cgroup_ancestors(cgroup_root, trimmed)
    {
        return Some(chain);
    }

    // Signal 3: the standard container markers.
    let has_marker = has_container_marker(fs_root, proc_root);

    if has_marker {
        if pid1_contains_self
            && let Some(ref trimmed) = pid1_trimmed
            && trimmed != "/"
            && let Some(chain) = resolve_cgroup_ancestors(cgroup_root, trimmed)
        {
            return Some(chain);
        }
        if let Some(ref trimmed) = self_trimmed {
            let allow_self = has_container_cgroup_segment(trimmed) || (!pid1_contains_self && trimmed != "/" && !is_plain_host_slice(trimmed));
            if allow_self && let Some(chain) = resolve_cgroup_ancestors(cgroup_root, trimmed) {
                return Some(chain);
            }
        }
        return Some(vec![cgroup_root.to_path_buf()]);
    }

    // Signal 4: `hostPID: true` or sibling container (`shareProcessNamespace: true`)
    // under `cgroupns=host` where `/proc/self/cgroup` carries a container path.
    if let Some(ref rel) = self_rel
        && has_container_cgroup_segment(rel)
        && let Some(ref trimmed) = self_trimmed
        && let Some(chain) = resolve_cgroup_ancestors(cgroup_root, trimmed)
    {
        return Some(chain);
    }

    None
}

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

fn open_file(path: &Path) -> Option<File> {
    File::open(path).ok()
}

fn pread_str<'a>(f: &Option<File>, buf: &'a mut [u8]) -> Option<&'a str> {
    let bytes = pread_one(f.as_ref()?, buf)?;
    std::str::from_utf8(bytes).ok()
}

/// Read an entire kernfs file via `pread` up to `max_bytes` and pass its UTF-8
/// text to `f_parse` without allocating on the common <= 511-byte fast path.
/// Returns `None` if the file exceeds `max_bytes` so callers never parse
/// truncated CPU lists.
fn with_pread_untruncated_utf8<T>(f: &File, max_bytes: usize, f_parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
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
fn pread_untruncated_utf8(f: &File, max_bytes: usize) -> Option<String> {
    with_pread_untruncated_utf8(f, max_bytes, |s| Some(s.to_string()))
}

struct AncestorFiles {
    dir: PathBuf,
    f_mem_max: Option<File>,
    f_swap_max: Option<File>,
    f_cpu_max: Option<File>,
}

impl AncestorFiles {
    fn open(dir: PathBuf) -> Self {
        let f_mem_max = open_file(&dir.join("memory.max"));
        let f_swap_max = open_file(&dir.join("memory.swap.max"));
        let f_cpu_max = open_file(&dir.join("cpu.max"));
        AncestorFiles { dir, f_mem_max, f_swap_max, f_cpu_max }
    }

    fn reopen_missing(&mut self) {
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
    ancestors: Vec<AncestorFiles>,
    f_mem_current: Option<File>,
    f_mem_stat: Option<File>,
    f_swap_current: Option<File>,
    f_cpu_stat: Option<File>,
    f_cpuset_eff: Option<File>,
    limits: CgroupLimits,
    cpu_prev: Option<parse::CpuStat>,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn put(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn parse_proc_cgroup_paths_and_reject_traversal() {
        // Unified v2
        assert_eq!(parse_cgroup_v2_relpath("0::/\n").as_deref(), Some("/"));
        assert_eq!(parse_cgroup_v2_relpath("0::/user.slice/user-1000.slice/bedside.service\n").as_deref(), Some("/user.slice/user-1000.slice/bedside.service"));
        // Hybrid v1 + v2
        let hybrid = "12:devices:/docker/abc123\n11:memory:/docker/abc123\n0::/docker/abc123\r\n";
        assert_eq!(parse_cgroup_v2_relpath(hybrid).as_deref(), Some("/docker/abc123"));
        // Trailing slashes / redundant slashes normalized
        assert_eq!(parse_cgroup_v2_relpath("0::/docker//abc123/\n").as_deref(), Some("/docker/abc123"));
        // v1-only (no 0:: line)
        assert_eq!(parse_cgroup_v2_relpath("1:name=systemd:/docker/abc\n2:memory:/docker/abc\n"), None);
        // Path traversal & invalid paths rejected
        for bad in
            ["0::/../etc/passwd\n", "0::/docker/../../etc\n", "0::/docker/./abc\n", "0::relative/path\n", "0::\n", "0::/docker\\evil\n", "0::/docker/\0bad\n"]
        {
            assert_eq!(parse_cgroup_v2_relpath(bad), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn parse_limits_and_malformed_inputs() {
        assert_eq!(parse_cgroup_bytes_limit("max\n"), None);
        assert_eq!(parse_cgroup_bytes_limit("1073741824\n"), Some(1_073_741_824));
        assert_eq!(parse_cgroup_bytes_limit("0\n"), Some(0));
        assert_eq!(parse_cgroup_bytes_limit(""), None);
        assert_eq!(parse_cgroup_bytes_limit("-100\n"), None);
        assert_eq!(parse_cgroup_bytes_limit("notanumber\n"), None);

        assert_eq!(parse_cpu_max("max 100000\n"), None);
        assert_eq!(parse_cpu_max("max\n"), None);
        assert_eq!(parse_cpu_max("200000 100000\n"), Some(2.0));
        assert_eq!(parse_cpu_max("50000 100000\n"), Some(0.5));
        assert_eq!(parse_cpu_max("150000 100000\n"), Some(1.5));
        assert_eq!(parse_cpu_max("0 100000\n"), None);
        assert_eq!(parse_cpu_max("100000 0\n"), None);
        assert_eq!(parse_cpu_max("100000 100000 extra\n"), None);
        assert_eq!(parse_cpu_max("-50000 100000\n"), None);
        assert_eq!(parse_cpu_max(""), None);

        assert_eq!(parse_cpuset_count("0\n"), Some(1));
        assert_eq!(parse_cpuset_count("0-3\n"), Some(4));
        assert_eq!(parse_cpuset_count("0-1,4,6-7\n"), Some(5));
        assert_eq!(parse_cpuset_count("0-3,2-5\n"), Some(6)); // overlapping deduplicated
        assert_eq!(parse_cpuset_count("\n"), None);
        assert_eq!(parse_cpuset_count("3-1\n"), None);
        assert_eq!(parse_cpuset_count("0,,2\n"), None);
        assert_eq!(parse_cpuset_count("bad\n"), None);

        assert_eq!(format_cpu_quota(2.0), "2");
        assert_eq!(format_cpu_quota(1.5), "1.5");
        assert_eq!(format_cpu_quota(0.25), "0.25");
        assert_eq!(format_cpu_quota(1.333_333), "1.33");
        assert_eq!(format_cpu_quota(0.005), "0.005");
    }

    #[test]
    fn a_container_with_only_cgroup_v1_is_noted() {
        let tmp = crate::store::TmpDir::new("cg-v1");
        let (fs, proc, cg) = (tmp.0.join("fs"), tmp.0.join("proc"), tmp.0.join("cgroup"));
        put(&fs, ".dockerenv", "");
        put(&proc, "1/cgroup", "2:memory:/docker/abc\n1:cpu,cpuacct:/docker/abc\n");
        put(&cg, "memory/memory.limit_in_bytes", "1073741824\n");
        let found = ContainerCgroup::detect_at(&fs, &proc, &cg).unwrap();
        assert!(found.v1);
        assert_eq!(found.limits(), CgroupLimits::default());
        put(&cg, "cgroup.controllers", "cpu memory\n");
        assert!(!ContainerCgroup::detect_at(&fs, &proc, &cg).unwrap().v1);
    }

    #[test]
    fn nested_hierarchy_finds_tightest_limits() {
        let tmp = crate::store::TmpDir::new("cg-hier");
        let cg = tmp.0.join("cgroup");
        // Host root has no memory.max/cpu.max; pod slice has tighter memory (2 GiB),
        // burstable slice has 8 GiB, container leaf has tighter CPU (1.5 cores) and "max" memory.
        put(&cg, "kubepods.slice/memory.max", "max\n");
        put(&cg, "kubepods.slice/cpu.max", "max 100000\n");
        put(&cg, "kubepods.slice/kubepods-burstable.slice/memory.max", &(8u64 << 30).to_string());
        put(&cg, "kubepods.slice/kubepods-burstable.slice/cpu.max", "400000 100000\n");
        put(&cg, "kubepods.slice/kubepods-burstable.slice/pod-123/memory.max", &(2u64 << 30).to_string());
        put(&cg, "kubepods.slice/kubepods-burstable.slice/pod-123/cpu.max", "300000 100000\n");
        put(&cg, "kubepods.slice/kubepods-burstable.slice/pod-123/cri-containerd-abc.scope/memory.max", "max\n");
        put(&cg, "kubepods.slice/kubepods-burstable.slice/pod-123/cri-containerd-abc.scope/memory.swap.max", "0\n");
        put(&cg, "kubepods.slice/kubepods-burstable.slice/pod-123/cri-containerd-abc.scope/cpu.max", "150000 100000\n");
        put(&cg, "kubepods.slice/kubepods-burstable.slice/pod-123/cri-containerd-abc.scope/cpuset.cpus.effective", "0-3\n");

        let rel = "/kubepods.slice/kubepods-burstable.slice/pod-123/cri-containerd-abc.scope";
        let chain = resolve_cgroup_ancestors(&cg, rel).unwrap();
        assert_eq!(chain.len(), 5);
        assert!(chain[0].ends_with("cri-containerd-abc.scope"));
        assert_eq!(chain.last().unwrap(), &cg);

        let lim = read_limits_from_ancestors(&chain);
        assert_eq!(lim.mem_max, Some(2u64 << 30));
        assert_eq!(lim.swap_max, Some(0));
        assert_eq!(lim.cpu_max, Some(1.5));
        assert_eq!(lim.cpuset_cpus, Some(4));
        assert_eq!(lim.effective_cpu_limit(), Some(1.5));
        assert_eq!(lim.constrained_cpus(16), Some(1.5));
        assert_eq!(lim.constrained_cpus(1), None); // 1.5 >= 1 host core
        assert_eq!(lim.constrained_mem_bytes(16u64 << 30), Some(2u64 << 30));
        assert_eq!(lim.constrained_mem_bytes(1u64 << 30), None); // 2 GiB >= 1 GiB host
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_in_cgroup_path_is_rejected() {
        let tmp = crate::store::TmpDir::new("cg-symlink");
        let cg = tmp.0.join("cgroup");
        let outside = tmp.0.join("outside");
        put(&outside, "memory.max", "1048576\n");
        std::fs::create_dir_all(cg.join("docker")).unwrap();
        std::os::unix::fs::symlink(&outside, cg.join("docker/escape")).unwrap();
        assert!(resolve_cgroup_ancestors(&cg, "/docker/escape").is_none());
    }

    #[test]
    fn memory_current_and_stat_calculation_and_clamping() {
        let stat = parse_memory_stat(
            "anon 629145600\nfile 419430400\ninactive_file 314572800\nslab_reclaimable 52428800\nslab_unreclaimable 31457280\nkernel_stack 4194304\npagetables 16777216\npercpu 0\n",
        );
        assert_eq!(stat.inactive_file, 300 << 20);
        assert_eq!(stat.cache(), 450 << 20);
        assert_eq!(stat.wired(), 50 << 20);

        // 2048 MiB limit, 1200 MiB current, 300 MiB inactive_file -> used 900, avail 1148, free 848
        let m = compute_container_mem(2048 << 20, 1200 << 20, Some(stat)).unwrap();
        assert_eq!(m.total, 2048);
        assert_eq!(m.used, 900);
        assert_eq!(m.avail, 1148);
        assert_eq!(m.free, 848);
        assert_eq!(m.cache, 450);
        assert_eq!(m.wired, 50);
        assert_eq!(m.app, 850);
        assert_eq!(m.used + m.avail, m.total);
        assert_eq!(m.app + m.wired, m.used);

        // Transient overcharge (current > limit) subtracts inactive_file BEFORE clamping
        let over = compute_container_mem(512 << 20, 600 << 20, None).unwrap();
        assert_eq!(over.total, 512);
        assert_eq!(over.used, 512);
        assert_eq!(over.avail, 0);
        assert_eq!(over.free, 0);
        let over_cached = compute_container_mem(512 << 20, 600 << 20, Some(MemoryStat { inactive_file: 100 << 20, ..Default::default() })).unwrap();
        assert_eq!(over_cached.total, 512);
        assert_eq!(over_cached.used, 500);
        assert_eq!(over_cached.avail, 12);
        assert_eq!(over_cached.free, 0);

        // Skew where inactive_file > current does not underflow
        let skew = compute_container_mem(512 << 20, 100 << 20, Some(MemoryStat { inactive_file: 200 << 20, ..Default::default() })).unwrap();
        assert_eq!(skew.used, 0);
        assert_eq!(skew.avail, 512);

        // Zero limit rejected
        assert_eq!(compute_container_mem(0, 100, None), None);

        // Swap clamping
        assert_eq!(compute_container_swap(Some(0), None, 8 << 30), Some((0, 0)));
        assert_eq!(compute_container_swap(Some(1 << 30), Some(256 << 20), 8 << 30), Some((1024, 256)));
        assert_eq!(compute_container_swap(Some(1 << 30), Some(2 << 30), 8 << 30), Some((1024, 1024)));
        assert_eq!(compute_container_swap(Some(16 << 30), Some(1 << 30), 8 << 30), None);
        assert_eq!(compute_container_swap(Some(1 << 30), Some(1 << 20), 0), None); // host has no swap
        assert_eq!(compute_container_swap(None, Some(1 << 20), 8 << 30), None);
    }

    #[test]
    fn cpu_stat_delta_against_quota_burst_clamp_and_reset() {
        let p = parse::CpuStat { usage_us: 10_000_000, user_us: 7_000_000, system_us: 3_000_000 };
        // 1.0 core-sec used over 1.0 s with a 2.0-core quota = 50% (37.5% usr, 12.5% sys)
        let c = parse::CpuStat { usage_us: 11_000_000, user_us: 7_750_000, system_us: 3_250_000 };
        let res = compute_container_cpu(p, c, 1.0, 2.0).unwrap();
        assert!((res.busy - 50.0).abs() < 1e-9);
        assert!((res.usr - 37.5).abs() < 1e-9);
        assert!((res.sys - 12.5).abs() < 1e-9);

        // Fractional quota (0.5 cores): 500_000 us over 1 s = 100%
        let frac = compute_container_cpu(p, parse::CpuStat { usage_us: 10_500_000, user_us: 7_500_000, system_us: 3_000_000 }, 1.0, 0.5).unwrap();
        assert!((frac.busy - 100.0).abs() < 1e-9);
        assert!((frac.usr - 100.0).abs() < 1e-9);
        assert!((frac.sys - 0.0).abs() < 1e-9);

        // CFS burst / jitter (>100% raw) clamped cleanly to 100% with proportional usr/sys
        let burst = compute_container_cpu(p, parse::CpuStat { usage_us: 11_250_000, user_us: 8_000_000, system_us: 3_250_000 }, 1.0, 1.0).unwrap();
        assert!((burst.busy - 100.0).abs() < 1e-9);
        assert!((burst.usr - 80.0).abs() < 1e-9);
        assert!((burst.sys - 20.0).abs() < 1e-9);

        // Counter reset / backwards counter -> None
        assert_eq!(compute_container_cpu(c, p, 1.0, 2.0), None);
        // Invalid dt / quota -> None
        assert_eq!(compute_container_cpu(p, c, 0.0, 2.0), None);
        assert_eq!(compute_container_cpu(p, c, -1.0, 2.0), None);
        assert_eq!(compute_container_cpu(p, c, f64::NAN, 2.0), None);
        assert_eq!(compute_container_cpu(p, c, 1.0, 0.0), None);
        assert_eq!(compute_container_cpu(p, c, 1.0, f64::INFINITY), None);
    }

    #[test]
    fn bare_metal_host_with_constrained_bedside_or_agents_slice_is_not_container() {
        let tmp = crate::store::TmpDir::new("cg-baremetal");
        let fs_root = tmp.0.join("root");
        let proc_root = tmp.0.join("proc");
        let cg_root = tmp.0.join("cgroup");
        std::fs::create_dir_all(&fs_root).unwrap();
        // Host root cgroup has cgroup.controllers, NOT memory.max / cpu.max
        put(&cg_root, "cgroup.controllers", "cpuset cpu io memory pids\n");
        // bedside runs in a constrained systemd service AND agents.slice has tight limits
        put(&proc_root, "1/cgroup", "0::/init.scope\n");
        put(&proc_root, "1/environ", "PATH=/usr/bin\0HOME=/root\0");
        put(&proc_root, "self/cgroup", "0::/system.slice/bedside.service\n");
        put(&cg_root, "init.scope/memory.max", "max\n");
        put(&cg_root, "system.slice/bedside.service/memory.max", &(256u64 << 20).to_string());
        put(&cg_root, "system.slice/bedside.service/cpu.max", "50000 100000\n");

        assert!(detect_container_cgroup(&fs_root, &proc_root, &cg_root).is_none());
        assert!(ContainerCgroup::detect_at(&fs_root, &proc_root, &cg_root).is_none());

        // Also test user agents.slice and host service names prefixed like runtimes
        put(&proc_root, "self/cgroup", "0::/user.slice/user-1000.slice/agents.slice/agent-1.scope\n");
        put(&cg_root, "user.slice/user-1000.slice/agents.slice/memory.max", &(4u64 << 30).to_string());
        put(&cg_root, "user.slice/user-1000.slice/agents.slice/agent-1.scope/cpu.max", "100000 100000\n");
        assert!(detect_container_cgroup(&fs_root, &proc_root, &cg_root).is_none());

        for svc in [
            "/system.slice/docker-bedside.service",
            "/system.slice/docker-1234.service",
            "/system.slice/crio-monitor.service",
            "/system.slice/libpod-helper.service",
            "/system.slice/kubepods-exporter.service",
        ] {
            assert!(!has_container_cgroup_segment(svc), "host service {svc} must not match");
        }
        put(&proc_root, "self/cgroup", "0::/system.slice/docker-bedside.service\n");
        put(&cg_root, "system.slice/docker-bedside.service/memory.max", &(256u64 << 20).to_string());
        assert!(detect_container_cgroup(&fs_root, &proc_root, &cg_root).is_none());
    }

    #[test]
    fn k8s_share_process_namespace_samples_self_container_not_pause() {
        for with_marker in [false, true] {
            let tmp = crate::store::TmpDir::new("cg-sharepid");
            let fs_root = tmp.0.join("root");
            let proc_root = tmp.0.join("proc");
            let cg_root = tmp.0.join("cgroup");
            std::fs::create_dir_all(&fs_root).unwrap();
            if with_marker {
                put(&fs_root, ".dockerenv", "");
            }
            let pod = "kubepods.slice/kubepods-burstable.slice/pod-123";
            put(&proc_root, "1/cgroup", &format!("0::/{pod}/cri-containerd-aaaa1111.scope\n"));
            put(&proc_root, "self/cgroup", &format!("0::/{pod}/cri-containerd-bbbb2222.scope\n"));
            put(&cg_root, &format!("{pod}/memory.max"), &(4u64 << 30).to_string());
            put(&cg_root, &format!("{pod}/cri-containerd-aaaa1111.scope/memory.max"), &(64u64 << 20).to_string());
            put(&cg_root, &format!("{pod}/cri-containerd-bbbb2222.scope/memory.max"), &(2u64 << 30).to_string());
            put(&cg_root, &format!("{pod}/cri-containerd-bbbb2222.scope/cpu.max"), "150000 100000\n");

            let cg = ContainerCgroup::detect_at(&fs_root, &proc_root, &cg_root).unwrap();
            assert_eq!(cg.limits().mem_max, Some(2u64 << 30), "with_marker={with_marker}");
            assert_eq!(cg.limits().cpu_max, Some(1.5), "with_marker={with_marker}");
        }
    }

    #[test]
    fn sparse_cpuset_list_is_read_completely_and_truncation_is_rejected() {
        let tmp = crate::store::TmpDir::new("cg-cpuset");
        let fs_root = tmp.0.join("root");
        let proc_root = tmp.0.join("proc");
        let cg_root = tmp.0.join("cgroup");
        std::fs::create_dir_all(&fs_root).unwrap();
        put(&proc_root, "1/cgroup", "0::/\n");
        put(&proc_root, "self/cgroup", "0::/\n");
        put(&cg_root, "memory.max", "max\n");
        // 256 even CPUs (0,2,4,...,510) = 969 bytes (> 256 and > 512 fast-path buffer)
        let sparse: String = (0..256).map(|i| (i * 2).to_string()).collect::<Vec<_>>().join(",");
        assert!(sparse.len() > 512);
        put(&cg_root, "cpuset.cpus.effective", &format!("{sparse}\n"));

        let cg = ContainerCgroup::detect_at(&fs_root, &proc_root, &cg_root).unwrap();
        assert_eq!(cg.limits().cpuset_cpus, Some(256));

        // Explicit truncation check when file exceeds cap
        let f = File::open(cg_root.join("cpuset.cpus.effective")).unwrap();
        assert!(pread_untruncated_utf8(&f, 256).is_none());
        assert!(pread_untruncated_utf8(&f, sparse.len() + 1).is_some());
    }

    #[test]
    fn private_cgroupns_container_and_dynamic_docker_update() {
        let tmp = crate::store::TmpDir::new("cg-docker-ns");
        let fs_root = tmp.0.join("root");
        let proc_root = tmp.0.join("proc");
        let cg_root = tmp.0.join("cgroup");
        std::fs::create_dir_all(&fs_root).unwrap();
        // No /.dockerenv (simulates Kubernetes containerd with private cgroupns)
        put(&proc_root, "1/cgroup", "0::/\n");
        put(&proc_root, "self/cgroup", "0::/\n");
        // Starts unlimited
        put(&cg_root, "memory.max", "max\n");
        put(&cg_root, "memory.current", &(512u64 << 20).to_string());
        put(&cg_root, "memory.stat", "file 104857600\ninactive_file 104857600\n");
        put(&cg_root, "cpu.max", "max 100000\n");
        put(&cg_root, "cpu.stat", "usage_usec 1000000\nuser_usec 600000\nsystem_usec 400000\n");

        let mut cg = ContainerCgroup::detect_at(&fs_root, &proc_root, &cg_root).expect("detected via cgroupns");
        let mut buf = vec![0u8; 4096];
        // Unlimited: neither mem nor cpu overrides host
        assert!(cg.sample_mem(16u64 << 30, &mut buf).is_none());
        assert!(!cg.tracks_cpu_quota(8));
        assert!(cg.sample_cpu(1.0, 8).is_none()); // primes cpu_prev while unconstrained

        // Live `docker update --memory=2g --cpus=2`
        put(&cg_root, "memory.max", &(2u64 << 30).to_string());
        put(&cg_root, "cpu.max", "200000 100000\n");
        put(&cg_root, "cpu.stat", "usage_usec 2000000\nuser_usec 1300000\nsystem_usec 700000\n");
        cg.refresh_limits();

        let mem = cg.sample_mem(16u64 << 30, &mut buf).unwrap();
        assert_eq!(mem.total, 2048);
        assert_eq!(mem.used, 412); // 512 - 100 inactive_file
        assert_eq!(mem.avail, 1636);

        assert!(cg.tracks_cpu_quota(8));
        // cpu_prev was already primed -> immediate reading on first constrained tick!
        let cpu = cg.sample_cpu(1.0, 8).unwrap();
        assert!((cpu.busy - 50.0).abs() < 1e-9);
        assert!((cpu.usr - 35.0).abs() < 1e-9);
        assert!((cpu.sys - 15.0).abs() < 1e-9);
    }

    #[test]
    fn systemd_inside_lxc_container_uses_container_root_not_bedside_service() {
        let tmp = crate::store::TmpDir::new("cg-lxc");
        let fs_root = tmp.0.join("root");
        let proc_root = tmp.0.join("proc");
        let cg_root = tmp.0.join("cgroup");
        put(&fs_root, "run/systemd/container", "lxc\n");
        put(&proc_root, "1/cgroup", "0::/lxc.payload.web/init.scope\n");
        put(&proc_root, "1/environ", "container=lxc\0PATH=/usr/bin\0");
        put(&proc_root, "self/cgroup", "0::/lxc.payload.web/system.slice/bedside.service\n");
        // Container root has 4 GiB limit; bedside.service has 128 MiB limit
        put(&cg_root, "lxc.payload.web/memory.max", &(4u64 << 30).to_string());
        put(&cg_root, "lxc.payload.web/memory.current", &(1u64 << 30).to_string());
        put(&cg_root, "lxc.payload.web/cpu.max", "200000 100000\n");
        put(&cg_root, "lxc.payload.web/system.slice/bedside.service/memory.max", &(128u64 << 20).to_string());
        put(&cg_root, "lxc.payload.web/system.slice/bedside.service/cpu.max", "20000 100000\n");

        let cg = ContainerCgroup::detect_at(&fs_root, &proc_root, &cg_root).unwrap();
        assert_eq!(cg.limits().mem_max, Some(4u64 << 30));
        assert_eq!(cg.limits().cpu_max, Some(2.0));
    }

    #[test]
    fn host_cgroupns_docker_and_hostpid_k8s_detected() {
        // 1) Docker with --cgroupns=host
        let tmp = crate::store::TmpDir::new("cg-hostns");
        let fs_root = tmp.0.join("root");
        let proc_root = tmp.0.join("proc");
        let cg_root = tmp.0.join("cgroup");
        put(&fs_root, ".dockerenv", "");
        put(&proc_root, "1/cgroup", "0::/docker/abcdef123456\n");
        put(&proc_root, "self/cgroup", "0::/docker/abcdef123456\n");
        put(&cg_root, "docker/memory.max", &(8u64 << 30).to_string());
        put(&cg_root, "docker/abcdef123456/memory.max", &(1u64 << 30).to_string());
        put(&cg_root, "docker/abcdef123456/cpu.max", "50000 100000\n");

        let cg = ContainerCgroup::detect_at(&fs_root, &proc_root, &cg_root).unwrap();
        assert_eq!(cg.limits().mem_max, Some(1u64 << 30));
        assert_eq!(cg.limits().cpu_max, Some(0.5));

        // 2) Kubernetes hostPID + cgroupns=host (no /.dockerenv, PID 1 is host init)
        let tmp2 = crate::store::TmpDir::new("cg-hostpid");
        let fs2 = tmp2.0.join("root");
        let proc2 = tmp2.0.join("proc");
        let cg2 = tmp2.0.join("cgroup");
        std::fs::create_dir_all(&fs2).unwrap();
        put(&proc2, "1/cgroup", "0::/init.scope\n");
        put(&proc2, "self/cgroup", "0::/kubepods.slice/kubepods-burstable.slice/cri-containerd-999.scope\n");
        put(&cg2, "kubepods.slice/kubepods-burstable.slice/memory.max", &(3u64 << 30).to_string());
        put(&cg2, "kubepods.slice/kubepods-burstable.slice/cri-containerd-999.scope/memory.max", "max\n");
        put(&cg2, "kubepods.slice/kubepods-burstable.slice/cri-containerd-999.scope/cpu.max", "100000 100000\n");

        let cg_k8s = ContainerCgroup::detect_at(&fs2, &proc2, &cg2).unwrap();
        assert_eq!(cg_k8s.limits().mem_max, Some(3u64 << 30));
        assert_eq!(cg_k8s.limits().cpu_max, Some(1.0));
    }

    #[test]
    fn podman_marker_hidepid_cpuset_swap_and_limit_removal() {
        let tmp = crate::store::TmpDir::new("cg-podman");
        let fs_root = tmp.0.join("root");
        let proc_root = tmp.0.join("proc");
        let cg_root = tmp.0.join("cgroup");
        put(&fs_root, "run/.containerenv", "engine=\"podman\"\n");
        // Simulate hidepid=2: no /proc/1/cgroup, only /proc/self/cgroup
        put(&proc_root, "self/cgroup", "0::/my-containers/app1\n");
        put(&cg_root, "my-containers/app1/memory.max", &(1u64 << 30).to_string());
        put(&cg_root, "my-containers/app1/memory.current", &(256u64 << 20).to_string());
        put(&cg_root, "my-containers/app1/memory.swap.max", &(512u64 << 20).to_string());
        put(&cg_root, "my-containers/app1/memory.swap.current", &(128u64 << 20).to_string());
        put(&cg_root, "my-containers/app1/cpu.max", "max 100000\n");
        put(&cg_root, "my-containers/app1/cpuset.cpus.effective", "0,2\n");
        put(&cg_root, "my-containers/app1/cpu.stat", "usage_usec 0\nuser_usec 0\nsystem_usec 0\n");

        let mut cg = ContainerCgroup::detect_at(&fs_root, &proc_root, &cg_root).unwrap();
        assert_eq!(cg.limits().constrained_cpus(8), Some(2.0));
        assert!(cg.tracks_cpu_quota(8));
        assert_eq!(cg.sample_swap(4u64 << 30), Some((512, 128)));

        // Remove memory and swap limits dynamically -> falls back to host
        put(&cg_root, "my-containers/app1/memory.max", "max\n");
        put(&cg_root, "my-containers/app1/memory.swap.max", "max\n");
        put(&cg_root, "my-containers/app1/cpuset.cpus.effective", "0-7\n");
        cg.refresh_limits();
        let mut buf = vec![0u8; 4096];
        assert!(cg.sample_mem(16u64 << 30, &mut buf).is_none());
        assert!(cg.sample_swap(4u64 << 30).is_none());
        assert!(!cg.tracks_cpu_quota(8));

        // Controller file created later is picked up on reopen_missing
        let tmp2 = crate::store::TmpDir::new("cg-reopen");
        let fs2 = tmp2.0.join("root");
        let proc2 = tmp2.0.join("proc");
        let cg2 = tmp2.0.join("cgroup");
        std::fs::create_dir_all(&fs2).unwrap();
        put(&proc2, "1/cgroup", "0::/\n");
        put(&cg2, "memory.max", "max\n");
        let mut cg_late = ContainerCgroup::detect_at(&fs2, &proc2, &cg2).unwrap();
        assert_eq!(cg_late.limits().cpu_max, None);
        put(&cg2, "cpu.max", "100000 100000\n");
        cg_late.reopen_missing();
        assert_eq!(cg_late.limits().cpu_max, Some(1.0));
    }

    #[test]
    fn cpuset_stack_and_spill_paths_and_memory_stat_key_first_parsing() {
        // Stack fast path: 16 disjoint/overlapping segments (exact stack capacity)
        let sixteen = "0,2,4,6,8,10,12,14,16,18,20,22,24,26,28,30-31\n";
        assert_eq!(parse_cpuset_count(sixteen), Some(17));
        // Spill path: > 16 segments, unsorted with overlaps
        // Distinct CPUs: {0,1,2} (3) + {4,6} (2) + {8,9,10} (3) + {12..=38 even} (14) + {40,41} (2) = 24
        let twenty = "40-41,38,36,34,32,30,28,26,24,22,20,18,16,14,12,10,8-10,6,4,0-2\n";
        assert_eq!(parse_cpuset_count(twenty), Some(24));
        // Malformed entry after spill threshold returns None
        let bad_spill = "0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,bad\n";
        assert_eq!(parse_cpuset_count(bad_spill), None);

        // memory.stat with CRLF, tabs, and unrelated keys interleaved
        let stat = parse_memory_stat(
            "unrelated_a 12345\r\nanon\t1000\r\nactive_anon 500\r\nfile 2000\r\ninactive_file 300\r\nslab_reclaimable 400\r\nslab_unreclaimable 500\r\nkernel_stack 600\r\npagetables 700\r\npercpu 800\r\n",
        );
        assert_eq!(stat.anon, 1000);
        assert_eq!(stat.file, 2000);
        assert_eq!(stat.inactive_file, 300);
        assert_eq!(stat.slab_reclaimable, 400);
        assert_eq!(stat.slab_unreclaimable, 500);
        assert_eq!(stat.kernel_stack, 600);
        assert_eq!(stat.pagetables, 700);
        assert_eq!(stat.percpu, 800);

        // Exact 511 / 512 / 513-byte boundary check for with_pread_untruncated_utf8
        let tmp = crate::store::TmpDir::new("cg-boundary");
        for len in [511usize, 512, 513] {
            let name = format!("f{len}");
            let body = "0".repeat(len);
            put(&tmp.0, &name, &body);
            let f = File::open(tmp.0.join(&name)).unwrap();
            assert_eq!(with_pread_untruncated_utf8(&f, 1024, |s| Some(s.len())), Some(len));
            assert_eq!(with_pread_untruncated_utf8(&f, len - 1, |s| Some(s.len())), None);
            assert_eq!(with_pread_untruncated_utf8(&f, len, |s| Some(s.len())), Some(len));
        }
    }
}
