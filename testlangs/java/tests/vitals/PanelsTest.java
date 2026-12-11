package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** panels.zig tests. */
public final class PanelsTest {
    private PanelsTest() {}

    public static void testArgsTail() {
        eq("--x 1", Panels.argsTail("bun", "/opt/bin/bun --x 1"));
        eq("", Panels.argsTail("corespotlightd", "/System/Library/corespotlightd"));
        eq("claude --flag", Panels.argsTail("2.1.337", "claude --flag"));
        eq("node a.js", Panels.argsTail("MainThread", "/usr/bin/node a.js"));
        eq("-l", Panels.argsTail("identityservice", "/System/x/identityservicesd -l"));
        eq("--type=gpu", Panels.argsTail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"));
    }

    public static void testSortKeys() {
        Tui.Info info = new Tui.Info();
        info.set("host=x\nprocs=cpu,mem,disk,energy\n");
        Panels.State st = new Panels.State();
        check(st.onKey('m', info), "m");
        eq(Procs.Key.MEM, st.key);
        check(!st.onKey('n', info), "n");
        eq(Procs.Key.MEM, st.key);
        check(!st.onKey('x', info), "x");
        info.set("host=x\n");
        check(!st.onKey('c', info), "old daemon");
        check(!Panels.supportsProcs(info) && !Panels.supportsSensors(info), "unsupported");
    }

    public static void testAnswersParse() {
        Panels.State st = new Panels.State();
        st.onProcs(Sys.bytes("sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n"));
        st.onSensors(Sys.bytes("t=1\n\nfans\tFan 1\trpm\t1200\t5000\n"));
        eq(1, st.nrows);
        eq("init", st.rows[0].name);
        eq(4096.0, st.rows[0].mem);
        check(Double.isNaN(st.rows[0].rd), "rd null");
        eq(1, st.nents);
        eq(5000.0, st.ents.get(0).max);
    }
}
