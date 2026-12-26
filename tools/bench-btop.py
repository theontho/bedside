#!/usr/bin/env python3
"""Apples-to-apples benchmark: bedside (daemon + TUI) vs btop at 160x48.

Measures the installed ~/.local/bin/bedside (or $BEDSIDE) and its running
daemon, and prints JSON. The write-up is docs/BENCHMARKS.md.
"""
import ctypes
import fcntl
import json
import os
import platform
import pty
import re
import select
import signal
import statistics
import struct
import subprocess
import sys
import termios
import time

IS_MAC = platform.system() == "Darwin"
W, H = 160, 48
WARMUP_S = 5.0
MEASURE_S = 25.0
IDLE_S = 15.0

if IS_MAC:
    _LIB = ctypes.CDLL("/usr/lib/libSystem.B.dylib")

    class _TB(ctypes.Structure):
        _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]

    _tb = _TB()
    _LIB.mach_timebase_info(ctypes.byref(_tb))
    _TB_NUM, _TB_DEN = _tb.numer, _tb.denom

    def proc_stats(pid):
        buf = (ctypes.c_uint64 * 64)()
        if _LIB.proc_pid_rusage(pid, 4, buf) != 0:
            return None
        cpu_s = ((buf[2] + buf[3]) * _TB_NUM / _TB_DEN) / 1e9
        rss_mb = buf[8] / 1048576.0
        priv_mb = buf[9] / 1048576.0  # phys_footprint
        return (cpu_s, rss_mb, priv_mb)
else:
    _HZ = os.sysconf("SC_CLK_TCK")
    _PAGE = os.sysconf("SC_PAGE_SIZE")

    def proc_stats(pid):
        try:
            with open(f"/proc/{pid}/stat", "rb") as f:
                raw = f.read()
            rp = raw.rfind(b")")
            fields = raw[rp + 2 :].split()
            utime = int(fields[11])
            stime = int(fields[12])
            rss_pages = int(fields[21])
            cpu_s = (utime + stime) / _HZ
            rss_mb = (rss_pages * _PAGE) / 1048576.0
        except OSError:
            return None
        priv_mb = rss_mb
        try:
            with open(f"/proc/{pid}/smaps_rollup", "r") as f:
                for line in f:
                    if line.startswith("Pss:"):
                        priv_mb = int(line.split()[1]) / 1024.0
                        break
        except OSError:
            pass
        return (cpu_s, rss_mb, priv_mb)


def find_pid(name, *args):
    """The first process whose program is called `name`, with these first arguments."""
    out = subprocess.check_output(["ps", "-eo", "pid=,args="], text=True)
    for line in out.splitlines():
        pid, *argv = line.split()
        if argv and os.path.basename(argv[0]) == name and argv[1 : 1 + len(args)] == list(args):
            return int(pid)
    return None


def get_daemon_interval(bedside_bin):
    out = subprocess.check_output([bedside_bin, "status"], text=True)
    m = re.search(r"interval=(\d+)", out)
    return int(m.group(1)) if m else 1


def spawn_pty(cmd):
    env = dict(
        os.environ,
        TERM="xterm-256color",
        COLORTERM="truecolor",
        LINES=str(H),
        COLUMNS=str(W),
    )
    pid, fd = pty.fork()
    if pid == 0:
        try:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", H, W, 0, 0))
            os.execvpe(cmd[0], cmd, env)
        except BaseException:
            os._exit(127)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", H, W, 0, 0))
    return pid, fd


def stop_pty(pid, fd):
    try:
        os.write(fd, b"q")
    except OSError:
        pass
    deadline = time.monotonic() + 2.0
    while time.monotonic() < deadline:
        try:
            p, _ = os.waitpid(pid, os.WNOHANG)
            if p == pid:
                break
        except ChildProcessError:
            break
        time.sleep(0.05)
    else:
        reaped = False
        try:
            os.kill(pid, signal.SIGTERM)
            time.sleep(0.2)
            p, _ = os.waitpid(pid, os.WNOHANG)
            reaped = p == pid
        except ChildProcessError:
            reaped = True
        except OSError:
            pass
        if not reaped:
            try:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
            except OSError:
                pass
    try:
        os.close(fd)
    except OSError:
        pass


def drain_for(fd, duration):
    end = time.monotonic() + duration
    total = 0
    chunks = 0
    while True:
        rem = end - time.monotonic()
        if rem <= 0:
            break
        r, _, _ = select.select([fd], [], [], min(0.1, rem))
        if r:
            try:
                data = os.read(fd, 65536)
                if not data:
                    break
                total += len(data)
                chunks += 1
            except OSError:
                break
    return total, chunks


