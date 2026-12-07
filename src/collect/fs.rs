//! Filesystem space: `fs.<label>.used` and `fs.<label>.size` in MiB, where
//! used = size - available-to-users (so used + free = size, as `df` users
//! expect on btrfs, ZFS and APFS where "free" is shared).
//!
//! Only local, persistent filesystems at least 1 GiB in size are listed, and
//! each device (Linux), ZFS pool or APFS container (macOS) appears once, under
//! its shortest mount point. Labels: "/" -> "root", otherwise the last path
//! component (sanitised); a ZFS pool is labelled with the pool name.
//!
//! The mount table and statfs are refreshed every 30 s; between refreshes the
//! cached values are written every sample so live views always have them.
use crate::series::{Registry, Sample};

pub const MAX_FS: usize = 16;
const REFRESH_NS: u64 = 30_000_000_000;
const MIN_SIZE: u64 = 1 << 30;
/// Name fields are kept to 96 bytes, as the Zig version's fixed buffers.
const NAME_MAX: usize = 96;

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
    used_mib: Option<i64>,
    size_mib: Option<i64>,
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
}

#[derive(Default)]
pub struct Fs {
    entries: Vec<Entry>,
    last_ns: u64,
}

fn clip(s: &str, max: usize) -> String {
    let mut n = s.len().min(max);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    s[..n].to_string()
}

impl Fs {
    /// Refresh if due, then write the cached values into the sample.
    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64) {
        if self.last_ns == 0 || now_ns - self.last_ns >= REFRESH_NS {
            self.last_ns = now_ns;
            self.refresh(reg, list());
        }
        for e in self.entries.iter().filter(|e| e.seen) {
            if let Some(v) = e.used_mib {
                s.set(e.used_id, v);
            }
            if let Some(v) = e.size_mib {
                s.set(e.size_id, v);
            }
        }
    }

    /// `fs.<label>=<mount point>` lines for the host description.
    pub fn info(&self, out: &mut String) {
        for e in self.entries.iter().filter(|e| e.seen) {
            *out += &format!("fs.{}={}\n", e.label, e.mount);
            if !e.devs.is_empty() {
                *out += &format!("fs.{}.dev={}\n", e.label, e.devs);
            }
        }
    }

    fn refresh(&mut self, reg: &mut Registry, mnts: Vec<Mnt>) {
        for e in self.entries.iter_mut() {
            e.seen = false;
        }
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
                    used += o.used;
                    avail = avail.min(o.avail);
                    if o.mount.len() < mount.len() {
                        mount = &o.mount;
                    }
                }
                size = used + avail;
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
            let label = if m.zfs { sanitize(&m.key) } else { label_for(mount) };
            let idx = match self.entries.iter().position(|e| e.key == m.key) {
                Some(k) => k,
                None => {
                    if self.entries.len() == MAX_FS {
                        continue;
                    }
                    let mut e = Entry {
                        key: m.key.clone(),
                        used_id: reg.add(&format!("fs.{label}.used"), 1),
                        size_id: reg.add(&format!("fs.{label}.size"), 1),
                        label,
                        ..Default::default()
                    };
                    #[cfg(target_os = "linux")]
                    {
                        e.devs = linux::devs(&m.key, m.zfs);
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = &mut e;
                    self.entries.push(e);
                    self.entries.len() - 1
                }
            };
            let e = &mut self.entries[idx];
            e.mount = clip(mount, NAME_MAX);
            e.seen = true;
            e.size_mib = Some((size >> 20) as i64);
            e.used_mib = Some((size.saturating_sub(avail) >> 20) as i64);
        }
    }
}

fn label_for(mount: &str) -> String {
    if mount == "/" {
        return "root".into();
    }
    let base = match mount.rfind('/') {
        Some(i) => &mount[i + 1..],
        None => mount,
    };
    sanitize(base)
}

/// Keep [A-Za-z0-9_-], replace other bytes by '_', at most 64 bytes.
fn sanitize(s: &str) -> String {
    let out: String = s
        .bytes()
        .take(64)
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_' { ch as char } else { '_' })
        .collect();
    if out.is_empty() { "fs".into() } else { out }
}

/// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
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
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(target_os = "linux")]
fn list() -> Vec<Mnt> {
    linux::list()
}
#[cfg(target_os = "macos")]
fn list() -> Vec<Mnt> {
    mac::list()
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Mnt, NAME_MAX, clip, unescape};
    use std::ffi::CString;

    const TYPES: [&str; 15] = [
        "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs",
        "reiserfs",
    ];

    pub(super) fn list() -> Vec<Mnt> {
        let mut out = Vec::new();
        let Ok(raw) = crate::sys::read_file("/proc/self/mounts", 65536) else { return out };
        let text = String::from_utf8_lossy(&raw);
        for line in text.split('\n') {
            if out.len() == 64 {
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
            let mnt = unescape(mnt_esc);
            let Ok(path) = CString::new(mnt.as_bytes()) else { continue };
            // SAFETY: statfs is plain old data; the kernel fills it.
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            // SAFETY: path is NUL-terminated, st is a valid out pointer.
            if unsafe { libc::statfs(path.as_ptr(), &mut st) } != 0 {
                continue;
            }
            let bs = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
            let zfs = ty == "zfs";
            let key = if zfs { dev.split('/').next().unwrap_or(dev) } else { dev };
            let (blocks, bfree, bavail) = (st.f_blocks as u64, st.f_bfree as u64, st.f_bavail as u64);
            out.push(Mnt {
                key: clip(key, NAME_MAX),
                mount: clip(&mnt, NAME_MAX),
                zfs,
                size: blocks * bs,
                avail: bavail * bs,
                used: blocks.saturating_sub(bfree) * bs,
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
                let Ok(udev) = crate::sys::read_file(format!("/run/udev/data/b{}", dev.trim()), 4096) else { continue };
                let text = String::from_utf8_lossy(&udev);
                if !text.contains("E:ID_FS_TYPE=zfs_member\n") || !text.contains(&format!("E:ID_FS_LABEL={key}\n")) {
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
        if out.split(',').any(|x| x == disk) {
            return;
        }
        let s = if out.is_empty() { disk } else { format!("{out},{disk}") };
        if s.len() <= NAME_MAX {
            *out = s;
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{Mnt, NAME_MAX, clip};

    const MNT_LOCAL: u32 = 0x1000;
    const MNT_DONTBROWSE: u32 = 0x100000;
    const MNT_NOWAIT: libc::c_int = 2;

    fn cstr(b: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = b.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub(super) fn list() -> Vec<Mnt> {
        let mut out = Vec::new();
        // SAFETY: statfs is plain old data.
        let mut buf: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; 48];
        let bytes = (buf.len() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        // SAFETY: buf holds `bytes` bytes of statfs records.
        let cnt = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes, MNT_NOWAIT) };
        if cnt <= 0 {
            return out;
        }
        for st in &buf[..cnt as usize] {
            if out.len() == 64 {
                break;
            }
            if st.f_flags & MNT_LOCAL == 0 {
                continue;
            }
            let mnt = cstr(&st.f_mntonname);
            let from = cstr(&st.f_mntfromname);
            let ty = cstr(&st.f_fstypename);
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
            let Some(dn) = from.strip_prefix("/dev/") else { continue };
            if !dn.starts_with("disk") {
                continue;
            }
            // APFS container identity: /dev/diskNsM[sK] -> diskN
            let e = 4 + dn[4..].bytes().take_while(u8::is_ascii_digit).count();
            let key = if ty == "apfs" { &dn[..e] } else { dn };
            let bs = st.f_bsize as u64;
            out.push(Mnt {
                key: clip(key, NAME_MAX),
                mount: clip(&mnt, NAME_MAX),
                zfs: false,
                size: st.f_blocks * bs,
                avail: st.f_bavail * bs,
                used: st.f_blocks.saturating_sub(st.f_bfree) * bs,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(label_for("/"), "root");
        assert_eq!(label_for("/mnt/models"), "models");
        assert_eq!(label_for("/Volumes/My Disk"), "My_Disk");
        assert_eq!(unescape("/mnt/a\\040b"), "/mnt/a b");
    }

    fn mnt(key: &str, mount: &str, zfs: bool, size_g: u64, avail_g: u64, used_g: u64) -> Mnt {
        Mnt { key: key.into(), mount: mount.into(), zfs, size: size_g << 30, avail: avail_g << 30, used: used_g << 30 }
    }

    #[test]
    fn grouping() {
        let mut f = Fs::default();
        let mut reg = Registry::new();
        f.refresh(
            &mut reg,
            vec![
                mnt("/dev/nvme0n1p2", "/home", false, 100, 40, 60),
                mnt("/dev/nvme0n1p2", "/", false, 100, 40, 60),
                mnt("tank", "/tank/media", true, 50, 10, 30),
                mnt("tank", "/tank", true, 20, 10, 5),
                mnt("/dev/sda1", "/mnt/tiny", false, 0, 0, 0),
            ],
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
}
