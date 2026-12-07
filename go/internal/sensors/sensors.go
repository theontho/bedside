// Package sensors is the sensors panel's data: the `N` text format (see
// docs/PROTOCOL.md, `n` / `N`), battery details, the Linux hwmon reader and
// the macOS SMC key groups.
package sensors

import (
	"fmt"
	"math"
	"os"
	"sort"
	"strconv"
	"strings"
	"syscall"

	"vitals/internal/codec"
	"vitals/internal/sys"
)

// Groups in display order; unknown groups sort last.
var Groups = []string{"cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current"}

func GroupRank(g string) int {
	for i, x := range Groups {
		if x == g {
			return i
		}
	}
	return len(Groups)
}

// Opt is an optional value.
type Opt struct {
	V  float64
	Ok bool
}

func Some(v float64) Opt { return Opt{v, true} }

// Entry is one parsed row.
type Entry struct {
	Group, Label, Unit string
	Value, Max         Opt
	Text               string // non-numeric value (battery state)
}

func field(out *codec.Buf, s string) {
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if ch == '\t' || ch == '\n' || ch == '\r' {
			ch = ' '
		}
		out.Byte(ch)
	}
}

func fmtVal(unit string, v float64) string {
	switch unit {
	case "V", "A":
		return sys.ZF(v, 3)
	case "W", "C":
		return sys.ZF(v, 2)
	}
	return sys.ZF(v, 0)
}

func finite(v float64) bool { return !math.IsInf(v, 0) && !math.IsNaN(v) }

// WriteRow writes "group TAB label TAB unit TAB value [TAB max]"; nothing
// for a missing value.
func WriteRow(out *codec.Buf, group, label, unit string, value, max Opt) {
	if !value.Ok || !finite(value.V) {
		return
	}
	field(out, group)
	out.Byte('\t')
	field(out, label)
	out.Byte('\t')
	field(out, unit)
	out.Byte('\t')
	out.String(fmtVal(unit, value.V))
	if max.Ok && finite(max.V) && max.V > 0 {
		out.Byte('\t')
		out.String(fmtVal(unit, max.V))
	}
	out.Byte('\n')
}

// WriteText writes a text value (unit empty).
func WriteText(out *codec.Buf, group, label, text string) {
	field(out, group)
	out.Byte('\t')
	field(out, label)
	out.String("\t\t")
	field(out, text)
	out.Byte('\n')
}

// zParseFloat is Zig's std.fmt.parseFloat closely enough for these
// payloads (Go also accepts "inf"/"nan", which are then not finite).
func zParseFloat(s string) (float64, bool) {
	v, err := strconv.ParseFloat(s, 64)
	return v, err == nil
}

// Parse reads an N payload: key=value header lines up to an empty line,
// then rows (at most max).
func Parse(text string, max int) []Entry {
	lines := strings.Split(text, "\n")
	i := 0
	for ; i < len(lines); i++ {
		if lines[i] == "" {
			i++
			break
		}
	}
	var rows []Entry
	for ; i < len(lines) && len(rows) < max; i++ {
		line := lines[i]
		if line == "" {
			continue
		}
		f := strings.Split(line, "\t")
		if len(f) < 4 {
			continue
		}
		e := Entry{Group: f[0], Label: f[1], Unit: f[2]}
		if x, ok := zParseFloat(f[3]); ok && finite(x) {
			e.Value = Some(x)
		} else {
			e.Text = f[3]
		}
		if len(f) > 4 {
			if m, ok := zParseFloat(f[4]); ok {
				e.Max = Some(m)
			}
		}
		rows = append(rows, e)
	}
	return rows
}

// ---------------------------------------------------------------- battery

// Battery details (macOS AppleSmartBattery, Linux power_supply).
type Battery struct {
	Pct                 Opt
	State               string
	Cycles, DesignCycle Opt
	Health              Opt // % of design capacity
	FullMah, DesignMah  Opt
	FullWh, DesignWh    Opt
	Watts               Opt // + charging, - discharging
	Volts, Amps, Temp   Opt
	Minutes             Opt
	AdapterW            Opt
}

