// store.zig: chunk files, rollup tiers, retention and range queries
// (docs/FORMAT.md).
using System;
using System.Buffers.Binary;
using System.Collections.Generic;

namespace Vitals;

/// CRC-32 (IEEE, as Zig's std.hash.Crc32). The BCL has none (System.IO.Hashing
/// is a package): slicing-by-8, 8 tables of 256 entries, 8 bytes per step.
public static class Crc32
{
    static readonly uint[] table = MakeTable(0xEDB88320u);

    /// table[k*256 + i]: the CRC of byte i followed by k zero bytes.
    static uint[] MakeTable(uint poly)
    {
        var t = new uint[8 * 256];
        for (uint i = 0; i < 256; i++)
        {
            uint c = i;
            for (int k = 0; k < 8; k++) c = (c & 1) != 0 ? poly ^ (c >> 1) : c >> 1;
            t[i] = c;
        }
        for (int i = 0; i < 256; i++)
            for (int k = 1; k < 8; k++)
                t[k * 256 + i] = (t[(k - 1) * 256 + i] >> 8) ^ t[t[(k - 1) * 256 + i] & 0xff];
        return t;
    }

    public static uint Update(uint crc, ReadOnlySpan<byte> data)
    {
        uint c = ~crc;
        var t = table;
        int i = 0;
        int n8 = data.Length & ~7;
        while (i < n8)
        {
            uint one = BinaryPrimitives.ReadUInt32LittleEndian(data.Slice(i)) ^ c;
            uint two = BinaryPrimitives.ReadUInt32LittleEndian(data.Slice(i + 4));
            c = t[7 * 256 + (one & 0xff)] ^ t[6 * 256 + ((one >> 8) & 0xff)] ^
                t[5 * 256 + ((one >> 16) & 0xff)] ^ t[4 * 256 + (one >> 24)] ^
                t[3 * 256 + (two & 0xff)] ^ t[2 * 256 + ((two >> 8) & 0xff)] ^
                t[1 * 256 + ((two >> 16) & 0xff)] ^ t[two >> 24];
            i += 8;
        }
        for (; i < data.Length; i++) c = t[(c ^ data[i]) & 0xff] ^ (c >> 8);
        return ~c;
    }

    public static uint Hash(ReadOnlySpan<byte> data) => Update(0, data);
}

public static class Store
{
    public const string Magic = "VTLC";
    public const ushort Version = 1;
    public enum Kind : byte { Raw = 0, Rollup = 1 }

    public const int ColN = 0, ColMin = 1, ColAvg = 2, ColMax = 3;

    public struct Tier
    {
        public string Name;
        public uint Interval; // seconds per slot
        public uint ChunkSecs;
        public long Retention; // seconds

        public Tier(string name, uint interval, uint chunkSecs, long retention)
        {
            Name = name;
            Interval = interval;
            ChunkSecs = chunkSecs;
            Retention = retention;
        }
        public readonly uint Slots() => ChunkSecs / Interval;
        public readonly long ChunkStart(long ts) => ts - Z.Mod(ts, ChunkSecs);
    }

    public sealed class Tiers
    {
        public Tier Raw = new("raw", 1, 3600, 30 * 86400);
        public Tier M1 = new("1m", 60, 86400, 2 * 365 * 86400);
        public Tier M15 = new("15m", 900, 7 * 86400, 10L * 365 * 86400);

        public Tier[] Rollups() => new[] { M1, M15 };
    }

    // ------------------------------------------------------------ writer

    public sealed class ChunkWriter
    {
        public Codec.Buf Out = new(4096);
        readonly Codec.Buf body = new(4096);
        readonly Codec.Scratch scratch;
        public uint Nseries;
        public readonly byte Ncols;

        public ChunkWriter(Codec.Scratch scratch, Kind kind, long start, uint interval, uint slots)
        {
            this.scratch = scratch;
            Ncols = kind == Kind.Raw ? (byte)1 : (byte)4;
            Out.Text(Magic);
            Out.U16(Version);
            Out.Byte((byte)kind);
            Out.Byte(0);
            Out.I64(start);
            Out.U32(interval);
            Out.U32(slots);
            Out.U32(0); // nseries, patched in Finish
        }

