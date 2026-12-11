// status.zig: `vitals status`, `vitals fsck`, `chunk-stats`.
using System;

namespace Vitals;

public static class Status
{
    sealed class TierUse
    {
        public int Files;
        public ulong Bytes;
        public long Oldest, Newest;
        public ulong FullBytes;
        public int FullFiles;
    }

    static TierUse GetTierUse(string root, Store.Tier tier, long now)
    {
        string dir = Store.TierDir(root, tier.Name);
        var starts = Store.ListChunks(dir);
        var u = new TierUse { Files = starts.Length };
        for (int i = 0; i < starts.Length; i++)
        {
            long s = starts[i];
            string p = dir + "/" + Z.D(s) + ".vch";
            if (p.Length >= 1024) throw new ZErr("NameTooLong");
            ulong size = (ulong)(Sys.FileSize(p) ?? 0);
            u.Bytes += size;
            if (i == 0) u.Oldest = s;
            u.Newest = s;
            if (Z.SatAdd(s, tier.ChunkSecs) <= now && i > 0)
            {
                u.FullBytes += size;
                u.FullFiles++;
            }
        }
        return u;
    }

    public static void Run(Config cfg)
    {
        var o = new Out();
        try
        {
            long now = Sys.Now();
            int fd = -1;
            try { fd = Proto.Connect(cfg.Socket); } catch (ZErr) { }
            if (fd >= 0)
            {
                using var cn = new Proto.Conn(fd);
                var b = new Codec.Buf(16);
                int at = Proto.Begin(b, (byte)'i');
                Proto.End(b, at);
                cn.Send(b.RO());
                string info;
                try { info = B.FromBytes(cn.Await(Proto.Resp.Info, 3000)); }
                catch (ZErr) { info = ""; }
                o.Print($"daemon     running ({cfg.Socket})\n");
                foreach (var line in info.Split('\n')) if (line.Length > 0) o.Print($"  {line}\n");
            }
            else o.Print($"daemon     not running (no answer on {cfg.Socket})\n");
            o.Print($"data       {cfg.DataDir}\n");
            string wal = cfg.DataDir + "/wal";
            if (wal.Length >= 1024) throw new ZErr("NameTooLong");
            if (Sys.FileSize(wal) is long w) o.Print($"wal        {Sys.HumanBytes(w)}\n");
            var tiers = new[] { cfg.Tiers.Raw, cfg.Tiers.M1, cfg.Tiers.M15 };
            double projected = 0;
            o.Print($"{B.PadR("tier", 6)} {B.PadL("files", 6)} {B.PadL("size", 11)} {B.PadL("per day", 12)} {B.PadL("oldest", 17)}  retention\n");
            foreach (var t in tiers)
            {
                var u = GetTierUse(cfg.DataDir, t, now);
                double perDay = u.FullFiles > 0 ? (double)u.FullBytes / (double)u.FullFiles * 86400.0 / (double)t.ChunkSecs : 0;
                projected += perDay * (double)Z.DivFloor(t.Retention, 86400);
                o.Print($"{B.PadR(t.Name, 6)} {B.PadL(Z.D(u.Files), 6)} {B.PadL(Sys.HumanBytes(u.Bytes), 11)} {B.PadL(u.FullFiles > 0 ? Sys.HumanBytes(perDay) : "-", 12)} {B.PadL(u.Files > 0 ? Sys.FmtLocal(u.Oldest) : "-", 17)}  {Z.DivFloor(t.Retention, 86400)}d\n");
            }
            o.Print($"full-retention projection: {Sys.HumanBytes(projected)} (from complete chunks so far)\n");
            string jdir = cfg.DataDir + "/jobs";
            if (jdir.Length > 1024) throw new ZErr("NoSpaceLeft");
            ulong jbytes = 0;
            int jfiles = 0;
            if (Sys.ListDir(jdir) is { } names)
            {
                foreach (var name in names)
                {
                    string p2 = jdir + "/" + name;
                    if (p2.Length >= 1024) throw new ZErr("NameTooLong");
                    jbytes += (ulong)(Sys.FileSize(p2) ?? 0);
                    jfiles++;
                }
            }
            if (jfiles > 0) o.Print($"jobs       {jfiles} files, {Sys.HumanBytes(jbytes)}\n");
        }
        finally { o.Flush(); }
    }

