// Tests of graph.zig, ported.
using System;

namespace Vitals.Tests;

public static class GraphTests
{
    [Test]
    public static void BrailleCells()
    {
        T.Eq(0x2800, Graph.Cell(0, 0, Graph.Dir.Up));
        T.Eq(0x28FF, Graph.Cell(4, 4, Graph.Dir.Up));
        T.Eq(0x28FF, Graph.Cell(4, 4, Graph.Dir.Down));
        T.Eq(0x2840, Graph.Cell(1, 0, Graph.Dir.Up));
        T.Eq(0x2880, Graph.Cell(0, 1, Graph.Dir.Up));
        T.Eq(0x28C0, Graph.Cell(1, 1, Graph.Dir.Up));
        T.Eq(0x2809, Graph.Cell(1, 1, Graph.Dir.Down));
        T.Eq(0x2847, Graph.Cell(4, 0, Graph.Dir.Up));
        T.Eq(0x28F4, Graph.Cell(2, 3, Graph.Dir.Up));
    }

    [Test]
    public static void LevelsAndScaling()
    {
        T.Eq(0, Graph.Level(null, 100, 2));
        T.Eq(0, Graph.Level(0, 100, 2));
        T.Eq(1, Graph.Level(0.1f, 100, 2));
        T.Eq(4, Graph.Level(50, 100, 2));
        T.Eq(8, Graph.Level(250, 100, 2));
        T.Eq(1.0, Graph.NiceTop(0));
        T.Eq(1.0, Graph.NiceTop(1));
        T.Eq(2000.0, Graph.NiceTop(1001));
        T.Eq(5e6, Graph.NiceTop(3.3e6));
        T.Eq(0.5, Graph.NiceTop(0.31));
        // Zig's pow: exact for small integral powers, as Math.Pow
        for (int e = -20; e <= 22; e++) T.Eq(Math.Pow(10, e), Graph.Pow(10, e), "10^" + e);
    }

    [Test]
    public static void GradientEndpointsAndQuantization()
    {
        var g0 = Graph.Gradient(0);
        var g1 = Graph.Gradient(1);
        T.True(g0.G8() > g0.R8());
        T.True(g1.R8() > g1.G8());
        T.True(Graph.Gradient(0.5).R8() > 0xc0 && Graph.Gradient(0.5).G8() >= 0xc0);
        T.Eq(Graph.Gradient(0.5), Graph.Gradient(0.5001));
        T.Eq(Term.Ink.Rgb(0x77, 0xca, 0x9b), Graph.Gradient(0));
        T.Eq(Term.Ink.Rgb(0xcb, 0xc0, 0x6c), Graph.Gradient(0.5));
        T.Eq(Graph.Gradient(0), Graph.Gradient(-3));
        T.Eq(Graph.Gradient(1), Graph.Gradient(7));
        // Zig's clamp lets NaN through as the upper bound (@min returns the non-NaN operand)
        T.Eq(Graph.Gradient(1), Graph.Gradient(double.NaN));
    }

    [Test]
    public static void GraphDrawsInsideItsBoxUpAndDown()
    {
        var s = new Term.Screen();
        s.Resize(10, 6);
        s.Clear();
        var vals = new float[] { 0, 25, 50, 100, float.NaN, 75 };
        Graph.Draw(s, 2, 1, 3, 2, new Graph.Slice(vals), new Graph.Opts());
        Graph.Draw(s, 2, 3, 3, 2, new Graph.Slice(vals), new Graph.Opts { Dir = Graph.Dir.Down, Color = Graph.ColorBy.Value });
        T.Eq(0, s.Clipped);
        T.Eq(Graph.Cell(0, 2, Graph.Dir.Up), s.Back[2 * 10 + 2].Ch);
        T.Eq((int)' ', s.Back[1 * 10 + 2].Ch);
        T.Eq(Graph.Cell(4, 4, Graph.Dir.Up), s.Back[2 * 10 + 3].Ch);
        T.Eq(Graph.Cell(0, 4, Graph.Dir.Up), s.Back[1 * 10 + 3].Ch);
        T.Eq(Graph.Cell(0, 2, Graph.Dir.Down), s.Back[3 * 10 + 2].Ch);
        T.Eq((int)' ', s.Back[0].Ch);
        T.Eq((int)' ', s.Back[1 * 10 + 5].Ch);
        Graph.Meter(s, 0, 5, 10, 40, new Graph.MeterOpts());
        T.Eq(0, s.Clipped);
        T.True(s.Back[5 * 10 + 3].St.Fg.Kind_ == Term.Ink.Kind.Rgb);
    }
}
