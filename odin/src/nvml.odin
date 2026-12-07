#+build linux
// NVIDIA Management Library through dlopen("libnvidia-ml.so.1"). No process
// is ever spawned. Every symbol is optional except init/count/handle.
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"

foreign import nv_libc "system:c"
@(default_calling_convention = "c")
foreign nv_libc {
	@(link_name = "madvise") nv_madvise :: proc(addr: rawptr, len: c.size_t, advice: c.int) -> c.int ---
}

NV_MAX_DEVS :: 8

Nv_Dev :: rawptr
Nv_Utilization :: struct {
	gpu, memory: c.uint,
}
Nv_Memory :: struct {
	total, free, used: c.ulonglong,
}
// nvmlProcessInfo_t (v2/v3 layout).
Nv_Process_Info :: struct {
	pid:                 c.uint,
	used_gpu_memory:     c.ulonglong,
	gpu_instance_id:     c.uint,
	compute_instance_id: c.uint,
}
Nv_Process_Util :: struct {
	pid:       c.uint,
	timestamp: c.ulonglong,
	sm_util:   c.uint,
	mem_util:  c.uint,
	enc_util:  c.uint,
	dec_util:  c.uint,
}

@(private = "file")
Nv_Fns :: struct {
	init:     proc "c" () -> c.int,
	count:    proc "c" (_: ^c.uint) -> c.int,
	handle:   proc "c" (_: c.uint, _: ^Nv_Dev) -> c.int,
	name:     proc "c" (_: Nv_Dev, _: [^]u8, _: c.uint) -> c.int,
	util:     proc "c" (_: Nv_Dev, _: ^Nv_Utilization) -> c.int,
	mem:      proc "c" (_: Nv_Dev, _: ^Nv_Memory) -> c.int,
	power:    proc "c" (_: Nv_Dev, _: ^c.uint) -> c.int,
	limit:    proc "c" (_: Nv_Dev, _: ^c.uint) -> c.int,
	temp:     proc "c" (_: Nv_Dev, _: c.int, _: ^c.uint) -> c.int,
	clock:    proc "c" (_: Nv_Dev, _: c.int, _: ^c.uint) -> c.int,
	reasons:  proc "c" (_: Nv_Dev, _: ^c.ulonglong) -> c.int,
	fan:      proc "c" (_: Nv_Dev, _: ^c.uint) -> c.int,
	pstate:   proc "c" (_: Nv_Dev, _: ^c.int) -> c.int,
	compute:  proc "c" (_: Nv_Dev, _: ^c.uint, _: [^]Nv_Process_Info) -> c.int,
	graphics: proc "c" (_: Nv_Dev, _: ^c.uint, _: [^]Nv_Process_Info) -> c.int,
	putil:    proc "c" (_: Nv_Dev, _: [^]Nv_Process_Util, _: ^c.uint, _: c.ulonglong) -> c.int,
}

Nv_Stats :: struct {
	util:      Maybe(u32),
	mem_util:  Maybe(u32),
	mem_used:  Maybe(u64),
	mem_total: Maybe(u64),
	power_w:   Maybe(f64),
	limit_w:   Maybe(f64),
	temp:      Maybe(u32),
	sm_mhz:    Maybe(u32),
	mem_mhz:   Maybe(u32),
	reasons:   Maybe(u64),
	fan:       Maybe(u32),
	pstate:    Maybe(i32),
}

Nvml :: struct {
	lib:           posix.Symbol_Table,
	f:             Nv_Fns,
	devs:          [NV_MAX_DEVS]Nv_Dev,
	names:         [NV_MAX_DEVS]string,
	n:             int,
	last_putil_ts: [NV_MAX_DEVS]u64,
}

@(private = "file")
nv_sym :: proc(lib: posix.Symbol_Table, $T: typeid, names: ..cstring) -> T {
	for n in names {
		p := posix.dlsym(lib, n)
		if p != nil do return cast(T)p
	}
	return nil
}

@(private = "file")
nv_strip :: proc(s: string, prefix: string) -> string {
	return strings.has_prefix(s, prefix) ? s[len(prefix):] : s
}

