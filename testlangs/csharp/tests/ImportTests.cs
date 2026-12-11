// Tests of import.zig (and the xz decoder in Xz.cs).
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;

namespace Vitals.Tests;

public static class ImportTests
{
    static readonly byte[] X_crc32 = System.Convert.FromHexString("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a");
    static readonly byte[] X_crc64 = System.Convert.FromHexString("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a");
    static readonly byte[] X_sha = System.Convert.FromHexString("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a");
    static readonly byte[] X_none = System.Convert.FromHexString("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a");
    static readonly byte[] X_multi = System.Convert.FromHexString("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a");
    static readonly byte[] X_good = System.Convert.FromHexString("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a");

    static string S(byte[] b) => B.FromBytes(b);
    static string XzText(byte[] b) => S(Xz.Text(b));
    static bool Decodes(byte[] b)
    {
        try { Xz.Text(b); return true; } catch (ZErr) { return false; }
    }

    [Test]
    public static void ParseHostTelemetryArchiveAndCsvText()
    {
        string archive = "#ht1 host=gpu-box os=Linux interval=1\n#meta {\"if\":{\"eth0\":\"ether\"}}\n#cols t,cpu/10,mused\n#rows 3\n1796600000,1,1\n455,,5\n20000,0,-100\n";
        var t = Import.ParseTable(archive, true);
        T.Eq("gpu-box", t.Host);
        var sg = t.Segments[0];
        T.Eq(3, sg.Rows());
        T.Eq(1796600002L, sg.Cols[0][2]);
        T.Eq(Codec.MISSING, sg.Cols[1][1]);
        T.Eq(460L, sg.Cols[1][2]);
        T.Eq(19900L, sg.Cols[2][2]);
        string csv = "#ht1 host=gpu-box os=Linux interval=1\n#cols t,cpu/10,load1/100\n1796600000,455,120\n1796600001,,130\n1796600002,44";
        var c = Import.ParseTable(csv, false);
        T.Eq(2, c.Segments[0].Rows()); // torn last line dropped
        T.Eq(Codec.MISSING, c.Segments[0].Cols[1][1]);
    }

    [Test]
    public static void MetricNameMappingAndConversion()
    {
        var io = Import.MapName("st.iof")!;
        T.Eq("psi.io.f", io.Name);
        T.Eq(25L, Import.Convert(250, 1, io)); // 250 ms/s stalled = 25%
        var t = Import.MapName("t.cpu")!;
        T.Eq(73L, Import.Convert(731, 10, t));
        var u = Import.MapName("cbusy")!;
        T.Eq("ht.cbusy", u.Name);
        T.Eq(7L, Import.Convert(7, 1, u));
        T.True(Import.MapName("psi.cpu") == null);
        T.Eq("cpu.nice", Import.MapName("nic")!.Name);
        // regression: 9e18 in a cpu/1 column (scale 10) panicked @intFromFloat
        var cpu = Import.MapName("cpu")!;
        T.Eq(long.MaxValue, Import.Convert(9_000_000_000_000_000_000, 1, cpu));
        T.Eq(long.MinValue, Import.Convert(-9_000_000_000_000_000_000, 1, cpu));
        T.Eq(1u, Import.SpecScale("cpu/0"));
    }

    [Test]
    public static void ArchivesWithImpossibleTimestampsAreCorrupt()
    {
        T.Throws("Corrupt", () => Import.ParseTable("#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n", true));
        T.Throws("Corrupt", () => Import.ParseTable("#cols t,cpu/10\n#rows 2\n,1\n1,1\n", true));
        T.Throws("Corrupt", () => Import.ParseTable("#cols t,cpu/10\n9000000000000000000,5\n", false));
    }

    [Test]
    public static void ArchiveParseErrorsKeepZigNames()
    {
        // delta sums that overflow i64 are Corrupt, not a wrap
        T.Throws("Corrupt", () => Import.ParseTable("#cols t,cpu/10\n#rows 2\n9000000000000000000,1\n9000000000000000000,1\n", true));
        T.Throws("Overflow", () => Import.ParseTable("#cols t\n#rows 99999999999999999999999\n1\n", true));
        T.Throws("Overflow", () => Import.ParseTable("#cols t\n#rows -1\n1\n", true));
        T.Throws("InvalidCharacter", () => Import.ParseTable("#cols t\n#rows x\n1\n", true));
        T.Throws("InvalidCharacter", () => Import.ParseTable("#cols t\n#rows 1\n1x\n", true));
        T.Throws("Overflow", () => Import.ParseTable("#cols t\n#rows 1\n99999999999999999999\n", true));
        // more rows than the text could hold: Corrupt (Zig: OutOfMemory or Corrupt)
        T.Throws("Corrupt", () => Import.ParseTable("#cols t\n#rows 1000000\n1\n", true));
        T.Throws("Corrupt", () => Import.ParseTable("#cols t\n#rows 2\n1\n", true));
        T.Throws("Corrupt", () => Import.ParseTable("#cols t\n", true));
        // "-0" and "+5" parse as Zig's parseInt does; "1__2" too
        var t = Import.ParseTable("#cols t\n#rows 3\n+5,-0,1__2\n", true);
        T.Eq(17L, t.Segments[0].Cols[0][2]);
    }

