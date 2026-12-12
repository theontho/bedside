"""Daemon wire protocol (read-only); docs/PROTOCOL.md.

Frame: u32 LE length N, then N bytes: u8 type, payload. Strings: u16 LE length + bytes.
"""
from __future__ import annotations

import errno
import os
import sys
import select
import socket
import struct
from array import array
from dataclasses import dataclass

from . import util
from .codec import Corrupt, Reader, dec, enc
from .util import I32_MAX, I32_MIN, round_half_away, sane_time, sat_i64

MAX_FRAME = 16 << 20
VERSION = 1
PORT_DEFAULT = 7786  # vitals uses 7777; vitals-py runs beside it
NONE = I32_MIN

REQ_INFO, REQ_SUBSCRIBE, REQ_QUERY, REQ_JOBS, REQ_JOB_SERIES = b"i", b"s", b"q", b"j", b"k"
R_INFO, R_DIR, R_LIVE, R_RESULT, R_JOBS, R_ERR = ord("I"), ord("D"), ord("L"), ord("R"), ord("J"), ord("E")
R_PROCS, R_SENSORS = ord("P"), ord("N")


class ProtoError(Exception):
    pass


class ServerError(ProtoError):
    pass


class BadRange(ProtoError):
    def __init__(self) -> None:
        super().__init__("BadRange")


class TooLarge(ProtoError):
    def __init__(self) -> None:
        super().__init__("TooLarge")


def check_query(start: int, stop: int, step: int, names: list[str]) -> None:
    """Validate a query before any arithmetic on it (proto.zig checkQuery).
    Every field comes from the socket or the TCP port, so extreme times must
    not overflow, and the answer must fit in one frame. The CLI applies the
    same rule when it reads the data files itself."""
    if not sane_time(start) or not sane_time(stop) or stop <= start:
        raise BadRange()
    span = stop - start
    st = max(step, 1)
    if span // st > 200_000:
        raise BadRange()
    nb = -(-span // st)
    size = 1 + 8 + 4 + 4 + 2 + 3 + 2
    for nm in names:
        size += 2 + len(nm.encode("utf-8", "surrogateescape")) + 4 + nb * 16
    if size > MAX_FRAME:
        raise TooLarge()


class Closed(ProtoError):
    pass


class Timeout(ProtoError):
    pass


def frame(ty: int, payload: bytes | bytearray = b"") -> bytes:
    return struct.pack("<IB", len(payload) + 1, ty) + bytes(payload)


def begin(b: bytearray, ty: int) -> int:
    at = len(b)
    b += struct.pack("<IB", 0, ty)
    return at


def end(b: bytearray, at: int) -> None:
    struct.pack_into("<I", b, at, len(b) - at - 4)


def str16(b: bytearray, s: str | bytes) -> None:
    raw = enc(s) if isinstance(s, str) else s
    raw = raw[:65535]
    b += struct.pack("<H", len(raw))
    b += raw


def read_str16(r: Reader) -> str:
    return dec(r.take(r.u16()))


def clamp32(v: int) -> int:
    return I32_MIN + 1 if v < I32_MIN + 1 else (I32_MAX if v > I32_MAX else v)


def encode_result(b: bytearray, res: object) -> None:
    """Encode a store.Result as an 'R' frame."""
    from .store import Result
    assert isinstance(res, Result)
    at = begin(b, R_RESULT)
    b += struct.pack("<qII", res.start, res.step, res.nb)
    str16(b, res.tier)
    b += struct.pack("<H", len(res.series))
    nb = res.nb
    lo = I32_MIN + 1
    empty = array("i", (0, NONE, NONE, NONE))
    for s in res.series:
        str16(b, s.name)
        b += struct.pack("<I", 1 if s.scale == 0 else s.scale)
        sn = s.n[:nb]
        # 16 bytes a bucket, (n, min, avg, max); an empty one is
        # (0, NONE, NONE, NONE)
        idx = [i for i, n in enumerate(sn) if n]
        if 2 * len(idx) >= nb:
            # mostly filled: whole columns, NONE where empty
            q = array("i", bytes(16 * nb))
            q[0::4] = array("i", [n if n <= I32_MAX else I32_MAX for n in sn])
            q[1::4] = array("i", [(m if lo <= m <= I32_MAX else clamp32(m)) if n else NONE for n, m in zip(sn, s.mn)])
            q[2::4] = array("i", [_avg32(t, n) if n else NONE for n, t in zip(sn, s.sm)])
            q[3::4] = array("i", [(m if lo <= m <= I32_MAX else clamp32(m)) if n else NONE for n, m in zip(sn, s.mx)])
        else:
            # mostly empty: every bucket starts (0, NONE, NONE, NONE) and
            # the filled ones are stored in place
            q = empty * nb
            mn, mx, sm = s.mn, s.mx, s.sm
            for i in idx:
                n = sn[i]
                m1 = mn[i]
                m2 = mx[i]
                j = 4 * i
                q[j] = n if n <= I32_MAX else I32_MAX
                q[j + 1] = m1 if lo <= m1 <= I32_MAX else clamp32(m1)
                q[j + 2] = _avg32(sm[i], n)
                q[j + 3] = m2 if lo <= m2 <= I32_MAX else clamp32(m2)
        if _BIG_ENDIAN:
            q.byteswap()
        b += q.tobytes()
    end(b, at)


_BIG_ENDIAN = sys.byteorder == "big"


def _avg32(sm: float, n: int) -> int:
    """clamp32(sat_i64(round_half_away(sm / n))), the common case inline."""
    q = sm / float(n)
    if not (-1e18 < q < 1e18):
        return clamp32(sat_i64(round_half_away(q)))  # NaN, inf, huge
    a = -q if q < 0 else q
    i = int(a)
    if a - i >= 0.5:
        i += 1
    if q < 0:
        return -i if i < I32_MAX else I32_MIN + 1
    return i if i < I32_MAX else I32_MAX


@dataclass
class RSeries:
    name: str
    scale: int
    n: list[int]
    min: list[int]
    avg: list[int]
    max: list[int]


@dataclass
class RFrame:
    start: int
    step: int
    nb: int
    tier: str
    series: list[RSeries]

    def find(self, name: str) -> RSeries | None:
        for s in self.series:
            if s.name == name:
                return s
        return None


def decode_result(payload: bytes) -> RFrame:
    r = Reader(payload)
    start = r.i64()
    step = r.u32()
    nb = r.u32()
    tier = read_str16(r)
    ns = r.u16()
    out: list[RSeries] = []
    for _ in range(ns):
        name = read_str16(r)
        scale = r.u32()
        if nb * 16 > r.rest():
            raise Corrupt()
        p = r.skip(nb * 16)
        vals = struct.unpack_from("<%di" % (nb * 4), r.data, p)
        out.append(RSeries(name, scale, list(vals[0::4]), list(vals[1::4]), list(vals[2::4]), list(vals[3::4])))
    return RFrame(start, step, nb, tier, out)


def encode_query(start: int, stop: int, step: int, names: list[str]) -> bytes:
    b = bytearray()
    at = begin(b, ord("q"))
    b += struct.pack("<qqIH", start, stop, step, len(names))
    for n in names:
        str16(b, n)
    end(b, at)
    return bytes(b)


# ---------------------------------------------------------------- connections

def is_local_addr(addr: str) -> bool:
    """True when `addr` names a local Unix socket or Windows Named Pipe."""
    if util.IS_WINDOWS:
        from . import win_ipc
        return win_ipc.is_local_addr(addr)
    path = addr[5:] if addr.startswith("unix:") else addr
    return bool(path) and path[0] in "/."


def connect(addr: str, timeout_ms: int = 3000) -> socket.socket:
    """Connect to "unix:/path", "/path", "\\\\.\\pipe\\..." or "host:port" (default port 7786)."""
    if util.IS_WINDOWS and is_local_addr(addr):
        from . import win_ipc
        try:
            return win_ipc.connect_pipe(addr, timeout_ms=timeout_ms)
        except OSError:
            raise ProtoError("Connect")
    path = addr[5:] if addr.startswith("unix:") else addr
    if not util.IS_WINDOWS and path and path[0] in "/.":
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.connect(path)
        except OSError:
            s.close()
            raise ProtoError("Connect")
        return s
    host, port = addr, str(PORT_DEFAULT)
    i = addr.rfind(":")
    if i >= 0:
        host, port = addr[:i], addr[i + 1:]
    host = host.strip("[]")
    try:
        infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except (OSError, UnicodeError):
        raise ProtoError("Resolve")
    in_progress = (errno.EINPROGRESS, errno.EWOULDBLOCK, getattr(errno, "WSAEWOULDBLOCK", 10035))
    for fam, ty, pr, _, sa in infos:
        s = socket.socket(fam, ty, pr)
        s.setblocking(False)
        try:
            rc = s.connect_ex(sa)
            if rc == 0:
                s.setblocking(True)
                return s
            if rc in in_progress:
                pw = util.Poller()
                pw.register(s.fileno(), util.POLLOUT)
                w = pw.poll(timeout_ms)
                if w and s.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR) == 0:
                    s.setblocking(True)
                    return s
        except OSError:
            pass
        s.close()
    raise ProtoError("Connect")


