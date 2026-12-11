// Sensor list for the sensors panel: every temperature, fan, voltage,
// current and power reading the host exposes, grouped, plus battery details.
// Read on demand (an `n` request) and throttled; a few readings are also
// stored as series by the collectors (temperatures, fans and battery power;
// see docs/PROTOCOL.md). A port of sensors.zig; the text format is in
// docs/PROTOCOL.md (`n` / `N`).
package vitals

import "core:slice"
import "core:strings"
import "core:sys/posix"

// Group order for display. Unknown groups sort last.
SENSOR_GROUPS := [?]string{"cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current"}

sensor_group_rank :: proc(g: string) -> int {
	for x, i in SENSOR_GROUPS do if x == g do return i
	return len(SENSOR_GROUPS)
}

Sensor_Entry :: struct {
	group: string,
	label: string,
	unit:  string, // C rpm V A W % mAh min cycles, or "" (count or text)
	value: Maybe(f64),
	// upper bound for a meter: fan max rpm, critical temperature, design capacity
	max:   Maybe(f64),
	// non-numeric value (battery state)
	text:  string,
}

@(private = "file")
fmt_val :: proc(unit: string, v: f64) -> string {
	if unit == "V" || unit == "A" do return fmt_float(v, 3)
	if unit == "W" || unit == "C" do return fmt_float(v, 2)
	return fmt_float(v, 0)
}

// group TAB label TAB unit TAB value [TAB max]
sensor_write_row :: proc(out: ^Buf, group, label, unit: string, value: Maybe(f64), mx: Maybe(f64)) {
	v, ok := value.?
	if !ok || !finite(v) do return
	text_field(out, group)
	buf_byte(out, '\t')
	text_field(out, label)
	buf_byte(out, '\t')
	text_field(out, unit)
	buf_byte(out, '\t')
	buf_string(out, fmt_val(unit, v))
	if m, okm := mx.?; okm && finite(m) && m > 0 {
		buf_byte(out, '\t')
		buf_string(out, fmt_val(unit, m))
	}
	buf_byte(out, '\n')
}

// A text value (unit empty): "battery TAB State TAB TAB charging".
sensor_write_text :: proc(out: ^Buf, group, label, text: string) {
	text_field(out, group)
	buf_byte(out, '\t')
	text_field(out, label)
	buf_string(out, "\t\t")
	text_field(out, text)
	buf_byte(out, '\n')
}

// Parse an N payload: key=value header lines up to an empty line, then rows.
// Slices point into text.
sensors_parse :: proc(text: string, rows: []Sensor_Entry) -> int {
	it := text
	for line in strings.split_iterator(&it, "\n") do if len(line) == 0 do break
	n := 0
	for line in strings.split_iterator(&it, "\n") {
		if n == len(rows) do break
		if len(line) == 0 do continue
		f := line
		e: Sensor_Entry
		e.group = strings.split_iterator(&f, "\t") or_continue
		e.label = strings.split_iterator(&f, "\t") or_continue
		e.unit = strings.split_iterator(&f, "\t") or_continue
		v := strings.split_iterator(&f, "\t") or_continue
		if x, ok := parse_float(v); ok && finite(x) do e.value = x
		if e.value == nil do e.text = v
		if m, okm := strings.split_iterator(&f, "\t"); okm {
			if x, ok := parse_float(m); ok do e.max = x
		}
		rows[n] = e
		n += 1
	}
	return n
}

// ---------------------------------------------------------------- battery

// Battery details (macOS AppleSmartBattery, Linux power_supply).
Battery :: struct {
	pct:           Maybe(f64),
	state:         string, // charging, discharging, full, not charging, on AC
	cycles:        Maybe(f64),
	design_cycles: Maybe(f64),
	health:        Maybe(f64), // % of design capacity
	full_mah:      Maybe(f64),
	design_mah:    Maybe(f64),
	full_wh:       Maybe(f64),
	design_wh:     Maybe(f64),
	watts:         Maybe(f64), // + charging, - discharging
	volts:         Maybe(f64),
	amps:          Maybe(f64),
	temp:          Maybe(f64),
	minutes:       Maybe(f64), // to empty (discharging) or to full (charging)
	adapter_w:     Maybe(f64),
}

