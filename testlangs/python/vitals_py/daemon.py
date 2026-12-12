"""`vitals daemon`: sample every interval, append to the store, serve the
read-only API on a Unix socket and optional TCP listeners."""
from __future__ import annotations

import errno
import os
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
# Requests are not answered while more than this much output is unread; one
# answer (at most proto.MAX_FRAME) may go beyond it.
MAX_OUT = 8 << 20
# A client whose unread output passes this is dropped (cannot happen to a
# client that sends requests: see MAX_OUT; a stalled subscriber is dropped
# at MAX_OUT).
MAX_OUT_HARD = MAX_OUT + proto.MAX_FRAME + (1 << 20)
# Largest request frame (type + payload), as in docs/PROTOCOL.md.
MAX_REQ = 1 << 20
# A client that has not subscribed and has neither sent a request nor taken
# output for this long is closed.
IDLE_NS = 30_000_000_000
_stop = False


def _on_signal(_sig: int, _frm: Any) -> None:
    global _stop
    _stop = True


def install_signals() -> None:
    signal.signal(signal.SIGTERM, _on_signal)
    signal.signal(signal.SIGINT, _on_signal)
    if hasattr(signal, "SIGPIPE"):
        signal.signal(signal.SIGPIPE, signal.SIG_IGN)


class AlreadyRunning(Exception):
    pass


BadRange = proto.BadRange
TooLarge = proto.TooLarge
check_query = proto.check_query


class Full(Exception):
    pass


class Client:
    __slots__ = ("sock", "fd", "inb", "out", "out_pos", "subscribed", "dir_gen", "tcp", "dead", "active_ns")

    def __init__(self, sock: socket.socket, tcp: bool, now: int = 0) -> None:
        self.sock = sock
        self.fd = sock.fileno()
        self.inb = bytearray()
        self.out = bytearray()
        # bytes of `out` already written to the socket
        self.out_pos = 0
        self.subscribed = False
        self.dir_gen = 0xFFFFFFFF
        self.tcp = tcp
        self.dead = False
        # last accept, complete request or successful write (monotonic ns)
        self.active_ns = now

    def pending(self) -> int:
        return len(self.out) - self.out_pos