        public void AddSeries(string name, uint scale, long[][] cols)
        {
            if (cols.Length != Ncols) throw new InvalidOperationException("column count");
            body.Clear();
            foreach (var col in cols) Codec.EncodeColumn(scratch, body, col);
            Out.Str(name);
            Out.Varint(scale);
            Out.Byte(Ncols);
            Out.Varint((ulong)body.Len);
            Out.Bytes(body.RO());
            Nseries++;
        }

        /// Patch the series count, append the CRC; returns the encoded file.
        public ReadOnlySpan<byte> Finish()
        {
            BinaryPrimitives.WriteUInt32LittleEndian(Out.Data.AsSpan(24), Nseries);
            uint crc = Crc32.Hash(Out.RO());
            Out.U32(crc);
            return Out.RO();
        }
    }

    public const int HeaderLen = 28;

    // ------------------------------------------------------------ reader

    public struct Entry
    {
        public string Name;
        public uint Scale;
        public byte Ncols;
        public byte[] Data; // body = Data[BodyOff .. BodyOff + BodyLen]
        public int BodyOff, BodyLen;
    }

    public sealed class ChunkReader
    {
        public byte[] Data;
        public Kind Kind;
        public long Start;
        public uint Interval;
        public uint Slots;
        public uint Nseries;
        Codec.Reader r;
        public uint Seen;

        ChunkReader(byte[] data) { Data = data; }

        public static ChunkReader Open(byte[] data)
        {
            if (data.Length < HeaderLen + 4) throw new ZErr("Corrupt");
            if (data[0] != 'V' || data[1] != 'T' || data[2] != 'L' || data[3] != 'C') throw new ZErr("Corrupt");
            int blen = data.Length - 4;
            uint crc = BinaryPrimitives.ReadUInt32LittleEndian(data.AsSpan(blen));
            if (Crc32.Hash(data.AsSpan(0, blen)) != crc) throw new ZErr("Corrupt");
            var r = new Codec.Reader(data, 0, blen);
            r.Take(4);
            if (r.U16() != Version) throw new ZErr("Corrupt");
            byte k = r.Byte();
            if (k > 1) throw new ZErr("Corrupt");
            r.Byte();
            long start = r.I64();
            uint interval = r.U32();
            uint slots = r.U32();
            uint nseries = r.U32();
            if (interval == 0 || slots == 0 || slots > 1 << 20) throw new ZErr("Corrupt");
            return new ChunkReader(data) { Kind = (Kind)k, Start = start, Interval = interval, Slots = slots, Nseries = nseries, r = r };
        }

        /// The next entry, or null after the last. Throws ZErr Corrupt.
        public Entry? Next()
        {
            if (Seen >= Nseries) return null;
            string name = r.Str();
            ulong scale = r.Varint();
            byte ncols = r.Byte();
            ulong blen = r.Varint();
            if (blen > (ulong)r.Rest) throw new ZErr("Corrupt");
            int at = r.Take((int)blen);
            Seen++;
            if (ncols != (Kind == Kind.Raw ? 1 : 4)) throw new ZErr("Corrupt");
            return new Entry { Name = name, Scale = (uint)Math.Min(scale, uint.MaxValue), Ncols = ncols, Data = Data, BodyOff = at, BodyLen = (int)blen };
        }

        /// Next(), with a decode error treated as the end (Zig's `next() catch null`).
        public Entry? NextOrNull()
        {
            try { return Next(); } catch (ZErr) { return null; }
        }

        public long End() => Start + (long)Slots * Interval;
    }

    /// Decode all columns of an entry; outs.Length must equal e.Ncols.
    public static void DecodeEntry(in Entry e, long[][] outs, int ncols, int slots, ref ulong[] u)
    {
        var r = new Codec.Reader(e.Data, e.BodyOff, e.BodyLen);
        for (int k = 0; k < ncols; k++) Codec.DecodeColumn(ref r, outs[k].AsSpan(0, slots), ref u);
    }

    // ------------------------------------------------------------ paths

    public static string TierDir(string root, string tier) => root + "/" + tier;
    public static string ChunkName(long start) => Z.D(start) + ".vch";

