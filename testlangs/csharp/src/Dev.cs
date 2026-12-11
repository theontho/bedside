// Developer commands of this port (as vitals-go, vitals-c): recode,
// rebuild-rollups, fuzz-chunks, fuzz-wal. Not in the usage text.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;

namespace Vitals;

public static class Dev
{
    /// Decode a chunk, re-encode it and say whether the bytes are identical.
    public static int Recode(string input, string? output)
    {
        var data = Sys.ReadFileBytes(input, 256 << 20);
        var cr = Store.ChunkReader.Open(data);
        var scratch = new Codec.Scratch();
        var w = new Store.ChunkWriter(scratch, cr.Kind, cr.Start, cr.Interval, cr.Slots);
        ulong[] u = new ulong[64];
        while (cr.Next() is Store.Entry e)
        {
            var cols = new long[e.Ncols][];
            for (int k = 0; k < e.Ncols; k++) cols[k] = new long[cr.Slots];
            Store.DecodeEntry(e, cols, e.Ncols, (int)cr.Slots, ref u);
            w.AddSeries(e.Name, e.Scale, cols);
        }
        var enc = w.Finish().ToArray();
        if (output != null) System.IO.File.WriteAllBytes(B.Real(output), enc);
        var o = new Out();
        int rc = 0;
        if (enc.AsSpan().SequenceEqual(data)) o.Print($"{input}: identical ({enc.Length} bytes)\n");
        else
        {
            o.Print($"{input}: DIFFERENT ({data.Length} bytes in, {enc.Length} out)\n");
            rc = 1;
        }
        o.Flush();
        return rc;
    }

    /// Recompute the 1m and 15m tiers of DST from SRC's raw chunks.
    public static int RebuildRollups(string src, string dst)
    {
        if (src.Length == 0 || dst.Length == 0)
        {
            Sys.Eprint("usage: vitals rebuild-rollups SRC DST\n");
            return 2;
        }
        var tiers = new Store.Tiers();
        var scratch = new Codec.Scratch();
        string dir = Store.TierDir(src, "raw");
        ulong[] u = new ulong[64];
        int n = 0;
        foreach (long s in Store.ListChunks(dir))
        {
            byte[] data;
            try { data = Store.ReadChunk(dir, s); } catch (ZErr) { continue; }
            Store.ChunkReader cr;
            try { cr = Store.ChunkReader.Open(data); } catch (ZErr) { continue; }
            if (cr.Kind != Store.Kind.Raw || !Sys.SaneTime(cr.Start)) continue;
            var raws = new List<Store.RawSeries>();
            while (cr.NextOrNull() is Store.Entry e)
            {
                var v = new long[cr.Slots];
                try { Store.DecodeEntry(e, new[] { v }, 1, (int)cr.Slots, ref u); } catch (ZErr) { continue; }
                raws.Add(new Store.RawSeries(e.Name, e.Scale, v));
            }
            foreach (var t in tiers.Rollups()) Store.RollupInto(scratch, dst, t, cr.Start, cr.Interval, raws, null);
            n++;
        }
        var o = new Out();
        o.Print($"rebuilt rollups from {n} raw chunks\n");
        o.Flush();
        return 0;
    }

    /// 1..8 random edits: bit flips, random or boundary bytes, insertions,
    /// deletions and runs of bytes >= 0x80 (long varints, huge counts).
    static List<byte> Mutate(Random r, List<byte> b, int protect)
    {
        int edits = 1 + r.Next(8);
        for (int e = 0; e < edits; e++)
        {
            if (b.Count <= protect)
            {
                b.Add((byte)r.Next(256));
                continue;
            }
            int pos = protect + r.Next(b.Count - protect);
            switch (r.Next(6))
            {
                case 0: b[pos] ^= (byte)(1 << r.Next(8)); break;
                case 1: b[pos] = (byte)r.Next(256); break;
                case 2: b[pos] = new byte[] { 0, 1, 0x7f, 0x80, 0xff }[r.Next(5)]; break;
                case 3:
                    {
                        int n = 1 + r.Next(8);
                        var ins = new byte[n];
                        r.NextBytes(ins);
                        b.InsertRange(pos, ins);
                        break;
                    }
                case 4:
                    {
                        int n = Math.Min(1 + r.Next(8), b.Count - pos);
                        b.RemoveRange(pos, n);
                        break;
                    }
                default:
                    {
                        int n = Math.Min(1 + r.Next(10), b.Count - pos);
                        for (int i = 0; i < n; i++) b[pos + i] = (byte)(0x80 | r.Next(128));
                        break;
                    }
            }
        }
        return b;
    }

