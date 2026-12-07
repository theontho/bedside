"""Smart plug (Shelly Gen2+/Gen1, Tasmota) -> p.wall, polled on a thread."""
from __future__ import annotations

import socket
import threading
import time

from . import proto, util
from .config import Plug as PlugCfg
from .config import parse_float
from .series import Registry, Sample

SHELLY, SHELLY1, TASMOTA = 0, 1, 2


class Plug:
    def __init__(self, cfg: PlugCfg, reg: Registry) -> None:
        url = cfg.url
        if url.startswith("http://"):
            url = url[7:]
        if url.startswith("https://"):
            raise ValueError("HttpsUnsupported")
        i = url.find("/")
        if i >= 0:
            url = url[:i]
        if not url or len(url) > 200:
            raise ValueError("BadUrl")
        has_port = ":" in url and url[0] != "["
        self.hostport = url if has_port else url + ":80"
        self.hostname = url[: url.rfind(":")] if has_port else url
        self.kind = TASMOTA if cfg.kind == "tasmota" else SHELLY1 if cfg.kind == "shelly1" else SHELLY
        self.channel = cfg.channel
        self.interval_s = max(cfg.interval, 1)
        self.id = reg.add("p.wall", 10)
        self.watts = 0.0
        self.stamp_ns = 0
        self.stop = threading.Event()
        self.thread: threading.Thread | None = None

    def close(self) -> None:
        self.stop.set()
        if self.thread is not None:
            self.thread.join()

    def sample(self, s: Sample) -> None:
        if self.thread is None:
            self.thread = threading.Thread(target=self._poll, daemon=True)
            self.thread.start()
        st = self.stamp_ns
        if st == 0 or time.monotonic_ns() - st > 3 * self.interval_s * 1_000_000_000:
            return
        s.set_f(self.id, 10, self.watts)

    def _poll(self) -> None:
        fails = 0
        while not self.stop.is_set():
            t0 = time.monotonic_ns()
            w = self._read_once()
            if w is not None:
                self.watts = w
                self.stamp_ns = time.monotonic_ns()
                fails = 0
            else:
                fails += 1
                if self.kind == SHELLY and fails >= 3:
                    self.kind = SHELLY1
            period = self.interval_s * min(fails + 1, 15)
            left = period - (time.monotonic_ns() - t0) / 1e9
            if left > 0:
                self.stop.wait(left)

    def _read_once(self) -> float | None:
        path = {SHELLY: f"/rpc/Switch.GetStatus?id={self.channel}", SHELLY1: f"/meter/{self.channel}",
                TASMOTA: "/cm?cmnd=Status%208"}[self.kind]
        body = http_get(self.hostport, self.hostname, path)
        return None if body is None else parse_power(self.kind, body)


def http_get(hostport: str, hostname: str, path: str) -> bytes | None:
    try:
        s = proto.connect(hostport)
    except proto.ProtoError:
        return None
    try:
        s.settimeout(3)
        s.sendall(f"GET {path} HTTP/1.0\r\nHost: {hostname}\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n".encode())
        parts = []
        n = 0
        while n < 16384:
            k = s.recv(16384 - n)
            if not k:
                break
            parts.append(k)
            n += len(k)
    except (OSError, socket.timeout):
        return None
    finally:
        s.close()
    resp = b"".join(parts)
    if not resp.startswith(b"HTTP/1.") or len(resp) < 12 or resp[9] != 0x32:
        return None
    e = resp.find(b"\r\n\r\n")
    return None if e < 0 else resp[e + 4:]


def parse_power(kind: int, body: bytes) -> float | None:
    key = {SHELLY: b'"apower"', SHELLY1: b'"power"', TASMOTA: b'"Power"'}[kind]
    at = body.find(key)
    if at < 0:
        return None
    i = at + len(key)
    while i < len(body) and body[i] in b" :":
        i += 1
    j = i
    while j < len(body) and body[j] in b"0123456789.-eE+":
        j += 1
    v = parse_float(body[i:j].decode())
    if v is None or not (v == v and abs(v) != float("inf")) or v < 0 or v > 100_000:
        return None
    return v


_ = util
