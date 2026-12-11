// db.zig: the live time-series database: the open raw chunk in memory, an
// append-only WAL for crash safety, hourly sealing into chunk files,
// rollups and retention.
using System;
using System.Collections.Generic;

namespace Vitals;

public sealed class Db : IDisposable
{
    public const int NONE32 = int.MinValue;
    const long MISSING = Codec.MISSING;

    public string Root;
    public Store.Tiers Tiers;
    public Series.Registry Reg;
    public uint Interval;
    public long OpenStart;
    public uint Slots;
    /// Per registry id: open-chunk column (lazily allocated).
    public List<int[]?> Cols = new();
    public Codec.Scratch Scratch = new();
    // WAL
    public int WalFd = -1;
    public Codec.Buf WalBuf = new(4096);
    readonly List<bool> walDefined = new();
    readonly List<long> walPrev = new();
    public ulong LastSyncNs;
    public ulong SyncEveryNs = 5UL * 1_000_000_000;
    public ulong WalBytes;
    /// Unix time of the last sample appended.
    public long LastT;
    /// Stats for `status`.
    public ulong Sealed;
    public Action<string> Log = DefaultLog;

    static void DefaultLog(string msg) => Sys.Eprint("vitals: " + msg + "\n");

    public Db(string root, Store.Tiers tiers, Series.Registry reg)
    {
        Sys.Mkdirp(root);
        Sys.Mkdirp(Store.TierDir(root, "raw"));
        Root = root;
        Tiers = tiers;
        Reg = reg;
        Interval = tiers.Raw.Interval;
        Slots = tiers.Raw.Slots();
    }

    public void Dispose()
    {
        if (WalFd >= 0) Sys.Close(WalFd);
        WalFd = -1;
    }

    string WalPath()
    {
        string p = Root + "/wal";
        if (p.Length >= 1024) throw new ZErr("NameTooLong");
        return p;
    }

    // ------------------------------------------------------------ open chunk

    int[]? Col(uint id)
    {
        while (Cols.Count <= id) Cols.Add(null);
        return Cols[(int)id];
    }

    int[] ColAlloc(uint id)
    {
        if (Col(id) is int[] c) return c;
        c = new int[Slots];
        Array.Fill(c, NONE32);
        Cols[(int)id] = c;
        return c;
    }

    void ClearOpen()
    {
        for (int i = 0; i < Cols.Count; i++) Cols[i] = null;
    }

    void Put(uint id, uint slot, long v)
    {
        var c = ColAlloc(id);
        c[slot] = (int)Math.Clamp(v, int.MinValue + 1L, int.MaxValue);
    }

    /// Value of series `id` at the slot for time t, or MISSING.
    public long ValueAt(uint id, long t)
    {
        if (id >= Cols.Count) return MISSING;
        var c = Cols[(int)id];
        if (c == null) return MISSING;
        if (t < OpenStart) return MISSING;
        long slot = Z.DivFloor(t - OpenStart, Interval);
        if (slot >= Slots) return MISSING;
        int v = c[slot];
        return v == NONE32 ? MISSING : v;
    }

    // ------------------------------------------------------------ WAL

    void WalRecord(ReadOnlySpan<byte> payload)
    {
        WalBuf.U32((uint)payload.Length);
        WalBuf.U32(Crc32.Hash(payload));
        WalBuf.Bytes(payload);
    }

    void WalHeader()
    {
        var p = new Codec.Buf(32);
        p.Byte((byte)'H');
        p.I64(OpenStart);
        p.U32(Interval);
        WalRecord(p.RO());
        walDefined.Clear();
        walPrev.Clear();
    }

    readonly Codec.Buf walTmp = new(1024);

    void WalSample(uint slot, ReadOnlySpan<long> vals)
    {
        var p = walTmp;
        while (walDefined.Count < vals.Length)
        {
            uint id = (uint)walDefined.Count;
            var s = Reg.Get(id);
            p.Clear();
            p.Byte((byte)'D');
            p.Varint(id);
            p.Varint(s.Scale);
            p.Str(s.Name);
            WalRecord(p.RO());
            walDefined.Add(true);
            walPrev.Add(0);
        }
        p.Clear();
        p.Byte((byte)'S');
        p.Varint(slot);
        p.Varint((ulong)vals.Length);
        for (int i = 0; i < vals.Length; i++)
        {
            long v = vals[i];
            if (v == MISSING) p.Varint(0);
            else
            {
                long cv = Math.Clamp(v, int.MinValue + 1L, int.MaxValue);
                p.Varint(Codec.Zigzag(cv - walPrev[i]) + 1);
                walPrev[i] = cv;
            }
        }
        WalRecord(p.RO());
    }