    public static int FuzzChunks(string? from, string? output, ulong iters, ulong seed)
    {
        if (from == null)
        {
            Sys.Eprint("usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n");
            return 2;
        }
        var r = new Random(unchecked((int)seed));
        var seeds = new List<(string tier, byte[] data)>();
        foreach (var t in new[] { "raw", "1m", "15m" })
        {
            string dir = Store.TierDir(from, t);
            var starts = Store.ListChunks(dir);
            for (int i = Math.Max(starts.Length - 4, 0); i < starts.Length; i++)
            {
                try { seeds.Add((t, Store.ReadChunk(dir, starts[i]))); } catch (ZErr) { }
            }
        }
        if (seeds.Count == 0)
        {
            Sys.Eprint($"vitals: no chunks under {from}\n");
            return 1;
        }
        if (output != null) foreach (var t in new[] { "raw", "1m", "15m" }) Sys.Mkdirp(Store.TierDir(output, t));
        long decoded = 0, rejected = 0;
        long[][] cols = new long[4][];
        int colLen = 0;
        ulong[] u = new ulong[64];
        for (ulong it = 0; it < iters; it++)
        {
            var sd = seeds[r.Next(seeds.Count)];
            var b = new List<byte>(sd.data.AsSpan(0, sd.data.Length - 4).ToArray());
            int protect = r.Next(4) == 0 ? 0 : 4;
            b = Mutate(r, b, protect);
            var arr = new byte[b.Count + 4];
            b.CopyTo(arr);
            BinaryPrimitives.WriteUInt32LittleEndian(arr.AsSpan(b.Count), Crc32.Hash(arr.AsSpan(0, b.Count)));
            bool ok = false;
            try
            {
                var cr = Store.ChunkReader.Open(arr);
                ok = true;
                while (cr.Next() is Store.Entry e)
                {
                    int slots = (int)cr.Slots;
                    if (colLen < slots)
                    {
                        for (int k = 0; k < 4; k++) cols[k] = new long[slots];
                        colLen = slots;
                    }
                    Store.DecodeEntry(e, cols, e.Ncols, slots, ref u);
                }
            }
            catch (ZErr) { ok = false; }
            if (ok) decoded++;
            else rejected++;
            if (output != null) Sys.WriteAtomic(Store.TierDir(output, sd.tier), Z.D(1796000000 + (long)it * 60) + ".vch", arr);
        }
        var o = new Out();
        o.Print($"{iters} mutations: {decoded} decoded, {rejected} rejected, 0 crashes\n");
        if (output != null)
        {
            var tiers = new Store.Tiers();
            foreach (var t in new[] { tiers.Raw, tiers.M1, tiers.M15 })
            {
                var res = Store.NewResult(new[] { "cpu", "mem.used", "load1" }, 1796000000, 1796000000 + (long)iters * 60 + 30 * 86400, 600, t.Name);
                Store.QueryFiles(output, t, res);
            }
            o.Print("queried the corpus in every tier: 0 crashes\n");
        }
        o.Flush();
        return 0;
    }

    static byte[] WalRecordBytes(ReadOnlySpan<byte> p)
    {
        var b = new byte[8 + p.Length];
        BinaryPrimitives.WriteUInt32LittleEndian(b, (uint)p.Length);
        BinaryPrimitives.WriteUInt32LittleEndian(b.AsSpan(4), Crc32.Hash(p));
        p.CopyTo(b.AsSpan(8));
        return b;
    }

    /// Replay CRC-valid mutated WALs (and WALs with wild deltas).
    public static int FuzzWal(ulong iters, ulong seed)
    {
        var r = new Random(unchecked((int)seed ^ 0xa11));
        string root = Store.TmpDir("cs-fuzzwal");
        try
        {
            long now = 1796594400 + 5;
            byte[] baseWal;
            {
                var reg = new Series.Registry();
                using var db = new Db(root, new Store.Tiers(), reg) { Log = _ => { } };
                Sys.Unlink(root + "/wal");
                db.Recover(now);
                reg.Add("cpu", 10);
                reg.Add("mem.used", 1);
                reg.Add("n.eth0.rx", 1);
                for (long t = now; t < now + 200; t++) db.Append(t, new[] { t % 1000, 50000 + t % 7, Codec.MISSING });
                db.Close();
                baseWal = Sys.ReadFileBytes(root + "/wal", 1 << 30);
            }
            var recs = new List<byte[]>();
            for (int p = 0; p + 8 <= baseWal.Length;)
            {
                int n = (int)BinaryPrimitives.ReadUInt32LittleEndian(baseWal.AsSpan(p));
                recs.Add(baseWal.AsSpan(p + 8, n).ToArray());
                p += 8 + n;
            }
            long recovered = 0;
            for (ulong it = 0; it < iters; it++)
            {
                var wal = new List<byte>();
                foreach (var rec in recs)
                {
                    var p = new List<byte>(rec);
                    if (r.Next(10) == 0) p = Mutate(r, p, 0);
                    if (r.Next(50) == 0)
                    {
                        var q = new Codec.Buf(32);
                        q.Byte((byte)'S');
                        q.Byte((byte)r.Next(100));
                        q.Byte(3);
                        for (int k = 0; k < 3; k++) q.Varint(ulong.MaxValue - (ulong)r.Next(3));
                        p = new List<byte>(q.ToArray());
                    }
                    if (p.Count == 0) continue;
                    wal.AddRange(WalRecordBytes(p.ToArray()));
                }
                if (r.Next(5) == 0 && wal.Count > 0)
                {
                    int cut = r.Next(wal.Count);
                    wal.RemoveRange(cut, wal.Count - cut); // torn tail
                }
                System.IO.File.WriteAllBytes(B.Real(root + "/wal"), wal.ToArray());
                var reg = new Series.Registry();
                using (var db = new Db(root, new Store.Tiers(), reg) { Log = _ => { } })
                {
                    try
                    {
                        db.Recover(now + r.Next(2) * 3600);
                        recovered++;
                    }
                    catch (ZErr) { }
                    db.Close();
                }
                foreach (var t in new[] { "raw", "1m", "15m" }) Store.RmTree(Store.TierDir(root, t));
            }
            var o = new Out();
            o.Print($"{iters} mutated WALs: {recovered} recovered, 0 crashes\n");
            o.Flush();
            return 0;
        }
        finally { Store.RmTree(root); }
    }
}
