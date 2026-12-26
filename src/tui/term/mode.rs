use super::*;

// ---------------------------------------------------------------- terminal mode

/// Mouse reporting: button presses and releases (1000), motion while a
/// button is held (1002, touch drags), any-event motion (1003, graph hover),
/// SGR coordinates (1006: no 223-column limit, releases say which button).
/// Wheel and swipe arrive as buttons 64/65.
pub const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";
pub const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
/// Alternate screen, cursor hidden, autowrap off: a glyph in the last
/// column (a wide one, or one the terminal draws wider than we think)
/// must not wrap and scroll the whole screen.
pub(super) const SCREEN_ON: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l";
pub(super) const SCREEN_OFF: &str = "\x1b[?2026l\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l";
/// Bracketed paste (mode 2004): pasted text arrives between `ESC[200~` and
/// `ESC[201~`, so it is never taken for key presses.
pub const PASTE_ON: &str = "\x1b[?2004h";
pub const PASTE_OFF: &str = "\x1b[?2004l";
/// Synchronized output around each frame.
pub(super) const SYNC_ON: &[u8] = b"\x1b[?2026h";
pub(super) const SYNC_OFF: &[u8] = b"\x1b[?2026l";
/// Colour-scheme reports on (mode 2031: the terminal says when it turns
/// light or dark) and queries for the scheme now (DSR 996) and the
/// background colour (OSC 11), so `preset = "auto"` can follow the terminal.
pub const APPEAR_ON: &str = "\x1b[?2031h\x1b[?996n\x1b]11;?\x1b\\";
pub(super) const APPEAR_OFF: &str = "\x1b[?2031l";
/// Ask again for the colour scheme and background (for terminals that do
/// not report a change by themselves).
pub const BG_QUERY: &str = "\x1b[?996n\x1b]11;?\x1b\\";

/// The largest screen drawn: a terminal can report up to 65535 by 65535, and
/// the cells are allocated. What lies beyond stays blank.
pub const MAX_COLS: usize = 900;
pub const MAX_ROWS: usize = 1000;

/// Room for the mode sequences enter_tty or leave writes at once.
pub(super) const MODES_MAX: usize = 128;

/// The terminal's modes. `leave` is async-signal-safe (write and tcsetattr
/// only, flags in atomics): the signal and panic paths use it too.
pub struct Term {
    #[cfg_attr(windows, allow(dead_code))]
    pub fd_in: RawFd,
    pub fd_out: RawFd,
    /// the terminal's mode before enter (restored by leave)
    pub(super) saved: Option<Saved>,
    /// mouse reporting wanted (the TUI: on unless --no-mouse or `mouse = false`)
    pub mouse: bool,
    /// mouse reporting is on now (leave turns it off)
    pub mouse_active: AtomicBool,
    /// in the alternate screen with the raw mode set
    pub active: AtomicBool,
    /// colour-scheme reports and bracketed paste are on (leave turns them off)
    pub(super) appear_active: AtomicBool,
}

impl Default for Term {
    fn default() -> Self {
        Term {
            fd_in: 0,
            fd_out: 1,
            saved: None,
            mouse: false,
            mouse_active: AtomicBool::new(false),
            active: AtomicBool::new(false),
            appear_active: AtomicBool::new(false),
        }
    }
}

#[cfg(windows)]
pub(super) fn write_all_fd(_fd: RawFd, b: &[u8]) {
    let mut o = io::stdout().lock();
    let _ = o.write_all(b);
    let _ = o.flush();
}

#[cfg(unix)]
pub(super) fn write_all_fd(fd: RawFd, mut b: &[u8]) {
    while !b.is_empty() {
        // SAFETY: b is valid for b.len() bytes; write(2) is async-signal-safe.
        let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if n == 0 {
            return;
        }
        b = &b[n as usize..];
    }
}

impl Term {
    pub fn enter(&mut self) {
        #[cfg(windows)]
        let out_tty = {
            crate::win::console::enter();
            self.saved = Some(());
            crate::win::console::is_console_out()
        };
        #[cfg(unix)]
        let out_tty = {
            // SAFETY: isatty/tcgetattr on fd_in with a valid termios buffer.
            unsafe {
                if libc::isatty(self.fd_in) != 0 {
                    let mut tio: libc::termios = std::mem::zeroed();
                    if libc::tcgetattr(self.fd_in, &mut tio) == 0 {
                        self.saved = Some(tio);
                    }
                }
            }
            // SAFETY: isatty has no memory arguments.
            unsafe { libc::isatty(self.fd_out) != 0 }
        };
        self.enter_tty(out_tty);
    }

