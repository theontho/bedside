#!/usr/bin/env python3
"""vitals parity harness: run the same checks against several implementations
and compare each with the first (the reference, Zig by default). See
docs/PARITY.md for its history and `testlangs/parity/run.sh --help`.

Everything runs in a scratch directory with HOME pointed into it, so no
user config, data, socket or installed daemon is touched: CLI commands read
a read-only copy of a data dir, TUIs talk to fake daemons (fakedaemon.py) or
to scratch daemons started here on scratch data and sockets.
"""
import argparse
import concurrent.futures as cf
import difflib
import json
import os
import pty
import re
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import fcntl
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import vproto as vp  # noqa: E402
import fakedaemon  # noqa: E402

GROUPS = ["cli", "flags", "dump", "dump-hist", "daemon", "hostile-daemon", "hostile-client", "hostile-auth", "stall", "nodaemon", "keys"]
SIZES = ["200x60", "160x50", "120x40", "100x30", "80x24", "60x20", "40x12", "30x10", "24x8", "16x5", "100x4", "120x2"]
QUICK_SIZES = ["160x50", "80x24", "40x12", "16x5", "120x2"]
CRASH_RE = re.compile(r"panic|panicked|Segmentation fault|SIGSEGV|AddressSanitizer|stack overflow|"
                      r"Illegal instruction|Bus error|fatal runtime error|integer overflow|index out of",
                      re.I)
MISSING_RE = re.compile(r"unknown option|unknown command|unrecognized|not implemented|unsupported|invalid option", re.I)
ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][0-9A-B]|\x1b[=>]|\x1b\][^\x07]*\x07")
CLOCK_RE = re.compile(r"\b\d{1,2}:\d{2}(:\d{2})?\b")
SEV = {"crash": 6, "hang": 5, "missing": 4, "fail": 3, "differs": 3, "error": 2, "skip": 1, "identical": 0, "ok": 0}


# ------------------------------------------------------------------ helpers
class Ctx:
    pass


def log(ctx, *a):
    msg = " ".join(str(x) for x in a)
    print(msg, file=sys.stderr, flush=True)
    with open(os.path.join(ctx.out, "harness.log"), "a") as f:
        f.write(msg + "\n")


def run(ctx, argv, timeout=30, stdin=subprocess.DEVNULL, env=None):
    """Run argv; returns dict(rc, out, err, hang, secs)."""
    t0 = time.time()
    try:
        p = subprocess.run(argv, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                           env=env or ctx.env, timeout=timeout, cwd=ctx.work)
        return {"rc": p.returncode, "out": p.stdout.decode("utf-8", "replace"),
                "err": p.stderr.decode("utf-8", "replace"), "hang": False, "secs": time.time() - t0}
    except subprocess.TimeoutExpired as e:
        return {"rc": None, "out": (e.stdout or b"").decode("utf-8", "replace"),
                "err": (e.stderr or b"").decode("utf-8", "replace"), "hang": True, "secs": time.time() - t0}


def classify(r):
    if r["hang"]:
        return "hang"
    if r["rc"] is not None and (r["rc"] < 0 or r["rc"] in (101, 132, 133, 134, 135, 136, 139)):
        return "crash"
    if CRASH_RE.search(r["err"]):
        return "crash"
    return None


def norm_text(ctx, s, impl, extra=None):
    s = s.replace(ctx.work, "<W>")
    s = s.replace(os.path.realpath(ctx.work), "<W>")
    base = os.path.basename(impl)
    # the binary's own name (usage, "vitals-rs: …" messages), not job labels
    # such as "vitals-rs-build" that merely start with it
    s = re.sub(r"(?<![\w.-])" + re.escape(base) + r"(?=[:\s]|$)", "vitals", s, flags=re.M)
    s = re.sub(r"\bvitals \d+\.\d+\.\d+( \([^)]*\))?", "vitals X.Y.Z", s)
    for f in extra or []:
        s = f(s)
    return s


def mask_clock(s):
    return CLOCK_RE.sub("##:##", s)


def mask_live(s):
    """For dumps against real (changing) daemons: digits, units, graphs and
    meters are masked and runs of blanks collapsed, so only labels, layout
    words and box structure are compared (history length grows with the
    daemon's age, so graph widths are not comparable)."""
    s = re.sub(r"\d", "#", s)
    s = re.sub(r"[\u2800-\u28ff\u2581-\u2588█░▓▒■]", "", s)
    s = re.sub(r"#[#.,:]*", "#", s)
    s = re.sub(r"\b(B|KiB|MiB|GiB|TiB|K|M|G|T)(/s)?\b", "U", s)
    s = re.sub(r"[ ─]+", " ", s)
    return s


def short_diff(a, b, n=6):
    al, bl = a.splitlines(), b.splitlines()
    d = [l for l in difflib.unified_diff(al, bl, "ref", "impl", n=0, lineterm="") if not l.startswith("@@")]
    d = d[2:] if len(d) > 2 else d
    if len(d) > n:
        d = d[:n] + ["... (%d more diff lines)" % (len(d) - n)]
    return "\n".join(x[:160] for x in d)


class Results:
    def __init__(self, impls):
        self.impls = impls
        self.cells = {}  # (check, impl) -> dict(status, detail, n, bad)
        self.order = []

    def add(self, check, impl, status, detail="", case=None):
        if check not in self.order:
            self.order.append(check)
        c = self.cells.setdefault((check, impl), {"status": "identical", "detail": "", "n": 0, "bad": 0,
                                                 "examples": []})
        c["n"] += 1
        if status not in ("identical", "ok"):
            c["bad"] += 1
            if len(c["examples"]) < 3 and detail:
                c["examples"].append(((case + ": ") if case else "") + detail)
        if SEV[status] > SEV[c["status"]]:
            c["status"] = status
        if status == "ok" and c["status"] == "identical":
            c["status"] = "ok"

    def table(self):
        w = max([len(c) for c in self.order] + [10])
        cols = [os.path.basename(i) for i in self.impls]
        cw = max([len(c) for c in cols] + [16])
        lines = ["check".ljust(w) + " | " + " | ".join(c.ljust(cw) for c in cols)]
        lines.append("-" * w + "-+-" + "-+-".join("-" * cw for _ in cols))
        for chk in self.order:
            row = []
            for i in self.impls:
                c = self.cells.get((chk, i))
                if not c:
                    row.append("-".ljust(cw))
                    continue
                s = c["status"]
                if c["bad"] and c["n"] > 1:
                    s += " %d/%d" % (c["bad"], c["n"])
                row.append(s.ljust(cw))
            lines.append(chk.ljust(w) + " | " + " | ".join(row))
        return "\n".join(lines)

    def details(self):
        out = []
        for chk in self.order:
            for i in self.impls:
                c = self.cells.get((chk, i))
                if c and c["examples"]:
                    out.append("### %s / %s: %s" % (chk, os.path.basename(i), c["status"]))
                    for e in c["examples"]:
                        out.append("```\n" + e + "\n```")
        return "\n".join(out)

    def dump(self, path):
        with open(path, "w") as f:
            json.dump({"%s|%s" % k: v for k, v in self.cells.items()}, f, indent=1)


def compare_group(ctx, res, check, cases, runner, norm, parallel=True, compare=True):
    """Run runner(impl, case) for every impl and case; compare to the reference."""
    jobs = [(i, k) for k in range(len(cases)) for i in ctx.impls]
    outs = {}
    if parallel and ctx.jobs > 1:
        with cf.ThreadPoolExecutor(ctx.jobs) as ex:
            futs = {ex.submit(runner, i, cases[k]): (i, k) for i, k in jobs}
            for f in cf.as_completed(futs):
                outs[futs[f]] = f.result()
    else:
        for i, k in jobs:
            outs[(i, k)] = runner(i, cases[k])
    ref = ctx.impls[0]
    for k, c in enumerate(cases):
        cname = c if isinstance(c, str) else c[0]
        r0 = outs[(ref, k)]
        n0 = norm(ref, r0)
        for i in ctx.impls:
            r = outs[(i, k)]
            safe = re.sub(r"[^A-Za-z0-9_.=-]+", "_", cname)[:120]
            d = os.path.join(ctx.out, check, os.path.basename(i))
            os.makedirs(d, exist_ok=True)
            ni = norm(i, r)
            with open(os.path.join(d, safe + ".txt"), "w") as f:
                f.write("$ rc=%s hang=%s secs=%.1f\n%s\n--- stderr\n%s" % (r["rc"], r["hang"], r["secs"], ni, r["err"][-4000:]))
            bad = classify(r)
            if bad:
                res.add(check, i, bad, (r["err"].strip().splitlines() or ["(no stderr)"])[-1][:200] + " rc=%s" % r["rc"], cname)
                continue
            if not compare or i == ref:
                res.add(check, i, "ok" if not compare else "identical")
                continue
            if classify(r0):
                res.add(check, i, "ok")
                continue
            if r["rc"] != 0 and r0["rc"] == 0 and MISSING_RE.search(r["err"]):
                res.add(check, i, "missing", r["err"].strip()[:200], cname)
                continue
            if ni == n0 and (r["rc"] == r0["rc"] or (r["rc"] != 0) == (r0["rc"] != 0)):
                res.add(check, i, "identical")
            else:
                det = ("rc %s vs ref %s\n" % (r["rc"], r0["rc"]) if r["rc"] != r0["rc"] else "") + short_diff(n0, ni)
                res.add(check, i, "differs", det, cname)
    return outs