func (b *Battery) Write(out *codec.Buf) {
	g := "battery"
	WriteRow(out, g, "Charge", "%", b.Pct, Some(100))
	if b.State != "" {
		WriteText(out, g, "State", b.State)
	}
	WriteRow(out, g, "Health", "%", b.Health, Some(100))
	WriteRow(out, g, "Cycles", "cycles", b.Cycles, b.DesignCycle)
	WriteRow(out, g, "Full charge", "mAh", b.FullMah, b.DesignMah)
	WriteRow(out, g, "Full charge", "Wh", b.FullWh, b.DesignWh)
	WriteRow(out, g, "Power", "W", b.Watts, Opt{})
	WriteRow(out, g, "Voltage", "V", b.Volts, Opt{})
	WriteRow(out, g, "Current", "A", b.Amps, Opt{})
	WriteRow(out, g, "Temperature", "C", b.Temp, Opt{})
	lbl := "Time left"
	if b.Watts.Ok && b.Watts.V > 0 {
		lbl = "Time to full"
	}
	WriteRow(out, g, lbl, "min", b.Minutes, Opt{})
	WriteRow(out, g, "Adapter", "W", b.AdapterW, Opt{})
}

// ParseUevent reads /sys/class/power_supply/<BAT>/uevent.
func ParseUevent(text string) Battery {
	var b Battery
	var st string
	var enNow, chNow, cur, pw Opt
	div := func(x Opt, d float64) Opt {
		if !x.Ok {
			return x
		}
		return Some(x.V / d)
	}
	for _, line := range strings.Split(text, "\n") {
		eq := strings.IndexByte(line, '=')
		if eq < 0 || !strings.HasPrefix(line, "POWER_SUPPLY_") {
			continue
		}
		k, v := line[len("POWER_SUPPLY_"):eq], line[eq+1:]
		var x Opt
		if f, ok := zParseFloat(v); ok {
			x = Some(f)
		}
		switch k {
		case "STATUS":
			st = v
		case "CAPACITY":
			b.Pct = x
		case "CYCLE_COUNT":
			b.Cycles = x
		case "ENERGY_FULL":
			b.FullWh = div(x, 1e6)
		case "ENERGY_FULL_DESIGN":
			b.DesignWh = div(x, 1e6)
		case "ENERGY_NOW":
			enNow = div(x, 1e6)
		case "CHARGE_FULL":
			b.FullMah = div(x, 1e3)
		case "CHARGE_FULL_DESIGN":
			b.DesignMah = div(x, 1e3)
		case "CHARGE_NOW":
			chNow = div(x, 1e3)
		case "POWER_NOW":
			pw = div(x, 1e6)
		case "CURRENT_NOW":
			cur = div(x, 1e6)
		case "VOLTAGE_NOW":
			b.Volts = div(x, 1e6)
		case "TEMP":
			b.Temp = div(x, 10)
		}
	}
	switch st {
	case "Charging":
		b.State = "charging"
	case "Discharging":
		b.State = "discharging"
	case "Full":
		b.State = "full"
	case "Not charging":
		b.State = "not charging"
	}
	sign := 1.0
	if b.State == "discharging" {
		sign = -1
	}
	if !pw.Ok && cur.Ok && b.Volts.Ok {
		pw = Some(cur.V * b.Volts.V)
	}
	if pw.Ok {
		b.Watts = Some(sign * math.Abs(pw.V))
	}
	if cur.Ok {
		b.Amps = Some(sign * math.Abs(cur.V))
	}
	if b.FullWh.Ok && b.DesignWh.Ok && b.DesignWh.V > 0 {
		b.Health = Some(100 * b.FullWh.V / b.DesignWh.V)
	} else if b.FullMah.Ok && b.DesignMah.Ok && b.DesignMah.V > 0 {
		b.Health = Some(100 * b.FullMah.V / b.DesignMah.V)
	}
	if b.Watts.Ok && math.Abs(b.Watts.V) > 0.05 {
		w := b.Watts.V
		if enNow.Ok {
			e := enNow.V
			full := e
			if b.FullWh.Ok {
				full = b.FullWh.V
			}
			left := e
			if w >= 0 {
				left = math.Max(full-e, 0)
			}
			b.Minutes = Some(60 * left / math.Abs(w))
		} else if chNow.Ok && b.Amps.Ok && math.Abs(b.Amps.V) > 0.001 {
			q, a := chNow.V, b.Amps.V
			full := q
			if b.FullMah.Ok {
				full = b.FullMah.V
			}
			left := q
			if a >= 0 {
				left = math.Max(full-q, 0)
			}
			b.Minutes = Some(60 * left / 1000 / math.Abs(a))
		}
	}
	if b.State == "" && !b.Pct.Ok {
		return Battery{}
	}
	return b
}