    /// Parse "<start>.vch".
    public static long? ParseChunkName(string name)
    {
        if (!name.EndsWith(".vch", StringComparison.Ordinal)) return null;
        return B.ParseI64(name.Substring(0, name.Length - 4));
    }

    /// Sorted chunk start times in a tier directory.
    public static long[] ListChunks(string dir)
    {
        var list = new List<long>();
        var names = Sys.ListDir(dir);
        if (names == null) return Array.Empty<long>();
        foreach (var n in names) if (ParseChunkName(n) is long s) list.Add(s);
        list.Sort();
        return list.ToArray();
    }

    public static byte[] ReadChunk(string dir, long start)
    {
        string p = dir + "/" + Z.D(start) + ".vch";
        if (p.Length >= 1024) throw new ZErr("NameTooLong");
        return Sys.ReadFileBytes(p, 256 << 20);
    }

    // ------------------------------------------------------------ batch

    /// Deferred durable writes for import-host-telemetry (see store.zig).
    public sealed class Batch : IDisposable
    {
        readonly string root;
        readonly List<(string dir, string name)> pending = new();
        public const int Limit = 256;

        public Batch(string root) { this.root = root; }
        public int Count => pending.Count;

        public void Dispose()
        {
            foreach (var p in pending) Sys.Unlink(p.dir + "/.tmp-" + p.name);
            pending.Clear();
        }

        bool Find(string dir, string name)
        {
            foreach (var p in pending) if (p.dir == dir && p.name == name) return true;
            return false;
        }

        /// The file to read for dir/name: its pending temp file, or itself.
        public string Path(string dir, string name)
        {
            string p = Find(dir, name) ? dir + "/.tmp-" + name : dir + "/" + name;
            if (p.Length >= 1023) throw new ZErr("NameTooLong");
            return p;
        }

        public void Write(string dir, string name, ReadOnlySpan<byte> data)
        {
            string tmp = dir + "/.tmp-" + name;
            if (tmp.Length >= 1023) throw new ZErr("NameTooLong");
            if (!Find(dir, name)) pending.Add((dir, name));
            int fd = Sys.OpenFlags(tmp, Libc.O_WRONLY | Libc.O_CREAT | Libc.O_TRUNC, 0x180);
            try { Sys.WriteAll(fd, data); }
            finally { Sys.Close(fd); }
        }

        public void Flush()
        {
            if (pending.Count == 0) return;
            string rawDir = TierDir(root, "raw");
            foreach (var p in pending) Sys.FsyncPath(p.dir + "/.tmp-" + p.name);
            Sys.FsyncDir(root);
            foreach (bool raw in new[] { false, true })
            {
                foreach (var p in pending)
                {
                    if ((p.dir == rawDir) != raw) continue;
                    if (!Sys.Rename(p.dir + "/.tmp-" + p.name, p.dir + "/" + p.name)) throw Sys.ErrnoErr();
                }
                for (int i = 0; i < pending.Count; i++)
                {
                    var p = pending[i];
                    if ((p.dir == rawDir) != raw) continue;
                    bool seen = false;
                    for (int j = 0; j < i; j++) seen = seen || pending[j].dir == p.dir;
                    if (!seen) Sys.FsyncDir(p.dir);
                }
            }
            pending.Clear();
        }
    }

    static void WriteChunk(Batch? batch, string dir, string name, ReadOnlySpan<byte> data)
    {
        if (batch != null) batch.Write(dir, name, data);
        else Sys.WriteAtomic(dir, name, data);
    }

    static byte[] ReadChunkIn(Batch? batch, string dir, long start)
    {
        if (batch == null) return ReadChunk(dir, start);
        return Sys.ReadFileBytes(batch.Path(dir, ChunkName(start)), 256 << 20);
    }

    static ChunkReader? OpenOld(Batch? batch, string dir, long cstart, uint slots, uint interval)
    {
        byte[] d;
        try { d = ReadChunkIn(batch, dir, cstart); }
        catch (ZErr) { return null; }
        ChunkReader o;
        try { o = ChunkReader.Open(d); }
        catch (ZErr)
        {
            PreserveCorrupt(dir, cstart);
            return null;
        }
        if (o.Slots != slots || o.Interval != interval || o.Start != cstart || o.Kind != Kind.Rollup)
        {
            PreserveCorrupt(dir, cstart);
            return null;
        }
        return o;
    }

