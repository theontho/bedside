//! Filesystem space: `fs.<label>.used`, `fs.<label>.size` and
//! `fs.<label>.avail` in MiB, where avail is the space available to users
//! and used = size - avail (so used + free = size, as `df` users expect on
//! btrfs, ZFS and APFS where "free" is shared). On Linux a filesystem with a
//! fixed inode table also gets `.iused` and `.itotal`. The info names the one
//! that holds the home directory (`home_fs=<label>`).
//!
//! Only local, persistent filesystems at least 1 GiB in size are listed, and
//! each device (Linux), ZFS pool or APFS container (macOS) appears once, under
//! its shortest mount point. Labels: "/" -> "root", otherwise the last path
//! component (sanitised); a ZFS pool is labelled with the pool name. When two
//! filesystems would share a label (/mnt/a/data and /mnt/b/data), both take
//! more of their path ("a-data", "b-data"); a label, once given to a
//! filesystem, is kept while the daemon runs.
//!
//! The mount table and statfs are refreshed every 30 s; between refreshes the
//! cached values are written every sample so live views always have them.
use crate::series::{Registry, Sample};

pub const MAX_FS: usize = 64;
const REFRESH_NS: u64 = 30_000_000_000;
const MIN_SIZE: u64 = 1 << 30;
/// Longest mount path or key kept (PATH_MAX on macOS; longer Linux paths are
/// cut).
const PATH_MAX: usize = 1024;
/// Mounts considered per refresh.
const MAX_MOUNTS: usize = 512;
/// Labels are at most this many bytes.
const LABEL_MAX: usize = 80;
/// The block-device list (`fs.X.dev`) is kept to PATH_MAX bytes (about 100
/// disk names).
const DEVS_MAX: usize = PATH_MAX;

#[derive(Default)]
struct Entry {
    label: String,
    mount: String,
    /// device / pool / container identity
    key: String,
    /// underlying block devices (Linux), comma-separated
    devs: String,
    used_id: u32,
    size_id: u32,
    avail_id: u32,
    used_mib: Option<i64>,
    size_mib: Option<i64>,
    avail_mib: Option<i64>,
    /// (iused, itotal) ids and values, for a filesystem that counts inodes
    inode_ids: Option<[u32; 2]>,
    inodes: Option<[i64; 2]>,
    inodes_new: bool,
    seen: bool,
}

/// One mounted filesystem as listed by the OS.
struct Mnt {
    key: String,
    mount: String,
    zfs: bool,
    size: u64,
    avail: u64,
    /// size - free (for ZFS summing)
    used: u64,
    /// inodes: in all and free (Linux; None where they are made on demand)
    inodes: Option<(u64, u64)>,
}

#[derive(Default)]
pub struct Fs {
    entries: Vec<Entry>,
    last_ns: u64,
    /// the entry that holds the home directory
    home: Option<usize>,
    /// more filesystems than MAX_FS were found (logged once)
    pub over: bool,
    #[cfg(target_os = "linux")]
    probes: Probes<Option<linux::Statfs>>,
}

/// Calls that may block for as long as a user-space program likes (statfs on
/// a FUSE mount), each on a thread of its own. One that does not answer in
/// time has no value until a later call finds its answer; a path with a call
/// still out gets no second thread.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Probes<T>(Vec<(std::ffi::CString, std::sync::mpsc::Receiver<T>)>);

