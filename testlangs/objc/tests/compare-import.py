#!/usr/bin/env python3
# Differential test of import-host-telemetry: random host-telemetry
# corpora (valid and mutated xz archives, csv files) imported by two
# binaries into separate data dirs; stdout/stderr/rc and every chunk file
# must be identical.  usage: tests/compare-import.py ZIG_BIN OBJC_BIN WORKDIR N SEED
import lzma, os, random, subprocess, sys, time, calendar, shutil
zig, objc, work, n, seed = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), int(sys.argv[5])
R = random.Random(seed)
RAW_SPEC = ["t", "cpu/10", "usr/10", "sys/10", "load1/100", "mused", "mavail", "st.iof", "st.cpu", "psi.cpu",
            "n.en0.rx", "n.en0.tx", "d.disk0.io", "d.disk0.r", "p.in/10", "p.sys/10", "g0.pw/10", "g0.util", "therm",
            "ag.claude", "t.cpu/10", "cbusy", "weird/0", "batt"]
B_SPEC = ["t", "n", "cpu/10", "cpu~max/10", "load1/100", "load1~max/100", "mused", "mused~max", "st.io", "st.io~max",
          "p.in/10", "p.in~max/10", "cbusy", "cbusy~max", "psi.io", "g1.pw/10", "g1.pw~max/10"]
now = int(time.time())
today = now - now % 86400

def day_name(t):
    return time.strftime("%Y-%m-%d", time.gmtime(t))

def rows_for(spec, start, step, nrows, holes):
    rows = []
    t = start
    for _ in range(nrows):
        r = [t]
        for c in spec[1:]:
            if R.random() < holes: r.append(None)
            elif c in ("n",): r.append(R.randint(0, 70))
            else: r.append(R.choice([R.randint(0, 1000), R.randint(-50, 50), R.randint(0, 10**12)]))
        rows.append(r)
        t += step if R.random() > 0.02 else R.choice([-step * 3, 0, step * 5])
    return rows

def archive_text(segs, host):
    out = [f"#ht1 host={host} os=Linux interval=1", '#meta {"if":{"en0":"wifi"}}']
    for spec, rows in segs:
        out.append("#cols " + ",".join(spec))
        out.append(f"#rows {len(rows)}")
        for c in range(len(spec)):
            prev = 0; f = []
            for r in rows:
                v = r[c]
                if v is None: f.append("")
                else: f.append(str(v - prev)); prev = v
            out.append(",".join(f))
    return ("\n".join(out) + "\n").encode()

def csv_text(segs, host):
    out = [f"#ht1 host={host} os=Linux interval=1"]
    for spec, rows in segs:
        out.append("#cols " + ",".join(spec))
        for r in rows: out.append(",".join("" if v is None else str(v) for v in r))
    s = "\n".join(out)
    if R.random() < 0.5: s = s[:len(s) - R.randint(1, 5)]  # torn last line
    return s.encode()

def compress(b):
    k = R.randrange(6)
    if k == 0:
        return lzma.compress(b, check=R.choice([lzma.CHECK_NONE, lzma.CHECK_CRC32, lzma.CHECK_CRC64, lzma.CHECK_SHA256]),
                             preset=R.randrange(10))
    if k == 1:
        lc = R.randrange(5); lp = R.randrange(5 - lc)
        f = [{"id": lzma.FILTER_LZMA2, "preset": R.randrange(10), "lc": lc, "lp": lp, "pb": R.randrange(5),
              "dict_size": R.choice([4096, 1 << 16, 1 << 20])}]
        return lzma.compress(b, check=lzma.CHECK_CRC64, filters=f)
    if k == 2:  # several blocks
        return subprocess.run(["xz", "-c", f"-{R.randrange(10)}", f"--block-size={R.choice([512, 4096, 65536])}",
                               f"--check={R.choice(['none', 'crc32', 'crc64', 'sha256'])}"],
                              input=b, capture_output=True, check=True).stdout
    if k == 3:  # two streams: only the first is read
        h = len(b) // 2
        return lzma.compress(b[:h]) + lzma.compress(b[h:])
    if k == 4:  # incompressible-ish: stored chunks
        return lzma.compress(bytes(R.randrange(256) for _ in range(R.randint(0, 3000))) + b, preset=0)
    return lzma.compress(b, format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC32, preset=9 | lzma.PRESET_EXTREME)

