#+build linux
// Linux sampler: /proc and /sys through file descriptors kept open and re-read
// with pread, NVML through dlopen, RAPL through the vitals-rapl helper.
// No process is spawned per sample. Port of collect_linux.zig.
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"

LX_MAX_CORES :: 256
@(private = "file")
MAX_ITEMS :: 32
@(private = "file")
RESCAN_NS :: 60 * 1_000_000_000
@(private = "file")
SLOW_NS :: 30 * 1_000_000_000
@(private = "file")
MEDIUM_NS :: 5 * 1_000_000_000
@(private = "file")
USER_HZ :: 100
@(private = "file")
MAX_CORETEMPS :: 128

@(private = "file")
Disk_State :: struct {
	name:    string,
	r, w, u: u32,
	prev:    Maybe([3]u64),
	seen:    bool,
}

@(private = "file")
Net_State :: struct {
	name:               string,
	kind:               string,
	rx, tx, rxt, txt:   u32,
	prev:               Maybe([2]u64),
	seen:               bool,
}

@(private = "file")
Temp_State :: struct {
	name: string,
	fd:   posix.FD,
	id:   u32,
	last: Maybe(i64),
}

@(private = "file")
Amd_State :: struct {
	dev:        string,
	apu:        bool,
	busy:       posix.FD,
	vram:       posix.FD,
	gtt:        posix.FD,
	power:      posix.FD,
	metrics:    posix.FD,
	temp:       posix.FD,
	vram_total: u64,
	gtt_total:  u64,
	ids:        [10]u32, // u vram vramt gtt gttt pw cpu soc gfx t
}

// Latest whole-machine readings for the job tracker.
Lx_Shared :: struct {
	dt_s:    f64,
	busy_us: f64, // all-CPU busy time during the last interval
	pkg_w:   Maybe(f64),
	gpu_w:   [NV_MAX_DEVS]Maybe(f64),
}

@(private = "file")
Lx_Ids :: struct {
	cpu, usr, sys, iow, nice, load1, load5, load15, mhz, run, blk, forks: u32,
	psi:                                                                     [6]u32,
	mtotal, mavail, mused, mcache, mfree, mwired, mapp:                      u32,
	swused, swtotal, swin, swout, majflt, zorig, zmem, arc, archit:          u32,
	pkg, core, procs:                                                        u32,
	ag:                                                                      [3]u32,
}

Collector :: struct {
	reg:           ^Registry,
	buf:           []u8,
	cores_prev:    []CpuTicks,
	cores_cur:     []CpuTicks,
	ncores:        int,
	total_prev:    Maybe(CpuTicks),
	forks_prev:    Maybe(u64),
	prev_ns:       u64,
	fd_stat:       posix.FD,
	fd_load:       posix.FD,
	fd_mem:        posix.FD,
	fd_vm:         posix.FD,
	fd_disk:       posix.FD,
	fd_net:        posix.FD,
	fd_psi:        [3]posix.FD,
	psi_prev:      [3][2]Maybe(u64),
	vm_prev:       Maybe(Px_Vmstat),
	fd_arc:        posix.FD,
	arc_prev:      Maybe(Px_Arc),
	zram:          [8]posix.FD,
	nzram:         int,
	disks:         [dynamic]Disk_State,
	nets:          [dynamic]Net_State,
	temps:         [dynamic]Temp_State,
	amd:           [dynamic]Amd_State,
	have_nv:       bool,
	nv:            Nvml,
	nv_ids:        [NV_MAX_DEVS][12]u32,
	nv_slow:       [NV_MAX_DEVS][3]Maybe(f64),
	last_slow_dev: u64,
	nv_paged:      int,
	rapl:          Rapl,
	last_scan:     u64,
	last_slow:     u64,
	fs:            Fs,
	cpu_name:      string,
	boot_time:     Maybe(i64),
	freq_fds:      [dynamic]posix.FD,
	fd_cpuinfo:    posix.FD,
	mhz_last:      Maybe(f64),
	last_medium:   u64,
	ct_fds:        [dynamic]posix.FD,
	ct_last:       [MAX_CORETEMPS]Maybe(i64),
	ct_of_cpu:     [LX_MAX_CORES]i16,
	ct_ids:        [LX_MAX_CORES]u32,
	ct_scanned:    bool,
	shared:        Lx_Shared,
	// every hwmon reading: the sensors panel (on demand), t.board and fan.N
	hw:            Hwmon,
	board_id:      Maybe(u32),
	fan_ids:       [16]u32,
	fan_items:     [16]u16,
	nfans:         int,
	batt_id:       Maybe(u32),
	batt_buf:      [2048]u8,
	id:            Lx_Ids,
	core_ids:      [LX_MAX_CORES]u32,
}

@(private = "file")
open_or :: proc(path: string) -> posix.FD {
	fd, err := open_read(path)
	return err == .None ? fd : -1
}