    // ------------------------------------------------------------ rollups

    /// One raw series as input to rollups (slots at the raw interval).
    public sealed class RawSeries
    {
        public string Name;
        public uint Scale;
        public long[] Vals;
        public RawSeries(string name, uint scale, long[] vals) { Name = name; Scale = scale; Vals = vals; }
    }

    static long[][] Cols(uint slots)
    {
        var c = new long[4][];
        for (int i = 0; i < 4; i++) c[i] = new long[slots];
        return c;
    }

    /// Merge buckets computed from a raw window into the rollup chunk for `tier`.
    public static void RollupInto(Codec.Scratch scratch, string root, Tier tier, long rawStart, uint rawInterval, IReadOnlyList<RawSeries> raw, Batch? batch)
    {
        string dir = TierDir(root, tier.Name);
        Sys.Mkdirp(dir);
        long cstart = tier.ChunkStart(rawStart);
        uint slots = tier.Slots();
        var old = OpenOld(batch, dir, cstart, slots, tier.Interval);
        var w = new ChunkWriter(scratch, Kind.Rollup, cstart, tier.Interval, slots);
        var cols = Cols(slots);
        ulong[] u = new ulong[64];
        var used = new bool[raw.Count];
        if (old != null)
        {
            while (old.NextOrNull() is Entry e)
            {
                try { DecodeEntry(e, cols, 4, (int)slots, ref u); }
                catch (ZErr) { continue; }
                uint scale = e.Scale;
                for (int i = 0; i < raw.Count; i++)
                {
                    var rs = raw[i];
                    if (!used[i] && rs.Name == e.Name)
                    {
                        used[i] = true;
                        Bucketize(cols, cstart, tier.Interval, rs.Vals, rawStart, rawInterval, e.Scale, rs.Scale);
                        scale = e.Scale;
                        break;
                    }
                }
                w.AddSeries(e.Name, scale, cols);
            }
        }
        for (int i = 0; i < raw.Count; i++)
        {
            var rs = raw[i];
            if (used[i]) continue;
            bool allMissing = true;
            foreach (long v in rs.Vals) if (v != Codec.MISSING) { allMissing = false; break; }
            if (allMissing) continue;
            foreach (var col in cols) Array.Fill(col, Codec.MISSING);
            Bucketize(cols, cstart, tier.Interval, rs.Vals, rawStart, rawInterval, rs.Scale, rs.Scale);
            w.AddSeries(rs.Name, rs.Scale, cols);
        }
        WriteChunk(batch, dir, ChunkName(cstart), w.Finish());
    }

    /// Pre-aggregated buckets for one series (imported rollups).
    public sealed class BucketSeries
    {
        public string Name = "";
        public uint Scale;
        public long Start;
        public uint Interval;
        public long[] N = Array.Empty<long>();
        public long[] Min = Array.Empty<long>();
        public long[] Avg = Array.Empty<long>();
        public long[] Max = Array.Empty<long>();
    }