battery_write :: proc(b: ^Battery, out: ^Buf) {
	g :: "battery"
	sensor_write_row(out, g, "Charge", "%", b.pct, 100)
	if len(b.state) > 0 do sensor_write_text(out, g, "State", b.state)
	sensor_write_row(out, g, "Health", "%", b.health, 100)
	sensor_write_row(out, g, "Cycles", "cycles", b.cycles, b.design_cycles)
	sensor_write_row(out, g, "Full charge", "mAh", b.full_mah, b.design_mah)
	sensor_write_row(out, g, "Full charge", "Wh", b.full_wh, b.design_wh)
	sensor_write_row(out, g, "Power", "W", b.watts, nil)
	sensor_write_row(out, g, "Voltage", "V", b.volts, nil)
	sensor_write_row(out, g, "Current", "A", b.amps, nil)
	sensor_write_row(out, g, "Temperature", "C", b.temp, nil)
	w, okw := b.watts.?
	sensor_write_row(out, g, okw && w > 0 ? "Time to full" : "Time left", "min", b.minutes, nil)
	sensor_write_row(out, g, "Adapter", "W", b.adapter_w, nil)
}

@(private = "file")
div_opt :: proc(x: Maybe(f64), d: f64) -> Maybe(f64) {
	if v, ok := x.?; ok do return v / d
	return nil
}

// Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines).
parse_uevent :: proc(text: string) -> Battery {
	b: Battery
	st := ""
	en_now, ch_now, cur, pw: Maybe(f64)
	it := text
	for line in strings.split_iterator(&it, "\n") {
		eq := strings.index_byte(line, '=')
		if eq < 0 || !strings.has_prefix(line, "POWER_SUPPLY_") do continue
		k := line[len("POWER_SUPPLY_"):eq]
		v := line[eq + 1:]
		x: Maybe(f64)
		if f, ok := parse_float(v); ok do x = f
		switch k {
		case "STATUS":
			st = v
		case "CAPACITY":
			b.pct = x
		case "CYCLE_COUNT":
			b.cycles = x
		case "ENERGY_FULL":
			b.full_wh = div_opt(x, 1e6)
		case "ENERGY_FULL_DESIGN":
			b.design_wh = div_opt(x, 1e6)
		case "ENERGY_NOW":
			en_now = div_opt(x, 1e6)
		case "CHARGE_FULL":
			b.full_mah = div_opt(x, 1e3)
		case "CHARGE_FULL_DESIGN":
			b.design_mah = div_opt(x, 1e3)
		case "CHARGE_NOW":
			ch_now = div_opt(x, 1e3)
		case "POWER_NOW":
			pw = div_opt(x, 1e6)
		case "CURRENT_NOW":
			cur = div_opt(x, 1e6)
		case "VOLTAGE_NOW":
			b.volts = div_opt(x, 1e6)
		case "TEMP":
			b.temp = div_opt(x, 10)
		}
	}
	switch st {
	case "Charging":
		b.state = "charging"
	case "Discharging":
		b.state = "discharging"
	case "Full":
		b.state = "full"
	case "Not charging":
		b.state = "not charging"
	case:
		b.state = ""
	}
	sign: f64 = b.state == "discharging" ? -1 : 1
	if pw == nil {
		a, oka := cur.?
		v, okv := b.volts.?
		if oka && okv do pw = a * v
	}
	if p, ok := pw.?; ok do b.watts = sign * abs(p)
	if a, ok := cur.?; ok do b.amps = sign * abs(a)
	fw, okfw := b.full_wh.?
	dw, okdw := b.design_wh.?
	fm, okfm := b.full_mah.?
	dm, okdm := b.design_mah.?
	if okfw && okdw && dw > 0 {
		b.health = 100 * fw / dw
	} else if okfm && okdm && dm > 0 {
		b.health = 100 * fm / dm
	}
	// time left from energy (or charge) and the current draw
	if w, ok := b.watts.?; ok && abs(w) > 0.05 {
		if e, oke := en_now.?; oke {
			full := okfw ? fw : e
			b.minutes = 60 * (w < 0 ? e : max(full - e, 0)) / abs(w)
		} else if q, okq := ch_now.?; okq {
			if a, oka := b.amps.?; oka && abs(a) > 0.001 {
				full := okfm ? fm : q
				b.minutes = 60 * (a < 0 ? q : max(full - q, 0)) / 1000 / abs(a)
			}
		}
	}
	if len(b.state) == 0 && b.pct == nil do return {}
	return b
}

