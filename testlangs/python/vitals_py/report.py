"""`vitals summary`, `vitals jobs` and `vitals export`.

Data come from the daemon (local socket or --host), which includes the open
hour; without a daemon the chunk files are read directly.
"""
from __future__ import annotations

import json
import math
import struct
from typing import Any

from . import energy, proto, series, store, util
from .codec import Reader
from .config import Config
from .jobs_files import MSG_NO_AGENT_COORD, MSG_OFF, append_summaries, json_str
from .util import Out, clamp_usize, round_half_away, sat_i64, zfmt


class BadArgs(Exception):
    pass


class ConnectError(Exception):
    pass


MAX_BUCKETS = 50_000


def to_frame(res: store.Result) -> proto.RFrame:
    out = []
    for sr in res.series:
        n_l, mn_l, av_l, mx_l = [], [], [], []
        for i in range(res.nb):
            n = sr.n[i]
            if n == 0:
                n_l.append(0)
                mn_l.append(proto.NONE)
                av_l.append(proto.NONE)
                mx_l.append(proto.NONE)
            else:
                n_l.append(min(n, util.I32_MAX))
                mn_l.append(proto.clamp32(sr.mn[i]))
                av_l.append(proto.clamp32(sat_i64(round_half_away(sr.sm[i] / float(n)))))
                mx_l.append(proto.clamp32(sr.mx[i]))
        out.append(proto.RSeries(sr.name, 1 if sr.scale == 0 else sr.scale, n_l, mn_l, av_l, mx_l))
    return proto.RFrame(res.start, res.step, res.nb, res.tier, out)


def local_names(root: str) -> list[str]:
    d = store.tier_dir(root, "raw")
    starts = store.list_chunks(d)
    names: list[str] = []
    seen = set()
    for s in reversed(starts[-3:]):
        try:
            cr = store.ChunkReader(store.read_chunk(d, s))
        except Exception:  # noqa: BLE001
            continue
        for e in cr.entries():
            if e.name not in seen:
                seen.add(e.name)
                names.append(e.name)
    return names


def remote_interval(v: float | None) -> int:
    return max(1, clamp_usize(1.0 if v is None else v, 86400))


class Source:
    def __init__(self, cfg: Config, host_arg: str | None) -> None:
        self.cfg = cfg
        self.conn: proto.Conn | None = None
        self.info_text = ""
        self.names: list[str] = []
        self.interval = 1
        addr = cfg.socket
        if host_arg is not None:
            addr = host_arg
            for ho in cfg.hosts:
                if ho.name == host_arg:
                    addr = ho.addr
        try:
            sock = proto.connect(addr)
        except proto.ProtoError:
            if host_arg is not None:
                util.eprint(f"vitals: cannot connect to {addr}\n")
                raise ConnectError()
            self.names = local_names(cfg.data_dir)
            self.interval = cfg.interval
            self.label = f"{util.hostname()} (files; open hour not included)"
            t = f"baseline_watts={zfmt(cfg.baseline_watts)}\npsu_efficiency={zfmt(cfg.psu_efficiency)}\ncurrency={cfg.currency}\n"
            if cfg.price_per_kwh is not None:
                t += f"price_per_kwh={zfmt(cfg.price_per_kwh)}\n"
            self.info_text = t
            return
        cn = proto.Conn(sock)
        cn.send(proto.frame(ord("i")) + proto.frame(ord("s")))
        self.info_text = cn.await_frame(proto.R_INFO, 5000).decode("utf-8", "surrogateescape")
        d = cn.await_frame(proto.R_DIR, 5000)
        cn.close()
        self.conn = proto.Conn(proto.connect(addr))
        r = Reader(d)
        r.u32()
        n = r.u16()
        for _ in range(n):
            self.names.append(proto.read_str16(r))
            r.u32()
        self.interval = remote_interval(self.num("interval"))
        h = self.get("host")
        self.label = h if h is not None else addr

    def close(self) -> None:
        if self.conn is not None:
            self.conn.close()

    def get(self, key: str) -> str | None:
        for line in self.info_text.split("\n"):
            eq = line.find("=")
            if eq >= 0 and line[:eq] == key:
                return line[eq + 1:]
        return None

    def num(self, key: str) -> float | None:
        v = self.get(key)
        if v is None:
            return None
        from .config import parse_float
        return parse_float(v)

    def params(self) -> energy.Params:
        b = self.num("baseline_watts")
        p = self.num("psu_efficiency")
        return energy.Params(30.0 if b is None else b, 0.9 if p is None else p)

    def query(self, names: list[str], start: int, end: int, step: int) -> proto.RFrame:
        if self.conn is not None:
            self.conn.send(proto.encode_query(start, end, step, names))
            f = proto.decode_result(self.conn.await_frame(proto.R_RESULT, 60_000))
            if len(f.series) != len(names):
                raise proto.ProtoError("Corrupt")
            return f
        # the daemon's limits: a huge --since must not allocate gigabytes
        proto.check_query(start, end, step, names)
        tier = store.pick_tier(self.cfg.tiers, start, step, util.now())
        res = store.Result(names, start, end, step, tier.name)
        store.query_files(self.cfg.data_dir, tier, res)
        return to_frame(res)

    def jobs_json(self, since: int) -> bytes:
        if self.conn is not None:
            self.conn.send(struct.pack("<IBq", 9, ord("j"), since))
            return self.conn.await_frame(proto.R_JOBS, 30_000)
        out = bytearray(b'{"live":[],"done":[')
        append_summaries(f"{self.cfg.data_dir}/jobs", since, out)
        out += b"]}"
        return bytes(out)


