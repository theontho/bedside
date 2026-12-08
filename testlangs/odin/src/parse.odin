// Allocation-free parsers for /proc and /sys text (Linux), port of parse.zig.
// Every name is prefixed px_ (the package is shared with the other platforms).
package vitals

import "core:strings"

px_u64 :: proc(s: string) -> (u64, bool) {
	return parse_uint(s)
}

px_i64 :: proc(s: string) -> (i64, bool) {
	return parse_int(strings.trim(s, " \n\t"))
}

// Next field split on spaces/tabs (Zig tokenizeAny " \t").
px_field :: proc(s: ^string) -> (string, bool) {
	t := s^
	i := 0
	for i < len(t) && (t[i] == ' ' || t[i] == '\t') do i += 1
	if i >= len(t) {
		s^ = ""
		return "", false
	}
	j := i
	for j < len(t) && t[j] != ' ' && t[j] != '\t' do j += 1
	s^ = t[j:]
	return t[i:j], true
}

// Next line split on '\n' (Zig splitScalar: also yields a trailing empty line).
px_line :: proc(s: ^string, done: ^bool) -> (string, bool) {
	if done^ do return "", false
	t := s^
	if i := strings.index_byte(t, '\n'); i >= 0 {
		s^ = t[i + 1:]
		return t[:i], true
	}
	done^ = true
	return t, true
}

Px_Lines :: struct {
	rest: string,
	done: bool,
}

px_next_line :: proc(it: ^Px_Lines) -> (string, bool) {
	return px_line(&it.rest, &it.done)
}

// ---------------------------------------------------------------- /proc/stat

CpuTicks :: [8]u64 // user nice system idle iowait irq softirq steal

Px_Stat :: struct {
	total:         CpuTicks,
	ncores:        int,
	procs_running: u64,
	procs_blocked: u64,
	forks:         u64,
}

px_stat :: proc(text: string, cores: []CpuTicks) -> Px_Stat {
	st: Px_Stat
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		if strings.has_prefix(line, "cpu") {
			f := line
			name, ok := px_field(&f)
			if !ok do continue
			ticks: CpuTicks
			for &t in ticks {
				fv, okf := px_field(&f)
				if !okf do fv = "0"
				v, okv := px_u64(fv)
				t = okv ? v : 0
			}
			if len(name) == 3 {
				st.total = ticks
			} else if st.ncores < len(cores) {
				cores[st.ncores] = ticks
				st.ncores += 1
			}
		} else if strings.has_prefix(line, "procs_running ") {
			st.procs_running, _ = px_u64(line[14:])
		} else if strings.has_prefix(line, "procs_blocked ") {
			st.procs_blocked, _ = px_u64(line[14:])
		} else if strings.has_prefix(line, "processes ") {
			st.forks, _ = px_u64(line[10:])
		}
	}
	return st
}

Px_Cpu_Split :: struct {
	busy, usr, sys, iow, nice, steal: f64,
}

px_cpu_split :: proc(prev: CpuTicks, cur: CpuTicks) -> (Px_Cpu_Split, bool) {
	d: [8]f64
	total: f64 = 0
	for i in 0 ..< 8 {
		d[i] = cur[i] >= prev[i] ? f64(cur[i] - prev[i]) : 0
		total += d[i]
	}
	if total <= 0 do return {}, false
	k := 100 / total
	return {busy = (total - d[3] - d[4]) * k, usr = d[0] * k, sys = (d[2] + d[5] + d[6]) * k, iow = d[4] * k, nice = d[1] * k, steal = d[7] * k}, true
}

// ---------------------------------------------------------------- meminfo

Px_Meminfo :: struct {
	total, free, available, buffers, cached, sreclaimable, swap_total, swap_free, sunreclaim, kernel_stack, page_tables, percpu: u64,
}

// Kernel memory that cannot be reclaimed (kB): the Linux "wired".
px_wired :: proc(m: Px_Meminfo) -> u64 {
	return sat_add_u64(sat_add_u64(sat_add_u64(m.sunreclaim, m.kernel_stack), m.page_tables), m.percpu)
}

