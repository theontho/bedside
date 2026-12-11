// import.zig: `vitals import-host-telemetry DIR`: import the archives of the
// older Python host-telemetry collector (DIR = its state directory with raw/,
// 1m/ and 15m/ holding YYYY-MM-DD.htz (xz) and .csv files).
//
// - raw rows become raw chunks (when within raw retention) and are rolled up
//   into the 1m and 15m tiers exactly as live data would be;
// - for days without raw files, 1m archives are merged into the 1m and 15m
//   tiers, and 15m archives into the 15m tier (min is unknown there and is
//   stored as the average);
// - hours that vitals already has a raw chunk for, and the current hour, are
//   skipped, so existing data always wins. The daemon must not be running
//   (the data directory lock is taken).
//
// Metric names are mapped to vitals names (see MapName); unknown metrics are
// kept under an `ht.` prefix. The xz decoding is in Xz.cs.
using System;
using System.Collections.Generic;

namespace Vitals;

public static class Import
{
    const long MISSING = Codec.MISSING;

    public sealed class Segment
    {
        public string[] Specs;
        public long[][] Cols;
        /// CSV only, while parsing: the columns as growable lists (Cols is set from them at the end)
        public List<long>[] Grow;
        public Segment(string[] specs, long[][] cols, List<long>[] grow) { Specs = specs; Cols = cols; Grow = grow; }
        public int Rows() => Cols.Length > 0 ? Cols[0].Length : 0;
    }

    public sealed class Table
    {
        public string Host = "";
        public List<Segment> Segments = new();
    }

    static string SpecName(string spec)
    {
        int i = spec.IndexOf('/');
        return i < 0 ? spec : spec.Substring(0, i);
    }

    public static uint SpecScale(string spec)
    {
        int i = spec.IndexOf('/');
        if (i < 0) return 1;
        // "x/0" would write chunks with scale 0
        var e = ParseIntCore(B.ToBytes(spec).AsSpan(i + 1), false, uint.MaxValue, out _, out ulong v);
        return Math.Max(1u, e == null ? (uint)v : 1u);
    }

    /// Timestamps an archive may hold: 1970 to about 2514. Others cannot be
    /// real, and the hour and bucket loops over them would overflow or not end.
    const long MaxImportTime = 1L << 34;

    /// std.fmt.parseInt(i64 / u64 / u32, s, 10) with Zig's error names:
    /// returns null on success, else "InvalidCharacter" or "Overflow".
    static string? ParseIntCore(ReadOnlySpan<byte> s, bool signed, ulong umax, out long sval, out ulong uval)
    {
        sval = 0;
        uval = 0;
        if (s.Length == 0) return "InvalidCharacter";
        bool neg = false;
        var buf = s;
        if (s[0] == '+') buf = s.Slice(1);
        else if (s[0] == '-') { buf = s.Slice(1); neg = true; }
        if (buf.Length == 0) return "InvalidCharacter";
        if (buf[0] == '_' || buf[buf.Length - 1] == '_') return "InvalidCharacter";
        // accumulate in Int128 and check the type's range at each step, as Zig's checked math does
        Int128 acc = 0;
        Int128 lo = signed ? long.MinValue : 0;
        Int128 hi = signed ? long.MaxValue : (Int128)umax;
        foreach (byte c in buf)
        {
            if (c == '_') continue;
            int d;
            if (c >= '0' && c <= '9') d = c - '0';
            else if (c >= 'a' && c <= 'z') d = c - 'a' + 10;
            else if (c >= 'A' && c <= 'Z') d = c - 'A' + 10;
            else return "InvalidCharacter";
            if (d >= 10) return "InvalidCharacter";
            if (acc != 0)
            {
                acc *= 10;
                if (acc < lo || acc > hi) return "Overflow";
            }
            else if (neg)
            {
                acc = -d;
                if (acc < lo) return "Overflow";
                continue;
            }
            acc = neg ? acc - d : acc + d;
            if (acc < lo || acc > hi) return "Overflow";
        }
        if (signed) sval = (long)acc;
        else uval = (ulong)acc;
        return null;
    }

    static bool Starts(ReadOnlySpan<byte> s, string p)
    {
        if (s.Length < p.Length) return false;
        for (int i = 0; i < p.Length; i++) if (s[i] != p[i]) return false;
        return true;
    }