def mutate(b):
    b = bytearray(b)
    for _ in range(R.randint(1, 4)):
        if not b: break
        p = R.randrange(len(b))
        m = R.randrange(5)
        if m == 0: b[p] ^= 1 << R.randrange(8)
        elif m == 1: b[p] = R.randrange(256)
        elif m == 2: del b[p:]
        elif m == 3: del b[p:p + R.randint(1, 8)]
        else: b[p:p] = bytes(R.randrange(256) for _ in range(R.randint(1, 8)))
    return bytes(b)

def make_case(d):
    for t in ("raw", "1m", "15m"): os.makedirs(f"{d}/{t}")
    host = R.choice(["other-box", "", os.uname().nodename.split(".")[0]])
    days = R.sample(range(1, 30), 6) + ([R.choice([200, 400])] if R.random() < 0.3 else [])
    for tier, spec, step, cnt in (("raw", RAW_SPEC, 1, R.randint(0, 2)), ("1m", B_SPEC, 60, R.randint(0, 3)),
                                  ("15m", B_SPEC, 900, R.randint(0, 3))):
        for _ in range(cnt):
            day = today - days.pop() * 86400 if days else today - 86400 * 3
            nseg = R.choice([1, 1, 2])
            segs = []
            t0 = day + R.randrange(0, 4) * step * 30
            for _ in range(nseg):
                cols = [spec[0]] + R.sample(spec[1:], R.randint(1, len(spec) - 1))
                nrows = R.randint(0, 6000 if tier == "raw" else 400)
                rows = rows_for(cols, t0, step, nrows, R.choice([0, 0.05, 0.5]))
                segs.append((cols, rows))
                t0 += nrows * step
            if R.random() < 0.15:
                data = csv_text(segs, host); ext = ".csv"
            else:
                data = compress(archive_text(segs, host)); ext = ".htz"
                if R.random() < 0.4: data = mutate(data)
            with open(f"{d}/{tier}/{day_name(day)}{ext}", "wb") as f: f.write(data)

def run(binary, src, data):
    p = subprocess.run([binary, "import-host-telemetry", src, "--data", data], capture_output=True)
    return p.returncode, p.stdout.replace(data.encode(), b"DATA"), p.stderr.replace(data.encode(), b"DATA")

def tree(data):
    out = {}
    for t in ("raw", "1m", "15m"):
        dd = f"{data}/{t}"
        if os.path.isdir(dd):
            for f in sorted(os.listdir(dd)):
                with open(f"{dd}/{f}", "rb") as fh: out[f"{t}/{f}"] = fh.read()
    return out

same = diff = errs = 0
for i in range(n):
    d = f"{work}/case{i}"
    shutil.rmtree(d, ignore_errors=True)
    make_case(f"{d}/src")
    a = run(zig, f"{d}/src", f"{d}/z")
    b = run(objc, f"{d}/src", f"{d}/c")
    ta, tb = tree(f"{d}/z"), tree(f"{d}/c")
    if a == b and ta == tb:
        same += 1
        if b"ReadFailed" in a[1] or a[0] != 0: errs += 1
        shutil.rmtree(d)
    else:
        diff += 1
        print(f"DIFF case{i}: rc {a[0]}/{b[0]}")
        if a[1] != b[1]: print("  zig:", a[1][-600:].decode(errors="replace"), "\n  objc:", b[1][-600:].decode(errors="replace"))
        if a[2] != b[2]: print("  zig err:", a[2][-300:], "\n  objc err:", b[2][-300:])
        if ta != tb: print("  files differ:", sorted(k for k in set(ta) | set(tb) if ta.get(k) != tb.get(k))[:10])
print(f"{n} cases: {same} identical ({errs} with decode/import errors), {diff} different")
