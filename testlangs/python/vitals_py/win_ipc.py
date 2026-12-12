"""Native Windows local IPC via Win32 Named Pipes bridged to loopback sockets.

Modeled on src/win/pipe.rs:
- Accepts both `\\\\.\\pipe\\...` names and Unix-style file paths (mapped to a
  per-path named pipe `\\\\.\\pipe\\vitals-py-...`).
- Uses FILE_FLAG_FIRST_PIPE_INSTANCE so a second daemon fails immediately with
  PipeAlreadyRunning.
- Bridges each pipe connection to a loopback socketpair with two small daemon
  threads (overlapped ReadFile/WriteFile), so daemon.py, proto.py, tui/app.py
  and tui/fleet.py keep polling standard socket objects with util.Poller.
"""
from __future__ import annotations

import ctypes
from ctypes import wintypes
import socket
import threading
import time

PREFIX = "\\\\.\\pipe\\"

PIPE_ACCESS_DUPLEX = 0x00000003
FILE_FLAG_OVERLAPPED = 0x40000000
FILE_FLAG_FIRST_PIPE_INSTANCE = 0x00080000
PIPE_TYPE_BYTE = 0x00000000
PIPE_READMODE_BYTE = 0x00000000
PIPE_WAIT = 0x00000000
PIPE_REJECT_REMOTE_CLIENTS = 0x00000008
PIPE_UNLIMITED_INSTANCES = 255

GENERIC_READ = 0x80000000
GENERIC_WRITE = 0x40000000
OPEN_EXISTING = 3
SECURITY_SQOS_PRESENT = 0x00100000
SECURITY_IDENTIFICATION = 0x00010000

INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value
WAIT_OBJECT_0 = 0x00000000
INFINITE = 0xFFFFFFFF

ERROR_ACCESS_DENIED = 5
ERROR_BROKEN_PIPE = 109
ERROR_PIPE_BUSY = 231
ERROR_NO_DATA = 232
ERROR_PIPE_CONNECTED = 535
ERROR_OPERATION_ABORTED = 995
ERROR_IO_PENDING = 997

PIPE_BUF = 64 << 10
COPY_BUF = 32 << 10


class PipeAlreadyRunning(OSError):
    pass


def is_local_addr(addr: str) -> bool:
    """True when `addr` names a local socket/pipe rather than host:port."""
    if not addr:
        return False
    if addr.startswith("unix:"):
        return True
    if addr[: len(PREFIX)].lower() == PREFIX:
        return True
    if addr[0] in "/.\\":
        return True
    if len(addr) >= 3 and addr[0].isalpha() and addr[1] == ":" and addr[2] in "/\\":
        return True
    return False


def pipe_name(addr: str) -> str:
    """Normalize a local address or pipe path to `\\\\.\\pipe\\...`."""
    raw = addr[5:] if addr.startswith("unix:") else addr
    if raw[: len(PREFIX)].lower() == PREFIX:
        return raw
    sanitized = "".join("-" if c in "\\/:" else c for c in raw[:200])
    return f"{PREFIX}vitals-py-{sanitized}"


class _OVERLAPPED(ctypes.Structure):
    _fields_ = [
        ("Internal", ctypes.c_size_t),
        ("InternalHigh", ctypes.c_size_t),
        ("Offset", wintypes.DWORD),
        ("OffsetHigh", wintypes.DWORD),
        ("hEvent", wintypes.HANDLE),
    ]


_k32 = None


def _kernel32():  # type: ignore[no-untyped-def]
    global _k32
    if _k32 is not None:
        return _k32
    k = ctypes.WinDLL("kernel32", use_last_error=True)
    k.CreateNamedPipeW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.c_void_p,
    ]
    k.CreateNamedPipeW.restype = wintypes.HANDLE
    k.ConnectNamedPipe.argtypes = [wintypes.HANDLE, ctypes.POINTER(_OVERLAPPED)]
    k.ConnectNamedPipe.restype = wintypes.BOOL
    k.DisconnectNamedPipe.argtypes = [wintypes.HANDLE]
    k.DisconnectNamedPipe.restype = wintypes.BOOL
    k.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.c_void_p,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    k.CreateFileW.restype = wintypes.HANDLE
    k.WaitNamedPipeW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
    k.WaitNamedPipeW.restype = wintypes.BOOL
    k.ReadFile.argtypes = [
        wintypes.HANDLE,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        ctypes.POINTER(_OVERLAPPED),
    ]
    k.ReadFile.restype = wintypes.BOOL
    k.WriteFile.argtypes = [
        wintypes.HANDLE,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        ctypes.POINTER(_OVERLAPPED),
    ]
    k.WriteFile.restype = wintypes.BOOL
    k.CreateEventW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.BOOL, wintypes.LPCWSTR]
    k.CreateEventW.restype = wintypes.HANDLE
    k.SetEvent.argtypes = [wintypes.HANDLE]
    k.SetEvent.restype = wintypes.BOOL
    k.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    k.WaitForSingleObject.restype = wintypes.DWORD
    k.WaitForMultipleObjects.argtypes = [
        wintypes.DWORD,
        ctypes.POINTER(wintypes.HANDLE),
        wintypes.BOOL,
        wintypes.DWORD,
    ]
    k.WaitForMultipleObjects.restype = wintypes.DWORD
    k.CancelIoEx.argtypes = [wintypes.HANDLE, ctypes.POINTER(_OVERLAPPED)]
    k.CancelIoEx.restype = wintypes.BOOL
    k.GetOverlappedResult.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(_OVERLAPPED),
        ctypes.POINTER(wintypes.DWORD),
        wintypes.BOOL,
    ]
    k.GetOverlappedResult.restype = wintypes.BOOL
    k.CloseHandle.argtypes = [wintypes.HANDLE]
    k.CloseHandle.restype = wintypes.BOOL
    _k32 = k
    return k


