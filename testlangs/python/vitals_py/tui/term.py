"""Terminal output: a cell grid with front/back buffers; each frame writes only
changed cells (cursor moves + SGR + UTF-8) in one write() (term.zig).

Colours ("inks") and styles are plain ints so a cell compares in one step:
    ink   = kind << 24 | value   (kind 0 default, 1 ANSI, 2 xterm-256, 3 RGB)
    style = fg | bg << 26 | bold << 52 | dim << 53
"""
from __future__ import annotations

import os
import struct
from typing import Any

from .. import util

if not util.IS_WINDOWS:
    import fcntl
    import termios

K_DEFAULT, K_ANSI, K_X256, K_RGB = 0, 1, 2, 3
DEFAULT, RED, GREEN, YELLOW, BLUE, MAGENTA, CYAN, WHITE = range(8)
INK_MASK = (1 << 26) - 1
BOLD = 1 << 52
DIM = 1 << 53


def ansi(col: int) -> int:
    return 0 if col == DEFAULT else (K_ANSI << 24) | col


def idx(i: int) -> int:
    return (K_X256 << 24) | i


def rgb(r: int, g: int, b: int) -> int:
    return (K_RGB << 24) | (r << 16) | (g << 8) | b


def r8(k: int) -> int:
    return (k >> 16) & 0xFF


def g8(k: int) -> int:
    return (k >> 8) & 0xFF


def b8(k: int) -> int:
    return k & 0xFF


def kind(k: int) -> int:
    return (k >> 24) & 3


def style(fg: int = 0, bg: int = 0, bold: bool = False, dim: bool = False) -> int:
    return fg | (bg << 26) | (BOLD if bold else 0) | (DIM if dim else 0)


def fg_of(st: int) -> int:
    return st & INK_MASK


def bg_of(st: int) -> int:
    return (st >> 26) & INK_MASK


PLAIN = 0
DIM_ = DIM
BOLD_ = BOLD


def fgc(col: int) -> int:
    return ansi(col)


def ink(k: int) -> int:
    return k


TRUECOLOR, X256 = 0, 1
color_mode = X256


def detect_color_mode() -> int:
    ct = os.environ.get("COLORTERM")
    return TRUECOLOR if ct in ("truecolor", "24bit") else X256