// ---------------------------------------------------------------- Linux hwmon

// Group of an hwmon chip by its driver name.
chip_group :: proc(name: string) -> string {
	sw :: strings.has_prefix
	switch name {
	case "k10temp", "zenpower", "coretemp", "cpu_thermal":
		return "cpu"
	case "amdgpu", "radeon", "nouveau", "i915", "xe":
		return "gpu"
	case "nvme", "drivetemp":
		return "drives"
	case "spd5118", "jc42":
		return "memory"
	case "battery":
		return "battery"
	case "gigabyte_wmi", "dell_smm", "thinkpad":
		return "board"
	}
	if sw(name, "x86_pkg") do return "cpu"
	if sw(name, "BAT") do return "battery"
	if sw(name, "nct") || sw(name, "it8") || sw(name, "w83") || sw(name, "f71") || sw(name, "asus") || sw(name, "applesmc") do return "board"
	return "other"
}

Hw_Kind :: enum {
	Temp,
	Fan,
	In,
	Curr,
	Power,
}
@(private = "file")
KIND_PREFIX := [Hw_Kind]string {
	.Temp  = "temp",
	.Fan   = "fan",
	.In    = "in",
	.Curr  = "curr",
	.Power = "power",
}
@(private = "file")
KIND_UNIT := [Hw_Kind]string {
	.Temp  = "C",
	.Fan   = "rpm",
	.In    = "V",
	.Curr  = "A",
	.Power = "W",
}
@(private = "file")
KIND_DIV := [Hw_Kind]f64 {
	.Temp  = 1000,
	.Fan   = 1,
	.In    = 1000,
	.Curr  = 1000,
	.Power = 1e6,
}

// "temp3_input" -> (temp, 3); also power1_average.
hwmon_file :: proc(name: string) -> (kind: Hw_Kind, n: u32, ok: bool) {
	us := strings.index_byte(name, '_')
	if us < 0 do return
	suffix := name[us + 1:]
	if suffix != "input" && suffix != "average" do return
	for p, k in KIND_PREFIX {
		if !strings.has_prefix(name, p) do continue
		digits := name[len(p):us]
		if len(digits) == 0 do continue
		v, okv := parse_uint(digits)
		if !okv || v > u64(max(u32)) do continue
		// power: prefer *_input, *_average only when no input exists
		if suffix != "input" && k != .Power do return
		return k, u32(v), true
	}
	return
}

// A plausible reading (absent sensors report 0, -273 or huge values).
hw_plausible :: proc(kind: Hw_Kind, v: f64) -> bool {
	switch kind {
	case .Temp:
		return v > -40 && v < 200 && v != 0
	case .Fan:
		return v >= 0 && v < 30000
	case .In:
		return v > -100 && v < 1000
	case .Curr:
		return v > -1000 && v < 1000
	case .Power:
		return v >= 0 && v < 5000
	}
	return false
}

Hw_Item :: struct {
	fd:        posix.FD,
	kind:      Hw_Kind,
	group:     string, // static string
	label:     [64]u8,
	label_len: int,
	max:       Maybe(f64),
	slow:      bool, // nvme / drivetemp: device commands, every 10 s
	board:     bool,
	// read periodically by the collector (t.board, fan.N)
	stored:    bool,
	value:     Maybe(f64),
}

hw_item_label :: proc(it: ^Hw_Item) -> string {
	return string(it.label[:it.label_len])
}

// Every hwmon reading (Linux), read on demand at most every 2 s (drive
// sensors every 10 s).
Hwmon :: struct {
	root:    string,
	items:   [dynamic]Hw_Item,
	scan_ns: u64,
	read_ns: u64,
	slow_ns: u64,
}

hwmon_init :: proc(h: ^Hwmon) {
	h^ = {}
	h.root = "/sys/class/hwmon"
}

hwmon_destroy :: proc(h: ^Hwmon) {
	hwmon_close_all(h)
	delete(h.items)
}

@(private = "file")
hwmon_close_all :: proc(h: ^Hwmon) {
	for it in h.items do posix.close(it.fd)
	clear(&h.items)
}