class _SharedHandle:
    """Reference-counted Win32 HANDLE closed when the last owner releases it."""

    def __init__(self, handle: int, refs: int = 1) -> None:
        self.h = handle
        self._refs = refs
        self._lock = threading.Lock()

    def release(self) -> None:
        h = None
        with self._lock:
            self._refs -= 1
            if self._refs == 0 and self.h:
                h = self.h
                self.h = 0
        if h:
            _kernel32().CloseHandle(h)


def _create_event() -> int:
    k = _kernel32()
    ev = k.CreateEventW(None, True, False, None)
    if not ev:
        err = ctypes.get_last_error()
        raise OSError(err, f"CreateEventW failed ({err})")
    return int(ev)


def _pipe_io(pipe_h: int, ev_h: int, stop_h: int, is_read: bool, buf: ctypes.Array, length: int) -> int:
    k = _kernel32()
    ov = _OVERLAPPED()
    ov.hEvent = ev_h
    if is_read:
        ok = k.ReadFile(pipe_h, buf, length, None, ctypes.byref(ov))
    else:
        ok = k.WriteFile(pipe_h, buf, length, None, ctypes.byref(ov))
    if not ok:
        err = ctypes.get_last_error()
        if err != ERROR_IO_PENDING:
            raise OSError(err, f"pipe {'read' if is_read else 'write'} failed ({err})")
        hs = (wintypes.HANDLE * 2)(ev_h, stop_h)
        wait = k.WaitForMultipleObjects(2, hs, False, INFINITE)
        if wait != WAIT_OBJECT_0:
            k.CancelIoEx(pipe_h, ctypes.byref(ov))
    n = wintypes.DWORD(0)
    if not k.GetOverlappedResult(pipe_h, ctypes.byref(ov), ctypes.byref(n), True):
        err = ctypes.get_last_error()
        raise OSError(err, f"GetOverlappedResult failed ({err})")
    return int(n.value)


def _bridge(pipe_h: int, sock: socket.socket) -> None:
    """Bridge `pipe_h` <-> `sock` with two daemon threads, closing both on EOF."""
    k = _kernel32()
    pipe = _SharedHandle(pipe_h, refs=2)
    stop = _SharedHandle(_create_event(), refs=2)
    sock.settimeout(2.0)

    def pipe_to_sock() -> None:
        ev = _create_event()
        try:
            buf = (ctypes.c_char * COPY_BUF)()
            while True:
                try:
                    n = _pipe_io(pipe.h, ev, stop.h, True, buf, COPY_BUF)
                except OSError:
                    break
                if n == 0:
                    break
                try:
                    sock.sendall(memoryview(buf)[:n])
                except OSError:
                    break
        finally:
            try:
                sock.shutdown(socket.SHUT_WR)
            except OSError:
                pass
            k.SetEvent(stop.h)
            k.CloseHandle(ev)
            pipe.release()
            stop.release()

    def sock_to_pipe() -> None:
        ev = _create_event()
        try:
            while True:
                try:
                    data = sock.recv(COPY_BUF)
                except socket.timeout:
                    if k.WaitForSingleObject(stop.h, 0) == WAIT_OBJECT_0:
                        break
                    continue
                except OSError:
                    break
                if not data:
                    break
                off = 0
                mv = memoryview(data)
                failed = False
                while off < len(data):
                    chunk = bytes(mv[off:])
                    cbuf = ctypes.create_string_buffer(chunk, len(chunk))
                    try:
                        n = _pipe_io(pipe.h, ev, stop.h, False, cbuf, len(chunk))
                    except OSError:
                        failed = True
                        break
                    if n <= 0:
                        failed = True
                        break
                    off += n
                if failed:
                    break
        finally:
            k.SetEvent(stop.h)
            try:
                sock.close()
            except OSError:
                pass
            k.CloseHandle(ev)
            pipe.release()
            stop.release()

    t1 = threading.Thread(target=pipe_to_sock, name="vitals-pipe-in", daemon=True)
    t2 = threading.Thread(target=sock_to_pipe, name="vitals-pipe-out", daemon=True)
    t1.start()
    t2.start()


