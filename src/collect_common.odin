// Helpers shared by the macOS and Linux collectors.
package vitals

import "core:math"
import "core:strings"

// Round to digits significant figures (rates rarely need more; it compresses).
sig :: proc(v: f64, digits: u8) -> f64 {
	if !(v > 0) do return 0
	mag := math.floor(math.log10(v)) + 1
	p := math.pow(10.0, mag - f64(digits))
	if p <= 1 do return roundf(v)
	return roundf(v / p) * p
}

// Coding-agent process kinds: 0 claude, 1 codex, 2 node.
agent_kind :: proc(comm: string) -> (int, bool) {
	if comm == "claude" do return 0, true
	// Claude Code's native binary is named after its version (e.g. 2.1.3)
	dots := 0
	ok := len(comm) > 0
	for ch in transmute([]u8)comm {
		if ch == '.' do dots += 1
		else if !(ch >= '0' && ch <= '9') do ok = false
	}
	if ok && dots == 2 do return 0, true
	if comm == "codex" do return 1, true
	if comm == "node" || strings.has_prefix(comm, "node-") do return 2, true
	return 0, false
}

// "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core".
clean_cpu_name :: proc(raw: string, allocator := context.temp_allocator) -> string {
	junk := [?]string{"AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics"}
	tmp := make([dynamic]u8, 0, len(raw), context.temp_allocator)
	i := 0
	outer: for i < len(raw) {
		for j in junk {
			if strings.has_prefix(raw[i:], j) {
				i += len(j)
				continue outer
			}
		}
		if len(tmp) < 256 do append(&tmp, raw[i])
		i += 1
	}
	words := 0
	b := strings.builder_make(allocator)
	for w in strings.split(string(tmp[:]), " ", context.temp_allocator) {
		if len(w) == 0 do continue
		if words == 4 do break
		if words > 0 do strings.write_byte(&b, ' ')
		strings.write_string(&b, w)
		words += 1
	}
	s := strings.to_string(b)
	return len(s) > 48 ? s[:48] : s
}
