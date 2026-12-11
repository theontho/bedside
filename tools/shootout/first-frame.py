#!/usr/bin/env python3
"""Time from exec to the first complete TUI frame, in a pty.

    first-frame.py [--size 160x48] [--timeout 8] [--min-sensors 4] [--trace] -- CMD ARGS...

Runs CMD in a pseudo-terminal of the given size, timestamps every chunk of
output and feeds it to a terminal emulator (pyte). Prints JSON with:

  first_output  first byte written
  first_paint   first screen whose bottom row has the key footer ("q quits")
  full_frame    first screen that has the footer, no loading or connecting
                message, a clock in the top border, a per-core CPU row, at
                least three rows in the process box and readings in the
                sensors box: everything a 160x48 btop view shows once the
                daemon has answered every request (--min-sensors: how many
                readings count as "readings"; 4 by default, fewer for a host
                with fewer sensors, e.g. a Raspberry Pi's single SoC temperature)

then sends "q" and waits up to 3 s for the TUI to exit (killing it after).
Needs pyte (pip install pyte). --trace prints the screen at each step.
"""
import argparse, json, os, pty, re, select, signal, struct, sys, time, fcntl, termios

import pyte

LOADING = re.compile(r"connecting|waiting for|loading|no data yet|reconnect", re.I)
CLOCK = re.compile(r"\d\d:\d\d:\d\d")
PCT = re.compile(r"\d+%")


def complete(lines, min_sensors=4):
    text = "\n".join(lines)
    if "q quits" not in lines[-1] and "q quits" not in lines[-2]:
        return False
    if LOADING.search(text):
        return False
    if not CLOCK.search(lines[0]):
        return False
    # process box: rows with a pid-like number followed by a name and a % value
    proc_rows = sum(1 for l in lines if re.search(r"│\s*\d{1,7} \S.*\d\.\d", l))
    sensors = any("sensors" in l for l in lines) and len(re.findall(r"\d+°C|\d+(\.\d+)?W\b|\d+ ?rpm", text)) >= min_sensors
    cores = sum(1 for l in lines if PCT.search(l))
    return proc_rows >= 3 and sensors and cores >= 4


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--size", default="160x48")
    ap.add_argument("--timeout", type=float, default=8.0)
    ap.add_argument("--min-sensors", type=int, default=4)
    ap.add_argument("--trace", action="store_true")
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    a = ap.parse_args()
    cmd = a.cmd[1:] if a.cmd and a.cmd[0] == "--" else a.cmd
    w, h = (int(x) for x in a.size.split("x"))
    screen = pyte.Screen(w, h)
    stream = pyte.ByteStream(screen)
    env = dict(os.environ, TERM="xterm-256color", COLORTERM="truecolor", LINES=str(h), COLUMNS=str(w))
    t0 = time.monotonic()
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", h, w, 0, 0))
        os.execvpe(cmd[0], cmd, env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", h, w, 0, 0))
    res = {"cmd": " ".join(os.path.basename(cmd[0]) if i == 0 else c for i, c in enumerate(cmd)),
           "first_output": None, "first_paint": None, "full_frame": None, "bytes": 0}
    deadline = t0 + a.timeout
    while time.monotonic() < deadline:
        r, _, _ = select.select([fd], [], [], 0.05)
        if not r:
            continue
        try:
            data = os.read(fd, 65536)
        except OSError:
            break
        if not data:
            break
        now = time.monotonic() - t0
        res["bytes"] += len(data)
        if res["first_output"] is None:
            res["first_output"] = round(now * 1000, 1)
        stream.feed(data)
        lines = screen.display
        if res["first_paint"] is None and any("q quits" in l for l in lines[-2:]):
            res["first_paint"] = round(now * 1000, 1)
            if a.trace:
                print(f"--- first paint {now*1000:.1f} ms\n" + "\n".join(lines), file=sys.stderr)
        if complete(lines, a.min_sensors):
            res["full_frame"] = round(now * 1000, 1)
            if a.trace:
                print(f"--- full frame {now*1000:.1f} ms\n" + "\n".join(lines), file=sys.stderr)
            break
    if a.trace and res["full_frame"] is None:
        print("--- last screen\n" + "\n".join(screen.display), file=sys.stderr)
    try:
        os.write(fd, b"q")
    except OSError:
        pass
    end = time.monotonic() + 3
    while time.monotonic() < end:
        try:
            p, _ = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            break
        if p:
            break
        try:
            r, _, _ = select.select([fd], [], [], 0.05)
            if r:
                os.read(fd, 65536)
        except OSError:
            pass
    else:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
    os.close(fd)
    print(json.dumps(res))


if __name__ == "__main__":
    main()