def _create_pipe_instance(name: str, first: bool) -> int:
    k = _kernel32()
    open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED
    if first:
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE
    pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS
    h = k.CreateNamedPipeW(
        name,
        open_mode,
        pipe_mode,
        PIPE_UNLIMITED_INSTANCES,
        PIPE_BUF,
        PIPE_BUF,
        0,
        None,
    )
    if h == INVALID_HANDLE_VALUE or not h:
        err = ctypes.get_last_error()
        if first and err in (ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY):
            raise PipeAlreadyRunning(err, f"Named pipe already in use: {name}")
        raise OSError(err, f"CreateNamedPipeW({name}) failed ({err})")
    return int(h)


class PipeListener:
    """Socket-like listener backed by a Windows Named Pipe + loopback bridge."""

    def __init__(self, addr: str) -> None:
        self.addr = addr
        self.name = pipe_name(addr)
        first_pipe = _create_pipe_instance(self.name, first=True)
        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            self._srv.bind(("127.0.0.1", 0))
            self._srv.listen(64)
            self._srv.setblocking(False)
            self._srv_addr = self._srv.getsockname()
            self._stop_ev = _create_event()
        except Exception:
            _kernel32().CloseHandle(first_pipe)
            self._srv.close()
            raise
        self._closed = False
        self._thread = threading.Thread(
            target=self._accept_loop,
            args=(first_pipe,),
            name="vitals-pipe-accept",
            daemon=True,
        )
        self._thread.start()

    def _accept_loop(self, pipe_h: int) -> None:
        k = _kernel32()
        ev = _create_event()
        try:
            while not self._closed:
                ov = _OVERLAPPED()
                ov.hEvent = ev
                ok = k.ConnectNamedPipe(pipe_h, ctypes.byref(ov))
                if not ok:
                    err = ctypes.get_last_error()
                    if err == ERROR_PIPE_CONNECTED:
                        pass
                    elif err == ERROR_IO_PENDING:
                        hs = (wintypes.HANDLE * 2)(ev, self._stop_ev)
                        wait = k.WaitForMultipleObjects(2, hs, False, INFINITE)
                        if wait != WAIT_OBJECT_0:
                            k.CancelIoEx(pipe_h, ctypes.byref(ov))
                            n = wintypes.DWORD(0)
                            k.GetOverlappedResult(pipe_h, ctypes.byref(ov), ctypes.byref(n), True)
                            k.CloseHandle(pipe_h)
                            pipe_h = 0
                            break
                        n = wintypes.DWORD(0)
                        if not k.GetOverlappedResult(pipe_h, ctypes.byref(ov), ctypes.byref(n), True):
                            k.CloseHandle(pipe_h)
                            pipe_h = 0
                            if self._closed:
                                break
                            try:
                                pipe_h = _create_pipe_instance(self.name, first=False)
                            except OSError:
                                break
                            continue
                    else:
                        k.CloseHandle(pipe_h)
                        pipe_h = 0
                        break
                # Connected: hand off `pipe_h` to a bridge and immediately open the next instance
                accepted = pipe_h
                pipe_h = 0
                try:
                    pipe_h = _create_pipe_instance(self.name, first=False)
                except OSError:
                    pipe_h = 0
                try:
                    bs = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                    bs.connect(self._srv_addr)
                    _bridge(accepted, bs)
                except OSError:
                    k.CloseHandle(accepted)
                if not pipe_h:
                    break
        finally:
            if pipe_h:
                k.CloseHandle(pipe_h)
            k.CloseHandle(ev)

    def fileno(self) -> int:
        return self._srv.fileno()

    def setblocking(self, flag: bool) -> None:
        self._srv.setblocking(flag)

    def accept(self) -> tuple[socket.socket, tuple[str, int]]:
        return self._srv.accept()

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        k = _kernel32()
        k.SetEvent(self._stop_ev)
        self._thread.join(timeout=1.0)
        try:
            self._srv.close()
        except OSError:
            pass
        k.CloseHandle(self._stop_ev)


def connect_pipe(addr: str, timeout_ms: int = 3000) -> socket.socket:
    """Connect to a Windows Named Pipe and return a bridged loopback socket."""
    k = _kernel32()
    name = pipe_name(addr)
    deadline = time.monotonic() + max(timeout_ms, 100) / 1000.0
    flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION
    while True:
        h = k.CreateFileW(
            name,
            GENERIC_READ | GENERIC_WRITE,
            0,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
        if h != INVALID_HANDLE_VALUE and h:
            break
        err = ctypes.get_last_error()
        if err == ERROR_PIPE_BUSY:
            rem_ms = int((deadline - time.monotonic()) * 1000)
            if rem_ms > 0:
                k.WaitNamedPipeW(name, min(rem_ms, 500))
                continue
        raise OSError(err, f"CreateFileW({name}) failed ({err})")

    s_app, s_bridge = socket.socketpair()
    try:
        _bridge(int(h), s_bridge)
    except Exception:
        k.CloseHandle(int(h))
        s_app.close()
        s_bridge.close()
        raise
    return s_app
