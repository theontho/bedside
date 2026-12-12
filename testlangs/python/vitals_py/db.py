"""Live time-series database: the open raw chunk in memory, an append-only WAL
for crash safety, hourly sealing into chunk files, rollups and retention."""
from __future__ import annotations

import os
import struct
from array import array
from collections.abc import Callable, Sequence

from . import store, util
from .codec import MISSING, Reader, crc32, enc, put_str, put_varint, zigzag
from .series import Registry
from .util import I32_MAX, I32_MIN, sane_time, wrap64

NONE32 = I32_MIN
_LO = I32_MIN + 1
_HDR = struct.Struct("<II")


def _default_log(msg: str) -> None:
    util.eprint(f"vitals: {msg}\n")


class Db:
    def __init__(self, root: str, tiers: store.Tiers, reg: Registry) -> None:
        util.mkdirp(root)
        util.mkdirp(store.tier_dir(root, "raw"))
        self.root = root
        self.tiers = tiers
        self.reg = reg
        self.interval = tiers.raw.interval
        self.slots = tiers.raw.slots()
        self.open_start = 0
        self.cols: list[array[int] | None] = []
        self.wal_fd = -1
        self.wal_buf = bytearray()
        self.wal_prev: list[int] = []
        self.last_sync_ns = 0
        self.sync_every_ns = 5_000_000_000
        self.wal_bytes = 0
        self.last_t = 0
        self.sealed = 0
        self.log: Callable[[str], None] = _default_log
        self._empty = array("i", [NONE32]) * self.slots

    def close_fd(self) -> None:
        if self.wal_fd >= 0:
            os.close(self.wal_fd)
            self.wal_fd = -1

    def _wal_path(self) -> str:
        return f"{self.root}/wal"

    # ------------------------------------------------------------ open chunk

    def _col_alloc(self, i: int) -> array[int]:
        cols = self.cols
        if i >= len(cols):
            cols.extend([None] * (i + 1 - len(cols)))
        c = cols[i]
        if c is None:
            c = array("i", self._empty)
            cols[i] = c
        return c

    def _clear_open(self) -> None:
        for i in range(len(self.cols)):
            self.cols[i] = None

    def _put(self, i: int, slot: int, v: int) -> None:
        self._col_alloc(i)[slot] = _LO if v < _LO else (I32_MAX if v > I32_MAX else v)

    def value_at(self, i: int, t: int) -> int:
        if i >= len(self.cols):
            return MISSING
        c = self.cols[i]
        if c is None or t < self.open_start:
            return MISSING
        slot = (t - self.open_start) // self.interval
        if slot >= self.slots:
            return MISSING
        v = c[slot]
        return MISSING if v == NONE32 else v

    # ------------------------------------------------------------ WAL

    def _record(self, payload: bytes | bytearray) -> None:
        self.wal_buf += _HDR.pack(len(payload), crc32(payload))
        self.wal_buf += payload

    def _wal_header(self) -> None:
        self._record(b"H" + struct.pack("<qI", self.open_start, self.interval))
        self.wal_prev = []

    def _wal_sample(self, slot: int, vals: Sequence[int]) -> None:
        prev = self.wal_prev
        while len(prev) < len(vals):
            i = len(prev)
            name, scale = self.reg.get(i)
            p = bytearray(b"D")
            put_varint(p, i)
            put_varint(p, scale)
            put_str(p, enc(name))
            self._record(p)
            prev.append(0)
        p = bytearray(b"S")
        put_varint(p, slot)
        put_varint(p, len(vals))
        for i, v in enumerate(vals):
            if v == MISSING:
                p.append(0)
            else:
                cv = _LO if v < _LO else (I32_MAX if v > I32_MAX else v)
                x = zigzag(cv - prev[i]) + 1
                while x >= 0x80:
                    p.append((x & 0x7F) | 0x80)
                    x >>= 7
                p.append(x)
                prev[i] = cv
        self._record(p)

    def sync(self) -> None:
        """Write buffered WAL records and fsync."""
        if not self.wal_buf or self.wal_fd < 0:
            return
        try:
            util.write_all(self.wal_fd, self.wal_buf)
        except OSError as e:
            util.eprint(f"vitals: WAL write failed: {e}\n")
            return
        self.wal_bytes += len(self.wal_buf)
        try:
            util.fsync(self.wal_fd)
        except OSError:
            pass
        self.wal_buf.clear()

    def _wal_reset(self) -> None:
        self.close_fd()
        self.wal_fd = os.open(
            self._wal_path(),
            os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_APPEND | util.O_CLOEXEC | util.O_BINARY,
            0o600,
        )
        self.wal_buf.clear()
        self.wal_bytes = 0
        self._wal_header()

    def recover(self, now: int) -> None:
        """Recover the open chunk from the WAL (tolerating a torn tail), then
        start a fresh WAL. A stale chunk (not the current hour) is sealed."""
        try:
            data = util.read_file(self._wal_path(), 1 << 30)
        except FileNotFoundError:
            self.open_start = self.tiers.raw.chunk_start(now)
            self._wal_reset()
            return
        ok, torn, samples = self._replay(data)
        if ok:
            already = os.path.exists(store.chunk_path(store.tier_dir(self.root, "raw"), self.open_start))
            if already:
                self._clear_open()
                self.open_start = self.tiers.raw.chunk_start(now)
            elif self.open_start + self.tiers.raw.chunk_secs <= now:
                self.seal_open()
                self.open_start = self.tiers.raw.chunk_start(now)
            if torn:
                self.log(f"WAL: dropped torn tail after {samples} samples")
        else:
            self.open_start = self.tiers.raw.chunk_start(now)
        self._wal_reset()
        self._rewrite_wal()
        self.sync()

    def _replay(self, data: bytes) -> tuple[bool, bool, int]:
        mv = memoryview(data)
        pos = 0
        n_all = len(data)
        idmap: list[int] = []
        prev: list[int] = []
        have_header = False
        samples = 0
        while pos < n_all:
            if n_all - pos < 8:
                return have_header, True, samples
            ln, crc = _HDR.unpack_from(data, pos)
            pos += 8
            if ln > n_all - pos:
                return have_header, True, samples
            payload = mv[pos:pos + ln]
            pos += ln
            if ln == 0 or crc32(payload) != crc:
                return have_header, True, samples
            pr = Reader(payload)
            ty = pr.byte()
            if ty == 0x48:  # H
                try:
                    st = pr.i64()
                    iv = pr.u32()
                except Exception:
                    return False, True, 0
                if iv != self.interval or not sane_time(st):
                    return False, False, 0
                self.open_start = st
                have_header = True
            elif ty == 0x44:  # D
                try:
                    wid = pr.varint()
                    scale = pr.varint()
                    name = pr.str()
                except Exception:
                    break
                if wid != len(idmap):
                    break
                idmap.append(self.reg.add(name.decode("utf-8", "surrogateescape"), max(1, min(scale, 1 << 30))))
                prev.append(0)
            elif ty == 0x53:  # S
                if not have_header:
                    break
                try:
                    slot = pr.varint()
                    n = pr.varint()
                except Exception:
                    break
                if slot >= self.slots or n > len(idmap):
                    break
                for i in range(n):
                    try:
                        x = pr.varint()
                    except Exception:
                        break
                    if x == 0:
                        continue
                    x -= 1
                    prev[i] = wrap64(prev[i] + ((x >> 1) ^ -(x & 1)))
                    self._put(idmap[i], slot, prev[i])
                samples += 1
                self.last_t = self.open_start + slot * self.interval
            else:
                break
        return have_header, False, samples

    def _rewrite_wal(self) -> None:
        nreg = self.reg.count()
        cols = self.cols
        live = [(i, c) for i, c in enumerate(cols) if c is not None and i < nreg]
        if not live:
            return
        for slot in range(self.slots):
            vals = [MISSING] * nreg
            anyv = False
            for i, c in live:
                v = c[slot]
                if v != NONE32:
                    vals[i] = v
                    anyv = True
            if anyv:
                self._wal_sample(slot, vals)

    # ------------------------------------------------------------ append / seal

    def append(self, t: int, vals: Sequence[int]) -> None:
        if self.wal_fd < 0:
            self.recover(t)
        if t < self.open_start:
            return
        if t >= self.open_start + self.tiers.raw.chunk_secs:
            self.seal_open()
            self.open_start = self.tiers.raw.chunk_start(t)
            self._wal_reset()
        slot = (t - self.open_start) // self.interval
        cols = self.cols
        ncols = len(cols)
        for i, v in enumerate(vals):
            if v == MISSING:
                continue
            c = cols[i] if i < ncols else None
            if c is None:
                c = self._col_alloc(i)
                ncols = len(cols)
            c[slot] = _LO if v < _LO else (I32_MAX if v > I32_MAX else v)
        self._wal_sample(slot, vals)
        self.last_t = t
        mono = util.mono_ns()
        if mono - self.last_sync_ns >= self.sync_every_ns:
            self.sync()
            self.last_sync_ns = mono

    def seal_open(self) -> None:
        """Encode the open chunk to raw/<start>.vch, update rollups, apply retention."""
        if all(c is None for c in self.cols):
            return
        w = store.ChunkWriter(store.RAW, self.open_start, self.interval, self.slots)
        raws: list[store.RawSeries] = []
        for i, c in enumerate(self.cols):
            if c is None:
                continue
            v64 = [MISSING if x == NONE32 else x for x in c]
            name, scale = self.reg.get(i)
            raws.append(store.RawSeries(name, scale, v64))
            w.add_series(name, scale, [v64])
        d = store.tier_dir(self.root, "raw")
        util.write_atomic(d, f"{self.open_start}.vch", w.finish())
        for tier in self.tiers.rollups():
            try:
                store.rollup_into(self.root, tier, self.open_start, self.interval, raws)
            except Exception as e:  # noqa: BLE001 - keep sampling
                util.eprint(f"vitals: rollup {tier.name} failed: {e}\n")
        self._clear_open()
        self.sealed += 1
        self.retention(util.now())

    def retention(self, now: int) -> None:
        for t in self.tiers.all():
            try:
                store.apply_retention(self.root, t, now)
            except OSError:
                pass

    def close(self) -> None:
        self.sync()

    # ------------------------------------------------------------ queries

    def query(self, names: Sequence[str], start: int, end: int, step: int) -> store.Result:
        tier = store.pick_tier(self.tiers, start, step, util.now())
        res = store.Result(names, start, end, step, tier.name)
        store.query_files(self.root, tier, res)
        # the open hour's slots are bucketed once per name and merged into
        # every series of that name: a query may repeat a name 65 535 times
        # (hostile-client q-n65535 took 6-8 s, the daemon unresponsive)
        opened: dict[int, store.Result] = {}
        for si, s in enumerate(res.series):
            i = self.reg.find(s.name)
            if i is None or i >= len(self.cols):
                continue
            c = self.cols[i]
            if c is None:
                continue
            scale = self.reg.get(i)[1]
            if s.scale not in (0, scale):
                res.add_raw_slots(si, self.open_start, self.interval, c, scale, NONE32)
                continue
            tmp = opened.get(i)
            if tmp is None:
                tmp = store.Result([s.name], res.start, res.start + res.nb * res.step, res.step, res.tier)
                tmp.add_raw_slots(0, self.open_start, self.interval, c, scale, NONE32)
                opened[i] = tmp
            s.merge(tmp.series[0])
        return res