    /// The next piece of `text` up to `sep` (splitScalar): false when done.
    static bool Next(ReadOnlySpan<byte> text, ref int pos, byte sep, out ReadOnlySpan<byte> piece)
    {
        if (pos > text.Length)
        {
            piece = default;
            return false;
        }
        int e = text.Slice(pos).IndexOf(sep);
        if (e < 0)
        {
            piece = text.Slice(pos);
            pos = text.Length + 1;
        }
        else
        {
            piece = text.Slice(pos, e);
            pos += e + 1;
        }
        return true;
    }

    /// Parse decompressed .htz text or live .csv text (byte strings: tests).
    public static Table ParseTable(string text, bool archive) => ParseTable(B.ToBytes(text), archive);

    /// Parse decompressed .htz text or live .csv text, in place.
    public static Table ParseTable(ReadOnlySpan<byte> text, bool archive)
    {
        var t = new Table();
        int lp = 0;
        Segment? cur = null;
        Span<long> vals = stackalloc long[512];
        while (Next(text, ref lp, (byte)'\n', out var line))
        {
            if (line.Length == 0) continue;
            if (line[0] == '#')
            {
                if (Starts(line, "#ht1"))
                {
                    foreach (var word in B.Tokenize(B.FromBytes(line), " "))
                        if (B.StartsWith(word, "host=")) t.Host = word.Substring(5);
                }
                else if (Starts(line, "#cols "))
                {
                    var specs = B.FromBytes(line.Slice(6)).Split(',');
                    var cols = new long[specs.Length][];
                    for (int i = 0; i < cols.Length; i++) cols[i] = Array.Empty<long>();
                    var grow = archive ? Array.Empty<List<long>>() : new List<long>[cols.Length];
                    for (int i = 0; i < grow.Length; i++) grow[i] = new List<long>();
                    cur = new Segment(specs, cols, grow);
                    t.Segments.Add(cur);
                    if (archive)
                    {
                        if (!Next(text, ref lp, (byte)'\n', out var rl)) throw new ZErr("Corrupt");
                        if (!Starts(rl, "#rows ")) throw new ZErr("Corrupt");
                        var rn = rl.Slice(6).Trim(" \r"u8);
                        if (ParseIntCore(rn, false, ulong.MaxValue, out _, out ulong nr) is string pe) throw new ZErr(pe);
                        // each row needs at least one byte in the text (Zig would try to
                        // allocate the column and fail with OutOfMemory, or find too few
                        // fields: Corrupt)
                        if (nr > (ulong)text.Length) throw new ZErr("Corrupt");
                        int nrows = (int)nr;
                        for (int c = 0; c < cur.Cols.Length; c++)
                        {
                            if (!Next(text, ref lp, (byte)'\n', out var cl)) throw new ZErr("Corrupt");
                            var col = new long[nrows];
                            cur.Cols[c] = col;
                            long prev = 0;
                            int k = 0;
                            if (nrows > 0)
                            {
                                int fp = 0;
                                while (Next(cl, ref fp, (byte)',', out var field))
                                {
                                    if (k >= nrows) throw new ZErr("Corrupt");
                                    if (field.Length == 0)
                                    {
                                        col[k] = MISSING;
                                    }
                                    else
                                    {
                                        if (ParseIntCore(field, true, 0, out long delta, out _) is string e) throw new ZErr(e);
                                        try { prev = checked(prev + delta); }
                                        catch (OverflowException) { throw new ZErr("Corrupt"); }
                                        col[k] = prev;
                                    }
                                    k++;
                                }
                            }
                            if (k != nrows) throw new ZErr("Corrupt");
                        }
                    }
                }
                continue;
            }
            if (archive) continue;
            // live CSV row; a torn last line has the wrong field count
            if (cur == null) continue;
            int n = 0;
            bool ok = true;
            int p = 0;
            while (Next(line, ref p, (byte)',', out var field))
            {
                if (n >= vals.Length)
                {
                    ok = false;
                    break;
                }
                if (field.Length == 0) vals[n] = MISSING;
                else if (ParseIntCore(field, true, 0, out long v, out _) == null) vals[n] = v;
                else
                {
                    ok = false;
                    break;
                }
                n++;
            }
            if (!ok || n != cur.Specs.Length || vals[0] == MISSING) continue;
            for (int i = 0; i < cur.Grow.Length; i++) cur.Grow[i].Add(vals[i]);
        }
        foreach (var sg in t.Segments)
            for (int i = 0; i < sg.Grow.Length; i++) sg.Cols[i] = sg.Grow[i].ToArray();
        foreach (var sg in t.Segments)
            if (sg.Cols.Length > 0)
                foreach (long ts in sg.Cols[0])
                    if (ts < 0 || ts >= MaxImportTime) throw new ZErr("Corrupt");
        return t;
    }