def to256(r: int, g: int, b: int) -> int:
    def q(x: int) -> int:
        if x < 48:
            return 0
        if x < 115:
            return 1
        return (x - 35) // 40

    def lvl(i: int) -> int:
        return 0 if i == 0 else 55 + i * 40

    qr, qg, qb = q(r), q(g), q(b)
    cube = 16 + 36 * qr + 6 * qg + qb
    avg = (r + g + b) // 3
    gi = 23 if avg > 238 else max(0, (avg - 3) // 10)
    gv = 8 + gi * 10

    def d(ar: int, ag: int, ab: int, br: int, bg: int, bb: int) -> int:
        return (ar - br) ** 2 + (ag - bg) ** 2 + (ab - bb) ** 2

    dc = d(r, g, b, lvl(qr), lvl(qg), lvl(qb))
    dg = d(r, g, b, gv, gv, gv)
    return 232 + gi if dg < dc else cube


_FGS = ("", ";31", ";32", ";33", ";34", ";35", ";36", ";37")
_BGS = ("", ";41", ";42", ";43", ";44", ";45", ";46", ";47")


def _ink_sgr(k: int, bg: bool) -> str:
    kd = (k >> 24) & 3
    if kd == K_DEFAULT:
        return ""
    if kd == K_ANSI:
        return (_BGS if bg else _FGS)[k & 7]
    if kd == K_X256:
        return ";%d;5;%d" % (48 if bg else 38, k & 0xFF)
    if color_mode == TRUECOLOR:
        return ";%d;2;%d;%d;%d" % (48 if bg else 38, (k >> 16) & 0xFF, (k >> 8) & 0xFF, k & 0xFF)
    return ";%d;5;%d" % (48 if bg else 38, to256((k >> 16) & 0xFF, (k >> 8) & 0xFF, k & 0xFF))


def sgr(st: int) -> str:
    return "\x1b[0" + (";1" if st & BOLD else "") + (";2" if st & DIM else "") + _ink_sgr(st & INK_MASK, False) + \
        _ink_sgr((st >> 26) & INK_MASK, True) + "m"


# ---------------------------------------------------------------- text helpers

def _bad(s: str) -> bool:
    """True when s holds surrogate-escaped bytes (invalid UTF-8 from the wire)."""
    if s.isascii():
        return False
    try:
        s.encode("utf-8")
        return False
    except UnicodeEncodeError:
        return True


def _seqlen(b: int) -> int:
    if b < 0x80:
        return 1
    if b & 0xE0 == 0xC0:
        return 2
    if b & 0xF0 == 0xE0:
        return 3
    if b & 0xF8 == 0xF0:
        return 4
    return 0


def ulen(s: str) -> int:
    """Codepoints of valid UTF-8, else the byte length (Zig ulen)."""
    if not _bad(s):
        return len(s)
    return len(s.encode("utf-8", "surrogateescape"))


def ucut(s: str, n: int) -> str:
    """The first n codepoints (byte-sequence lengths as Zig's ucut counts them)."""
    if not _bad(s):
        return s[:n]
    b = s.encode("utf-8", "surrogateescape")
    k = 0
    i = 0
    while i < len(b) and k < n:
        ln = _seqlen(b[i]) or 1
        if i + ln > len(b):
            break
        i += ln
        k += 1
    return b[:i].decode("utf-8", "surrogateescape")


def cells_of(s: str) -> list[int]:
    """Codepoints a text puts on screen: a bad byte is U+FFFD."""
    if s.isascii():
        return list(s.encode("ascii"))
    return [0xFFFD if 0xDC80 <= ord(c) <= 0xDCFF else ord(c) for c in s]


# ---------------------------------------------------------------- screen

class Screen:
    __slots__ = ("w", "h", "ch", "st", "fch", "fst", "full", "clipped")

    def __init__(self) -> None:
        self.w = 0
        self.h = 0
        self.ch: list[int] = []
        self.st: list[int] = []
        self.fch: list[int] = []
        self.fst: list[int] = []
        self.full = True
        self.clipped = 0

    def resize(self, w: int, h: int) -> None:
        if w == self.w and h == self.h:
            return
        n = w * h
        self.ch = [32] * n
        self.st = [0] * n
        self.fch = [32] * n
        self.fst = [0] * n
        self.w = w
        self.h = h
        self.full = True

    def resize_grid(self, w: int, h: int) -> None:
        """A grid that is drawn into but never flushed (the host view's page
        taller than the window): no front buffer."""
        if w == self.w and h == self.h:
            return
        n = w * h
        self.ch = [32] * n
        self.st = [0] * n
        self.w = w
        self.h = h

    def clear(self) -> None:
        n = self.w * self.h
        self.ch[:] = [32] * n
        self.st[:] = [0] * n

    def put(self, x: int, y: int, c: int, st: int) -> None:
        if x >= self.w or y >= self.h or x < 0 or y < 0:
            self.clipped += 1
            return
        i = y * self.w + x
        self.ch[i] = c
        self.st[i] = st

    def text(self, x: int, y: int, s: str, st: int, maxw: int) -> int:
        """Write text at (x, y), clipped at maxw cells; returns cells used."""
        if maxw <= 0 or not s:
            return 0
        cps = cells_of(s)
        if len(cps) > maxw:
            cps = cps[:maxw]
        n = len(cps)
        w = self.w
        if y < self.h and x + n <= w and x >= 0:
            i = y * w + x
            self.ch[i:i + n] = cps
            self.st[i:i + n] = [st] * n
            return n
        for k, c in enumerate(cps):
            self.put(x + k, y, c, st)
        return n

    def repeat(self, x: int, y: int, c: int, n: int, st: int) -> None:
        if n <= 0:
            return
        if y < self.h and x + n <= self.w and x >= 0:
            i = y * self.w + x
            self.ch[i:i + n] = [c] * n
            self.st[i:i + n] = [st] * n
            return
        for k in range(n):
            self.put(x + k, y, c, st)

    def flush(self, fd: int) -> int:
        """Emit changed cells and swap. Returns bytes written."""
        out: list[str] = []
        if self.full:
            out.append("\x1b[0m\x1b[2J")
        cur = -1
        cx = cy = -1
        w = self.w
        ch, st, fch, fst = self.ch, self.st, self.fch, self.fst
        full = self.full
        for y in range(self.h):
            base = y * w
            if not full and ch[base:base + w] == fch[base:base + w] and st[base:base + w] == fst[base:base + w]:
                continue
            for x in range(w):
                i = base + x
                c = ch[i]
                s = st[i]
                if not full and c == fch[i] and s == fst[i]:
                    continue
                if cy != y or cx != x:
                    out.append("\x1b[%d;%dH" % (y + 1, x + 1))
                if s != cur:
                    out.append(sgr(s))
                    cur = s
                out.append(chr(c) if not 0xD800 <= c <= 0xDFFF else "?")
                cx = x + 1
                cy = y
        n = 0
        if out:
            out.append("\x1b[0m")
            data = "".join(out).encode("utf-8")
            n = len(data)
            try:
                util.write_all(fd, data)
            except OSError:
                pass
        self.fch[:] = ch
        self.fst[:] = st
        self.full = False
        return n


# Mouse reporting: button presses and releases (1000), motion while a button
# is held (1002, touch drags), SGR coordinates (1006: no 223-column limit,
# releases say which button). Wheel and swipe arrive as buttons 64/65.
MOUSE_ON = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h"
MOUSE_OFF = b"\x1b[?1006l\x1b[?1002l\x1b[?1000l"
SCREEN_ON = b"\x1b[?1049h\x1b[?25l"
SCREEN_OFF = b"\x1b[0m\x1b[?25h\x1b[?1049l"


class _WinConsole:
    """Win32 console VT mode + window size + input reader (modeled on src/win/console.rs)."""

    STD_INPUT_HANDLE = 0xFFFFFFF6
    STD_OUTPUT_HANDLE = 0xFFFFFFF5
    ENABLE_PROCESSED_INPUT = 0x0001
    ENABLE_WINDOW_INPUT = 0x0008
    ENABLE_EXTENDED_FLAGS = 0x0080
    ENABLE_VIRTUAL_TERMINAL_INPUT = 0x0200
    ENABLE_PROCESSED_OUTPUT = 0x0001
    ENABLE_VIRTUAL_TERMINAL_PROCESSING = 0x0004
    DISABLE_NEWLINE_AUTO_RETURN = 0x0008
    CP_UTF8 = 65001
    KEY_EVENT = 1
    WINDOW_BUFFER_SIZE_EVENT = 4

    def __init__(self) -> None:
        import ctypes as C
        from ctypes import wintypes

        class COORD(C.Structure):
            _fields_ = [("X", C.c_int16), ("Y", C.c_int16)]

        class SMALL_RECT(C.Structure):
            _fields_ = [("Left", C.c_int16), ("Top", C.c_int16), ("Right", C.c_int16), ("Bottom", C.c_int16)]

        class CSBI(C.Structure):
            _fields_ = [
                ("dwSize", COORD),
                ("dwCursorPosition", COORD),
                ("wAttributes", C.c_uint16),
                ("srWindow", SMALL_RECT),
                ("dwMaximumWindowSize", COORD),
            ]

        class INPUT_RECORD(C.Structure):
            _fields_ = [
                ("EventType", C.c_uint16),
                ("_pad", C.c_uint16),
                ("bKeyDown", C.c_int32),
                ("wRepeatCount", C.c_uint16),
                ("wVirtualKeyCode", C.c_uint16),
                ("wVirtualScanCode", C.c_uint16),
                ("UnicodeChar", C.c_uint16),
                ("dwControlKeyState", C.c_uint32),
            ]

        k32 = C.WinDLL("kernel32", use_last_error=True)
        k32.GetStdHandle.argtypes = [wintypes.DWORD]
        k32.GetStdHandle.restype = wintypes.HANDLE
        k32.GetConsoleMode.argtypes = [wintypes.HANDLE, C.POINTER(wintypes.DWORD)]
        k32.GetConsoleMode.restype = wintypes.BOOL
        k32.SetConsoleMode.argtypes = [wintypes.HANDLE, wintypes.DWORD]
        k32.SetConsoleMode.restype = wintypes.BOOL
        k32.GetConsoleOutputCP.argtypes = []
        k32.GetConsoleOutputCP.restype = wintypes.UINT
        k32.SetConsoleOutputCP.argtypes = [wintypes.UINT]
        k32.SetConsoleOutputCP.restype = wintypes.BOOL
        k32.GetConsoleScreenBufferInfo.argtypes = [wintypes.HANDLE, C.POINTER(CSBI)]
        k32.GetConsoleScreenBufferInfo.restype = wintypes.BOOL
        k32.ReadConsoleInputW.argtypes = [wintypes.HANDLE, C.POINTER(INPUT_RECORD), wintypes.DWORD, C.POINTER(wintypes.DWORD)]
        k32.ReadConsoleInputW.restype = wintypes.BOOL
        k32.ReadFile.argtypes = [wintypes.HANDLE, C.c_void_p, wintypes.DWORD, C.POINTER(wintypes.DWORD), C.c_void_p]
        k32.ReadFile.restype = wintypes.BOOL

        self._C = C
        self._wintypes = wintypes
        self._k32 = k32
        self._CSBI = CSBI
        self._INPUT_RECORD = INPUT_RECORD
        self.saved_in: int | None = None
        self.saved_out: int | None = None
        self.saved_cp: int | None = None

    def _mode(self, h: int) -> int | None:
        m = self._wintypes.DWORD(0)
        return int(m.value) if self._k32.GetConsoleMode(h, self._C.byref(m)) else None

    def enter(self) -> None:
        k32 = self._k32
        hi = k32.GetStdHandle(self.STD_INPUT_HANDLE)
        ho = k32.GetStdHandle(self.STD_OUTPUT_HANDLE)
        mi = self._mode(hi)
        if mi is not None:
            if self.saved_in is None:
                self.saved_in = mi
            raw = (
                self.ENABLE_VIRTUAL_TERMINAL_INPUT
                | self.ENABLE_WINDOW_INPUT
                | self.ENABLE_PROCESSED_INPUT
                | self.ENABLE_EXTENDED_FLAGS
            )
            k32.SetConsoleMode(hi, raw)
        mo = self._mode(ho)
        if mo is not None:
            if self.saved_out is None:
                self.saved_out = mo
            k32.SetConsoleMode(
                ho,
                mo | self.ENABLE_PROCESSED_OUTPUT | self.ENABLE_VIRTUAL_TERMINAL_PROCESSING | self.DISABLE_NEWLINE_AUTO_RETURN,
            )
            cp = int(k32.GetConsoleOutputCP())
            if cp != self.CP_UTF8:
                if self.saved_cp is None:
                    self.saved_cp = cp
                k32.SetConsoleOutputCP(self.CP_UTF8)

    def leave(self) -> None:
        k32 = self._k32
        if self.saved_in is not None:
            k32.SetConsoleMode(k32.GetStdHandle(self.STD_INPUT_HANDLE), self.saved_in)
            self.saved_in = None
        if self.saved_out is not None:
            k32.SetConsoleMode(k32.GetStdHandle(self.STD_OUTPUT_HANDLE), self.saved_out)
            self.saved_out = None
        if self.saved_cp is not None:
            k32.SetConsoleOutputCP(self.saved_cp)
            self.saved_cp = None

    def size(self) -> tuple[int, int] | None:
        ho = self._k32.GetStdHandle(self.STD_OUTPUT_HANDLE)
        info = self._CSBI()
        if not self._k32.GetConsoleScreenBufferInfo(ho, self._C.byref(info)):
            return None
        w = int(info.srWindow.Right - info.srWindow.Left + 1)
        h = int(info.srWindow.Bottom - info.srWindow.Top + 1)
        return (w, h) if w > 0 and h > 0 else None

    def spawn_reader(self, keys_sock: Any, wake_sock: Any) -> None:
        """Read console VT keystrokes into `keys_sock` and resize notices into `wake_sock`."""
        import threading
        C = self._C
        wintypes = self._wintypes
        k32 = self._k32
        IR = self._INPUT_RECORD

        def _run() -> None:
            hi = k32.GetStdHandle(self.STD_INPUT_HANDLE)
            if self._mode(hi) is None:
                buf = (C.c_char * 256)()
                n = wintypes.DWORD(0)
                while k32.ReadFile(hi, buf, 256, C.byref(n), None) and n.value > 0:
                    try:
                        keys_sock.sendall(bytes(buf[:n.value]))
                    except OSError:
                        return
                try:
                    keys_sock.close()
                except OSError:
                    pass
                return
            recs = (IR * 64)()
            n = wintypes.DWORD(0)
            high = 0
            while k32.ReadConsoleInputW(hi, recs, 64, C.byref(n)):
                out = bytearray()
                resized = False
                for i in range(n.value):
                    r = recs[i]
                    if r.EventType == self.KEY_EVENT and r.bKeyDown and r.UnicodeChar:
                        c = r.UnicodeChar
                        if 0xD800 <= c < 0xDC00:
                            high = c
                            continue
                        if 0xDC00 <= c < 0xE000 and high:
                            ch = struct.pack("<HH", high, c).decode("utf-16-le", "replace")
                            high = 0
                        else:
                            ch = chr(c)
                        b = ch.encode("utf-8", "replace")
                        out += b * max(1, r.wRepeatCount)
                    elif r.EventType == self.WINDOW_BUFFER_SIZE_EVENT:
                        resized = True
                if out:
                    try:
                        keys_sock.sendall(out)
                    except OSError:
                        return
                if resized:
                    try:
                        wake_sock.sendall(b"w")
                    except OSError:
                        return
            try:
                keys_sock.close()
            except OSError:
                pass

        threading.Thread(target=_run, name="vitals-win-console", daemon=True).start()


class Term:
    def __init__(self) -> None:
        self.fd_in = 0
        self.fd_out = 1
        # the terminal's mode before enter (restored by leave)
        self.saved: list | None = None  # type: ignore[type-arg]
        self._win: _WinConsole | None = _WinConsole() if util.IS_WINDOWS else None
        # mouse reporting wanted (on unless --no-mouse or `mouse = false`)
        self.mouse = False
        # mouse reporting is on now (leave turns it off)
        self.mouse_active = False
        # in the alternate screen with the raw mode set
        self.active = False

    def enter(self) -> None:
        if self._win is not None:
            self._win.enter()
            self.enter_tty(os.isatty(self.fd_out))
            return
        if os.isatty(self.fd_in):
            try:
                tio = termios.tcgetattr(self.fd_in)
                self.saved = [x[:] if isinstance(x, list) else x for x in tio]
            except termios.error:
                self.saved = None
        self.enter_tty(os.isatty(self.fd_out))

    def enter_tty(self, out_tty: bool) -> None:
        """Raw mode, alternate screen, hidden cursor and (on a terminal, when
        wanted) mouse reporting. Also used on SIGCONT: the saved mode stays
        the one from before the first enter."""
        if self._win is None and self.saved is not None:
            tio: list[Any] = [x[:] if isinstance(x, list) else x for x in self.saved]
            tio[3] &= ~(termios.ICANON | termios.ECHO)
            tio[6][termios.VMIN] = 1
            tio[6][termios.VTIME] = 0
            try:
                termios.tcsetattr(self.fd_in, termios.TCSAFLUSH, tio)
            except termios.error:
                pass
        self.mouse_active = self.mouse and out_tty
        self.active = True
        try:
            util.write_all(self.fd_out, SCREEN_ON + (MOUSE_ON if self.mouse_active else b""))
        except OSError:
            pass

    def leave(self) -> None:
        """Undo enter: mouse reporting off first (so a terminal never stays
        in mouse mode), then the main screen, the cursor and the saved mode.
        Also used from the signal paths; a second call writes nothing."""
        if not self.active:
            return
        data = (MOUSE_OFF if self.mouse_active else b"") + SCREEN_OFF
        self.mouse_active = False
        self.active = False
        try:
            util.write_all(self.fd_out, data)
        except OSError:
            pass
        if self._win is not None:
            self._win.leave()
            return
        if self.saved is not None:
            try:
                termios.tcsetattr(self.fd_in, termios.TCSAFLUSH, self.saved)
            except termios.error:
                pass

    def size(self) -> tuple[int, int]:
        if self._win is not None:
            sz = self._win.size()
            if sz is not None:
                return sz
            try:
                ts = os.get_terminal_size(self.fd_out)
                if ts.columns > 0 and ts.lines > 0:
                    return ts.columns, ts.lines
            except OSError:
                pass
            return 80, 24
        try:
            r = fcntl.ioctl(self.fd_out, termios.TIOCGWINSZ, b"\0" * 8)
            rows, cols = struct.unpack("HHHH", r)[:2]
            if cols > 0 and rows > 0:
                return cols, rows
        except OSError:
            pass
        return 80, 24