    /// Write buffered WAL records and fsync.
    public void Sync()
    {
        if (WalBuf.Len == 0) return;
        if (WalFd < 0) return;
        try { Sys.WriteAll(WalFd, WalBuf.RO()); }
        catch (ZErr e)
        {
            Sys.Eprint("vitals: WAL write failed: " + e.Name + "\n");
            return;
        }
        WalBytes += (ulong)WalBuf.Len;
        Sys.Fsync(WalFd);
        WalBuf.Clear();
    }

    void WalReset()
    {
        string p = WalPath();
        if (WalFd >= 0) Sys.Close(WalFd);
        WalFd = -1;
        WalFd = Sys.OpenFlags(p, Libc.O_WRONLY | Libc.O_CREAT | Libc.O_TRUNC | Libc.O_APPEND, 0x180);
        WalBuf.Clear();
        WalBytes = 0;
        WalHeader();
    }

    /// Recover the open chunk from the WAL (tolerating a torn tail), then
    /// start a fresh WAL. A stale chunk (not the current hour) is sealed.
    public void Recover(long now)
    {
        string p = WalPath();
        byte[] data;
        try { data = Sys.ReadFileBytes(p, 1 << 30); }
        catch (ZErr e) when (e.Name == "NotFound")
        {
            OpenStart = Tiers.Raw.ChunkStart(now);
            WalReset();
            return;
        }
        var res = Replay(data);
        if (res.ok)
        {
            string chunk = Store.TierDir(Root, "raw") + "/" + Z.D(OpenStart) + ".vch";
            if (chunk.Length >= 1024) throw new ZErr("NameTooLong");
            bool already = Sys.Exists(chunk);
            if (already)
            {
                ClearOpen();
                OpenStart = Tiers.Raw.ChunkStart(now);
            }
            else if (OpenStart + Tiers.Raw.ChunkSecs <= now)
            {
                SealOpen();
                OpenStart = Tiers.Raw.ChunkStart(now);
            }
            if (res.torn) Log($"WAL: dropped torn tail after {res.samples} samples");
        }
        else
        {
            OpenStart = Tiers.Raw.ChunkStart(now);
        }
        WalReset();
        RewriteWal();
        Sync();
    }

    (bool ok, bool torn, long samples) Replay(byte[] data)
    {
        var r = new Codec.Reader(data);
        var map = new List<uint>();
        var prev = new List<long>();
        bool haveHeader = false;
        long samples = 0;
        while (r.Rest > 0)
        {
            if (r.Rest < 8) return (haveHeader, true, samples);
            uint len = r.U32();
            uint crc = r.U32();
            if (len > (uint)r.Rest) return (haveHeader, true, samples);
            int at = r.Take((int)len);
            var payload = new ReadOnlySpan<byte>(data, at, (int)len);
            if (Crc32.Hash(payload) != crc || payload.Length == 0) return (haveHeader, true, samples);
            var pr = new Codec.Reader(data, at, (int)len);
            byte ty = pr.Byte();
            bool stop = false;
            switch ((char)ty)
            {
                case 'H':
                    {
                        long st;
                        uint iv;
                        try
                        {
                            st = pr.I64();
                            iv = pr.U32();
                        }
                        catch (ZErr) { return (false, true, 0); }
                        if (iv != Interval) return (false, false, 0);
                        if (!Sys.SaneTime(st)) return (false, false, 0);
                        OpenStart = st;
                        haveHeader = true;
                        break;
                    }
                case 'D':
                    {
                        ulong id, scale;
                        string name;
                        try
                        {
                            id = pr.Varint();
                            scale = pr.Varint();
                            name = pr.Str();
                        }
                        catch (ZErr) { stop = true; break; }
                        if (id != (ulong)map.Count) { stop = true; break; }
                        map.Add(Reg.Add(name, (uint)Math.Clamp(scale, 1UL, 1UL << 30)));
                        prev.Add(0);
                        break;
                    }
                case 'S':
                    {
                        if (!haveHeader) { stop = true; break; }
                        ulong slot, n;
                        try
                        {
                            slot = pr.Varint();
                            n = pr.Varint();
                        }
                        catch (ZErr) { stop = true; break; }
                        if (slot >= Slots || n > (ulong)map.Count) { stop = true; break; }
                        for (int i = 0; i < (int)n; i++)
                        {
                            ulong x;
                            try { x = pr.Varint(); } catch (ZErr) { break; }
                            if (x == 0) continue;
                            // wrapping: a CRC-valid record with wild deltas must not stop the daemon
                            prev[i] = unchecked(prev[i] + Codec.Unzigzag(x - 1));
                            Put(map[i], (uint)slot, prev[i]);
                        }
                        samples++;
                        LastT = OpenStart + (long)slot * Interval;
                        break;
                    }
                default:
                    stop = true;
                    break;
            }
            if (stop) break;
        }
        return (haveHeader, false, samples);
    }

