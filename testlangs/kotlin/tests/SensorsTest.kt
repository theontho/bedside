package vitals

import kotlin.test.*

class SensorsTest {
    @Test fun nPayloadRoundTrip() {
        val b = Buf()
        b.str("t=1800000000\nfuture=1\n\n")
        Sensors.writeRow(b, "cpu", "k10temp Tctl", "C", 70.875, 95.0)
        Sensors.writeRow(b, "fans", "nct6798 fan2\twith tab", "rpm", 1203.0, null)
        Sensors.writeRow(b, "voltage", "in0", "V", null, null)
        Sensors.writeText(b, "battery", "State", "charging")
        b.str("gpu\tg0\tW\t-\nbad line\n")
        val rows = Sensors.parse(b.toBstr(), 8)
        assertEquals(4, rows.size)
        assertEquals("cpu", rows[0].group)
        assertEquals("k10temp Tctl", rows[0].label)
        assertEquals(70.88, rows[0].value!!, 0.001)
        assertEquals(95.0, rows[0].max)
        assertEquals("nct6798 fan2 with tab", rows[1].label)
        assertEquals(1203.0, rows[1].value)
        assertNull(rows[1].max)
        assertEquals("charging", rows[2].text)
        assertNull(rows[2].value)
        assertNull(rows[3].value)
        assertTrue(Sensors.groupRank("cpu") < Sensors.groupRank("fans") && Sensors.groupRank("bogus") == Sensors.groups.size)
        assertTrue(b.toBstr().contains("cpu\tk10temp Tctl\tC\t70.88\t95.00\n"))
    }

    @Test fun hwmonNamesAndGroups() {
        assertEquals(Sensors.Kind.temp, Sensors.hwmonFile("temp3_input")!!.kind)
        assertEquals(3L, Sensors.hwmonFile("temp3_input")!!.n)
        assertEquals(Sensors.Kind.power, Sensors.hwmonFile("power1_average")!!.kind)
        assertNull(Sensors.hwmonFile("temp1_label"))
        assertNull(Sensors.hwmonFile("fan1_average"))
        assertNull(Sensors.hwmonFile("in_input"))
        assertNull(Sensors.hwmonFile("uevent"))
        assertEquals("cpu", Sensors.chipGroup("k10temp"))
        assertEquals("board", Sensors.chipGroup("nct6798"))
        assertEquals("board", Sensors.chipGroup("gigabyte_wmi"))
        assertEquals("drives", Sensors.chipGroup("nvme"))
        assertEquals("gpu", Sensors.chipGroup("amdgpu"))
        assertEquals("other", Sensors.chipGroup("iwlwifi_1"))
        assertEquals("other", Sensors.chipGroup("acpitz"))
        assertTrue(!Sensors.plausible(Sensors.Kind.temp, 0.0) && Sensors.plausible(Sensors.Kind.temp, 45.0) && !Sensors.plausible(Sensors.Kind.temp, -273.0))
    }

    @Test fun hwmonTree() {
        val root = LTest.tmpDir("hwmon")
        try {
            val files = listOf(
                "hwmon0/name" to "k10temp\n", "hwmon0/temp1_input" to "70875\n", "hwmon0/temp1_label" to "Tctl\n",
                "hwmon0/temp3_input" to "75250\n", "hwmon0/temp3_label" to "Tccd1\n", "hwmon2/name" to "nct6798\n",
                "hwmon2/fan2_input" to "1203\n", "hwmon2/fan2_max" to "2400\n", "hwmon2/in0_input" to "1218\n",
                "hwmon2/temp1_input" to "41000\n", "hwmon2/temp2_input" to "-273000\n", "hwmon2/temp7_input" to "52000\n",
                "hwmon2/temp7_crit" to "100000\n", "hwmon10/name" to "amdgpu\n", "hwmon10/power1_input" to "32000000\n",
                "hwmon10/power1_average" to "31000000\n", "hwmon10/in0_input" to "949\n", "hwmon10/in0_label" to "vddnb\n",
            )
            for ((p, t) in files) LTest.write("$root/$p", t)
            val h = Sensors.Hwmon()
            h.root = root
            h.refreshAll(Os.monoNs())
            val b = Buf()
            b.str("\n")
            h.write(b)
            val rows = Sensors.parse(b.toBstr(), 32)
            assertEquals("k10temp Tctl", rows[0].label)
            assertEquals("cpu", rows[0].group)
            assertEquals("k10temp Tccd1", rows[1].label)
            assertEquals("nct6798 temp1", rows[2].label)
            assertEquals("board", rows[2].group)
            assertEquals("nct6798 temp7", rows[3].label)
            assertEquals(100.0, rows[3].max)
            assertEquals("fans", rows[4].group)
            assertEquals(2400.0, rows[4].max)
            assertEquals("voltage", rows[5].group)
            assertEquals(1.218, rows[5].value!!, 1e-9)
            assertEquals("amdgpu vddnb", rows[6].label)
            assertEquals("gpu", rows[6].group)
            assertEquals("amdgpu power1", rows[7].label)
            assertEquals(32.0, rows[7].value)
            assertEquals(8, rows.size)
            assertEquals(52.0, h.boardMax())
            h.deinit()
        } finally { LTest.rmTree(root) }
    }

    @Test fun batteryUevent() {
        val b = Sensors.parseUevent("POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CYCLE_COUNT=412\nPOWER_SUPPLY_VOLTAGE_NOW=11800000\nPOWER_SUPPLY_POWER_NOW=9500000\nPOWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\nPOWER_SUPPLY_ENERGY_FULL=48450000\nPOWER_SUPPLY_ENERGY_NOW=19000000\nPOWER_SUPPLY_CAPACITY=39\nPOWER_SUPPLY_TEMP=312\n")
        assertEquals("discharging", b.state)
        assertEquals(39.0, b.pct)
        assertEquals(412.0, b.cycles)
        assertEquals(85.0, b.health!!, 1e-9)
        assertEquals(-9.5, b.watts!!, 1e-9)
        assertEquals(120.0, b.minutes!!, 1e-6)
        assertEquals(31.2, b.temp!!, 1e-9)
        val c2 = Sensors.parseUevent("POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\nPOWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n")
        assertEquals(18.0, c2.watts!!, 1e-9)
        assertEquals(80.0, c2.health!!, 1e-9)
        assertEquals(60.0, c2.minutes!!, 1e-6)
        assertNull(Sensors.parseUevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").pct)
    }

    @Test fun smcGroups() {
        assertEquals("cpu", Sensors.smcGroup("Tp01")!!.group)
        assertEquals("E-core", Sensors.smcGroup("Te05")!!.what)
        assertEquals("gpu", Sensors.smcGroup("Tg0D")!!.group)
        assertEquals("Palm rest", Sensors.smcGroup("Ts0P")!!.what)
        assertEquals("System total", Sensors.smcGroup("PSTR")!!.what)
        assertEquals("voltage", Sensors.smcGroup("VD0R")!!.group)
        assertTrue(Sensors.smcGroup("F0Ac") == null && Sensors.smcGroup("Tp0") == null)
    }
}
