package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.util.List;
import java.util.Map;
import java.util.function.Function;

/** energy.zig tests. */
final class EnergyTest {
    private EnergyTest() {}

    static Function<String, Double> look(Map<String, Double> m) {
        return m::get;
    }

    static void testWallRules() {
        List<String> names = List.of("p.pkg", "g0.pw", "g0.pl", "cpu");
        Energy.Wall a = Energy.wall(look(Map.of("p.pkg", 70.0, "g0.pw", 200.0)), names, new Energy.Params(30, 0.75));
        check(a != null, "estimate");
        check(Math.abs(400 - a.w()) <= 1e-9, "w = " + a.w());
        eq(Energy.Method.ESTIMATE, a.method());
        Energy.Wall b = Energy.wall(look(Map.of("p.sys", 20.0, "p.cpu", 5.0)), names, Energy.Params.defaults());
        eq(Energy.Method.SYSTEM, b.method());
        check(Energy.wall(look(Map.of()), names, Energy.Params.defaults()) == null, "no inputs");
        check(!Energy.isGpuPower("g0.pl") && Energy.isGpuPower("a1.pw"), "isGpuPower");
    }
}