    public sealed class Target
    {
        public string Name;
        public uint Scale;
        public double Mul = 1;
        public Target(string name, uint scale, double mul = 1) { Name = name; Scale = scale; Mul = mul; }
    }

    static readonly (string, string, uint)[] FixedNames =
    {
        ("cpu", "cpu", 10), ("usr", "cpu.usr", 1), ("sys", "cpu.sys", 1),
        ("iow", "cpu.iow", 1), ("nic", "cpu.nice", 1), ("load1", "load1", 100),
        ("run", "procs.run", 1), ("blk", "procs.blk", 1), ("forks", "forks", 1),
        ("mused", "mem.used", 1), ("mavail", "mem.avail", 1), ("mcache", "mem.cache", 1),
        ("swap", "swap.used", 1), ("zorig", "zram.orig", 1), ("zmem", "zram.mem", 1),
        ("arc", "arc.size", 1), ("therm", "thermal", 1), ("batt", "batt", 1),
        ("ac", "ac", 1), ("procs", "procs", 1),
    };

    /// host-telemetry metric -> vitals series (null = drop).
    public static Target? MapName(string name)
    {
        foreach (var f in FixedNames) if (name == f.Item1) return new Target(f.Item2, f.Item3);
        // exact stall time (ms per s) -> % of time stalled
        if (B.StartsWith(name, "st."))
        {
            string rest = name.Substring(3);
            bool full = B.EndsWith(rest, "f");
            string bas = full ? rest.Substring(0, rest.Length - 1) : rest;
            return new Target("psi." + bas + (full ? ".f" : ""), 1, 0.1);
        }
        if (B.StartsWith(name, "psi.")) return null; // avg10 windows: vitals keeps exact totals
        if (B.StartsWith(name, "ag.")) return new Target(name, 1);
        if (B.StartsWith(name, "t.")) return new Target(name, 1);
        if ((B.StartsWith(name, "d.") && !B.EndsWith(name, ".io")) || B.StartsWith(name, "n.")) return new Target(name, 1);
        if (name == "p.in" || name == "p.batt") return new Target("ht." + name, 10);
        if (B.StartsWith(name, "p.")) return new Target(name, 10);
        if (name.Length > 3 && name[0] == 'g' && B.IsDigit(name[1])) return new Target(name, B.EndsWith(name, ".pw") ? 10u : 1u);
        return new Target("ht." + name, 0); // 0 = keep source scale
    }

    public static long Convert(long v, uint fromScale, Target tgt)
    {
        uint scale = tgt.Scale == 0 ? fromScale : tgt.Scale;
        if (scale == fromScale && tgt.Mul == 1) return v;
        double real = (double)v / (double)Math.Max(fromScale, 1u) * tgt.Mul;
        return Sys.SatI64(Z.Round(real * (double)scale));
    }

    public sealed class Stats
    {
        public long Hours, Skipped, RawChunks, BucketsFiles, Rows;
    }