# ------------------------------------------------------------- scratch setup
def setup(ctx):
    w = ctx.work
    for d in ("home", "s", "cfg", "data"):
        os.makedirs(os.path.join(w, d), exist_ok=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("XDG_") and k not in ("VITALS_STATS",)}
    env["HOME"] = os.path.join(w, "home")
    env["TERM"] = "xterm-256color"
    env["LC_ALL"] = env["LANG"] = "en_US.UTF-8" if sys.platform == "darwin" else "C.UTF-8"
    env["TZ"] = "UTC"
    env.pop("COLORTERM", None)
    ctx.env = env
    s = os.path.join(w, "s")
    ctx.sock = {"local": os.path.join(s, "fk-local.sock"), "gpu-box": os.path.join(s, "fk-gpu.sock"),
                "nas": os.path.join(s, "fk-nas.sock"), "mac-hist": os.path.join(s, "fk-mhist.sock"),
                "lin-hist": os.path.join(s, "fk-lhist.sock")}
    ctx.cfg_fake = os.path.join(w, "cfg", "fake.toml")
    with open(ctx.cfg_fake, "w") as f:
        f.write('price_per_kwh = 0.55\ncurrency = "$"\n[api]\nsocket = "%s"\n[hosts]\ngpu-box = "%s"\nnas = "%s"\n'
                % (ctx.sock["local"], ctx.sock["gpu-box"], ctx.sock["nas"]))
    # real recorded history (record.py --history): the Mac one local, the
    # Linux one a remote host for the fleet view
    ctx.cfg_hist = os.path.join(w, "cfg", "hist.toml")
    with open(ctx.cfg_hist, "w") as f:
        f.write('[api]\nsocket = "%s"\n[hosts]\nlin-hist = "%s"\n' % (ctx.sock["mac-hist"], ctx.sock["lin-hist"]))
    ctx.cfg_empty = os.path.join(w, "cfg", "empty.toml")
    open(ctx.cfg_empty, "w").close()
    ctx.fakes = []


def start_fake(ctx, sock, fixture, mode="stable", scenario=0, seed=1, logf=None):
    argv = [sys.executable, "-I", os.path.join(HERE, "fakedaemon.py"), "--socket", sock,
            "--fixture", os.path.join(HERE, "fixtures", fixture + ".json"), "--mode", mode,
            "--scenario", str(scenario), "--seed", str(seed)]
    if logf:
        argv += ["--log", logf]
    p = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         env=ctx.env)
    for _ in range(100):
        if os.path.exists(sock):
            break
        time.sleep(0.05)
    ctx.fakes.append(p)
    return p


def stop_proc(p):
    if p.poll() is None:
        try:
            os.kill(p.pid, signal.SIGCONT)
        except ProcessLookupError:
            pass
        p.terminate()
        try:
            p.wait(5)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()


def local_fixture():
    return "mac" if sys.platform == "darwin" else "gpu-box"


def start_fakes(ctx):
    start_fake(ctx, ctx.sock["local"], "mac")
    start_fake(ctx, ctx.sock["gpu-box"], "gpu-box")
    start_fake(ctx, ctx.sock["nas"], "nas")
    start_fake(ctx, ctx.sock["mac-hist"], "mac-hist")
    start_fake(ctx, ctx.sock["lin-hist"], "lin-hist")


def tui_argv(ctx, impl, size, view="btop", privacy=0, host="local", extra=()):
    a = [impl, "--config", ctx.cfg_fake, "--socket", ctx.sock["local"], "--data", os.path.join(ctx.work, "nodata"),
         "--dump", size]
    if privacy:
        a += ["--privacy", str(privacy)]
    if host != "local":
        a += ["--host", host]
    if view == "classic":
        a += ["--style", "classic"]
    elif view == "fleet":
        a += ["--fleet"]
    elif view == "jobs":
        a += ["--jobs"]
    return a + list(extra)


# ----------------------------------------------------------------- groups
def group_cli(ctx, res):
    src = ctx.data_src
    dst = os.path.join(ctx.work, "data")
    if not os.path.isdir(os.path.join(dst, "raw")):
        for sub in ("raw", "1m", "15m", "wal", "jobs"):
            if os.path.isdir(os.path.join(src, sub)):
                shutil.copytree(os.path.join(src, sub), os.path.join(dst, sub))
        for root, dirs, files in os.walk(dst):
            for x in files:
                os.chmod(os.path.join(root, x), 0o444)
            for x in dirs:
                os.chmod(os.path.join(root, x), 0o555)
        os.chmod(dst, 0o555)
    chunks = sorted(int(x.split(".")[0]) for x in os.listdir(os.path.join(dst, "raw")) if x.endswith(".vch"))
    if chunks:
        b = chunks[-1]
        a = max(chunks[0], b - 3 * 3600)
    else:
        b = int(time.time()) // 3600 * 3600
        a = b - 3 * 3600
    A, B = str(a), str(b)
    cases = [
        ("status", ["status"]),
        ("summary-1d", ["summary", "--since", "1d"]),
        ("summary-1d-json", ["summary", "--since", "1d", "--json"]),
        ("summary-abs", ["summary", "--since", A]),
        ("summary-abs-json", ["summary", "--since", A, "--json"]),
        ("summary-nosince", ["summary"]),
        ("summary-bad-since", ["summary", "--since", "bogus"]),
        ("jobs", ["jobs"]),
        ("jobs-json", ["jobs", "--json"]),
        ("jobs-by-label", ["jobs", "--by", "label"]),
        ("jobs-by-as-json", ["jobs", "--by", "as", "--json"]),
        ("jobs-by-repo", ["jobs", "--by", "repo"]),
        ("jobs-30d", ["jobs", "--since", "30d"]),
        ("jobs-by-bogus", ["jobs", "--by", "bogus"]),
        ("export-1m", ["export", "--since", A, "--until", B, "--step", "1m", "--csv"]),
        ("export-10s-2metrics", ["export", "--since", A, "--until", B, "--step", "10s", "--metrics", "cpu,mem.used", "--csv"]),
        ("export-15m-unknown", ["export", "--since", A, "--until", B, "--step", "15m", "--metrics", "cpu,load1,no.such", "--csv"]),
        ("export-1h-wall", ["export", "--since", A, "--until", B, "--step", "1h", "--wall", "--csv"]),
        ("export-30d-1d", ["export", "--since", "30d", "--until", B, "--step", "1d", "--metrics", "cpu,mem.used", "--csv"]),
        ("export-7s-odd", ["export", "--since", A, "--until", B, "--step", "7s", "--metrics", "cpu", "--csv"]),
        ("export-default-step", ["export", "--since", A, "--until", B, "--metrics", "cpu", "--csv"]),
        ("export-reversed", ["export", "--since", B, "--until", A, "--metrics", "cpu", "--csv"]),
        ("export-step0", ["export", "--since", A, "--until", B, "--step", "0", "--metrics", "cpu", "--csv"]),
        ("export-nocsv", ["export", "--since", A, "--until", B, "--metrics", "cpu"]),
        ("export-wall-only", ["export", "--since", A, "--until", B, "--step", "5m", "--metrics", "cpu", "--wall", "--csv"]),
        ("fsck", ["fsck"]),
    ]

    def runner(impl, case):
        _, args = case
        return run(ctx, [impl] + args + ["--data", dst, "--socket", os.path.join(ctx.work, "s", "none.sock"),
                                         "--config", ctx.cfg_empty], timeout=60)

    compare_group(ctx, res, "cli", cases, runner,
                  lambda i, r: norm_text(ctx, r["out"] + "\n--stderr--\n" + r["err"], i))


