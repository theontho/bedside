//! The local connection between the daemon and its clients (the CLI and the
//! TUI) as a named pipe, `\\.\pipe\bedside-<user SID>`, the way a Windows
//! service and its tools talk:
//!
//! - only this user (and SYSTEM), or local authenticated users for the
//!   shared system daemon, may open the pipe, and never from another
//!   machine (PIPE_REJECT_REMOTE_CLIENTS);
//! - the daemon creates it with FILE_FLAG_FIRST_PIPE_INSTANCE, so it fails
//!   when another program holds the name already;
//! - a client checks that the pipe is owned by its own user (or by
//!   Administrators, for a daemon started from an elevated prompt, or by
//!   SYSTEM) before it sends anything, so another user's program cannot
//!   pose as the daemon.
//!
//! The daemon's and the TUI's loops wait on sockets with WSAPoll, which
//! cannot wait on a pipe. Each pipe connection is therefore bridged to one
//! end of a loopback socket pair by two small threads, one per direction;
//! the other end is the `LocalStream` the loops read and write. Local
//! traffic is small, so the extra copy costs nothing measurable.
use super::Handle;
use super::ffi::*;
use super::net::{AsRawFd, RawFd, tcp_pair};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const PREFIX: &str = r"\\.\pipe\";
pub(crate) const SYSTEM_PIPE: &str = r"\\.\pipe\bedside-system";
// READ_CONTROL | SYNCHRONIZE | FILE_READ_ATTRIBUTES | FILE_READ_DATA |
// FILE_WRITE_DATA. GENERIC_WRITE would also grant FILE_CREATE_PIPE_INSTANCE.
const CLIENT_ACCESS: u32 = 0x0012_0083;
const ERROR_FILE_NOT_FOUND: u32 = 2;
/// Copy buffer per direction, and the pipe's own buffers.
const BUF: usize = 32 << 10;
const PIPE_BUF: u32 = 64 << 10;
/// How often an idle socket-to-pipe thread checks that its pipe still
/// stands (its far end can close while nothing is sent).
const IDLE_CHECK: Duration = Duration::from_secs(5);

/// The pipe for a local address: `\\.\pipe\NAME` as given; anything else (a
/// path from a config written for Unix, a test's scratch path) names a pipe
/// after it.
pub fn pipe_name(addr: &str) -> String {
    if addr.get(..PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(PREFIX)) {
        return addr.to_string();
    }
    let mut n = String::from(PREFIX);
    n.push_str("bedside-");
    for c in addr.chars().take(200) {
        n.push(if matches!(c, '\\' | '/' | ':') { '-' } else { c });
    }
    n
}

/// The default local address: one pipe per Windows user.
pub fn default_name() -> String {
    let who = super::my_sid().unwrap_or_else(|| std::env::var("USERNAME").unwrap_or_default());
    format!("{PREFIX}bedside-{who}")
}

fn last_error() -> u32 {
    // SAFETY: no arguments.
    unsafe { GetLastError() }
}

fn os_err(e: u32) -> io::Error {
    io::Error::from_raw_os_error(e as i32)
}

/// A manual-reset event, not signalled.
fn event() -> io::Result<Handle> {
    // SAFETY: no security attributes or name.
    let h = unsafe { CreateEventW(null_mut(), 1, 0, std::ptr::null()) };
    if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Handle(h)) }
}

fn signalled(ev: &Handle) -> bool {
    // SAFETY: a valid event handle.
    unsafe { WaitForSingleObject(ev.0, 0) == WAIT_OBJECT_0 }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new().name(name.into()).stack_size(64 << 10).spawn(f).map(|_| ())
}

