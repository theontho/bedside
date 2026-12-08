// Whole-machine ("wall") power from the recorded series, shared by the TUI
// cost line, summary and export. Rules, in order:
//   1. p.wall (smart plug)                       -> measured at the wall
//   2. p.sys  (macOS battery controller / SMC)   -> whole machine, DC side
//   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
//      parts = p.apu, or p.cpu + p.gpu + p.ane + p.dram, or p.pkg + every gN.pw / aN.pw.
package vitals

import "core:strings"

Energy_Method :: enum {
	plug,
	system,
	estimate,
}

Wall :: struct {
	w:      f64,
	method: Energy_Method,
}

Energy_Params :: struct {
	baseline_watts: f64,
	psu_efficiency: f64,
}

// look(ctx, name) gives the real value of a series.
Lookup :: struct {
	ctx: rawptr,
	get: proc(ctx: rawptr, name: string) -> (f64, bool),
}

wall_power :: proc(look: Lookup, names: []string, p: Energy_Params) -> (Wall, bool) {
	if w, ok := look.get(look.ctx, "p.wall"); ok do return {w, .plug}, true
	if w, ok := look.get(look.ctx, "p.sys"); ok do return {w, .system}, true
	parts: f64
	have := false
	if w, ok := look.get(look.ctx, "p.apu"); ok {
		parts = w
		have = true
	} else if w2, ok2 := look.get(look.ctx, "p.cpu"); ok2 {
		g, _ := look.get(look.ctx, "p.gpu")
		a, _ := look.get(look.ctx, "p.ane")
		d, _ := look.get(look.ctx, "p.dram")
		parts = w2 + g + a + d
		have = true
	} else {
		if w3, ok3 := look.get(look.ctx, "p.pkg"); ok3 {
			parts = w3
			have = true
		}
		for n in names {
			if !is_gpu_power(n) do continue
			if w4, ok4 := look.get(look.ctx, n); ok4 {
				parts += w4
				have = true
			}
		}
	}
	if !have do return {}, false
	return {(parts + p.baseline_watts) / max(p.psu_efficiency, 0.1), .estimate}, true
}

// gN.pw (NVIDIA) and aN.pw (discrete AMD).
is_gpu_power :: proc(n: string) -> bool {
	if len(n) < 5 || !(n[0] == 'g' || n[0] == 'a') || !(n[1] >= '0' && n[1] <= '9') do return false
	return strings.has_suffix(n, ".pw")
}

// The series wall_power may read, for a query.
energy_inputs :: proc(names: []string, out: ^[dynamic]string) {
	fixed := [?]string{"p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg"}
	for n in names {
		want := is_gpu_power(n)
		for f in fixed do want = want || n == f
		if want do append(out, n)
	}
}

method_text :: proc(m: Energy_Method) -> string {
	switch m {
	case .plug:
		return "measured at the wall (smart plug)"
	case .system:
		return "whole machine (battery controller)"
	case .estimate:
		return "estimated: (measured parts + baseline) / PSU efficiency"
	}
	return ""
}
