package vitals;

import java.util.List;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** Port of sensors.zig's tests. */
public final class SensorsTest {
    static void testNPayloadRoundTrip() {
        Codec.Buf b = new Codec.Buf();
        String head = "t=1800000000\nfuture=1\n\n";
        b.str8(head);
        Sensors.writeRow(b, "cpu", "k10temp Tctl", "C", 70.875, 95);
        Sensors.writeRow(b, "fans", "nct6798 fan2\twith tab", "rpm", 1203, Double.NaN);
        Sensors.writeRow(b, "voltage", "in0", "V", Double.NaN, Double.NaN);
        Sensors.writeText(b, "battery", "State", "charging");
        b.str8("gpu\tg0\tW\t-\nbad line\n");
        List<Sensors.Entry> rows = Sensors.parse(b.string(), 8);
        eq(4, rows.size());
        eq("cpu", rows.get(0).group);
        eq("k10temp Tctl", rows.get(0).label);
        check(Math.abs(rows.get(0).value - 70.88) < 0.001, "70.88");
        eq(95.0, rows.get(0).max);
        eq("nct6798 fan2 with tab", rows.get(1).label);
        eq(1203.0, rows.get(1).value);
        check(Double.isNaN(rows.get(1).max), "no max");
        eq("charging", rows.get(2).text);
        check(Double.isNaN(rows.get(2).value) && Double.isNaN(rows.get(3).value), "text rows");
        check(Sensors.groupRank("cpu") < Sensors.groupRank("fans") && Sensors.groupRank("bogus") == Sensors.GROUPS.length, "rank");
        String body = b.string();
        eq("cpu\tk10temp Tctl\tC\t70.88\t95.00\nfans\tnct6798 fan2 with tab\trpm\t1203\nbattery\tState\t\tcharging\n",
                body.substring(head.length(), body.indexOf("gpu\t")));
    }

    static void testHwmonFileNamesAndGroups() {
        eq((long) Sensors.TEMP, Sensors.hwmonFile("temp3_input")[0]);
        eq(3L, Sensors.hwmonFile("temp3_input")[1]);
        eq((long) Sensors.POWER, Sensors.hwmonFile("power1_average")[0]);
        check(Sensors.hwmonFile("temp1_label") == null && Sensors.hwmonFile("fan1_average") == null
                && Sensors.hwmonFile("in_input") == null && Sensors.hwmonFile("uevent") == null, "rejects");
        eq("cpu", Sensors.chipGroup("k10temp"));
        eq("board", Sensors.chipGroup("nct6798"));
        eq("board", Sensors.chipGroup("gigabyte_wmi"));
        eq("drives", Sensors.chipGroup("nvme"));
        eq("gpu", Sensors.chipGroup("amdgpu"));
        eq("other", Sensors.chipGroup("iwlwifi_1"));
        eq("other", Sensors.chipGroup("acpitz"));
        check(!Sensors.plausible(Sensors.TEMP, 0) && Sensors.plausible(Sensors.TEMP, 45) && !Sensors.plausible(Sensors.TEMP, -273), "plausible");
    }

