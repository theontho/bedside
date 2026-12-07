"""`vitals daemon`: sample every interval, append to the store, serve the
read-only API on a Unix socket and optional TCP listeners."""
from __future__ import annotations

import errno
import fcntl
import os
import select
import signal
import socket
import struct
from typing import Any

from . import VERSION, proto, util
from .codec import MISSING, Corrupt, Reader
from .config import Config
from .db import Db
from .series import Registry, Sample
from .util import I32_MAX, zfmt

MAX_CLIENTS = 64
MAX_OUT = 8 << 20
_stop = False


def _on_signal(_sig: int, _frm: Any) -> None:
    global _stop
    _stop = True


def install_signals() -> None:
    signal.signal(signal.SIGTERM, _on_signal)
    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGPIPE, signal.SIG_IGN)


class AlreadyRunning(Exception):
    pass


class BadRange(Exception):
    pass


class TooLarge(Exception):
    pass


class Client:
    __slots__ = ("sock", "fd", "inb", "out", "subscribed", "dir_gen", "tcp", "dead")

    def __init__(self, sock: socket.socket, tcp: bool) -> None:
        self.sock = sock
        self.fd = sock.fileno()
        self.inb = bytearray()
        self.out = bytearray()
        self.subscribed = False
        self.dir_gen = 0xFFFFFFFF
        self.tcp = tcp
        self.dead = False


def check_query(start: int, stop: int, step: int, names: list[str]) -> None:
    """Validate a client's query before any arithmetic on it."""
    if not util.sane_time(start) or not util.sane_time(stop) or stop <= start:
        raise BadRange()
    span = stop - start
    st = max(step, 1)
    if span // st > 200_000:
        raise BadRange()
    nb = -(-span // st)
    size = 1 + 8 + 4 + 4 + 2 + 3 + 2
    for nm in names:
        size += 2 + len(nm.encode("utf-8", "surrogateescape")) + 4 + nb * 16
    if size > proto.MAX_FRAME:
        raise TooLarge()


class Server:
    def __init__(self) -> None:
        self.listeners: list[tuple[socket.socket, bool]] = []
        self.clients: list[Client] = []
        self.socket_path = ""

    def listen_unix(self, path: str) -> None:
        try:
            s = proto.connect(path)
        except proto.ProtoError:
            pass
        else:
            s.close()
            raise AlreadyRunning()
        try:
            os.unlink(path)
        except OSError:
            pass
        i = path.rfind("/")
        if i > 0:
            util.mkdirp(path[:i])
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.bind(path)
            os.chmod(path, 0o600)
            s.listen(16)
        except OSError:
            s.close()
            raise
        s.setblocking(False)
        self.listeners.append((s, False))
        self.socket_path = path

    def listen_tcp(self, addr: str) -> None:
        host, port = addr, str(proto.PORT_DEFAULT)
        i = addr.rfind(":")
        if i >= 0:
            host, port = addr[:i], addr[i + 1:]
        host = host.strip("[]")
        infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM,
                                   flags=socket.AI_PASSIVE | socket.AI_NUMERICHOST)
        fam, ty, pr, _, sa = infos[0]
        s = socket.socket(fam, ty, pr)
        try:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind(sa)
            s.listen(16)
        except OSError:
            s.close()
            raise
        s.setblocking(False)
        self.listeners.append((s, True))

    def close(self) -> None:
        for s, _ in self.listeners:
            s.close()
        for c in self.clients:
            c.sock.close()
        self.clients.clear()
        if self.socket_path:
            try:
                os.unlink(self.socket_path)
            except OSError:
                pass

    def accept(self, ls: socket.socket, tcp: bool) -> None:
        while True:
            try:
                cs, _ = ls.accept()
            except OSError:
                return
            if len(self.clients) >= MAX_CLIENTS:
                cs.close()
                continue
            cs.setblocking(False)
            self.clients.append(Client(cs, tcp))

    @staticmethod
    def flush_client(cl: Client) -> None:
        while cl.out:
            try:
                n = os.write(cl.fd, cl.out)
            except BlockingIOError:
                break
            except InterruptedError:
                break
            except OSError:
                cl.dead = True
                return
            del cl.out[:n]
        if len(cl.out) > MAX_OUT:
            cl.dead = True

    def reap(self) -> None:
        if any(c.dead for c in self.clients):
            keep = []
            for c in self.clients:
                if c.dead:
                    c.sock.close()
                else:
                    keep.append(c)
            self.clients = keep