/// One overlapped ReadFile or WriteFile on `pipe`, waited for; when `stop`
/// is set first the operation is cancelled (ERROR_OPERATION_ABORTED).
fn pipe_io(pipe: &Handle, ev: &Handle, stop: &Handle, read: bool, buf: *mut u8, len: usize, timeout_ms: u32) -> io::Result<usize> {
    let mut ov = OVERLAPPED { Internal: 0, InternalHigh: 0, Offset: 0, OffsetHigh: 0, hEvent: ev.0 };
    let len = len.min(u32::MAX as usize) as u32;
    let ovp = (&mut ov as *mut OVERLAPPED).cast();
    // SAFETY: buf holds len bytes and, with ov, outlives the operation:
    // it is waited for below in every case.
    let ok = unsafe { if read { ReadFile(pipe.0, buf, len, null_mut(), ovp) } else { WriteFile(pipe.0, buf, len, null_mut(), ovp) } };
    if ok == 0 {
        let e = last_error();
        if e != ERROR_IO_PENDING {
            return Err(os_err(e));
        }
        let hs = [ev.0, stop.0];
        // SAFETY: two valid event handles.
        if unsafe { WaitForMultipleObjects(2, hs.as_ptr(), 0, timeout_ms) } != WAIT_OBJECT_0 {
            // SAFETY: cancels this operation only.
            unsafe { CancelIoEx(pipe.0, &mut ov) };
        }
    }
    let mut n = 0u32;
    // SAFETY: waits for the operation (done or cancelled) to complete.
    if unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 1) } == 0 {
        return Err(os_err(last_error()));
    }
    Ok(n as usize)
}

/// Copy between `pipe` and `sock` in both directions. When either side
/// ends, the other direction is stopped too, the socket is shut down (its
/// user reads EOF after what was copied) and the pipe is closed.
fn bridge(pipe: Handle, sock: TcpStream, slot: Option<Arc<Slot>>) -> io::Result<()> {
    let pipe = Arc::new(pipe);
    let stop = Arc::new(event()?);
    let up = sock.try_clone()?;
    sock.set_write_timeout(Some(Duration::from_secs(10)))?;
    let input_slot = slot.clone();
    sock.set_read_timeout(Some(IDLE_CHECK))?;
    let (pipe2, stop2) = (pipe.clone(), stop.clone());
    // pipe -> socket
    spawn("bedside pipe in", move || {
        let _slot = input_slot;
        if let Ok(ev) = event() {
            let mut buf = vec![0u8; BUF];
            while let Ok(n) = pipe_io(&pipe2, &ev, &stop2, true, buf.as_mut_ptr(), buf.len(), INFINITE) {
                if n == 0 || (&up).write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
        let _ = up.shutdown(Shutdown::Write);
        // SAFETY: a valid event.
        unsafe { SetEvent(stop2.0) };
    })?;
    // socket -> pipe
    let cancel = stop.clone();
    let result = spawn("bedside pipe out", move || {
        let _slot = slot;
        if let Ok(ev) = event() {
            let mut buf = vec![0u8; BUF];
            'copy: loop {
                let n = match (&sock).read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {
                        if signalled(&stop) {
                            break;
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                let mut off = 0;
                while off < n {
                    match pipe_io(&pipe, &ev, &stop, false, buf[off..].as_mut_ptr(), n - off, 10_000) {
                        Ok(k) if k > 0 => off += k,
                        _ => break 'copy,
                    }
                }
            }
        }
        // SAFETY: a valid event; stops the other direction.
        unsafe { SetEvent(stop.0) };
        let _ = sock.shutdown(Shutdown::Both);
    });
    if result.is_err() {
        // SAFETY: also cancel the first thread if spawning its peer failed.
        unsafe { SetEvent(cancel.0) };
    }
    result
}

/// A connection to the daemon (or a connected pair): a loopback socket, so
/// the poll loops can wait on it; its far side is bridged to the pipe.
pub struct LocalStream(TcpStream, Endpoint);

#[derive(Clone)]
enum Endpoint {
    Other,
    User,
    System,
    Reader(Arc<Slot>),
}

impl LocalStream {
    fn connect_exact(name: &str) -> io::Result<LocalStream> {
        let w = super::wide(name);
        let mut tries = 0;
        let h = loop {
            // SAFETY: w is NUL-terminated; no security attributes or template.
            // SECURITY_IDENTIFICATION: the server may learn who we are but
            // never act as us.
            let h = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    CLIENT_ACCESS,
                    0,
                    null_mut(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                break Handle(h);
            }
            let e = last_error();
            if e == ERROR_PIPE_BUSY && tries < 5 {
                // every instance is taken until the daemon makes the next
                tries += 1;
                // SAFETY: w is NUL-terminated.
                unsafe { WaitNamedPipeW(w.as_ptr(), 1000) };
                continue;
            }
            return Err(os_err(e));
        };
        check_owner(&h, name)?;
        let (a, b) = tcp_pair()?;
        bridge(h, b, None)?;
        let endpoint = if name.eq_ignore_ascii_case(SYSTEM_PIPE) {
            Endpoint::System
        } else if name.eq_ignore_ascii_case(&default_name()) {
            Endpoint::User
        } else {
            Endpoint::Other
        };
        Ok(LocalStream(a, endpoint))
    }

    /// Connect to the daemon's pipe for `addr` ([`pipe_name`]), after
    /// checking that it belongs to this user (or to Administrators or
    /// SYSTEM). When `addr` is the default per-user pipe and no per-user
    /// daemon is listening, falls back to `\\.\pipe\bedside-system` if a
    /// `--system` Windows Service is running and accessible to this token.
    pub fn connect(addr: impl AsRef<Path>) -> io::Result<LocalStream> {
        let name = pipe_name(&addr.as_ref().to_string_lossy());
        if name.eq_ignore_ascii_case(SYSTEM_PIPE) {
            return Self::connect_system();
        }
        match Self::connect_exact(&name) {
            Ok(s) => Ok(s),
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) && name.eq_ignore_ascii_case(&default_name()) => {
                Self::connect_system().map_err(|err| if err.kind() == io::ErrorKind::NotFound { e } else { err })
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) fn connect_system() -> io::Result<Self> {
        Self::connect_exact(SYSTEM_PIPE).map_err(|e| {
            if e.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(e.kind(), format!("a bedside system service is running but this account can't open its pipe: {e}"))
            } else {
                e
            }
        })
    }

    pub(crate) fn is_user_pipe(&self) -> bool {
        matches!(self.1, Endpoint::User)
    }

    /// The system service address, including after automatic fallback.
    pub fn system_pipe(&self) -> Option<&'static str> {
        matches!(self.1, Endpoint::System).then_some(SYSTEM_PIPE)
    }

    /// A system daemon must limit this connection to the read-only API.
    #[doc(hidden)]
    pub fn read_only(&self) -> bool {
        matches!(self.1, Endpoint::Reader(_))
    }

    /// A connected pair (loopback sockets).
    pub fn pair() -> io::Result<(LocalStream, LocalStream)> {
        let (a, b) = tcp_pair()?;
        Ok((LocalStream(a, Endpoint::Other), LocalStream(b, Endpoint::Other)))
    }

    /// Switch non-blocking mode on or off.
    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        self.0.set_nonblocking(nb)
    }

    /// A timeout for reads (None: none).
    pub fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(d)
    }

    /// A timeout for writes (None: none).
    pub fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(d)
    }

    /// Shut down reading, writing or both.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }

    /// A second handle on the same connection.
    pub fn try_clone(&self) -> io::Result<LocalStream> {
        self.0.try_clone().map(|s| LocalStream(s, self.1.clone()))
    }
}