def real(v: int, scale: int) -> float:
    return float(v) / float(max(scale, 1))


def pick_step(interval: int, span: int, cap: int) -> int:
    per = util.sat64(span + cap - 1) // cap
    step = max(interval, min(per, 365 * 86400))
    if step > 60:
        step = (step + 59) // 60 * 60
    else:
        step = (step + interval - 1) // interval * interval
    return step


def fmt_time(t: int) -> str:
    return util.fmt_local(t)


def parse_since(arg: str | None, default: str) -> int:
    txt = arg if arg is not None else default
    t = util.parse_time(txt, util.now())
    if t is not None:
        return t
    d = util.parse_duration(txt)
    if d is None:
        util.eprint(f"vitals: bad --since '{txt}' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n")
        raise BadArgs()
    return util.now() - d


def json_num(v: float | None) -> str:
    if v is None or not math.isfinite(v):
        return "null"
    return zfmt(v, 3)


def jstr_out(s: str) -> str:
    b = bytearray()
    json_str(b, s)
    return b.decode("utf-8", "surrogateescape")


# ---------------------------------------------------------------- summary

def _quant(v: list[float], p: float) -> float:
    return v[int(round_half_away(p * float(len(v) - 1)))]


def compute_stats(s: proto.RSeries) -> dict[str, Any] | None:
    vals: list[float] = []
    sm = n = 0.0
    mx = -math.inf
    thr = series.default_threshold(s.name)
    above = 0.0
    for i in range(len(s.n)):
        bn = s.n[i]
        if bn <= 0:
            continue
        v = real(s.avg[i], s.scale)
        w = float(bn)
        vals.append(v)
        sm += v * w
        n += w
        mx = max(mx, real(s.max[i], s.scale))
        if thr is not None and v > thr:
            above += w
    if not vals:
        return None
    vals.sort()
    return {"name": s.name, "unit": series.unit_suffix(series.unit_of(s.name)), "avg": sm / n,
            "p5": _quant(vals, 0.05), "p50": _quant(vals, 0.5), "p95": _quant(vals, 0.95), "max": mx,
            "thr": thr, "above": 100 * above / n if thr is not None else None}


def _look(f: proto.RFrame, i: int):  # type: ignore[no-untyped-def]
    def get(name: str) -> float | None:
        s = f.find(name)
        if s is None or s.n[i] <= 0:
            return None
        return real(s.avg[i], s.scale)
    return get