    static void testHwmonTree() {
        String root = ParseTest.tmpRoot("hwmon");
        String[][] files = {
            {"hwmon0/name", "k10temp\n"}, {"hwmon0/temp1_input", "70875\n"}, {"hwmon0/temp1_label", "Tctl\n"},
            {"hwmon0/temp3_input", "75250\n"}, {"hwmon0/temp3_label", "Tccd1\n"}, {"hwmon2/name", "nct6798\n"},
            {"hwmon2/fan2_input", "1203\n"}, {"hwmon2/fan2_max", "2400\n"}, {"hwmon2/in0_input", "1218\n"},
            {"hwmon2/temp1_input", "41000\n"}, {"hwmon2/temp2_input", "-273000\n"}, {"hwmon2/temp7_input", "52000\n"},
            {"hwmon2/temp7_crit", "100000\n"}, {"hwmon10/name", "amdgpu\n"}, {"hwmon10/power1_input", "32000000\n"},
            {"hwmon10/power1_average", "31000000\n"}, {"hwmon10/in0_input", "949\n"}, {"hwmon10/in0_label", "vddnb\n"},
        };
        for (String[] f : files) {
            String path = root + "/" + f[0];
            String dir = path.substring(0, path.lastIndexOf('/'));
            Sys.mkdirp(dir);
            Sys.writeAtomic(dir, path.substring(dir.length() + 1), Sys.bytes(f[1]), f[1].length());
        }
        Sensors.Hwmon h = new Sensors.Hwmon();
        try {
            h.root = root;
            h.refreshAll(Sys.monoNs());
            Codec.Buf b = new Codec.Buf();
            b.str8("\n");
            h.write(b);
            List<Sensors.Entry> rows = Sensors.parse(b.string(), 32);
            eq("k10temp Tctl", rows.get(0).label);
            eq("cpu", rows.get(0).group);
            eq("k10temp Tccd1", rows.get(1).label);
            eq("nct6798 temp1", rows.get(2).label);
            eq("board", rows.get(2).group);
            eq("nct6798 temp7", rows.get(3).label);
            eq(100.0, rows.get(3).max);
            eq("fans", rows.get(4).group);
            eq(2400.0, rows.get(4).max);
            eq("voltage", rows.get(5).group);
            check(Math.abs(rows.get(5).value - 1.218) < 1e-9, "1.218");
            eq("amdgpu vddnb", rows.get(6).label);
            eq("gpu", rows.get(6).group);
            eq("amdgpu power1", rows.get(7).label);
            eq(32.0, rows.get(7).value);
            eq(8, rows.size());
            eq(52.0, h.boardMax());
        } finally {
            h.deinit();
            for (String[] f : files) Sys.unlink(root + "/" + f[0]);
            for (String d : new String[] {"hwmon0", "hwmon2", "hwmon10"}) Sys.unlink(root + "/" + d);
            Sys.unlink(root);
        }
    }

    static void testBatteryUevent() {
        Sensors.Battery b = Sensors.parseUevent("POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\n"
                + "POWER_SUPPLY_CYCLE_COUNT=412\nPOWER_SUPPLY_VOLTAGE_NOW=11800000\nPOWER_SUPPLY_POWER_NOW=9500000\n"
                + "POWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\nPOWER_SUPPLY_ENERGY_FULL=48450000\nPOWER_SUPPLY_ENERGY_NOW=19000000\n"
                + "POWER_SUPPLY_CAPACITY=39\nPOWER_SUPPLY_TEMP=312\n");
        eq("discharging", b.state);
        eq(39.0, b.pct);
        eq(412.0, b.cycles);
        check(Math.abs(b.health - 85) < 1e-9, "health");
        check(Math.abs(b.watts + 9.5) < 1e-9, "watts");
        check(Math.abs(b.minutes - 120) < 1e-6, "minutes");
        check(Math.abs(b.temp - 31.2) < 1e-9, "temp");
        Sensors.Battery c2 = Sensors.parseUevent("POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\n"
                + "POWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n");
        check(Math.abs(c2.watts - 18) < 1e-9, "c2 watts");
        check(Math.abs(c2.health - 80) < 1e-9, "c2 health");
        check(Math.abs(c2.minutes - 60) < 1e-6, "c2 minutes");
        check(Double.isNaN(Sensors.parseUevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").pct), "mains");
    }

    static void testSmcKeyGroups() {
        eq("cpu", Sensors.smcGroup("Tp01").group());
        eq("E-core", Sensors.smcGroup("Te05").what());
        eq("gpu", Sensors.smcGroup("Tg0D").group());
        eq("Palm rest", Sensors.smcGroup("Ts0P").what());
        eq("System total", Sensors.smcGroup("PSTR").what());
        eq("voltage", Sensors.smcGroup("VD0R").group());
        check(Sensors.smcGroup("F0Ac") == null && Sensors.smcGroup("Tp0") == null, "null keys");
    }

    static void testWriteRowFormats() {
        Codec.Buf b = new Codec.Buf();
        Sensors.writeRow(b, "voltage", "x", "V", 1.2345, Double.NaN);
        Sensors.writeRow(b, "fans", "f", "rpm", 1e300, Double.NaN);
        Sensors.writeRow(b, "fans", "g", "rpm", Double.POSITIVE_INFINITY, Double.NaN);
        eq("voltage\tx\tV\t1.235\nfans\tf\trpm\t-\n", b.string());
    }
}