    /// Verify every chunk file: CRC, header and every column decodes. Returns bad count.
    public static int Fsck(Config cfg)
    {
        var o = new Out();
        try
        {
            var tiers = new[] { cfg.Tiers.Raw, cfg.Tiers.M1, cfg.Tiers.M15 };
            int bad = 0, total = 0;
            ulong[] u = new ulong[64];
            long[][] cols = new long[4][];
            int colLen = 0;
            foreach (var t in tiers)
            {
                string dir = Store.TierDir(cfg.DataDir, t.Name);
                var starts = Store.ListChunks(dir);
                int nseries = 0;
                foreach (long s in starts)
                {
                    total++;
                    byte[] data;
                    try { data = Store.ReadChunk(dir, s); }
                    catch (ZErr)
                    {
                        o.Print($"{dir}/{s}.vch: unreadable\n");
                        bad++;
                        continue;
                    }
                    bool ok;
                    try
                    {
                        var cr = Store.ChunkReader.Open(data);
                        if (cr.Start != s || cr.Interval != t.Interval || cr.Slots != t.Slots())
                            o.Print($"{dir}/{s}.vch: header does not match tier (interval {cr.Interval}, slots {cr.Slots})\n");
                        while (cr.Next() is Store.Entry e)
                        {
                            int slots = (int)cr.Slots;
                            if (colLen < slots)
                            {
                                for (int k = 0; k < 4; k++) cols[k] = new long[slots];
                                colLen = slots;
                            }
                            Store.DecodeEntry(e, cols, e.Ncols, slots, ref u);
                            nseries++;
                        }
                        ok = cr.Seen == cr.Nseries;
                    }
                    catch (ZErr) { ok = false; }
                    if (!ok)
                    {
                        o.Print($"{dir}/{s}.vch: CORRUPT\n");
                        bad++;
                    }
                }
                o.Print($"{B.PadR(t.Name, 4)} {starts.Length} chunks, {nseries} series columns checked\n");
            }
            o.Print($"{total - bad} of {total} chunk files OK\n");
            return bad;
        }
        finally { o.Flush(); }
    }

    /// Development: per-series encoded size of one chunk file.
    public static void ChunkStats(string path)
    {
        if (path.Length >= 1024) throw new ZErr("NoSpaceLeft");
        var data = Sys.ReadFileBytes(path, 256 << 20);
        var cr = Store.ChunkReader.Open(data);
        var o = new Out();
        try
        {
            ulong[] u = new ulong[64];
            int slots = (int)cr.Slots;
            var cols = new long[4][];
            for (int k = 0; k < 4; k++) cols[k] = new long[slots];
            long total = 0;
            while (cr.Next() is Store.Entry e)
            {
                Store.DecodeEntry(e, cols, e.Ncols, slots, ref u);
                int present = 0, distinctRuns = 0;
                long prev = Codec.MISSING;
                for (int i = 0; i < slots; i++)
                {
                    long v = cols[0][i];
                    if (v != Codec.MISSING) present++;
                    if (v != prev) distinctRuns++;
                    prev = v;
                }
                int mode = e.BodyLen > 0 ? e.Data[e.BodyOff] : 0;
                o.Print($"{B.PadR(e.Name, 20)} {B.PadL(Z.D(e.BodyLen), 6)} B  {B.PadL(Z.D(present), 5)} present  {B.PadL(Z.D(distinctRuns), 5)} changes  {Z.D((double)(e.BodyLen * 8) / (double)Math.Max(present, 1), 2)} bits/value  mode {mode}\n");
                total += e.BodyLen;
            }
            o.Print($"total {total} B of {data.Length} (header+names {data.Length - total})\n");
        }
        finally { o.Flush(); }
    }
}