// LinuxBattery reads the first power_supply of type Battery.
func LinuxBattery() (Battery, bool) {
	for _, name := range sys.ListDir("/sys/class/power_supply") {
		ty, ok := readSmall("/sys/class/power_supply/"+name+"/type", 32)
		if !ok || ty != "Battery" {
			continue
		}
		text, ok := readPrefix("/sys/class/power_supply/"+name+"/uevent", 2048)
		if !ok {
			continue
		}
		b := ParseUevent(string(text))
		if b.Pct.Ok || b.State != "" {
			return b, true
		}
	}
	return Battery{}, false
}

// ---------------------------------------------------------------- Linux hwmon

// ChipGroup is the group of an hwmon chip by its driver name.
func ChipGroup(name string) string {
	sw := strings.HasPrefix
	switch {
	case name == "k10temp" || name == "zenpower" || name == "coretemp" || name == "cpu_thermal" || sw(name, "x86_pkg"):
		return "cpu"
	case name == "amdgpu" || name == "radeon" || name == "nouveau" || name == "i915" || name == "xe":
		return "gpu"
	case name == "nvme" || name == "drivetemp":
		return "drives"
	case name == "spd5118" || name == "jc42":
		return "memory"
	case sw(name, "BAT") || name == "battery":
		return "battery"
	case sw(name, "nct") || sw(name, "it8") || sw(name, "w83") || sw(name, "f71") || sw(name, "asus") ||
		name == "gigabyte_wmi" || name == "dell_smm" || name == "thinkpad" || sw(name, "applesmc"):
		return "board"
	}
	return "other"
}

// Kinds of hwmon readings.
const (
	KindTemp = iota
	KindFan
	KindIn
	KindCurr
	KindPower
)

var (
	kindPrefix = []string{"temp", "fan", "in", "curr", "power"}
	KindUnit   = []string{"C", "rpm", "V", "A", "W"}
	kindDiv    = []float64{1000, 1, 1000, 1000, 1e6}
)

// HwmonFile parses "temp3_input" into (temp, 3); also power1_average.
func HwmonFile(name string) (kind int, n uint32, ok bool) {
	us := strings.IndexByte(name, '_')
	if us < 0 {
		return
	}
	suffix := name[us+1:]
	if suffix != "input" && suffix != "average" {
		return
	}
	for k, p := range kindPrefix {
		if !strings.HasPrefix(name, p) {
			continue
		}
		digits := name[len(p):us]
		if digits == "" {
			continue
		}
		v, err := strconv.ParseUint(digits, 10, 32)
		if err != nil {
			continue
		}
		if suffix != "input" && k != KindPower {
			return 0, 0, false
		}
		return k, uint32(v), true
	}
	return
}

// Plausible: absent sensors report 0, -273 or huge values.
func Plausible(kind int, v float64) bool {
	switch kind {
	case KindTemp:
		return v > -40 && v < 200 && v != 0
	case KindFan:
		return v >= 0 && v < 30000
	case KindIn:
		return v > -100 && v < 1000
	case KindCurr:
		return v > -1000 && v < 1000
	}
	return v >= 0 && v < 5000
}

// Item is one hwmon reading.
type Item struct {
	f      *os.File
	Kind   int
	Group  string
	Label  string
	Max    Opt
	slow   bool // nvme / drivetemp: device commands, every 10 s
	Board  bool
	Stored bool // read by the collector (t.board, fan.N)
	Value  Opt
}

// Hwmon is every hwmon reading (Linux), read on demand at most every 2 s
// (drive sensors every 10 s).
type Hwmon struct {
	Root           string
	Items          []Item
	ScanNs, readNs uint64
	slowNs         uint64
}

func NewHwmon() *Hwmon { return &Hwmon{Root: "/sys/class/hwmon"} }

func (h *Hwmon) Close() {
	for _, it := range h.Items {
		it.f.Close()
	}
	h.Items = nil
}