impl AsRawFd for LocalStream {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Read for LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Read for &LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.0).read(buf)
    }
}

impl Write for LocalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &LocalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.0).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Refuse a pipe that belongs to another user. The daemon's pipe is owned
/// by its user, or by Administrators when it runs elevated (an elevated
/// token's default owner), or by SYSTEM.
fn check_owner(h: &Handle, name: &str) -> io::Result<()> {
    let mut owner: *mut std::ffi::c_void = null_mut();
    let mut sd: *mut std::ffi::c_void = null_mut();
    // SAFETY: out-pointers; sd is freed below.
    let r = unsafe { GetSecurityInfo(h.0, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, null_mut(), null_mut(), null_mut(), &mut sd) };
    if r != 0 {
        return Err(os_err(r));
    }
    // SAFETY: GetSecurityInfo succeeded, so owner points to the SID in sd.
    let who = unsafe { super::sid_string(owner) };
    // SAFETY: allocated by GetSecurityInfo; owner points into it.
    unsafe { LocalFree(sd) };
    let me = super::my_sid();
    match who {
        Some(s) if (!name.eq_ignore_ascii_case(SYSTEM_PIPE) && me.as_deref() == Some(s.as_str())) || s == "S-1-5-32-544" || s == "S-1-5-18" => Ok(()),
        other => Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{name} belongs to another user ({})", other.unwrap_or_default()))),
    }
}