// A library that found a GPU stays loaded for the life of the process.
// As in Zig, one that finds none is shut down and unloaded: on a host with
// NVIDIA's userspace but no NVIDIA GPU, nvmlInit's ~18 MiB would otherwise
// stay resident in the daemon.
nv_load :: proc(nv: ^Nvml) -> bool {
	// no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
	// first, which stays mapped after dlclose (as Zig)
	if posix.access("/proc/driver/nvidia/version", {}) != .OK do return false
	lib := posix.dlopen("libnvidia-ml.so.1", {.LAZY})
	if lib == nil do return false
	if nv_load_from(nv, lib) do return true
	nv^ = {}
	shutdown := nv_sym(lib, proc "c" () -> c.int, "nvmlShutdown")
	if shutdown != nil do shutdown() // NOT_INITIALIZED when nvmlInit failed
	posix.dlclose(lib)
	return false
}

@(private = "file")
nv_load_from :: proc(nv: ^Nvml, lib: posix.Symbol_Table) -> bool {
	f: Nv_Fns
	f.init = nv_sym(lib, type_of(f.init), "nvmlInit_v2")
	f.count = nv_sym(lib, type_of(f.count), "nvmlDeviceGetCount_v2")
	f.handle = nv_sym(lib, type_of(f.handle), "nvmlDeviceGetHandleByIndex_v2")
	if f.init == nil || f.count == nil || f.handle == nil do return false
	f.name = nv_sym(lib, type_of(f.name), "nvmlDeviceGetName")
	f.util = nv_sym(lib, type_of(f.util), "nvmlDeviceGetUtilizationRates")
	f.mem = nv_sym(lib, type_of(f.mem), "nvmlDeviceGetMemoryInfo")
	f.power = nv_sym(lib, type_of(f.power), "nvmlDeviceGetPowerUsage")
	f.limit = nv_sym(lib, type_of(f.limit), "nvmlDeviceGetEnforcedPowerLimit")
	f.temp = nv_sym(lib, type_of(f.temp), "nvmlDeviceGetTemperature")
	f.clock = nv_sym(lib, type_of(f.clock), "nvmlDeviceGetClockInfo")
	f.reasons = nv_sym(lib, type_of(f.reasons), "nvmlDeviceGetCurrentClocksEventReasons", "nvmlDeviceGetCurrentClocksThrottleReasons")
	f.fan = nv_sym(lib, type_of(f.fan), "nvmlDeviceGetFanSpeed")
	f.pstate = nv_sym(lib, type_of(f.pstate), "nvmlDeviceGetPerformanceState")
	f.compute = nv_sym(lib, type_of(f.compute), "nvmlDeviceGetComputeRunningProcesses_v3", "nvmlDeviceGetComputeRunningProcesses_v2")
	f.graphics = nv_sym(lib, type_of(f.graphics), "nvmlDeviceGetGraphicsRunningProcesses_v3", "nvmlDeviceGetGraphicsRunningProcesses_v2")
	f.putil = nv_sym(lib, type_of(f.putil), "nvmlDeviceGetProcessUtilization")
	if f.init() != 0 do return false
	nv^ = Nvml{lib = lib, f = f}
	count: c.uint = 0
	if f.count(&count) != 0 do return false
	for i: c.uint = 0; i < count && nv.n < NV_MAX_DEVS; i += 1 {
		h: Nv_Dev
		if f.handle(i, &h) != 0 do continue
		nv.devs[nv.n] = h
		buf: [96]u8
		name := "NVIDIA GPU"
		if f.name != nil && f.name(h, &buf[0], len(buf)) == 0 do name = string(cstring(&buf[0]))
		name = nv_strip(nv_strip(name, "NVIDIA "), "GeForce ")
		if len(name) > 63 do name = name[:63]
		nv.names[nv.n] = strings.clone(name)
		nv.n += 1
	}
	return nv.n > 0
}

// nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it again.
// Ask the kernel to page those anonymous mappings out (MADV_PAGEOUT).
nv_page_out_init_memory :: proc() -> int {
	mb: [65536]u8
	fd, err := open_read("/proc/self/maps")
	if err != .None do return 0
	defer fd_close(fd)
	maps, e2 := pread_all(fd, mb[:])
	if e2 != .None do return 0
	prev_nv := false
	total := 0
	it := Px_Lines{rest = string(maps)}
	for l in px_next_line(&it) {
		f := l
		rng, ok := px_field_sp(&f)
		if !ok do continue
		for _ in 0 ..< 4 do px_field_sp(&f)
		path, _ := px_field_sp(&f)
		dash := strings.index_byte(rng, '-')
		if dash < 0 do continue
		lo, ok1 := hex_u64(rng[:dash])
		hi, ok2 := hex_u64(rng[dash + 1:])
		if !ok1 || !ok2 || hi < lo do continue
		if len(path) == 0 && prev_nv && hi - lo >= 1 << 20 {
			if nv_madvise(rawptr(uintptr(lo)), c.size_t(hi - lo), 21) == 0 do total += int(hi - lo)
		}
		prev_nv = strings.contains(path, "libnvidia-ml") || strings.contains(path, "libcuda")
	}
	return total
}

