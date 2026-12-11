// Tests ported from sensors.zig.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Text;

namespace Vitals.Tests;

public static class SensorsTests
{
    [Test]
    public static void NPayloadRoundTrip()
    {
        var b = new Codec.Buf();
        b.Text("t=1800000000\nfuture=1\n\n");
        Sensors.WriteRow(b, "cpu", "k10temp Tctl", "C", 70.875, 95);
        Sensors.WriteRow(b, "fans", "nct6798 fan2\twith tab", "rpm", 1203, null);
        Sensors.WriteRow(b, "voltage", "in0", "V", null, null);
        Sensors.WriteText(b, "battery", "State", "charging");
        b.Text("gpu\tg0\tW\t-\nbad line\n");
        var rows = new Sensors.Entry[8];
        int n = Sensors.Parse(b.ToString(), rows);
        T.Eq(4, n);
        T.Eq("cpu", rows[0].Group);
        T.Eq("k10temp Tctl", rows[0].Label);
        T.Near(70.88, rows[0].Value!.Value, 0.001);
        T.Eq(95.0, rows[0].Max!.Value);
        T.Eq("nct6798 fan2 with tab", rows[1].Label);
        T.Eq(1203.0, rows[1].Value!.Value);
        T.True(rows[1].Max == null);
        T.Eq("charging", rows[2].Text);
        T.True(rows[2].Value == null);
        T.True(rows[3].Value == null);
        T.True(Sensors.GroupRank("cpu") < Sensors.GroupRank("fans") && Sensors.GroupRank("bogus") == Sensors.Groups.Length);
        // the value text itself, byte for byte
        T.True(b.ToString().Contains("cpu\tk10temp Tctl\tC\t70.88\t95.00\n", StringComparison.Ordinal), b.ToString());
    }

    [Test]
    public static void HwmonFileNamesAndChipGroups()
    {
        T.Eq(Sensors.Kind.Temp, Sensors.HwmonFile("temp3_input")!.Value.Kind);
        T.Eq(3u, Sensors.HwmonFile("temp3_input")!.Value.N);
        T.Eq(Sensors.Kind.Power, Sensors.HwmonFile("power1_average")!.Value.Kind);
        T.True(Sensors.HwmonFile("temp1_label") == null);
        T.True(Sensors.HwmonFile("fan1_average") == null);
        T.True(Sensors.HwmonFile("in_input") == null);
        T.True(Sensors.HwmonFile("uevent") == null);
        T.Eq("cpu", Sensors.ChipGroup("k10temp"));
        T.Eq("board", Sensors.ChipGroup("nct6798"));
        T.Eq("board", Sensors.ChipGroup("gigabyte_wmi"));
        T.Eq("drives", Sensors.ChipGroup("nvme"));
        T.Eq("gpu", Sensors.ChipGroup("amdgpu"));
        T.Eq("other", Sensors.ChipGroup("iwlwifi_1"));
        T.Eq("other", Sensors.ChipGroup("acpitz"));
        T.True(!Sensors.Plausible(Sensors.Kind.Temp, 0) && Sensors.Plausible(Sensors.Kind.Temp, 45) && !Sensors.Plausible(Sensors.Kind.Temp, -273));
    }

    static void FakeHwmon(string root)
    {
        string[][] files =
        {
            new[] { "hwmon0/name", "k10temp\n" }, new[] { "hwmon0/temp1_input", "70875\n" }, new[] { "hwmon0/temp1_label", "Tctl\n" },
            new[] { "hwmon0/temp3_input", "75250\n" }, new[] { "hwmon0/temp3_label", "Tccd1\n" }, new[] { "hwmon2/name", "nct6798\n" },
            new[] { "hwmon2/fan2_input", "1203\n" }, new[] { "hwmon2/fan2_max", "2400\n" }, new[] { "hwmon2/in0_input", "1218\n" },
            new[] { "hwmon2/temp1_input", "41000\n" }, new[] { "hwmon2/temp2_input", "-273000\n" }, new[] { "hwmon2/temp7_input", "52000\n" },
            new[] { "hwmon2/temp7_crit", "100000\n" }, new[] { "hwmon10/name", "amdgpu\n" }, new[] { "hwmon10/power1_input", "32000000\n" },
            new[] { "hwmon10/power1_average", "31000000\n" }, new[] { "hwmon10/in0_input", "949\n" }, new[] { "hwmon10/in0_label", "vddnb\n" },
        };
        foreach (var f in files)
        {
            string path = root + "/" + f[0];
            int slash = path.LastIndexOf('/');
            Sys.Mkdirp(path.Substring(0, slash));
            Sys.WriteAtomic(path.Substring(0, slash), path.Substring(slash + 1), B.ToBytes(f[1]));
        }
    }

