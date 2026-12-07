"""vitals wire protocol (docs/PROTOCOL.md) for the parity harness: frame
encoding/decoding and a tiny blocking client. Python 3 stdlib only."""
import socket
import struct

NONE = -2147483648


def frame(ty, payload=b""):
    if isinstance(ty, str):
        ty = ord(ty)
    return struct.pack("<IB", len(payload) + 1, ty) + payload


def str16(s):
    if isinstance(s, str):
        s = s.encode("utf-8", "surrogateescape")
    s = s[:65535]
    return struct.pack("<H", len(s)) + s


def query(start, end, step, names):
    p = struct.pack("<qqIH", start, end, step, len(names))
    for n in names:
        p += str16(n)
    return frame("q", p)


def directory(gen, entries):
    p = struct.pack("<IH", gen, len(entries))
    for name, scale in entries:
        p += str16(name) + struct.pack("<I", scale)
    return p


def live(t, vals):
    return struct.pack("<qH", t, len(vals)) + b"".join(struct.pack("<i", v) for v in vals)


def result(start, step, nb, tier, series):
    """series: list of (name, scale, [(n, min, avg, max)] * nb)."""
    p = struct.pack("<qII", start, step, nb) + str16(tier) + struct.pack("<H", len(series))
    for name, scale, buckets in series:
        p += str16(name) + struct.pack("<I", scale)
        p += b"".join(struct.pack("<iiii", *b) for b in buckets)
    return p


class Reader:
    def __init__(self, b):
        self.b, self.i = b, 0

    def take(self, n):
        if self.i + n > len(self.b):
            raise ValueError("short")
        v = self.b[self.i:self.i + n]
        self.i += n
        return v

    def u(self, fmt):
        return struct.unpack("<" + fmt, self.take(struct.calcsize(fmt)))[0]

    def s16(self):
        return self.take(self.u("H")).decode("utf-8", "surrogateescape")


def parse_directory(p):
    r = Reader(p)
    gen, n = r.u("I"), r.u("H")
    return gen, [(r.s16(), r.u("I")) for _ in range(n)]


def parse_live(p):
    r = Reader(p)
    t, n = r.u("q"), r.u("H")
    return t, [r.u("i") for _ in range(n)]


def parse_query(p):
    r = Reader(p)
    start, end, step, n = r.u("q"), r.u("q"), r.u("I"), r.u("H")
    return start, end, step, [r.s16() for _ in range(n)]


def parse_result(p):
    r = Reader(p)
    start, step, nb = r.u("q"), r.u("I"), r.u("I")
    tier, ns = r.s16(), r.u("H")
    series = []
    for _ in range(ns):
        name, scale = r.s16(), r.u("I")
        series.append((name, scale, [struct.unpack("<iiii", r.take(16)) for _ in range(nb)]))
    return start, step, nb, tier, series


class Client:
    """Blocking client: connect('unix:/path' | '/path' | 'host:port')."""

    def __init__(self, addr, timeout=5.0):
        if addr.startswith("unix:"):
            addr = addr[5:]
        if addr.startswith("/") or addr.startswith("."):
            self.s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.s.settimeout(timeout)
            self.s.connect(addr)
        else:
            host, _, port = addr.rpartition(":")
            self.s = socket.create_connection((host.strip("[]"), int(port or 7777)), timeout=timeout)
            self.s.settimeout(timeout)
        self.buf = b""

    def send(self, data):
        self.s.sendall(data)

    def recv_frame(self):
        while True:
            if len(self.buf) >= 4:
                n = struct.unpack("<I", self.buf[:4])[0]
                if len(self.buf) >= 4 + n:
                    f = self.buf[4:4 + n]
                    self.buf = self.buf[4 + n:]
                    return chr(f[0]), f[1:]
            d = self.s.recv(1 << 16)
            if not d:
                raise EOFError("closed")
            self.buf += d

    def await_type(self, want):
        while True:
            ty, p = self.recv_frame()
            if ty == want:
                return p
            if ty == "E":
                raise RuntimeError("server error: " + p.decode(errors="replace"))

    def close(self):
        try:
            self.s.close()
        except OSError:
            pass