/// Owned security descriptor for one listener.
struct Sd(*mut std::ffi::c_void);

// SAFETY: a LocalAlloc'd block, only read after creation.
unsafe impl Send for Sd {}

impl Drop for Sd {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.0) };
    }
}

impl Sd {
    fn for_listener(shared: bool) -> io::Result<Sd> {
        let sid = super::my_sid().ok_or_else(|| io::Error::other("cannot read this user's SID"))?;
        let sddl = super::wide(if shared {
            // The kernel rejects remote opens independently of the logon type.
            format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{CLIENT_ACCESS:08x};;;AU)S:(ML;;NWNR;;;ME)")
        } else if sid == "S-1-5-18" {
            // When the daemon runs as LocalSystem (Windows Service), allow
            // local Administrators to reach its named pipe as well.
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)".to_string()
        } else {
            format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})")
        });
        let mut sd = null_mut();
        // SAFETY: sddl is NUL-terminated; sd receives a LocalAlloc'd block.
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Sd(sd))
    }
}

fn create_instance(name: &str, sd: &Sd, first: bool) -> io::Result<Handle> {
    let mut sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: 0 };
    let w = super::wide(name);
    let open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    // SAFETY: w is NUL-terminated; sa and its descriptor are valid.
    let h =
        unsafe { CreateNamedPipeW(w.as_ptr(), open, PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES, PIPE_BUF, PIPE_BUF, 0, &mut sa) };
    if h == INVALID_HANDLE_VALUE {
        let e = last_error();
        if first && e == ERROR_ACCESS_DENIED {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, format!("{name} is taken by another program")));
        }
        return Err(os_err(e));
    }
    Ok(Handle(h))
}

// Separate quotas before the first byte and for identified readers. Weak
// entries expire only when both bridge threads and the daemon let go.
#[derive(Clone, Default)]
struct Slots(Arc<Mutex<Vec<std::sync::Weak<Slot>>>>);
struct Slot(String);

impl Slots {
    fn take(&self, sid: String) -> Option<Arc<Slot>> {
        let mut slots = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slots.retain(|s| s.strong_count() != 0);
        if slots.len() >= 32 || slots.iter().filter_map(|s| s.upgrade()).filter(|s| s.0 == sid).count() >= 8 {
            return None;
        }
        let slot = Arc::new(Slot(sid));
        slots.push(Arc::downgrade(&slot));
        Some(slot)
    }
}

fn process_key(pipe: &Handle) -> String {
    let mut pid = 0;
    // SAFETY: a connected server instance and a PID out-pointer.
    if unsafe { GetNamedPipeClientProcessId(pipe.0, &mut pid) } != 0 {
        // SAFETY: PROCESS_QUERY_LIMITED_INFORMATION; non-inheritable.
        let p = unsafe { OpenProcess(0x1000, 0, pid) };
        if !p.is_null() {
            let process = Handle(p);
            return super::process_sid(process.0).unwrap_or_default();
        }
    }
    String::new()
}

/// Use the kernel's security context for the byte just read, never a PID
/// lookup (PIDs can be recycled). Do nothing under that token but open it.
fn identify(pipe: &Handle) -> Option<(String, bool)> {
    let mut token = null_mut();
    // SAFETY: connected server instance after a successful read. OpenAsSelf
    // permits querying even an identification-level impersonation token.
    unsafe {
        if ImpersonateNamedPipeClient(pipe.0) == 0 {
            return None;
        }
        let ok = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
        if RevertToSelf() == 0 {
            std::process::abort()
        }
        if ok == 0 {
            return None;
        }
    }
    let token = Handle(token);
    let sid = super::token_sid(&token)?;
    // CheckTokenMembership requires an enabled SID, not deny-only BA in
    // a UAC filtered token. It also checks a restricted token's second list.
    let enabled = |kind| {
        let mut buf = [0u64; 16];
        let mut size = 128;
        let mut member = 0;
        // SAFETY: aligned SID buffer of `size` bytes, valid token and outputs.
        unsafe {
            CreateWellKnownSid(kind, null_mut(), buf.as_mut_ptr().cast(), &mut size) != 0
                && CheckTokenMembership(token.0, buf.as_mut_ptr().cast(), &mut member) != 0
                && member != 0
        }
    };
    const LOCAL_SYSTEM: u32 = 22;
    const BUILTIN_ADMINISTRATORS: u32 = 26;
    Some((sid, enabled(BUILTIN_ADMINISTRATORS) || enabled(LOCAL_SYSTEM)))
}

