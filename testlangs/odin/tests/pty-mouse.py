#!/usr/bin/env python3
"""Interactive check of the TUI's terminal modes in a pty: mouse reporting is
turned on only when wanted, and turned off (before leaving the alternate
screen) on q, ^Z, SIGTERM, SIGINT, SIGHUP, SIGQUIT and a crash signal.

  testlangs/odin/tests/pty-mouse.py BIN [extra TUI args...]

Prints one line per check and exits 1 if any failed.
"""
import os
import pty
import select
import signal
import sys
import time

ON = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h"
OFF = b"\x1b[?1006l\x1b[?1002l\x1b[?1000l"
ALT_ON = b"\x1b[?1049h"
ALT_OFF = b"\x1b[?1049l"


def spawn(argv):
    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = "xterm-256color"
        os.execv(argv[0], argv)
    return pid, fd


def read_for(fd, secs):
    out = b""
    end = time.time() + secs
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                d = os.read(fd, 65536)
            except OSError:
                break
            if not d:
                break
            out += d
    return out


def wait_exit(pid, secs=5):
    end = time.time() + secs
    while time.time() < end:
        p, st = os.waitpid(pid, os.WNOHANG)
        if p:
            return st
        time.sleep(0.05)
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    return None


def main():
    binary = sys.argv[1]
    extra = sys.argv[2:]
    fails = 0

    def check(name, ok, detail=""):
        nonlocal fails
        print("%-4s %s%s" % ("ok" if ok else "FAIL", name, "" if ok else "  " + detail))
        if not ok:
            fails += 1

    def startup(args):
        pid, fd = spawn([binary] + extra + args)
        out = read_for(fd, 1.5)
        return pid, fd, out

    # mouse on at start, off before the main screen on q
    pid, fd, out = startup([])
    check("start: alternate screen, then mouse on", ALT_ON in out and ON in out and out.index(ALT_ON) < out.index(ON), repr(out[:80]))
    os.write(fd, b"q")
    out = read_for(fd, 1.0)
    wait_exit(pid)
    check("q: mouse off before leaving the alternate screen", OFF in out and ALT_OFF in out and out.index(OFF) < out.index(ALT_OFF), repr(out[-120:]))
    os.close(fd)

    # --no-mouse: never on, never off
    pid, fd, out = startup(["--no-mouse"])
    os.write(fd, b"q")
    out += read_for(fd, 1.0)
    wait_exit(pid)
    check("--no-mouse: no mouse modes at all", ON not in out and OFF not in out and ALT_OFF in out)
    os.close(fd)

    # ^Z: the terminal given back (mouse off, main screen) and taken again
    # (in a pty the process group is orphaned, so the stop is discarded and
    # the terminal is taken back at once; a real shell stops it until fg)
    pid, fd, out = startup([])
    os.write(fd, b"\x1a")
    out = read_for(fd, 1.0)
    i_off = out.find(OFF)
    i_alt_off = out.find(ALT_OFF)
    i_on = out.find(ON, max(i_alt_off, 0))
    check("^Z: mouse off, main screen, then both back", i_off >= 0 and i_alt_off > i_off and i_on > i_alt_off, repr(out[:200]))
    os.kill(pid, signal.SIGCONT)
    read_for(fd, 0.5)
    os.write(fd, b"q")
    out = read_for(fd, 1.0)
    wait_exit(pid)
    check("^Z then q: mouse off on exit", OFF in out)
    os.close(fd)

    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, signal.SIGQUIT, signal.SIGSEGV):
        pid, fd, out = startup([])
        os.kill(pid, sig)
        out = read_for(fd, 1.5)
        st = wait_exit(pid)
        name = signal.Signals(sig).name
        check("%s: mouse off before the main screen" % name, OFF in out and ALT_OFF in out and out.index(OFF) < out.index(ALT_OFF), repr(out[-160:]))
        check("%s: process ended" % name, st is not None)
        os.close(fd)

    print("%d failed" % fails)
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