def compute_energy(src: Source, start: int, end: int, step: int) -> dict[str, Any]:
    es: dict[str, Any] = {"kwh": 0.0, "covered_s": 0.0, "avg_w": 0.0, "idle_w": None, "method": None}
    ins = energy.inputs(src.names)
    if not ins:
        return es
    f = src.query(ins, start, end, step)
    ws: list[float] = []
    p = src.params()
    j = 0.0
    for i in range(f.nb):
        n = 0
        for s in f.series:
            n = max(n, s.n[i])
        if n <= 0:
            continue
        wl = energy.wall(_look(f, i), src.names, p)
        if wl is None:
            continue
        es["method"] = wl.method
        covered = min(float(n) * float(src.interval), float(step))
        j += wl.w * covered
        es["covered_s"] += covered
        ws.append(wl.w)
    es["kwh"] = j / 3.6e6
    if es["covered_s"] > 0:
        es["avg_w"] = j / es["covered_s"]
    if ws:
        ws.sort()
        es["idle_w"] = _quant(ws, 0.05)
    return es


def summary(cfg: Config, host: str | None, since_arg: str | None, as_json: bool) -> None:
    src = Source(cfg, host)
    try:
        now = util.now()
        start_raw = parse_since(since_arg, "7d")
        step = pick_step(src.interval, now - start_raw, MAX_BUCKETS)
        start = start_raw - start_raw % step
        stats = []
        tier = ""
        coverage = 0.0
        for name in src.names:
            if name.startswith("c."):
                continue
            f = src.query([name], start, now, step)
            tier = f.tier
            if name == "cpu":
                n = float(sum(x for x in f.series[0].n if x > 0))
                per_bucket = float(step) / float(src.interval)
                coverage = 100 * n / (per_bucket * float(f.nb)) if f.nb else math.nan
            st = compute_stats(f.series[0])
            if st is not None:
                stats.append(st)
        es = compute_energy(src, start, now, step)
        price = src.num("price_per_kwh")
        cur = src.get("currency")
        if cur is None:
            cur = "$"
        out = Out()
        if as_json:
            out.write('{"host":' + jstr_out(src.label))
            out.write(f',"start":{start},"end":{now},"step":{step},"tier":' + jstr_out(tier))
            out.write(',"coverage_pct":' + json_num(coverage) + ',"series":[')
            for i, s in enumerate(stats):
                if i > 0:
                    out.write(",")
                out.write('{"name":' + jstr_out(s["name"]) + ',"unit":' + jstr_out(s["unit"]))
                for k in ("avg", "p5", "p50", "p95", "max"):
                    out.write(f',"{k}":' + json_num(s[k]))
                out.write(',"threshold":' + json_num(s["thr"]) + ',"above_pct":' + json_num(s["above"]) + "}")
            iw = es["idle_w"]
            out.write('],"energy":{"kwh":' + json_num(es["kwh"]) + ',"avg_w":' + json_num(es["avg_w"])
                      + ',"covered_s":' + json_num(es["covered_s"]) + ',"cost":'
                      + json_num(es["kwh"] * price if price is not None else None) + ',"currency":' + jstr_out(cur)
                      + ',"idle_w":' + json_num(iw) + ',"idle_kwh_year":' + json_num(iw * 8.766 if iw is not None else None)
                      + ',"idle_cost_year":' + json_num(iw * 8.766 * price if iw is not None and price is not None else None)
                      + ',"method":' + jstr_out(es["method"] or "none") + "}}\n")
            out.flush()
            return
        out.write(f"{src.label}  ·  {fmt_time(start)} → {fmt_time(now)}  ·  coverage {zfmt(coverage, 1)}%  ·  {tier} tier, {step}s buckets\n\n")
        out.write(f"{'series':<18} {'unit':>6} {'avg':>9} {'p5':>9} {'p50':>9} {'p95':>9} {'max':>9}  time above\n")
        for s in stats:
            above = f"{zfmt(s['above'], 1):>5}% >{zfmt(s['thr'])}" if s["above"] is not None else ""
            out.write(f"{util.zpad(s['name'], 18)} {s['unit']:>6} " + " ".join(f"{zfmt(s[k], 1):>9}" for k in ("avg", "p5", "p50", "p95", "max")) + f"  {above}\n")
        out.write("\n")
        if es["method"] is not None:
            out.write(f"energy   {zfmt(es['kwh'], 2)} kWh over {zfmt(es['covered_s'] / 3600, 1)} h  ·  avg {zfmt(es['avg_w'], 0)} W  ·  {energy.method_text(es['method'])}\n")
            if price is not None:
                out.write(f"cost     {cur}{zfmt(es['kwh'] * price, 2)} at {cur}{zfmt(price)}/kWh\n")
            w = es["idle_w"]
            if w is not None:
                out.write(f"idle     floor (p5) {zfmt(w, 0)} W  ·  {zfmt(w * 8.766, 0)} kWh/year")
                if price is not None:
                    out.write(f"  ·  {cur}{zfmt(w * 8.766 * price, 0)}/year")
                out.write("\n")
        else:
            out.write("energy   no power series recorded\n")
        out.flush()
    finally:
        src.close()