fn enqueue(pipe: Handle, endpoint: Endpoint, prefix: &[u8], tx: &mpsc::Sender<LocalStream>, mut poke: &TcpStream) {
    let Ok((a, mut b)) = tcp_pair() else { return };
    let slot = match &endpoint {
        Endpoint::Reader(s) => Some(s.clone()),
        _ => None,
    };
    if b.write_all(prefix).is_ok() && bridge(pipe, b, slot).is_ok() && tx.send(LocalStream(a, endpoint)).is_ok() {
        let _ = poke.write_all(&[1]);
    }
}

/// The daemon's end: a thread waits for clients on the pipe and queues each
/// one, bridged; `accept` takes them. Its descriptor for poll is a socket
/// that turns readable while a connection waits.
pub struct LocalListener {
    notify: TcpStream,
    queue: Mutex<mpsc::Receiver<LocalStream>>,
    stop: Arc<Handle>,
}

impl LocalListener {
    /// Create the pipe for `addr` ([`pipe_name`]), open to this user and
    /// SYSTEM only; fails when another program holds the name.
    pub fn bind(addr: impl AsRef<Path>) -> io::Result<LocalListener> {
        Self::listen(addr.as_ref(), false)
    }

    /// Opt in to authenticated local readers when running as LocalSystem.
    /// Callers must enforce `LocalStream::read_only` on every request.
    #[doc(hidden)]
    pub fn bind_daemon(addr: impl AsRef<Path>) -> io::Result<LocalListener> {
        Self::listen(addr.as_ref(), super::my_sid().as_deref() == Some("S-1-5-18"))
    }

    fn listen(addr: &Path, shared: bool) -> io::Result<LocalListener> {
        let name = pipe_name(&addr.to_string_lossy());
        let sd = Sd::for_listener(shared)?;
        let first = create_instance(&name, &sd, true)?;
        let (notify, poke) = tcp_pair()?;
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(event()?);
        let st = stop.clone();
        spawn("bedside pipe listen", move || serve(&name, &sd, first, tx, poke, st, shared))?;
        Ok(LocalListener { notify, queue: Mutex::new(rx), stop })
    }

    /// The next waiting connection (WouldBlock when none, if non-blocking).
    pub fn accept(&self) -> io::Result<(LocalStream, ())> {
        let mut b = [0u8; 1];
        if (&self.notify).read(&mut b)? == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe listener stopped"));
        }
        let q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.try_recv().map(|s| (s, ())).map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))
    }

    /// Switch non-blocking `accept` on or off.
    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        self.notify.set_nonblocking(nb)
    }
}

impl AsRawFd for LocalListener {
    fn as_raw_fd(&self) -> RawFd {
        self.notify.as_raw_fd()
    }
}

impl Drop for LocalListener {
    fn drop(&mut self) {
        // SAFETY: a valid event; the thread closes the pipe and ends.
        unsafe { SetEvent(self.stop.0) };
    }
}