def group_flags(ctx, res):
    nt = lambda i, r: norm_text(ctx, r["out"] + "\n--stderr--\n" + r["err"], i, [mask_clock])  # noqa: E731
    simple = [
        ("version", ["--version"]),
        ("help", ["--help"]),
        ("unknown-option", ["--bogus"]),
        ("unknown-command", ["bogus-cmd"]),
        ("style-bogus", ["--dump", "80x24", "--style", "bogus"]),
        ("privacy-3", ["--dump", "80x24", "--privacy", "3"]),
        ("privacy-neg", ["--dump", "80x24", "--privacy", "-1"]),
        ("privacy-word", ["--dump", "80x24", "--privacy", "x"]),
        ("interval-0", ["--dump", "80x24", "--interval", "0"]),
        ("dump-0x0", ["--dump", "0x0"]),
        ("dump-1x1", ["--dump", "1x1"]),
        ("dump-x", ["--dump", "x"]),
        ("dump-huge", ["--dump", "99999x1"]),
        ("dump-1x200", ["--dump", "1x200"]),
        ("host-unknown", ["--dump", "80x24", "--host", os.path.join(ctx.work, "s", "nothere.sock")]),
        ("config-missing", ["--dump", "80x24", "--config", os.path.join(ctx.work, "cfg", "nope.toml")]),
    ]
    for z in range(10):
        simple.append(("zoom-%d" % z, ["--dump", "120x40", "--zoom", str(z)]))
        if z in (1, 3):
            simple.append(("zoom-%d-classic" % z, ["--dump", "100x30", "--zoom", str(z), "--style", "classic"]))
    simple.append(("zoom-10", ["--dump", "80x24", "--zoom", "10"]))

    def runner(impl, case):
        name, args = case
        base = [impl, "--config", ctx.cfg_fake, "--socket", ctx.sock["local"], "--data", os.path.join(ctx.work, "nodata")]
        if name.startswith("config-missing"):
            base = [impl, "--socket", ctx.sock["local"]]
        return run(ctx, base + args, timeout=40)

    compare_group(ctx, res, "flags", simple, runner, nt)

    # no terminal: the TUI must refuse (Zig: exit 2 and a message), not hang
    def notty(impl, case):
        return run(ctx, [impl, "--config", ctx.cfg_fake, "--socket", ctx.sock["local"]], timeout=10)
    compare_group(ctx, res, "flags-notty", ["no-tty"], notty, nt)

    # daemon --interval 0 on scratch data must not crash (Zig f5c23e0)
    def d_int0(impl, case):
        d = os.path.join(ctx.work, "dint0-" + os.path.basename(impl))
        os.makedirs(d, exist_ok=True)
        sock = os.path.join(ctx.work, "s", "di-" + os.path.basename(impl)[-6:] + ".sock")
        p = subprocess.Popen([impl, "daemon", "--data", d, "--socket", sock, "--interval", "0", "--config", ctx.cfg_empty],
                             stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=ctx.env)
        time.sleep(5)
        alive = p.poll() is None
        ok_api = False
        if alive:
            try:
                c = vp.Client(sock, timeout=3)
                c.send(vp.frame("i"))
                info = c.await_type("I").decode(errors="replace")
                c.close()
                ok_api = "interval=" in info
                m = re.search(r"interval=(\S+)", info)
                ok_api = m.group(1) if m else "?"
            except Exception as e:  # noqa: BLE001
                ok_api = "no answer: %s" % e
        stop_proc(p)
        err = p.stderr.read().decode(errors="replace")
        return {"rc": 0 if alive else p.returncode, "out": "alive=%s interval=%s" % (alive, ok_api), "err": err,
                "hang": False, "secs": 5}
    compare_group(ctx, res, "flags-daemon-interval0", ["daemon-interval-0"], d_int0, lambda i, r: r["out"])