    /// Merge pre-aggregated buckets into the `tier` chunk(s) they fall in.
    public static void MergeBuckets(Codec.Scratch scratch, string root, Tier tier, IReadOnlyList<BucketSeries> input, Batch? batch)
    {
        if (input.Count == 0) return;
        string dir = TierDir(root, tier.Name);
        Sys.Mkdirp(dir);
        long lo = long.MaxValue, hi = long.MinValue;
        foreach (var bs in input)
        {
            if (bs.N.Length == 0 || !Sys.SaneTime(bs.Start)) continue;
            lo = Math.Min(lo, tier.ChunkStart(bs.Start));
            hi = Math.Max(hi, tier.ChunkStart(Z.SatAdd(bs.Start, Z.SatMul(bs.N.Length - 1, bs.Interval))));
        }
        if (lo > hi) return;
        uint slots = tier.Slots();
        var cols = Cols(slots);
        var sums = new double[slots];
        var hit = new bool[slots];
        ulong[] u = new ulong[64];
        var used = new bool[input.Count];
        for (long cstart = lo; cstart <= hi; cstart += tier.ChunkSecs)
        {
            var old = OpenOld(batch, dir, cstart, slots, tier.Interval);
            var w = new ChunkWriter(scratch, Kind.Rollup, cstart, tier.Interval, slots);
            Array.Fill(used, false);
            bool any = false;
            if (old != null)
            {
                while (old.NextOrNull() is Entry e)
                {
                    try { DecodeEntry(e, cols, 4, (int)slots, ref u); }
                    catch (ZErr) { continue; }
                    for (int i = 0; i < input.Count; i++)
                    {
                        var bs = input[i];
                        if (!used[i] && bs.Name == e.Name)
                        {
                            used[i] = true;
                            Combine(cols, sums, hit, cstart, tier.Interval, bs, e.Scale);
                        }
                    }
                    w.AddSeries(e.Name, e.Scale, cols);
                    any = true;
                }
            }
            for (int i = 0; i < input.Count; i++)
            {
                if (used[i]) continue;
                var bs = input[i];
                foreach (var col in cols) Array.Fill(col, Codec.MISSING);
                if (!Combine(cols, sums, hit, cstart, tier.Interval, bs, bs.Scale)) continue;
                w.AddSeries(bs.Name, bs.Scale, cols);
                any = true;
            }
            if (!any) continue;
            WriteChunk(batch, dir, ChunkName(cstart), w.Finish());
        }
    }

    static bool Combine(long[][] cols, double[] sums, bool[] hit, long cstart, uint interval, BucketSeries bs, uint toScale)
    {
        int slots = cols[0].Length;
        long cend = cstart + (long)slots * interval;
        Array.Fill(sums, 0);
        Array.Fill(hit, false);
        bool touched = false;
        if (!Sys.SaneTime(bs.Start)) return false;
        for (int i = 0; i < bs.N.Length; i++)
        {
            long n = bs.N[i];
            if (n <= 0) continue;
            long t = bs.Start + (long)i * bs.Interval;
            if (t < cstart || t >= cend) continue;
            int b = (int)Z.DivFloor(t - cstart, interval);
            if (!hit[b])
            {
                hit[b] = true;
                cols[ColN][b] = 0;
                cols[ColMin][b] = long.MaxValue;
                cols[ColMax][b] = long.MinValue;
            }
            cols[ColN][b] = Z.SatAdd(cols[ColN][b], n);
            cols[ColMin][b] = Math.Min(cols[ColMin][b], Rescale(bs.Min[i], bs.Scale, toScale));
            cols[ColMax][b] = Math.Max(cols[ColMax][b], Rescale(bs.Max[i], bs.Scale, toScale));
            sums[b] += (double)Rescale(bs.Avg[i], bs.Scale, toScale) * (double)n;
            touched = true;
        }
        for (int b = 0; b < slots; b++)
        {
            if (hit[b]) cols[ColAvg][b] = Sys.SatI64(Z.Round(sums[b] / (double)cols[ColN][b]));
        }
        return touched;
    }

    /// Convert a scaled value between scales; saturates on corrupt scales.
    public static long Rescale(long v, uint from, uint to)
    {
        if (from == to) return v;
        double f = (double)v * (double)to / (double)from;
        return Sys.SatI64(Z.Round(f));
    }

    static void Bucketize(long[][] cols, long cstart, uint interval, long[] vals, long rawStart, uint rawInterval, uint toScale, uint fromScale)
    {
        int slots = cols[0].Length;
        int i = 0;
        while (i < vals.Length)
        {
            long t = rawStart + (long)i * rawInterval;
            long bI = Z.DivFloor(t - cstart, interval);
            long bEndT = cstart + (bI + 1) * interval;
            long n = 0;
            long lo = long.MaxValue, hi = long.MinValue;
            Int128 sum = 0;
            while (i < vals.Length && rawStart + (long)i * rawInterval < bEndT)
            {
                long v = vals[i];
                i++;
                if (v == Codec.MISSING) continue;
                n++;
                lo = Math.Min(lo, v);
                hi = Math.Max(hi, v);
                sum += v;
            }
            if (bI < 0 || bI >= slots) continue;
            int b = (int)bI;
            if (n == 0) continue;
            long avg = (long)Z.DivFloor(sum * 2 + n, 2 * (Int128)n);
            cols[ColN][b] = n;
            cols[ColMin][b] = Rescale(lo, fromScale, toScale);
            cols[ColAvg][b] = Rescale(avg, fromScale, toScale);
            cols[ColMax][b] = Rescale(hi, fromScale, toScale);
        }
    }

