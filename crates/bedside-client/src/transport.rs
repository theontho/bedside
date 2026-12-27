//! The byte streams under a [`Conn`](crate::Conn): the daemon's local
//! socket (Unix) or named pipe (Windows), TCP, and a child process's
//! standard input and output; and waiting for them to turn readable.
//!
//! On Unix the local connection is a Unix socket ([`LocalStream`] is
//! `std::os::unix::net::UnixStream`) and [`poll`] is poll(2). On Windows it
//! is a named pipe, `\\.\pipe\bedside-<user SID>`, that only this user can
//! open; it is bridged to a loopback socket so that [`poll`] (WSAPoll)
//! waits on sockets only, and a client checks that the pipe belongs to its
//! own user (or to Administrators or SYSTEM) before it sends anything.
use crate::addr::Addr;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
pub use libc::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT};
#[cfg(unix)]
pub use std::os::fd::{AsRawFd, RawFd};
/// The daemon's end of the local socket: for bedside itself, no stable API.
#[cfg(unix)]
#[doc(hidden)]
pub use std::os::unix::net::UnixListener as LocalListener;
#[cfg(unix)]
pub use std::os::unix::net::UnixStream as LocalStream;

/// One entry for [`poll`]: a descriptor, the events to wait for, the
/// events that happened. (Laid out as the system's `pollfd`.)
#[cfg(unix)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PollFd {
    /// the descriptor (negative: skipped)
    pub fd: RawFd,
    /// what to wait for: [`POLLIN`], [`POLLOUT`]
    pub events: i16,
    /// what happened
    pub revents: i16,
}

// `poll` hands a slice of these to poll(2)
#[cfg(unix)]
const _: () = {
    use std::mem::{align_of, offset_of, size_of};
    assert!(size_of::<PollFd>() == size_of::<libc::pollfd>() && align_of::<PollFd>() == align_of::<libc::pollfd>());
    assert!(offset_of!(PollFd, fd) == offset_of!(libc::pollfd, fd));
    assert!(offset_of!(PollFd, events) == offset_of!(libc::pollfd, events));
    assert!(offset_of!(PollFd, revents) == offset_of!(libc::pollfd, revents));
};

#[cfg(windows)]
pub use crate::win::net::{AsRawFd, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, PollFd, RawFd};
#[cfg(windows)]
pub use crate::win::pipe::{LocalStream, default_name, pipe_name};
/// For bedside itself, no stable API.
#[cfg(windows)]
#[doc(hidden)]
pub use crate::win::{net::tcp_pair, pipe::LocalListener};

pub use crate::addr::is_socket_path;

/// The local socket a daemon started with default settings listens on:
/// `$XDG_RUNTIME_DIR/bedside.sock`, else `bedside/sock` under
/// `$XDG_STATE_HOME`, else `~/.local/state/bedside/sock` (with `/tmp` for
/// `~` when `HOME` is not set, as the daemon does). A daemon started
/// with `--socket`, `--data` or a `data_dir` in its config listens
/// elsewhere: `bedside status` shows where. (Windows: `default_name()`.)
#[cfg(unix)]
pub fn default_path() -> std::path::PathBuf {
    default_path_with(&crate::auth::home(), crate::auth::getenv)
}

#[cfg(unix)]
fn default_path_with(home: &str, env: impl Fn(&str) -> Option<String>) -> std::path::PathBuf {
    let env = |k| env(k).filter(|s| !s.is_empty());
    if let Some(x) = env("XDG_RUNTIME_DIR") {
        return format!("{x}/bedside.sock").into();
    }
    let state = env("XDG_STATE_HOME").unwrap_or_else(|| format!("{home}/.local/state"));
    format!("{state}/bedside/sock").into()
}

/// A timeout as poll(2) takes it: -1 for None (forever), else milliseconds,
/// rounded up so that a wait under a millisecond still waits.
pub(crate) fn poll_ms(timeout: Option<Duration>) -> i32 {
    match timeout {
        None => -1,
        Some(d) if d.is_zero() => 0,
        Some(d) => {
            let ms = d.as_millis() + u128::from(d.subsec_nanos() % 1_000_000 != 0);
            ms.clamp(1, i32::MAX as u128) as i32
        }
    }
}

/// A pollfd waiting for `events` on `fd` (a negative fd is skipped).
pub fn pollfd(fd: RawFd, events: i16) -> PollFd {
    PollFd { fd, events, revents: 0 }
}

/// poll(2) / WSAPoll over `fds`, for up to `timeout` (None: until one is
/// ready); the number ready, or < 0 on error.
pub fn poll(fds: &mut [PollFd], timeout: Option<Duration>) -> i32 {
    let ms = poll_ms(timeout);
    #[cfg(unix)]
    // SAFETY: fds is a valid, initialized slice of entries laid out as pollfd
    // (checked where PollFd is defined).
    return unsafe { libc::poll(fds.as_mut_ptr().cast::<libc::pollfd>(), fds.len() as libc::nfds_t, ms) };
    #[cfg(windows)]
    return crate::win::net::poll(fds, ms);
}

/// Wait until `fd` is readable or `timeout` passes (None: no limit).
/// Returns Ok(false) on timeout.
pub fn wait_readable(fd: RawFd, timeout: Option<Duration>) -> io::Result<bool> {
    let deadline = timeout.and_then(|t| std::time::Instant::now().checked_add(t));
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
        let mut pfd = [pollfd(fd, POLLIN)];
        let r = poll(&mut pfd, left);
        if r >= 0 {
            return Ok(r > 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return Ok(false);
        }
    }
}

/// A connected stream to a daemon (or, in the daemon, from a client).
#[non_exhaustive]
pub enum Stream {
    /// the daemon's local socket or pipe: no token needed
    Local(LocalStream),
    /// TCP: the daemon may require a token ([`crate::auth`])
    Tcp(TcpStream),
    /// a child process's standard input and output, such as
    /// `ssh HOST bedside connect --stdio` ([`ChildStream::spawn`])
    Child(ChildStream),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Local(s) => s.read(buf),
            Stream::Tcp(s) => s.read(buf),
            Stream::Child(s) => s.sock.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Local(s) => s.write(buf),
            Stream::Tcp(s) => s.write(buf),
            Stream::Child(s) => s.sock.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRawFd for Stream {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Stream::Local(s) => s.as_raw_fd(),
            Stream::Tcp(s) => s.as_raw_fd(),
            Stream::Child(s) => s.sock.as_raw_fd(),
        }
    }
}

