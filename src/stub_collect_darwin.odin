#+build darwin
// Placeholder collector (replaced by collect_darwin.odin): load averages only.
package vitals

import "core:c"

foreign import libc_stub_darwin "system:c"
@(default_calling_convention = "c")
foreign libc_stub_darwin {
	getloadavg :: proc(loads: [^]f64, n: c.int) -> c.int ---
}

Collector :: struct {
	reg:  ^Registry,
	ids:  [3]u32,
}

collector_init :: proc(col: ^Collector, reg: ^Registry) -> bool {
	col.reg = reg
	col.ids[0] = reg_add(reg, "load1", 100)
	col.ids[1] = reg_add(reg, "load5", 100)
	col.ids[2] = reg_add(reg, "load15", 100)
	return true
}

collector_sample :: proc(col: ^Collector, s: ^Sample) {
	l: [3]f64
	if getloadavg(&l[0], 3) == 3 do for i in 0 ..< 3 do sample_setf(s, col.ids[i], 100, l[i])
}

collector_info :: proc(col: ^Collector, b: ^Buf) {
	buf_string(b, "os=darwin\n")
}

collector_destroy :: proc(col: ^Collector) {}