    public static void Run(Config cfg, string srcDir)
    {
        Sys.Mkdirp(cfg.DataDir);
        string lockPath = cfg.DataDir + "/lock";
        if (lockPath.Length >= 1024) throw new ZErr("NameTooLong");
        int lockFd = Sys.OpenFlags(lockPath, Libc.O_RDWR | Libc.O_CREAT, 0x180);
        try
        {
            if (Libc.flock(lockFd, Libc.LOCK_EX | Libc.LOCK_NB) != 0)
            {
                Sys.Eprint("vitals: the daemon is using " + cfg.DataDir + "; stop it first (or import into another --data directory)\n");
                throw new ZErr("BadArgs");
            }
            var scratch = new Codec.Scratch();
            // Files are written without syncs and made durable together (see
            // Store.Batch); on an error the unflushed ones are dropped.
            using var batch = new Store.Batch(cfg.DataDir);
            var st = new Stats();
            var output = new Out();
            try
            {
                var rawDays = new List<string>();
                var m1Days = new List<string>();
                long now = Sys.Now();
                string me = Sys.Hostname();
                foreach (var tierName in new[] { "raw", "1m", "15m" })
                {
                    string dir = srcDir + "/" + tierName;
                    if (dir.Length > 1024) throw new ZErr("NoSpaceLeft");
                    var files = new List<string>();
                    foreach (var name in Sys.ListDir(dir) ?? new List<string>())
                    {
                        if (name.Length != 14 || !(B.EndsWith(name, ".htz") || B.EndsWith(name, ".csv"))) continue;
                        files.Add(name);
                    }
                    files.Sort(string.CompareOrdinal);
                    foreach (var name in files)
                    {
                        string day = name.Substring(0, 10);
                        if (tierName != "raw")
                        {
                            bool covered = rawDays.Contains(day);
                            if (tierName == "15m") covered = covered || m1Days.Contains(day);
                            if (covered) continue;
                        }
                        string path = dir + "/" + name;
                        if (path.Length >= 1024) throw new ZErr("NameTooLong");
                        byte[] blob;
                        try { blob = Sys.ReadFileBytes(path, 1 << 30); }
                        catch (ZErr e)
                        {
                            output.Write(path + ": " + e.Name + "\n");
                            continue;
                        }
                        bool archive = B.EndsWith(name, ".htz");
                        byte[] text;
                        if (archive)
                        {
                            try { text = Xz.Text(blob); }
                            catch (ZErr e)
                            {
                                output.Write(path + ": " + e.Name + "\n");
                                continue;
                            }
                        }
                        else text = blob;
                        Table table;
                        try { table = ParseTable(text, archive); }
                        catch (ZErr e)
                        {
                            output.Write(path + ": " + e.Name + "\n");
                            continue;
                        }
                        if (table.Host.Length > 0 && table.Host != me)
                            output.Write("note: " + name + " was recorded on host '" + table.Host + "', importing into this host's data\n");
                        long nrows = 0;
                        foreach (var sg in table.Segments) nrows += sg.Rows();
                        st.Rows += nrows;
                        if (tierName == "raw")
                        {
                            rawDays.Add(day);
                            ImportRaw(cfg, scratch, table, now, st, batch);
                        }
                        else
                        {
                            if (tierName == "1m") m1Days.Add(day);
                            Store.Tier[] targets = tierName == "1m" ? new[] { cfg.Tiers.M1, cfg.Tiers.M15 } : new[] { cfg.Tiers.M15 };
                            ImportBuckets(cfg, scratch, table, targets, now, st, batch);
                        }
                        if (batch.Count >= Store.Batch.Limit) batch.Flush();
                        output.Write(tierName + "/" + name + ": " + Z.D(nrows) + " rows\n");
                    }
                }
                batch.Flush();
                output.Write("imported " + Z.D(st.Rows) + " rows: " + Z.D(st.Hours) + " raw hours (" + Z.D(st.RawChunks) + " raw chunks written, " + Z.D(st.Skipped) + " hours skipped because vitals already has them), " + Z.D(st.BucketsFiles) + " rollup-only files\n");
            }
            finally { output.Flush(); }
        }
        finally { Sys.Close(lockFd); }
    }

    sealed class Mapped
    {
        public Target Tgt;
        public uint FromScale;
        public Mapped(Target t, uint s) { Tgt = t; FromScale = s; }
    }

    static Mapped?[] MapSegment(Segment sg)
    {
        var m = new Mapped?[sg.Specs.Length];
        for (int i = 0; i < sg.Specs.Length; i++)
        {
            string sp = sg.Specs[i];
            string name = SpecName(sp);
            if (i == 0 || name == "n" || B.EndsWith(name, "~max")) continue;
            if (MapName(name) is not Target tgt) continue;
            m[i] = new Mapped(tgt, SpecScale(sp));
        }
        return m;
    }

    /// The hours `exists(batch.path(raw_dir, "<h>.vch"))` is true for, from
    /// one directory listing: chunk files, and the temp files of pending ones.
    static HashSet<long> ExistingHours(string rawDir, Store.Batch batch)
    {
        var set = new HashSet<long>();
        foreach (var n in Sys.ListDir(rawDir) ?? new List<string>())
        {
            bool tmp = B.StartsWith(n, ".tmp-");
            string nm = tmp ? n.Substring(5) : n;
            if (Store.ParseChunkName(nm) is not long s || Store.ChunkName(s) != nm) continue;
            if (tmp && batch.Path(rawDir, nm) != rawDir + "/" + n) continue;
            set.Add(s);
        }
        return set;
    }

