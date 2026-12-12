package vitals;

import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import java.util.List;

/**
 * Minimal test runner (no JUnit: JDK only). Runs every static no-argument
 * method whose name starts with "test" in the classes listed in CLASSES.
 * Arguments filter by "Class" or "Class.method" substring.
 */
public final class TestMain {
    static final String[] CLASSES = {
        "vitals.ZigFmtTest", "vitals.CodecTest", "vitals.StoreTest", "vitals.SysTest", "vitals.EnergyTest", "vitals.SeriesTest",
    };

    static int checks = 0;

    public static void check(boolean ok, String what) {
        checks++;
        if (!ok) throw new AssertionError(what);
    }

    public static void eq(Object want, Object got) {
        checks++;
        if (want == null ? got != null : !want.equals(got)) throw new AssertionError("want <" + want + "> got <" + got + ">");
    }

    public static void main(String[] args) throws Exception {
        List<String> classes = new ArrayList<>(List.of(CLASSES));
        String extra = System.getProperty("vitals.tests");
        if (extra != null) for (String c : extra.split(",")) if (!c.isBlank()) classes.add(c);
        for (String c : new String[] {"vitals.ConfigTest", "vitals.DbTest", "vitals.ProtoTest", "vitals.DaemonTest",
                "vitals.ReportTest", "vitals.XzTest", "vitals.ImportTest", "vitals.MacosTest", "vitals.LinuxTest",
                "vitals.WindowsTest", "vitals.ProcsTest", "vitals.SensorsTest", "vitals.JobsTest", "vitals.FsTest", "vitals.ParseTest",
                "vitals.TuiTest", "vitals.BtopTest", "vitals.FleetTest", "vitals.TermTest", "vitals.GraphTest",
                "vitals.HostileTest", "vitals.PanelsTest", "vitals.JobsViewTest", "vitals.MainTest"}) {
            if (!classes.contains(c)) classes.add(c);
        }
        int pass = 0, fail = 0, skipped = 0;
        for (String cn : classes) {
            Class<?> k;
            try {
                k = Class.forName(cn);
            } catch (ClassNotFoundException e) {
                skipped++;
                continue;
            }
            for (Method m : k.getDeclaredMethods()) {
                if (!m.getName().startsWith("test") || m.getParameterCount() != 0 || !Modifier.isStatic(m.getModifiers())) continue;
                String id = k.getSimpleName() + "." + m.getName();
                boolean want = args.length == 0;
                for (String a : args) if (id.contains(a)) want = true;
                if (!want) continue;
                m.setAccessible(true);
                try {
                    m.invoke(null);
                    pass++;
                } catch (java.lang.reflect.InvocationTargetException e) {
                    fail++;
                    System.out.println("FAIL " + id + ": " + e.getCause());
                    e.getCause().printStackTrace(System.out);
                }
            }
        }
        System.out.println(pass + " tests passed, " + fail + " failed (" + checks + " checks)");
        System.exit(fail == 0 ? 0 : 1);
    }
}