    [Test]
    public static void RowsOutOfTimeOrderAreSkippedNotAPanic()
    {
        string root = Store.TmpDir("import");
        try
        {
            var cfg = new Config { DataDir = root };
            var scratch = new Codec.Scratch();
            var st = new Import.Stats();
            using var batch = new Store.Batch(root);
            long bas = 1_796_594_400; // an hour boundary
            var raw = Import.ParseTable($"#cols t,cpu/10\n{bas + 3700},5\n{bas + 100},6\n{bas + 7300},7\n", false);
            Import.ImportRaw(cfg, scratch, raw, bas + 30 * 86400, st, batch);
            T.Eq(2L, st.Hours);
            var m1 = Import.ParseTable($"#cols t,cpu/10\n{bas + 1000},5\n{bas + 100},6\n", false);
            Import.ImportBuckets(cfg, scratch, m1, new[] { cfg.Tiers.M1, cfg.Tiers.M15 }, bas + 86400, st, batch);
            var m1b = Import.ParseTable($"#cols t,cpu/10\n{bas + 120},5\n{bas + 60},6\n{bas + 240},7\n", false);
            Import.ImportBuckets(cfg, scratch, m1b, new[] { cfg.Tiers.M1, cfg.Tiers.M15 }, bas + 86400, st, batch);
            batch.Flush();
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void AbsurdTimeRangesJumpEmptyHoursAndCountSkips()
    {
        // rows in 1970 and 2500: Zig walks 4.7 million hours; the jump must
        // give the same hours and skip counts
        string root = Store.TmpDir("import-jump");
        try
        {
            var cfg = new Config { DataDir = root };
            var scratch = new Codec.Scratch();
            using var batch = new Store.Batch(root);
            long now = 1_796_600_000;
            long h1 = 1_796_000_400 - 1_796_000_400 % 3600;
            // existing raw chunks at two hours in the empty stretch
            Sys.Mkdirp(root + "/raw");
            File.WriteAllBytes(root + "/raw/" + Z.D(h1) + ".vch", new byte[] { 1 });
            File.WriteAllBytes(root + "/raw/" + Z.D(h1 + 7200) + ".vch", new byte[] { 1 });
            File.WriteAllBytes(root + "/raw/0" + Z.D(h1 + 3600) + ".vch", new byte[] { 1 }); // not an exact name
            var st = new Import.Stats();
            var t = Import.ParseTable($"#cols t,cpu/10\n10,5\n{(1L << 34) - 1},6\n", false);
            Import.ImportRaw(cfg, scratch, t, now, st, batch);
            T.Eq(1L, st.Hours); // the 1970 hour; 2514 is in the future
            T.Eq(2L, st.Skipped);
            batch.Flush();
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void HugeBucketSpansAreCorrupt()
    {
        string root = Store.TmpDir("import-span");
        try
        {
            var cfg = new Config { DataDir = root };
            using var batch = new Store.Batch(root);
            var t = Import.ParseTable($"#cols t,cpu/10\n0,5\n1,6\n{(1L << 34) - 1},7\n", false);
            T.Throws("Corrupt", () => Import.ImportBuckets(cfg, new Codec.Scratch(), t, new[] { cfg.Tiers.M1 }, 1_796_600_000, new Import.Stats(), batch));
        }
        finally { Store.RmTree(root); }
    }

    static byte[] Concat(byte[] a, byte[] b)
    {
        var r = new byte[a.Length + b.Length];
        a.CopyTo(r, 0);
        b.CopyTo(r, a.Length);
        return r;
    }

    [Test]
    public static void XzBlockChecksIndexAndFooterAreVerifiedAnyCutIsAnError()
    {
        const string text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n";
        var all = new[] { X_crc32, X_crc64, X_sha, X_none, X_multi };
        foreach (var x in all)
        {
            T.Eq(text, XzText(x));
            // trailing bytes after the footer are ignored, as std does
            T.Eq(text, XzText(Concat(x, B.ToBytes("\0\0\0\0junk"))));
            for (int n = 0; n < x.Length; n++)
                T.False(Decodes(x.AsSpan(0, n).ToArray()), $"cut at {n} of {x.Length} decoded");
        }
        // std accepted the single-block CRC32 archive cut in its check field
        var cut = X_crc32.AsSpan(0, 12 + 12 + 3 + 52 + 1 + 2).ToArray();
        T.Throws("ReadFailed", () => Xz.Text(cut));
        // a data byte changed ("1,2" -> "1,3"): the check rejects it
        foreach (var x in new[] { X_crc32, X_crc64, X_sha, X_multi })
        {
            var bad = (byte[])x.Clone();
            int at = B.LastIndexOf(S(bad), "1,2\n");
            bad[at + 2] = (byte)'3';
            T.Throws("ReadFailed", () => Xz.Text(bad));
        }
        for (int xi = 0; xi < all.Length; xi++)
        {
            var x = all[xi];
            for (int i = 12; i < x.Length; i++)
            {
                // a flipped bit anywhere after the stream header is caught (a
                // block with check none relies on the index's sizes and CRC)
                var bad = (byte[])x.Clone();
                bad[i] ^= 0x10;
                string? got = null;
                try { got = XzText(bad); } catch (ZErr) { }
                if (got != null && got != text && xi != 3) throw new TestFailure($"flip at {i} decoded wrong text");
            }
        }
        // the stream header keeps std's error names
        T.Throws("NotXzStream", () => Xz.Text(B.ToBytes("not xz at all")));
        T.Throws("EndOfStream", () => Xz.Text(X_crc32.AsSpan(0, 8).ToArray()));
        var hb = (byte[])X_crc32.Clone();
        hb[7] = 4;
        T.Throws("WrongChecksum", () => Xz.Text(hb));
    }

    [Test]
    public static void XzAnLzmaChunkWhoseRangeCoderDoesNotEndAtCode0IsCorrupt()
    {
        const string text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n";
        T.Eq(text, XzText(X_good));
        // the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
        var bad = (byte[])X_good.Clone();
        bad[84] ^= 0x01;
        T.Throws("ReadFailed", () => Xz.Text(bad));
        // python rejects every one of the 440 single-bit flips of the LZMA data
        for (int i = 30; i < 85; i++)
            for (int bit = 0; bit < 8; bit++)
            {
                var y = (byte[])X_good.Clone();
                y[i] ^= (byte)(1 << bit);
                T.False(Decodes(y), $"flip {i}.{bit} decoded");
            }
    }

    [Test]
    public static void CsvRowsAllKept()
    {
        foreach (int rows in new[] { 500, 1000, 2000 })
        {
            var sb = new System.Text.StringBuilder("#ht1 host=t\n#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10\n");
            for (int i = 0; i < rows; i++) sb.Append($"{1796600000 + i},{i % 1000},{i % 300},{i},{i * 2},{400 + i % 90}\n");
            var t = Import.ParseTable(sb.ToString(), false);
            T.Eq(rows, t.Segments[0].Rows());
            T.Eq(1796600000L + rows - 1, t.Segments[0].Cols[0][rows - 1]);
            T.Eq((long)(rows - 1), t.Segments[0].Cols[3][rows - 1]);
        }
    }

    static byte[]? RunXz(byte[] input, params string[] args)
    {
        string? xz = null;
        foreach (var d in new[] { "/opt/homebrew/bin/xz", "/usr/local/bin/xz", "/usr/bin/xz", "/bin/xz" })
            if (File.Exists(d)) { xz = d; break; }
        if (xz == null) return null;
        var psi = new ProcessStartInfo(xz) { RedirectStandardInput = true, RedirectStandardOutput = true, UseShellExecute = false };
        foreach (var a in args) psi.ArgumentList.Add(a);
        using var p = Process.Start(psi)!;
        var ms = new MemoryStream();
        var copy = p.StandardOutput.BaseStream.CopyToAsync(ms);
        p.StandardInput.BaseStream.Write(input);
        p.StandardInput.Close();
        copy.Wait();
        p.WaitForExit();
        return ms.ToArray();
    }

    [Test]
    public static void XzRoundTripsAgainstTheXzTool()
    {
        var rnd = new Random(7);
        var inputs = new List<byte[]> { Array.Empty<byte>(), B.ToBytes("x") };
        var sb = new System.Text.StringBuilder();
        for (int i = 0; i < 20000; i++) sb.Append($"{1796600000 + i},{rnd.Next(1000)},{i % 37}\n");
        inputs.Add(B.ToBytes(sb.ToString()));
        var noise = new byte[70000];
        rnd.NextBytes(noise);
        inputs.Add(noise);
        int n = 0;
        foreach (var input in inputs)
            foreach (var preset in new[] { "-0", "-1", "-6", "-9e" })
                foreach (var check in new[] { "none", "crc32", "crc64", "sha256" })
                    foreach (var extra in new[] { "", "--block-size=4096" , "--lzma2=preset=6,lc=4,lp=0,pb=0", "--lzma2=preset=1,lc=0,lp=2,pb=4" })
                    {
                        var args = new List<string> { "-c", preset, "--check=" + check };
                        if (extra.Length > 0) args.Add(extra);
                        var z = RunXz(input, args.ToArray());
                        if (z == null) return; // no xz tool
                        T.SeqEq(input, Xz.Text(z), $"xz {string.Join(' ', args)} of {input.Length} bytes");
                        n++;
                    }
        T.True(n > 0);
    }
}