    public static void ImportRaw(Config cfg, Codec.Scratch scratch, Table t, long now, Stats st, Store.Batch batch)
    {
        long iv = cfg.Tiers.Raw.Interval;
        int slots = (int)cfg.Tiers.Raw.Slots();
        long lo = long.MaxValue, hi = long.MinValue;
        foreach (var sg in t.Segments)
        {
            if (sg.Rows() == 0) continue;
            lo = Math.Min(lo, sg.Cols[0][0]);
            hi = Math.Max(hi, sg.Cols[0][sg.Rows() - 1]);
        }
        if (lo > hi) return;
        var maps = new Mapped?[t.Segments.Count][];
        for (int i = 0; i < maps.Length; i++) maps[i] = MapSegment(t.Segments[i]);
        var cursor = new int[t.Segments.Count];
        string rawDir = Store.TierDir(cfg.DataDir, "raw");
        Sys.Mkdirp(rawDir);
        long nowHour = now - Z.Mod(now, 3600);
        HashSet<long>? existing = null;
        long h = lo - Z.Mod(lo, 3600);
        while (h <= hi)
        {
            if (h + 3600 > nowHour) break; // never the current hour
            // An hour no segment has rows in: jump to the next row's hour,
            // counting the existing raw chunks in between as skipped. Zig
            // walks every hour, which takes long for absurd time ranges; the
            // counts and files come out the same.
            long nextRow = long.MaxValue;
            for (int si = 0; si < t.Segments.Count; si++)
            {
                var times = t.Segments[si].Cols[0];
                int r = cursor[si];
                while (r < times.Length && times[r] < h) r++;
                cursor[si] = r;
                if (r < times.Length) nextRow = Math.Min(nextRow, times[r]);
            }
            if (nextRow >= h + 3600)
            {
                long nh = nextRow == long.MaxValue ? long.MaxValue : nextRow - Z.Mod(nextRow, 3600);
                if (nh > hi) nh = hi - Z.Mod(hi, 3600) + 3600;
                long end = Math.Min(nh, nowHour);
                existing ??= ExistingHours(rawDir, batch);
                foreach (long s in existing)
                    if (s >= h && s < end && Z.Mod(s, 3600) == 0 && s + 3600 <= nowHour) st.Skipped++;
                h = nh;
                continue;
            }
            string chunk = Store.ChunkName(h);
            bool exists = Sys.Exists(batch.Path(rawDir, chunk));
            // hour's series
            var raws = new List<Store.RawSeries>();
            bool any = false;
            for (int si = 0; si < t.Segments.Count; si++)
            {
                var sg = t.Segments[si];
                var m = maps[si];
                var times = sg.Cols[0];
                int r = cursor[si];
                while (r < times.Length && times[r] < h) r++;
                int first = r;
                while (r < times.Length && times[r] < h + 3600) r++;
                cursor[si] = r;
                if (r == first || exists) continue;
                for (int ci = 0; ci < m.Length; ci++)
                {
                    if (m[ci] is not Mapped mp) continue;
                    long[]? slotVals = null;
                    uint scale = mp.Tgt.Scale == 0 ? mp.FromScale : mp.Tgt.Scale;
                    foreach (var rs in raws) if (rs.Name == mp.Tgt.Name) slotVals = rs.Vals;
                    if (slotVals == null)
                    {
                        slotVals = new long[slots];
                        Array.Fill(slotVals, MISSING);
                        raws.Add(new Store.RawSeries(mp.Tgt.Name, scale, slotVals));
                    }
                    for (int row = first; row < r; row++)
                    {
                        long v = sg.Cols[ci][row];
                        if (v == MISSING) continue;
                        // rows out of time order can fall before the hour: skipped
                        long slotI = Z.DivFloor(times[row] - h, iv);
                        if (slotI < 0 || slotI >= slots) continue;
                        slotVals[slotI] = Convert(v, mp.FromScale, mp.Tgt);
                        any = true;
                    }
                }
            }
            if (exists)
            {
                st.Skipped++;
                h += 3600;
                continue;
            }
            if (!any)
            {
                h += 3600;
                continue;
            }
            st.Hours++;
            if (h + 3600 > now - cfg.Tiers.Raw.Retention)
            {
                var w = new Store.ChunkWriter(scratch, Store.Kind.Raw, h, (uint)iv, (uint)slots);
                foreach (var rs in raws) w.AddSeries(rs.Name, rs.Scale, new[] { rs.Vals });
                batch.Write(rawDir, chunk, w.Finish());
                st.RawChunks++;
            }
            foreach (var tier in cfg.Tiers.Rollups())
            {
                if (h + 3600 <= now - tier.Retention) continue;
                Store.RollupInto(scratch, cfg.DataDir, tier, h, (uint)iv, raws, batch);
            }
            if (batch.Count >= Store.Batch.Limit) batch.Flush();
            h += 3600;
        }
    }