    /// Raw mode, alternate screen, hidden cursor and (on a terminal, when
    /// wanted) mouse reporting. Also used on SIGCONT: the saved mode stays
    /// the one from before the first enter.
    pub fn enter_tty(&self, out_tty: bool) {
        #[cfg(unix)]
        if let Some(mut tio) = self.saved {
            tio.c_lflag &= !(libc::ICANON | libc::ECHO);
            // no flow control: a stray ^S must not freeze the screen
            tio.c_iflag &= !libc::IXON;
            tio.c_cc[libc::VMIN] = 1;
            tio.c_cc[libc::VTIME] = 0;
            // SAFETY: tio is a valid termios derived from the saved one.
            unsafe { libc::tcsetattr(self.fd_in, libc::TCSAFLUSH, &tio) };
        }
        let mut b = [0u8; MODES_MAX];
        let mut n = SCREEN_ON.len();
        b[..n].copy_from_slice(SCREEN_ON.as_bytes());
        let on = self.mouse && out_tty;
        self.mouse_active.store(on, Ordering::SeqCst);
        if on {
            b[n..n + MOUSE_ON.len()].copy_from_slice(MOUSE_ON.as_bytes());
            n += MOUSE_ON.len();
        }
        self.appear_active.store(out_tty, Ordering::SeqCst);
        if out_tty {
            b[n..n + PASTE_ON.len()].copy_from_slice(PASTE_ON.as_bytes());
            n += PASTE_ON.len();
            b[n..n + APPEAR_ON.len()].copy_from_slice(APPEAR_ON.as_bytes());
            n += APPEAR_ON.len();
        }
        self.active.store(true, Ordering::SeqCst);
        write_all_fd(self.fd_out, &b[..n]);
    }

    /// Undo enter: mouse reporting off first (so a terminal never stays in
    /// mouse mode), then the main screen, the cursor and the saved mode.
    /// Writes nothing when not entered.
    pub fn leave(&self) {
        if !self.active.swap(false, Ordering::SeqCst) {
            return;
        }
        let mut b = [0u8; MODES_MAX];
        let mut n = 0;
        if self.mouse_active.swap(false, Ordering::SeqCst) {
            b[..MOUSE_OFF.len()].copy_from_slice(MOUSE_OFF.as_bytes());
            n = MOUSE_OFF.len();
        }
        if self.appear_active.swap(false, Ordering::SeqCst) {
            b[n..n + APPEAR_OFF.len()].copy_from_slice(APPEAR_OFF.as_bytes());
            n += APPEAR_OFF.len();
            b[n..n + PASTE_OFF.len()].copy_from_slice(PASTE_OFF.as_bytes());
            n += PASTE_OFF.len();
        }
        b[n..n + SCREEN_OFF.len()].copy_from_slice(SCREEN_OFF.as_bytes());
        n += SCREEN_OFF.len();
        write_all_fd(self.fd_out, &b[..n]);
        #[cfg(unix)]
        if let Some(tio) = self.saved {
            // SAFETY: restores the attributes saved by enter().
            unsafe { libc::tcsetattr(self.fd_in, libc::TCSAFLUSH, &tio) };
        }
        #[cfg(windows)]
        if self.saved.is_some() {
            crate::win::console::leave();
        }
    }

    /// (columns, rows) of the terminal on stdout, 80x24 if unknown, at most
    /// `MAX_COLS` by `MAX_ROWS`.
    pub fn size(&self) -> (usize, usize) {
        let (w, h) = Self::tty_size();
        (w.min(MAX_COLS), h.min(MAX_ROWS))
    }

    pub(super) fn tty_size() -> (usize, usize) {
        #[cfg(windows)]
        return crate::win::console::size().unwrap_or((80, 24));
        #[cfg(unix)]
        {
            // SAFETY: TIOCGWINSZ writes a winsize into ws.
            let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
            let r = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) };
            if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 { (ws.ws_col as usize, ws.ws_row as usize) } else { (80, 24) }
        }
    }
}

// ---------------------------------------------------------------- signals

/// Set by SIGTERM, SIGINT, SIGHUP and SIGQUIT; checked by the main loop.
pub static QUIT: AtomicBool = AtomicBool::new(false);
/// Set on SIGCONT: repaint every cell.
pub static REDRAW_ALL: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
pub(super) static WAKE_FD: AtomicI32 = AtomicI32::new(-1);
/// The terminal set up by the TUI (restored by the signal and panic paths).
pub(super) static ACTIVE_TERM: AtomicPtr<Term> = AtomicPtr::new(std::ptr::null_mut());