px_meminfo :: proc(text: string) -> Px_Meminfo {
	m: Px_Meminfo
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		colon := strings.index_byte(line, ':')
		if colon < 0 do continue
		key := line[:colon]
		f := line[colon + 1:]
		fv, ok := px_field(&f)
		if !ok do continue
		v, okv := px_u64(fv)
		if !okv do continue
		switch key {
		case "MemTotal":
			m.total = v
		case "MemFree":
			m.free = v
		case "MemAvailable":
			m.available = v
		case "Buffers":
			m.buffers = v
		case "Cached":
			m.cached = v
		case "SReclaimable":
			m.sreclaimable = v
		case "SwapTotal":
			m.swap_total = v
		case "SwapFree":
			m.swap_free = v
		case "SUnreclaim":
			m.sunreclaim = v
		case "KernelStack":
			m.kernel_stack = v
		case "PageTables":
			m.page_tables = v
		case "Percpu":
			m.percpu = v
		}
	}
	return m
}

// ---------------------------------------------------------------- vmstat

Px_Vmstat :: struct {
	pswpin, pswpout, pgmajfault: u64,
}

px_vmstat :: proc(text: string) -> Px_Vmstat {
	v: Px_Vmstat
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		f := line
		k, ok := px_field(&f)
		if !ok do continue
		nv, ok2 := px_field(&f)
		if !ok2 do continue
		n, ok3 := px_u64(nv)
		if !ok3 do continue
		switch k {
		case "pswpin":
			v.pswpin = n
		case "pswpout":
			v.pswpout = n
		case "pgmajfault":
			v.pgmajfault = n
		}
	}
	return v
}

// ---------------------------------------------------------------- pressure

Px_Pressure :: struct {
	some_us:    Maybe(u64),
	full_us:    Maybe(u64),
	some_avg10: Maybe(f64),
}

px_pressure :: proc(text: string) -> Px_Pressure {
	p: Px_Pressure
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		f := line
		kind, ok := px_field(&f)
		if !ok do continue
		total: Maybe(u64)
		avg10: Maybe(f64)
		for kv in px_field(&f) {
			if strings.has_prefix(kv, "total=") {
				if v, okv := px_u64(kv[6:]); okv do total = v
				else do total = nil
			}
			if strings.has_prefix(kv, "avg10=") {
				if v, okv := parse_float(kv[6:]); okv do avg10 = v
				else do avg10 = nil
			}
		}
		if kind == "some" {
			p.some_us = total
			p.some_avg10 = avg10
		} else if kind == "full" {
			p.full_us = total
		}
	}
	return p
}

// ---------------------------------------------------------------- diskstats / net

Px_Disk :: struct {
	name:       string,
	rd_sectors: u64,
	wr_sectors: u64,
	io_ms:      u64,
}

px_next_disk :: proc(it: ^Px_Lines) -> (Px_Disk, bool) {
	for line in px_next_line(it) {
		f := line
		cols: [14]string
		n := 0
		for n < 14 {
			c, ok := px_field(&f)
			if !ok do break
			cols[n] = c
			n += 1
		}
		if n < 14 do continue
		r, _ := px_u64(cols[5])
		w, _ := px_u64(cols[9])
		io, _ := px_u64(cols[12])
		return {name = cols[2], rd_sectors = r, wr_sectors = w, io_ms = io}, true
	}
	return {}, false
}

Px_Net :: struct {
	name: string,
	rx:   u64,
	tx:   u64,
}

px_next_net :: proc(it: ^Px_Lines) -> (Px_Net, bool) {
	for line in px_next_line(it) {
		colon := strings.index_byte(line, ':')
		if colon < 0 do continue
		name := strings.trim(line[:colon], " ")
		f := line[colon + 1:]
		cols: [9]u64
		n := 0
		for n < 9 {
			c, ok := px_field(&f)
			if !ok do break
			v, okv := px_u64(c)
			cols[n] = okv ? v : 0
			n += 1
		}
		if n < 9 do continue
		return {name = name, rx = cols[0], tx = cols[8]}, true
	}
	return {}, false
}

// ---------------------------------------------------------------- zfs / zram / misc

Px_Arc :: struct {
	size, hits, misses: u64,
}

px_arcstats :: proc(text: string) -> Px_Arc {
	a: Px_Arc
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		f := line
		k, ok := px_field(&f)
		if !ok do continue
		_, ok2 := px_field(&f)
		if !ok2 do continue
		vs, ok3 := px_field(&f)
		if !ok3 do continue
		v, ok4 := px_u64(vs)
		if !ok4 do continue
		switch k {
		case "size":
			a.size = v
		case "hits":
			a.hits = v
		case "misses":
			a.misses = v
		}
	}
	return a
}

// zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes.
px_mm_stat :: proc(text: string) -> (out: [3]u64, ok: bool) {
	f := text
	for &o in out {
		s := px_field(&f) or_return
		o = px_u64(s) or_return
	}
	return out, true
}

