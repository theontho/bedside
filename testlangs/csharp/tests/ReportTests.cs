// Tests of report.zig.
using System;
using System.Collections.Generic;

namespace Vitals.Tests;

public static class ReportTests
{
    [Test]
    public static void RemoteInterval()
    {
        T.Eq(1u, Report.RemoteInterval(null));
        T.Eq(1u, Report.RemoteInterval(0));
        T.Eq(1u, Report.RemoteInterval(-5));
        T.Eq(1u, Report.RemoteInterval(double.NaN));
        T.Eq(86400u, Report.RemoteInterval(1e30));
        T.Eq(86400u, Report.RemoteInterval(double.PositiveInfinity));
        T.Eq(2u, Report.RemoteInterval(2));
    }

    [Test]
    public static void DurSaturatesRemoteValues()
    {
        T.Eq("1m05s", Report.Dur(32, 65));
        T.Eq("0m00s", Report.Dur(32, -1e300));
        T.Eq("0m00s", Report.Dur(32, double.NaN));
        T.Eq("106751991167300d15h", Report.Dur(32, 1e300));
        T.Eq("106751991167300d15h", Report.Dur(32, double.PositiveInfinity));
        // the jobs table formats into 16 bytes: too long is "?"
        T.Eq("?", Report.Dur(16, 1e300));
    }

    [Test]
    public static void PickStep()
    {
        T.Eq(365u * 86400, Report.PickStep(1, long.MaxValue, 50_000));
        T.Eq(1u, Report.PickStep(1, 3600, 50_000));
        T.Eq(13u, Report.PickStep(1, 7 * 86400, 50_000));
        T.Eq(120u, Report.PickStep(1, 60 * 86400, 50_000));
        T.Eq(4u, Report.PickStep(2, 3 * 86400, 100_000));
    }

    [Test]
    public static void FileModeQueriesRefuseAHugeSinceLikeTheDaemon()
    {
        string root = Store.TmpDir("report");
        try
        {
            var cfg = new Config { DataDir = root };
            using var src = new Report.Source(cfg);
            long now = Sys.Now();
            long startRaw = now - 999999999999L * 86400;
            uint step = Report.PickStep(1, now - startRaw, 200_000);
            T.Throws("BadRange", () => src.Query(new[] { "cpu" }, startRaw - Z.Mod(startRaw, step), now, step));
            // an ordinary range still reads the (empty) files
            var f = src.Query(new[] { "cpu" }, now - 3600, now, 60);
            T.Eq(60u, f.Nb);
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void JobsReplyThatIsNotAJsonObjectIsCorrupt()
    {
        foreach (var text in new[] { "[1,2]", "3", "\"x\"", "null", "{", "" })
            T.Throws("Corrupt", () => Report.JobRows(text, null));
        var rows = Report.JobRows("{\"live\":[],\"done\":[{\"lease\":\"L1\",\"label\":\"b\",\"wall\":10,\"e_wh\":2},3,[]]}", null);
        T.Eq(1, rows.Count);
        T.Eq("b", rows[0].Key);
        Report.JobRows("{\"live\":5,\"done\":{}}", "label");
    }

    [Test]
    public static void JsonIsStrictLikeStdJson()
    {
        // duplicate keys, trailing data, bad UTF-8, lone surrogates, leading zeros
        foreach (var text in new[] { "{\"a\":1,\"a\":2}", "{} x", "{\"a\":\"\xff\"}", "{\"a\":\"\\udc00\"}", "{\"a\":01}", "{\"a\":1.}", "{\"a\":\"\x01\"}", "{\"a\":\"\xc0\x80\"}" })
            T.Throws("Corrupt", () => Report.JobRows(text, null));
        var rows = Report.JobRows(" {\"done\":[{\"lease\":\"L\",\"label\":\"\\u00e9\\ud83d\\ude00\",\"e_wh\":1e999,\"wall\":-0}]} \n", null);
        T.Eq(B.U("é😀"), rows[0].Key);
        T.Eq(double.PositiveInfinity, rows[0].Wh);
        // keys group by the decoded string
        rows = Report.JobRows("{\"done\":[{\"label\":\"a\",\"e_wh\":1},{\"label\":\"\\u0061\",\"e_wh\":2},{\"label\":\"b\",\"e_wh\":5}]}", "label");
        T.Eq(2, rows.Count);
        T.Eq(3.0, rows[0].Wh);
    }
}
