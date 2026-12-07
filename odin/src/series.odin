// Series registry and naming conventions (units, display, thresholds).
package vitals

import "core:fmt"
import "core:math"
import "core:strings"

Series :: struct {
	name:  string,
	scale: u32,
}

Registry :: struct {
	list:       [dynamic]Series,
	// Bumped whenever a series is added (clients resend the directory).
	generation: u32,
}

reg_destroy :: proc(r: ^Registry) {
	for s in r.list do delete(s.name)
	delete(r.list)
}

reg_count :: #force_inline proc(r: ^Registry) -> int {
	return len(r.list)
}

reg_find :: proc(r: ^Registry, name: string) -> (u32, bool) {
	for s, i in r.list do if s.name == name do return u32(i), true
	return 0, false
}

// Return the id for name, adding it when new.
reg_add :: proc(r: ^Registry, name: string, scale: u32) -> u32 {
	if id, ok := reg_find(r, name); ok do return id
	append(&r.list, Series{name = strings.clone(name), scale = scale})
	r.generation += 1
	return u32(len(r.list) - 1)
}

reg_addf :: proc(r: ^Registry, scale: u32, format: string, args: ..any) -> u32 {
	buf: [128]u8
	name := fmt.bprintf(buf[:], format, ..args)
	return reg_add(r, name, scale)
}

reg_get :: #force_inline proc(r: ^Registry, id: u32) -> Series {
	return r.list[id]
}

// A sample: one value per registry id (MISSING when not measured).
Sample :: struct {
	t:    i64,
	vals: [dynamic]i64,
}

sample_reset :: proc(s: ^Sample, n: int, t: i64) {
	resize(&s.vals, n)
	for &v in s.vals do v = MISSING
	s.t = t
}

sample_set :: proc(s: ^Sample, id: u32, v: i64) {
	for int(id) >= len(s.vals) do append(&s.vals, MISSING)
	s.vals[id] = v
}

// Store a real value: stored = round(v * scale).
sample_setf :: proc(s: ^Sample, id: u32, scale: u32, v: f64) {
	if math.is_nan(v) || math.is_inf(v) do return
	sample_set(s, id, i64(roundf(clamp(v * f64(scale), -2e9, 2e9))))
}

sample_get :: proc(s: ^Sample, id: u32) -> i64 {
	return int(id) < len(s.vals) ? s.vals[id] : MISSING
}

sample_destroy :: proc(s: ^Sample) {
	delete(s.vals)
}

Unit :: enum {
	pct,
	mib,
	kibps,
	watts,
	celsius,
	count,
	mhz,
	load,
	ratio,
	mbytes,
	rpm,
	none,
}

// Infer a display unit from a series name.
unit_of :: proc(name: string) -> Unit {
	sw :: strings.has_prefix
	ew :: strings.has_suffix
	if sw(name, "p.") || name == "batt.w" do return .watts
	if sw(name, "fan.") do return .rpm
	if sw(name, "t.") || ew(name, ".temp") do return .celsius
	if sw(name, "n.") && (ew(name, ".rxtot") || ew(name, ".txtot")) do return .mib
	if name == "cpu.mhz" do return .mhz
	if sw(name, "n.") || (sw(name, "d.") && (ew(name, ".r") || ew(name, ".w"))) do return .kibps
	if sw(name, "d.") && ew(name, ".u") do return .pct
	if sw(name, "mem.") || sw(name, "swap.used") || sw(name, "swap.total") || sw(name, "zram.") || name == "arc.size" do return .mib
	if sw(name, "g") && (ew(name, ".mem") || ew(name, ".memt")) do return .mib
	if sw(name, "g") && (ew(name, ".pw") || ew(name, ".pl")) do return .watts
	if sw(name, "g") && ew(name, ".t") do return .celsius
	if sw(name, "g") && (ew(name, ".sm") || ew(name, ".mclk")) do return .mhz
	if name == "load1" || name == "load5" || name == "load15" do return .load
	if sw(name, "cpu") || sw(name, "c.") || sw(name, "psi.") || name == "arc.hit" || ew(name, ".u") || ew(name, ".mu") || name == "batt" do return .pct
	return .count
}

unit_suffix :: proc(u: Unit) -> string {
	#partial switch u {
	case .pct:
		return "%"
	case .mib:
		return "MiB"
	case .kibps:
		return "KiB/s"
	case .watts:
		return "W"
	case .celsius:
		return "C"
	case .mhz:
		return "MHz"
	case .mbytes:
		return "MB"
	case .rpm:
		return "rpm"
	}
	return ""
}

// Default "% time at or above" thresholds for summary.
default_threshold :: proc(name: string) -> (f64, bool) {
	if name == "cpu" do return 90, true
	if name == "t.cpu" do return 85, true
	if strings.has_prefix(name, "g") && strings.has_suffix(name, ".t") do return 80, true
	if strings.has_prefix(name, "g") && strings.has_suffix(name, ".u") do return 90, true
	if strings.has_prefix(name, "psi.mem") do return 10, true
	if strings.has_prefix(name, "psi.io") do return 20, true
	if strings.has_prefix(name, "d.") && strings.has_suffix(name, ".u") do return 90, true
	return 0, false
}