# ---------------------------------------------------------------- jobs

def _jstr(v: Any) -> str:
    return v if isinstance(v, str) else ""


def _jnum(v: Any) -> float:
    if isinstance(v, bool) or v is None:
        return 0.0
    if isinstance(v, (int, float)):
        try:
            return float(v)
        except OverflowError:
            return math.inf if v > 0 else -math.inf
    return 0.0


def dur(s_in: float) -> str:
    s = sat_i64(max(s_in, 0.0) if s_in == s_in else s_in)
    if s < 0:
        s = 0
    if s < 3600:
        return f"{s // 60}m{s % 60:02d}s"
    if s < 86400 * 2:
        return f"{s // 3600}h{s % 3600 // 60:02d}m"
    return f"{s // 86400}d{s % 86400 // 3600:02d}h"


def _bytes(n: float) -> str:
    return util.human_bytes(max(n, 0.0))


def parse_jobs_reply(text: bytes) -> dict[str, Any]:
    """The daemon's `J` reply comes from the socket or the network: anything
    but a JSON object is Corrupt (report.zig jobRows)."""
    try:
        v = json.loads(text.decode("utf-8", "surrogateescape"), parse_constant=lambda c: None)
    except (ValueError, RecursionError):
        raise proto.ProtoError("Corrupt")
    if not isinstance(v, dict):
        raise proto.ProtoError("Corrupt")
    return v