def bench_startup(cmd, runs=5):
    first_byte_ms = []
    first_frame_ms = []
    for _ in range(runs):
        t0 = time.monotonic()
        pid, fd = spawn_pty(cmd)
        fb = None
        ff = None
        total = 0
        last_rx = None
        deadline = t0 + 5.0
        while time.monotonic() < deadline:
            r, _, _ = select.select([fd], [], [], 0.02)
            now = time.monotonic()
            if r:
                try:
                    data = os.read(fd, 65536)
                    if not data:
                        break
                    total += len(data)
                    if fb is None:
                        fb = (now - t0) * 1000.0
                    last_rx = now
                except OSError:
                    break
            elif total >= 3000 and last_rx is not None and (now - last_rx) >= 0.06:
                ff = (last_rx - t0) * 1000.0
                break
        stop_pty(pid, fd)
        if fb is not None:
            first_byte_ms.append(fb)
        if ff is not None:
            first_frame_ms.append(ff)
        time.sleep(0.15)
    return {
        "first_byte_ms": round(statistics.median(first_byte_ms), 1) if first_byte_ms else None,
        "first_frame_ms": round(statistics.median(first_frame_ms), 1) if first_frame_ms else None,
    }


def bench_steady(cmd, extra_pids):
    pid, fd = spawn_pty(cmd)
    drain_for(fd, WARMUP_S)

    t0 = time.monotonic()
    s0 = proc_stats(pid)
    ex0 = {k: proc_stats(p) for k, p in extra_pids.items() if p}
    nbytes, chunks = drain_for(fd, MEASURE_S)
    t1 = time.monotonic()
    s1 = proc_stats(pid)
    ex1 = {k: proc_stats(p) for k, p in extra_pids.items() if p}
    stop_pty(pid, fd)

    dt = t1 - t0
    res = {
        "wall_s": round(dt, 2),
        "bytes_per_s": round(nbytes / dt, 0),
        "chunks": chunks,
    }
    if s0 and s1:
        res["cpu_pct"] = round((s1[0] - s0[0]) / dt * 100.0, 3)
        res["rss_mb"] = round(s1[1], 2)
        res["priv_mb"] = round(s1[2], 2)
    extra = {}
    for k in ex0:
        if ex0[k] and ex1[k]:
            extra[k] = {
                "cpu_pct": round((ex1[k][0] - ex0[k][0]) / dt * 100.0, 3),
                "rss_mb": round(ex1[k][1], 2),
                "priv_mb": round(ex1[k][2], 2),
            }
    res["extra"] = extra
    return res


def bench_idle(pids):
    t0 = time.monotonic()
    s0 = {k: proc_stats(p) for k, p in pids.items() if p}
    time.sleep(IDLE_S)
    t1 = time.monotonic()
    s1 = {k: proc_stats(p) for k, p in pids.items() if p}
    dt = t1 - t0
    out = {}
    for k in s0:
        if s0[k] and s1[k]:
            out[k] = {
                "cpu_pct": round((s1[k][0] - s0[k][0]) / dt * 100.0, 3),
                "rss_mb": round(s1[k][1], 2),
                "priv_mb": round(s1[k][2], 2),
            }
    return out


def main():
    bedside = os.environ.get("BEDSIDE") or os.path.expanduser("~/.local/bin/bedside")
    btop = subprocess.check_output(["which", "btop"], text=True).strip()
    iv_s = get_daemon_interval(bedside)
    iv_ms = iv_s * 1000
    dpid = find_pid("bedside", "daemon")
    if dpid is None:
        sys.exit("no bedside daemon is running")
    rpid = find_pid("bedside-read")
    extra = {"daemon": dpid}
    if rpid:
        extra["rapl"] = rpid

    res = {
        "host": platform.node(),
        "os": platform.system(),
        "interval_s": iv_s,
        "geometry": f"{W}x{H}",
        "daemon_pid": dpid,
        "rapl_pid": rpid,
        "bedside_ver": subprocess.check_output([bedside, "--version"], text=True).strip(),
        "btop_ver": subprocess.check_output([btop, "--version"], text=True).splitlines()[0].strip(),
    }
    res["daemon_idle"] = bench_idle(extra)
    res["bedside_startup"] = bench_startup([bedside])
    res["btop_startup"] = bench_startup([btop, "-u", str(iv_ms)])
    res["bedside_steady"] = bench_steady([bedside], extra)
    time.sleep(1.0)
    res["btop_steady"] = bench_steady([btop, "-u", str(iv_ms)], {})
    print(json.dumps(res, indent=2))


if __name__ == "__main__":
    main()