impl<T> Default for Probes<T> {
    fn default() -> Self {
        Probes(Vec::new())
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const PROBE_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl<T: Send + 'static> Probes<T> {
    fn get(&mut self, path: &std::ffi::CStr, wait: std::time::Duration, call: impl FnOnce(&std::ffi::CStr) -> T + Send + 'static) -> Option<T> {
        use std::sync::mpsc::{TryRecvError, channel};
        if let Some(i) = self.0.iter().position(|p| p.0.as_c_str() == path) {
            let r = self.0[i].1.try_recv();
            if !matches!(r, Err(TryRecvError::Empty)) {
                self.0.swap_remove(i);
            }
            return r.ok();
        }
        let (tx, rx) = channel();
        let p = path.to_owned();
        std::thread::Builder::new()
            .name("statfs".into())
            .spawn(move || {
                let _ = tx.send(call(&p));
            })
            .ok()?;
        match rx.recv_timeout(wait) {
            Ok(v) => Some(v),
            Err(_) => {
                self.0.push((path.to_owned(), rx));
                None
            }
        }
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn clip(s: &str, max: usize) -> String {
    crate::sys::str_prefix(s, max).to_string()
}

impl Fs {
    /// Refresh if due, then write the cached values into the sample.
    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64) {
        if self.last_ns == 0 || now_ns - self.last_ns >= REFRESH_NS {
            self.last_ns = now_ns;
            self.refresh_live(reg);
        }
        for e in self.entries.iter_mut().filter(|e| e.seen) {
            if let Some(v) = e.used_mib {
                s.set(e.used_id, v);
            }
            if let Some(v) = e.size_mib {
                s.set(e.size_id, v);
            }
            if let Some(v) = e.avail_mib {
                s.set(e.avail_id, v);
            }
            if let (Some(ids), Some(v)) = (e.inode_ids, e.inodes) {
                // the number in use changes at every refresh: stored once each
                if e.inodes_new {
                    s.set(ids[0], v[0]);
                }
                s.set(ids[1], v[1]);
                e.inodes_new = false;
            }
        }
    }

    /// `fs.<label>=<mount point>` lines for the host description.
    pub fn info(&self, out: &mut String) {
        use std::fmt::Write as _;
        for e in self.entries.iter().filter(|e| e.seen) {
            let _ = writeln!(out, "fs.{}={}", e.label, e.mount);
            if !e.devs.is_empty() {
                let _ = writeln!(out, "fs.{}.dev={}", e.label, e.devs);
            }
        }
        if let Some(e) = self.home.and_then(|i| self.entries.get(i)).filter(|e| e.seen) {
            let _ = writeln!(out, "home_fs={}", e.label);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn refresh(&mut self, reg: &mut Registry, mnts: Vec<Mnt>) {
        let all = all_mounts(&mnts);
        self.refresh_in(reg, &mnts, &home_path(), &all);
    }

    fn refresh_live(&mut self, reg: &mut Registry) {
        #[cfg(target_os = "macos")]
        {
            let (mnts, all) = mac::list_with_mounts();
            self.refresh_in(reg, &mnts, &home_path(), &all);
        }
        #[cfg(target_os = "linux")]
        {
            // Read /proc/self/mounts once for both measured mounts and all mount points.
            let (mnts, all) = linux::list_and_all(&mut self.probes);
            self.refresh_in(reg, &mnts, &home_path(), &all);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let mnts = list();
            let all = all_mounts(&mnts);
            self.refresh_in(reg, &mnts, &home_path(), &all);
        }
    }

    /// Refresh from `mnts`, with `home` the home directory and `all` every
    /// mount point (measured or not: NFS, tmpfs, ...).
    fn refresh_in(&mut self, reg: &mut Registry, mnts: &[Mnt], home: &str, all: &[String]) {
        for e in self.entries.iter_mut() {
            e.seen = false;
        }
        // the mount the home directory is under (the longest that holds it,
        // of all mounts), if it is one measured here: a home on NFS is not
        // on the root filesystem below it
        let home_mnt = all.iter().filter(|m| holds(m, home)).max_by_key(|m| m.len());
        let home_key = home_mnt.and_then(|hm| mnts.iter().find(|m| m.mount == *hm)).map(|m| m.key.clone());
        // the filesystems this refresh will list (one per key) and their
        // labels, made unique among themselves before any is registered
        for pk in pick_all(mnts) {
            let idx = match self.entries.iter().position(|e| e.key == pk.key) {
                Some(k) => k,
                None => {
                    if self.entries.len() == MAX_FS {
                        // one that is gone makes room
                        let Some(gone) = self.entries.iter().position(|e| !e.seen && !mnts.iter().any(|m| m.key == e.key)) else {
                            if !self.over {
                                crate::elog!("this machine has more filesystems than the {MAX_FS} bedside records; the rest are left out");
                            }
                            self.over = true;
                            continue;
                        };
                        self.entries.swap_remove(gone);
                    }
                    // a label taken by an earlier filesystem (one that went
                    // away or was relabelled) gets a numeric suffix
                    let mut label = pk.label.clone();
                    let mut k = 2;
                    while self.entries.iter().any(|e| e.label == label) || reg.find(&format!("fs.{label}.used")).is_some() {
                        label = suffixed(&pk.label, k);
                        k += 1;
                    }
                    let mut e = Entry {
                        key: pk.key.to_string(),
                        used_id: reg.add(&format!("fs.{label}.used"), 1),
                        size_id: reg.add(&format!("fs.{label}.size"), 1),
                        avail_id: reg.add(&format!("fs.{label}.avail"), 1),
                        label,
                        ..Default::default()
                    };
                    #[cfg(target_os = "linux")]
                    {
                        e.devs = linux::devs(pk.key, pk.zfs);
                    }
                    #[cfg(target_os = "macos")]
                    {
                        e.devs = mac::devs(pk.key);
                    }
                    #[cfg(windows)]
                    {
                        e.devs = win::devs(pk.mount);
                    }
                    self.entries.push(e);
                    self.entries.len() - 1
                }
            };
            let e = &mut self.entries[idx];
            if e.mount != pk.mount {
                e.mount.clear();
                e.mount.push_str(pk.mount);
            }
            e.seen = true;
            e.size_mib = Some((pk.size >> 20) as i64);
            e.used_mib = Some((pk.size.saturating_sub(pk.avail) >> 20) as i64);
            e.avail_mib = Some((pk.size.min(pk.avail) >> 20) as i64);
            e.inodes = pk.inodes.map(|(total, free)| [total.saturating_sub(free), total].map(|v| i64::try_from(v).unwrap_or(i64::MAX >> 1)));
            e.inodes_new = true;
            if e.inodes.is_some() && e.inode_ids.is_none() {
                e.inode_ids = Some(["iused", "itotal"].map(|k| reg.add(&format!("fs.{}.{k}", e.label), 1)));
            }
        }
        self.home = home_key.and_then(|k| self.entries.iter().position(|e| e.seen && e.key == k));
    }
}

/// Whether the directory `path` is on the filesystem mounted at `mount`:
/// `mount` is `path` or one of its parents (whole components; a Windows
/// drive's letter in either case).
fn holds(mount: &str, path: &str) -> bool {
    let sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let m = mount.trim_end_matches(sep);
    if m.is_empty() {
        // "/"
        return path.starts_with('/');
    }
    let Some(head) = path.get(..m.len()) else { return false };
    let same = if cfg!(windows) { head.eq_ignore_ascii_case(m) } else { head == m };
    same && path[m.len()..].chars().next().is_none_or(sep)
}

/// One filesystem to list: its key, shortest mount, space and label.
struct Pick<'a> {
    key: &'a str,
    mount: &'a str,
    zfs: bool,
    size: u64,
    avail: u64,
    inodes: Option<(u64, u64)>,
    label: String,
}

/// One pick per key (device, ZFS pool, APFS container): its size, its
/// shortest mount, and a label unique among the picks.
fn pick_all(mnts: &[Mnt]) -> Vec<Pick<'_>> {
    let mut out: Vec<Pick> = Vec::new();
    // group: first by key; ZFS datasets of one pool share the pool's space.
    for (i, m) in mnts.iter().enumerate() {
        if mnts[..i].iter().any(|p| p.key == m.key) {
            continue;
        }
        let mut size = m.size;
        let mut avail = m.avail;
        let mut mount = m.mount.as_str();
        if m.zfs {
            // pool: size = avail + sum of used over its mounted datasets
            let mut used = 0u64;
            avail = u64::MAX;
            for o in mnts[i..].iter().filter(|o| o.key == m.key) {
                used = used.saturating_add(o.used);
                avail = avail.min(o.avail);
                if o.mount.len() < mount.len() {
                    mount = &o.mount;
                }
            }
            size = used.saturating_add(avail);
        } else {
            for o in mnts[i..].iter().filter(|o| o.key == m.key) {
                if o.mount.len() < mount.len() {
                    mount = &o.mount;
                }
            }
        }
        if size < MIN_SIZE {
            continue;
        }
        let label = if m.zfs { sanitize(&m.key) } else { label_for(mount, 1) };
        out.push(Pick { key: &m.key, mount, zfs: m.zfs, size, avail, inodes: m.inodes, label });
    }
    unique_labels(&mut out);
    out
}

/// Picks sharing a label take one more path component each round
/// ("data" -> "a-data"), up to 16; any left equal get "-2", "-3"...
fn unique_labels(ps: &mut [Pick]) {
    for depth in 2..=16 {
        // find every clashing pick first, then lengthen them together
        let hit: Vec<bool> = (0..ps.len()).map(|i| !ps[i].zfs && (0..ps.len()).any(|j| j != i && ps[i].label == ps[j].label)).collect();
        if !hit.contains(&true) {
            break;
        }
        for (p, h) in ps.iter_mut().zip(&hit) {
            if *h {
                p.label = label_for(p.mount, depth);
            }
        }
    }
    // still equal (the same path): the first keeps the label, the others
    // get -2, -3, ... in order ("data", "data-2", "data-3")
    for i in 0..ps.len() {
        let base = ps[i].label.clone();
        let mut k = 2;
        while ps[..i].iter().any(|q| q.label == ps[i].label) {
            ps[i].label = suffixed(&base, k);
            k += 1;
        }
    }
}

/// `base` with "-k" appended, `base` cut so the whole fits in a label: the
/// suffix is never dropped, or two filesystems would write the same series.
fn suffixed(base: &str, k: usize) -> String {
    let suf = format!("-{k}");
    format!("{}{suf}", crate::sys::str_prefix(base, LABEL_MAX - suf.len()))
}

/// The last `parts` path components joined with '-', sanitised; "/" is root.
fn label_for(mount: &str, parts: usize) -> String {
    if mount == "/" {
        return "root".into();
    }
    // a Windows drive, "C:\\": its letter
    let b = mount.as_bytes();
    if (2..=3).contains(&b.len()) && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return (b[0].to_ascii_lowercase() as char).to_string();
    }
    // a Windows volume mounted in a folder: "C:\\mnt\\data\\"
    let slashed;
    let mount = if b.get(1) == Some(&b':') {
        slashed = mount.replace('\\', "/");
        &slashed
    } else {
        mount
    };
    let trimmed = mount.trim_end_matches('/');
    let mut start = trimmed.len();
    for _ in 0..parts {
        if start == 0 {
            break;
        }
        start = trimmed[..start].rfind('/').unwrap_or(0);
    }
    let joined = trimmed[start..].trim_start_matches('/').split('/').collect::<Vec<_>>().join("-");
    sanitize(&joined)
}

/// Keep [A-Za-z0-9_-], replace other bytes by '_', at most 80 bytes.
fn sanitize(s: &str) -> String {
    let out: String = s.bytes().take(LABEL_MAX).map(|ch| if ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_' { ch as char } else { '_' }).collect();
    if out.is_empty() { "fs".into() } else { out }
}

/// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
/// None if the path does not fit in PATH_MAX bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn unescape(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if out.len() == PATH_MAX {
            return None;
        }
        if b[i] == b'\\'
            && i + 3 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 4]).ok().and_then(|t| u8::from_str_radix(t, 8).ok())
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(windows)]
fn list() -> Vec<Mnt> {
    win::list()
}