collector_init :: proc(l: ^Collector, reg: ^Registry) -> bool {
	l.reg = reg
	l.buf = make([]u8, 256 * 1024)
	l.cores_prev = make([]CpuTicks, LX_MAX_CORES)
	l.cores_cur = make([]CpuTicks, LX_MAX_CORES)
	l.fd_cpuinfo = -1
	hwmon_init(&l.hw)
	for &z in l.zram do z = -1
	for &x in l.ct_of_cpu do x = -1
	l.fd_stat = open_or("/proc/stat")
	l.fd_load = open_or("/proc/loadavg")
	l.fd_mem = open_or("/proc/meminfo")
	l.fd_vm = open_or("/proc/vmstat")
	l.fd_disk = open_or("/proc/diskstats")
	l.fd_net = open_or("/proc/net/dev")
	l.fd_psi[0] = open_or("/proc/pressure/cpu")
	l.fd_psi[1] = open_or("/proc/pressure/memory")
	l.fd_psi[2] = open_or("/proc/pressure/io")
	l.fd_arc = open_or("/proc/spl/kstat/zfs/arcstats")
	register_fixed(l)
	read_cpu_name(l)
	open_freq(l)
	if nv_load(&l.nv) {
		l.have_nv = true
		nv_read(&l.nv, 0, true)
		l.nv_paged = nv_page_out_init_memory()
		names := [12]string{"u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps"}
		scales := [12]u32{1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1}
		for i in 0 ..< l.nv.n {
			for k in 0 ..< 12 do l.nv_ids[i][k] = reg_addf(reg, scales[k], "g%d.%s", i, names[k])
		}
	}
	rapl_init(&l.rapl)
	if l.rapl.mode != .none {
		l.id.pkg = reg_add(reg, "p.pkg", 10)
		l.id.core = reg_add(reg, "p.core", 10)
	}
	rescan(l)
	l.last_scan = mono_ns()
	return true
}

collector_destroy :: proc(l: ^Collector) {
	rapl_destroy(&l.rapl)
	hwmon_destroy(&l.hw)
	delete(l.buf)
	delete(l.cores_prev)
	delete(l.cores_cur)
	for d in l.disks do delete(d.name)
	for n in l.nets do delete(n.name)
	for t in l.temps do delete(t.name)
	for a in l.amd do delete(a.dev)
	delete(l.disks)
	delete(l.nets)
	delete(l.temps)
	delete(l.amd)
	delete(l.freq_fds)
	delete(l.ct_fds)
	delete(l.cpu_name)
	// the GPU names nv_load cloned (the library itself stays loaded)
	for i in 0 ..< l.nv.n do delete(l.nv.names[i])
}

@(private = "file")
register_fixed :: proc(l: ^Collector) {
	r := l.reg
	l.id.cpu = reg_add(r, "cpu", 10)
	l.id.usr = reg_add(r, "cpu.usr", 1)
	l.id.sys = reg_add(r, "cpu.sys", 1)
	l.id.iow = reg_add(r, "cpu.iow", 1)
	l.id.nice = reg_add(r, "cpu.nice", 1)
	l.id.load1 = reg_add(r, "load1", 100)
	l.id.load5 = reg_add(r, "load5", 100)
	l.id.load15 = reg_add(r, "load15", 100)
	l.id.run = reg_add(r, "procs.run", 1)
	l.id.blk = reg_add(r, "procs.blk", 1)
	l.id.forks = reg_add(r, "forks", 1)
	pn := [6]string{"psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"}
	for n, i in pn do l.id.psi[i] = reg_add(r, n, 1)
	l.id.mtotal = reg_add(r, "mem.total", 1)
	l.id.mavail = reg_add(r, "mem.avail", 1)
	l.id.mused = reg_add(r, "mem.used", 1)
	l.id.mcache = reg_add(r, "mem.cache", 1)
	l.id.mfree = reg_add(r, "mem.free", 1)
	l.id.mwired = reg_add(r, "mem.wired", 1)
	l.id.mapp = reg_add(r, "mem.app", 1)
	l.id.swused = reg_add(r, "swap.used", 1)
	l.id.swtotal = reg_add(r, "swap.total", 1)
	l.id.swin = reg_add(r, "swap.in", 1)
	l.id.swout = reg_add(r, "swap.out", 1)
	l.id.majflt = reg_add(r, "majflt", 1)
	l.id.procs = reg_add(r, "procs", 1)
	l.id.ag[0] = reg_add(r, "ag.claude", 1)
	l.id.ag[1] = reg_add(r, "ag.codex", 1)
	l.id.ag[2] = reg_add(r, "ag.node", 1)
	if l.fd_arc >= 0 {
		l.id.arc = reg_add(r, "arc.size", 1)
		l.id.archit = reg_add(r, "arc.hit", 1)
	}
}

@(private = "file")
open_freq :: proc(l: ^Collector) {
	for i in 0 ..< LX_MAX_CORES {
		fd, err := open_read(tprintf("/sys/devices/system/cpu/cpu%d/cpufreq/scaling_cur_freq", i))
		if err != .None do break
		append(&l.freq_fds, fd)
	}
	if len(l.freq_fds) == 0 {
		l.fd_cpuinfo = open_or("/proc/cpuinfo")
		if l.fd_cpuinfo < 0 do return
	}
	l.id.mhz = reg_add(l.reg, "cpu.mhz", 1)
}

@(private = "file")
read_mhz :: proc(l: ^Collector) -> (f64, bool) {
	if len(l.freq_fds) > 0 {
		sum: f64 = 0
		n := 0
		for fd in l.freq_fds {
			v, ok := read_num(fd)
			if !ok do continue
			sum += f64(v)
			n += 1
		}
		if n == 0 do return 0, false
		return sum / f64(n) / 1000, true
	}
	text, ok := read_fd(l, l.fd_cpuinfo)
	if !ok do return 0, false
	return px_cpuinfo_mhz(text)
}

