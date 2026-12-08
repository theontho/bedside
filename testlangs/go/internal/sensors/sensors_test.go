package sensors

import (
	"math"
	"os"
	"path/filepath"
	"testing"

	"vitals/internal/codec"
	"vitals/internal/sys"
)

func TestNRoundTrip(t *testing.T) {
	var b codec.Buf
	b.String("t=1800000000\nfuture=1\n\n")
	WriteRow(&b, "cpu", "k10temp Tctl", "C", Some(70.875), Some(95))
	WriteRow(&b, "fans", "nct6798 fan2\twith tab", "rpm", Some(1203), Opt{})
	WriteRow(&b, "voltage", "in0", "V", Opt{}, Opt{})
	WriteText(&b, "battery", "State", "charging")
	b.String("gpu\tg0\tW\t-\nbad line\n")
	rows := Parse(string(b.B), 8)
	if len(rows) != 4 || rows[0].Label != "k10temp Tctl" || math.Abs(rows[0].Value.V-70.88) > 1e-3 || rows[0].Max.V != 95 ||
		rows[1].Label != "nct6798 fan2 with tab" || rows[1].Max.Ok || rows[2].Text != "charging" || rows[2].Value.Ok || rows[3].Value.Ok {
		t.Fatal(rows)
	}
	if !(GroupRank("cpu") < GroupRank("fans")) || GroupRank("bogus") != len(Groups) {
		t.Fatal("ranks")
	}
}

func TestHwmonNamesGroups(t *testing.T) {
	if k, n, ok := HwmonFile("temp3_input"); !ok || k != KindTemp || n != 3 {
		t.Fatal()
	}
	if k, _, ok := HwmonFile("power1_average"); !ok || k != KindPower {
		t.Fatal()
	}
	for _, x := range []string{"temp1_label", "fan1_average", "in_input", "uevent"} {
		if _, _, ok := HwmonFile(x); ok {
			t.Fatal(x)
		}
	}
	for chip, g := range map[string]string{"k10temp": "cpu", "nct6798": "board", "gigabyte_wmi": "board", "nvme": "drives", "amdgpu": "gpu", "iwlwifi_1": "other", "acpitz": "other"} {
		if ChipGroup(chip) != g {
			t.Fatal(chip)
		}
	}
	if Plausible(KindTemp, 0) || !Plausible(KindTemp, 45) || Plausible(KindTemp, -273) {
		t.Fatal("plausible")
	}
}

func TestHwmonTree(t *testing.T) {
	root := t.TempDir()
	files := [][2]string{
		{"hwmon0/name", "k10temp\n"}, {"hwmon0/temp1_input", "70875\n"}, {"hwmon0/temp1_label", "Tctl\n"},
		{"hwmon0/temp3_input", "75250\n"}, {"hwmon0/temp3_label", "Tccd1\n"}, {"hwmon2/name", "nct6798\n"},
		{"hwmon2/fan2_input", "1203\n"}, {"hwmon2/fan2_max", "2400\n"}, {"hwmon2/in0_input", "1218\n"},
		{"hwmon2/temp1_input", "41000\n"}, {"hwmon2/temp2_input", "-273000\n"}, {"hwmon2/temp7_input", "52000\n"},
		{"hwmon2/temp7_crit", "100000\n"}, {"hwmon10/name", "amdgpu\n"}, {"hwmon10/power1_input", "32000000\n"},
		{"hwmon10/power1_average", "31000000\n"}, {"hwmon10/in0_input", "949\n"}, {"hwmon10/in0_label", "vddnb\n"},
	}
	for _, f := range files {
		p := filepath.Join(root, f[0])
		os.MkdirAll(filepath.Dir(p), 0o700)
		os.WriteFile(p, []byte(f[1]), 0o600)
	}
	h := NewHwmon()
	h.Root = root
	defer h.Close()
	h.RefreshAll(sys.MonoNs())
	var b codec.Buf
	b.String("\n")
	h.Write(&b)
	r := Parse(string(b.B), 32)
	want := []string{"k10temp Tctl", "k10temp Tccd1", "nct6798 temp1", "nct6798 temp7", "nct6798 fan2", "nct6798 in0", "amdgpu vddnb", "amdgpu power1"}
	if len(r) != len(want) {
		t.Fatal(r)
	}
	for i, w := range want {
		if r[i].Label != w {
			t.Fatal(i, r[i].Label)
		}
	}
	if r[2].Group != "board" || r[3].Max.V != 100 || r[4].Group != "fans" || r[4].Max.V != 2400 || r[5].Group != "voltage" ||
		math.Abs(r[5].Value.V-1.218) > 1e-9 || r[6].Group != "gpu" || r[7].Value.V != 32 {
		t.Fatal(r)
	}
	if bm := h.BoardMax(); !bm.Ok || bm.V != 52 {
		t.Fatal(bm)
	}
}

func TestBatteryUevent(t *testing.T) {
	b := ParseUevent("POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CYCLE_COUNT=412\nPOWER_SUPPLY_VOLTAGE_NOW=11800000\nPOWER_SUPPLY_POWER_NOW=9500000\nPOWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\nPOWER_SUPPLY_ENERGY_FULL=48450000\nPOWER_SUPPLY_ENERGY_NOW=19000000\nPOWER_SUPPLY_CAPACITY=39\nPOWER_SUPPLY_TEMP=312\n")
	near := func(a, b float64) bool { return math.Abs(a-b) < 1e-6 }
	if b.State != "discharging" || b.Pct.V != 39 || b.Cycles.V != 412 || !near(b.Health.V, 85) || !near(b.Watts.V, -9.5) || !near(b.Minutes.V, 120) || !near(b.Temp.V, 31.2) {
		t.Fatal(b)
	}
	c := ParseUevent("POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\nPOWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n")
	if !near(c.Watts.V, 18) || !near(c.Health.V, 80) || !near(c.Minutes.V, 60) {
		t.Fatal(c)
	}
	if ParseUevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").Pct.Ok {
		t.Fatal("mains")
	}
}

func TestSmcGroups(t *testing.T) {
	g := func(k string) string { x, _, _ := SmcGroup(k); return x }
	w := func(k string) string { _, x, _ := SmcGroup(k); return x }
	if g("Tp01") != "cpu" || w("Te05") != "E-core" || g("Tg0D") != "gpu" || w("Ts0P") != "Palm rest" || w("PSTR") != "System total" || g("VD0R") != "voltage" {
		t.Fatal()
	}
	if _, _, ok := SmcGroup("F0Ac"); ok {
		t.Fatal()
	}
	if _, _, ok := SmcGroup("Tp0"); ok {
		t.Fatal()
	}
}