// readPrefix reads at most n bytes of a file (Zig's preadAll into a buffer).
func readPrefix(path string, n int) ([]byte, bool) {
	f, err := os.Open(path)
	if err != nil {
		return nil, false
	}
	defer f.Close()
	b := make([]byte, n)
	k := 0
	for k < n {
		m, err := f.ReadAt(b[k:], int64(k))
		k += m
		if err != nil || m == 0 {
			break
		}
	}
	return b[:k], true
}

// readSmall is Zig's sys.readSmall with a buffer of n bytes.
func readSmall(path string, n int) (string, bool) {
	b, ok := readPrefix(path, n)
	if !ok {
		return "", false
	}
	return strings.Trim(string(b), " \t\r\n"), true
}

// Scan lists every chip (hwmonN in numeric order) and its readings.
func (h *Hwmon) Scan() {
	h.Close()
	names := sys.ListDir(h.Root)
	if len(names) > 64 {
		names = names[:64]
	}
	for i := range names {
		if len(names[i]) > 15 {
			names[i] = names[i][:15]
		}
	}
	sort.SliceStable(names, func(a, b int) bool {
		x, y := names[a], names[b]
		if len(x) != len(y) {
			return len(x) < len(y)
		}
		return x < y
	})
	for _, n := range names {
		h.scanChip(n)
	}
}

func (h *Hwmon) scanChip(hw string) {
	dir := h.Root + "/" + hw
	chipRaw, ok := readSmall(dir+"/name", 64)
	if !ok {
		return
	}
	chip := chipRaw
	if len(chip) > 64 {
		chip = chip[:64]
	}
	group := ChipGroup(chip)
	// a drive's sensors are named after the drive (nvme0, sda)
	if chip == "nvme" {
		if t, err := os.Readlink(dir + "/device"); err == nil {
			base := t[strings.LastIndexByte(t, '/')+1:]
			if strings.HasPrefix(base, "nvme") {
				chip = base[:min(len(base), 64)]
			}
		}
	} else if chip == "drivetemp" {
		if l := sys.ListDir(dir + "/device/block"); len(l) > 0 {
			chip = l[0][:min(len(l[0]), 64)]
		}
	}
	var files []string
	for _, f := range sys.ListDir(dir) {
		if len(files) == 128 || len(f) >= 24 {
			continue
		}
		if _, _, ok := HwmonFile(f); ok {
			files = append(files, f)
		}
	}
	sort.SliceStable(files, func(a, b int) bool {
		ka, na, _ := HwmonFile(files[a])
		kb, nb, _ := HwmonFile(files[b])
		if ka != kb {
			return ka < kb
		}
		if na != nb {
			return na < nb
		}
		return strings.HasSuffix(files[a], "_input") && !strings.HasSuffix(files[b], "_input")
	})
	for fi, f := range files {
		kind, n, _ := HwmonFile(f)
		// power: skip *_average when *_input of the same sensor exists
		if kind == KindPower && strings.HasSuffix(f, "_average") && fi > 0 {
			if pk, pn, ok := HwmonFile(files[fi-1]); ok && pk == KindPower && pn == n {
				continue
			}
		}
		fd, err := os.Open(dir + "/" + f)
		if err != nil {
			continue
		}
		it := Item{f: fd, Kind: kind, Group: group}
		switch {
		case kind == KindFan && group != "gpu":
			it.Group = "fans"
		case kind == KindIn && group != "gpu":
			it.Group = "voltage"
		case kind == KindCurr && group != "gpu":
			it.Group = "current"
		}
		it.Board = group == "board" && kind == KindTemp
		it.slow = group == "drives"
		it.Stored = it.Board || (kind == KindFan && it.Group == "fans")
		pre := kindPrefix[kind]
		var text string
		if lab, ok := readSmall(fmt.Sprintf("%s/%s%d_label", dir, pre, n), 64); ok {
			if lab != "" {
				text = chip + " " + lab
			} else {
				text = chip
			}
		} else {
			text = fmt.Sprintf("%s %s%d", chip, pre, n)
		}
		if len(text) > 64 {
			// Zig formats into 64 bytes: a longer text keeps the chip only
			text = chip
		}
		it.Label = utf8Prefix(text, 64)
		maxName := map[int]string{KindTemp: "crit", KindFan: "max", KindIn: "max", KindCurr: "max", KindPower: "cap"}[kind]
		if ms, ok := readSmall(fmt.Sprintf("%s/%s%d_%s", dir, pre, n, maxName), 32); ok {
			if m, ok := zParseFloat(ms); ok && m > 0 {
				it.Max = Some(m / kindDiv[kind])
			}
		}
		h.Items = append(h.Items, it)
	}
}