@(private = "file")
readlink_str :: proc(path: string, buf: []u8) -> string {
	n := lx_readlink(cz(path), raw_data(buf), c.size_t(len(buf)))
	if n <= 0 do return ""
	return string(buf[:n])
}

@(private = "file")
basename :: proc(p: string) -> string {
	i := strings.last_index_byte(p, '/')
	return p[i + 1:]
}

// Map coretemp "Core K" inputs of package P to the logical CPUs whose topology
// says (package P, core K). AMD k10temp has no per-core value.
@(private = "file")
scan_core_temps :: proc(l: ^Collector, hw: string) {
	lb: [128]u8
	pkg: u64 = 0
	target := readlink_str(tprintf("/sys/class/hwmon/%s/device", hw), lb[:])
	if len(target) > 0 {
		base := basename(target)
		if dot := strings.last_index_byte(base, '.'); dot >= 0 {
			v, ok := parse_uint(base[dot + 1:])
			pkg = ok && v <= u64(max(u32)) ? v : 0
		}
	}
	for k := 1; k < 256; k += 1 {
		vb: [32]u8
		label, okl := read_small(tprintf("/sys/class/hwmon/%s/temp%d_label", hw, k), vb[:])
		if !okl {
			if k > 2 do break
			continue
		}
		core, okc := px_core_label(label)
		if !okc do continue
		if len(l.ct_fds) == MAX_CORETEMPS do return
		fd, err := open_read(tprintf("/sys/class/hwmon/%s/temp%d_input", hw, k))
		if err != .None do continue
		slot := len(l.ct_fds)
		append(&l.ct_fds, fd)
		for cpu in 0 ..< LX_MAX_CORES {
			tb: [16]u8
			cid, ok1 := read_small(tprintf("/sys/devices/system/cpu/cpu%d/topology/core_id", cpu), tb[:])
			if !ok1 do break
			cidv, okv := px_u64(strings.trim(cid, " \n"))
			if !okv do cidv = 999999
			tb2: [16]u8
			pid, ok2 := read_small(tprintf("/sys/devices/system/cpu/cpu%d/topology/physical_package_id", cpu), tb2[:])
			if !ok2 do pid = "0"
			pidv, _ := px_u64(strings.trim(pid, " \n"))
			if cidv != u64(core) do continue
			if pidv != pkg do continue
			l.ct_of_cpu[cpu] = i16(slot)
			l.ct_ids[cpu] = reg_addf(l.reg, 1, "t.c.%d", cpu)
		}
	}
}

@(private = "file")
read_cpu_name :: proc(l: ^Collector) {
	if fd, err := open_read("/proc/stat"); err == .None {
		// btime comes after the per-CPU and intr lines: read it whole
		fd_close(fd)
		if text, e2 := read_file("/proc/stat", 64 << 20); e2 == .None {
			if b, ok := px_btime(string(text)); ok do l.boot_time = b
			delete(text)
		}
	}
	l.cpu_name = strings.clone("CPU")
	fd, err := open_read("/proc/cpuinfo")
	if err != .None do return
	defer fd_close(fd)
	text, e2 := pread_all(fd, l.buf[:16384])
	if e2 != .None do return
	it := Px_Lines{rest = string(text)}
	for line in px_next_line(&it) {
		if !strings.has_prefix(line, "model name") do continue
		colon := strings.index_byte(line, ':')
		if colon < 0 do continue
		delete(l.cpu_name)
		l.cpu_name = strings.clone(clean_cpu_name(strings.trim(line[colon + 1:], " ")))
		return
	}
}

// ------------------------------------------------------------ discovery

@(private = "file")
rescan :: proc(l: ^Collector) {
	scan_disks(l)
	scan_nets(l)
	scan_temps(l)
	l.ct_scanned = true // coretemp inputs are fixed; map them once
	scan_zram(l)
	scan_amd(l)
	scan_sensors(l)
}

// Board temperatures and chassis fans become series (t.board, fan.N); a
// battery gives batt.w. The rest of hwmon is read only for the panel.
@(private = "file")
scan_sensors :: proc(l: ^Collector) {
	hwmon_scan(&l.hw)
	l.hw.scan_ns = mono_ns()
	l.nfans = 0
	for it, i in l.hw.items {
		if it.board && l.board_id == nil do l.board_id = reg_add(l.reg, "t.board", 1)
		if it.kind == .Fan && it.group == "fans" && l.nfans < len(l.fan_ids) {
			l.fan_ids[l.nfans] = reg_addf(l.reg, 1, "fan.%d", l.nfans)
			l.fan_items[l.nfans] = u16(i)
			l.nfans += 1
		}
	}
	if l.batt_id == nil {
		if _, ok := linux_battery(l.batt_buf[:]); ok do l.batt_id = reg_add(l.reg, "batt.w", 10)
	}
}

// A sample value in real units, or nil.
sval :: proc(reg: ^Registry, s: ^Sample, id: u32) -> Maybe(f64) {
	if int(id) >= reg_count(reg) do return nil
	v := sample_get(s, id)
	if v == MISSING do return nil
	return f64(v) / f64(reg_get(reg, id).scale)
}

// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`).
collector_sensor_list :: proc(l: ^Collector, out: ^Buf, s: ^Sample) {
	hwmon_refresh_all(&l.hw, mono_ns())
	hwmon_write(&l.hw, out)
	if l.rapl.mode != .none {
		sensor_write_row(out, "cpu", "CPU package", "W", sval(l.reg, s, l.id.pkg), nil)
		sensor_write_row(out, "cpu", "CPU cores", "W", sval(l.reg, s, l.id.core), nil)
	}
	if l.have_nv {
		for i in 0 ..< l.nv.n {
			ids := l.nv_ids[i]
			name := l.nv.names[i]
			sensor_write_row(out, "gpu", tprintf("%s temperature", name), "C", sval(l.reg, s, ids[6]), nil)
			sensor_write_row(out, "gpu", tprintf("%s fan", name), "%", sval(l.reg, s, ids[10]), 100)
			sensor_write_row(out, "gpu", tprintf("%s power", name), "W", sval(l.reg, s, ids[4]), sval(l.reg, s, ids[5]))
		}
	}
	for a in l.amd {
		if !a.apu do continue
		sensor_write_row(out, "power", "APU package", "W", sval(l.reg, s, a.ids[5]), nil)
		sensor_write_row(out, "power", "APU CPU", "W", sval(l.reg, s, a.ids[6]), nil)
		sensor_write_row(out, "power", "APU SoC", "W", sval(l.reg, s, a.ids[7]), nil)
		sensor_write_row(out, "power", "APU GFX", "W", sval(l.reg, s, a.ids[8]), nil)
	}
	if b, ok := linux_battery(l.batt_buf[:]); ok do battery_write(&b, out)
}

@(private = "file")
scan_disks :: proc(l: ^Collector) {
	names, ok := list_dir("/sys/block", context.temp_allocator)
	if !ok do return
	for &d in l.disks do d.seen = false
	skip := [?]string{"loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"}
	outer: for name in names {
		for p in skip do if strings.has_prefix(name, p) do continue outer
		if !exists(tprintf("/sys/block/%s/device", name)) do continue
		d := find_disk(l, name)
		if d == nil {
			if len(l.disks) == MAX_ITEMS do continue
			append(&l.disks, Disk_State{name = strings.clone(name), r = reg_addf(l.reg, 1, "d.%s.r", name), w = reg_addf(l.reg, 1, "d.%s.w", name), u = reg_addf(l.reg, 1, "d.%s.u", name)})
			d = &l.disks[len(l.disks) - 1]
		}
		d.seen = true
	}
}

@(private = "file")
find_disk :: proc(l: ^Collector, name: string) -> ^Disk_State {
	for &d in l.disks do if d.name == name do return &d
	return nil
}

@(private = "file")
scan_nets :: proc(l: ^Collector) {
	names, ok := list_dir("/sys/class/net", context.temp_allocator)
	if !ok do return
	for &n in l.nets do n.seen = false
	for name in names {
		kind: string
		if strings.has_prefix(name, "tailscale") {
			kind = "tailscale"
		} else if strings.has_prefix(name, "wg") {
			kind = "vpn"
		} else if exists(tprintf("/sys/class/net/%s/device", name)) {
			wireless := exists(tprintf("/sys/class/net/%s/wireless", name)) || exists(tprintf("/sys/class/net/%s/phy80211", name))
			kind = wireless ? "wifi" : "ether"
		} else {
			continue
		}
		n := find_net(l, name)
		if n == nil {
			if len(l.nets) == MAX_ITEMS do continue
			append(&l.nets, Net_State{name = strings.clone(name), kind = kind, rx = reg_addf(l.reg, 1, "n.%s.rx", name), tx = reg_addf(l.reg, 1, "n.%s.tx", name), rxt = reg_addf(l.reg, 1, "n.%s.rxtot", name), txt = reg_addf(l.reg, 1, "n.%s.txtot", name)})
			n = &l.nets[len(l.nets) - 1]
		}
		n.seen = true
	}
}

@(private = "file")
find_net :: proc(l: ^Collector, name: string) -> ^Net_State {
	for &n in l.nets do if n.name == name do return &n
	return nil
}

@(private = "file")
add_temp :: proc(l: ^Collector, name: string, path: string) {
	for t in l.temps do if t.name == name do return
	if len(l.temps) == MAX_ITEMS do return
	fd, err := open_read(path)
	if err != .None do return
	append(&l.temps, Temp_State{name = strings.clone(name), fd = fd, id = reg_addf(l.reg, 1, "t.%s", name)})
}

@(private = "file")
scan_temps :: proc(l: ^Collector) {
	hws, ok := list_dir("/sys/class/hwmon", context.temp_allocator)
	if !ok do return
	nvme_n := 0
	for hw in hws {
		vb: [64]u8
		name, okn := read_small(tprintf("/sys/class/hwmon/%s/name", hw), vb[:])
		if !okn do continue
		input := tprintf("/sys/class/hwmon/%s/temp1_input", hw)
		switch name {
		case "k10temp", "zenpower":
			add_temp(l, "cpu", input)
		case "coretemp":
			add_temp(l, "cpu", input)
			if !l.ct_scanned do scan_core_temps(l, hw)
		case "nvme":
			lb: [256]u8
			dev_name := basename(readlink_str(tprintf("/sys/class/hwmon/%s/device", hw), lb[:]))
			key := strings.has_prefix(dev_name, "nvme") ? dev_name : tprintf("nvme%d", nvme_n)
			nvme_n += 1
			add_temp(l, key, input)
		case "drivetemp":
			blocks, okb := list_dir(tprintf("/sys/class/hwmon/%s/device/block", hw), context.temp_allocator)
			if !okb || len(blocks) == 0 do continue
			add_temp(l, blocks[0], input)
		}
	}
}

