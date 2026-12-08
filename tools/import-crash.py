#!/usr/bin/env python3
"""Crash test of `import-host-telemetry` (docs/FORMAT.md, "Durability of
import-host-telemetry").

    tools/import-crash.py BIN ARCHIVE_DIR WORK_DIR [N]

Imports ARCHIVE_DIR once into WORK_DIR/ref, then N times into new data
directories, killing the import with SIGKILL at N moments spread over the
clean import's run time. After each kill `BIN fsck` must exit 0 and running
the import again must exit 0 and leave exactly the chunk files of the clean
import, byte for byte. WORK_DIR is deleted and recreated. Exits 1 on any
failure.
"""
import filecmp, os, random, shutil, signal, subprocess, sys, time
b, arch, work = sys.argv[1], sys.argv[2], sys.argv[3]
n = int(sys.argv[4]) if len(sys.argv) > 4 else 12
if os.path.exists(work): shutil.rmtree(work)
os.makedirs(work)
def imp(d, **kw):
    return subprocess.run([b, "import-host-telemetry", "--data", d, arch], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=300, **kw)
ref = os.path.join(work, "ref")
os.makedirs(ref)
t0 = time.monotonic(); r = imp(ref); dur = time.monotonic() - t0
assert r.returncode == 0, r.stderr
def chunks(d):
    out = {}
    for t in ("raw", "1m", "15m"):
        p = os.path.join(d, t)
        if os.path.isdir(p):
            for f in os.listdir(p):
                if f.endswith(".vch") and not f.startswith("."): out[f"{t}/{f}"] = os.path.join(p, f)
    return out
want = chunks(ref)
def tmps(d):
    return sum(f.startswith(".tmp-") for t in ("raw", "1m", "15m") if os.path.isdir(os.path.join(d, t)) for f in os.listdir(os.path.join(d, t)))
fails = 0
for i in range(n):
    d = os.path.join(work, f"k{i}")
    os.makedirs(d)
    delay = dur * (i + 0.5) / n
    p = subprocess.Popen([b, "import-host-telemetry", "--data", d, arch], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(delay)
    killed = p.poll() is None
    if killed: os.kill(p.pid, signal.SIGKILL)
    p.wait(timeout=60)
    before = len(chunks(d)); ntmp = tmps(d)
    f = subprocess.run([b, "fsck", "--data", d], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120)
    r = imp(d)
    got = chunks(d)
    same = set(got) == set(want) and all(filecmp.cmp(got[k], want[k], shallow=False) for k in want)
    ok = f.returncode == 0 and r.returncode == 0 and same
    fails += not ok
    print(f"kill at {delay*1000:.0f} ms (killed={killed}): {before} chunks + {ntmp} temp files after kill, fsck rc {f.returncode}, reimport rc {r.returncode}, identical {same}")
    if not ok: print(f.stdout.decode()[-500:])
print(f"clean import {dur*1000:.0f} ms; {n - fails}/{n} OK")
sys.exit(1 if fails else 0)
