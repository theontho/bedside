//! The Windows console for the TUI: virtual-terminal output and input modes
//! (the same escape sequences as a Unix terminal, mouse reports included),
//! the window size, and a reader thread that turns console input into bytes
//! on a socket, so the TUI polls the keyboard, its wake-up socket and its
//! connections with one WSAPoll as it does with poll(2) on Unix.
use super::ffi::*;
use super::pipe::LocalStream;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};

static SAVED_IN: AtomicU32 = AtomicU32::new(u32::MAX);
static SAVED_OUT: AtomicU32 = AtomicU32::new(u32::MAX);
static SAVED_CP: AtomicU32 = AtomicU32::new(0);

fn handle(which: u32) -> HANDLE {
    // SAFETY: GetStdHandle has no memory arguments.
    unsafe { GetStdHandle(which) }
}

fn mode(h: HANDLE) -> Option<u32> {
    let mut m = 0u32;
    // SAFETY: valid out-pointer.
    (unsafe { GetConsoleMode(h, &mut m) } != 0).then_some(m)
}

pub fn is_console_out() -> bool {
    mode(handle(STD_OUTPUT_HANDLE)).is_some()
}

/// Turn on VT processing for output (also for plain CLI output with colours).
pub fn enable_vt_output() -> bool {
    let h = handle(STD_OUTPUT_HANDLE);
    let Some(m) = mode(h) else { return false };
    // SAFETY: a console handle and a mode built from its own.
    unsafe { SetConsoleMode(h, m | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0 }
}

/// Raw VT input and output; the modes before are restored by `leave`.
pub fn enter() {
    let (hi, ho) = (handle(STD_INPUT_HANDLE), handle(STD_OUTPUT_HANDLE));
    if let Some(m) = mode(hi) {
        let _ = SAVED_IN.compare_exchange(u32::MAX, m, Ordering::SeqCst, Ordering::SeqCst);
        // no line editing, no echo, no quick-edit selection (it would eat
        // mouse clicks); ^C still raises the console control event
        let raw = ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_PROCESSED_INPUT | ENABLE_EXTENDED_FLAGS;
        // SAFETY: a console handle.
        unsafe { SetConsoleMode(hi, raw) };
    }
    if let Some(m) = mode(ho) {
        let _ = SAVED_OUT.compare_exchange(u32::MAX, m, Ordering::SeqCst, Ordering::SeqCst);
        // SAFETY: a console handle.
        unsafe {
            SetConsoleMode(ho, m | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN);
            let cp = GetConsoleOutputCP();
            if cp != CP_UTF8 {
                SAVED_CP.store(cp, Ordering::SeqCst);
                SetConsoleOutputCP(CP_UTF8);
            }
        }
        // the window or tab title: "bedside", not the console host's path
        let mut t = SAVED_TITLE.lock().unwrap_or_else(|e| e.into_inner());
        if t.is_none() {
            let mut buf = vec![0u16; 1024];
            // SAFETY: buf holds 1024 units.
            let n = unsafe { GetConsoleTitleW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
            buf.truncate(n.min(1023));
            buf.push(0);
            *t = Some(buf);
            // SAFETY: NUL-terminated.
            unsafe { SetConsoleTitleW(super::wide("bedside").as_ptr()) };
        }
    }
}

static SAVED_TITLE: std::sync::Mutex<Option<Vec<u16>>> = std::sync::Mutex::new(None);

pub fn leave() {
    let m = SAVED_IN.swap(u32::MAX, Ordering::SeqCst);
    if m != u32::MAX {
        // SAFETY: restores the mode read in enter.
        unsafe { SetConsoleMode(handle(STD_INPUT_HANDLE), m) };
    }
    let m = SAVED_OUT.swap(u32::MAX, Ordering::SeqCst);
    if m != u32::MAX {
        // SAFETY: as above.
        unsafe { SetConsoleMode(handle(STD_OUTPUT_HANDLE), m) };
    }
    let cp = SAVED_CP.swap(0, Ordering::SeqCst);
    if cp != 0 {
        // SAFETY: no memory arguments.
        unsafe { SetConsoleOutputCP(cp) };
    }
    // try_lock: leave also runs from the console control handler
    if let Ok(mut t) = SAVED_TITLE.try_lock()
        && let Some(old) = t.take()
    {
        // SAFETY: NUL-terminated (saved in enter).
        unsafe { SetConsoleTitleW(old.as_ptr()) };
    }
}

/// Let go of a console nobody else uses: the hidden one Windows makes for a
/// scheduled task (a conhost process as large as the daemon). Run from a
/// shell, the shell shares the console and it is kept (Ctrl+C still
/// stops the daemon).
pub fn detach_if_alone() {
    let mut list = [0u32; 4];
    // SAFETY: list holds 4 entries.
    if unsafe { GetConsoleProcessList(list.as_mut_ptr(), list.len() as u32) } == 1 {
        // SAFETY: no arguments.
        unsafe { FreeConsole() };
    }
}

/// (columns, rows) of the console window, None when stdout is not a console.
pub fn size() -> Option<(usize, usize)> {
    let mut i = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: valid out-pointer.
    if unsafe { GetConsoleScreenBufferInfo(handle(STD_OUTPUT_HANDLE), &mut i) } == 0 {
        return None;
    }
    let w = (i.srWindow.Right - i.srWindow.Left + 1) as i32;
    let h = (i.srWindow.Bottom - i.srWindow.Top + 1) as i32;
    (w > 0 && h > 0).then_some((w as usize, h as usize))
}

static CTRL_CB: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

unsafe extern "system" fn on_ctrl(_kind: u32) -> BOOL {
    if let Some(f) = CTRL_CB.get() {
        f();
    }
    1
}

/// Call `f` (from another thread) on ^C, ^Break, closing the console window,
/// logoff or shutdown, instead of the default of exiting at once.
pub fn on_ctrl_event(f: fn()) {
    let _ = CTRL_CB.set(f);
    // SAFETY: on_ctrl is a valid handler for the life of the process.
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
}

/// Start the input thread: keystrokes (VT sequences, UTF-8) go to `keys`,
/// and a byte goes to `wake` when the window is resized. Input that is not
/// a console (a pipe, a file) is copied as it is. The thread ends when the
/// socket is closed or input ends (then `keys` is closed: EOF).
pub fn spawn_reader(mut keys: LocalStream, wake: std::net::TcpStream) {
    std::thread::Builder::new()
        .name("console-input".into())
        .spawn(move || {
            let hi = handle(STD_INPUT_HANDLE);
            if mode(hi).is_none() {
                let mut buf = [0u8; 256];
                loop {
                    let mut n = 0u32;
                    // SAFETY: buf holds 256 bytes.
                    if unsafe { ReadFile(hi, buf.as_mut_ptr(), buf.len() as u32, &mut n, std::ptr::null_mut()) } == 0 || n == 0 {
                        return;
                    }
                    if keys.write_all(&buf[..n as usize]).is_err() {
                        return;
                    }
                }
            }
            let mut recs = [INPUT_RECORD::default(); 64];
            let mut out = Vec::with_capacity(256);
            let mut high: u16 = 0;
            loop {
                let mut n = 0u32;
                // SAFETY: recs holds 64 records.
                if unsafe { ReadConsoleInputW(hi, recs.as_mut_ptr(), recs.len() as u32, &mut n) } == 0 {
                    return;
                }
                out.clear();
                let mut resized = false;
                for r in &recs[..n as usize] {
                    match r.EventType {
                        KEY_EVENT if r.bKeyDown != 0 && r.UnicodeChar != 0 => {
                            let c = r.UnicodeChar;
                            let mut units = [0u16; 2];
                            let k = if (0xD800..0xDC00).contains(&c) {
                                high = c;
                                continue;
                            } else if (0xDC00..0xE000).contains(&c) && high != 0 {
                                units = [high, c];
                                high = 0;
                                2
                            } else {
                                units[0] = c;
                                1
                            };
                            for ch in char::decode_utf16(units[..k].iter().copied()).flatten() {
                                let mut b = [0u8; 4];
                                for _ in 0..r.wRepeatCount.max(1) {
                                    out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                                }
                            }
                        }
                        WINDOW_BUFFER_SIZE_EVENT => resized = true,
                        _ => {}
                    }
                }
                if !out.is_empty() && keys.write_all(&out).is_err() {
                    return;
                }
                if resized {
                    let _ = (&wake).write(b"r");
                }
            }
        })
        .expect("spawn console reader");
}
