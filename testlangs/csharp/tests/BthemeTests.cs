// Tests of btheme.zig, ported.
using System;

namespace Vitals.Tests;

public static class BthemeTests
{
    [Test]
    public static void ThemeColoursHexGreyDecimal()
    {
        T.Eq((Term.Ink?)Term.Ink.Rgb(0x2d, 0x35, 0x3b), Btheme.ParseColor("#2d353b"));
        T.Eq((Term.Ink?)Term.Ink.Rgb(0x60, 0x60, 0x60), Btheme.ParseColor("#60"));
        T.Eq((Term.Ink?)Term.Ink.Rgb(10, 20, 30), Btheme.ParseColor("10 20 30"));
        T.True(Btheme.ParseColor("") == null);
        T.True(Btheme.ParseColor("10 20") == null);
        T.True(Btheme.ParseColor("10 20 30 40") == null);
        T.True(Btheme.ParseColor("10 20 256") == null);
    }

    [Test]
    public static void ThemeFileOverridesTheDefaultUnsetMidEndFollowBtop()
    {
        var t = Btheme.DefaultTheme;
        Btheme.ParseTheme(ref t, "# comment\ntheme[main_bg]=\"#2d353b\"\ntheme[cpu_box]=\"#d699b6\"\ntheme[cpu_start]=\"#83c092\"\ntheme[cpu_mid]=\"#7fbbb3\"\ntheme[cpu_end]=\"#d699b6\"\ntheme[temp_start]=\"#000000\"\ntheme[temp_mid]=\"\"\ntheme[temp_end]=\"#ffffff\"\ntheme[used_start]=\"#a7c080\"\ntheme[used_mid]=\"\"\ntheme[used_end]=\"\"");
        T.Eq(Term.Ink.Rgb(0x2d, 0x35, 0x3b), t.MainBg);
        T.Eq(Term.Ink.Rgb(0xd6, 0x99, 0xb6), t.CpuBox);
        T.Eq(Term.Ink.Rgb(0x7f, 0xbb, 0xb3), t.Cpu.M);
        T.Eq(Term.Ink.Rgb(0x80, 0x80, 0x80), t.Temp.M);
        T.Eq(t.Used.S, t.Used.E);
        T.Eq(Btheme.DefaultTheme.NetBox, t.NetBox);
        // the default is untouched (a value copy)
        T.Eq(Term.Ink.Rgb(0, 0, 0), Btheme.DefaultTheme.MainBg);
    }

    [Test]
    public static void BtopConfOptions()
    {
        var o = new Btheme.Opts();
        string? name = Btheme.ParseConf(ref o, "color_theme = \"current\"\ntheme_background = false\nrounded_corners = true\ncpu_single_graph = false\nshow_coretemp = false\nnet_sync = true\nupdate_ms = 1500");
        T.Eq("current", name);
        T.True(!o.Background && o.Rounded && !o.Coretemp && o.NetSync);
        T.Eq(1500u, o.UpdateMs);
    }
}
