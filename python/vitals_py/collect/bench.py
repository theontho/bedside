"""Development: `bench-sample` (collector cost per phase) and `bench-jobs`."""
from __future__ import annotations

import resource
import time
from typing import Any

from .. import util
from ..codec import MISSING
from ..series import Registry, Sample
from . import Collector


def _cpu_us() -> int:
    r = resource.getrusage(resource.RUSAGE_SELF)
    return int((r.ru_utime + r.ru_stime) * 1e6)


def bench_sample(n: int, pause_ms: int) -> None:
    reg = Registry()
    col = Collector(reg)
    s = Sample()
    s.reset(reg.count(), util.now())
    col.sample(s)
    t0 = util.mono_ns()
    c0 = _cpu_us()
    for _ in range(n):
        time.sleep(pause_ms / 1000)
        s.reset(reg.count(), util.now())
        col.sample(s)
    el = util.mono_ns() - t0 - n * pause_ms * 1_000_000
    c1 = _cpu_us()
    out = util.Out()
    out.write(f"{reg.count()} series, {n} samples, avg {max(el, 0) // max(n, 1) // 1000} us/sample wall, {(c1 - c0) // max(n, 1)} us/sample CPU\n")
    if util.IS_MACOS:
        for ns, name in zip(col.prof_ns, col.prof_names):
            out.write(f"  {name}: {ns // (n + 1) // 1000} us\n")
    else:
        for ns, name in zip(col.prof_ns, col.prof_names):
            out.write(f"  {name:<9} {ns // max(n, 1) // 1000} us\n")
    for i, name in enumerate(reg.names):
        v = s.get(i)
        out.write(f"{name}=-  " if v == MISSING else f"{name}={v}/{reg.scales[i]}  ")
    out.write("\n")
    out.flush()
    col.close()


def bench_jobs(cfg: Any, n: int) -> None:
    from .. import jobs
    reg = Registry()
    col = Collector(reg)
    s = Sample()
    tr = jobs.Tracker(cfg, col)
    t = util.now()
    t -= t % 2
    for _ in range(2):
        s.reset(reg.count(), util.now())
        col.sample(s)
        tr.tick(t, col)
        t += 2
        time.sleep(1)
    jobs.prof_ns[:] = [0] * len(jobs.prof_ns)
    for _ in range(n):
        time.sleep(2)
        s.reset(reg.count(), util.now())
        col.sample(s)
        tr.tick(t, col)
        t += 2
    out = util.Out()
    total = 0
    for ns, name in zip(jobs.prof_ns, jobs.PROF_NAMES):
        out.write(f"{name}: {ns // n // 1000} us/tick\n")
        total += ns
    out.write(f"total: {total // n // 1000} us/tick ({len(tr.jobs)} jobs)\n")
    out.flush()
    tr.close()
    col.close()