impl Stream {
    /// Whether it is TCP (the only transport that may need a token).
    pub fn is_tcp(&self) -> bool {
        matches!(self, Stream::Tcp(_))
    }

    fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        match self {
            Stream::Local(s) => s.shutdown(how),
            Stream::Tcp(s) => s.shutdown(how),
            Stream::Child(s) => s.sock.shutdown(how),
        }
    }

    /// Half-close: no more output (the peer reads EOF after what was sent).
    pub fn shutdown_write(&self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }

    /// Close both directions: a read blocked on it, in any thread, returns
    /// (end of stream), and so does a poll on it.
    pub fn shutdown_both(&self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Both)
    }

    /// How long a write may wait for room (None: no limit); then it fails
    /// with `WouldBlock` or `TimedOut`.
    pub fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        // zero is refused by the system calls
        let d = d.map(|d| d.max(Duration::from_millis(1)));
        match self {
            Stream::Local(s) => s.set_write_timeout(d),
            Stream::Tcp(s) => s.set_write_timeout(d),
            Stream::Child(s) => s.sock.set_write_timeout(d),
        }
    }

    /// Switch non-blocking mode on or off.
    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        match self {
            Stream::Local(s) => s.set_nonblocking(nb),
            Stream::Tcp(s) => s.set_nonblocking(nb),
            Stream::Child(s) => s.sock.set_nonblocking(nb),
        }
    }

    /// A second handle on the same connection (for a reader and a writer).
    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(match self {
            Stream::Local(s) => Stream::Local(s.try_clone()?),
            Stream::Tcp(s) => Stream::Tcp(s.try_clone()?),
            Stream::Child(s) => Stream::Child(ChildStream { sock: s.sock.try_clone()?, child: s.child.clone() }),
        })
    }
}

/// The socket a [`ChildStream`] reads and writes: a Unix socket pair whose
/// other end is the child's stdin and stdout, or on Windows a loopback
/// socket pair bridged to the child's pipes.
#[cfg(unix)]
type ChildSock = LocalStream;
#[cfg(windows)]
type ChildSock = TcpStream;

/// A child process that carries the protocol on its standard input and
/// output, such as `ssh HOST bedside connect --stdio`: what is written to
/// the stream goes to its stdin, what it prints to stdout is read.
///
/// The stream is a socket, so [`poll`] waits on it as on any other. On
/// Unix the child's stdin and stdout are one end of a socket pair; on
/// Windows they are pipes, copied to and from a loopback socket by two
/// threads. Its stderr is left as the [`Command`] has it (by default the
/// parent's, where ssh asks for passwords and reports errors).
///
/// When the last handle on it ([`Stream::try_clone`] makes more) is
/// dropped, the child's stdin closes; a child that has not ended a quarter
/// of a second later is killed. Either way it is reaped.
pub struct ChildStream {
    // before `child`: dropped first, so the child sees the end of its input
    sock: ChildSock,
    child: Arc<ChildGuard>,
}

struct ChildGuard(Mutex<Child>);

/// How long a child gets to end by itself once its stdin closed.
#[cfg(not(test))]
const CHILD_GRACE: Duration = Duration::from_millis(250);
#[cfg(test)]
const CHILD_GRACE: Duration = Duration::from_millis(25);

#[cfg(not(test))]
const CHILD_GRACE_POLL: Duration = Duration::from_millis(5);
#[cfg(test)]
const CHILD_GRACE_POLL: Duration = Duration::from_millis(2);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let c = self.0.get_mut().unwrap_or_else(|e| e.into_inner());
        let until = std::time::Instant::now() + CHILD_GRACE;
        while let Ok(None) = c.try_wait() {
            if std::time::Instant::now() >= until {
                let _ = c.kill();
                break;
            }
            std::thread::sleep(CHILD_GRACE_POLL);
        }
        let _ = c.wait();
    }
}

impl ChildStream {
    /// Start `cmd` with its stdin and stdout connected to the stream.
    #[cfg(unix)]
    pub fn spawn(mut cmd: Command) -> io::Result<ChildStream> {
        use std::os::fd::OwnedFd;
        let (sock, theirs) = LocalStream::pair()?;
        let theirs2 = theirs.try_clone()?;
        cmd.stdin(Stdio::from(OwnedFd::from(theirs))).stdout(Stdio::from(OwnedFd::from(theirs2)));
        let child = cmd.spawn()?;
        // the Command holds our copies of the child's end: close them, or
        // the child would never see the end of its input
        drop(cmd);
        Ok(ChildStream { sock, child: Arc::new(ChildGuard(Mutex::new(child))) })
    }

    /// Start `cmd` with its stdin and stdout connected to the stream.
    #[cfg(windows)]
    pub fn spawn(mut cmd: Command) -> io::Result<ChildStream> {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd.spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take());
        // from here on an error kills and reaps the child
        let child = Arc::new(ChildGuard(Mutex::new(child)));
        let (Some(mut stdin), Some(mut stdout)) = pipes else { return Err(io::Error::other("no pipes to the child")) };
        let (sock, theirs) = tcp_pair()?;
        let (mut up, down) = (theirs.try_clone()?, theirs);
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| std::thread::Builder::new().name(name.into()).stack_size(64 << 10).spawn(f).map(|_| ());
        // child -> us
        spawn(
            "bedside child out",
            Box::new(move || {
                let _ = io::copy(&mut stdout, &mut up);
                let _ = up.shutdown(std::net::Shutdown::Write);
            }),
        )?;
        // us -> child; the end of our output closes its stdin
        spawn(
            "bedside child in",
            Box::new(move || {
                let _ = io::copy(&mut &down, &mut stdin);
                drop(stdin);
                let _ = down.shutdown(std::net::Shutdown::Read);
            }),
        )?;
        Ok(ChildStream { sock, child })
    }

    /// The child's process id.
    pub fn id(&self) -> u32 {
        self.child.0.lock().unwrap_or_else(|e| e.into_inner()).id()
    }

    /// The child's exit status, if it has ended.
    pub fn try_wait(&self) -> io::Result<Option<std::process::ExitStatus>> {
        self.child.0.lock().unwrap_or_else(|e| e.into_inner()).try_wait()
    }
}

/// Connect to `addr`: the local socket or pipe, or TCP (needs the `remote`
/// feature; each resolved address gets 3 s to connect). Resolving the
/// host's name has no time limit here: [`connect_timeout`] has one.
pub fn connect(addr: &Addr) -> io::Result<Stream> {
    connect_timeout(addr, None)
}