def group_dump(ctx, res):
    sizes = QUICK_SIZES if ctx.quick else SIZES
    cases = []
    for view in ("btop", "classic", "jobs"):
        for host in ("local", "gpu-box", "nas"):
            for pv in (0, 1, 2):
                for sz in sizes:
                    cases.append(("%s-%s-p%d-%s" % (view, host, pv, sz), view, host, pv, sz))
    for pv in (0, 1, 2):
        for sz in sizes:
            cases.append(("fleet-p%d-%s" % (pv, sz), "fleet", "local", pv, sz))

    def runner(impl, case):
        _, view, host, pv, sz = case
        return run(ctx, tui_argv(ctx, impl, sz, view, pv, host), timeout=40)

    # noise check: the reference against itself on a few cases
    noise = 0
    for c in cases[:: max(1, len(cases) // 6)]:
        a = norm_text(ctx, runner(ctx.impls[0], c)["out"], ctx.impls[0], [mask_clock])
        b = norm_text(ctx, runner(ctx.impls[0], c)["out"], ctx.impls[0], [mask_clock])
        if a != b:
            noise += 1
            log(ctx, "noise: reference differs from itself on", c[0], "\n" + short_diff(a, b))
    log(ctx, "dump noise: %d reference self-mismatches" % noise)
    by_view = {}
    for c in cases:
        by_view.setdefault(c[1], []).append(c)
    for view, cs in by_view.items():
        compare_group(ctx, res, "dump-fake-" + view, cs, runner,
                      lambda i, r: norm_text(ctx, r["out"], i, [mask_clock]) + ("" if r["rc"] == 0 else "\nrc=%s %s" % (r["rc"], r["err"][-300:])))


def group_dump_hist(ctx, res):
    """Graphs and per-core history from real recorded query results (gaps,
    multi-sample and partial buckets, min != max, 1m/15m tiers): host views
    at every size and zoom level, and the fleet view."""
    sizes = QUICK_SIZES if ctx.quick else SIZES
    cases = []
    for host in ("mac-hist", "lin-hist"):
        for view in ("btop", "classic"):
            for sz in sizes:
                cases.append(("%s-%s-%s" % (view, host, sz), host, sz, ["--style", view]))
            for z in range(1, 5):
                # zoom steps depend on the width: these are the ones recorded
                for sz in ("120x40", "80x24") + (("200x60",) if view == "classic" else ()):
                    cases.append(("%s-%s-z%d-%s" % (view, host, z, sz), host, sz, ["--style", view, "--zoom", str(z)]))
    for sz in sizes:
        cases.append(("fleet-%s" % sz, "mac-hist", sz, ["--fleet"]))

    def runner(impl, case):
        _, host, sz, extra = case
        a = [impl, "--config", ctx.cfg_hist, "--socket", ctx.sock["mac-hist"],
             "--data", os.path.join(ctx.work, "nodata"), "--dump", sz] + extra
        if host != "mac-hist":
            a += ["--host", host]
        return run(ctx, a, timeout=40)
    compare_group(ctx, res, "dump-real-history", cases, runner,
                  lambda i, r: norm_text(ctx, r["out"], i, [mask_clock]) + ("" if r["rc"] == 0 else "\nrc=%s %s" % (r["rc"], r["err"][-300:])))


def start_daemon(ctx, impl, tag):
    d = os.path.join(ctx.work, "dd-" + tag)
    os.makedirs(d, exist_ok=True)
    sock = os.path.join(ctx.work, "s", "d-" + tag + ".sock")
    errf = open(os.path.join(ctx.out, "daemon-%s.stderr" % tag), "ab")
    try:
        os.unlink(sock)  # stale socket of a crashed scratch daemon
    except FileNotFoundError:
        pass
    p = subprocess.Popen([impl, "daemon", "--data", d, "--socket", sock, "--config", ctx.cfg_empty],
                         stdin=subprocess.DEVNULL, stdout=errf, stderr=errf, env=ctx.env)
    t_end = time.time() + 15
    while time.time() < t_end and p.poll() is None:
        if os.path.exists(sock) and healthy(sock):
            break
        time.sleep(0.2)
    return p, sock


def daemon_info(sock):
    c = vp.Client(sock, timeout=5)
    c.send(vp.frame("i") + vp.frame("s"))
    info = c.await_type("I").decode("utf-8", "replace")
    _, entries = vp.parse_directory(c.await_type("D"))
    n_live = 0
    t_end = time.time() + 5
    while time.time() < t_end and n_live < 2:
        ty, p = c.recv_frame()
        if ty == "L":
            n_live += 1
        elif ty == "D":
            _, entries = vp.parse_directory(p)
    c.close()
    return info, entries, n_live


def daemon_answers(sock):
    """The daemon's process list (by memory, top 50, two requests 2 s apart so
    rates exist) and its sensor rows as (group, label, unit)."""
    c = vp.Client(sock, timeout=10)
    for _ in range(2):
        c.send(vp.frame("p", struct.pack("<BH", 1, 50)))
        procs = c.await_type("P").decode("utf-8", "replace")
        time.sleep(2)
    c.send(vp.frame("n"))
    sens = c.await_type("N").decode("utf-8", "replace")
    c.close()
    head, _, body = procs.partition("\n\n")
    hdr = dict(l.split("=", 1) for l in head.splitlines() if "=" in l)
    rows = [l.split("\t") for l in body.splitlines() if l]
    srows = set(tuple(l.split("\t")[:3]) for l in sens.splitlines() if l.count("\t") >= 3)
    return (hdr, rows), srows


def compare_procs(r, i):
    """ok when the port lists processes like the reference: same sort keys and
    energy kind, a process count within a factor of 2, and at least half of the
    reference's top-20 PIDs by memory among its own top 50."""
    (rh, rr), (ih, ir) = r, i
    notes = []
    if not ir:
        return "differs", "no process rows (reference: %d)" % len(rr)
    for k in ("keys", "energy"):
        if rh.get(k) != ih.get(k):
            notes.append("%s: ref %s, impl %s" % (k, rh.get(k), ih.get(k)))
    try:
        rc, ic = int(rh.get("procs", 0)), int(ih.get("procs", 0))
        if not (rc / 2 <= ic <= rc * 2):
            notes.append("procs: ref %d, impl %d" % (rc, ic))
    except ValueError:
        notes.append("procs not a number")
    top = set(row[0] for row in rr[:20])
    mine = set(row[0] for row in ir)
    if top and len(top & mine) < len(top) / 2:
        notes.append("top-20 PIDs by memory: %d of %d in impl's list" % (len(top & mine), len(top)))
    return ("differs", "\n".join(notes)) if notes else ("ok",)


def group_daemon(ctx, res):
    """Scratch daemons: compare info keys and series names, then dump every
    TUI against the reference daemon and against each port's own daemon."""
    ctx.daemons = {}
    for i in ctx.impls:
        tag = re.sub(r"[^a-z0-9]", "", os.path.basename(i))[-8:]
        ctx.daemons[i] = start_daemon(ctx, i, tag)
    time.sleep(6)
    infos = {}
    for i, (p, sock) in ctx.daemons.items():
        if p.poll() is not None:
            res.add("daemon-start", i, "crash", "exited rc=%s" % p.returncode)
            continue
        try:
            infos[i] = daemon_info(sock)
            res.add("daemon-start", i, "ok")
        except Exception as e:  # noqa: BLE001
            res.add("daemon-start", i, "hang" if isinstance(e, socket.timeout) else "error", repr(e))
    ref = ctx.impls[0]

    def keyset(info):
        ks = set()
        for line in info.splitlines():
            k, _, v = line.partition("=")
            if k in ("version", "impl"):  # "impl" names the port (extra keys are allowed)
                continue
            ks.add(k + ("=" + v if k in ("os", "proto", "interval", "source", "cores", "cores.e", "jobs", "rapl") or k.startswith(("if.", "fs.", "gpu.")) else ""))
        return ks
    if ref in infos:
        rk = keyset(infos[ref][0])
        rs = set(n for n, _ in infos[ref][1])
        rsc = dict(infos[ref][1])
        for i in ctx.impls:
            if i not in infos:
                continue
            ik = keyset(infos[i][0])
            if ik == rk:
                res.add("daemon-info-keys", i, "identical")
            else:
                res.add("daemon-info-keys", i, "differs", "only ref: %s\nonly impl: %s" % (sorted(rk - ik), sorted(ik - rk)))
            iset = set(n for n, _ in infos[i][1])
            isc = dict(infos[i][1])
            scale_diff = sorted(n for n in rs & iset if rsc[n] != isc[n])
            if iset == rs and not scale_diff:
                res.add("daemon-series", i, "identical")
            else:
                res.add("daemon-series", i, "differs", "only ref: %s\nonly impl: %s\nscale differs: %s" % (
                    sorted(rs - iset), sorted(iset - rs), scale_diff))
            res.add("daemon-live", i, "ok" if infos[i][2] >= 1 else "differs", "live frames in 5s: %d" % infos[i][2])
    # Each daemon's own answers against the reference daemon's: the TUI dumps
    # below compare clients talking to one daemon, so a daemon that serves an
    # empty process list or drops sensors on some platform (an arm64 open flag,
    # a struct offset) would pass them. Same host, same moment: compare shape.
    answers = {}
    for i, (p, sock) in ctx.daemons.items():
        if i in infos:
            try:
                answers[i] = daemon_answers(sock)
            except Exception as e:  # noqa: BLE001
                res.add("daemon-procs", i, "hang" if isinstance(e, socket.timeout) else "error", repr(e))
    if ref in answers:
        rp, rn = answers[ref]
        for i, (ip, inn) in answers.items():
            res.add("daemon-procs", i, *compare_procs(rp, ip))
            # macOS lists an SMC current, power or voltage only while it reads
            # non-zero, so those rows come and go between two daemons' reads:
            # for them only the group must be present; every other row exactly.
            def stable(rows):
                return set(r for r in rows if r[0] not in ("current", "power", "voltage")) | \
                    set((r[0],) for r in rows if r[0] in ("current", "power", "voltage"))
            sr, si = stable(rn), stable(inn)
            if sr == si:
                res.add("daemon-sensors", i, "identical")
            else:
                res.add("daemon-sensors", i, "differs", "only ref: %s\nonly impl: %s" % (sorted(sr - si), sorted(si - sr)))
    # TUI dumps against real daemons, values masked
    sizes = ["160x50", "80x24", "40x12"] if not ctx.quick else ["80x24"]
    for di, (p, sock) in ctx.daemons.items():
        if di not in infos:
            continue
        cases = [("%s-p%d-%s" % (v, pv, sz), v, pv, sz) for v in ("btop", "classic") for pv in (0, 2) for sz in sizes]

        def runner(impl, case, sock=sock):
            _, v, pv, sz = case
            a = [impl, "--config", ctx.cfg_empty, "--socket", sock, "--dump", sz]
            if pv:
                a += ["--privacy", str(pv)]
            if v == "classic":
                a += ["--style", "classic"]
            return run(ctx, a, timeout=40)
        compare_group(ctx, res, "dump-real-daemon-" + os.path.basename(di), cases, runner,
                      lambda i, r: mask_live(norm_text(ctx, r["out"], i, [mask_clock])))


# ----------------------------------------------------------- hostile daemon
def group_hostile_daemon(ctx, res):
    scen = []
    randomized = {"truncate", "bitflip", "extreme-int", "random-bytes"}
    for k, (name, _) in enumerate(fakedaemon.SCENARIOS):
        for seed in ((1, 2, 3) if name in randomized and not ctx.quick else (1,)):
            scen.append((k, name, seed))
    views = [("btop", []), ("classic-zoom2", ["--style", "classic", "--zoom", "2"]), ("jobs", ["--jobs"]),
             ("fleet", ["--fleet"]), ("btop-small", [])]
    hd = os.path.join(ctx.work, "hostile")
    os.makedirs(hd, exist_ok=True)
    cases = []
    procs = []
    for k, name, seed in scen:
        sock = os.path.join(ctx.work, "s", "h%d-%d.sock" % (k, seed))
        procs.append(start_fake(ctx, sock, "gpu-box", "hostile", k, seed))
        cfg = os.path.join(hd, "h%d-%d.toml" % (k, seed))
        with open(cfg, "w") as f:
            f.write('[api]\nsocket = "%s"\n[hosts]\nb = "%s"\nc = "%s"\n' % (sock, sock, sock))
        for vname, extra in views:
            cases.append(("%s-s%d-%s" % (name, seed, vname), sock, cfg, vname, extra))

    def runner(impl, case):
        _, sock, cfg, vname, extra = case
        size = "30x10" if vname == "btop-small" else "120x40"
        return run(ctx, [impl, "--config", cfg, "--socket", sock, "--dump", size] + extra, timeout=45)

    compare_group(ctx, res, "hostile-daemon", cases, runner, lambda i, r: "", compare=False)
    for p in procs:
        stop_proc(p)


# ----------------------------------------------------------- hostile client
def raw_conn(sock):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5)
    s.connect(sock)
    return s


def answer_of(s, timeout=5):
    """Type of the first answer frame (skipping L/D), or closed/timeout."""
    s.settimeout(timeout)
    buf = b""
    t_end = time.time() + timeout
    try:
        while time.time() < t_end:
            while len(buf) >= 5:
                n = struct.unpack("<I", buf[:4])[0]
                if len(buf) < 4 + n:
                    break
                ty = chr(buf[4])
                p = buf[5:4 + n]
                buf = buf[4 + n:]
                if ty in "LD":
                    continue
                if ty == "E":
                    return "E:" + p.decode(errors="replace")[:40]
                if ty == "R":
                    try:
                        _, _, nb, tier, ser = vp.parse_result(p)
                        return "R(nb=%d,ns=%d,tier=%s)" % (nb, len(ser), tier)
                    except ValueError:
                        return "R(corrupt)"
                return ty
            d = s.recv(1 << 20)
            if not d:
                return "closed"
            buf += d
    except socket.timeout:
        return "timeout"
    except OSError as e:
        return "closed(%s)" % e.__class__.__name__
    return "timeout"


def healthy(sock):
    try:
        c = vp.Client(sock, timeout=4)
        c.send(vp.frame("i"))
        c.await_type("I")
        c.close()
        return True
    except Exception:  # noqa: BLE001
        return False


def rss_kib(pid):
    try:
        o = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True, timeout=5).stdout
        return int(o.strip() or 0)
    except Exception:  # noqa: BLE001
        return 0