#[cfg(unix)]
pub(super) fn wake() {
    let fd = WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the buffer is a static byte.
        unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) };
    }
}

pub(super) fn with_term(f: impl FnOnce(&Term)) {
    let p = ACTIVE_TERM.load(Ordering::SeqCst);
    if !p.is_null() {
        // SAFETY: set_active stores a Term that outlives the registration
        // (cleared before it is dropped); only its atomics and fds are used.
        f(unsafe { &*p });
    }
}

/// Register the TUI's terminal for the signal and panic paths (None: gone).
pub fn set_active(t: Option<&Term>) {
    ACTIVE_TERM.store(t.map_or(std::ptr::null_mut(), |t| t as *const Term as *mut Term), Ordering::SeqCst);
}

/// Leave the TUI's terminal modes (mouse reporting first) from a signal or
/// panic path; nothing when the TUI is not running.
pub fn emergency_restore() {
    with_term(Term::leave);
}

#[cfg(unix)]
unsafe fn errno_ptr() -> *mut libc::c_int {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "dragonfly"))]
    // SAFETY: __error returns the thread-local errno pointer.
    unsafe {
        libc::__error()
    }
    #[cfg(target_os = "linux")]
    // SAFETY: __errno_location returns the thread-local errno pointer.
    unsafe {
        libc::__errno_location()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "dragonfly", target_os = "linux")))]
    // SAFETY: __errno returns the thread-local errno pointer.
    unsafe {
        libc::__errno()
    }
}

#[cfg(unix)]
struct SavedErrno(libc::c_int);

#[cfg(unix)]
impl SavedErrno {
    fn save() -> Self {
        // SAFETY: errno_ptr returns a valid thread-local pointer.
        Self(unsafe { *errno_ptr() })
    }
}

#[cfg(unix)]
impl Drop for SavedErrno {
    fn drop(&mut self) {
        // SAFETY: errno_ptr returns a valid thread-local pointer.
        unsafe { *errno_ptr() = self.0 };
    }
}

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    let _errno = SavedErrno::save();
    if sig != libc::SIGWINCH {
        QUIT.store(true, Ordering::Relaxed); // TERM, INT, HUP, QUIT
    }
    wake();
}

#[cfg(unix)]
pub(super) fn set_handler(sig: libc::c_int, h: libc::sighandler_t) {
    set_handler_flags(sig, h, 0);
}

#[cfg(unix)]
pub(super) fn set_handler_flags(sig: libc::c_int, h: libc::sighandler_t, flags: libc::c_int) {
    // SAFETY: a zeroed sigaction with a plain handler (or SIG_DFL) is valid.
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = h;
        act.sa_flags = flags;
        libc::sigaction(sig, &act, std::ptr::null_mut());
    }
}

#[cfg(unix)]
/// ^Z: give the terminal back (mouse reporting off, main screen, the saved
/// mode), stop as the default action would, and take it again on fg. When
/// the stop is discarded (an orphaned process group) the terminal is taken
/// back at once.
extern "C" fn on_tstp(_: libc::c_int) {
    let _errno = SavedErrno::save();
    emergency_restore();
    set_handler(libc::SIGTSTP, libc::SIG_DFL);
    // SAFETY: sigset operations on a local set; raise and sigprocmask are
    // async-signal-safe.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTSTP);
        libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        libc::raise(libc::SIGTSTP); // stops here until fg
    }
    set_handler(libc::SIGTSTP, on_tstp as extern "C" fn(libc::c_int) as libc::sighandler_t);
    retake();
}

#[cfg(unix)]
/// fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
/// terminal again if it was given back.
extern "C" fn on_cont(_: libc::c_int) {
    let _errno = SavedErrno::save();
    retake();
}

#[cfg(unix)]
pub(super) fn retake() {
    with_term(|t| {
        if t.active.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            // SAFETY: isatty has no memory arguments.
            t.enter_tty(unsafe { libc::isatty(t.fd_out) } != 0);
        }
    });
    REDRAW_ALL.store(true, Ordering::SeqCst);
    wake();
}

#[cfg(unix)]
/// A crash: restore the terminal, then die of the same signal.
extern "C" fn on_crash(sig: libc::c_int) {
    emergency_restore();
    set_handler(sig, libc::SIG_DFL);
    // SAFETY: raise is async-signal-safe.
    unsafe { libc::raise(sig) };
}