hwmon_scan :: proc(h: ^Hwmon) {
	hwmon_close_all(h)
	names, ok := list_dir(h.root, context.temp_allocator)
	if !ok do return
	if len(names) > 64 do names = names[:64]
	for &n in names do n = n[:min(len(n), 15)]
	// hwmonN in numeric order, so the list order is stable
	slice.sort_by(names, proc(x, y: string) -> bool {
		if len(x) != len(y) do return len(x) < len(y)
		return x < y
	})
	for n in names do hwmon_scan_chip(h, n)
}

@(private = "file")
Hw_File :: struct {
	name: string,
	kind: Hw_Kind,
	n:    u32,
}

@(private = "file")
hwmon_scan_chip :: proc(h: ^Hwmon, hw: string) {
	vb: [64]u8
	chip_raw, okc := read_small(tprintf("%s/%s/name", h.root, hw), vb[:])
	if !okc do return
	chip := strings.clone(chip_raw[:min(len(chip_raw), 64)], context.temp_allocator)
	group := chip_group(chip)
	// a drive's sensors are named after the drive (nvme0, sda)
	if chip == "nvme" {
		lb: [256]u8
		n := posix.readlink(cz(tprintf("%s/%s/device", h.root, hw)), &lb[0], len(lb))
		if n > 0 {
			t := string(lb[:n])
			base := t[strings.last_index_byte(t, '/') + 1:]
			if strings.has_prefix(base, "nvme") do chip = strings.clone(base[:min(len(base), 64)], context.temp_allocator)
		}
	} else if chip == "drivetemp" {
		if disks, okd := list_dir(tprintf("%s/%s/device/block", h.root, hw), context.temp_allocator); okd && len(disks) > 0 {
			chip = disks[0][:min(len(disks[0]), 64)]
		}
	}
	dir := tprintf("%s/%s", h.root, hw)
	files := make([dynamic]Hw_File, context.temp_allocator)
	if list, okl := list_dir(dir, context.temp_allocator); okl {
		for f in list {
			if len(files) == 128 || len(f) >= 24 do continue
			k, n, okf := hwmon_file(f)
			if !okf do continue
			append(&files, Hw_File{f, k, n})
		}
	}
	slice.sort_by(files[:], proc(a, b: Hw_File) -> bool {
		if a.kind != b.kind do return int(a.kind) < int(b.kind)
		if a.n != b.n do return a.n < b.n
		// *_input before *_average
		return strings.has_suffix(a.name, "_input") && !strings.has_suffix(b.name, "_input")
	})
	for f, fi in files {
		// power: skip *_average when *_input of the same sensor exists
		if f.kind == .Power && strings.has_suffix(f.name, "_average") && fi > 0 {
			pf := files[fi - 1]
			if pf.kind == .Power && pf.n == f.n do continue
		}
		fd, err := open_read(tprintf("%s/%s", dir, f.name))
		if err != .None do continue
		item := Hw_Item {
			fd   = fd,
			kind = f.kind,
		}
		switch {
		case f.kind == .Fan && group != "gpu":
			item.group = "fans"
		case f.kind == .In:
			item.group = group == "gpu" ? group : "voltage"
		case f.kind == .Curr:
			item.group = group == "gpu" ? group : "current"
		case:
			item.group = group
		}
		item.board = group == "board" && f.kind == .Temp
		item.slow = group == "drives"
		item.stored = item.board || (f.kind == .Fan && item.group == "fans")
		pre := KIND_PREFIX[f.kind]
		lb2: [64]u8
		text: string
		if lab, okl := read_small(tprintf("%s/%s%d_label", dir, pre, f.n), lb2[:]); okl {
			text = len(lab) > 0 ? tprintf("%s %s", chip, lab) : chip
		} else {
			text = tprintf("%s %s%d", chip, pre, f.n)
		}
		v := utf8_prefix(text, len(item.label))
		copy(item.label[:], v)
		item.label_len = len(v)
		mb: [32]u8
		div := KIND_DIV[f.kind]
		max_name: string
		switch f.kind {
		case .Temp:
			max_name = "crit"
		case .Fan, .In, .Curr:
			max_name = "max"
		case .Power:
			max_name = "cap"
		}
		if ms, okm := read_small(tprintf("%s/%s%d_%s", dir, pre, f.n, max_name), mb[:]); okm {
			if m, okf := parse_float(ms); okf && m > 0 do item.max = m / div
		}
		append(&h.items, item)
	}
}