class Daemon:
    def __init__(self, cfg: Config) -> None:
        self.cfg = cfg
        self.reg = Registry()
        self.sample = Sample()
        self.server = Server()
        self.info = b""
        self.host = util.hostname()
        self.ticks = 0
        self.sample_ns_total = 0
        self.pending_listen: list[str] = []
        util.mkdirp(cfg.data_dir)
        self.lock_fd = os.open(f"{cfg.data_dir}/lock", os.O_RDWR | os.O_CREAT | os.O_CLOEXEC, 0o600)
        try:
            fcntl.flock(self.lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            raise AlreadyRunning()
        self.db = Db(cfg.data_dir, cfg.tiers, self.reg)
        self.db.sync_every_ns = cfg.fsync_seconds * 1_000_000_000
        from .collect import Collector
        self.col = Collector(self.reg)
        self.plug = None
        if cfg.plug.url:
            try:
                from .plug import Plug
                self.plug = Plug(cfg.plug, self.reg)
            except ValueError:
                self.plug = None
        self.jobs = None
        if util.IS_LINUX and cfg.jobs:
            from .jobs import Tracker
            self.jobs = Tracker(cfg, self.col)

    def close(self) -> None:
        self.db.close()
        if self.jobs is not None:
            self.jobs.close()
        if self.plug is not None:
            self.plug.close()
        self.server.close()
        self.col.close()
        self.db.close_fd()
        os.close(self.lock_fd)

    def build_info(self) -> None:
        b = bytearray(f"host={self.host}\nversion={VERSION}\nproto={proto.VERSION}\ninterval={self.cfg.interval}\nsource=daemon\n".encode())
        self.col.info(b)
        c = self.cfg
        if c.price_per_kwh is not None:
            b += f"price_per_kwh={zfmt(c.price_per_kwh)}\ncurrency={c.currency}\n".encode()
        b += f"baseline_watts={zfmt(c.baseline_watts)}\npsu_efficiency={zfmt(c.psu_efficiency)}\n".encode()
        if self.jobs is not None:
            b += b"jobs=1\n"
        self.info = bytes(b)

    def run(self) -> None:
        now = util.now()
        self.db.recover(now)
        try:
            self.server.listen_unix(self.cfg.socket)
        except AlreadyRunning:
            util.eprint(f"vitals: cannot listen on {self.cfg.socket}: AlreadyRunning\n")
            raise
        except OSError as e:
            util.eprint(f"vitals: cannot listen on {self.cfg.socket}: {e}\n")
        for addr in self.cfg.listen:
            try:
                self.server.listen_tcp(addr)
            except (OSError, IndexError) as e:
                util.eprint(f"vitals: cannot listen on {addr}: {e}; retrying every 30 s\n")
                self.pending_listen.append(addr)
        self.last_listen_try_ns = util.mono_ns()
        self.sample.reset(self.reg.count(), now)
        self.col.sample(self.sample)
        self.build_info()
        self.last_info_ns = util.mono_ns()
        iv_ns = self.cfg.interval * 1_000_000_000
        next_ns = util.now_ns() // iv_ns * iv_ns + iv_ns
        poller = select.poll()
        registered: dict[int, int] = {}
        while not _stop:
            wait_ns = next_ns - util.now_ns()
            if wait_ns <= 0:
                t = next_ns // 1_000_000_000
                try:
                    self.tick(t)
                except Exception as e:  # noqa: BLE001 - one bad tick must not stop the daemon
                    util.eprint(f"vitals: tick failed: {e!r}\n")
                next_ns += iv_ns
                behind = util.now_ns() - next_ns
                if behind > 0:
                    next_ns += behind // iv_ns * iv_ns + iv_ns
                continue
            # (re)register fds; poll objects keep registrations
            want: dict[int, int] = {}
            for s, _ in self.server.listeners:
                want[s.fileno()] = select.POLLIN
            for cl in self.server.clients:
                want[cl.fd] = select.POLLIN | (select.POLLOUT if cl.out else 0)
            for fd in list(registered):
                if fd not in want:
                    poller.unregister(fd)
                    del registered[fd]
            for fd, ev in want.items():
                if registered.get(fd) != ev:
                    if fd in registered:
                        poller.modify(fd, ev)
                    else:
                        poller.register(fd, ev)
                    registered[fd] = ev
            ms = min(wait_ns // 1_000_000 + 1, 1000)
            try:
                events = poller.poll(ms)
            except InterruptedError:
                continue
            if not events:
                continue
            lmap = {s.fileno(): (s, tcp) for s, tcp in self.server.listeners}
            cmap = {cl.fd: cl for cl in self.server.clients}
            for fd, ev in events:
                if fd in lmap:
                    if ev & select.POLLIN:
                        self.server.accept(*lmap[fd])
                    continue
                clo = cmap.get(fd)
                if clo is None:
                    continue
                if ev & (select.POLLIN | select.POLLHUP | select.POLLERR):
                    self.read_client(clo)
                if ev & select.POLLOUT and not clo.dead:
                    Server.flush_client(clo)
            for fd in [c.fd for c in self.server.clients if c.dead]:
                if fd in registered:
                    poller.unregister(fd)
                    del registered[fd]
            self.server.reap()
        self.db.sync()

    def tick(self, t: int) -> None:
        t0 = util.mono_ns()
        self.sample.reset(self.reg.count(), t)
        self.col.sample(self.sample)
        if self.plug is not None:
            self.plug.sample(self.sample)
        if self.jobs is not None:
            try:
                self.jobs.tick(t, self.col)
            except Exception as e:  # noqa: BLE001
                util.eprint(f"vitals: jobs: {e!r}\n")
        self.db.append(t, self.sample.vals)
        self.sample_ns_total += util.mono_ns() - t0
        self.ticks += 1
        mono = util.mono_ns()
        if self.pending_listen and mono - self.last_listen_try_ns >= 30_000_000_000:
            self.last_listen_try_ns = mono
            for addr in list(self.pending_listen):
                try:
                    self.server.listen_tcp(addr)
                except (OSError, IndexError):
                    continue
                util.eprint(f"vitals: now listening on {addr}\n")
                self.pending_listen.remove(addr)
        if mono - self.last_info_ns > 60_000_000_000:
            try:
                self.build_info()
            except Exception:  # noqa: BLE001
                pass
            self.last_info_ns = mono
        live: bytes | None = None
        for cl in self.server.clients:
            if not cl.subscribed or cl.dead:
                continue
            if cl.dir_gen != self.reg.generation:
                self.write_directory(cl.out)
                cl.dir_gen = self.reg.generation
            if live is None:
                b = bytearray()
                self.write_live(b)
                live = bytes(b)
            cl.out += live
            Server.flush_client(cl)
        self.server.reap()

    def write_directory(self, b: bytearray) -> None:
        at = proto.begin(b, proto.R_DIR)
        b += struct.pack("<IH", self.reg.generation, self.reg.count())
        for name, scale in zip(self.reg.names, self.reg.scales):
            proto.str16(b, name)
            b += struct.pack("<I", scale)
        proto.end(b, at)

    def write_live(self, b: bytearray) -> None:
        vals = self.sample.vals
        lo = util.I32_MIN + 1
        out = [proto.NONE if v == MISSING else (lo if v < lo else (I32_MAX if v > I32_MAX else v)) for v in vals]
        at = proto.begin(b, proto.R_LIVE)
        b += struct.pack("<qH%di" % len(out), self.sample.t, len(out), *out)
        proto.end(b, at)

    def read_client(self, cl: Client) -> None:
        while True:
            try:
                data = os.read(cl.fd, 16384)
            except (BlockingIOError, InterruptedError):
                break
            except OSError:
                cl.dead = True
                return
            if not data:
                cl.dead = True
                return
            cl.inb += data
            if len(cl.inb) > 1 << 20:
                cl.dead = True
                return
        inb = cl.inb
        start = 0
        while len(inb) - start >= 4:
            ln = struct.unpack_from("<I", inb, start)[0]
            if ln == 0 or ln > 1 << 20:
                cl.dead = True
                return
            if len(inb) - start < 4 + ln:
                break
            ty = inb[start + 4]
            payload = bytes(inb[start + 5:start + 4 + ln])
            try:
                self.handle(cl, ty, payload)
            except Corrupt:
                self.send_error(cl, "Corrupt")
            except BadRange:
                self.send_error(cl, "BadRange")
            except TooLarge:
                self.send_error(cl, "TooLarge")
            except KeyError as e:
                self.send_error(cl, str(e.args[0]) if e.args else "Error")
            except Exception as e:  # noqa: BLE001
                self.send_error(cl, type(e).__name__)
            start += 4 + ln
        del inb[:start]
        Server.flush_client(cl)

    def send_error(self, cl: Client, msg: str) -> None:
        at = proto.begin(cl.out, proto.R_ERR)
        cl.out += msg.encode()
        proto.end(cl.out, at)

    def handle(self, cl: Client, ty: int, payload: bytes) -> None:
        if ty == 0x69:  # i
            at = proto.begin(cl.out, proto.R_INFO)
            cl.out += self.info
            proto.end(cl.out, at)
        elif ty == 0x73:  # s
            cl.subscribed = True
            self.write_directory(cl.out)
            cl.dir_gen = self.reg.generation
            if self.sample.t != 0:
                self.write_live(cl.out)
        elif ty == 0x71:  # q
            r = Reader(payload)
            start = r.i64()
            stop = r.i64()
            step = max(r.u32(), 1)
            n = r.u16()
            names = [proto.read_str16(r) for _ in range(n)]
            check_query(start, stop, step, names)
            res = self.db.query(names, start, stop, step)
            proto.encode_result(cl.out, res)
        elif ty == 0x6A:  # j
            r = Reader(payload)
            try:
                since = r.i64()
            except Corrupt:
                since = 0
            at = proto.begin(cl.out, proto.R_JOBS)
            if self.jobs is not None:
                self.jobs.write_json(cl.out, since)
            else:
                cl.out += b'{"live":[],"done":[]}'
            proto.end(cl.out, at)
        elif ty == 0x6B:  # k
            r = Reader(payload)
            key = proto.read_str16(r)
            if self.jobs is None:
                raise KeyError("NoJobs")
            res = self.jobs.series(key)
            proto.encode_result(cl.out, res)
        else:
            raise KeyError("UnknownRequest")


def main(cfg: Config) -> int:
    install_signals()
    try:
        d = Daemon(cfg)
    except AlreadyRunning:
        util.eprint(f"vitals: another daemon already uses {cfg.data_dir}\n")
        return 1
    try:
        util.eprint(f"vitals: daemon on {d.host}: {d.reg.count()} series, data in {cfg.data_dir}, socket {cfg.socket}\n")
        try:
            d.run()
        except AlreadyRunning:
            return 1
        avg = d.sample_ns_total // d.ticks // 1000 if d.ticks else 0
        util.eprint(f"vitals: stopping after {d.ticks} samples (avg {avg} us/sample)\n")
    finally:
        d.close()
    return 0


_ = errno