I64MIN, I64MAX = -2**63, 2**63 - 1


def client_probes(now):
    q = vp.query
    probes = [
        ("q-i64-full", q(I64MIN, I64MAX, 1, ["cpu"])),
        ("q-i64-step-max", q(I64MIN, I64MAX, 0xFFFFFFFF, ["cpu"])),
        ("q-step0", q(now - 3600, now, 0, ["cpu"])),
        ("q-end-before-start", q(now, now - 3600, 60, ["cpu"])),
        ("q-empty-range", q(now, now, 60, ["cpu"])),
        ("q-nb-200000", q(now - 200000, now, 1, ["cpu"])),
        ("q-nb-200001", q(now - 200001, now, 1, ["cpu"])),
        ("q-near-i64max", q(I64MAX - 10, I64MAX, 1, ["cpu"])),
        ("q-near-i64min", q(I64MIN, I64MIN + 10, 1, ["cpu"])),
        ("q-year-9999", q(253402300799, 253402300799 + 600, 60, ["cpu"])),
        ("q-negative-times", q(-86400, -3600, 60, ["cpu"])),
        ("q-n0", q(now - 600, now, 60, [])),
        ("q-n65535", q(now - 600, now, 60, ["cpu"] * 65535)),
        ("q-bad-names", q(now - 600, now, 60, ["", "\udcff\udcfe", "../../etc/passwd", "cpu\x00x", "c." + "9" * 30, "x" * 1000])),
        ("q-name-65535", q(now - 600, now, 60, ["y" * 65535])),
        ("q-big-answer", q(now - 200000, now, 1, ["cpu", "mem.used", "load1", "c.0", "c.1"] * 3)),
        ("q-short-payload", vp.frame("q", struct.pack("<qq", now - 60, now))),
        ("q-n-lies", vp.frame("q", struct.pack("<qqIH", now - 60, now, 1, 5) + vp.str16("cpu"))),
        ("q-str-lies", vp.frame("q", struct.pack("<qqIH", now - 60, now, 1, 1) + struct.pack("<H", 60000) + b"cpu")),
        ("j-i64min", vp.frame("j", struct.pack("<q", I64MIN))),
        ("j-i64max", vp.frame("j", struct.pack("<q", I64MAX))),
        ("j-short", vp.frame("j", b"\x01")),
        ("j-empty", vp.frame("j")),
        ("k-empty", vp.frame("k", vp.str16(""))),
        ("k-traversal", vp.frame("k", vp.str16("../../../../etc/passwd"))),
        ("k-nul", vp.frame("k", vp.str16("L1\x00x"))),
        ("k-long", vp.frame("k", vp.str16("L" * 65535))),
        ("k-short", vp.frame("k", b"\xff")),
        ("i-with-payload", vp.frame("i", b"x" * 1000)),
        ("unknown-type", vp.frame("Z", b"abc")),
        ("type-only-q", vp.frame("q")),
        ("len-zero", struct.pack("<I", 0)),
        ("len-1MiB+1", struct.pack("<IB", (1 << 20) + 1, ord("q")) + b"\0" * 64),
        ("len-4GiB", struct.pack("<IB", 0xFFFFFFFF, ord("q"))),
        ("len-exactly-1MiB", max_request(now)),
        ("pipelined-1.5MiB", vp.query(now - 600, now, 60, ["cpu"]) * (3 * (1 << 19) // 40)),
        ("half-header", b"\x05\x00"),
        ("half-payload", struct.pack("<IB", 30, ord("q")) + b"\0" * 10),
    ]
    return probes


def max_request(now):
    """A valid query whose frame length is exactly 1 MiB (the documented maximum)."""
    head = 8 + 8 + 4 + 2
    want = (1 << 20) - 1 - head  # bytes of names (type byte counts in len)
    names = []
    while want > 0:
        n = min(65535, want - 2)
        names.append("z" * n)
        want -= n + 2
    f = vp.query(now - 600, now, 60, names)
    assert struct.unpack("<I", f[:4])[0] == 1 << 20, struct.unpack("<I", f[:4])[0]
    return f


def group_hostile_client(ctx, res):
    if not getattr(ctx, "daemons", None):
        ctx.daemons = {}
        for i in ctx.impls:
            tag = re.sub(r"[^a-z0-9]", "", os.path.basename(i))[-8:]
            ctx.daemons[i] = start_daemon(ctx, i, tag)
        time.sleep(6)
    now = int(time.time())
    probes = client_probes(now)
    answers = {}

    def probe_impl(i):
        p, sock = ctx.daemons[i]
        tag = re.sub(r"[^a-z0-9]", "", os.path.basename(i))[-8:]
        out = {}
        rss0 = rss_kib(p.pid)
        for name, data in probes:
            if p.poll() is not None:
                # a crash is charged to the probe that caused it; restart so
                # every later probe is still tested
                p, sock = start_daemon(ctx, i, tag)
                ctx.daemons[i] = (p, sock)
            try:
                s = raw_conn(sock)
                s.sendall(data)
                if name.startswith("half"):
                    time.sleep(0.5)
                    ans = "(half frame left open)"
                elif name == "q-big-answer":
                    # pipeline many large answers without reading: the 8 MiB unread-output cap
                    for _ in range(20):
                        s.sendall(data)
                    time.sleep(2)
                    ans = "(20 unread big answers)"
                else:
                    ans = answer_of(s, 8)
                ok = healthy(sock)
                s.close()
            except Exception as e:  # noqa: BLE001
                ans, ok = "connect failed: %r" % e, healthy(sock)
            if not ok:
                try:  # a dying daemon may not be reaped yet
                    p.wait(3)
                except subprocess.TimeoutExpired:
                    pass
            alive = p.poll() is None
            st = "ok" if (alive and ok) else ("crash" if not alive else "hang")
            if not alive:
                ans += " (daemon died rc=%s)" % p.returncode
            out[name] = (st, ans)
        if p.poll() is not None:
            p, sock = start_daemon(ctx, i, tag)
            ctx.daemons[i] = (p, sock)
            time.sleep(3)
        # 100 idle connections (the daemons serve at most 64), then a real
        # client must still be served, and a TUI must not be killed
        idle = []
        fails = 0
        t_end = time.time() + 20
        while len(idle) < 100 and time.time() < t_end:
            try:
                idle.append(raw_conn(sock))
            except Exception:  # noqa: BLE001
                fails += 1
                time.sleep(0.05)
        time.sleep(1)
        t0 = time.time()
        ok = healthy(sock)
        dt = time.time() - t0
        tui = run(ctx, [i, "--config", ctx.cfg_empty, "--socket", sock, "--dump", "80x24", "--jobs"], timeout=40)
        tui_st = classify(tui) or "ok"
        for s in idle:
            s.close()
        time.sleep(1)
        ok_after = healthy(sock)
        det = "held %d idle (%d connect errors); new client served=%s; after closing them served=%s" % (
            len(idle), fails, ok, ok_after)
        if p.poll() is not None:
            out["100-idle-conns"] = ("crash", det)
        elif not ok_after:
            out["100-idle-conns"] = ("hang", det)
        elif not ok:
            out["100-idle-conns"] = ("fail", det + " (idle clients lock everyone out: no idle timeout)")
        else:
            out["100-idle-conns"] = ("ok", det)
        out["tui-while-64-held"] = (tui_st, "TUI --dump --jobs while 64+ clients held: rc=%s %s" % (
            tui["rc"], (tui["err"].strip().splitlines() or [""])[-1][:120]))
        rss1 = rss_kib(p.pid)
        out["rss-growth"] = ("ok" if rss1 - rss0 < 200 * 1024 else "differs", "RSS %d -> %d KiB" % (rss0, rss1))
        return i, out

    with cf.ThreadPoolExecutor(min(ctx.jobs, len(ctx.impls))) as ex:
        for i, out in ex.map(probe_impl, ctx.impls):
            answers[i] = out
    ref = ctx.impls[0]
    lines = []
    for i in ctx.impls:
        for name, (st, ans) in answers[i].items():
            check = "hostile-client"
            res.add(check, i, st, "%s -> %s" % (name, ans), name)
            if i != ref and st == "ok" and answers[ref].get(name, ("", ""))[0] == "ok":
                ra = answers[ref][name][1]
                if re.sub(r"\d+", "#", ra) != re.sub(r"\d+", "#", ans) and not name.startswith(("half", "q-big", "100", "rss", "tui-")):
                    res.add("hostile-client-answers", i, "differs", "%s: ref %s, impl %s" % (name, ra, ans), name)
                else:
                    res.add("hostile-client-answers", i, "identical")
            lines.append("%-28s %-12s %-8s %s" % (name, os.path.basename(i), st, ans))
    with open(os.path.join(ctx.out, "hostile-client.txt"), "w") as f:
        f.write("\n".join(lines) + "\n")


# ------------------------------------------------------------ hostile auth
AUTH_CONTEXT = b"bedside-auth-v1"


def auth_frames(seq_timeout, s):
    """Every frame type until the connection closes or goes quiet:
    'A,E:AuthFailed,closed'."""
    out = []
    buf = b""
    s.settimeout(seq_timeout)
    t_end = time.time() + seq_timeout
    try:
        while time.time() < t_end and len(out) < 8:
            while len(buf) >= 5:
                n = struct.unpack("<I", buf[:4])[0]
                if len(buf) < 4 + n:
                    break
                ty, p = chr(buf[4]), buf[5:4 + n]
                buf = buf[4 + n:]
                out.append("E:" + p.decode(errors="replace")[:24] if ty == "E" else ty)
            d = s.recv(1 << 16)
            if not d:
                out.append("closed")
                return ",".join(out)
            buf += d
    except socket.timeout:
        out.append("open")
    except OSError as e:
        out.append("closed(%s)" % e.__class__.__name__)
    return ",".join(out)


def auth_login(addr, name, secret, timeout=5):
    """A client authenticated with the token (name, secret), or an exception."""
    import hmac
    import hashlib
    c = vp.Client(addr, timeout=timeout)
    c.send(vp.frame("a"))
    p = c.await_type("A")
    if p[0] == 0:
        return c
    mac = hmac.new(secret, p[1:33] + AUTH_CONTEXT, hashlib.sha256).digest()
    c.send(vp.frame("h", vp.str16(name) + mac))
    c.await_type("K")
    return c


def group_hostile_auth(ctx, res):
    """A scratch daemon of the reference with auth = required (the frozen
    ports have no auth): handshake frames that are wrong in every way over
    TCP from 127.0.0.1, which the rate limit soon blocks; then, over the
    IPv6 loopback with a good token, the hostile-client probes. The daemon
    must stay up and keep serving the good token and the Unix socket."""
    import hmac
    import hashlib
    import random
    ref = ctx.impls[0]
    d = os.path.join(ctx.work, "auth")
    os.makedirs(d, exist_ok=True)
    secret = os.urandom(32)
    tokens = os.path.join(d, "tokens")
    fd = os.open(tokens, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.write(fd, ("parity %s\n" % secret.hex()).encode())
    os.close(fd)
    with socket.socket() as t:
        t.bind(("127.0.0.1", 0))
        port = t.getsockname()[1]
    cfg = os.path.join(d, "auth.toml")
    with open(cfg, "w") as f:
        f.write('[api]\nlisten = ["127.0.0.1:%d", "[::1]:%d"]\nauth = "required"\ntokens = "%s"\n' % (port, port, tokens))
    sock = os.path.join(ctx.work, "s", "auth.sock")
    errf = open(os.path.join(ctx.out, "daemon-auth.stderr"), "ab")
    p = subprocess.Popen([ref, "daemon", "--data", os.path.join(d, "data"), "--socket", sock, "--config", cfg],
                         stdin=subprocess.DEVNULL, stdout=errf, stderr=errf, env=ctx.env)
    ctx.daemons = getattr(ctx, "daemons", None) or {}
    ctx.daemons["auth"] = (p, sock)
    t_end = time.time() + 15
    while time.time() < t_end and p.poll() is None and not (os.path.exists(sock) and healthy(sock)):
        time.sleep(0.2)
    time.sleep(2)
    v4 = "127.0.0.1:%d" % port
    v6 = "[::1]:%d" % port
    try:
        auth_login(v6, "parity", secret).close()
        good = v6
    except Exception:  # noqa: BLE001
        good = None
        log(ctx, "hostile-auth: no IPv6 loopback; good-token checks use 127.0.0.1 before the probes only")

    def good_ok():
        if good is None:
            return True
        try:
            c = auth_login(good, "parity", secret)
            c.send(vp.frame("i"))
            c.await_type("I")
            c.close()
            return True
        except Exception:  # noqa: BLE001
            return False

    h = lambda payload: vp.frame("h", payload)  # noqa: E731
    zero_mac = b"\0" * 32
    refused = ("E:AuthFailed", "E:RateLimited")
    probes = [
        # (name, bytes, expected answers, any of; "A?" = A or E:RateLimited)
        ("v1-client-info", vp.frame("i"), ["E:AuthRequired,closed"]),
        ("v1-client-pipelined", vp.frame("i") + vp.frame("s") + vp.query(0, 60, 1, ["cpu"]), ["E:AuthRequired,closed"]),
        ("v1-subscribe-first", vp.frame("s"), ["E:AuthRequired,closed"]),
        ("h-without-a", h(vp.str16("parity") + zero_mac), ["E:AuthState,closed"]),
        ("a-twice", vp.frame("a") + vp.frame("a"), ["A,E:AuthState,closed", "E:RateLimited,closed"]),
        ("a-with-payload", vp.frame("a", b"x" * 900), ["A,open", "E:RateLimited,closed"]),
        ("a-then-silence", vp.frame("a"), ["A,open", "E:RateLimited,closed"]),
        ("h-zero-mac", vp.frame("a") + h(vp.str16("parity") + zero_mac), ["A,%s,closed" % r for r in refused] + ["E:RateLimited,closed"]),
        ("h-unknown-name", vp.frame("a") + h(vp.str16("nobody") + zero_mac), ["A,%s,closed" % r for r in refused] + ["E:RateLimited,closed"]),
        ("h-empty", vp.frame("a") + h(b""), ["A,E:AuthCorrupt,closed", "A,E:RateLimited,closed", "E:RateLimited,closed"]),
        ("h-short-mac", vp.frame("a") + h(vp.str16("parity") + b"\1" * 31), ["A,E:AuthCorrupt,closed", "A,E:RateLimited,closed", "E:RateLimited,closed"]),
        ("h-trailing", vp.frame("a") + h(vp.str16("parity") + zero_mac + b"x"), ["A,E:AuthCorrupt,closed", "A,E:RateLimited,closed", "E:RateLimited,closed"]),
        ("h-name-lies", vp.frame("a") + h(struct.pack("<H", 60000) + b"parity" + zero_mac), ["A,E:AuthCorrupt,closed", "A,E:RateLimited,closed", "E:RateLimited,closed"]),
        ("h-bad-utf8-name", vp.frame("a") + h(struct.pack("<H", 2) + b"\xff\xfe" + zero_mac), ["A,E:AuthCorrupt,closed", "A,E:RateLimited,closed", "E:RateLimited,closed"]),
        ("h-name-64k", vp.frame("a") + h(vp.str16("n" * 65535) + zero_mac), ["A,closed", "E:RateLimited,closed"]),
        ("preauth-1KiB+1", struct.pack("<IB", 1025, ord("i")) + b"\0" * 1024, ["closed"]),
        ("preauth-len-4GiB", struct.pack("<IB", 0xFFFFFFFF, ord("a")), ["closed"]),
        ("preauth-len-zero", struct.pack("<I", 0), ["closed"]),
        ("half-a", b"\x01\x00", ["open"]),
        ("unknown-type", vp.frame("Z", b"abc"), ["E:AuthRequired,closed"]),
    ]
    out = {}
    for name, data, want in probes:
        try:
            s = socket.create_connection(("127.0.0.1", port), timeout=5)
            s.sendall(data)
            ans = auth_frames(1.5, s)
            s.close()
        except Exception as e:  # noqa: BLE001
            ans = "connect failed: %r" % e
        alive = p.poll() is None
        ok = alive and healthy(sock) and good_ok()
        ans = re.sub(r"closed\([A-Za-z]+\)", "closed", ans)
        st = "crash" if not alive else ("hang" if not ok else ("ok" if ans in want or (ans == "closed" and "A,closed" in want) else "differs"))
        out[name] = (st, "%s (want %s)" % (ans, " | ".join(want)) if st == "differs" else ans)
        if not alive:
            break
    # replay: a response captured on one connection, sent on another
    if good is not None and p.poll() is None:
        c = vp.Client(good, timeout=5)
        c.send(vp.frame("a"))
        nonce = c.await_type("A")[1:33]
        resp = vp.frame("h", vp.str16("parity") + hmac.new(secret, nonce + AUTH_CONTEXT, hashlib.sha256).digest())
        c.send(resp)
        c.await_type("K")
        c.close()
        s = socket.create_connection(("127.0.0.1", port), timeout=5)
        s.sendall(vp.frame("a") + resp)
        ans = auth_frames(1.5, s)
        s.close()
        out["replayed-response"] = ("ok" if ans in ["A,%s,closed" % r for r in refused] + ["E:RateLimited,closed"] else "differs", ans)
    # random handshake frames: crash or hang only
    rnd = random.Random(7)
    bad = 0
    for k in range(300 if not ctx.quick else 60):
        base = vp.frame("a") + h(vp.str16("parity") + zero_mac)
        b = bytearray(base)
        for _ in range(rnd.randint(1, 4)):
            op = rnd.randrange(3)
            if op == 0 and b:
                b[rnd.randrange(len(b))] = rnd.randrange(256)
            elif op == 1 and b:
                del b[rnd.randrange(len(b)):]
            else:
                b += bytes(rnd.randrange(256) for _ in range(rnd.randint(1, 40)))
        try:
            s = socket.create_connection(("127.0.0.1", port), timeout=2)
            s.sendall(bytes(b))
            auth_frames(0.2, s)
            s.close()
        except OSError:
            pass
        if p.poll() is not None:
            bad += 1
            break
    out["fuzzed-handshakes"] = ("crash" if bad else ("ok" if healthy(sock) and good_ok() else "hang"),
                                "%d mutated a+h frame pairs" % (k + 1))
    # five more failures a second apart (some may already be refused):
    # then 127.0.0.1 is blocked, while the good token elsewhere is not
    for _ in range(5):
        try:
            s = socket.create_connection(("127.0.0.1", port), timeout=2)
            s.sendall(vp.frame("a") + h(vp.str16("parity") + zero_mac))
            auth_frames(1.0, s)
            s.close()
        except OSError:
            pass
        time.sleep(1.05)
    try:
        auth_login(v4, "parity", secret).close()
        ans = "served"
    except Exception as e:  # noqa: BLE001
        ans = str(e)
    out["rate-limit-blocks-source"] = ("ok" if "RateLimited" in ans else "differs", ans)
    # the hostile-client probes, authenticated
    if good is not None:
        for name, data in client_probes(int(time.time())):
            if p.poll() is not None:
                break
            try:
                c = auth_login(good, "parity", secret)
                c.s.sendall(data)
                if name.startswith("half") or name == "q-big-answer":
                    time.sleep(0.5)
                    ans = "(sent)"
                else:
                    ans = answer_of(c.s, 8)
                c.close()
            except Exception as e:  # noqa: BLE001
                ans = "failed: %r" % e
            alive = p.poll() is None
            ok = alive and healthy(sock) and good_ok()
            out["authed-" + name] = ("crash" if not alive else ("ok" if ok else "hang"), ans)
    lines = []
    for name, (st, ans) in out.items():
        res.add("hostile-auth", ref, st, "%s -> %s" % (name, ans), name)
        lines.append("%-30s %-8s %s" % (name, st, ans))
    with open(os.path.join(ctx.out, "hostile-auth.txt"), "w") as f:
        f.write("\n".join(lines) + "\n")


# ------------------------------------------------------------- pty helpers
class PtyTui:
    def __init__(self, ctx, argv, cols=100, rows=30):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.execvpe(argv[0], argv, ctx.env)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        os.kill(self.pid, signal.SIGWINCH)
        self.buf = b""
        self.marks = []  # (time, total bytes)
        self.status = None

    def pump(self, secs):
        t_end = time.time() + secs
        while time.time() < t_end:
            r, _, _ = select.select([self.fd], [], [], max(0.0, min(0.2, t_end - time.time())))
            if r:
                try:
                    d = os.read(self.fd, 65536)
                except OSError:
                    d = b""
                if not d:
                    self.reap(0.2)
                    if self.status is not None:
                        return
                    time.sleep(0.1)
                    continue
                self.buf += d
                self.marks.append((time.time(), len(self.buf)))
            self.reap(0)

    def reap(self, wait):
        if self.status is not None:
            return self.status
        t_end = time.time() + wait
        while True:
            pid, st = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.status = st
                return st
            if time.time() >= t_end:
                return None
            time.sleep(0.05)

    def bytes_since(self, t):
        before = [n for (tt, n) in self.marks if tt < t]
        return len(self.buf) - (before[-1] if before else 0)

    def text_since(self, t):
        before = [n for (tt, n) in self.marks if tt < t]
        return ANSI_RE.sub("", self.buf[(before[-1] if before else 0):].decode("utf-8", "replace"))

    def key(self, k):
        try:
            os.write(self.fd, k)
        except OSError:
            pass

    def quit(self):
        self.key(b"q")
        self.pump(3)
        if self.reap(1) is None:
            os.kill(self.pid, signal.SIGKILL)
            self.reap(2)
            return "hang"
        st = self.status
        if os.WIFSIGNALED(st):
            return "crash(signal %d)" % os.WTERMSIG(st)
        return "exit %d" % os.WEXITSTATUS(st)


def group_stall(ctx, res):
    """Fake daemon in live mode; SIGSTOP it for 20 s, then SIGCONT. The TUI
    must stay responsive, and afterwards get live data again."""
    stall = ctx.stall_secs

    def one(i):
        tag = re.sub(r"[^a-z0-9]", "", os.path.basename(i))[-8:]
        sock = os.path.join(ctx.work, "s", "st-%s.sock" % tag)
        logf = os.path.join(ctx.out, "stall-%s.log" % tag)
        fk = start_fake(ctx, sock, "gpu-box", "live", logf=logf)
        cfg = os.path.join(ctx.work, "cfg", "stall-%s.toml" % tag)
        with open(cfg, "w") as f:
            f.write('[api]\nsocket = "%s"\n' % sock)
        t = PtyTui(ctx, [i, "--config", cfg, "--socket", sock])
        t.pump(5)
        drew = len(t.buf) > 500
        os.kill(fk.pid, signal.SIGSTOP)
        t_stop = time.time()
        t.pump(min(12, stall - 3))
        t_key = time.time()
        t.key(b"b")
        t.pump(3)
        responsive = t.bytes_since(t_key) > 200
        t.key(b"b")
        t.pump(max(0, stall - (time.time() - t_stop)))
        os.kill(fk.pid, signal.SIGCONT)
        t_cont = time.time()
        t.pump(20)
        lives_after = 0
        subs_after = 0
        with open(logf) as f:
            for line in f:
                parts = line.split()
                if float(parts[0]) > t_cont + 2:
                    if parts[1] == "live":
                        lives_after += 1
                    if parts[1] == "req" and parts[3] == "s":
                        subs_after += 1
        drawing_after = t.bytes_since(time.time() - 6) > 0
        q = t.quit()
        stop_proc(fk)
        return i, {"drew": drew, "responsive_during_stall": responsive, "lives_after": lives_after,
                   "resubscribed": subs_after, "drawing_after": drawing_after, "quit": q}

    with cf.ThreadPoolExecutor(min(ctx.jobs, len(ctx.impls))) as ex:
        for i, r in ex.map(one, ctx.impls):
            det = json.dumps(r)
            if r["quit"].startswith("crash") or (r["quit"] != "exit 0" and r["quit"] != "hang" and not r["drew"]):
                st = "crash"
            elif r["quit"] == "hang":
                st = "hang"
            elif not r["drew"]:
                st = "error"
            elif r["lives_after"] >= 5 and r["drawing_after"] and r["responsive_during_stall"]:
                st = "ok"
            elif not r["responsive_during_stall"]:
                st = "hang"
            else:
                st = "differs"
            res.add("stall-recover", i, st, det)


def group_nodaemon(ctx, res):
    absent = os.path.join(ctx.work, "s", "absent.sock")

    # 1: --dump with no daemon must sample locally (not show "loading")
    def runner(impl, case):
        return run(ctx, [impl, "--config", ctx.cfg_empty, "--socket", absent, "--dump", case], timeout=40)

    def nd_norm(i, r):
        out = r["out"]
        has_pct = bool(re.search(r"\d+%", out))
        return "rc=%s local-data=%s loading=%s" % (r["rc"], has_pct, "loading" in out or "connecting" in out)
    compare_group(ctx, res, "nodaemon-dump", ["100x30", "40x12"], runner, nd_norm)

    # 2: interactive: falls back, then connects when a daemon appears
    def one(i):
        tag = re.sub(r"[^a-z0-9]", "", os.path.basename(i))[-8:]
        sock = os.path.join(ctx.work, "s", "nd-%s.sock" % tag)
        logf = os.path.join(ctx.out, "nodaemon-%s.log" % tag)
        cfg = os.path.join(ctx.work, "cfg", "nd-%s.toml" % tag)
        with open(cfg, "w") as f:
            f.write('[api]\nsocket = "%s"\n' % sock)
        t = PtyTui(ctx, [i, "--config", cfg, "--socket", sock])
        t.pump(6)
        txt = t.text_since(0)
        local = bool(re.search(r"\d+%", txt))
        fk = start_fake(ctx, sock, "gpu-box", "live", logf=logf)
        t.pump(25)
        connected = False
        with open(logf) as f:
            connected = any(" req " in l and l.split()[3] == "s" for l in f)
        shows_fake = "gpu-box" in t.text_since(0)
        q = t.quit()
        stop_proc(fk)
        return i, {"local_sampling": local, "connected_when_daemon_appeared": connected, "shows_daemon_host": shows_fake, "quit": q}

    with cf.ThreadPoolExecutor(min(ctx.jobs, len(ctx.impls))) as ex:
        for i, r in ex.map(one, ctx.impls):
            if r["quit"].startswith("crash"):
                st = "crash"
            elif r["quit"] == "hang":
                st = "hang"
            elif r["local_sampling"] and r["connected_when_daemon_appeared"]:
                st = "ok"
            elif not r["local_sampling"]:
                st = "missing"
            else:
                st = "differs"
            res.add("nodaemon-pty", i, st, json.dumps(r))


def group_keys(ctx, res):
    """Escape sequences the TUI does not parse must not act as keys: shift+arrow
    (ESC [ 1 ; 2 C) must not switch to host 2, F1 (ESC O P) must not cycle
    privacy, F2 (ESC O Q) must not quit. Absolute checks (fail = bug), run
    against the fake daemons (local = mac, host 2 = gpu-box)."""
    def one(i):
        t = PtyTui(ctx, [i, "--config", ctx.cfg_fake, "--socket", ctx.sock["local"]], cols=120, rows=40)
        t.pump(5)
        out = {}
        k0 = time.time()
        t.key(b"\x1b[1;2C")
        t.pump(4)
        out["shift-right switched host"] = "gpu-box" in t.text_since(k0)
        pv = re.compile(r"host [0-9]|privacy [12]")
        before = bool(pv.search(t.text_since(0)))
        k1 = time.time()
        t.key(b"\x1bOP")
        t.pump(3)
        out["F1 cycled privacy"] = bool(pv.search(t.text_since(k1))) and not before
        t.key(b"\x1bOQ")
        t.pump(3)
        out["F2 quit"] = t.reap(0.5) is not None
        q = t.quit() if t.status is None else "exited"
        return i, out, q

    with cf.ThreadPoolExecutor(min(ctx.jobs, len(ctx.impls))) as ex:
        for i, out, q in ex.map(one, ctx.impls):
            for k, bad in out.items():
                res.add("keys: " + k.rsplit(" ", 2)[0], i, "fail" if bad else "ok", k if bad else "")
            if q.startswith("crash") or q == "hang":
                res.add("keys: quit", i, "crash" if q.startswith("crash") else "hang", q)


# --------------------------------------------------------------------- main
# Zig, the original implementation, is the reference; the other comparison
# implementations follow. (bedside, at the repository root, no longer keeps
# its output identical to Zig's and is not checked here.)
DEFAULT_IMPLS = ["vitals-zig", "vitals-rs", "vitals-c", "vitals-odin", "vitals-nim", "vitals-swift"]
REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
# Where each implementation's own build puts its binary, for hosts where it is
# not installed: the default set falls back to these.
BUILT = {
    "vitals-zig": "testlangs/zig/zig-out/bin/vitals-zig",
    "vitals-rs": "testlangs/rust/target/release/vitals-rs",
    "vitals-c": "testlangs/c/build/vitals-c",
    "vitals-cpp": "testlangs/cpp/build/vitals-cpp",
    "vitals-odin": "testlangs/odin/build/vitals-odin",
    "vitals-go": "testlangs/go/build/vitals-go",
    "vitals-nim": "testlangs/nim/build/vitals-nim",
    "vitals-swift": "testlangs/swift/.build/release/vitals-swift",
    "vitals-objc": "testlangs/objc/build/vitals-objc",
}


def find_impl(name):
    """name on PATH if installed, else its build under testlangs/, else None."""
    if shutil.which(name):
        return name
    built = os.path.join(REPO, BUILT.get(name, ""))
    if name in BUILT and os.access(built, os.X_OK):
        return built
    return None


def default_ports():
    """The default set after the reference; ones found neither on PATH nor
    built in testlangs/ are left out, with a note."""
    out = []
    for name in DEFAULT_IMPLS[1:]:
        p = find_impl(name)
        if p:
            out.append(p)
        else:
            print("parity: %s is neither on PATH nor built at %s; left out" % (name, BUILT[name]), file=sys.stderr)
    return out


def default_ref():
    """The reference binary: PARITY_REF if set, else vitals-zig."""
    return os.environ.get("PARITY_REF") or find_impl("vitals-zig") or "vitals-zig"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("impls", nargs="*", help="binaries (names on PATH or paths); the first is the reference "
                    "(default: %s, each port from PATH or else its testlangs/ build dir; "
                    "PARITY_REF=NAME replaces the reference)" % " ".join(DEFAULT_IMPLS))
    ap.add_argument("--only", help="comma-separated groups: " + ",".join(GROUPS))
    ap.add_argument("--skip", help="comma-separated groups to skip")
    ap.add_argument("--data", default=os.path.expanduser("~/.local/state/vitals"),
                    help="data dir to copy (read-only) for the CLI checks")
    ap.add_argument("--out", help="output directory (default: a new temp dir)")
    ap.add_argument("-j", "--jobs", type=int, default=4, help="parallel processes per sweep (default 4)")
    ap.add_argument("--quick", action="store_true", help="fewer sizes and seeds")
    ap.add_argument("--stall-secs", type=int, default=20)
    ap.add_argument("--keep", action="store_true", help="keep the scratch dir")
    a = ap.parse_args()
    impls = a.impls or [default_ref()] + default_ports()
    ctx = Ctx()
    ctx.impls = []
    for i in impls:
        # absolute: commands run with the scratch dir as their working directory
        p = shutil.which(i) or (i if os.path.exists(i) else None)
        p = os.path.abspath(p) if p else None
        if not p:
            print("parity: %s not found" % i, file=sys.stderr)
            sys.exit(2)
        ctx.impls.append(p)
    groups = GROUPS if not a.only else a.only.split(",")
    if a.skip:
        groups = [g for g in groups if g not in a.skip.split(",")]
    ctx.jobs, ctx.quick, ctx.stall_secs, ctx.data_src = a.jobs, a.quick, a.stall_secs, a.data
    ctx.out = os.path.abspath(a.out or tempfile.mkdtemp(prefix="vitals-parity-out-"))
    os.makedirs(ctx.out, exist_ok=True)
    # short socket paths: sun_path is 104 bytes on macOS
    ctx.work = tempfile.mkdtemp(prefix="vp-")
    setup(ctx)
    res = Results(ctx.impls)
    log(ctx, "parity: impls=%s groups=%s out=%s work=%s" % (
        [os.path.basename(i) for i in ctx.impls], groups, ctx.out, ctx.work))
    with open(os.path.join(ctx.out, "versions.txt"), "w") as f:
        for i in ctx.impls:
            r = run(ctx, [i, "--version"], timeout=10)
            st = os.stat(i)
            f.write("%s: %s (size %d, mtime %s)\n" % (i, r["out"].strip(), st.st_size, time.ctime(st.st_mtime)))
    try:
        start_fakes(ctx)
        for g in groups:
            t0 = time.time()
            log(ctx, "== group", g)
            try:
                {"cli": group_cli, "flags": group_flags, "dump": group_dump, "dump-hist": group_dump_hist,
                 "daemon": group_daemon,
                 "hostile-daemon": group_hostile_daemon, "hostile-client": group_hostile_client,
                 "hostile-auth": group_hostile_auth,
                 "stall": group_stall, "nodaemon": group_nodaemon, "keys": group_keys}[g](ctx, res)
            except Exception as e:  # noqa: BLE001
                import traceback
                log(ctx, "group %s failed: %s" % (g, traceback.format_exc()))
                for i in ctx.impls:
                    res.add("group-" + g, i, "error", "harness error: %r" % e)
            log(ctx, "== group %s done in %.0fs" % (g, time.time() - t0))
    finally:
        for p, _ in getattr(ctx, "daemons", {}).values():
            stop_proc(p)
        for p in ctx.fakes:
            stop_proc(p)
        if not a.keep:
            for root, dirs, _ in os.walk(ctx.work):
                for x in dirs:
                    try:
                        os.chmod(os.path.join(root, x), 0o755)
                    except OSError:
                        pass
            shutil.rmtree(ctx.work, ignore_errors=True)
    table = res.table()
    res.dump(os.path.join(ctx.out, "results.json"))
    with open(os.path.join(ctx.out, "table.md"), "w") as f:
        f.write("```\n" + table + "\n```\n\n" + res.details() + "\n")
    print(table)
    print("\nexamples and per-case outputs: %s (table.md, <check>/<impl>/*.txt)" % ctx.out)


if __name__ == "__main__":
    main()