/// The home directory with its symlinks resolved (a home linked onto another
/// filesystem is on that one), or "" (no home_fs) if that fails. Windows:
/// as given (canonical paths there are `\\?\` ones, unlike its mounts).
fn home_path() -> String {
    let home = crate::sys::home();
    if cfg!(windows) || home.is_empty() {
        return home;
    }
    std::fs::canonicalize(&home).ok().and_then(|p| p.into_os_string().into_string().ok()).unwrap_or_default()
}

/// Every mount point, measured or not (for the home directory's).
#[cfg(target_os = "linux")]
#[allow(dead_code)]
fn all_mounts(_measured: &[Mnt]) -> Vec<String> {
    std::fs::read("/proc/self/mounts").map(|raw| linux::mount_points(&String::from_utf8_lossy(&raw))).unwrap_or_default()
}
#[cfg(target_os = "macos")]
#[cfg_attr(not(test), allow(dead_code))]
fn all_mounts(_measured: &[Mnt]) -> Vec<String> {
    mac::mount_points()
}
/// Windows: the fixed drives; a home on a network drive is on none of them.
#[cfg(windows)]
fn all_mounts(measured: &[Mnt]) -> Vec<String> {
    measured.iter().map(|m| m.mount.clone()).collect()
}

/// Fixed drives with a letter; the volume serial number is the key.
#[cfg(windows)]
mod win {
    use super::{MAX_MOUNTS, Mnt};
    use crate::win::ffi::*;

    pub(super) fn list() -> Vec<Mnt> {
        let mut out = Vec::new();
        // Extra trailing NUL slot guarantees every split slice in `buf[..n]`
        // is already NUL-terminated in place, avoiding a Vec<u16> per drive.
        let mut buf = [0u16; 513];
        // SAFETY: buf holds 512 UTF-16 units plus a guaranteed trailing NUL.
        let n = unsafe { GetLogicalDriveStringsW((buf.len() - 1) as u32, buf.as_mut_ptr()) } as usize;
        if n == 0 || n >= buf.len() {
            return out;
        }
        buf[n] = 0;
        for root in buf[..n].split(|&c| c == 0).filter(|r| !r.is_empty()) {
            if out.len() == MAX_MOUNTS {
                break;
            }
            // `root` is a slice inside `buf[..n]` terminated by a 0 in `buf[..=n]`
            out.extend(measure(root.as_ptr(), String::from_utf16_lossy(root)));
        }
        folder_mounts(&mut out);
        out
    }

    /// The space of the fixed volume at `path`, a NUL-terminated root
    /// ("C:\\" or "\\\\?\\Volume{...}\\"), listed as mounted at `mount`.
    fn measure(path: *const u16, mount: String) -> Option<Mnt> {
        // SAFETY: path is NUL-terminated (every caller's).
        if unsafe { GetDriveTypeW(path) } != DRIVE_FIXED {
            return None;
        }
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: as above, with three out-pointers.
        if unsafe { GetDiskFreeSpaceExW(path, &mut avail, &mut total, &mut free) } == 0 {
            return None;
        }
        let mut serial = 0u32;
        // SAFETY: as above; the name buffers are not wanted.
        unsafe { GetVolumeInformationW(path, std::ptr::null_mut(), 0, &mut serial, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0) };
        Some(Mnt {
            key: if serial != 0 { format!("{serial:08x}") } else { mount.clone() },
            mount,
            zfs: false,
            size: total,
            avail,
            used: total.saturating_sub(free),
            inodes: None,
        })
    }