// Read every item for the panel (scan first if needed), at most every 2 s;
// drive sensors (device commands) at most every 10 s.
hwmon_refresh_all :: proc(h: ^Hwmon, now_ns: u64) {
	if h.scan_ns == 0 {
		hwmon_scan(h)
		h.scan_ns = now_ns
	}
	if h.read_ns != 0 && now_ns - h.read_ns < 2_000_000_000 do return
	h.read_ns = now_ns
	slow := h.slow_ns == 0 || now_ns - h.slow_ns >= 10_000_000_000
	if slow do h.slow_ns = now_ns
	for &it in h.items {
		if it.slow && !slow && it.value != nil do continue
		hw_read_item(&it)
	}
}

// Read only the items kept as series (board temperatures, fans).
hwmon_refresh_stored :: proc(h: ^Hwmon) {
	for &it in h.items do if it.stored do hw_read_item(&it)
}

hwmon_value_at :: proc(h: ^Hwmon, i: int) -> Maybe(f64) {
	return i < len(h.items) ? h.items[i].value : nil
}

@(private = "file")
hw_read_item :: proc(it: ^Hw_Item) {
	b: [32]u8
	s, err := pread_once(it.fd, b[:])
	if err != .None {
		it.value = nil
		return
	}
	x, ok := parse_float(strings.trim(string(s), " \n"))
	if !ok {
		it.value = nil
		return
	}
	v := x / KIND_DIV[it.kind]
	it.value = hw_plausible(it.kind, v) ? Maybe(f64)(v) : nil
}

hwmon_write :: proc(h: ^Hwmon, out: ^Buf) {
	for &it in h.items do sensor_write_row(out, it.group, hw_item_label(&it), KIND_UNIT[it.kind], it.value, it.max)
}

// Hottest motherboard temperature (t.board), from the last refresh.
hwmon_board_max :: proc(h: ^Hwmon) -> Maybe(f64) {
	m: Maybe(f64)
	for it in h.items {
		if !it.board do continue
		v, ok := it.value.?
		if !ok do continue
		if x, okx := m.?; okx do m = max(x, v)
		else do m = v
	}
	return m
}

// Linux batteries: the first power_supply of type Battery (uevent).
linux_battery :: proc(buf: []u8) -> (Battery, bool) {
	names, ok := list_dir("/sys/class/power_supply", context.temp_allocator)
	if !ok do return {}, false
	for name in names {
		tb: [32]u8
		ty, okt := read_small(tprintf("/sys/class/power_supply/%s/type", name), tb[:])
		if !okt || ty != "Battery" do continue
		fd, err := open_read(tprintf("/sys/class/power_supply/%s/uevent", name))
		if err != .None do continue
		text, e2 := pread_all(fd, buf)
		fd_close(fd)
		if e2 != .None do continue
		b := parse_uevent(string(text))
		if b.pct != nil || len(b.state) > 0 do return b, true
	}
	return {}, false
}

// ---------------------------------------------------------------- macOS SMC keys

// Group and descriptive label prefix of an Apple Silicon SMC key. Key
// meanings beyond these prefixes are model-specific and undocumented, so
// labels keep the raw key ("P-core Tp01").
smc_group :: proc(key: string) -> (group: string, what: string, ok: bool) {
	if len(key) != 4 do return
	k1 := key[1]
	switch key[0] {
	case 'T':
		if key[2:] == "0P" && k1 == 's' do return "other", "Palm rest", true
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
		return "power", smc_power_name(key), true
	case 'V':
		return "voltage", key == "VD0R" ? "DC in" : "", true
	case 'I':
		return "current", key == "ID0R" ? "DC in" : "", true
	}
	return
}

@(private = "file")
smc_power_name :: proc(key: string) -> string {
	switch key {
	case "PSTR":
		return "System total"
	case "PDTR":
		return "DC in"
	case "PPBR":
		return "Battery"
	case "PDBR", "PBwo":
		return "Display"
	}
	return ""
}