class Conn:
    """Blocking frame reader for clients."""

    def __init__(self, sock: socket.socket) -> None:
        self.sock = sock
        self.fd = sock.fileno()
        self.buf = bytearray()
        self.start = 0
        # a write failed (EPIPE: the daemon closed first): the connection is
        # lost even if nothing has been read from it yet
        self.broken = False

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass

    def send(self, data: bytes | bytearray) -> None:
        try:
            self.sock.sendall(data)
        except OSError:
            self.broken = True
            raise

    def poll(self) -> tuple[int, bytes] | None:
        """Next complete buffered frame (type, payload), or None."""
        b = self.buf
        st = self.start
        if len(b) - st < 4:
            return None
        n = b[st] | (b[st + 1] << 8) | (b[st + 2] << 16) | (b[st + 3] << 24)
        if n == 0 or n > MAX_FRAME:
            raise Corrupt()
        if len(b) - st < 4 + n:
            return None
        self.start = st + 4 + n
        return b[st + 4], bytes(b[st + 5:st + 4 + n])

    def fill(self, timeout_ms: int) -> bool:
        """Read more bytes; False on EOF. Raises Timeout."""
        if self.start > 0:
            del self.buf[: self.start]
            self.start = 0
        # poll, not select: fds past FD_SETSIZE (the process scanner keeps
        # one per process open) must work
        p = util.Poller()
        p.register(self.fd, util.POLLIN)
        try:
            r = p.poll(timeout_ms if timeout_ms >= 0 else None)
        except InterruptedError:
            raise ProtoError("Interrupted")
        if not r:
            raise Timeout()
        try:
            data = self.sock.recv(262144)
        except OSError:
            return False
        if not data:
            return False
        self.buf += data
        return True

    def await_frame(self, want: int, timeout_ms: int) -> bytes:
        while True:
            while True:
                f = self.poll()
                if f is None:
                    break
                if f[0] == want:
                    return f[1]
                if f[0] == R_ERR:
                    from .util import eprint
                    eprint("vitals: server error: " + dec(f[1]) + "\n")
                    raise ServerError(dec(f[1]))
            if not self.fill(timeout_ms):
                raise Closed()