@(private = "file")
scan_zram :: proc(l: ^Collector) {
	if l.nzram > 0 do return
	names, ok := list_dir("/sys/block", context.temp_allocator)
	if !ok do return
	for name in names {
		if !strings.has_prefix(name, "zram") || l.nzram == len(l.zram) do continue
		fd, err := open_read(tprintf("/sys/block/%s/mm_stat", name))
		if err != .None do continue
		l.zram[l.nzram] = fd
		l.nzram += 1
	}
	if l.nzram > 0 {
		l.id.zorig = reg_add(l.reg, "zram.orig", 1)
		l.id.zmem = reg_add(l.reg, "zram.mem", 1)
	}
}

@(private = "file")
scan_amd :: proc(l: ^Collector) {
	if len(l.amd) > 0 do return
	cards, ok := list_dir("/sys/class/drm", context.temp_allocator)
	if !ok do return
	for card in cards {
		if !strings.has_prefix(card, "card") || strings.index_byte(card, '-') >= 0 do continue
		if len(l.amd) == 4 do break
		vb: [64]u8
		vendor, okv := read_small(tprintf("/sys/class/drm/%s/device/vendor", card), vb[:])
		if !okv || vendor != "0x1002" do continue
		dev := tprintf("/sys/class/drm/%s/device", card)
		a := Amd_State{busy = -1, vram = -1, gtt = -1, power = -1, metrics = -1, temp = -1}
		a.dev = strings.clone(dev)
		a.busy = open_or(tprintf("%s/gpu_busy_percent", dev))
		a.vram = open_or(tprintf("%s/mem_info_vram_used", dev))
		a.gtt = open_or(tprintf("%s/mem_info_gtt_used", dev))
		a.metrics = open_or(tprintf("%s/gpu_metrics", dev))
		if s, oks := read_small(tprintf("%s/mem_info_vram_total", dev), vb[:]); oks do a.vram_total, _ = px_u64(s)
		if s, oks := read_small(tprintf("%s/mem_info_gtt_total", dev), vb[:]); oks do a.gtt_total, _ = px_u64(s)
		a.apu = a.vram_total <= 2 << 30
		hdir := tprintf("%s/hwmon", dev)
		if hs, okh := list_dir(hdir, context.temp_allocator); okh && len(hs) > 0 {
			h := hs[0]
			a.power = open_or(tprintf("%s/%s/power1_average", hdir, h))
			if a.power < 0 do a.power = open_or(tprintf("%s/%s/power1_input", hdir, h))
			a.temp = open_or(tprintf("%s/%s/temp1_input", hdir, h))
		}
		i := len(l.amd)
		names := [10]string{"u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"}
		for n, k in names {
			if len(n) == 0 do continue
			a.ids[k] = reg_addf(l.reg, k == 5 ? 10 : 1, "a%d.%s", i, n)
		}
		if a.apu {
			a.ids[5] = reg_add(l.reg, "p.apu", 10)
			a.ids[6] = reg_add(l.reg, "p.apu.cpu", 10)
			a.ids[7] = reg_add(l.reg, "p.apu.soc", 10)
			a.ids[8] = reg_add(l.reg, "p.apu.gfx", 10)
		}
		append(&l.amd, a)
	}
}

// ------------------------------------------------------------ sampling

@(private = "file")
read_fd :: proc(l: ^Collector, fd: posix.FD) -> (string, bool) {
	if fd < 0 do return "", false
	s, err := pread_all(fd, l.buf)
	if err != .None do return "", false
	return string(s), true
}

@(private = "file")
read_num :: proc(fd: posix.FD) -> (u64, bool) {
	if fd < 0 do return 0, false
	b: [64]u8
	s, err := pread_all(fd, b[:])
	if err != .None do return 0, false
	return px_u64(strings.trim(string(s), " \n"))
}

@(private = "file")
read_signed :: proc(fd: posix.FD) -> (i64, bool) {
	if fd < 0 do return 0, false
	b: [64]u8
	s, err := pread_all(fd, b[:])
	if err != .None do return 0, false
	return px_i64(string(s))
}

// saturating subtraction for counters
@(private = "file")
sub_sat :: #force_inline proc(a, b: u64) -> u64 {
	return a > b ? a - b : 0
}

// u64 counter -> i64 sample value without trapping
@(private = "file")
u2i :: #force_inline proc(v: u64) -> i64 {
	return v > u64(max(i64)) ? max(i64) : i64(v)
}

