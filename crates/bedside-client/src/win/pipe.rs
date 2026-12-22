//! The local connection between the daemon and its clients (the CLI and the
//! TUI) as a named pipe, `\\.\pipe\bedside-<user SID>`, the way a Windows
//! service and its tools talk:
//!
//! - only this user (and SYSTEM) may open the pipe, and never from another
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
const SYSTEM_PIPE: &str = r"\\.\pipe\bedside-system";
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
fn pipe_io(pipe: &Handle, ev: &Handle, stop: &Handle, read: bool, buf: *mut u8, len: usize) -> io::Result<usize> {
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
        if unsafe { WaitForMultipleObjects(2, hs.as_ptr(), 0, INFINITE) } != WAIT_OBJECT_0 {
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
fn bridge(pipe: Handle, sock: TcpStream) -> io::Result<()> {
    let pipe = Arc::new(pipe);
    let stop = Arc::new(event()?);
    let up = sock.try_clone()?;
    sock.set_read_timeout(Some(IDLE_CHECK))?;
    let (pipe2, stop2) = (pipe.clone(), stop.clone());
    // pipe -> socket
    spawn("bedside pipe in", move || {
        if let Ok(ev) = event() {
            let mut buf = vec![0u8; BUF];
            while let Ok(n) = pipe_io(&pipe2, &ev, &stop2, true, buf.as_mut_ptr(), buf.len()) {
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
    spawn("bedside pipe out", move || {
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
                    match pipe_io(&pipe, &ev, &stop, false, buf[off..].as_mut_ptr(), n - off) {
                        Ok(k) if k > 0 => off += k,
                        _ => break 'copy,
                    }
                }
            }
        }
        // SAFETY: a valid event; stops the other direction.
        unsafe { SetEvent(stop.0) };
        let _ = sock.shutdown(Shutdown::Both);
    })?;
    Ok(())
}

/// A connection to the daemon (or a connected pair): a loopback socket, so
/// the poll loops can wait on it; its far side is bridged to the pipe.
pub struct LocalStream(TcpStream);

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
                    GENERIC_READ | GENERIC_WRITE,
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
        bridge(h, b)?;
        Ok(LocalStream(a))
    }

    /// Connect to the daemon's pipe for `addr` ([`pipe_name`]), after
    /// checking that it belongs to this user (or to Administrators or
    /// SYSTEM). When `addr` is the default per-user pipe and no per-user
    /// daemon is listening, falls back to `\\.\pipe\bedside-system` if a
    /// `--system` Windows Service is running and accessible to this token.
    pub fn connect(addr: impl AsRef<Path>) -> io::Result<LocalStream> {
        let name = pipe_name(&addr.as_ref().to_string_lossy());
        match Self::connect_exact(&name) {
            Ok(s) => Ok(s),
            Err(e)
                if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32)
                    && name.eq_ignore_ascii_case(&default_name())
                    && !name.eq_ignore_ascii_case(SYSTEM_PIPE) =>
            {
                Self::connect_exact(SYSTEM_PIPE).or(Err(e))
            }
            Err(e) => Err(e),
        }
    }

    /// A connected pair (loopback sockets).
    pub fn pair() -> io::Result<(LocalStream, LocalStream)> {
        let (a, b) = tcp_pair()?;
        Ok((LocalStream(a), LocalStream(b)))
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
        self.0.try_clone().map(LocalStream)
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
        Some(s) if me.as_deref() == Some(s.as_str()) || s == "S-1-5-32-544" || s == "S-1-5-18" => Ok(()),
        other => Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{name} belongs to another user ({})", other.unwrap_or_default()))),
    }
}

/// A security descriptor that lets this user and SYSTEM in, nobody else.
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
    fn owner_only() -> io::Result<Sd> {
        let sid = super::my_sid().ok_or_else(|| io::Error::other("cannot read this user's SID"))?;
        let sddl = super::wide(if sid == "S-1-5-18" {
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
        let name = pipe_name(&addr.as_ref().to_string_lossy());
        let sd = Sd::owner_only()?;
        let first = create_instance(&name, &sd, true)?;
        let (notify, poke) = tcp_pair()?;
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(event()?);
        let st = stop.clone();
        spawn("bedside pipe listen", move || serve(&name, &sd, first, &tx, &poke, &st))?;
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

fn serve(name: &str, sd: &Sd, mut cur: Handle, tx: &mpsc::Sender<LocalStream>, poke: &TcpStream, stop: &Handle) {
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
        let Ok((a, b)) = tcp_pair() else { continue };
        if bridge(client, b).is_err() {
            continue;
        }
        if tx.send(LocalStream(a)).is_err() || (&*poke).write_all(&[1]).is_err() {
            return; // the listener is gone
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let sd = Sd::owner_only().unwrap();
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