class Server:
    def __init__(self) -> None:
        self.listeners: list[tuple[socket.socket, bool]] = []
        self.clients: list[Client] = []
        self.socket_path = ""

    def listen_unix(self, path: str) -> None:
        if util.IS_WINDOWS:
            from . import win_ipc
            try:
                lst = win_ipc.PipeListener(path)
            except win_ipc.PipeAlreadyRunning:
                raise AlreadyRunning()
            self.listeners.append((lst, False))  # type: ignore[arg-type]
            self.socket_path = ""
            return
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
            try:
                self.add_client(cs, tcp, util.mono_ns())
            except Full:
                pass

    def add_client(self, cs: socket.socket, tcp: bool, now: int) -> None:
        """Serve a new connection. When all slots are taken, the client that
        has been idle longest (not subscribed) makes room; if every client
        is subscribed, the new one is closed (Full)."""
        self.reap()
        if len(self.clients) >= MAX_CLIENTS:
            victim = self.oldest_idle()
            if victim is None:
                cs.close()
                raise Full()
            old = self.clients[victim]
            self.clients[victim] = self.clients[-1]
            self.clients.pop()
            old.sock.close()
        cs.setblocking(False)
        self.clients.append(Client(cs, tcp, now))

    def oldest_idle(self) -> int | None:
        best: int | None = None
        for i, cl in enumerate(self.clients):
            if cl.subscribed:
                continue
            if best is None or cl.active_ns < self.clients[best].active_ns:
                best = i
        return best

    def sweep_idle(self, now: int) -> None:
        """Close clients that have not subscribed and have been idle for
        IDLE_NS (no request, no output taken): idle or half-open connections
        must not hold the 64 slots."""
        for cl in self.clients:
            if not cl.subscribed and now - cl.active_ns >= IDLE_NS:
                cl.dead = True

    @staticmethod
    def flush_client(cl: Client) -> None:
        mv = memoryview(cl.out)
        try:
            while cl.out_pos < len(cl.out):
                try:
                    n = cl.sock.send(mv[cl.out_pos:])
                except (BlockingIOError, InterruptedError):
                    break
                except OSError:
                    cl.dead = True
                    return
                if n > 0:
                    cl.active_ns = util.mono_ns()
                cl.out_pos += n
        finally:
            mv.release()
        if cl.out_pos == len(cl.out):
            cl.out.clear()
            cl.out_pos = 0
        elif cl.out_pos >= 1 << 20:
            del cl.out[:cl.out_pos]
            cl.out_pos = 0
        if cl.pending() > MAX_OUT_HARD:
            cl.dead = True

    @staticmethod
    def read_input(cl: Client) -> None:
        """Read what the socket has, keeping at most one full request frame
        buffered beyond what has been answered. While a client's unread
        output is over MAX_OUT nothing is read (back-pressure)."""
        while cl.pending() <= MAX_OUT and len(cl.inb) < 4 + MAX_REQ:
            room = min(16384, 4 + MAX_REQ - len(cl.inb))
            try:
                data = cl.sock.recv(room)
            except (BlockingIOError, InterruptedError):
                break
            except OSError:
                cl.dead = True
                return
            if not data:
                cl.dead = True
                return
            cl.inb += data
            # whole frames are taken out by next_frame between reads
            if len(cl.inb) >= 4:
                ln = struct.unpack_from("<I", cl.inb)[0]
                if ln == 0 or ln > MAX_REQ:
                    cl.dead = True
                    return
                if len(cl.inb) >= 4 + ln:
                    break

    @staticmethod
    def next_frame(cl: Client) -> tuple[int, bytes, int] | None:
        """The next complete request (type, payload, size), if the client may
        be answered now (its unread output is at most MAX_OUT)."""
        if cl.dead or cl.pending() > MAX_OUT or len(cl.inb) < 4:
            return None
        ln = struct.unpack_from("<I", cl.inb)[0]
        if ln == 0 or ln > MAX_REQ:
            cl.dead = True
            return None
        if len(cl.inb) < 4 + ln:
            return None
        return cl.inb[4], bytes(cl.inb[5:4 + ln]), 4 + ln

    @staticmethod
    def consume(cl: Client, size: int) -> None:
        del cl.inb[:size]
        cl.active_ns = util.mono_ns()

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
        # process panel: scanned every tick while a client asked within 10 s
        from .procs import PowerMean, Scanner
        self.procs = Scanner()
        self.procs_until_ns = 0
        # CPU package power over the current scan window (energy split)
        self.procs_w = PowerMean()
        util.mkdirp(cfg.data_dir)
        self.lock_fd = os.open(f"{cfg.data_dir}/lock", os.O_RDWR | os.O_CREAT | util.O_CLOEXEC | util.O_BINARY, 0o600)
        try:
            util.file_lock_nb(self.lock_fd)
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
        if cfg.jobs and (util.IS_LINUX or util.IS_MACOS):
            from .jobs import Tracker
            self.jobs = Tracker(cfg, self.col)

    def close(self) -> None:
        self.db.close()
        if self.jobs is not None:
            self.jobs.close()
        if self.plug is not None:
            self.plug.close()
        self.server.close()
        self.procs.close()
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
        b += b"jobs=1\n" if self.jobs is not None else b"jobs=0\n"
        b += f"procs={self.procs.keys_text()}\n".encode()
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
        poller = util.Poller()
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
                want[s.fileno()] = util.POLLIN
            for cl in self.server.clients:
                # over the output cap: only write until the client catches up
                pend = cl.pending()
                want[cl.fd] = (0 if pend > MAX_OUT else util.POLLIN) | (util.POLLOUT if pend else 0)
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
            self.server.sweep_idle(util.mono_ns())
            if not events:
                self._unregister_dead(poller, registered)
                self.server.reap()
                continue
            lmap = {s.fileno(): (s, tcp) for s, tcp in self.server.listeners}
            cmap = {cl.fd: cl for cl in self.server.clients}
            accepts: list[tuple[socket.socket, bool]] = []
            # clients first: accepting may evict one and reorder the list
            for fd, ev in events:
                if fd in lmap:
                    if ev & util.POLLIN:
                        accepts.append(lmap[fd])
                    continue
                clo = cmap.get(fd)
                if clo is None:
                    continue
                if ev & (util.POLLIN | util.POLLHUP | util.POLLERR):
                    self.read_client(clo)
                if ev & util.POLLOUT and not clo.dead:
                    Server.flush_client(clo)
                    # requests held back by the output cap
                    self.answer(clo)
                # the peer is gone while output is held back: nothing to read
                if ev & (util.POLLHUP | util.POLLERR) and clo.pending() > MAX_OUT:
                    clo.dead = True
            self._unregister_dead(poller, registered)
            self.server.reap()
            for a in accepts:
                self.server.accept(*a)
            self._unregister_dead(poller, registered)
        self.db.sync()

    def _unregister_dead(self, poller: Any, registered: dict[int, int]) -> None:
        for fd in [c.fd for c in self.server.clients if c.dead]:
            if fd in registered:
                poller.unregister(fd)
                del registered[fd]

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
        # processes: while asked, every 2 s, or 4 s on hosts with many
        # processes (procs.next_period)
        mono = util.mono_ns()
        pr = self.procs
        if mono < self.procs_until_ns:
            cw = self.cpu_watts()
            self.procs_w.add(cw)
            if pr.due(mono, 100_000_000):
                pr.scan(mono, self.procs_w.take(cw))
        # nobody is asking any more: drop the kept /proc fds and old readings
        if util.mono_ns() >= self.procs_until_ns and pr.last_ns != 0:
            pr.reset()
            self.procs_w.clear()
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
            # a subscriber that stopped reading
            if cl.pending() > MAX_OUT:
                cl.dead = True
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
        while not cl.dead:
            before = len(cl.inb)
            Server.read_input(cl)
            self.answer(cl)
            # stop when the socket had nothing new or output is over the cap
            if len(cl.inb) == before or cl.pending() > MAX_OUT:
                break

    def answer(self, cl: Client) -> None:
        """Answer buffered requests while the client's unread output allows."""
        while True:
            f = Server.next_frame(cl)
            if f is None:
                break
            ty, payload, size = f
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
            Server.consume(cl, size)
        Server.flush_client(cl)

    def cpu_watts(self) -> float | None:
        """CPU package power for the Linux per-process energy estimate."""
        for name in ("p.pkg", "p.apu.cpu"):
            i = self.reg.find(name)
            if i is None:
                continue
            v = self.sample.get(i)
            if v == MISSING:
                continue
            return v / self.reg.scales[i]
        return None

    def answer_procs(self, cl: Client, payload: bytes) -> None:
        """A process request. A cold start (nobody asked in the last 10 s)
        scans once and answers without rates (window=0); clients ask again a
        second later. The daemon never sleeps for a client."""
        from . import procs as pm
        kraw = payload[0] if len(payload) >= 1 else 0
        n = struct.unpack_from("<H", payload, 1)[0] if len(payload) >= 3 else 20
        pr = self.procs
        key = kraw if kraw < len(pm.KEY_NAMES) and pr.keys()[kraw] else pm.CPU
        now = util.mono_ns()
        if key == pm.NET:
            pr.want_net(now)
        if now >= self.procs_until_ns or pr.last_ns == 0:
            pr.reset()
            self.procs_w.clear()
            pr.scan(now, self.cpu_watts())
        elif pr.due(now, 0):
            # a request before the next tick: fresh rates
            pr.scan(now, self.procs_w.take(self.cpu_watts()))
        self.procs_until_ns = util.mono_ns() + 10_000_000_000
        pa = self.cfg.proc_args
        args = True if pa == "all" else False if pa == "none" else not cl.tcp
        at = proto.begin(cl.out, proto.R_PROCS)
        pr.write(cl.out, key, max(n, 1), args)
        proto.end(cl.out, at)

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
        elif ty == 0x70:  # p
            self.answer_procs(cl, payload)
        elif ty == 0x6E:  # n
            at = proto.begin(cl.out, proto.R_SENSORS)
            cl.out += b"t=%d\n\n" % self.sample.t
            self.col.sensor_list(cl.out, self.sample)
            proto.end(cl.out, at)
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
