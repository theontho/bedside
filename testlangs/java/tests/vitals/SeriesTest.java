package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import vitals.Series.Unit;

/** series.zig tests. */
final class SeriesTest {
    private SeriesTest() {}

    static void testRegistryAndUnits() {
        Series.Registry r = new Series.Registry();
        int a = r.add("cpu", 10);
        int b = r.addFmt(1, "c." + 3);
        eq(a, r.add("cpu", 10));
        check(a != b, "distinct ids");
        eq(Unit.PCT, Series.unitOf("c.3"));
        eq(Unit.WATTS, Series.unitOf("p.pkg"));
        eq(Unit.WATTS, Series.unitOf("batt.w"));
        eq(Unit.RPM, Series.unitOf("fan.0"));
        eq(Unit.CELSIUS, Series.unitOf("t.board"));
        eq(Unit.KIBPS, Series.unitOf("n.eth0.rx"));
        eq(Unit.MIB, Series.unitOf("n.eth0.rxtot"));
        eq(Unit.MHZ, Series.unitOf("cpu.mhz"));
        eq(Unit.CELSIUS, Series.unitOf("t.c.3"));
        eq(Unit.MIB, Series.unitOf("g0.mem"));
        eq(Unit.WATTS, Series.unitOf("g0.pw"));
    }
}