    void RewriteWal()
    {
        int nreg = Reg.Count();
        var vals = new long[nreg];
        for (uint slot = 0; slot < Slots; slot++)
        {
            bool any = false;
            for (int id = 0; id < nreg; id++)
            {
                vals[id] = MISSING;
                if (id < Cols.Count && Cols[id] is int[] c && c[slot] != NONE32)
                {
                    vals[id] = c[slot];
                    any = true;
                }
            }
            if (any) WalSample(slot, vals);
        }
    }

    // ------------------------------------------------------------ append / seal

    /// Append a sample (values indexed by registry id) at unix time t.
    public void Append(long t, ReadOnlySpan<long> vals)
    {
        if (WalFd < 0) Recover(t);
        if (t < OpenStart) return; // clock went backwards; drop
        if (t >= OpenStart + Tiers.Raw.ChunkSecs)
        {
            SealOpen();
            OpenStart = Tiers.Raw.ChunkStart(t);
            WalReset();
        }
        uint slot = (uint)Z.DivFloor(t - OpenStart, Interval);
        for (int id = 0; id < vals.Length; id++)
        {
            if (vals[id] != MISSING) Put((uint)id, slot, vals[id]);
        }
        WalSample(slot, vals);
        LastT = t;
        ulong mono = Sys.MonoNs();
        if (mono - LastSyncNs >= SyncEveryNs)
        {
            Sync();
            LastSyncNs = mono;
        }
    }

    /// Encode the open chunk to raw/<start>.vch, update rollups, apply retention.
    public void SealOpen()
    {
        bool any = false;
        foreach (var c in Cols) if (c != null) { any = true; break; }
        if (!any) return;
        var w = new Store.ChunkWriter(Scratch, Store.Kind.Raw, OpenStart, Interval, Slots);
        var raws = new List<Store.RawSeries>();
        for (int id = 0; id < Cols.Count; id++)
        {
            var cc = Cols[id];
            if (cc == null) continue;
            var v64 = new long[Slots];
            for (int i = 0; i < cc.Length; i++) v64[i] = cc[i] == NONE32 ? MISSING : cc[i];
            var s = Reg.Get((uint)id);
            raws.Add(new Store.RawSeries(s.Name, s.Scale, v64));
            w.AddSeries(s.Name, s.Scale, new[] { v64 });
        }
        string dir = Store.TierDir(Root, "raw");
        Sys.WriteAtomic(dir, Store.ChunkName(OpenStart), w.Finish());
        foreach (var tier in Tiers.Rollups())
        {
            try { Store.RollupInto(Scratch, Root, tier, OpenStart, Interval, raws, null); }
            catch (ZErr e) { Sys.Eprint($"vitals: rollup {tier.Name} failed: {e.Name}\n"); }
        }
        ClearOpen();
        Sealed++;
        Retention(Sys.Now());
    }

    public void Retention(long now)
    {
        foreach (var t in new[] { Tiers.Raw, Tiers.M1, Tiers.M15 })
        {
            try { Store.ApplyRetention(Root, t, now); } catch (ZErr) { }
        }
    }

    /// Flush and close (the open chunk stays in the WAL for the next start).
    public void Close() => Sync();

    // ------------------------------------------------------------ queries

    /// Range query across files of the chosen tier plus the open chunk.
    public Store.Result Query(IReadOnlyList<string> names, long start, long end, uint step)
    {
        var tier = Store.PickTier(Tiers, start, step, Sys.Now());
        var res = Store.NewResult(names, start, end, step, tier.Name);
        Store.QueryFiles(Root, tier, res);
        for (int si = 0; si < res.Series.Length; si++)
        {
            var s = res.Series[si];
            if (Reg.Find(s.Name) is not uint id) continue;
            if (id >= Cols.Count) continue;
            var c = Cols[(int)id];
            if (c == null) continue;
            res.AddRawSlots(si, OpenStart, Interval, c, Reg.Get(id).Scale);
        }
        return res;
    }
}
