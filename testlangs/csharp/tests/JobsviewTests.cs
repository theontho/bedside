// Tests of jobsview.zig.
using System;
using System.Text;

namespace Vitals.Tests;

public static class JobsviewTests
{
    static bool Has(Term.Screen sc, string needle)
    {
        for (int y = 0; y < sc.H; y++)
        {
            var sb = new StringBuilder();
            for (int x = 0; x < sc.W; x++) sb.Append(Term.CpStr(sc.Back[y * sc.W + x].Ch));
            if (B.IndexOf(sb.ToString(), needle) >= 0) return true;
        }
        return false;
    }

    [Test]
    public static void UntrackedHostSaysSoInsteadOfNoJobsUnknownHostSaysLoading()
    {
        var s = new Term.Screen();
        s.Resize(100, 6);
        var v = new Jobsview.View { Have = true }; // even an (empty) jobs answer must not read as "no jobs" on an untracked host
        s.Clear();
        v.Draw(s, "mac", true, false);
        T.True(Has(s, "does not track agent-coord jobs (an older version)"));
        T.False(Has(s, "no agent-coord jobs running"));
        v.Off = true;
        s.Clear();
        v.Draw(s, "mac", true, false);
        T.True(Has(s, "job tracking is off on this host"));
        v.Off = false;
        s.Clear();
        v.Draw(s, "mac", true, null);
        T.True(Has(s, "loading"));
        s.Clear();
        v.Draw(s, "gpu-box", true, true);
        T.True(Has(s, "no agent-coord jobs running"));
        // no state.json: agent-coord is not installed (an answer without the key: found)
        v.OnJobs("{\"live\":[],\"done\":[],\"agent_coord\":false}");
        s.Clear();
        v.Draw(s, "gpu-box", true, true);
        T.True(Has(s, "agent-coord not found on this host"));
        T.False(Has(s, "no agent-coord jobs running"));
        v.OnJobs("{\"live\":[],\"done\":[]}");
        s.Clear();
        v.Draw(s, "gpu-box", true, true);
        T.True(Has(s, "no agent-coord jobs running"));
        // " · jobs" follows the host name by columns, not bytes
        s.Clear();
        v.Draw(s, B.U("h\u00f6st"), true, true);
        T.Eq((int)' ', s.Back[4].Ch);
        T.Eq(0xB7, s.Back[5].Ch);
    }

    [Test]
    public static void HostileJobValuesDrawWithoutPanicking()
    {
        var s = new Term.Screen();
        s.Resize(140, 20);
        var v = new Jobsview.View();
        v.OnJobs("{\"live\":[{\"label\":\"a\",\"wall\":1e300,\"res_cores\":2,\"spark\":[-1,-1e30,1e30,3],\"now\":{\"cpu\":1}}],\n" +
            " \"done\":[{\"label\":\"b\",\"end\":1e300,\"wall\":-1e300},{\"label\":\"c\",\"end\":-1e300,\"wall\":1e999}]}");
        T.Eq(1, v.NLive);
        s.Clear();
        v.Draw(s, "h", true, true);
    }

    [Test]
    public static void JsonFollowsZigStdJson()
    {
        var v = new Jobsview.View();
        // a duplicate key fails the whole answer (the previous one stays)
        v.OnJobs("{\"live\":[{\"label\":\"a\"}],\"done\":[]}");
        T.Eq(1, v.NLive);
        v.OnJobs("{\"live\":[],\"live\":[]}");
        T.Eq(1, v.NLive);
        // trailing garbage, invalid UTF-8, lone surrogates: rejected
        v.OnJobs("{\"live\":[]} x");
        T.Eq(1, v.NLive);
        v.OnJobs("{\"live\":[],\"done\":[{\"label\":\"\xff\"}]}");
        T.Eq(1, v.NLive);
        v.OnJobs("{\"live\":[],\"done\":[{\"label\":\"\\udc00\"}]}");
        T.Eq(1, v.NLive);
        // deep nesting does not overflow the stack
        v.OnJobs("{\"live\":[],\"x\":" + new string('[', 200000) + new string(']', 200000) + "}");
        T.Eq(0, v.NLive);
        // escapes, a surrogate pair, big integers as floats; at most 48 rows
        var sb = new StringBuilder("{\"live\":[");
        for (int i = 0; i < 60; i++) sb.Append(i > 0 ? "," : "").Append("{\"label\":\"x\\u00e9\\ud83d\\ude00\",\"wall\":99999999999999999999,\"now\":{\"w\":" + i + "}}");
        sb.Append("]}");
        v.OnJobs(sb.ToString());
        T.Eq(48, v.NLive);
        var s = new Term.Screen();
        s.Resize(120, 8);
        s.Clear();
        v.Draw(s, "h", true, true);
        T.True(Has(s, B.U("x\u00e9\U0001F600")));
    }
}
