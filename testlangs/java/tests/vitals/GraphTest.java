package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import vitals.Term.Screen;

/** graph.zig tests. */
public final class GraphTest {
    private GraphTest() {}

    public static void testBrailleCells() {
        eq(0x2800, Graph.cell(0, 0, Graph.UP));
        eq(0x28FF, Graph.cell(4, 4, Graph.UP));
        eq(0x28FF, Graph.cell(4, 4, Graph.DOWN));
        eq(0x2840, Graph.cell(1, 0, Graph.UP));
        eq(0x2880, Graph.cell(0, 1, Graph.UP));
        eq(0x28C0, Graph.cell(1, 1, Graph.UP));
        eq(0x2809, Graph.cell(1, 1, Graph.DOWN));
        eq(0x2847, Graph.cell(4, 0, Graph.UP));
        eq(0x28F4, Graph.cell(2, 3, Graph.UP));
    }

    public static void testLevels() {
        eq(0L, Graph.level(Float.NaN, 100, 2));
        eq(0L, Graph.level(0, 100, 2));
        eq(1L, Graph.level(0.1f, 100, 2));
        eq(4L, Graph.level(50, 100, 2));
        eq(8L, Graph.level(250, 100, 2));
        eq(1.0, Graph.niceTop(0));
        eq(1.0, Graph.niceTop(1));
        eq(2000.0, Graph.niceTop(1001));
        eq(5e6, Graph.niceTop(3.3e6));
        eq(0.5, Graph.niceTop(0.31));
    }

    public static void testGradient() {
        int g0 = Graph.gradient(0), g1 = Graph.gradient(1);
        check(Term.g8(g0) > Term.r8(g0), "green");
        check(Term.r8(g1) > Term.g8(g1), "red");
        eq(Graph.gradient(0.5), Graph.gradient(0.5001));
        eq(Term.rgb(0x77, 0xca, 0x9b), g0);
        eq(Term.rgb(0xcb, 0xc0, 0x6c), Graph.gradient(0.5));
        eq(g0, Graph.gradient(-3));
        eq(g1, Graph.gradient(7));
    }

    public static void testDrawInsideBox() {
        Screen s = new Screen();
        s.resize(10, 6);
        s.clear();
        float[] vals = {0, 25, 50, 100, Float.NaN, 75};
        Graph.draw(s, 2, 1, 3, 2, new Graph.Slice(vals), new Graph.Opts());
        Graph.draw(s, 2, 3, 3, 2, new Graph.Slice(vals), new Graph.Opts().dir(Graph.DOWN).color(Graph.BY_VALUE));
        eq(0L, s.clipped);
        eq(Graph.cell(0, 2, Graph.UP), s.ch[2 * 10 + 2]);
        eq((int) ' ', s.ch[10 + 2]);
        eq(Graph.cell(4, 4, Graph.UP), s.ch[2 * 10 + 3]);
        eq(Graph.cell(0, 4, Graph.UP), s.ch[10 + 3]);
        eq(Graph.cell(0, 2, Graph.DOWN), s.ch[3 * 10 + 2]);
        eq((int) ' ', s.ch[0]);
        eq((int) ' ', s.ch[10 + 5]);
        Graph.meter(s, 0, 5, 10, 40, new Graph.MeterOpts());
        eq(0L, s.clipped);
        eq(Term.K_RGB, Term.kind(Term.fgOf(s.st[5 * 10 + 3])));
    }
}