// Zig tokenizeScalar(' ')
@(private = "file")
px_field_sp :: proc(s: ^string) -> (string, bool) {
	t := s^
	i := 0
	for i < len(t) && t[i] == ' ' do i += 1
	if i >= len(t) {
		s^ = ""
		return "", false
	}
	j := i
	for j < len(t) && t[j] != ' ' do j += 1
	s^ = t[j:]
	return t[i:j], true
}

@(private = "file")
hex_u64 :: proc(s: string) -> (u64, bool) {
	if len(s) == 0 || len(s) > 16 do return 0, false
	v: u64 = 0
	for ch in transmute([]u8)s {
		d: u64
		switch ch {
		case '0' ..= '9':
			d = u64(ch - '0')
		case 'a' ..= 'f':
			d = u64(ch - 'a' + 10)
		case 'A' ..= 'F':
			d = u64(ch - 'A' + 10)
		case:
			return 0, false
		}
		v = v << 4 | d
	}
	return v, true
}

// Read device i. slow also reads the rarely changing, expensive fields.
nv_read :: proc(nv: ^Nvml, i: int, slow: bool) -> Nv_Stats {
	h := nv.devs[i]
	s: Nv_Stats
	if nv.f.util != nil {
		u: Nv_Utilization
		if nv.f.util(h, &u) == 0 {
			s.util = u32(u.gpu)
			s.mem_util = u32(u.memory)
		}
	}
	if nv.f.mem != nil {
		m: Nv_Memory
		if nv.f.mem(h, &m) == 0 {
			s.mem_used = u64(m.used)
			s.mem_total = u64(m.total)
		}
	}
	x: c.uint = 0
	if nv.f.power != nil && nv.f.power(h, &x) == 0 do s.power_w = f64(x) / 1000
	if slow && nv.f.limit != nil && nv.f.limit(h, &x) == 0 do s.limit_w = f64(x) / 1000
	if nv.f.temp != nil && nv.f.temp(h, 0, &x) == 0 do s.temp = u32(x)
	if nv.f.clock != nil {
		if nv.f.clock(h, 1, &x) == 0 do s.sm_mhz = u32(x)
		if nv.f.clock(h, 2, &x) == 0 do s.mem_mhz = u32(x)
	}
	if nv.f.reasons != nil {
		r: c.ulonglong = 0
		if nv.f.reasons(h, &r) == 0 do s.reasons = u64(r)
	}
	if slow {
		if nv.f.fan != nil && nv.f.fan(h, &x) == 0 do s.fan = u32(x)
		if nv.f.pstate != nil {
			p: c.int = 0
			if nv.f.pstate(h, &p) == 0 do s.pstate = i32(p)
		}
	}
	return s
}

// Processes using device i (compute and graphics), VRAM in bytes.
nv_processes :: proc(nv: ^Nvml, i: int, out: []Nv_Process_Info) -> int {
	n := 0
	for f in ([2]type_of(nv.f.compute){nv.f.compute, nv.f.graphics}) {
		if f == nil do continue
		cnt := c.uint(len(out) - n)
		if cnt > 0 && f(nv.devs[i], &cnt, raw_data(out[n:])) == 0 do n += min(int(cnt), len(out) - n)
	}
	return n
}

// Per-process SM utilization samples since the previous call.
nv_process_util :: proc(nv: ^Nvml, i: int, out: []Nv_Process_Util) -> int {
	if nv.f.putil == nil do return 0
	cnt := c.uint(len(out))
	if nv.f.putil(nv.devs[i], raw_data(out), &cnt, c.ulonglong(nv.last_putil_ts[i])) != 0 do return 0
	n := min(int(cnt), len(out))
	newest := nv.last_putil_ts[i]
	for p in out[:n] do newest = max(newest, u64(p.timestamp))
	nv.last_putil_ts[i] = newest
	return n
}