/// [`connect`], with `timeout` (None: none) bounding the lookup of a TCP
/// host's name and each address's connect (at most 3 s each, as
/// [`connect`]). A resolver that does not answer in time is a `TimedOut`
/// error; its lookup goes on in a thread of its own until the system gives
/// up. The local socket or pipe is not affected.
pub fn connect_timeout(addr: &Addr, timeout: Option<Duration>) -> io::Result<Stream> {
    match addr {
        Addr::Local(p) => LocalStream::connect(p).map(Stream::Local),
        Addr::Tcp(host, port) => {
            if !cfg!(feature = "remote") {
                return Err(io::Error::new(io::ErrorKind::Unsupported, crate::NO_NET));
            }
            let per = timeout.map_or(TCP_CONNECT, |t| t.min(TCP_CONNECT)).max(Duration::from_millis(1));
            let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
            for sa in resolve(host, *port, timeout)? {
                match TcpStream::connect_timeout(&sa, per) {
                    Ok(s) => {
                        let _ = s.set_nodelay(true);
                        return Ok(Stream::Tcp(s));
                    }
                    Err(e) => last = e,
                }
            }
            Err(last)
        }
    }
}

/// How long one resolved address gets to accept a TCP connection.
const TCP_CONNECT: Duration = Duration::from_secs(3);

/// The addresses of `host`, waiting at most `timeout` for the resolver (an
/// IP address needs none).
fn resolve(host: &str, port: u16, timeout: Option<Duration>) -> io::Result<Vec<std::net::SocketAddr>> {
    resolve_with(host, port, timeout, |h, p| (h, p).to_socket_addrs().map(Iterator::collect))
}

fn resolve_with<F>(host: &str, port: u16, timeout: Option<Duration>, lookup: F) -> io::Result<Vec<std::net::SocketAddr>>
where
    F: FnOnce(&str, u16) -> io::Result<Vec<std::net::SocketAddr>> + Send + 'static,
{
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![(ip, port).into()]);
    }
    let Some(t) = timeout else { return lookup(host, port) };
    let (tx, rx) = std::sync::mpsc::channel();
    let h = host.to_string();
    std::thread::Builder::new().name("bedside resolve".into()).stack_size(256 << 10).spawn(move || {
        let _ = tx.send(lookup(&h, port));
    })?;
    match rx.recv_timeout(t) {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, format!("lookup of {host} took over {t:?}"))),
    }
}

/// The command that reaches `host`'s daemon over SSH, for
/// [`Client::over_command`](crate::Client::over_command): `ssh -o
/// BatchMode=yes -- HOST sh -c '...'` running `bedside connect --stdio` with
/// `~/.local/bin`, `/usr/local/bin` and `/opt/homebrew/bin` on its `PATH`.
///
/// A command over SSH runs in a non-interactive shell, which does not read
/// the profile that puts `~/.local/bin` (where bedside's `install.sh`, and
/// INSTALL.md, put it) on the `PATH`, so a plain
/// `ssh HOST bedside connect --stdio` exits with 127 there. BatchMode makes
/// ssh fail (255) rather than ask for a password on the terminal. The other
/// options are those of [`ssh_command_with`], with 10 seconds to connect.
///
/// Err (`InvalidInput`) for a host that is empty or holds control
/// characters.
///
/// This builds a POSIX-shell command (Linux, macOS, BSD). For Windows
/// OpenSSH remotes (`cmd.exe` or PowerShell), use [`ssh_command_for`],
/// [`ssh_command_with`], or [`Client::over_ssh`](crate::Client::over_ssh)
/// (which falls back from POSIX to Windows `cmd.exe` and PowerShell
/// automatically).
///
/// ```no_run
/// # fn main() -> Result<(), bedside_client::ConnError> {
/// let c = bedside_client::Client::over_command(bedside_client::transport::ssh_command("nas")?)?;
/// # Ok(())
/// # }
/// ```
pub fn ssh_command(host: &str) -> io::Result<Command> {
    ssh_command_for(host, SshShell::Posix)
}

/// The command that reaches `host`'s daemon over SSH using a specific remote
/// login shell ([`SshShell`]); otherwise as [`ssh_command`].
///
/// ```no_run
/// use bedside_client::transport::{SshShell, ssh_command_for};
///
/// # fn main() -> Result<(), bedside_client::ConnError> {
/// let c = bedside_client::Client::over_command(ssh_command_for("winbox", SshShell::Cmd)?)?;
/// # Ok(())
/// # }
/// ```
pub fn ssh_command_for(host: &str, shell: SshShell) -> io::Result<Command> {
    ssh_command_with(host, shell, &SshOptions::new().connect_timeout(10))
}

/// The remote login shell an SSH target uses to run `bedside connect --stdio`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SshShell {
    /// A Unix POSIX shell (`sh`, `bash`, `zsh`, `fish`, `csh`): runs
    /// `sh -c '...'` with `~/.local/bin`, `/usr/local/bin` and
    /// `/opt/homebrew/bin` on `PATH`.
    #[default]
    Posix,
    /// Windows OpenSSH with `cmd.exe` as its default shell: prepends common
    /// Windows install directories (`%USERPROFILE%\.local\bin`,
    /// `%LOCALAPPDATA%\bedside\bin`, `%LOCALAPPDATA%\Programs\bedside`,
    /// `%USERPROFILE%\scoop\shims`, `%USERPROFILE%\.cargo\bin`) to `PATH`
    /// and runs `bedside.exe connect --stdio`, exiting 127 when not found.
    Cmd,
    /// Windows OpenSSH with PowerShell (`powershell.exe` or `pwsh.exe`) as
    /// its default shell: locates `bedside.exe` in common Windows install
    /// directories or `PATH` and spawns it via `System.Diagnostics.Process`
    /// with inherited raw standard handles (avoiding PowerShell's text
    /// pipeline), exiting 127 when not found.
    PowerShell,
}

impl SshShell {
    /// Shells tried in order when auto-detecting a remote host's shell.
    pub const ALL: [SshShell; 3] = [SshShell::Posix, SshShell::Cmd, SshShell::PowerShell];

    /// Canonical name (`"posix"`, `"cmd"`, `"powershell"`).
    pub fn as_str(self) -> &'static str {
        match self {
            SshShell::Posix => "posix",
            SshShell::Cmd => "cmd",
            SshShell::PowerShell => "powershell",
        }
    }

    /// The default remote command string for this shell.
    pub fn remote_command(self) -> &'static str {
        match self {
            SshShell::Posix => SSH_REMOTE,
            SshShell::Cmd => SSH_REMOTE_CMD,
            SshShell::PowerShell => SSH_REMOTE_POWERSHELL,
        }
    }
}