// 1, 5 and 15-minute load averages from /proc/loadavg.
px_load :: proc(text: string) -> (out: [3]f64, ok: bool) {
	f := text
	for &o in out {
		s := px_field(&f) or_return
		o = parse_float(s) or_return
	}
	return out, true
}

px_btime :: proc(text: string) -> (i64, bool) {
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		if strings.has_prefix(line, "btime ") do return px_i64(line[6:])
	}
	return 0, false
}

// Average "cpu MHz" over the processors listed in /proc/cpuinfo.
px_cpuinfo_mhz :: proc(text: string) -> (f64, bool) {
	it := Px_Lines{rest = text}
	sum: f64 = 0
	n := 0
	for line in px_next_line(&it) {
		if !strings.has_prefix(line, "cpu MHz") do continue
		colon := strings.index_byte(line, ':')
		if colon < 0 do continue
		v, ok := parse_float(strings.trim(line[colon + 1:], " \t"))
		if !ok do continue
		sum += v
		n += 1
	}
	if n == 0 do return 0, false
	return sum / f64(n), true
}

// coretemp label "Core 7" -> 7.
px_core_label :: proc(label: string) -> (u32, bool) {
	l := strings.trim(label, " \n")
	if !strings.has_prefix(l, "Core ") do return 0, false
	v, ok := parse_uint(l[5:])
	if !ok || v > u64(max(u32)) do return 0, false
	return u32(v), true
}

// APU power split from an amdgpu gpu_metrics v2.x table (watts).
Px_Apu_Split :: struct {
	socket: Maybe(f64),
	cpu:    f64,
	soc:    f64,
	gfx:    Maybe(f64),
}

px_gpu_metrics_v2 :: proc(b: []u8) -> (Px_Apu_Split, bool) {
	if len(b) < 64 || b[2] != 2 do return {}, false
	rd :: proc(x: []u8, off: int) -> u16 {return u16(x[off]) | u16(x[off + 1]) << 8}
	sock := rd(b, 40)
	cpu := rd(b, 42)
	soc := rd(b, 44)
	gfx := rd(b, 46)
	if cpu == 0xFFFF || soc == 0xFFFF do return {}, false
	out: Px_Apu_Split
	if sock > 0 && sock < 1000 do out.socket = f64(sock)
	out.cpu = f64(cpu) / 1000
	out.soc = f64(soc) / 1000
	if s, ok := out.socket.?; ok && out.cpu > s * 1.5 + 5 do return {}, false
	if gfx != 0xFFFF do out.gfx = f64(gfx) / 1000
	return out, true
}

// cgroup cpu.stat: usage/user/system usec.
Px_Cpu_Stat :: struct {
	usage_us, user_us, system_us: u64,
}

px_cpu_stat :: proc(text: string) -> Px_Cpu_Stat {
	c: Px_Cpu_Stat
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		f := line
		k, ok := px_field(&f)
		if !ok do continue
		vs, ok2 := px_field(&f)
		if !ok2 do continue
		v, ok3 := px_u64(vs)
		if !ok3 do continue
		switch k {
		case "usage_usec":
			c.usage_us = v
		case "user_usec":
			c.user_us = v
		case "system_usec":
			c.system_us = v
		}
	}
	return c
}

// Increase of a counter that wraps at max (RAPL energy_uj): a counter that
// went down wrapped once, unless the range is unknown or the previous value
// lies above the stated maximum (then the delta is unknown: 0).
wrap_delta :: proc(cur, prev, max_v: u64) -> u64 {
	if cur >= prev do return cur - prev
	if max_v == 0 || prev > max_v do return 0
	return sat_add_u64(cur, max_v - prev)
}

// cgroup io.stat summed over devices: rbytes, wbytes.
px_io_stat :: proc(text: string) -> [2]u64 {
	out: [2]u64
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		f := line
		if _, ok := px_field(&f); !ok do continue
		for kv in px_field(&f) {
			if strings.has_prefix(kv, "rbytes=") {
				v, _ := px_u64(kv[7:])
				out[0] = sat_add_u64(out[0], v)
			}
			if strings.has_prefix(kv, "wbytes=") {
				v, _ := px_u64(kv[7:])
				out[1] = sat_add_u64(out[1], v)
			}
		}
	}
	return out
}

// The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path").
px_cgroup_v2_path :: proc(text: string) -> (string, bool) {
	it := Px_Lines{rest = text}
	for line in px_next_line(&it) {
		if strings.has_prefix(line, "0::") do return line[3:], true
	}
	return "", false
}