fn serve(name: &str, sd: &Sd, mut cur: Handle, tx: mpsc::Sender<LocalStream>, poke: TcpStream, stop: Arc<Handle>, shared: bool) {
    let pending = Slots::default();
    let readers = Slots::default();
    let poke = Arc::new(poke);
    let Ok(ev) = event() else { return };
    loop {
        let mut ov = OVERLAPPED { Internal: 0, InternalHigh: 0, Offset: 0, OffsetHigh: 0, hEvent: ev.0 };
        // SAFETY: an overlapped pipe instance; ov outlives the operation
        // (waited for or cancelled and waited for below).
        let connected = if unsafe { ConnectNamedPipe(cur.0, &mut ov) } != 0 {
            true
        } else {
            match last_error() {
                ERROR_PIPE_CONNECTED => true,
                ERROR_IO_PENDING => {
                    let hs = [ev.0, stop.0];
                    let mut n = 0u32;
                    // SAFETY: two valid events.
                    if unsafe { WaitForMultipleObjects(2, hs.as_ptr(), 0, INFINITE) } != WAIT_OBJECT_0 {
                        // SAFETY: cancel, then wait for the cancellation.
                        unsafe {
                            CancelIoEx(cur.0, &mut ov);
                            GetOverlappedResult(cur.0, &mut ov, &mut n, 1);
                        }
                        return;
                    }
                    // SAFETY: completed.
                    unsafe { GetOverlappedResult(cur.0, &mut ov, &mut n, 1) != 0 }
                }
                _ => false,
            }
        };
        // the next instance first, so a client always finds one waiting
        let next = loop {
            if let Ok(h) = create_instance(name, sd, false) {
                break h;
            }
            let hs = [stop.0];
            // SAFETY: a valid event; retry in a second unless stopped.
            if unsafe { WaitForMultipleObjects(1, hs.as_ptr(), 0, 1000) } == WAIT_OBJECT_0 {
                return;
            }
        };
        let client = std::mem::replace(&mut cur, next);
        if !connected {
            continue; // dropped: closed
        }
        if shared {
            // A PID is only a best-effort pre-read quota key, never authority.
            let Some(slot) = pending.take(process_key(&client)) else { continue };
            let (tx, poke, stop, readers) = (tx.clone(), poke.clone(), stop.clone(), readers.clone());
            let _ = spawn("bedside pipe identify", move || {
                let _pending = slot;
                let Ok(ev) = event() else { return };
                let mut byte = 0;
                if !matches!(pipe_io(&client, &ev, &stop, true, &mut byte, 1, 3000), Ok(1)) {
                    return;
                }
                let Some((sid, admin)) = identify(&client) else { return };
                let endpoint = if admin {
                    Endpoint::Other
                } else {
                    let Some(slot) = readers.take(sid) else { return };
                    Endpoint::Reader(slot)
                };
                enqueue(client, endpoint, &[byte], &tx, &poke);
            });
        } else {
            enqueue(client, Endpoint::Other, &[], &tx, &poke);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_is_bounded_per_sid_and_releases_slots() {
        let slots = Slots::default();
        let mut held = Vec::new();
        for sid in ["a", "b", "c", "d"] {
            held.extend((0..8).map(|_| slots.take(sid.into()).unwrap()));
            assert!(slots.take(sid.into()).is_none());
        }
        assert!(slots.take("another".into()).is_none());
        held.clear();
        assert!(slots.take("a".into()).is_some());
    }

    #[test]
    fn low_integrity_cannot_open_system_pipe_acl() {
        let name = format!(r"\\.\pipe\bedside-low-{}", std::process::id());
        let sd = Sd::for_listener(true).unwrap();
        let _pipe = create_instance(&name, &sd, true).unwrap();
        assert_eq!(CLIENT_ACCESS & 4, 0, "FILE_CREATE_PIPE_INSTANCE");
        assert_low_denied(&name);
    }

    fn assert_low_denied(name: &str) {
        #[repr(C)]
        struct Label {
            sid: *mut std::ffi::c_void,
            attributes: u32,
        }
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn DuplicateTokenEx(token: HANDLE, access: u32, sa: *mut SECURITY_ATTRIBUTES, level: u32, kind: u32, out: *mut HANDLE) -> BOOL;
            fn SetTokenInformation(token: HANDLE, class: u32, info: *mut Label, len: u32) -> BOOL;
            fn SetThreadToken(thread: *mut HANDLE, token: HANDLE) -> BOOL;
        }
        let mut h = null_mut();
        let mut sid = [0u64; 16];
        let mut len = 128;
        let w = super::super::wide(name);
        // SAFETY: duplicate our own token for this thread, lower it to
        // WinLowLabelSid (66), and revert before inspecting the open result.
        unsafe {
            assert_ne!(OpenProcessToken(GetCurrentProcess(), 2, &mut h), 0); // TOKEN_DUPLICATE
            let process = Handle(h);
            assert_ne!(DuplicateTokenEx(process.0, 0x008c, null_mut(), 2, 2, &mut h), 0);
            let low = Handle(h);
            let mut label = Label { sid: sid.as_mut_ptr().cast(), attributes: 0x20 };
            assert_ne!(CreateWellKnownSid(66, null_mut(), label.sid, &mut len), 0);
            assert_ne!(SetTokenInformation(low.0, 25, &mut label, std::mem::size_of::<Label>() as u32 + len), 0);
            assert_ne!(SetThreadToken(null_mut(), low.0), 0);
            let opened = CreateFileW(w.as_ptr(), CLIENT_ACCESS, 0, null_mut(), OPEN_EXISTING, FILE_FLAG_OVERLAPPED, null_mut());
            let error = last_error();
            assert_ne!(RevertToSelf(), 0);
            assert_eq!(opened, INVALID_HANDLE_VALUE);
            assert_eq!(error, ERROR_ACCESS_DENIED);
        }
    }

    /// Run from a standard console with the system service installed.
    #[test]
    #[ignore = "needs a running LocalSystem service and a Medium non-admin token"]
    fn medium_reader_on_system_service() {
        use bedside_proto::{req, resp};
        let timeout = Some(Duration::from_secs(5));
        assert_low_denied(SYSTEM_PIPE);
        let pipe = LocalStream::connect(SYSTEM_PIPE).unwrap();
        let cn = crate::Conn::new(crate::transport::Stream::Local(pipe));
        let mut cn = crate::auth::handshake(cn, None, timeout).unwrap();
        let mut b = Vec::new();
        bedside_proto::empty_frame(&mut b, req::INFO);
        let info = cn.request(&b, resp::INFO, timeout).unwrap();
        assert!(!String::from_utf8_lossy(&info).contains("machine_id="));
        for ty in [req::RELOAD, req::SET_STORAGE, req::ADD_MARK, req::STORAGE, req::LISTENING, 255] {
            b.clear();
            if ty == req::LISTENING {
                bedside_proto::listening::request_frame(&mut b, &["PATH"]);
            } else {
                let at = bedside_proto::begin(&mut b, ty);
                if !matches!(ty, req::RELOAD | req::STORAGE) {
                    b.push(0xff); // never write config or marks, even on an old daemon
                }
                bedside_proto::end(&mut b, at);
            }
            assert!(matches!(cn.request(&b, resp::INFO, timeout), Err(crate::ConnError::Server(e)) if e.name() == "AdminRequired"), "{ty}");
        }
    }

    #[test]
    fn disconnect_releases_pipe_instances_past_the_client_limit() {
        let name = format!(r"\\.\pipe\bedside-cycle-{}", std::process::id());
        let listener = LocalListener::bind(&name).unwrap();
        let timeout = Some(Duration::from_secs(5));
        for _ in 0..128 {
            let mut c = LocalStream::connect(&name).unwrap();
            let (mut s, ()) = listener.accept().unwrap();
            assert!(!s.read_only());
            c.set_read_timeout(timeout).unwrap();
            s.set_read_timeout(timeout).unwrap();
            c.write_all(b"a").unwrap();
            let mut b = [0];
            s.read_exact(&mut b).unwrap();
            s.write_all(b"A").unwrap();
            c.read_exact(&mut b).unwrap();
            drop(c);
            assert_eq!(s.read(&mut b).unwrap(), 0);
        }
        drop(listener);
        let start = std::time::Instant::now();
        while LocalListener::bind(&name).is_err() {
            assert!(start.elapsed() < Duration::from_secs(7), "pipe instances still open");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn names() {
        assert_eq!(pipe_name(r"\\.\pipe\bedside-x"), r"\\.\pipe\bedside-x");
        assert_eq!(pipe_name(r"\\.\PIPE\Other"), r"\\.\PIPE\Other");
        assert_eq!(pipe_name(r"C:\Users\me\AppData\Local\bedside\sock"), r"\\.\pipe\bedside-C--Users-me-AppData-Local-bedside-sock");
        assert_eq!(pipe_name("/tmp/x/sock"), r"\\.\pipe\bedside--tmp-x-sock");
        assert!(default_name().starts_with(r"\\.\pipe\bedside-S-1-5-"));
    }

    /// What a connection costs (cargo test -- --ignored --nocapture
    /// connection_costs): its parts, and a whole connect, request, answer
    /// and close, in CPU (both ends are this process) and wall time.
    #[test]
    #[ignore]
    fn connection_costs() {
        use super::super::{mono_ns, process_cpu_ns};
        let n = 100u64;
        let time = |name: &str, f: &mut dyn FnMut()| {
            let (w0, c0) = (mono_ns(), process_cpu_ns());
            for _ in 0..n {
                f();
            }
            let (w, c) = (mono_ns() - w0, process_cpu_ns() - c0);
            eprintln!("{name:30} {:6} us CPU  {:6} us wall  per call", c / n / 1000, w / n / 1000);
        };
        time("tcp_pair", &mut || drop(tcp_pair().unwrap()));
        time("thread spawn+join", &mut || std::thread::Builder::new().stack_size(64 << 10).spawn(|| {}).unwrap().join().unwrap());
        time("event", &mut || drop(event().unwrap()));
        let sd = Sd::for_listener(false).unwrap();
        let name = format!(r"\\.\pipe\bedside-cost-{}", std::process::id());
        time("pipe instance", &mut || drop(create_instance(&name, &sd, true).unwrap()));
        let name = format!(r"\\.\pipe\bedside-cost2-{}", std::process::id());
        let l = LocalListener::bind(&name).unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..n {
                let (mut s, ()) = l.accept().unwrap();
                let mut req = [0u8; 4];
                s.read_exact(&mut req).unwrap();
                s.write_all(&[7u8; 2000]).unwrap();
            }
        });
        time("connect+request+answer+close", &mut || {
            let mut c = LocalStream::connect(&name).unwrap();
            c.write_all(b"ping").unwrap();
            let mut got = [0u8; 2000];
            c.read_exact(&mut got).unwrap();
        });
        server.join().unwrap();
        let (mut a, mut b) = LocalStream::pair().unwrap();
        let name3 = format!(r"\\.\pipe\bedside-cost3-{}", std::process::id());
        let l = LocalListener::bind(&name3).unwrap();
        let mut c = LocalStream::connect(&name3).unwrap();
        let (mut s, ()) = l.accept().unwrap();
        let mut buf = [0u8; 2000];
        time("round trip, socket pair", &mut || {
            a.write_all(&buf[..100]).unwrap();
            b.read_exact(&mut buf[..100]).unwrap();
        });
        time("round trip through the pipe", &mut || {
            c.write_all(&buf[..100]).unwrap();
            s.read_exact(&mut buf[..100]).unwrap();
            s.write_all(&[1u8; 2000]).unwrap();
            c.read_exact(&mut buf).unwrap();
        });
        let big = vec![3u8; 4 << 20];
        let (w0, c0) = (mono_ns(), process_cpu_ns());
        let t = std::thread::spawn(move || {
            s.write_all(&big).unwrap();
            s
        });
        let mut got = vec![0u8; 4 << 20];
        c.read_exact(&mut got).unwrap();
        let _s = t.join().unwrap();
        eprintln!("{:30} {:6} us CPU  {:6} us wall", "4 MiB through the pipe", (process_cpu_ns() - c0) / 1000, (mono_ns() - w0) / 1000);
    }

    /// Requests and a large answer through the pipe, an answer that is
    /// still read in full after the server closed, end of stream both
    /// ways, a second listener on the name refused, and the name free
    /// again once the listener is dropped.
    #[test]
    fn listener_and_client_over_a_pipe() {
        let name = format!(r"\\.\pipe\bedside-test-{}-{}", std::process::id(), super::super::mono_ns());
        let l = LocalListener::bind(&name).unwrap();
        assert_eq!(LocalListener::bind(&name).err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let want = big.clone();
        let client = std::thread::spawn(move || {
            let mut c = LocalStream::connect(&name).unwrap();
            c.write_all(b"ping").unwrap();
            let mut got = Vec::new();
            c.read_to_end(&mut got).unwrap();
            (got, name)
        });
        let (mut s, ()) = l.accept().unwrap();
        let mut req = [0u8; 4];
        s.read_exact(&mut req).unwrap();
        assert_eq!(&req, b"ping");
        s.write_all(&big).unwrap();
        s.shutdown(Shutdown::Write).unwrap();
        // the client's end of stream reaches us once it has read all
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
        let (got, name) = client.join().unwrap();
        assert!(got == want, "{} of {} bytes", got.len(), want.len());
        drop(l);
        std::thread::sleep(Duration::from_millis(200));
        assert!(LocalListener::bind(&name).is_ok(), "the name is free again");
        assert!(LocalStream::connect(r"\\.\pipe\bedside-nobody-here").is_err());
    }
}