def jobs(cfg: Config, host: str | None, since_arg: str | None, by: str | None, as_json: bool) -> None:
    src = Source(cfg, host)
    try:
        since = parse_since(since_arg, "7d")
        text = src.jobs_json(since)
        out = Out()
        if as_json and by is None:
            out.write(text + b"\n")
            out.flush()
            return
        key_field: str | None = None
        if by is not None:
            if by in ("label", "as", "repo"):
                key_field = by
            elif by in ("agent", "requester"):
                key_field = "as"
            else:
                util.eprint("vitals: --by takes label, as (requester) or repo\n")
                raise BadArgs()
        v = parse_jobs_reply(text)
        rows: list[dict[str, Any]] = []
        now = float(util.now())
        if True:
            for part in ("live", "done"):
                arr = v.get(part)
                if not isinstance(arr, list):
                    continue
                for m in arr:
                    if not isinstance(m, dict):
                        continue
                    key = _jstr(m.get(key_field)) if key_field else _jstr(m.get("lease"))
                    row = None
                    if key_field is not None:
                        for r in rows:
                            if r["key"] == key:
                                row = r
                    if row is None:
                        k = _jstr(m.get("label")) if key_field is None and _jstr(m.get("label")) else key
                        row = {"key": k, "count": 0, "live": 0, "wall": 0.0, "res": 0.0, "used": 0.0, "p95": 0.0,
                               "mem": 0.0, "res_mem": 0.0, "vram": 0.0, "gpu": 0.0, "wh": 0.0, "last": 0.0}
                        rows.append(row)
                    wall = _jnum(m.get("wall"))
                    row["count"] += 1
                    if part == "live":
                        row["live"] += 1
                    row["wall"] += wall
                    row["res"] += _jnum(m.get("res_cores")) * wall
                    row["used"] += _jnum(m.get("cores_avg")) * wall
                    row["p95"] = _zmax(row["p95"], _jnum(m.get("cores_p95")))
                    row["mem"] = _zmax(row["mem"], _jnum(m.get("mem_peak")))
                    row["res_mem"] = _zmax(row["res_mem"], _jnum(m.get("res_mem")))
                    row["vram"] = _zmax(row["vram"], _jnum(m.get("vram_peak")))
                    row["gpu"] += _jnum(m.get("gpu_active_s"))
                    row["wh"] += _jnum(m.get("e_wh"))
                    row["last"] = _zmax(row["last"], _jnum(m.get("end")) if "end" in m else now)
        rows = _stable_sort_desc(rows)
        price = src.num("price_per_kwh")
        cur = src.get("currency")
        if cur is None:
            cur = "$"
        if as_json:
            out.write("[")
            for i, r in enumerate(rows):
                if i > 0:
                    out.write(",")
                out.write('{"key":' + jstr_out(r["key"]))
                out.write(f',"jobs":{r["count"]},"live":{r["live"]},"wall_s":{zfmt(r["wall"], 0)},"reserved_core_h":{zfmt(r["res"] / 3600, 2)},'
                          f'"used_core_h":{zfmt(r["used"] / 3600, 2)},"cores_p95_max":{zfmt(r["p95"], 2)},"mem_peak":{zfmt(r["mem"], 0)},'
                          f'"res_mem":{zfmt(r["res_mem"], 0)},"vram_peak":{zfmt(r["vram"], 0)},"gpu_active_s":{zfmt(r["gpu"], 0)},'
                          f'"wh":{zfmt(r["wh"], 2)},"cost":')
                out.write(json_num(r["wh"] / 1000 * price if price is not None else None) + "}")
            out.write("]\n")
            out.flush()
            return
        out.write(f"{src.label}  ·  jobs since {fmt_time(since)}{' (finished jobs only)' if src.conn is None else ''}\n\n")
        out.write(f"{key_field or 'job':<30} {'n':>4} {'wall':>8} {'core-h used/res':>13} {'p95':>5} {'mem peak/res':>15} {'vram':>7} {'gpu-h':>6} {'energy':>9} {'cost':>8}\n")
        for r in rows:
            key = "(none)" if not r["key"] else util.utf8_prefix(r["key"].encode("utf-8", "surrogateescape"), 30).decode("utf-8", "surrogateescape")
            cb = f"{zfmt(r['used'] / 3600, 1)}/{zfmt(r['res'] / 3600, 1)}"
            mb = f"{_bytes(r['mem'])}/{_bytes(r['res_mem']) if r['res_mem'] > 0 else '-'}"
            vb = _bytes(r["vram"]) if r["vram"] > 0 else "-"
            eb = f"{zfmt(r['wh'], 1)}Wh"
            kb = f"{cur}{zfmt(r['wh'] / 1000 * price, 2)}" if price is not None else "-"
            out.write(f"{util.zpad(key, 30)} {r['count']:>4} {dur(r['wall']):>8} {util.zpad(cb, 13, '>')} {zfmt(r['p95'], 1):>5} "
                      f"{util.zpad(mb, 15, '>')} {util.zpad(vb, 7, '>')} {zfmt(r['gpu'] / 3600, 1):>6} {util.zpad(eb, 9, '>')} {util.zpad(kb, 8, '>')}"
                      f"{'  (running)' if r['live'] > 0 else ''}\n")
        if not rows:
            # why nothing is listed: tracking off (info jobs=0), agent-coord not
            # installed (the answer's agent_coord is false), or no jobs
            if src.get("jobs") == "0":
                note = MSG_OFF
            elif isinstance(v, dict) and v.get("agent_coord") is False:
                note = MSG_NO_AGENT_COORD
            else:
                note = "no agent-coord jobs in this period"
            out.write(note + "\n")
        out.flush()
    finally:
        src.close()