collector_sample :: proc(l: ^Collector, s: ^Sample) {
	now_ns := mono_ns()
	if now_ns - l.last_scan >= RESCAN_NS {
		rescan(l)
		l.last_scan = now_ns
	}
	have_prev := l.prev_ns != 0
	dt: f64 = have_prev ? f64(now_ns - l.prev_ns) / 1e9 : 0
	l.shared.dt_s = dt
	id := &l.id

	// CPU
	// a failed /proc/stat read must not leave the last busy figure to be
	// counted again in job energy
	l.shared.busy_us = 0
	if text, ok := read_fd(l, l.fd_stat); ok {
		st := px_stat(text, l.cores_cur)
		if st.ncores != l.ncores {
			for i := l.ncores; i < st.ncores; i += 1 do l.core_ids[i] = reg_addf(l.reg, 1, "c.%d", i)
		}
		if p, okp := l.total_prev.?; okp {
			if sp, oks := px_cpu_split(p, st.total); oks {
				sample_setf(s, id.cpu, 10, sp.busy)
				sample_setf(s, id.usr, 1, sp.usr)
				sample_setf(s, id.sys, 1, sp.sys)
				sample_setf(s, id.iow, 1, sp.iow)
				sample_setf(s, id.nice, 1, sp.nice)
				busy_ticks: f64 = 0
				for k in 0 ..< 8 {
					if k == 3 || k == 4 do continue
					busy_ticks += f64(sub_sat(st.total[k], p[k]))
				}
				l.shared.busy_us = busy_ticks * (1e6 / f64(USER_HZ))
			}
		}
		if st.ncores == l.ncores {
			for i in 0 ..< st.ncores {
				if sp, oks := px_cpu_split(l.cores_prev[i], l.cores_cur[i]); oks do sample_setf(s, l.core_ids[i], 1, sp.busy)
			}
		}
		l.total_prev = st.total
		l.ncores = st.ncores
		l.cores_prev, l.cores_cur = l.cores_cur, l.cores_prev
		sample_set(s, id.run, u2i(st.procs_running))
		sample_set(s, id.blk, u2i(st.procs_blocked))
		if fp, okf := l.forks_prev.?; okf && dt > 0 do sample_setf(s, id.forks, 1, sig(f64(sub_sat(st.forks, fp)) / dt, 2))
		l.forks_prev = st.forks
	}
	if text, ok := read_fd(l, l.fd_load); ok {
		if v, okv := px_load(text); okv {
			sample_setf(s, id.load1, 100, v[0])
			sample_setf(s, id.load5, 100, v[1])
			sample_setf(s, id.load15, 100, v[2])
		}
	}

	// PSI: % of the interval stalled (exact, from the total= counters)
	for k in 0 ..< 3 {
		text, ok := read_fd(l, l.fd_psi[k])
		if !ok do continue
		p := px_pressure(text)
		cur := [2]Maybe(u64){p.some_us, p.full_us}
		for j in 0 ..< 2 {
			v, okv := cur[j].?
			pv, okp := l.psi_prev[k][j].?
			if okv && okp && dt > 0 do sample_setf(s, id.psi[k * 2 + j], 1, min(100, f64(sub_sat(v, pv)) / (dt * 1e4)))
			l.psi_prev[k][j] = cur[j]
		}
	}

	// memory
	meminfo: Maybe(Px_Meminfo)
	mib :: proc(kb: u64) -> i64 {return u2i(sat_add_u64(kb, 512) / 1024)}
	if text, ok := read_fd(l, l.fd_mem); ok {
		m := px_meminfo(text)
		meminfo = m
		sample_set(s, id.mtotal, mib(m.total))
		sample_set(s, id.mavail, mib(m.available))
		sample_set(s, id.mused, mib(sub_sat(m.total, m.available)))
		sample_set(s, id.mcache, mib(sat_add_u64(sat_add_u64(m.buffers, m.cached), m.sreclaimable)))
		sample_set(s, id.swtotal, mib(m.swap_total))
		sample_set(s, id.swused, mib(sub_sat(m.swap_total, m.swap_free)))
		sample_set(s, id.mfree, mib(m.free))
		sample_set(s, id.mwired, mib(px_wired(m)))
	}
	if text, ok := read_fd(l, l.fd_vm); ok {
		v := px_vmstat(text)
		if p, okp := l.vm_prev.?; okp && dt > 0 {
			sample_setf(s, id.swin, 1, sig(f64(sub_sat(v.pswpin, p.pswpin)) / dt, 2))
			sample_setf(s, id.swout, 1, sig(f64(sub_sat(v.pswpout, p.pswpout)) / dt, 2))
			sample_setf(s, id.majflt, 1, sig(f64(sub_sat(v.pgmajfault, p.pgmajfault)) / dt, 2))
		}
		l.vm_prev = v
	}
	zram_kb: u64 = 0
	if l.nzram > 0 {
		orig: u64 = 0
		used: u64 = 0
		for fd in l.zram[:l.nzram] {
			text, ok := read_fd(l, fd)
			if !ok do continue
			mm, okm := px_mm_stat(text)
			if !okm do continue
			orig = sat_add_u64(orig, mm[0])
			used = sat_add_u64(used, mm[2])
		}
		sample_set(s, id.zorig, u2i(orig >> 20))
		sample_set(s, id.zmem, u2i(used >> 20))
		zram_kb = used >> 10
	}
	// app = used - wired - compressed (zram), as macOS splits it
	if m, okm := meminfo.?; okm do sample_set(s, id.mapp, u2i(sat_add_u64(sub_sat(sub_sat(sub_sat(m.total, m.available), px_wired(m)), zram_kb), 512) / 1024))
	if l.fd_arc >= 0 {
		if text, ok := read_fd(l, l.fd_arc); ok {
			a := px_arcstats(text)
			sample_set(s, id.arc, u2i(a.size >> 20))
			if p, okp := l.arc_prev.?; okp {
				h := sub_sat(a.hits, p.hits)
				m := sub_sat(a.misses, p.misses)
				if sat_add_u64(h, m) > 0 do sample_setf(s, id.archit, 1, 100 * f64(h) / f64(sat_add_u64(h, m)))
			}
			l.arc_prev = a
		}
	}

	// disks
	if text, ok := read_fd(l, l.fd_disk); ok {
		it := Px_Lines{rest = text}
		for d in px_next_disk(&it) {
			ds := find_disk(l, d.name)
			if ds == nil || !ds.seen do continue
			cur := [3]u64{d.rd_sectors, d.wr_sectors, d.io_ms}
			if p, okp := ds.prev.?; okp && dt > 0 {
				sample_setf(s, ds.r, 1, sig(f64(sub_sat(cur[0], p[0])) * 0.5 / dt, 2))
				sample_setf(s, ds.w, 1, sig(f64(sub_sat(cur[1], p[1])) * 0.5 / dt, 2))
				sample_setf(s, ds.u, 1, min(100, f64(sub_sat(cur[2], p[2])) / 10 / dt))
			}
			ds.prev = cur
		}
	}
	// network
	if text, ok := read_fd(l, l.fd_net); ok {
		it := Px_Lines{rest = text}
		for n in px_next_net(&it) {
			ns := find_net(l, n.name)
			if ns == nil || !ns.seen do continue
			if p, okp := ns.prev.?; okp && dt > 0 && n.rx >= p[0] && n.tx >= p[1] {
				sample_setf(s, ns.rx, 1, sig(f64(n.rx - p[0]) / 1024 / dt, 2))
				sample_setf(s, ns.tx, 1, sig(f64(n.tx - p[1]) / 1024 / dt, 2))
			}
			ns.prev = [2]u64{n.rx, n.tx}
			sample_set(s, ns.rxt, u2i(n.rx >> 20))
			sample_set(s, ns.txt, u2i(n.tx >> 20))
		}
	}
	// temperatures (millidegrees). Only the CPU sensor every sample: NVMe and
	// drive sensors issue device commands, so they refresh every 10 s.
	slow_tick := now_ns - l.last_slow_dev >= 10 * 1_000_000_000
	for &t in l.temps {
		if slow_tick || t.last == nil || t.name == "cpu" {
			if v, ok := read_signed(t.fd); ok do t.last = div_floor(sat_add(v, 500), 1000)
		}
		if v, ok := t.last.?; ok do sample_set(s, t.id, v)
	}
	medium_tick := now_ns - l.last_medium >= MEDIUM_NS
	if medium_tick {
		l.last_medium = now_ns
		for fd, k in l.ct_fds {
			if v, ok := read_signed(fd); ok do l.ct_last[k] = div_floor(sat_add(v, 500), 1000)
			else do l.ct_last[k] = nil
		}
		if len(l.freq_fds) > 0 || l.fd_cpuinfo >= 0 {
			if v, ok := read_mhz(l); ok do l.mhz_last = v
			else do l.mhz_last = nil
		}
	}
	if len(l.ct_fds) > 0 {
		for cpu in 0 ..< min(l.ncores, LX_MAX_CORES) {
			slot := l.ct_of_cpu[cpu]
			if slot < 0 do continue
			if v, ok := l.ct_last[slot].?; ok do sample_set(s, l.ct_ids[cpu], v)
		}
	}
	if v, ok := l.mhz_last.?; ok do sample_setf(s, id.mhz, 1, v)

	if slow_tick do hwmon_refresh_stored(&l.hw)
	if bid, ok := l.board_id.?; ok {
		if v, okv := hwmon_board_max(&l.hw).?; okv do sample_set(s, bid, round_i64(v))
	}
	for k in 0 ..< l.nfans {
		if v, okv := hwmon_value_at(&l.hw, int(l.fan_items[k])).?; okv do sample_set(s, l.fan_ids[k], round_i64(v))
	}
	if bid, ok := l.batt_id.?; ok {
		if b, okb := linux_battery(l.batt_buf[:]); okb {
			if w, okw := b.watts.?; okw do sample_setf(s, bid, 10, w)
		}
	}

	// RAPL
	if l.rapl.mode != .none {
		w := rapl_watts(&l.rapl, now_ns)
		if v, ok := w[0].?; ok do sample_setf(s, id.pkg, 10, v)
		if v, ok := w[1].?; ok do sample_setf(s, id.core, 10, v)
		l.shared.pkg_w = w[0]
	}

	// NVIDIA
	if l.have_nv {
		for i in 0 ..< l.nv.n {
			g := nv_read(&l.nv, i, slow_tick)
			ids := l.nv_ids[i]
			// hold the slow fields between refreshes
			if slow_tick {
				l.nv_slow[i][0] = g.limit_w
				l.nv_slow[i][1] = nil
				l.nv_slow[i][2] = nil
				if f, ok := g.fan.?; ok do l.nv_slow[i][1] = f64(f)
				if p, ok := g.pstate.?; ok do l.nv_slow[i][2] = f64(p)
			} else {
				g.limit_w = l.nv_slow[i][0]
				if f, ok := l.nv_slow[i][1].?; ok do g.fan = u32(f)
				if p, ok := l.nv_slow[i][2].?; ok do g.pstate = i32(p)
			}
			if v, ok := g.util.?; ok do sample_set(s, ids[0], i64(v))
			if v, ok := g.mem_util.?; ok do sample_set(s, ids[1], i64(v))
			if v, ok := g.mem_used.?; ok do sample_set(s, ids[2], u2i(v >> 20))
			if v, ok := g.mem_total.?; ok do sample_set(s, ids[3], u2i(v >> 20))
			if v, ok := g.power_w.?; ok do sample_setf(s, ids[4], 10, v)
			l.shared.gpu_w[i] = g.power_w
			if v, ok := g.limit_w.?; ok do sample_setf(s, ids[5], 1, v)
			if v, ok := g.temp.?; ok do sample_set(s, ids[6], i64(v))
			if v, ok := g.sm_mhz.?; ok do sample_set(s, ids[7], i64(v))
			if v, ok := g.mem_mhz.?; ok do sample_set(s, ids[8], i64(v))
			if v, ok := g.reasons.?; ok do sample_set(s, ids[9], i64(v & 0x7fffffff))
			if v, ok := g.fan.?; ok do sample_set(s, ids[10], i64(v))
			if v, ok := g.pstate.?; ok do sample_set(s, ids[11], i64(v))
		}
	}

	// AMD
	for &a in l.amd {
		if v, ok := read_num(a.busy); ok do sample_set(s, a.ids[0], u2i(v))
		if v, ok := read_num(a.vram); ok do sample_set(s, a.ids[1], u2i(v >> 20))
		sample_set(s, a.ids[2], u2i(a.vram_total >> 20))
		if v, ok := read_num(a.gtt); ok do sample_set(s, a.ids[3], u2i(v >> 20))
		sample_set(s, a.ids[4], u2i(a.gtt_total >> 20))
		if v, ok := read_signed(a.temp); ok do sample_set(s, a.ids[9], div_floor(sat_add(v, 500), 1000))
		pw: Maybe(f64)
		if v, ok := read_num(a.power); ok do pw = f64(v) / 1e6
		if a.apu && a.metrics >= 0 {
			mb: [512]u8
			mbytes, err := pread_all(a.metrics, mb[:])
			if err != .None do mbytes = nil
			if sp, ok := px_gpu_metrics_v2(mbytes); ok {
				if sock, oks := sp.socket.?; oks do pw = sock
				sample_setf(s, a.ids[6], 10, sp.cpu)
				if gfx, okg := sp.gfx.?; okg {
					sample_setf(s, a.ids[8], 10, gfx)
					sample_setf(s, a.ids[7], 10, max(0, sp.soc - gfx))
				} else {
					sample_setf(s, a.ids[7], 10, sp.soc)
				}
			}
		}
		if v, ok := pw.?; ok do sample_setf(s, a.ids[5], 10, v)
	}

	if slow_tick do l.last_slow_dev = now_ns
	fs_sample(&l.fs, l.reg, s, now_ns)
	// sparse: process and agent counts
	if now_ns - l.last_slow >= SLOW_NS {
		l.last_slow = now_ns
		scan_procs(l, s)
	}
	l.prev_ns = now_ns
}