impl std::fmt::Display for SshShell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an [`SshShell`] from a string fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseSshShellError(String);

impl std::fmt::Display for ParseSshShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown SSH shell {:?}: expected \"posix\", \"cmd\", or \"powershell\"", self.0)
    }
}

impl std::error::Error for ParseSshShellError {}

impl std::str::FromStr for SshShell {
    type Err = ParseSshShellError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "posix" | "sh" | "unix" => Ok(SshShell::Posix),
            "cmd" | "cmd.exe" | "windows-cmd" => Ok(SshShell::Cmd),
            "powershell" | "powershell.exe" | "pwsh" | "ps" => Ok(SshShell::PowerShell),
            _ => Err(ParseSshShellError(s.to_string())),
        }
    }
}

/// Options for connecting to a host's daemon over SSH
/// ([`ssh_command_with`], [`Client::over_ssh_with`](crate::Client::over_ssh_with)).
/// Later versions may add fields: start from [`SshOptions::new`] and set
/// what differs, with the methods or the fields.
///
/// ```
/// use bedside_client::transport::{SshOptions, SshShell};
///
/// let o = SshOptions::new().shell(SshShell::Cmd).connect_timeout(10).arg("-p").arg("2222");
/// assert_eq!(o.extra_args, ["-p", "2222"]);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SshOptions {
    /// The remote login shell (`None`: try [`SshShell::Posix`], then
    /// [`SshShell::Cmd`], then [`SshShell::PowerShell`]).
    pub shell: Option<SshShell>,
    /// Explicit path or binary name for `bedside` / `bedside.exe` on the
    /// remote host (`None`: search standard install locations and `PATH`).
    pub binary: Option<String>,
    /// `ssh -o ConnectTimeout=SECS` (`None`: ssh's default).
    pub connect_timeout: Option<u32>,
    /// Extra arguments passed to `ssh` before `-- HOST REMOTE` (for example
    /// `["-i", "/path/to/key"]` or `["-p", "2222"]`).
    pub extra_args: Vec<String>,
    /// Redirect ssh's stderr to null (`Stdio::null()`), as a background
    /// daemon does so ssh messages do not flood its log.
    pub quiet_stderr: bool,
}

impl SshOptions {
    /// Every option at its default.
    pub fn new() -> SshOptions {
        SshOptions::default()
    }

    /// Set [`SshOptions::shell`].
    pub fn shell(mut self, shell: SshShell) -> SshOptions {
        self.shell = Some(shell);
        self
    }

    /// Set [`SshOptions::binary`].
    pub fn binary(mut self, binary: impl Into<String>) -> SshOptions {
        self.binary = Some(binary.into());
        self
    }

    /// Set [`SshOptions::connect_timeout`], in seconds.
    pub fn connect_timeout(mut self, secs: u32) -> SshOptions {
        self.connect_timeout = Some(secs);
        self
    }

    /// Add one to [`SshOptions::extra_args`].
    pub fn arg(mut self, arg: impl Into<String>) -> SshOptions {
        self.extra_args.push(arg.into());
        self
    }

    /// Set [`SshOptions::quiet_stderr`].
    pub fn quiet_stderr(mut self, quiet: bool) -> SshOptions {
        self.quiet_stderr = quiet;
        self
    }
}

/// What [`ssh_command`] runs on a Unix host (one argument: ssh hands it to
/// the remote user's shell, which runs `sh` with the quoted script).
pub const SSH_REMOTE: &str = "sh -c 'PATH=\"$HOME/.local/bin:$PATH:/usr/local/bin:/opt/homebrew/bin\"; exec bedside connect --stdio'";

/// Common Windows install directories prepended to `PATH` by
/// [`SSH_REMOTE_CMD`].
const WIN_CMD_SEARCH_PATH: &str =
    "%USERPROFILE%\\.local\\bin;%LOCALAPPDATA%\\bedside\\bin;%LOCALAPPDATA%\\Programs\\bedside;%USERPROFILE%\\scoop\\shims;%USERPROFILE%\\.cargo\\bin";

/// What [`ssh_command_for`] runs on a Windows OpenSSH host whose default
/// shell is `cmd.exe`: adds standard Windows install directories to `PATH`,
/// exits 127 if `bedside.exe` is not found, and otherwise runs
/// `bedside.exe connect --stdio` with inherited raw handles.
pub const SSH_REMOTE_CMD: &str = "set \"PATH=%USERPROFILE%\\.local\\bin;%LOCALAPPDATA%\\bedside\\bin;%LOCALAPPDATA%\\Programs\\bedside;%USERPROFILE%\\scoop\\shims;%USERPROFILE%\\.cargo\\bin;%PATH%\" & where /q bedside.exe & if errorlevel 1 (exit /b 127) else (bedside.exe connect --stdio)";

/// What [`ssh_command_for`] runs on a Windows OpenSSH host whose default
/// shell is PowerShell (`powershell.exe` or `pwsh.exe`): contains no double
/// quotes (avoiding Win32-OpenSSH quote mangling), searches standard Windows
/// install directories and `PATH` for `bedside.exe`, exits 127 if not found,
/// and spawns it via `System.Diagnostics.Process` with `UseShellExecute =
/// $false` so raw binary stdin/stdout handles are inherited directly without
/// PowerShell's text pipeline.
pub const SSH_REMOTE_POWERSHELL: &str = "$ErrorActionPreference='Stop';$p=@();if($env:USERPROFILE){$p+=(Join-Path $env:USERPROFILE '.local\\bin')};if($env:LOCALAPPDATA){$p+=(Join-Path $env:LOCALAPPDATA 'bedside\\bin'),(Join-Path $env:LOCALAPPDATA 'Programs\\bedside')};if($env:USERPROFILE){$p+=(Join-Path $env:USERPROFILE 'scoop\\shims'),(Join-Path $env:USERPROFILE '.cargo\\bin')};if($env:PATH){$p+=$env:PATH -split ';'};$e=$null;foreach($d in $p){if($d){$d=$d.Trim().Trim([char]34);if($d){$c=Join-Path $d 'bedside.exe' -ErrorAction SilentlyContinue;if($c -and (Test-Path -LiteralPath $c -PathType Leaf -ErrorAction SilentlyContinue)){$e=$c;break}}}};if(-not $e){[Console]::Error.WriteLine('bedside.exe not found');exit 127};$si=New-Object System.Diagnostics.ProcessStartInfo $e,'connect --stdio';$si.UseShellExecute=$false;$pr=[System.Diagnostics.Process]::Start($si);$pr.WaitForExit();exit $pr.ExitCode";