    /// Move an unreadable chunk aside (name.bad) instead of overwriting it.
    public static void PreserveCorrupt(string dir, long start)
    {
        string from = dir + "/" + Z.D(start) + ".vch";
        if (from.Length + 4 >= 1024) return;
        Sys.Rename(from, from + ".bad");
    }

    // ------------------------------------------------------------ retention

    /// Delete chunks whose whole span is older than now - retention.
    public static int ApplyRetention(string root, Tier tier, long now)
    {
        string dir = TierDir(root, tier.Name);
        int removed = 0;
        foreach (long s in ListChunks(dir))
        {
            if (Z.SatAdd(s, tier.ChunkSecs) <= now - tier.Retention)
            {
                Sys.Unlink(dir + "/" + Z.D(s) + ".vch");
                removed++;
            }
        }
        return removed;
    }

    // ------------------------------------------------------------ queries

    public struct Agg
    {
        public long N;
        public long Min;
        public long Max;
        public double Sum;

        public static Agg Empty => new() { N = 0, Min = long.MaxValue, Max = long.MinValue, Sum = 0 };

        public void AddRaw(long v)
        {
            N += 1;
            Min = Math.Min(Min, v);
            Max = Math.Max(Max, v);
            Sum += v;
        }
        public void AddRollup(long n, long lo, long mean, long hi)
        {
            N = Z.SatAdd(N, n);
            Min = Math.Min(Min, lo);
            Max = Math.Max(Max, hi);
            Sum += (double)mean * (double)n;
        }
        public readonly double? Avg() => N == 0 ? null : Sum / (double)N;
    }

    public sealed class SeriesResult
    {
        public string Name;
        public uint Scale = 1;
        public Agg[] Aggs;
        public SeriesResult(string name, uint scale, Agg[] aggs) { Name = name; Scale = scale; Aggs = aggs; }
    }

    public sealed class Result
    {
        public long Start;
        public uint Step;
        public int Nb;
        public SeriesResult[] Series = Array.Empty<SeriesResult>();
        public string Tier = "";

        public SeriesResult? Find(string name)
        {
            foreach (var s in Series) if (s.Name == name) return s;
            return null;
        }

        /// Add raw slots (e.g. from the open chunk) into the buckets.
        public void AddRawSlots(int si, long start, uint interval, ReadOnlySpan<long> vals, uint scale)
        {
            var s = Series[si];
            if (s.Scale == 0) s.Scale = scale;
            for (int i = 0; i < vals.Length; i++) AddRawSlot(s, start, interval, i, vals[i], scale);
        }
        public void AddRawSlots(int si, long start, uint interval, ReadOnlySpan<int> vals, uint scale)
        {
            var s = Series[si];
            if (s.Scale == 0) s.Scale = scale;
            for (int i = 0; i < vals.Length; i++) AddRawSlot(s, start, interval, i, vals[i], scale);
        }
        void AddRawSlot(SeriesResult s, long start, uint interval, int i, long v, uint scale)
        {
            {
                if (v == Codec.MISSING || v == int.MinValue) return;
                long t = Z.SatAdd(start, Z.SatMul(i, interval));
                if (t < Start) return;
                long off;
                try { off = checked(t - Start); } catch (OverflowException) { return; }
                long b = Z.DivFloor(off, Step);
                if (b >= Nb) return;
                s.Aggs[b].AddRaw(Rescale(v, scale, s.Scale));
            }
        }
    }