@(private = "file")
scan_procs :: proc(l: ^Collector, s: ^Sample) {
	names, ok := list_dir("/proc", context.temp_allocator)
	if !ok do return
	total: i64 = 0
	ag: [3]i64
	for name in names {
		if len(name) == 0 || !(name[0] >= '0' && name[0] <= '9') do continue
		total += 1
		cb: [32]u8
		comm, okc := read_small(tprintf("/proc/%s/comm", name), cb[:])
		if !okc do continue
		if k, oka := agent_kind(comm); oka do ag[k] += 1
	}
	sample_set(s, l.id.procs, total)
	for k in 0 ..< 3 do sample_set(s, l.id.ag[k], ag[k])
}

// Host description for clients (key=value lines; see docs/PROTOCOL.md).
collector_info :: proc(l: ^Collector, out: ^Buf) {
	buf_string(out, "os=linux\n")
	fs_info(&l.fs, out)
	buf_string(out, tprintf("cpu=%s\ncores=%d\n", l.cpu_name, l.ncores))
	if b, ok := l.boot_time.?; ok do buf_string(out, tprintf("boot=%d\n", b))
	if l.have_nv {
		for i in 0 ..< l.nv.n do buf_string(out, tprintf("gpu.g%d=%s\n", i, l.nv.names[i]))
	}
	for a, i in l.amd do buf_string(out, tprintf("gpu.a%d=%s\n", i, a.apu ? "Radeon (integrated)" : "Radeon"))
	for n in l.nets {
		buf_string(out, tprintf("if.%s=%s\n", n.name, n.kind))
		if a, ok := ipv4_of(n.name); ok do buf_string(out, tprintf("addr.%s=%s\n", n.name, a))
	}
	if len(l.rapl.problem) > 0 && l.rapl.mode == .none do buf_string(out, tprintf("note.rapl=%s\n", l.rapl.problem))
	if l.rapl.mode == .helper do buf_string(out, l.rapl.legacy ? "rapl=helper-legacy\n" : "rapl=helper\n")
	if l.rapl.mode == .direct do buf_string(out, "rapl=direct\n")
	for k in 0 ..< l.nfans {
		it := &l.hw.items[l.fan_items[k]]
		buf_string(out, tprintf("fan.%d=%s\n", k, hw_item_label(it)))
		if x, ok := it.max.?; ok do buf_string(out, tprintf("fan.%d.max=%s\n", k, fmt_float(x, 0)))
	}
	buf_string(out, "sensors=1\n")
	if l.nv_paged > 0 do buf_string(out, tprintf("nvml_paged_kib=%d\n", l.nv_paged / 1024))
}
