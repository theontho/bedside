use super::*;

/// Read a whole file, failing if it exceeds `max` bytes.
pub fn read_file(path: impl AsRef<Path>, max: usize) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let mut v = Vec::new();
    let n = (&mut f).take(max as u64 + 1).read_to_end(&mut v)?;
    if n > max {
        return Err(io::Error::other("file too large"));
    }
    Ok(v)
}

/// Read a small sysfs-style file, trimmed. None on any error.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn read_small(path: impl AsRef<Path>) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 256];
    let n = f.read(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).trim().to_string())
}

/// pread from offset 0 until EOF or `buf` is full.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pread_all<'a>(f: &File, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let mut n = 0;
    while n < buf.len() {
        match f.read_at(&mut buf[n..], n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(&buf[..n])
}

/// Single-shot pread at offset 0, for small sysfs, procfs and cgroupfs
/// files (< buf.len()): they arrive whole in one call, without a second
/// pread just to observe EOF.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pread_one<'a>(f: &File, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    loop {
        match f.read_at(buf, 0) {
            Ok(k) => return Some(&buf[..k]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

// ---------------------------------------------------------------- process directory

/// The numeric entries of a process directory (/proc, or a fake root in
/// tests): one opendir, closed when dropped, yielding each pid with its
/// name bytes (for openat relative to `fd()`). Entries that are not all
/// digits or do not fit an i32 are skipped.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // Linux walkers; tests everywhere
pub struct ProcDir {
    pub(super) dir: std::ptr::NonNull<libc::DIR>,
}

/// One process entry of a `ProcDir`.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy)]
pub struct ProcEntry {
    pub pid: i32,
    pub(super) name: [u8; 10],
    pub(super) len: u8,
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl ProcEntry {
    /// The entry's name: the pid in decimal, as the directory lists it.
    pub fn name(&self) -> &[u8] {
        &self.name[..self.len as usize]
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl ProcDir {
    pub fn open(path: &std::ffi::CStr) -> Option<ProcDir> {
        // SAFETY: path is NUL-terminated.
        let dir = unsafe { libc::opendir(path.as_ptr()) };
        std::ptr::NonNull::new(dir).map(|dir| ProcDir { dir })
    }

    #[cfg(test)]
    pub fn fd(&self) -> Option<RawFd> {
        // SAFETY: dir is a live DIR* until drop.
        let fd = unsafe { libc::dirfd(self.dir.as_ptr()) };
        (fd >= 0).then_some(fd)
    }
}

#[cfg(unix)]
impl Iterator for ProcDir {
    type Item = ProcEntry;

    fn next(&mut self) -> Option<ProcEntry> {
        loop {
            // SAFETY: dir is a live DIR* until drop; readdir returns NULL
            // at the end, and the entry stays valid until the next call.
            let ent = unsafe { libc::readdir(self.dir.as_ptr()) };
            if ent.is_null() {
                return None;
            }
            // SAFETY: d_name is NUL-terminated inside the dirent.
            let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
            if let Some(e) = proc_entry(name) {
                return Some(e);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ProcDir {
    fn drop(&mut self) {
        // SAFETY: dir came from opendir and is closed only here.
        unsafe { libc::closedir(self.dir.as_ptr()) };
    }
}

/// A directory entry name as a pid: all digits, fitting an i32.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn proc_entry(name: &[u8]) -> Option<ProcEntry> {
    if name.is_empty() || name.len() > 10 || !name.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let v = name.iter().fold(0u64, |v, &c| v * 10 + u64::from(c - b'0'));
    let pid = i32::try_from(v).ok()?;
    let mut e = ProcEntry { pid, name: [0; 10], len: name.len() as u8 };
    e.name[..name.len()].copy_from_slice(name);
    Some(e)
}

/// Tests: whether `fd` is open on the file with this (dev, ino); false
/// once it is closed (or reused for another file by a parallel test).
#[cfg(all(test, unix))]
pub(crate) fn fd_is(fd: RawFd, id: (u64, u64)) -> bool {
    // SAFETY: st is a valid out-pointer; a closed fd fails with EBADF.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut st) }) == 0 && (st.st_dev as u64, st.st_ino as u64) == id
}

pub fn mkdirp(path: impl AsRef<Path>) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(path)
}

#[cfg(test)]
thread_local! {
    static NO_FLUSH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tests only: fsync() on this thread does nothing while the guard lives,
/// for tests that write many files and do not test durability (a full
/// flush takes ~10 ms on macOS).
#[cfg(test)]
#[must_use]
pub fn test_no_flush() -> NoFlush {
    NO_FLUSH.with(|f| f.set(true));
    NoFlush
}

#[cfg(test)]
pub struct NoFlush;

#[cfg(test)]
impl Drop for NoFlush {
    fn drop(&mut self) {
        NO_FLUSH.with(|f| f.set(false));
    }
}

#[cfg(test)]
pub(super) fn no_flush() -> bool {
    NO_FLUSH.with(|f| f.get())
}

/// The fuzz targets (`--cfg fuzzing`) write files for every input and test
/// no durability: a flush per input would make them crawl.
#[cfg(all(fuzzing, not(test)))]
pub(super) fn no_flush() -> bool {
    true
}

#[cfg(not(any(test, fuzzing)))]
pub(super) fn no_flush() -> bool {
    false
}

/// Make a file's data and metadata durable, like fsync. On macOS fsync()
/// only hands the data to the drive, which may keep it in its write cache;
/// F_FULLFSYNC also flushes that cache. It falls back to fsync() where the
/// file system does not support it.
#[cfg(windows)]
pub fn fsync(f: &File) -> io::Result<()> {
    if no_flush() {
        return Ok(());
    }
    f.sync_all()
}

#[cfg(unix)]
pub fn fsync(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if no_flush() {
        return Ok(());
    }
    let fd = f.as_raw_fd();
    #[cfg(target_os = "macos")]
    if unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) } == 0 {
        return Ok(());
    }
    if unsafe { libc::fsync(fd) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Order a file's writes before later ones, for a log that tolerates losing
/// its tail: on macOS F_BARRIERFSYNC, a write barrier that does not flush
/// the drive's whole cache as F_FULLFSYNC does (each one costs every app on
/// the machine a cache flush); on Linux `fdatasync` (avoids flushing inode
/// metadata like mtime on every append). Elsewhere, and where the file system
/// does not support it, the same as `fsync`.
#[cfg(target_os = "macos")]
pub fn fsync_barrier(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if no_flush() {
        return Ok(());
    }
    let fd = f.as_raw_fd();
    if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) } == 0 {
        return Ok(());
    }
    if unsafe { libc::fsync(fd) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
pub fn fsync_barrier(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if no_flush() {
        return Ok(());
    }
    // SAFETY: f owns a valid open file descriptor.
    if unsafe { libc::fdatasync(f.as_raw_fd()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn fsync_barrier(f: &File) -> io::Result<()> {
    fsync(f)
}

pub fn fsync_dir(dir: impl AsRef<Path>) {
    // Windows cannot open a directory as a file (and NTFS journals renames)
    #[cfg(windows)]
    let _ = dir;
    #[cfg(unix)]
    if let Ok(f) = File::open(dir) {
        let _ = fsync(&f);
    }
}

/// Write `data` to dir/name atomically: temp file, fsync, rename, fsync dir.
/// The temp name is fixed, so one left by a crash is written over: for
/// files of one writer (the store's). [`replace_file`] is for the others.
pub fn write_atomic(dir: impl AsRef<Path>, name: &str, data: &[u8]) -> io::Result<()> {
    let dir = dir.as_ref();
    let tmp = dir.join(format!(".tmp-{name}"));
    let f = private(OpenOptions::new().write(true).create(true).truncate(true)).open(&tmp);
    write_renamed(f, &tmp, &dir.join(name), data)
}

/// The second half of an atomic write: `data` into the open temp file `f`
/// (at `tmp`), then the rename to `dst`. The temp file goes on any error.
pub fn write_renamed(f: io::Result<File>, tmp: &Path, dst: &Path, data: &[u8]) -> io::Result<()> {
    let res = f.and_then(|mut f| {
        f.write_all(data)?;
        fsync(&f)?;
        drop(f);
        fs::rename(tmp, dst)
    });
    if let Err(e) = res {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    let dir = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fsync_dir(dir);
    Ok(())
}

/// Write `data` over a file that people and several processes write (the
/// config file), atomically: a symlink stays and its target is written, the
/// file keeps its mode and, where this user may set it, its owner, and the
/// temp name is this call's own. A new file is 0600; missing parent
/// directories are made.
pub fn replace_file(path: &Path, data: &[u8]) -> io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dst = resolve_links(path)?;
    let dir = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    mkdirp(dir)?;
    let name = dst.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file name"))?;
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{}-{}-{seq}", name.to_string_lossy(), std::process::id()));
    let old = fs::metadata(&dst).ok();
    // a leftover of an earlier process with this pid
    let _ = fs::remove_file(&tmp);
    let f = private(OpenOptions::new().write(true).create_new(true)).open(&tmp)?;
    #[cfg(unix)]
    let f = match &old {
        Some(m) => {
            use std::os::unix::fs::MetadataExt;
            // the owner first: changing it can clear mode bits
            let _ = std::os::unix::fs::fchown(&f, Some(m.uid()), Some(m.gid()));
            f.set_permissions(m.permissions()).map(|()| f)
        }
        None => Ok(f),
    };
    #[cfg(not(unix))]
    let f = {
        let _ = old;
        Ok(f)
    };
    write_renamed(f, &tmp, &dst, data)
}

/// `path` with the symlinks of its last part followed, also to a target
/// that does not exist (yet).
pub(super) fn resolve_links(path: &Path) -> io::Result<PathBuf> {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match fs::read_link(&p) {
            // a relative target is relative to the link's directory
            Ok(to) => p = p.parent().unwrap_or_else(|| Path::new("")).join(to),
            Err(_) => return Ok(p),
        }
    }
    Err(io::Error::other(format!("{}: too many symbolic links", path.display())))
}

/// Open for append (create, 0600).
pub fn open_append(path: impl AsRef<Path>) -> io::Result<File> {
    private(OpenOptions::new().append(true).create(true)).open(path)
}

pub fn file_size(path: impl AsRef<Path>) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

/// The filesystem holding `path` (which must exist): its mount point, its
/// size and the bytes free to this user. The mount point is the last
/// parent on the same device (Unix) or the drive (Windows).
#[cfg(unix)]
pub fn fs_space(path: &Path) -> Option<(String, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let p = fs::canonicalize(path).ok()?;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs is plain old data the call fills; c is NUL-terminated.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    // field widths differ between Linux and macOS
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    let (frsize, blocks, avail) = (st.f_frsize as u64, st.f_blocks as u64, st.f_bavail as u64);
    let dev = fs::metadata(&p).ok()?.dev();
    let mut mount = p.as_path();
    while let Some(up) = mount.parent() {
        if fs::metadata(up).map(|m| m.dev()).ok() != Some(dev) {
            break;
        }
        mount = up;
    }
    Some((mount.to_string_lossy().into_owned(), frsize.saturating_mul(blocks), frsize.saturating_mul(avail)))
}

/// The filesystem holding `path` (Windows): its drive, size and the bytes
/// free to this user.
#[cfg(windows)]
pub fn fs_space(path: &Path) -> Option<(String, u64, u64)> {
    let w = crate::win::wide(path.as_os_str());
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: w is NUL-terminated; three out-pointers to u64s.
    if unsafe { crate::win::ffi::GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return None;
    }
    let s = path.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let drive = if s.len() >= 2 && s.as_bytes()[1] == b':' { format!("{}\\", &s[..2]) } else { s.to_string() };
    Some((drive, total, avail))
}

/// Directory entry names (skips unreadable entries); empty when missing.
pub fn list_dir(path: impl AsRef<Path>) -> Vec<String> {
    match fs::read_dir(path) {
        Ok(rd) => rd.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).collect(),
        Err(_) => Vec::new(),
    }
}