    public static Result NewResult(IReadOnlyList<string> names, long start, long end, uint stepIn, string tier)
    {
        uint step = Math.Max(stepIn, 1);
        long span = Math.Max(Z.SatSub(end, start), 0);
        long nbl = Z.DivFloor(span, step) + (Z.Mod(span, step) != 0 ? 1 : 0);
        int nb = checked((int)nbl);
        var series = new SeriesResult[names.Count];
        for (int i = 0; i < names.Count; i++)
        {
            var aggs = new Agg[nb];
            Array.Fill(aggs, Agg.Empty);
            series[i] = new SeriesResult(names[i], 0, aggs);
        }
        return new Result { Start = start, Step = step, Nb = nb, Series = series, Tier = tier };
    }

    /// The coarsest tier with slot interval <= step that still retains `start`.
    public static Tier PickTier(Tiers tiers, long start, uint step, long now)
    {
        var all = new[] { tiers.Raw, tiers.M1, tiers.M15 };
        for (int i = all.Length - 1; i >= 0; i--)
        {
            var t = all[i];
            if (t.Interval <= step && start >= now - t.Retention) return t;
        }
        foreach (var t in all) if (start >= now - t.Retention) return t;
        return tiers.M15;
    }

    /// Fill `res` from chunk files of `tier` under root.
    public static void QueryFiles(string root, Tier tier, Result res)
    {
        string dir = TierDir(root, tier.Name);
        var starts = ListChunks(dir);
        long end = Z.SatAdd(res.Start, Z.SatMul(res.Nb, res.Step));
        long[][] outs = new long[4][];
        int colLen = 0;
        ulong[] u = new ulong[64];
        foreach (long s in starts)
        {
            if (s >= end || Z.SatAdd(s, tier.ChunkSecs) <= res.Start) continue;
            byte[] data;
            try { data = ReadChunk(dir, s); } catch (ZErr) { continue; }
            ChunkReader cr;
            try { cr = ChunkReader.Open(data); } catch (ZErr) { continue; }
            if (!Sys.SaneTime(cr.Start)) continue;
            while (cr.NextOrNull() is Entry e)
            {
                int si = -1;
                for (int i = 0; i < res.Series.Length; i++) if (res.Series[i].Name == e.Name) { si = i; break; }
                if (si < 0) continue;
                int slots = (int)cr.Slots;
                if (colLen < slots)
                {
                    for (int k = 0; k < 4; k++) outs[k] = new long[slots];
                    colLen = slots;
                }
                try { DecodeEntry(e, outs, e.Ncols, slots, ref u); }
                catch (ZErr) { continue; }
                var sr = res.Series[si];
                if (sr.Scale == 0) sr.Scale = e.Scale;
                for (int i = 0; i < slots; i++)
                {
                    long t = cr.Start + (long)i * cr.Interval;
                    if (t < res.Start || t >= end) continue;
                    long off;
                    try { off = checked(t - res.Start); } catch (OverflowException) { continue; }
                    long b = Z.DivFloor(off, res.Step);
                    if (b >= res.Nb) continue;
                    if (cr.Kind == Kind.Raw)
                    {
                        long v = outs[0][i];
                        if (v == Codec.MISSING) continue;
                        sr.Aggs[b].AddRaw(Rescale(v, e.Scale, sr.Scale));
                    }
                    else
                    {
                        long n = outs[ColN][i];
                        if (n == Codec.MISSING || n <= 0) continue;
                        sr.Aggs[b].AddRollup(n, Rescale(outs[ColMin][i], e.Scale, sr.Scale), Rescale(outs[ColAvg][i], e.Scale, sr.Scale), Rescale(outs[ColMax][i], e.Scale, sr.Scale));
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ test helpers

    public static string TmpDir(string tag)
    {
        string bas = Sys.IsWindows
            ? B.TrimRight(B.FromUtf16(System.IO.Path.GetTempPath()).Replace('\\', '/'), "/")
            : B.TrimRight(Sys.Getenv("TMPDIR") ?? "/tmp", "/");
        string p = $"{bas}/vitals-test-{tag}-{Libc.getpid()}-{Sys.MonoNs()}";
        Sys.Mkdirp(p);
        return p;
    }

    public static void RmTree(string path)
    {
        try { System.IO.Directory.Delete(B.Real(path), true); } catch (Exception) { }
    }
}