def _zmax(a: float, b: float) -> float:
    # Zig @max: NaN-propagation aside, the larger value
    if a != a:
        return b
    if b != b:
        return a
    return a if a >= b else b


def _stable_sort_desc(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    import functools

    def cmp(x: dict[str, Any], y: dict[str, Any]) -> int:
        if x["wh"] > y["wh"]:
            return -1
        if y["wh"] > x["wh"]:
            return 1
        return 0
    return sorted(rows, key=functools.cmp_to_key(cmp))


# ---------------------------------------------------------------- export

def export_csv(cfg: Config, host: str | None, since_arg: str | None, until_arg: str | None, step_arg: str | None,
               series_arg: str | None, with_wall: bool) -> None:
    src = Source(cfg, host)
    try:
        start_raw = parse_since(since_arg, "1d")
        if until_arg is not None:
            e = util.parse_time(until_arg, util.now())
            if e is None:
                raise BadArgs()
            end = e
        else:
            end = util.now()
        if end <= start_raw:
            raise BadArgs()
        span = end - start_raw
        if not util.sane_time(start_raw) or not util.sane_time(end):
            raise BadArgs()
        if step_arg is not None:
            sd = util.parse_duration(step_arg)
            if sd is None or sd > 0xFFFFFFFF:
                raise BadArgs()
            step = sd
        else:
            step = pick_step(src.interval, span, 200_000)
        step = max(step, src.interval)
        if span // step > 200_000:
            step = pick_step(src.interval, span, 200_000)
        start = start_raw - start_raw % step
        # before the columns are allocated (daemon or not)
        proto.check_query(start, end, step, [])
        names = [n for n in series_arg.split(",") if n] if series_arg is not None else [n for n in src.names if not n.startswith("c.")]
        nb = (end - start + step - 1) // step
        cols: list[list[float]] = []
        nan = math.nan
        for n in names:
            f = src.query([n], start, end, step)
            s = f.series[0]
            fs = float(max(s.scale, 1))  # real(v, scale)
            col = [float(a) / fs if c > 0 else nan for c, a in zip(s.n[:nb], s.avg)]
            if len(col) < nb:
                col += [nan] * (nb - len(col))
            cols.append(col)
        wall_col: list[float] | None = None
        if with_wall:
            ins = energy.inputs(src.names)
            if ins:
                f = src.query(ins, start, end, step)
                wc = [math.nan] * nb
                p = src.params()
                for i in range(min(nb, f.nb)):
                    w = energy.wall(_look(f, i), src.names, p)
                    if w is not None:
                        wc[i] = w.w
                wall_col = wc
        out = Out()
        out.write("time,unix" + "".join("," + n for n in names) + (",wall_w" if wall_col is not None else "") + "\n")
        # row by row over the transposed columns; a row with no value is left out
        for i, row in enumerate(zip(*cols)):
            if not any(x == x for x in row):
                continue
            t = start + i * step
            tm = util.local_tm(t)
            line = [f"{tm.tm_year:04d}-{tm.tm_mon:02d}-{tm.tm_mday:02d}T{tm.tm_hour:02d}:{tm.tm_min:02d}:{tm.tm_sec:02d},{t},",
                    ",".join(["" if x != x else zfmt(x) for x in row])]
            if wall_col is not None:
                x = wall_col[i]
                line.append("," if x != x else "," + zfmt(x, 1))
            line.append("\n")
            out.write("".join(line))
        out.flush()
    finally:
        src.close()