/// A stack for the crash handlers: a stack overflow leaves no room on the
/// normal one. Rust's runtime gives the main thread one, kept when it is there.
#[cfg(unix)]
pub(super) fn crash_stack() {
    const SIZE: usize = 64 * 1024;
    // SAFETY: sigaltstack reads and writes the local structs only; the new
    // stack is leaked, so it outlives every signal.
    unsafe {
        let mut old: libc::stack_t = std::mem::zeroed();
        if libc::sigaltstack(std::ptr::null(), &mut old) == 0 && old.ss_flags & libc::SS_DISABLE == 0 {
            return;
        }
        let mut st: libc::stack_t = std::mem::zeroed();
        st.ss_sp = Box::leak(vec![0u8; SIZE].into_boxed_slice()).as_mut_ptr().cast();
        st.ss_size = SIZE;
        libc::sigaltstack(&st, std::ptr::null_mut());
    }
}

#[cfg(unix)]
/// SIGWINCH and the quit signals wake the loop through `wake_fd` (a
/// non-blocking socket); ^Z and fg give the terminal back and take it again;
/// crashes and panics restore it before the process dies.
pub fn install_signals(wake_fd: RawFd) {
    WAKE_FD.store(wake_fd, Ordering::Relaxed);
    let h = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sg in [libc::SIGWINCH, libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
        set_handler(sg, h);
    }
    set_handler(libc::SIGTSTP, on_tstp as extern "C" fn(libc::c_int) as libc::sighandler_t);
    set_handler(libc::SIGCONT, on_cont as extern "C" fn(libc::c_int) as libc::sighandler_t);
    crash_stack();
    let c = on_crash as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sg in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE, libc::SIGABRT] {
        set_handler_flags(sg, c, libc::SA_ONSTACK);
    }
    // a panic prints its message on the main screen, mouse reporting off
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        emergency_restore();
        prev(info);
    }));
}

#[cfg(unix)]
/// read(2) straight from a raw fd (stdin is used unbuffered); <= 0 on EOF/error.
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> isize {
    // SAFETY: buf is valid for buf.len() bytes.
    unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) }
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
pub(super) static WIN_WAKE: std::sync::OnceLock<std::net::TcpStream> = std::sync::OnceLock::new();
#[cfg(windows)]
pub(super) static WIN_INPUT: std::sync::OnceLock<crate::sys::LocalStream> = std::sync::OnceLock::new();

#[cfg(windows)]
pub(super) fn wake() {
    if let Some(w) = WIN_WAKE.get() {
        let _ = (&mut &*w).write(b"x");
    }
}

/// ^C, ^Break and closing the console window quit through the loop (as the
/// quit signals do on Unix); console input arrives on a socket fed by a
/// reader thread (`input_fd`) and resizes wake the loop; panics restore the
/// console first.
#[cfg(windows)]
pub fn install_signals(wake_fd: RawFd) {
    use std::os::windows::io::FromRawSocket;
    // SAFETY: wake_fd is the loop's socket; ManuallyDrop leaves it open and
    // try_clone gives this module its own handles to it.
    let w = std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_socket(wake_fd as u64) });
    if let (Ok(w1), Ok(w2)) = (w.try_clone(), w.try_clone()) {
        let _ = WIN_WAKE.set(w1);
        if let Ok((r, keys)) = crate::sys::LocalStream::pair() {
            let _ = r.set_nonblocking(true);
            if WIN_INPUT.set(r).is_ok() {
                crate::win::console::spawn_reader(keys, w2);
            }
        }
    }
    crate::win::console::on_ctrl_event(|| {
        QUIT.store(true, Ordering::Relaxed);
        wake();
    });
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        emergency_restore();
        prev(info);
    }));
}

/// Where keyboard input is read from: fd 0 on Unix, the console reader's
/// socket on Windows.
pub fn input_fd() -> RawFd {
    #[cfg(windows)]
    return WIN_INPUT.get().map_or(-1, crate::sys::AsRawFd::as_raw_fd);
    #[cfg(unix)]
    return 0;
}

#[cfg(windows)]
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> isize {
    use std::os::windows::io::FromRawSocket;
    // SAFETY: fd is a socket owned elsewhere; ManuallyDrop keeps it open.
    let s = std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_socket(fd as u64) });
    match io::Read::read(&mut &*s, buf) {
        Ok(n) => n as isize,
        Err(_) => -1,
    }
}