// RefreshAll reads every item for the panel (scanning first if needed), at
// most every 2 s; drive sensors at most every 10 s.
func (h *Hwmon) RefreshAll(nowNs uint64) {
	if h.ScanNs == 0 {
		h.Scan()
		h.ScanNs = nowNs
	}
	if h.readNs != 0 && nowNs-h.readNs < 2e9 {
		return
	}
	h.readNs = nowNs
	slow := h.slowNs == 0 || nowNs-h.slowNs >= 10e9
	if slow {
		h.slowNs = nowNs
	}
	for i := range h.Items {
		it := &h.Items[i]
		if it.slow && !slow && it.Value.Ok {
			continue
		}
		readItem(it)
	}
}

// RefreshStored reads only the items kept as series.
func (h *Hwmon) RefreshStored() {
	for i := range h.Items {
		if h.Items[i].Stored {
			readItem(&h.Items[i])
		}
	}
}

func readItem(it *Item) {
	var b [32]byte
	n, err := syscall.Pread(int(it.f.Fd()), b[:], 0)
	if err != nil || n < 0 {
		it.Value = Opt{}
		return
	}
	x, ok := zParseFloat(strings.Trim(string(b[:n]), " \n"))
	if !ok {
		it.Value = Opt{}
		return
	}
	v := x / kindDiv[it.Kind]
	if Plausible(it.Kind, v) {
		it.Value = Some(v)
	} else {
		it.Value = Opt{}
	}
}

func (h *Hwmon) Write(out *codec.Buf) {
	for _, it := range h.Items {
		WriteRow(out, it.Group, it.Label, KindUnit[it.Kind], it.Value, it.Max)
	}
}

// BoardMax is the hottest motherboard temperature (t.board).
func (h *Hwmon) BoardMax() Opt {
	var m Opt
	for _, it := range h.Items {
		if it.Board && it.Value.Ok && (!m.Ok || it.Value.V > m.V) {
			m = it.Value
		}
	}
	return m
}

// ---------------------------------------------------------------- macOS SMC keys

// SmcGroup is the group and label prefix of an Apple Silicon SMC key.
func SmcGroup(key string) (group, what string, ok bool) {
	if len(key) != 4 {
		return "", "", false
	}
	k1 := key[1]
	switch key[0] {
	case 'T':
		if key[2:] == "0P" && k1 == 's' {
			return "other", "Palm rest", true
		}
		switch k1 {
		case 'p':
			return "cpu", "P-core", true
		case 'e':
			return "cpu", "E-core", true
		case 'C':
			return "cpu", "CPU", true
		case 'g', 'G':
			return "gpu", "GPU", true
		case 'm':
			return "memory", "Memory", true
		case 's', 'S':
			return "soc", "SoC", true
		case 'B':
			return "battery", "Battery", true
		case 'H':
			return "drives", "SSD", true
		case 'a':
			return "other", "Airflow", true
		case 'W':
			return "other", "Wi-Fi", true
		}
		return "other", "", true
	case 'P':
		names := map[string]string{"PSTR": "System total", "PDTR": "DC in", "PPBR": "Battery", "PDBR": "Display", "PBwo": "Display"}
		return "power", names[key], true
	case 'V':
		if key == "VD0R" {
			return "voltage", "DC in", true
		}
		return "voltage", "", true
	case 'I':
		if key == "ID0R" {
			return "current", "DC in", true
		}
		return "current", "", true
	}
	return "", "", false
}

// SmcPlausible: a reading worth listing (absent sensors read 0 or a few
// degrees; round values of 100 W or more, huge voltages or currents are
// limits or flags).
func SmcPlausible(kind byte, v float64) bool {
	switch kind {
	case 'T':
		return v > 10 && v < 150
	case 'P':
		return v != 0 && math.Abs(v) < 400 && !(math.Abs(v) >= 100 && v == math.Round(v))
	case 'V':
		return v != 0 && math.Abs(v) <= 60
	}
	return v != 0 && math.Abs(v) <= 40
}

func utf8Prefix(s string, max int) string {
	if len(s) <= max {
		return s
	}
	n := max
	for n > 0 && s[n]&0xC0 == 0x80 {
		n--
	}
	return s[:n]
}