    [Test]
    public static void HwmonTree()
    {
        string root = Store.TmpDir("hwmon");
        try
        {
            FakeHwmon(root);
            using var h = new Sensors.Hwmon { Root = root };
            h.RefreshAll(Sys.MonoNs());
            var b = new Codec.Buf();
            b.Text("\n");
            h.Write(b);
            var rows = new Sensors.Entry[32];
            int n = Sensors.Parse(b.ToString(), rows);
            T.Eq("k10temp Tctl", rows[0].Label);
            T.Eq("cpu", rows[0].Group);
            T.Eq("k10temp Tccd1", rows[1].Label);
            T.Eq("nct6798 temp1", rows[2].Label);
            T.Eq("board", rows[2].Group);
            T.Eq("nct6798 temp7", rows[3].Label);
            T.Eq(100.0, rows[3].Max!.Value);
            T.Eq("fans", rows[4].Group);
            T.Eq(2400.0, rows[4].Max!.Value);
            T.Eq("voltage", rows[5].Group);
            T.Near(1.218, rows[5].Value!.Value, 1e-9);
            T.Eq("amdgpu vddnb", rows[6].Label);
            T.Eq("gpu", rows[6].Group);
            T.Eq("amdgpu power1", rows[7].Label);
            T.Eq(32.0, rows[7].Value!.Value);
            T.Eq(8, n);
            T.Eq((double?)52, h.BoardMax());
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void BatteryUevent()
    {
        string text =
            "POWER_SUPPLY_NAME=BAT0\n" +
            "POWER_SUPPLY_TYPE=Battery\n" +
            "POWER_SUPPLY_STATUS=Discharging\n" +
            "POWER_SUPPLY_CYCLE_COUNT=412\n" +
            "POWER_SUPPLY_VOLTAGE_NOW=11800000\n" +
            "POWER_SUPPLY_POWER_NOW=9500000\n" +
            "POWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\n" +
            "POWER_SUPPLY_ENERGY_FULL=48450000\n" +
            "POWER_SUPPLY_ENERGY_NOW=19000000\n" +
            "POWER_SUPPLY_CAPACITY=39\n" +
            "POWER_SUPPLY_TEMP=312\n";
        var b = Sensors.ParseUevent(text);
        T.Eq("discharging", b.State);
        T.Eq(39.0, b.Pct!.Value);
        T.Eq(412.0, b.Cycles!.Value);
        T.Near(85, b.Health!.Value, 1e-9);
        T.Near(-9.5, b.Watts!.Value, 1e-9);
        T.Near(120, b.Minutes!.Value, 1e-6);
        T.Near(31.2, b.Temp!.Value, 1e-9);
        var c2 = Sensors.ParseUevent("POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\nPOWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n");
        T.Near(18, c2.Watts!.Value, 1e-9);
        T.Near(80, c2.Health!.Value, 1e-9);
        T.Near(60, c2.Minutes!.Value, 1e-6);
        T.True(Sensors.ParseUevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").Pct == null);
    }

    [Test]
    public static void SmcKeyGroups()
    {
        T.Eq("cpu", Sensors.SmcGroup("Tp01")!.Value.Group);
        T.Eq("E-core", Sensors.SmcGroup("Te05")!.Value.What);
        T.Eq("gpu", Sensors.SmcGroup("Tg0D")!.Value.Group);
        T.Eq("Palm rest", Sensors.SmcGroup("Ts0P")!.Value.What);
        T.Eq("System total", Sensors.SmcGroup("PSTR")!.Value.What);
        T.Eq("voltage", Sensors.SmcGroup("VD0R")!.Value.Group);
        T.True(Sensors.SmcGroup("F0Ac") == null && Sensors.SmcGroup("Tp0") == null);
    }

    [Test]
    public static void HugeValuesPrintDash()
    {
        var b = new Codec.Buf();
        Sensors.WriteRow(b, "x", "y", "", 1e300, null);
        T.Eq("x\ty\t\t-\n", b.ToString());
    }
}