    /// Volumes mounted only in a folder of another one, which have no letter.
    fn folder_mounts(out: &mut Vec<Mnt>) {
        let mut vol = [0u16; 64]; // "\\\\?\\Volume{GUID}\\" is 49 characters
        // SAFETY: vol is valid for its length, and NUL-terminated on success.
        let h = unsafe { FindFirstVolumeW(vol.as_mut_ptr(), vol.len() as u32) };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return;
        }
        for _ in 0..MAX_MOUNTS {
            let mut names = [0u16; 2048];
            let mut n = 0u32;
            // SAFETY: vol is NUL-terminated; names and n are valid out-pointers.
            let ok = unsafe { GetVolumePathNamesForVolumeNameW(vol.as_ptr(), names.as_mut_ptr(), names.len() as u32, &mut n) } != 0;
            if ok && let Some(path) = super::folder_only(&names) {
                out.extend(measure(vol.as_ptr(), path));
            }
            // SAFETY: h is the open search; vol as above.
            if unsafe { FindNextVolumeW(h, vol.as_mut_ptr(), vol.len() as u32) } == 0 {
                break;
            }
        }
        // SAFETY: h is the open search, closed once.
        unsafe { FindVolumeClose(h) };
    }

    /// Physical disk names (`disk0`, ...) backing the Windows volume mounted at
    /// `mount` (e.g. `C:\` or `C:\mnt\data\`), via unprivileged
    /// `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`.
    pub(super) fn devs(mount: &str) -> String {
        let mut mount_w: Vec<u16> = mount.encode_utf16().collect();
        if !mount.ends_with('\\') {
            mount_w.push(b'\\' as u16);
        }
        mount_w.push(0);
        let mut vol = [0u16; 64];
        // SAFETY: mount_w is NUL-terminated; vol holds 64 UTF-16 units.
        let dev_path = if unsafe { GetVolumeNameForVolumeMountPointW(mount_w.as_ptr(), vol.as_mut_ptr(), vol.len() as u32) } != 0 {
            let s = crate::win::from_wide(&vol);
            s.trim_end_matches('\\').to_string()
        } else if mount.len() >= 2 && mount.as_bytes()[1] == b':' {
            format!(r"\\.\{}:", mount.as_bytes()[0] as char)
        } else {
            return String::new();
        };
        let path_w = crate::win::wide(&dev_path);
        // SAFETY: path_w is NUL-terminated; access=0 opens the volume metadata without admin rights.
        let h = unsafe { CreateFileW(path_w.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return String::new();
        }
        let mut buf = vec![0u8; 8 + 24 * 8];
        let mut ret = 0u32;
        let mut ok = false;
        for _ in 0..2 {
            // SAFETY: buf is writable for its length.
            if unsafe {
                DeviceIoControl(
                    h,
                    IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
                    std::ptr::null_mut(),
                    0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut ret,
                    std::ptr::null_mut(),
                )
            } != 0
            {
                ok = true;
                break;
            }
            // SAFETY: no arguments.
            if unsafe { GetLastError() } == ERROR_MORE_DATA && buf.len() < 4096 {
                buf.resize(4096, 0);
                continue;
            }
            break;
        }
        // SAFETY: h was opened by CreateFileW above.
        unsafe { CloseHandle(h) };
        if !ok {
            return String::new();
        }
        let mut out = String::new();
        for n in crate::collect::winsensors::parse_volume_disk_extents(&buf[..(ret as usize).min(buf.len())]) {
            super::append_disk(&mut out, &format!("disk{n}"));
        }
        out
    }
}

/// The first mount point of a volume from its NUL-separated list of them, if
/// it has any and none is a drive letter's root.
#[cfg_attr(not(windows), allow(dead_code))]
fn folder_only(names: &[u16]) -> Option<String> {
    let mut paths = names.split(|&c| c == 0).take_while(|p| !p.is_empty()).peekable();
    let first = String::from_utf16_lossy(paths.peek()?);
    paths.all(|p| p.len() > 3).then_some(first)
}

/// Add `disk` to the comma-separated list unless it is there (or the list
/// is full: DEVS_MAX bytes, about 100 disk names).
fn append_disk(out: &mut String, disk: &str) {
    if out.split(',').any(|x| x == disk) {
        return;
    }
    let sep = usize::from(!out.is_empty());
    if disk.is_empty() || out.len() + sep + disk.len() > DEVS_MAX {
        return;
    }
    if sep == 1 {
        out.push(',');
    }
    out.push_str(disk);
}

/// Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn zfs_member_of(text: &str, pool: &str) -> bool {
    let mut type_ok = false;
    let mut label_ok = false;
    for line in text.split('\n') {
        if line == "E:ID_FS_TYPE=zfs_member" {
            type_ok = true;
        }
        if line.strip_prefix("E:ID_FS_LABEL=") == Some(pool) {
            label_ok = true;
        }
    }
    type_ok && label_ok
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{MAX_MOUNTS, Mnt, PATH_MAX, PROBE_WAIT, Probes, append_disk, clip, unescape, zfs_member_of};
    use std::ffi::{CStr, CString};

    const TYPES: [&str; 15] =
        ["ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs"];

    /// Read `/proc/self/mounts` once and return both measured local filesystems
    /// and every mount point (for resolving `home_fs`).
    /// FUSE ones are measured through `probes`: the program behind one may
    /// not answer for a long time.
    pub(super) fn list_and_all(probes: &mut Probes<Option<Statfs>>) -> (Vec<Mnt>, Vec<String>) {
        let Ok(raw) = std::fs::read("/proc/self/mounts") else { return (Vec::new(), Vec::new()) };
        let text = String::from_utf8_lossy(&raw);
        let mnts = parse_mounts(&text, |p, ty| if ty == "fuseblk" { probes.get(p, PROBE_WAIT, statfs).flatten() } else { statfs(p) });
        let all = mount_points(&text);
        (mnts, all)
    }

    /// Every mount point of a /proc/self/mounts text, of any type.
    pub(super) fn mount_points(text: &str) -> Vec<String> {
        text.split('\n').filter_map(|l| l.split(' ').nth(1)).filter_map(unescape).collect()
    }

    pub(super) struct Statfs {
        pub bsize: u64,
        pub blocks: u64,
        pub bfree: u64,
        pub bavail: u64,
        pub files: u64,
        pub ffree: u64,
    }

    fn statfs(path: &CStr) -> Option<Statfs> {
        // SAFETY: statfs is plain old data; the kernel fills it.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: path is NUL-terminated, st is a valid out pointer.
        if unsafe { libc::statfs(path.as_ptr(), &mut st) } != 0 {
            return None;
        }
        let bsize = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
        Some(Statfs {
            bsize,
            blocks: st.f_blocks as u64,
            bfree: st.f_bfree as u64,
            bavail: st.f_bavail as u64,
            files: st.f_files as u64,
            ffree: st.f_ffree as u64,
        })
    }

    /// The filesystems of a /proc/self/mounts text, measured with `statfs`
    /// (the path and the filesystem type).
    pub(super) fn parse_mounts(text: &str, mut statfs: impl FnMut(&CStr, &str) -> Option<Statfs>) -> Vec<Mnt> {
        let mut out = Vec::new();
        for line in text.split('\n') {
            if out.len() == MAX_MOUNTS {
                break;
            }
            let mut it = line.split(' ').filter(|x| !x.is_empty());
            let (Some(dev), Some(mnt_esc), Some(ty)) = (it.next(), it.next(), it.next()) else { continue };
            if mnt_esc == "/boot" || mnt_esc == "/efi" || mnt_esc.starts_with("/boot/") {
                continue;
            }
            if !TYPES.contains(&ty) {
                continue;
            }
            // a path too long to keep is skipped: cut, statfs would measure
            // another directory (or fail)
            let Some(mnt) = unescape(mnt_esc) else { continue };
            let Ok(path) = CString::new(mnt.as_bytes()) else { continue };
            let Some(st) = statfs(&path, ty) else { continue };
            let bs = st.bsize;
            let zfs = ty == "zfs";
            let key = if zfs { dev.split('/').next().unwrap_or(dev) } else { dev };
            if key.len() > PATH_MAX {
                continue;
            }
            out.push(Mnt {
                key: clip(key, PATH_MAX),
                mount: clip(&mnt, PATH_MAX),
                zfs,
                // saturating: FUSE (fuseblk) reports what userspace says,
                // and an overflow would abort the daemon
                size: st.blocks.saturating_mul(bs),
                avail: st.bavail.saturating_mul(bs),
                used: st.blocks.saturating_sub(st.bfree).saturating_mul(bs),
                // btrfs and vfat say 0; ZFS counts what its free space would hold
                inodes: (st.files > 0 && !zfs).then_some((st.files, st.ffree)),
            });
        }
        out
    }

    /// Block devices (as in the `d.<d>` series) under a filesystem: partitions
    /// map to their disk, device-mapper/md devices to their slaves, and a ZFS
    /// pool to the disks whose udev record says zfs_member with the pool label.
    pub(super) fn devs(key: &str, zfs: bool) -> String {
        let mut out = String::new();
        if zfs {
            for name in crate::sys::list_dir("/sys/class/block") {
                let Some(dev) = crate::sys::read_small(format!("/sys/class/block/{name}/dev")) else { continue };
                // a udev record lists every symlink: it can pass 4 KiB
                let Ok(udev) = crate::sys::read_file(format!("/run/udev/data/b{}", dev.trim()), 1 << 20) else { continue };
                if !zfs_member_of(&String::from_utf8_lossy(&udev), key) {
                    continue;
                }
                add_disk(&mut out, &name);
            }
            return out;
        }
        if !key.starts_with("/dev/") {
            return out;
        }
        let Ok(real) = std::fs::canonicalize(key) else { return out };
        let rs = real.to_string_lossy();
        let name = rs.rsplit('/').next().unwrap_or(&rs).to_string();
        leaves(&mut out, &name, 0);
        out
    }

    fn leaves(out: &mut String, name: &str, depth: usize) {
        if depth > 4 {
            return;
        }
        let slaves = crate::sys::list_dir(format!("/sys/class/block/{name}/slaves"));
        for sl in &slaves {
            leaves(out, sl, depth + 1);
        }
        if slaves.is_empty() {
            add_disk(out, name);
        }
    }

    /// Append the whole disk of block device `name` (a partition's parent).
    fn add_disk(out: &mut String, name: &str) {
        let mut disk = name.to_string();
        if std::path::Path::new(&format!("/sys/class/block/{name}/partition")).exists()
            && let Ok(t) = std::fs::read_link(format!("/sys/class/block/{name}"))
        {
            let t = t.to_string_lossy();
            let Some(last) = t.rfind('/') else { return };
            let Some(prev) = t[..last].rfind('/') else { return };
            disk = t[prev + 1..last].to_string();
        }
        append_disk(out, &disk);
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{MAX_MOUNTS, Mnt, PATH_MAX, append_disk, clip};

    const MNT_LOCAL: u32 = 0x1000;
    const MNT_DONTBROWSE: u32 = 0x100000;
    const MNT_NOWAIT: libc::c_int = 2;

    fn cstr_cow(b: &[libc::c_char]) -> std::borrow::Cow<'_, str> {
        let len = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        // SAFETY: c_char and u8 have the same size and alignment.
        let bytes = unsafe { std::slice::from_raw_parts(b.as_ptr().cast::<u8>(), len) };
        String::from_utf8_lossy(bytes)
    }

    /// Every mounted filesystem's statfs record.
    fn fsstat() -> Vec<libc::statfs> {
        // as many entries as are mounted (getfsstat with no buffer counts them)
        // SAFETY: a null buffer only asks for the count.
        let want = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, MNT_NOWAIT) };
        if want <= 0 {
            return Vec::new();
        }
        // SAFETY: statfs is plain old data.
        let mut buf: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; want as usize + 16];
        let bytes = (buf.len() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        // SAFETY: buf holds `bytes` bytes of statfs records.
        let cnt = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes, MNT_NOWAIT) };
        buf.truncate(cnt.max(0) as usize);
        buf
    }

    /// Every mount point, of any type.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn mount_points() -> Vec<String> {
        fsstat().iter().map(|st| cstr_cow(&st.f_mntonname).into_owned()).collect()
    }

    /// Measured filesystems and every mount point in a single `getfsstat` call.
    pub(super) fn list_with_mounts() -> (Vec<Mnt>, Vec<String>) {
        let stats = fsstat();
        let mut out = Vec::new();
        let mut all = Vec::with_capacity(stats.len());
        for st in &stats {
            let mnt = cstr_cow(&st.f_mntonname);
            all.push(mnt.clone().into_owned());
            if out.len() == MAX_MOUNTS || st.f_flags & MNT_LOCAL == 0 {
                continue;
            }
            let ty = cstr_cow(&st.f_fstypename);
            if ty == "devfs" || ty == "autofs" {
                continue;
            }
            // the sealed system volume and its siblings live under /System/Volumes;
            // "/" stands for the whole boot container.
            if mnt.starts_with("/System/Volumes/") {
                continue;
            }
            if st.f_flags & MNT_DONTBROWSE != 0 && mnt != "/" {
                continue;
            }
            let from = cstr_cow(&st.f_mntfromname);
            let Some(dn) = from.strip_prefix("/dev/") else { continue };
            if !dn.starts_with("disk") {
                continue;
            }
            // APFS container identity: /dev/diskNsM[sK] -> diskN
            let e = 4 + dn[4..].bytes().take_while(u8::is_ascii_digit).count();
            let key = if ty == "apfs" { &dn[..e] } else { dn };
            let bs = st.f_bsize as u64;
            // APFS allocates inodes on demand; FAT/exFAT/NTFS don't have fixed
            // inode tables either. Fixed-inode filesystems (HFS+, UFS, etc.)
            // report meaningful f_files/f_ffree.
            let dynamic_inodes = matches!(ty.as_ref(), "apfs" | "exfat" | "msdos" | "vfat" | "ntfs");
            out.push(Mnt {
                key: clip(key, PATH_MAX),
                mount: clip(&mnt, PATH_MAX),
                zfs: false,
                // saturating: a bogus statfs must not abort the daemon
                size: st.f_blocks.saturating_mul(bs),
                avail: st.f_bavail.saturating_mul(bs),
                used: st.f_blocks.saturating_sub(st.f_bfree).saturating_mul(bs),
                inodes: (st.f_files > 0 && !dynamic_inodes).then_some((st.f_files, st.f_ffree)),
            });
        }
        (out, all)
    }

    /// Backing physical whole-disk names (as in `d.<d>` and `smart.<d>`) for a
    /// macOS filesystem key (APFS container `disk3` -> `disk0`, or partition
    /// `disk4s1` -> `disk4`).
    pub(super) fn devs(key: &str) -> String {
        let mut out = String::new();
        for d in crate::collect::darwin::physical_whole_disks(key) {
            append_disk(&mut out, &d);
        }
        if out.is_empty()
            && let Some(whole) = whole_disk_name(key)
        {
            append_disk(&mut out, whole);
        }
        out
    }

    /// Strip slice/partition suffixes from a BSD disk name (`disk4s1` -> `disk4`).
    pub(super) fn whole_disk_name(dev: &str) -> Option<&str> {
        let rest = dev.strip_prefix("disk")?;
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0).then_some(&dev[..4 + digits])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(label_for("/", 1), "root");
        assert_eq!(label_for("/mnt/models", 1), "models");
        assert_eq!(label_for("/Volumes/My Disk", 1), "My_Disk");
        assert_eq!(label_for("/mnt/a/data", 2), "a-data");
        assert_eq!(label_for("/mnt/a/data", 5), "mnt-a-data");
        assert_eq!(unescape("/mnt/a\\040b").unwrap(), "/mnt/a b");
    }

    fn mnt(key: &str, mount: &str, zfs: bool, size_g: u64, avail_g: u64, used_g: u64) -> Mnt {
        Mnt { key: key.into(), mount: mount.into(), zfs, size: size_g << 30, avail: avail_g << 30, used: used_g << 30, inodes: None }
    }

    #[test]
    fn same_last_component_gets_distinct_labels() {
        let mnts: Vec<Mnt> =
            [("/dev/sda1", "/mnt/a/data"), ("/dev/sdb1", "/mnt/b/data"), ("/dev/sdc1", "/srv/models"), ("/dev/sdd1", "/x/data"), ("/dev/sde1", "/y/data")]
                .iter()
                .map(|&(k, m)| mnt(k, m, false, 2, 1, 1))
                .collect();
        let labels: Vec<String> = pick_all(&mnts).into_iter().map(|p| p.label).collect();
        assert_eq!(labels, ["a-data", "b-data", "models", "x-data", "y-data"]);
        // identical paths (two devices on one mount point) end with suffixes
        let same: Vec<Mnt> = [("/dev/sda1", "/m/data"), ("/dev/sdb1", "/m/data")].iter().map(|&(k, m)| mnt(k, m, false, 2, 1, 1)).collect();
        let labels: Vec<String> = pick_all(&same).into_iter().map(|p| p.label).collect();
        assert_eq!(labels, ["m-data", "m-data-2"]);
        // a label already taken this run gets a numeric suffix
        let mut f = Fs::default();
        let mut reg = Registry::new();
        f.refresh(&mut reg, vec![mnt("/dev/sda1", "/data", false, 2, 1, 1)]);
        f.refresh(&mut reg, vec![mnt("/dev/sdb1", "/data", false, 2, 1, 1)]);
        let labels: Vec<&str> = f.entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["data", "data-2"]);
    }

    #[test]
    fn home_and_avail() {
        let mut f = Fs::default();
        let mut reg = Registry::new();
        let mnts = || {
            vec![
                mnt("/dev/nvme0n1p2", "/", false, 100, 40, 60),
                mnt("/dev/nvme0n1p3", "/home", false, 200, 150, 50),
                mnt("/dev/sdb1", "/homework", false, 10, 5, 5),
                mnt("tank", "/tank", true, 20, 10, 5),
                mnt("tank", "/srv/users", true, 20, 10, 5),
            ]
        };
        let all = |extra: &[&str]| -> Vec<String> { mnts().into_iter().map(|m| m.mount).chain(extra.iter().map(|s| s.to_string())).collect() };
        f.refresh_in(&mut reg, &mnts(), "/home/me", &all(&["/proc", "/home/me/.cache"]));
        let mut info = String::new();
        f.info(&mut info);
        assert!(info.ends_with("home_fs=home\n"), "{info}");
        assert_eq!((f.entries[1].avail_mib, f.entries[1].used_mib, f.entries[1].size_mib), (Some(150 << 10), Some(50 << 10), Some(200 << 10)));
        assert!(reg.find("fs.home.avail").is_some());
        // a ZFS dataset of a pool mounted elsewhere: the pool's label
        f.refresh_in(&mut reg, &mnts(), "/srv/users/me", &all(&[]));
        let mut info = String::new();
        f.info(&mut info);
        assert!(info.ends_with("home_fs=tank\n"), "{info}");
        f.refresh_in(&mut reg, &mnts(), "/root", &all(&[]));
        let mut info = String::new();
        f.info(&mut info);
        assert!(info.ends_with("home_fs=root\n"), "{info}");
        // a home on no measured filesystem: no key
        f.refresh_in(&mut reg, &[mnt("/dev/sdb1", "/data", false, 10, 5, 5)], "/home/me", &["/data".into()]);
        let mut info = String::new();
        f.info(&mut info);
        assert!(!info.contains("home_fs"), "{info}");
        // on NFS under a measured root: not the root's
        f.refresh_in(&mut reg, &mnts(), "/home/me", &all(&["/home/me"]));
        let mut info = String::new();
        f.info(&mut info);
        assert!(!info.contains("home_fs"), "{info}");
        #[cfg(target_os = "linux")]
        assert_eq!(linux::mount_points("/dev/sda1 / ext4 rw 0 0\nsrv:/h /home/a\\040b nfs4 rw 0 0\n"), ["/", "/home/a b"]);
        assert!(holds("/", "/x") && holds("/home", "/home") && holds("/home/", "/home/a") && !holds("/home", "/homework/a") && !holds("/a/b", "/a"));
        #[cfg(windows)]
        assert!(holds("C:\\", "c:\\Users\\me") && !holds("D:\\", "C:\\Users"));
    }

    #[test]
    fn mount_paths_longer_than_the_old_96_byte_cap_are_kept() {
        let long = format!("/Volumes/{}", "a".repeat(200));
        let mut f = Fs::default();
        let mut reg = Registry::new();
        f.refresh(&mut reg, vec![mnt("disk9", &long, false, 2, 1, 1)]);
        assert_eq!(f.entries[0].mount, long);
    }

    /// Regression: a FUSE filesystem whose program hangs stopped the daemon.
    #[test]
    fn a_filesystem_that_does_not_answer_is_left_out_until_it_does() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let (go, wait) = channel::<()>();
        let mut p = Probes::default();
        let t0 = std::time::Instant::now();
        let hung = c"/mnt/hung";
        assert_eq!(p.get(hung, Duration::from_millis(20), move |_| wait.recv().map(|()| 7).unwrap_or(0)), None);
        // asked again while the first call is out: no wait and no second call
        assert_eq!(p.get(hung, Duration::from_secs(60), |_| unreachable!()), None);
        assert_eq!(p.get(c"/mnt/ok", Duration::from_secs(10), |s| s.to_bytes().len()), Some(7));
        assert!(t0.elapsed() < Duration::from_secs(10));
        go.send(()).unwrap();
        // the late answer is the next one's
        let late = (0..500).find_map(|_| {
            std::thread::sleep(Duration::from_millis(2));
            p.get(hung, Duration::ZERO, |_| unreachable!())
        });
        assert_eq!(late, Some(7));
        assert!(p.0.is_empty());
    }

    #[test]
    fn inodes_are_recorded_where_the_filesystem_counts_them() {
        let mut f = Fs::default();
        let mut reg = Registry::new();
        let mut a = mnt("/dev/sda1", "/", false, 100, 40, 60);
        a.inodes = Some((1000, 400));
        f.refresh(&mut reg, vec![a, mnt("/dev/sdb1", "/btr", false, 100, 40, 60)]);
        f.last_ns = 1;
        let mut s = Sample::new();
        f.sample(&mut reg, &mut s, 1);
        assert_eq!((s.get(reg.find("fs.root.iused").unwrap()), s.get(reg.find("fs.root.itotal").unwrap())), (600, 1000));
        assert!(reg.find("fs.btr.iused").is_none());
        s.reset(reg.count(), 2);
        f.sample(&mut reg, &mut s, 2);
        assert_eq!((s.get(reg.find("fs.root.iused").unwrap()), s.get(reg.find("fs.root.itotal").unwrap())), (crate::codec::MISSING, 1000));
    }

    #[test]
    fn filesystems_past_the_cap_are_noted_and_gone_ones_make_room() {
        let many = |from: usize, n: usize| -> Vec<Mnt> { (from..from + n).map(|i| mnt(&format!("/dev/x{i}"), &format!("/m/v{i}"), false, 2, 1, 1)).collect() };
        let mut f = Fs::default();
        let mut reg = Registry::new();
        f.refresh(&mut reg, many(0, MAX_FS));
        assert!(!f.over && f.entries.len() == MAX_FS);
        // all unmounted and another mounted: it takes a place
        f.refresh(&mut reg, many(500, 1));
        assert!(!f.over && f.entries.iter().any(|e| e.seen && e.label == "v500"));
        f.refresh(&mut reg, many(0, MAX_FS + 1));
        assert!(f.over);
        assert_eq!(f.entries.iter().filter(|e| e.seen).count(), MAX_FS);
    }

    #[test]
    fn windows_volumes_mounted_in_a_folder() {
        let w = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
        assert_eq!(folder_only(&w("C:\\mnt\\data\\\0D:\\x\\\0\0\0")).as_deref(), Some("C:\\mnt\\data\\"));
        // with a letter too it is listed already; with neither it is hidden
        assert_eq!(folder_only(&w("C:\\mnt\\data\\\0E:\\\0\0")), None);
        assert_eq!(folder_only(&w("\0\0")), None);
        assert_eq!(label_for("C:\\mnt\\data\\", 1), "data");
        assert_eq!(label_for("C:\\mnt\\data\\", 2), "mnt-data");
        assert_eq!(label_for("D:\\", 1), "d");
    }

    #[test]
    fn grouping() {
        let mut f = Fs::default();
        let mut reg = Registry::new();
        // no home directory to place: no home_fs line
        f.refresh_in(
            &mut reg,
            &[
                mnt("/dev/nvme0n1p2", "/home", false, 100, 40, 60),
                mnt("/dev/nvme0n1p2", "/", false, 100, 40, 60),
                mnt("tank", "/tank/media", true, 50, 10, 30),
                mnt("tank", "/tank", true, 20, 10, 5),
                mnt("/dev/sda1", "/mnt/tiny", false, 0, 0, 0),
            ],
            "",
            &[],
        );
        let mut info = String::new();
        f.info(&mut info);
        // fs.X.dev lines depend on the test machine's block devices
        let info: String = info.lines().filter(|l| !l.contains(".dev=")).map(|l| format!("{l}\n")).collect();
        assert_eq!(info, "fs.root=/\nfs.tank=/tank\n");
        let mut f2 = Fs::default();
        f2.refresh(&mut reg, vec![mnt("tank", "/tank", true, 20, 10, 5), mnt("tank", "/tank/x", true, 20, 10, 25)]);
        // pool size = sum of used + min avail = 30 + 10 GiB
        assert_eq!(f2.entries[0].size_mib, Some(40 << 10));
        assert_eq!(f2.entries[0].used_mib, Some(30 << 10));
    }

    /// Regression: the list was joined in 96 bytes; disks after ~12 were dropped.
    #[test]
    fn disk_lists_hold_more_than_a_dozen_disks() {
        let mut s = String::new();
        for i in 0..40 {
            append_disk(&mut s, &format!("nvme{i}n1"));
        }
        append_disk(&mut s, "nvme3n1");
        assert_eq!(s.split(',').count(), 40);
        assert!(s.ends_with(",nvme39n1"));
    }

    /// Regression: records were read into 4 KiB and the wanted line built in 128 bytes.
    #[test]
    fn udev_records_past_4kib_and_long_pool_names_still_match() {
        let mut rec = String::new();
        for i in 0..120 {
            rec += &format!("S:disk/by-id/wwn-0x5000c500{i:0>8}-part1\n");
        }
        rec += "E:ID_FS_TYPE=zfs_member\n";
        let pool = "p".repeat(200);
        rec += &format!("E:ID_FS_LABEL={pool}\n");
        assert!(rec.len() > 4096);
        assert!(zfs_member_of(&rec, &pool));
        assert!(!zfs_member_of(&rec, "p"));
        assert!(!zfs_member_of("E:ID_FS_LABEL=tank\n", "tank"));
        assert!(zfs_member_of("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank", "tank"));
    }

    /// Regression: the path was cut to 1024 bytes before statfs, measuring
    /// (and labelling) a different directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn mounts_with_paths_longer_than_1024_bytes_are_skipped_not_measured_cut() {
        let mut text = String::from("/dev/nvme0n1p2 / ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/sda1 /mnt/");
        text += &"x".repeat(1100);
        text += " xfs rw 0 0\n/dev/sdb1 /mnt/a\\040b";
        text += &"y".repeat(1020 - "/mnt/a b".len());
        text += " ext4 rw 0 0\ntank/home /home zfs rw 0 0\n";
        let seen = std::cell::RefCell::new(Vec::new());
        let m = linux::parse_mounts(&text, |p, _| {
            seen.borrow_mut().push(p.to_bytes().len());
            Some(linux::Statfs { bsize: 4096, blocks: 1 << 20, bfree: 1 << 19, bavail: 1 << 19, files: 100, ffree: 40 })
        });
        assert_eq!(m.len(), 3);
        assert_eq!(seen.borrow().len(), 3);
        assert_eq!(m[0].mount, "/");
        assert_eq!(m[1].mount.len(), 1020);
        assert!(m[1].mount.starts_with("/mnt/a b"));
        assert_eq!(m[2].key, "tank");
        assert!(m[2].zfs);
        assert_eq!((m[0].inodes, m[2].inodes), (Some((100, 40)), None));
        assert!(seen.borrow().iter().all(|&l| l < 1100));
    }

    /// Regression (#47): a FUSE mount reporting absurd block counts
    /// overflowed `blocks * bsize`, aborting the daemon.
    #[cfg(target_os = "linux")]
    #[test]
    fn absurd_statfs_sizes_saturate() {
        let text = "/dev/fuse /mnt/f fuseblk rw 0 0\n";
        let m = linux::parse_mounts(text, |_, _| Some(linux::Statfs { bsize: 1 << 20, blocks: u64::MAX, bfree: 0, bavail: u64::MAX / 2, files: 0, ffree: 0 }));
        assert_eq!((m[0].size, m[0].avail, m[0].used), (u64::MAX, u64::MAX, u64::MAX));
    }

    /// Regression (#47): summing the used space of a pool's datasets overflowed.
    #[test]
    fn zfs_used_sums_saturate() {
        let mut huge = mnt("tank", "/tank", true, 1, 1, 0);
        huge.used = u64::MAX;
        let mnts = [huge, mnt("tank", "/tank/x", true, 1, 1, 1)];
        assert_eq!(pick_all(&mnts)[0].size, u64::MAX);
    }

    /// Regression: "{label}-2" did not fit in 80 bytes and the suffix was
    /// dropped, so two filesystems wrote the same series.
    #[test]
    fn label_suffixes_are_kept_near_the_80_byte_limit() {
        let long = "L".repeat(LABEL_MAX);
        let sfx = suffixed(&long, 2);
        assert_eq!(sfx.len(), LABEL_MAX);
        assert!(sfx.ends_with("L-2"));
        assert_eq!(suffixed("data", 12), "data-12");
        let path = format!("/{}", "m".repeat(79));
        let mnts = vec![mnt("/dev/sda1", &path, false, 2, 1, 1), mnt("/dev/sdb1", &path, false, 2, 1, 1)];
        let picks = pick_all(&mnts);
        assert_eq!(picks.len(), 2);
        assert_ne!(picks[0].label, picks[1].label);
        assert!(picks[1].label.ends_with("-2"));
    }

    /// Regression: the third was labelled data-2-3.
    #[test]
    fn three_filesystems_at_the_same_path_data_data2_data3() {
        let mnts: Vec<Mnt> = ["/dev/sda1", "/dev/sdb1", "/dev/sdc1", "/dev/sdd1"].iter().map(|k| mnt(k, "/data", false, 2, 1, 1)).collect();
        let labels: Vec<String> = pick_all(&mnts).into_iter().map(|p| p.label).collect();
        assert_eq!(labels, ["data", "data-2", "data-3", "data-4"]);
    }

    #[test]
    fn zfs_pool_label_collisions_get_numeric_suffixes() {
        let mnts = vec![mnt("tank.2", "/tank2", true, 2, 1, 1), mnt("tank_2", "/tank_2", true, 2, 1, 1)];
        let labels: Vec<String> = pick_all(&mnts).into_iter().map(|p| p.label).collect();
        assert_eq!(labels, ["tank_2", "tank_2-2"]);
    }

    #[test]
    fn evicted_fs_label_is_not_reused_by_new_device() {
        let mut fs = Fs::default();
        let mut reg = Registry::new();
        let mut mnts: Vec<Mnt> = (0..MAX_FS).map(|i| mnt(&format!("/dev/sd{i}"), &format!("/mnt/vol{i}"), false, 2, 1, 1)).collect();
        let all: Vec<String> = mnts.iter().map(|m| m.mount.clone()).collect();
        fs.refresh_in(&mut reg, &mnts, "", &all);
        let old_id = reg.find("fs.vol0.used").unwrap();

        // Replace /dev/sd0 (unmounted) with a brand new device at the same mount path.
        mnts[0] = mnt("/dev/new0", "/mnt/vol0", false, 2, 1, 1);
        fs.refresh_in(&mut reg, &mnts, "", &all);
        let new_entry = fs.entries.iter().find(|e| e.key == "/dev/new0").unwrap();
        assert_eq!(new_entry.label, "vol0-2");
        assert_ne!(new_entry.used_id, old_id);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_whole_disk_name_and_live_root_dev() {
        assert_eq!(mac::whole_disk_name("disk0"), Some("disk0"));
        assert_eq!(mac::whole_disk_name("disk4s1"), Some("disk4"));
        assert_eq!(mac::whole_disk_name("disk12s3s1"), Some("disk12"));
        assert_eq!(mac::whole_disk_name("sda1"), None);
        assert_eq!(mac::whole_disk_name("disk"), None);
        // Live macOS root volume must resolve to at least one physical whole disk (e.g. disk0).
        let mut fs = Fs::default();
        let mut reg = Registry::new();
        let mut s = Sample::new();
        fs.sample(&mut reg, &mut s, 0);
        let mut info = String::new();
        fs.info(&mut info);
        assert!(info.contains("fs.root.dev=disk"), "expected fs.root.dev=diskN in macOS info:\n{info}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_live_fs_maps_volume_to_physical_disk() {
        let mut fs = Fs::default();
        let mut reg = Registry::new();
        let mut s = Sample::new();
        fs.sample(&mut reg, &mut s, 0);
        let mut info = String::new();
        fs.info(&mut info);
        assert!(info.contains(".dev=disk"), "expected fs.<vol>.dev=diskN in Windows info:\n{info}");
    }
}