/// Validate `host` for use as an SSH target argument.
fn validate_ssh_host(host: &str) -> io::Result<()> {
    if host.trim().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "SSH host must not be empty"));
    }
    if host.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "SSH host contains control characters"));
    }
    Ok(())
}

/// Validate a remote `bedside` binary path or name against shell-injection
/// characters for `shell` (`None`: must be safe for every [`SshShell`]).
pub fn validate_remote_binary(binary: &str, shell: Option<SshShell>) -> io::Result<()> {
    if binary.trim().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "remote binary path must not be empty"));
    }
    if binary.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "remote binary path contains control characters"));
    }
    let check_cmd = matches!(shell, None | Some(SshShell::Cmd));
    let check_ps = matches!(shell, None | Some(SshShell::PowerShell));
    if check_cmd && binary.contains(['"', '%', '!']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "remote binary path for Windows cmd.exe must not contain '\"', '%' or '!'"));
    }
    if check_ps && binary.contains('"') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "remote binary path for PowerShell must not contain '\"'"));
    }
    Ok(())
}

/// Single-quote `s` for POSIX `sh`, `bash`, `zsh`, `fish`, and `csh`:
/// neither `'` nor `\` ever appears inside a single-quoted segment, so
/// `fish`'s `\'` / `\\` single-quote escapes cannot alter parsing or split
/// the token.
fn quote_posix_single(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\'' => out.push_str("'\\''"),
            '\\' => out.push_str("'\\\\'"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

/// Single-quote `s` for PowerShell (`'` doubled; no double quotes).
fn quote_powershell_single(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Build the remote command string for `shell`, optionally running a custom
/// `binary` path or command name instead of the default `bedside` /
/// `bedside.exe`.
pub fn remote_command(shell: SshShell, binary: Option<&str>) -> io::Result<String> {
    let Some(bin) = binary else {
        return Ok(shell.remote_command().to_string());
    };
    validate_remote_binary(bin, Some(shell))?;
    let is_path = bin.contains(['/', '\\', ':']);
    Ok(match shell {
        SshShell::Posix => {
            let q = quote_posix_single(bin);
            if bin.contains('/') {
                // Prefix `./` for leading-dash relative paths instead of passing
                // `exec --`, because Debian/Ubuntu `dash` treats `--` as the
                // program name.
                format!(
                    "sh -c 'p=$1; case \"$p\" in -*) p=\"./$p\" ;; esac; command -v -- \"$p\" >/dev/null 2>&1 || exit 127; exec \"$p\" connect --stdio' _ {q}"
                )
            } else {
                format!(
                    "sh -c 'PATH=\"$HOME/.local/bin:$PATH:/usr/local/bin:/opt/homebrew/bin\"; p=$(command -v -- \"$1\" 2>/dev/null) || exit 127; case \"$p\" in -*) p=\"./$p\" ;; esac; exec \"$p\" connect --stdio' _ {q}"
                )
            }
        }
        SshShell::Cmd => {
            if is_path {
                format!("if not exist \"{bin}\" (exit /b 127) else (\"{bin}\" connect --stdio)")
            } else {
                format!("set \"PATH={WIN_CMD_SEARCH_PATH};%PATH%\" & where /q \"{bin}\" & if errorlevel 1 (exit /b 127) else (\"{bin}\" connect --stdio)")
            }
        }
        SshShell::PowerShell => {
            let q = quote_powershell_single(bin);
            if is_path {
                format!(
                    "$ErrorActionPreference='Stop';$e={q};if(-not (Test-Path -LiteralPath $e -PathType Leaf -ErrorAction SilentlyContinue)){{[Console]::Error.WriteLine('bedside.exe not found');exit 127}};$si=New-Object System.Diagnostics.ProcessStartInfo $e,'connect --stdio';$si.UseShellExecute=$false;$pr=[System.Diagnostics.Process]::Start($si);$pr.WaitForExit();exit $pr.ExitCode"
                )
            } else {
                format!(
                    "$ErrorActionPreference='Stop';$p=@();if($env:USERPROFILE){{$p+=(Join-Path $env:USERPROFILE '.local\\bin')}};if($env:LOCALAPPDATA){{$p+=(Join-Path $env:LOCALAPPDATA 'bedside\\bin'),(Join-Path $env:LOCALAPPDATA 'Programs\\bedside')}};if($env:USERPROFILE){{$p+=(Join-Path $env:USERPROFILE 'scoop\\shims'),(Join-Path $env:USERPROFILE '.cargo\\bin')}};if($env:PATH){{$p+=$env:PATH -split ';'}};$e=$null;foreach($d in $p){{if($d){{$d=$d.Trim().Trim([char]34);if($d){{$c=Join-Path $d {q} -ErrorAction SilentlyContinue;if($c -and (Test-Path -LiteralPath $c -PathType Leaf -ErrorAction SilentlyContinue)){{$e=$c;break}}}}}}}};if(-not $e){{[Console]::Error.WriteLine('bedside.exe not found');exit 127}};$si=New-Object System.Diagnostics.ProcessStartInfo $e,'connect --stdio';$si.UseShellExecute=$false;$pr=[System.Diagnostics.Process]::Start($si);$pr.WaitForExit();exit $pr.ExitCode"
                )
            }
        }
    })
}

/// Build an `ssh` [`Command`] targeting `host` with `shell` and `opts`.
///
/// It sets `ControlMaster=no`, so that this ssh never becomes the master
/// of the user's shared connections, which would end with it (it still goes
/// through a master that is already there), and `ServerAliveInterval=15`
/// with `ServerAliveCountMax=3`, so that a peer that is gone ends it within
/// a minute. [`SshOptions::extra_args`] come before these and win.
pub fn ssh_command_with(host: &str, shell: SshShell, opts: &SshOptions) -> io::Result<Command> {
    validate_ssh_host(host)?;
    let remote = remote_command(shell, opts.binary.as_deref())?;
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes"]);
    if let Some(secs) = opts.connect_timeout {
        cmd.args(["-o", &format!("ConnectTimeout={secs}")]);
    }
    cmd.args(&opts.extra_args);
    // ssh takes the first value it is given of an option
    cmd.args(SSH_KEEP);
    // `--`: a host that starts with `-` is not taken for an option
    cmd.args(["--", host, &remote]);
    if opts.quiet_stderr {
        cmd.stderr(Stdio::null());
    }
    Ok(cmd)
}

/// Options of every ssh that [`ssh_command_with`] builds.
const SSH_KEEP: [&str; 6] = ["-o", "ControlMaster=no", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"];

#[cfg(test)]
mod tests {
    use super::*;

    /// `unix:` selects the local socket even for a bare relative path.
    #[cfg(unix)]
    #[test]
    fn unix_prefix_is_local() {
        let e = connect(&"unix:no-such-bedside-socket".parse().unwrap()).err().unwrap();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn timeouts_in_poll_terms() {
        assert_eq!(poll_ms(None), -1);
        assert_eq!(poll_ms(Some(Duration::ZERO)), 0);
        assert_eq!(poll_ms(Some(Duration::from_micros(10))), 1);
        assert_eq!(poll_ms(Some(Duration::from_millis(200))), 200);
        assert_eq!(poll_ms(Some(Duration::from_micros(200_500))), 201);
        assert_eq!(poll_ms(Some(Duration::from_secs(u64::MAX))), i32::MAX);
    }

    #[cfg(unix)]
    #[test]
    fn wait_readable_does_not_panic_on_max_duration() {
        let (a, mut b) = LocalStream::pair().unwrap();
        b.write_all(b"x").unwrap();
        assert!(wait_readable(a.as_raw_fd(), Some(Duration::MAX)).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn default_path_follows_xdg() {
        use std::path::PathBuf;
        let both = |k: &str| match k {
            "XDG_RUNTIME_DIR" => Some("/run/user/42".into()),
            "XDG_STATE_HOME" => Some("/st".into()),
            _ => None,
        };
        let state_only = |k: &str| (k == "XDG_STATE_HOME").then(|| "/st".into());
        let empty = |_: &str| Some(String::new());
        let none = |_: &str| None;
        assert_eq!(default_path_with("/home/u", both), PathBuf::from("/run/user/42/bedside.sock"));
        assert_eq!(default_path_with("/home/u", state_only), PathBuf::from("/st/bedside/sock"));
        assert_eq!(default_path_with("/home/u", empty), PathBuf::from("/home/u/.local/state/bedside/sock"));
        assert_eq!(default_path_with("/home/u", none), PathBuf::from("/home/u/.local/state/bedside/sock"));
    }

    #[test]
    fn resolve_with_and_without_a_deadline() {
        let ip = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
        // Literal IPs bypass the lookup closure completely.
        let a = resolve_with("127.0.0.1", 9, Some(Duration::ZERO), |_, _| panic!("IP must not invoke lookup")).unwrap();
        assert_eq!(a, [ip]);
        assert_eq!(resolve("::1", 9, None).unwrap().len(), 1);
        // A stalled lookup hits the deadline deterministically without DNS races.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let err = resolve_with("slow.example", 9, Some(Duration::from_millis(30)), move |_, _| {
            let _ = release_rx.recv();
            Ok(vec![ip])
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let _ = release_tx.send(());
        // A prompt lookup within the deadline returns its addresses.
        assert_eq!(resolve_with("fast.example", 9, Some(Duration::from_secs(1)), move |_, _| Ok(vec![ip])).unwrap(), [ip]);
        assert!(!resolve("localhost", 9, Some(Duration::from_secs(10))).unwrap().is_empty());
    }

    /// The remote script runs in sh: the PATH it sets and the command.
    #[cfg(unix)]
    #[test]
    fn ssh_remote_script_runs_in_sh() {
        let script = SSH_REMOTE.strip_prefix("sh -c '").and_then(|s| s.strip_suffix('\'')).unwrap();
        let out = Command::new("sh").args(["-c", &script.replace("exec bedside", "echo \"$PATH\" bedside")]).output().unwrap();
        let s = String::from_utf8(out.stdout).unwrap();
        assert!(s.contains("/.local/bin:") && s.ends_with("/opt/homebrew/bin bedside connect --stdio\n"), "{s}");
        let c = ssh_command("nas").unwrap();
        assert_eq!(c.get_args().collect::<Vec<_>>(), short_args("nas", SSH_REMOTE));
    }

    /// What `ssh_command` and `ssh_command_for` pass to ssh.
    fn short_args<'a>(host: &'a str, remote: &'a str) -> Vec<&'a str> {
        let mut v = vec!["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"];
        v.extend(SSH_KEEP);
        v.extend(["--", host, remote]);
        v
    }

    #[test]
    fn ssh_shell_parses_and_displays() {
        for (raw, want) in [
            ("posix", SshShell::Posix),
            ("POSIX", SshShell::Posix),
            ("sh", SshShell::Posix),
            ("unix", SshShell::Posix),
            ("cmd", SshShell::Cmd),
            ("cmd.exe", SshShell::Cmd),
            ("windows-cmd", SshShell::Cmd),
            ("powershell", SshShell::PowerShell),
            ("PowerShell.exe", SshShell::PowerShell),
            ("pwsh", SshShell::PowerShell),
            ("ps", SshShell::PowerShell),
        ] {
            assert_eq!(raw.parse::<SshShell>().unwrap(), want, "{raw}");
        }
        assert!("fish".parse::<SshShell>().is_err());
        assert!("".parse::<SshShell>().is_err());
        assert_eq!(SshShell::Posix.to_string(), "posix");
        assert_eq!(SshShell::Cmd.to_string(), "cmd");
        assert_eq!(SshShell::PowerShell.to_string(), "powershell");
        assert_eq!(SshShell::ALL, [SshShell::Posix, SshShell::Cmd, SshShell::PowerShell]);
    }

    #[test]
    fn windows_ssh_remote_commands_cover_standard_paths_and_avoid_shell_pitfalls() {
        // cmd.exe remote command checks common Windows install dirs, exits 127 when missing,
        // and runs bedside.exe connect --stdio
        for dir in [
            "%USERPROFILE%\\.local\\bin",
            "%LOCALAPPDATA%\\bedside\\bin",
            "%LOCALAPPDATA%\\Programs\\bedside",
            "%USERPROFILE%\\scoop\\shims",
            "%USERPROFILE%\\.cargo\\bin",
        ] {
            assert!(SSH_REMOTE_CMD.contains(dir), "missing {dir} in {SSH_REMOTE_CMD}");
        }
        assert!(SSH_REMOTE_CMD.contains("where /q bedside.exe"));
        assert!(SSH_REMOTE_CMD.contains("exit /b 127"));
        assert!(SSH_REMOTE_CMD.contains("bedside.exe connect --stdio"));
        assert!(!SSH_REMOTE_CMD.contains('\''), "cmd.exe treats single quotes literally");

        // PowerShell remote command has ZERO double quotes (Win32-OpenSSH quote mangling),
        // checks common Windows install dirs, exits 127 when missing, and spawns via
        // ProcessStartInfo with UseShellExecute=$false to keep binary stdio intact
        assert!(!SSH_REMOTE_POWERSHELL.contains('"'), "PowerShell SSH command must avoid double quotes");
        for dir in [".local\\bin", "bedside\\bin", "Programs\\bedside", "scoop\\shims", ".cargo\\bin"] {
            assert!(SSH_REMOTE_POWERSHELL.contains(dir), "missing {dir} in {SSH_REMOTE_POWERSHELL}");
        }
        assert!(SSH_REMOTE_POWERSHELL.contains("UseShellExecute=$false"));
        assert!(SSH_REMOTE_POWERSHELL.contains("'connect --stdio'"));
        assert!(SSH_REMOTE_POWERSHELL.contains("exit 127"));
        assert!(SSH_REMOTE_POWERSHELL.contains("exit $pr.ExitCode"));

        // ssh_command_for picks the shell's remote command
        let args = |sh| ssh_command_for("winbox", sh).unwrap().get_args().map(|a| a.to_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(args(SshShell::Cmd), short_args("winbox", SSH_REMOTE_CMD));
        assert_eq!(args(SshShell::PowerShell), short_args("winbox", SSH_REMOTE_POWERSHELL));
    }

    #[test]
    fn remote_command_quoting_and_injection_rejection() {
        // Default (None) returns the static constants
        assert_eq!(remote_command(SshShell::Posix, None).unwrap(), SSH_REMOTE);
        assert_eq!(remote_command(SshShell::Cmd, None).unwrap(), SSH_REMOTE_CMD);
        assert_eq!(remote_command(SshShell::PowerShell, None).unwrap(), SSH_REMOTE_POWERSHELL);

        // Windows cmd.exe: spaces & parentheses are safe inside double quotes
        let cmd_path = remote_command(SshShell::Cmd, Some(r"C:\Program Files (x86)\Bedside\bedside.exe")).unwrap();
        assert_eq!(
            cmd_path,
            r#"if not exist "C:\Program Files (x86)\Bedside\bedside.exe" (exit /b 127) else ("C:\Program Files (x86)\Bedside\bedside.exe" connect --stdio)"#
        );
        // Bare binary name for cmd.exe still searches Windows dirs + PATH
        let cmd_bare = remote_command(SshShell::Cmd, Some("my-bedside.exe")).unwrap();
        assert!(cmd_bare.contains("where /q \"my-bedside.exe\""));
        assert!(cmd_bare.contains("\"my-bedside.exe\" connect --stdio"));

        // PowerShell: single quotes doubled, zero double quotes anywhere
        let ps_path = remote_command(SshShell::PowerShell, Some(r"C:\Users\O'Brien\Bedside\bedside.exe")).unwrap();
        assert!(!ps_path.contains('"'), "{ps_path}");
        assert!(ps_path.contains(r"$e='C:\Users\O''Brien\Bedside\bedside.exe'"), "{ps_path}");
        assert!(ps_path.contains("UseShellExecute=$false"), "{ps_path}");

        // PowerShell bare binary name searches standard dirs + PATH without double quotes
        let ps_bare = remote_command(SshShell::PowerShell, Some("my'bedside.exe")).unwrap();
        assert!(!ps_bare.contains('"'), "{ps_bare}");
        assert!(ps_bare.contains("Join-Path $d 'my''bedside.exe'"), "{ps_bare}");

        // POSIX custom binary with single quote and metacharacters; never emits `exec --` (breaks dash)
        let sh_path = remote_command(SshShell::Posix, Some("/opt/it's $HOME; $(id)/bedside")).unwrap();
        assert!(sh_path.contains("'/opt/it'\\''s $HOME; $(id)/bedside'"), "{sh_path}");
        assert!(!sh_path.contains("exec --"), "{sh_path}");
        let sh_name = remote_command(SshShell::Posix, Some("bedside-custom")).unwrap();
        assert!(!sh_name.contains("exec --"), "{sh_name}");

        // Reject unsafe / injection inputs
        for bad in ["", "   ", "bedside\nrm -rf /", "bedside\rid", "bedside\0x"] {
            for shell in SshShell::ALL {
                assert_eq!(remote_command(shell, Some(bad)).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{shell:?} {bad:?}");
            }
        }
        // cmd.exe rejects double quotes, % and !
        for bad in [r#"C:\a" & calc.exe"#, r"%COMSPEC%\bedside.exe", r"C:\!evil!\bedside.exe"] {
            assert_eq!(remote_command(SshShell::Cmd, Some(bad)).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad:?}");
            assert_eq!(validate_remote_binary(bad, None).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        // PowerShell rejects double quotes (Win32-OpenSSH quote mangling)
        assert_eq!(remote_command(SshShell::PowerShell, Some(r#"C:\a"\bedside.exe"#)).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // POSIX allows % and ! and " when explicitly targeting POSIX
        assert!(remote_command(SshShell::Posix, Some("/opt/100%!/bedside")).is_ok());

        // Regression (CRT-017): POSIX quoting must be safe under fish, where \' and \\
        // are escapes inside single quotes. Neither ' nor \ may appear inside any
        // single-quoted segment, and parsing with fish single-quote rules must round-trip.
        for tricky in ["/a\\';id;#", "/a\\", "/a\\\\b", "\\", "'", "\\'\\", "'\\'"] {
            let q = quote_posix_single(tricky);
            let mut decoded = String::new();
            let mut chars = q.chars().peekable();
            let mut in_sq = false;
            while let Some(c) = chars.next() {
                if in_sq {
                    assert_ne!(c, '\\', "backslash inside single quotes breaks fish: {q}");
                    if c == '\'' {
                        in_sq = false;
                    } else {
                        decoded.push(c);
                    }
                } else if c == '\'' {
                    in_sq = true;
                } else if c == '\\' {
                    decoded.push(chars.next().expect("dangling escape"));
                } else {
                    panic!("unquoted char {c:?} in {q}");
                }
            }
            assert!(!in_sq, "unclosed quote in {q}");
            assert_eq!(decoded, tricky, "q={q}");
        }
    }

    #[test]
    fn ssh_command_with_builds_safe_argv() {
        let opts = SshOptions {
            shell: Some(SshShell::PowerShell),
            binary: Some(r"C:\Tools\bedside.exe".into()),
            connect_timeout: Some(10),
            extra_args: vec!["-i".into(), "/keys/win".into(), "-p".into(), "2222".into()],
            quiet_stderr: true,
        };
        let cmd = ssh_command_with("-oProxyCommand=evil", SshShell::PowerShell, &opts).unwrap();
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(args[..8], ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-i", "/keys/win", "-p", "2222"]);
        // never the master of the user's shared connections, and a dead
        // peer is noticed
        assert_eq!(args[8..14], SSH_KEEP);
        assert_eq!(args[14], "--");
        // host starting with '-' comes strictly after '--'
        assert_eq!(args[15], "-oProxyCommand=evil");
        assert!(args[16].to_str().unwrap().contains(r"C:\Tools\bedside.exe"));

        // Invalid hosts rejected
        for bad in ["", "  ", "host\nProxyCommand=id", "host\0"] {
            assert_eq!(ssh_command_with(bad, SshShell::Posix, &SshOptions::default()).unwrap_err().kind(), io::ErrorKind::InvalidInput);
            assert_eq!(ssh_command(bad).unwrap_err().kind(), io::ErrorKind::InvalidInput);
            assert_eq!(ssh_command_for(bad, SshShell::Cmd).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }

    /// Custom POSIX binary paths do not evaluate shell metacharacters and
    /// exit 127 when missing.
    #[cfg(unix)]
    #[test]
    fn posix_custom_binary_prevents_injection_and_exits_127() {
        let marker = std::env::temp_dir().join(format!("bedside-ssh-inject-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let evil = format!("/no/such/it's \\';touch {}; $(touch {}) ; `touch {}`/bedside\\", marker.display(), marker.display(), marker.display());
        let remote = remote_command(SshShell::Posix, Some(&evil)).unwrap();
        let out = Command::new("sh").args(["-c", &remote]).output().unwrap();
        assert_eq!(out.status.code(), Some(127), "stderr={}", String::from_utf8_lossy(&out.stderr));
        assert!(!marker.exists(), "command injection must not execute");
        // Verify POSIX sh receives exact unmangled argument for backslash + quote combos
        for tricky in ["/a\\';id;#", "/a\\", "/a\\\\b", "\\'\\"] {
            let q = quote_posix_single(tricky);
            let out = Command::new("sh").args(["-c", &format!("printf '%s' {q}")]).output().unwrap();
            assert!(out.status.success());
            assert_eq!(String::from_utf8_lossy(&out.stdout), tricky, "q={q}");
        }

        // Windows remote commands fail at parse time in POSIX sh (no side effects)
        for win_cmd in [SSH_REMOTE_CMD, SSH_REMOTE_POWERSHELL] {
            let out = Command::new("sh").args(["-c", win_cmd]).output().unwrap();
            assert!(!out.status.success());
            assert_ne!(out.status.code(), Some(127));
            assert_ne!(out.status.code(), Some(bedside_proto::NO_DAEMON_EXIT));
        }
    }

    /// Custom POSIX binary path, custom bare name on PATH, and leading-dash
    /// relative path all execute cleanly in POSIX `sh` (including `dash`).
    #[cfg(unix)]
    #[test]
    fn posix_custom_binary_executes_path_name_and_leading_dash() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("bedside-ssh-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dash_dir = base.join("-dashdir");
        std::fs::create_dir_all(&dash_dir).unwrap();

        let script = "#!/bin/sh\nprintf 'ARGS:%s\\n' \"$*\"\n";
        let abs_bin = base.join("custom-bedside");
        std::fs::write(&abs_bin, script).unwrap();
        std::fs::set_permissions(&abs_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let dash_bin = dash_dir.join("bedside");
        std::fs::write(&dash_bin, script).unwrap();
        std::fs::set_permissions(&dash_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. Custom absolute path
        let cmd_path = remote_command(SshShell::Posix, Some(abs_bin.to_str().unwrap())).unwrap();
        let out = Command::new("sh").args(["-c", &cmd_path]).output().unwrap();
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ARGS:connect --stdio");

        // 2. Custom bare binary name found via PATH
        let cmd_name = remote_command(SshShell::Posix, Some("custom-bedside")).unwrap();
        let path_env = format!("{}:{}", base.display(), std::env::var("PATH").unwrap_or_default());
        let out = Command::new("sh").args(["-c", &cmd_name]).env("PATH", path_env).output().unwrap();
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ARGS:connect --stdio");

        // 3. Leading-dash relative path (`-dashdir/bedside`)
        let cmd_dash = remote_command(SshShell::Posix, Some("-dashdir/bedside")).unwrap();
        let out = Command::new("sh").current_dir(&base).args(["-c", &cmd_dash]).output().unwrap();
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ARGS:connect --stdio");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Dropping the stream lets a child that ends with its input end by
    /// itself; one that does not is killed soon after.
    #[cfg(unix)]
    #[test]
    fn a_dropped_child_may_finish_before_it_is_killed() {
        let dir = std::env::temp_dir().join(format!("bedside-child-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let done = dir.join("done");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "cat; : > \"$0\""]).arg(&done);
        let mut s = Stream::Child(ChildStream::spawn(cmd).unwrap());
        // an echo: it is running before its input ends
        s.write_all(b"x").unwrap();
        s.read_exact(&mut [0u8; 1]).unwrap();
        drop(s);
        assert!(done.exists(), "killed before it could finish");
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let s = ChildStream::spawn(cmd).unwrap();
        let (pid, t0) = (s.id(), std::time::Instant::now());
        drop(s);
        assert!(t0.elapsed() >= CHILD_GRACE && t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
        // SAFETY: signal 0 only asks whether the process is there.
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1, "still there");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A child process as the transport: `cat` echoes what we send, and
    /// the end of our output ends it.
    #[cfg(unix)]
    #[test]
    fn child_stream_carries_bytes_both_ways() {
        let mut s = Stream::Child(ChildStream::spawn(Command::new("cat")).unwrap());
        s.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        s.shutdown_write().unwrap();
        assert_eq!(s.read(&mut buf).unwrap(), 0, "cat ends at the end of its input");
        let Stream::Child(c) = &s else { unreachable!() };
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while c.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < until, "cat still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
