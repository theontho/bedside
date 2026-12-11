package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import vitals.Term.Screen;

/** jobsview.zig tests. */
public final class JobsViewTest {
    private JobsViewTest() {}

    static boolean has(Screen sc, String needle) {
        for (int y = 0; y < sc.h; y++) {
            StringBuilder b = new StringBuilder();
            for (int x = 0; x < sc.w; x++) b.appendCodePoint(sc.ch[y * sc.w + x]);
            if (b.toString().contains(needle)) return true;
        }
        return false;
    }

    static void testUntrackedSaysSoUnknownSaysLoading() {
        Screen s = new Screen();
        s.resize(100, 6);
        JobsView.View v = new JobsView.View();
        v.have = true; // even an (empty) jobs answer must not read as "no jobs" on an untracked host
        s.clear();
        v.draw(s, "mac", true, false);
        check(has(s, "does not track agent-coord jobs (an older version)"), "older daemon");
        check(!has(s, "no agent-coord jobs running"), "not 'no jobs'");
        v.off = true;
        s.clear();
        v.draw(s, "mac", true, false);
        check(has(s, "job tracking is off on this host"), "off");
        v.off = false;
        s.clear();
        v.draw(s, "mac", true, null);
        check(has(s, "loading"), "loading");
        s.clear();
        v.draw(s, "gpu-box", true, true);
        check(has(s, "no agent-coord jobs running"), "no jobs");
        // no state.json: agent-coord is not installed (an answer without the key: found)
        v.onJobs("{\"live\":[],\"done\":[],\"agent_coord\":false}");
        s.clear();
        v.draw(s, "gpu-box", true, true);
        check(has(s, "agent-coord not found on this host"), "not found");
        check(!has(s, "no agent-coord jobs running"), "not 'no jobs'");
        v.onJobs("{\"live\":[],\"done\":[]}");
        s.clear();
        v.draw(s, "gpu-box", true, true);
        check(has(s, "no agent-coord jobs running"), "no jobs again");
        // " · jobs" follows the host name by columns, not bytes
        s.clear();
        v.draw(s, Sys.u("höst"), true, true);
        eq((int) ' ', s.ch[4]);
        eq(0xB7, s.ch[5]);
    }

    static void testHostileJobValues() {
        Screen s = new Screen();
        s.resize(140, 20);
        JobsView.View v = new JobsView.View();
        v.onJobs("{\"live\":[{\"label\":\"a\",\"wall\":1e300,\"res_cores\":2,\"spark\":[-1,-1e30,1e30,3],\"now\":{\"cpu\":1}}],\n"
                + " \"done\":[{\"label\":\"b\",\"end\":1e300,\"wall\":-1e300},{\"label\":\"c\",\"end\":-1e300,\"wall\":1e999}]}");
        eq(1, v.nLive());
        s.clear();
        v.draw(s, "h", true, true);
    }
}