    /// Buckets per segment and series past which the merge is refused as
    /// Corrupt (Zig would allocate them: 2^34 one-second buckets is 384 GB).
    const long MaxSpan = 1L << 22;

    public static void ImportBuckets(Config cfg, Codec.Scratch scratch, Table t, Store.Tier[] targets, long now, Stats st, Store.Batch batch)
    {
        var list = new List<Store.BucketSeries>();
        foreach (var sg in t.Segments)
        {
            int rows = sg.Rows();
            if (rows == 0) continue;
            var times = sg.Cols[0];
            // bucket width from the timestamps (60 or 900)
            long width = 0;
            for (int r = 1; r < rows; r++)
            {
                long d = times[r] - times[r - 1];
                if (d > 0 && (width == 0 || d < width)) width = d;
            }
            if (width <= 0) width = Z.Mod(times[0], 900) == 0 ? 900 : 60;
            // buckets wider than the 15m tier's chunk cannot be merged anywhere
            if (width > 7 * 86400) continue;
            long start = times[0];
            // rows out of time order: those before the first row are skipped,
            // and a segment whose last row is before its first has no span
            long spanI = Z.DivFloor(times[rows - 1] - start, width) + 1;
            if (spanI <= 0) continue;
            if (spanI > MaxSpan) throw new ZErr("Corrupt");
            int span = (int)spanI;
            long[]? nCol = null;
            for (int i = 0; i < sg.Specs.Length; i++) if (SpecName(sg.Specs[i]) == "n") nCol = sg.Cols[i];
            var m = MapSegment(sg);
            for (int ci = 0; ci < m.Length; ci++)
            {
                if (m[ci] is not Mapped mp) continue;
                // matching ~max column
                long[]? maxCol = null;
                string bas = SpecName(sg.Specs[ci]);
                for (int k = 0; k < sg.Specs.Length; k++)
                {
                    string nm = SpecName(sg.Specs[k]);
                    if (nm.Length == bas.Length + 4 && B.StartsWith(nm, bas) && B.EndsWith(nm, "~max")) maxCol = sg.Cols[k];
                }
                var n = new long[span];
                var avg = new long[span];
                var mx = new long[span];
                bool any = false;
                for (int r = 0; r < rows; r++)
                {
                    long v = sg.Cols[ci][r];
                    if (v == MISSING) continue;
                    long bI = Z.DivFloor(times[r] - start, width);
                    if (bI < 0 || bI >= span) continue;
                    long cnt = nCol != null ? (nCol[r] == MISSING ? 1 : nCol[r]) : 1;
                    n[bI] = Math.Max(cnt, 1);
                    avg[bI] = Convert(v, mp.FromScale, mp.Tgt);
                    long mv = maxCol != null ? (maxCol[r] == MISSING ? v : maxCol[r]) : v;
                    mx[bI] = Convert(mv, mp.FromScale, mp.Tgt);
                    any = true;
                }
                if (!any) continue;
                uint scale = mp.Tgt.Scale == 0 ? mp.FromScale : mp.Tgt.Scale;
                list.Add(new Store.BucketSeries { Name = mp.Tgt.Name, Scale = scale, Start = start, Interval = (uint)width, N = n, Min = avg, Avg = avg, Max = mx });
            }
        }
        foreach (var tier in targets)
        {
            // skip data past this tier's retention
            if (list.Count == 0) break;
            if (list[0].Start + 86400 <= now - tier.Retention) continue;
            if (Z.Mod((long)tier.Interval, (long)list[0].Interval) != 0) continue;
            Store.MergeBuckets(scratch, cfg.DataDir, tier, list, batch);
        }
        st.BucketsFiles++;
    }
}
