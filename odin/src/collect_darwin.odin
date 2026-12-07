#+build darwin
// macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses.
//
// - CPU: host_processor_info ticks per core; E/P cluster averages.
// - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//   compressed), vm.swapusage, swap in/out and page-in rates.
// - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
// - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
// - Power and GPU: IOReport "Energy Model" and "GPU Stats"; whole-machine
//   power from the SMC (PSTR) or AppleSmartBattery PowerTelemetryData.
// - Temperatures: IOHIDEventSystem sensors, every 10 s.
// - Thermal pressure via notify(3); battery percent and AC state.
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"

@(private = "file")
MAX_CORES :: 64
@(private = "file")
MAX_NETS :: 8
@(private = "file")
MAX_DISKS :: 4
@(private = "file")
MAX_TEMPS :: 16
@(private = "file")
IOR_EVERY_NS :: u64(3900 * 1_000_000)

mac_prof_ns: [10]u64
mac_prof_names := [10]string{"scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"}

@(private = "file")
cpu_ns :: proc() -> u64 {
	ts: posix.timespec
	posix.clock_gettime(.THREAD_CPUTIME_ID, &ts)
	return u64(ts.tv_sec) * 1_000_000_000 + u64(ts.tv_nsec)
}

@(private = "file")
mark :: proc(slot: int, t: ^u64) {
	n := cpu_ns()
	mac_prof_ns[slot] += n - t^
	t^ = n
}

@(private = "file")
MacNet :: struct {
	name:  string,
	kind:  string,
	index: u32,
	rx:    u32,
	tx:    u32,
	rxt:   u32,
	txt:   u32,
	prev:  [2]u64,
	have:  bool,
	seen:  bool,
}

@(private = "file")
MacDisk :: struct {
	obj:  io_object_t,
	name: string,
	r:    u32,
	w:    u32,
	u:    u32,
	prev: [3]u64,
	have: bool,
}

@(private = "file")
TempKind :: enum {
	cpu,
	gpu,
	ssd,
	batt,
}

@(private = "file")
MacTemp :: struct {
	svc:  rawptr,
	kind: TempKind,
}

@(private = "file")
Ticks :: [4]u64 // user, system, idle, nice

@(private = "file")
MacKeys :: struct {
	stats, bytes_r, bytes_w, time_r, time_w, bsd, telemetry, sys_load, cur_cap, max_cap, ext, channels, product, proto_chars, phys_ic, perf, gin, galloc: CFStringRef,
}

@(private = "file")
MacIds :: struct {
	cpu, usr, sys, nice, cpu_e, cpu_p, load1, load5, load15:                              u32,
	mtotal, mavail, mused, mcache, mapp, mwired, mcomp, mfree, swtotal, swused, swin, swout: u32,
	majflt, procs:                                                                       u32,
	ag:                                                                                  [3]u32,
	p_cpu, p_gpu, p_ane, p_dram, p_sys, p_disp, gmem, gmemt, gpu_u:                      u32,
	t:                                                                                   [4]u32,
	batt, ac, thermal:                                                                   u32,
}

Collector :: struct {
	reg:           ^Registry,
	host:          mach_port_t,
	page:          u64,
	ncores:        int,
	n_e:           int,
	cpu_name:      string,
	fs:            Fs,
	smc:           Smc,
	have_smc:      bool,
	smc_sys:       [2]u32,
	have_smc_sys:  bool,
	smc_disp_key:  u32,
	smc_disp:      [2]u32,
	have_smc_disp: bool,
	agx:           io_object_t,
	prev:          [MAX_CORES]Ticks,
	have_prev:     bool,
	prev_vm:       VmStats64,
	have_prev_vm:  bool,
	prev_ns:       u64,
	mem_total:     u64,
	nets:          [MAX_NETS]MacNet,
	nnets:         int,
	disks:         [MAX_DISKS]MacDisk,
	ndisks:        int,
	rtbuf:         []u8,
	last_scan:     u64,
	last_slow:     u64,
	last_procs:    u64,
	// IOReport
	ior:           IOReport,
	have_ior:      bool,
	ior_sub:       rawptr,
	ior_chans:     CFDictionaryRef,
	ior_prev:      CFDictionaryRef,
	ior_prev_ns:   u64,
	power_last:    [5]f64, // cpu gpu ane dram W, gpu util %
	power_have:    [5]bool,
	power_ids:     [5]u32,
	// temperatures
	hid:           Hid,
	have_hid:      bool,
	hid_client:    rawptr,
	hid_services:  CFArrayRef,
	// SystemConfiguration, loaded on the first interface scan and kept
	sc:            SC,
	sc_ok:         bool,
	sc_tried:      bool,
	temps:         [MAX_TEMPS]MacTemp,
	ntemps:        int,
	temp_last:     [4]f64,
	temp_have:     [4]bool,
	batt:          io_object_t,
	thermal_token: c.int,
	have_thermal:  bool,
	k:             MacKeys,
	id:            MacIds,
	core_ids:      [MAX_CORES]u32,
}

collector_init :: proc(m: ^Collector, reg: ^Registry) -> bool {
	m.reg = reg
	m.host = mach_host_self()
	m.rtbuf = make([]u8, 64 * 1024)
	m.k = MacKeys {
		stats       = cfstr("Statistics"),
		bytes_r     = cfstr("Bytes (Read)"),
		bytes_w     = cfstr("Bytes (Write)"),
		time_r      = cfstr("Total Time (Read)"),
		time_w      = cfstr("Total Time (Write)"),
		bsd         = cfstr("BSD Name"),
		telemetry   = cfstr("PowerTelemetryData"),
		sys_load    = cfstr("SystemLoad"),
		cur_cap     = cfstr("CurrentCapacity"),
		max_cap     = cfstr("MaxCapacity"),
		ext         = cfstr("ExternalConnected"),
		channels    = cfstr("IOReportChannels"),
		product     = cfstr("Product"),
		proto_chars = cfstr("Protocol Characteristics"),
		phys_ic     = cfstr("Physical Interconnect"),
		perf        = cfstr("PerformanceStatistics"),
		gin         = cfstr("In use system memory"),
		galloc      = cfstr("Alloc system memory"),
	}
	m.page = 16384
	if v, ok := mac_sysctl_u64("hw.pagesize"); ok do m.page = v
	if v, ok := mac_sysctl_u64("hw.memsize"); ok do m.mem_total = v
	ncpu, okn := mac_sysctl_u32("hw.ncpu")
	m.ncores = clamp(okn ? int(ncpu) : 1, 1, MAX_CORES)
	// On Apple Silicon the efficiency cores come first.
	if nl, ok := mac_sysctl_u32("hw.nperflevels"); ok && nl > 1 {
		if ne, ok2 := mac_sysctl_u32("hw.perflevel1.logicalcpu"); ok2 do m.n_e = min(int(ne), m.ncores)
	}
	nb: [128]u8
	name, okname := mac_sysctl_str("machdep.cpu.brand_string", nb[:])
	m.cpu_name = strings.clone(okname ? name : "Mac")
	m.id = MacIds {
		cpu     = reg_add(reg, "cpu", 10),
		usr     = reg_add(reg, "cpu.usr", 1),
		sys     = reg_add(reg, "cpu.sys", 1),
		nice    = reg_add(reg, "cpu.nice", 1),
		cpu_e   = reg_add(reg, "cpu.e", 1),
		cpu_p   = reg_add(reg, "cpu.p", 1),
		load1   = reg_add(reg, "load1", 100),
		load5   = reg_add(reg, "load5", 100),
		load15  = reg_add(reg, "load15", 100),
		mtotal  = reg_add(reg, "mem.total", 1),
		mavail  = reg_add(reg, "mem.avail", 1),
		mused   = reg_add(reg, "mem.used", 1),
		mcache  = reg_add(reg, "mem.cache", 1),
		mapp    = reg_add(reg, "mem.app", 1),
		mwired  = reg_add(reg, "mem.wired", 1),
		mcomp   = reg_add(reg, "mem.comp", 1),
		mfree   = reg_add(reg, "mem.free", 1),
		swtotal = reg_add(reg, "swap.total", 1),
		swused  = reg_add(reg, "swap.used", 1),
		swin    = reg_add(reg, "swap.in", 1),
		swout   = reg_add(reg, "swap.out", 1),
		majflt  = reg_add(reg, "majflt", 1),
		procs   = reg_add(reg, "procs", 1),
	}
	m.id.ag = {reg_add(reg, "ag.claude", 1), reg_add(reg, "ag.codex", 1), reg_add(reg, "ag.node", 1)}
	m.id.p_cpu = reg_add(reg, "p.cpu", 10)
	m.id.p_gpu = reg_add(reg, "p.gpu", 10)
	m.id.p_ane = reg_add(reg, "p.ane", 10)
	m.id.p_dram = reg_add(reg, "p.dram", 10)
	m.id.p_sys = reg_add(reg, "p.sys", 10)
	m.id.p_disp = reg_add(reg, "p.display", 10)
	m.id.gmem = reg_add(reg, "m0.mem", 1)
	m.id.gmemt = reg_add(reg, "m0.memt", 1)
	m.id.gpu_u = reg_add(reg, "m0.u", 1)
	m.id.t = {reg_add(reg, "t.cpu", 1), reg_add(reg, "m0.t", 1), reg_add(reg, "t.ssd", 1), reg_add(reg, "t.batt", 1)}
	m.id.batt = reg_add(reg, "batt", 1)
	m.id.ac = reg_add(reg, "ac", 1)
	m.id.thermal = reg_add(reg, "thermal", 1)
	for i in 0 ..< m.ncores do m.core_ids[i] = reg_addf(reg, 1, "c.%d", i)
	m.power_ids = {m.id.p_cpu, m.id.p_gpu, m.id.p_ane, m.id.p_dram, m.id.gpu_u}
	init_ioreport(m)
	init_temps(m)
	m.batt = IOServiceGetMatchingService(0, IOServiceMatching("AppleSmartBattery"))
	init_smc(m)
	m.agx = IOServiceGetMatchingService(0, IOServiceMatching("AGXAccelerator"))
	tok: c.int
	if notify_register_check("com.apple.system.thermalpressurelevel", &tok) == 0 {
		m.thermal_token = tok
		m.have_thermal = true
	}
	mac_scan(m)
	// init just scanned: the first sample need not scan again
	m.last_scan = mono_ns()
	return true
}

collector_destroy :: proc(m: ^Collector) {
	for &dk in m.disks[:m.ndisks] {
		IOObjectRelease(dk.obj)
		delete(dk.name)
	}
	for &n in m.nets[:m.nnets] {
		delete(n.name)
		delete(n.kind)
	}
	if m.batt != 0 do IOObjectRelease(m.batt)
	if m.agx != 0 do IOObjectRelease(m.agx)
	// mach_host_self() returned a send right
	mach_port_deallocate(mach_task_self(), m.host)
	if m.have_smc do smc_close(&m.smc)
	cf_release(m.ior_prev)
	cf_release(m.ior_chans)
	cf_release(m.ior_sub)
	cf_release(m.hid_services)
	cf_release(m.hid_client)
	keys := m.k
	for k in transmute([18]CFStringRef)keys do cf_release(k)
	delete(m.rtbuf)
	delete(m.cpu_name)
}

// ------------------------------------------------------------ setup

@(private = "file")
want_channel :: proc(name: string) -> bool {
	if strings.contains(name, "DTL") do return false
	return name == "CPU Energy" || name == "GPU Energy" || name == "GPUPH" || strings.has_prefix(name, "ANE") || strings.has_prefix(name, "DRAM") || name == "GPU0"
}

@(private = "file")
init_ioreport :: proc(m: ^Collector) {
	r, ok := ioreport_load()
	if !ok do return
	chans: CFDictionaryRef = nil
	groups := [2][2]cstring{{"Energy Model", nil}, {"GPU Stats", "GPU Performance States"}}
	for g in groups {
		gs := cfstr(g[0])
		ss: CFStringRef = g[1] != nil ? cfstr(g[1]) : nil
		ch := r.copyChannelsInGroup(gs, ss, 0, 0, 0)
		cf_release(gs)
		cf_release(ss)
		if ch == nil do continue
		if chans == nil do chans = CFDictionaryCreateMutableCopy(nil, CFDictionaryGetCount(ch), ch)
		else do r.mergeChannels(chans, ch, nil)
		CFRelease(ch)
	}
	if chans == nil do return
	defer CFRelease(chans)
	// Subscribe only to the channels we read: sampling cost scales with the
	// channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
	ch := CFDictionaryCreateMutableCopy(nil, 0, chans)
	if ch == nil do return
	if arr := CFDictionaryGetValue(chans, m.k.channels); arr != nil {
		keep := CFArrayCreateMutable(nil, 0, &kCFTypeArrayCallBacks)
		if keep == nil {
			CFRelease(ch)
			return
		}
		n := CFArrayGetCount(arr)
		for i in 0 ..< n {
			it := CFArrayGetValueAtIndex(arr, i)
			if it == nil do continue
			nb: [64]u8
			if want_channel(cf_to_str(r.channelGetChannelName(it), nb[:])) do CFArrayAppendValue(keep, it)
		}
		CFDictionarySetValue(ch, m.k.channels, keep)
		CFRelease(keep)
	}
	subbed: CFDictionaryRef
	sub := r.createSubscription(nil, ch, &subbed, 0, nil)
	cf_release(subbed)
	if sub == nil {
		CFRelease(ch)
		return
	}
	m.ior = r
	m.have_ior = true
	m.ior_sub = sub
	m.ior_chans = ch
}

@(private = "file")
classify_temp :: proc(name: string) -> (TempKind, bool) {
	if strings.has_prefix(name, "PMU tdie") || strings.contains(name, "ACC MTR Temp") do return .cpu, true
	if strings.has_prefix(name, "GPU MTR Temp") do return .gpu, true
	if strings.has_prefix(name, "PMU TP") && len(name) > 6 && name[len(name) - 1] == 'g' do return .gpu, true
	if strings.has_prefix(name, "NAND") do return .ssd, true
	if name == "gas gauge battery" do return .batt, true
	return .cpu, false
}

@(private = "file")
init_temps :: proc(m: ^Collector) {
	h, ok := hid_load()
	if !ok do return
	cl := h.clientCreate(nil)
	if cl == nil do return
	match := CFDictionaryCreateMutable(nil, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks)
	if match == nil {
		CFRelease(cl)
		return
	}
	defer CFRelease(match)
	page: i32 = 0xff00
	usage: i32 = 5
	np := CFNumberCreate(nil, kCFNumberSInt32Type, &page)
	nu := CFNumberCreate(nil, kCFNumberSInt32Type, &usage)
	kp := cfstr("PrimaryUsagePage")
	ku := cfstr("PrimaryUsage")
	if np != nil && nu != nil {
		CFDictionarySetValue(match, kp, np)
		CFDictionarySetValue(match, ku, nu)
	}
	cf_release(np)
	cf_release(nu)
	cf_release(kp)
	cf_release(ku)
	h.setMatching(cl, match)
	svcs := h.copyServices(cl)
	if svcs == nil {
		CFRelease(cl)
		return
	}
	m.hid = h
	m.have_hid = true
	m.hid_client = cl
	m.hid_services = svcs
	// Keep a handful of sensors per kind: reading each one is an IPC.
	per: [4]int
	n := CFArrayGetCount(svcs)
	for i in 0 ..< n {
		s := CFArrayGetValueAtIndex(svcs, i)
		if s == nil do continue
		p := h.serviceCopyProperty(s, m.k.product)
		if p == nil do continue
		nb: [96]u8
		kind, okk := classify_temp(cf_to_str(p, nb[:]))
		CFRelease(p)
		if !okk do continue
		limit := kind == .cpu ? 6 : (kind == .gpu ? 4 : 1)
		if per[kind] >= limit || m.ntemps == MAX_TEMPS do continue
		per[kind] += 1
		m.temps[m.ntemps] = {svc = s, kind = kind}
		m.ntemps += 1
	}
}

@(private = "file")
init_smc :: proc(m: ^Collector) {
	sm, ok := smc_open()
	if !ok do return
	m.smc_sys, m.have_smc_sys = smc_key_info(&sm, fourcc("PSTR"))
	for k in ([2]string{"PDBR", "PBwo"}) {
		if inf, ok2 := smc_key_info(&sm, fourcc(k)); ok2 {
			m.smc_disp_key = fourcc(k)
			m.smc_disp = inf
			m.have_smc_disp = true
			break
		}
	}
	if !m.have_smc_sys && !m.have_smc_disp {
		smc_close(&sm)
		return
	}
	m.smc = sm
	m.have_smc = true
}

// Discover interfaces and disks (startup and every 60 s).
@(private = "file")
mac_scan :: proc(m: ^Collector) {
	scan_nets(m)
	if m.ndisks == 0 do scan_disks(m)
}

// Walks sysctl NET_RT_IFLIST2 RTM_IFINFO2 messages (struct if_msghdr2 with
// struct if_data64 at offset 32: ibytes at +64, obytes at +72).
@(private = "file")
RtIter :: struct {
	buf: []u8,
	pos: int,
}

@(private = "file")
RtEntry :: struct {
	index, flags:   u32,
	ibytes, obytes: u64,
}

// The interface list. The buffer starts at 64 KiB and grows to what sysctl
// says it needs when it is too small (one sysctl call per sample normally).
rt_iter :: proc(m: ^Collector) -> (RtIter, bool) {
	mib := [6]c.int{4, 17, 0, 0, 6, 0} // CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0
	for _ in 0 ..< 3 {
		l := uint(len(m.rtbuf))
		if sysctl(&mib[0], 6, raw_data(m.rtbuf), &l, nil, 0) == 0 do return RtIter{buf = m.rtbuf[:l]}, true
		if posix.errno() != .ENOMEM do return {}, false
		need: uint
		if sysctl(&mib[0], 6, nil, &need, nil, 0) != 0 do return {}, false
		delete(m.rtbuf)
		m.rtbuf = make([]u8, int(need + need / 4 + 4096))
	}
	return {}, false
}

@(private = "file")
rt_next :: proc(it: ^RtIter) -> (RtEntry, bool) {
	for it.pos + 4 <= len(it.buf) {
		msg := it.buf[it.pos:]
		mlen := int(u16(msg[0]) | u16(msg[1]) << 8)
		if mlen < 4 || mlen > len(msg) do return {}, false
		it.pos += mlen
		if msg[3] != 0x12 || mlen < 32 + 80 do continue // RTM_IFINFO2
		return RtEntry {
				flags = get_u32(msg[8:12]),
				index = u32(u16(msg[12]) | u16(msg[13]) << 8),
				ibytes = get_u64(msg[32 + 64:]),
				obytes = get_u64(msg[32 + 72:]),
			},
			true
	}
	return {}, false
}

@(private = "file")
scan_nets :: proc(m: ^Collector) {
	// interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
	wifi := make([dynamic]string, context.temp_allocator)
	ether := make([dynamic]string, context.temp_allocator)
	if !m.sc_tried {
		m.sc_tried = true
		m.sc, m.sc_ok = sc_load()
	}
	if sc, ok := m.sc, m.sc_ok; ok {
		if all := sc.copyAll(); all != nil {
			defer CFRelease(all)
			for i in 0 ..< CFArrayGetCount(all) {
				ifc := CFArrayGetValueAtIndex(all, i)
				if ifc == nil do continue
				b1, b2: [32]u8
				bsd := cf_to_str(sc.getBSDName(ifc), b1[:])
				ty := cf_to_str(sc.getType(ifc), b2[:])
				if len(bsd) == 0 do continue
				if ty == "IEEE80211" && len(wifi) < 8 do append(&wifi, strings.clone(bsd, context.temp_allocator))
				else if ty == "Ethernet" && len(ether) < 8 do append(&ether, strings.clone(bsd, context.temp_allocator))
			}
		}
	}
	// Tailscale: utun with an IPv4 address in 100.64.0.0/10
	ts_name := ""
	ifap: ^MacIfAddrs
	if mac_getifaddrs(&ifap) == 0 {
		defer mac_freeifaddrs(ifap)
		for ifa := ifap; ifa != nil; ifa = ifa.next {
			sa := ifa.addr
			if sa == nil || sa.family != 2 do continue
			a := sa.data[2:6]
			nm := string(ifa.name)
			if strings.has_prefix(nm, "utun") && a[0] == 100 && (a[1] & 0xc0) == 64 do ts_name = strings.clone(nm, context.temp_allocator)
		}
	}
	for &n in m.nets[:m.nnets] do n.seen = false
	it, ok := rt_iter(m)
	if !ok do return
	for {
		e, more := rt_next(&it)
		if !more do break
		nb: [32]u8
		cn := if_indextoname(e.index, &nb[0])
		if cn == nil do continue
		name := string(cn)
		kind := ""
		if len(ts_name) > 0 && name == ts_name {
			kind = "tailscale"
		} else {
			for w in wifi do if w == name do kind = "wifi"
			if kind == "" do for w in ether do if w == name do kind = "ether"
		}
		if kind == "" do continue
		// only interfaces that are up and have carried traffic
		if e.flags & 1 == 0 || (e.ibytes == 0 && e.obytes == 0) do continue
		found: ^MacNet = nil
		for &n in m.nets[:m.nnets] do if n.name == name do found = &n
		if found != nil {
			found.seen = true
			found.index = e.index
			continue
		}
		if m.nnets == MAX_NETS do continue
		n := &m.nets[m.nnets]
		n^ = MacNet {
			index = e.index,
			seen  = true,
			name  = strings.clone(name),
			kind  = strings.clone(kind),
			rx    = reg_addf(m.reg, 1, "n.%s.rx", name),
			tx    = reg_addf(m.reg, 1, "n.%s.tx", name),
			rxt   = reg_addf(m.reg, 1, "n.%s.rxtot", name),
			txt   = reg_addf(m.reg, 1, "n.%s.txtot", name),
		}
		m.nnets += 1
	}
}

@(private = "file")
scan_disks :: proc(m: ^Collector) {
	iter: io_object_t
	if IOServiceGetMatchingServices(0, IOServiceMatching("IOBlockStorageDriver"), &iter) != 0 do return
	defer IOObjectRelease(iter)
	for {
		obj := IOIteratorNext(iter)
		if obj == 0 do break
		child: io_object_t
		nb: [32]u8
		nm := ""
		if IORegistryEntryGetChildEntry(obj, "IOService", &child) == 0 {
			if p := IORegistryEntryCreateCFProperty(child, m.k.bsd, nil, 0); p != nil {
				nm = cf_to_str(p, nb[:])
				CFRelease(p)
			}
			IOObjectRelease(child)
		}
		// physical disks only: skip disk images ("Virtual Interface") and idle readers
		if len(nm) == 0 || m.ndisks == MAX_DISKS || is_virtual(m, obj) || !disk_has_io(m, obj) {
			IOObjectRelease(obj)
			continue
		}
		dk := &m.disks[m.ndisks]
		dk^ = MacDisk {
			obj  = obj,
			name = strings.clone(nm),
			r    = reg_addf(m.reg, 1, "d.%s.r", nm),
			w    = reg_addf(m.reg, 1, "d.%s.w", nm),
			u    = reg_addf(m.reg, 1, "d.%s.u", nm),
		}
		m.ndisks += 1
	}
}

@(private = "file")
is_virtual :: proc(m: ^Collector, obj: io_object_t) -> bool {
	pc := IORegistryEntrySearchCFProperty(obj, "IOService", m.k.proto_chars, nil, 3)
	if pc == nil do return false
	defer CFRelease(pc)
	if CFGetTypeID(pc) != CFDictionaryGetTypeID() do return false
	b: [64]u8
	return cf_to_str(CFDictionaryGetValue(pc, m.k.phys_ic), b[:]) == "Virtual Interface"
}

@(private = "file")
disk_has_io :: proc(m: ^Collector, obj: io_object_t) -> bool {
	st, ok := disk_stats(m, obj)
	return ok && st[0] + st[1] > 0
}

@(private = "file")
disk_stats :: proc(m: ^Collector, obj: io_object_t) -> ([3]u64, bool) {
	p := IORegistryEntryCreateCFProperty(obj, m.k.stats, nil, 0)
	if p == nil do return {}, false
	defer CFRelease(p)
	if CFGetTypeID(p) != CFDictionaryGetTypeID() do return {}, false
	get :: proc(p: rawptr, k: CFStringRef) -> u64 {
		v, _ := cf_dict_i64(p, k)
		return u64(max(v, 0))
	}
	return {get(p, m.k.bytes_r), get(p, m.k.bytes_w), get(p, m.k.time_r) + get(p, m.k.time_w)}, true
}

// ------------------------------------------------------------ sampling

collector_sample :: proc(m: ^Collector, s: ^Sample) {
	now := mono_ns()
	dt := m.prev_ns > 0 ? f64(now - m.prev_ns) / 1e9 : 0
	m.prev_ns = now
	pt := cpu_ns()
	if now - m.last_scan > 60_000_000_000 {
		m.last_scan = now
		mac_scan(m)
	}
	mark(0, &pt)
	sample_cpu(m, s)
	la: [3]f64
	if mac_getloadavg(&la[0], 3) == 3 {
		sample_setf(s, m.id.load1, 100, la[0])
		sample_setf(s, m.id.load5, 100, la[1])
		sample_setf(s, m.id.load15, 100, la[2])
	}
	mark(1, &pt)
	sample_mem(m, s, dt)
	mark(2, &pt)
	sample_net(m, s, dt)
	mark(3, &pt)
	sample_disk(m, s, dt)
	fs_sample(&m.fs, m.reg, s, now)
	mark(4, &pt)
	// IOReport sampling costs ~4.5 ms of CPU, so it runs every 4 s; counters
	// are cumulative, so energy stays exact and the held power is the 4 s average.
	if m.ior_prev_ns == 0 || now - m.ior_prev_ns >= IOR_EVERY_NS do sample_power(m, now)
	for i in 0 ..< 5 do if m.power_have[i] do sample_setf(s, m.power_ids[i], i == 4 ? 1 : 10, m.power_last[i])
	mark(5, &pt)
	sample_battery(m, s)
	sample_smc(m, s)
	sample_gpu_mem(m, s)
	mark(6, &pt)
	if now - m.last_slow >= 10_000_000_000 || m.last_slow == 0 {
		m.last_slow = now
		read_temps(m)
	}
	for i in 0 ..< 4 do if m.temp_have[i] do sample_set(s, m.id.t[i], round_i64(m.temp_last[i]))
	mark(7, &pt)
	if m.have_thermal {
		st: u64
		if notify_get_state(m.thermal_token, &st) == 0 do sample_set(s, m.id.thermal, i64(min(st, 100)))
	}
	mark(8, &pt)
	if now - m.last_procs >= 30_000_000_000 || m.last_procs == 0 {
		m.last_procs = now
		scan_procs(m, s)
	}
	mark(9, &pt)
}

@(private = "file")
sample_cpu :: proc(m: ^Collector, s: ^Sample) {
	ncpu: natural_t
	pinfo: [^]c.int
	cnt: c.uint
	if host_processor_info(m.host, MAC_PROCESSOR_CPU_LOAD_INFO, &ncpu, &pinfo, &cnt) != 0 do return
	if pinfo == nil do return
	defer vm_deallocate(mach_task_self(), uint(uintptr(pinfo)), uint(cnt) * size_of(c.int))
	n := min(int(ncpu), m.ncores)
	cur: [MAX_CORES]Ticks
	for i in 0 ..< n do for k in 0 ..< 4 do cur[i][k] = u64(u32(pinfo[i * 4 + k]))
	if m.have_prev {
		tot: [4]u64
		grp: [2][2]f64 // [e/p][busy,total]
		for i in 0 ..< n {
			dl: [4]u64
			all: u64 = 0
			for k in 0 ..< 4 {
				// u32 counters wrap
				dl[k] = (cur[i][k] - m.prev[i][k]) & 0xffff_ffff
				tot[k] += dl[k]
				all += dl[k]
			}
			if all == 0 do continue
			busy := all - dl[2]
			sample_setf(s, m.core_ids[i], 1, 100 * f64(busy) / f64(all))
			g := i < m.n_e ? 0 : 1
			grp[g][0] += f64(busy)
			grp[g][1] += f64(all)
		}
		all := tot[0] + tot[1] + tot[2] + tot[3]
		if all > 0 {
			f := 100 / f64(all)
			sample_setf(s, m.id.cpu, 10, f64(all - tot[2]) * f)
			sample_setf(s, m.id.usr, 1, f64(tot[0]) * f)
			sample_setf(s, m.id.sys, 1, f64(tot[1]) * f)
			sample_setf(s, m.id.nice, 1, f64(tot[3]) * f)
		}
		if m.n_e > 0 && grp[0][1] > 0 do sample_setf(s, m.id.cpu_e, 1, 100 * grp[0][0] / grp[0][1])
		if m.n_e > 0 && grp[1][1] > 0 do sample_setf(s, m.id.cpu_p, 1, 100 * grp[1][0] / grp[1][1])
	}
	for i in 0 ..< n do m.prev[i] = cur[i]
	m.have_prev = true
}

@(private = "file")
sat_sub :: #force_inline proc(a, b: u64) -> u64 {
	return a > b ? a - b : 0
}

@(private = "file")
sample_mem :: proc(m: ^Collector, s: ^Sample, dt: f64) {
	vm: VmStats64
	cnt := c.uint(size_of(VmStats64) / size_of(c.int))
	if host_statistics64(m.host, MAC_HOST_VM_INFO64, &vm, &cnt) == 0 {
		pg := m.page
		app := sat_sub(u64(vm.internal_page_count), u64(vm.purgeable_count)) * pg
		wired := u64(vm.wire_count) * pg
		compressed := u64(vm.compressor_page_count) * pg
		used := app + wired + compressed
		cache := (u64(vm.external_page_count) + u64(vm.purgeable_count)) * pg
		sample_set(s, m.id.mtotal, i64(m.mem_total >> 20))
		sample_set(s, m.id.mused, i64(used >> 20))
		sample_set(s, m.id.mavail, i64(sat_sub(m.mem_total, used) >> 20))
		sample_set(s, m.id.mcache, i64(cache >> 20))
		sample_set(s, m.id.mapp, i64(app >> 20))
		sample_set(s, m.id.mwired, i64(wired >> 20))
		sample_set(s, m.id.mcomp, i64(compressed >> 20))
		sample_set(s, m.id.mfree, i64((u64(vm.free_count) + u64(vm.speculative_count)) * pg >> 20))
		if m.have_prev_vm && dt > 0 {
			p := m.prev_vm
			sample_setf(s, m.id.swin, 1, sig(f64(sat_sub(vm.swapins, p.swapins)) / dt, 2))
			sample_setf(s, m.id.swout, 1, sig(f64(sat_sub(vm.swapouts, p.swapouts)) / dt, 2))
			sample_setf(s, m.id.majflt, 1, sig(f64(sat_sub(vm.pageins, p.pageins)) / dt, 2))
		}
		m.prev_vm = vm
		m.have_prev_vm = true
	}
	xs: XswUsage
	l := uint(size_of(XswUsage))
	if sysctlbyname("vm.swapusage", &xs, &l, nil, 0) == 0 {
		sample_set(s, m.id.swtotal, i64(xs.total >> 20))
		sample_set(s, m.id.swused, i64(xs.used >> 20))
	}
}

@(private = "file")
sample_net :: proc(m: ^Collector, s: ^Sample, dt: f64) {
	if m.nnets == 0 do return
	it, ok := rt_iter(m)
	if !ok do return
	for {
		e, more := rt_next(&it)
		if !more do break
		for &n in m.nets[:m.nnets] {
			if n.index != e.index || !n.seen do continue
			if n.have && dt > 0 && e.ibytes >= n.prev[0] && e.obytes >= n.prev[1] {
				sample_setf(s, n.rx, 1, sig(f64(e.ibytes - n.prev[0]) / 1024 / dt, 2))
				sample_setf(s, n.tx, 1, sig(f64(e.obytes - n.prev[1]) / 1024 / dt, 2))
			}
			n.prev = {e.ibytes, e.obytes}
			n.have = true
			sample_set(s, n.rxt, i64(e.ibytes >> 20))
			sample_set(s, n.txt, i64(e.obytes >> 20))
		}
	}
}

@(private = "file")
sample_disk :: proc(m: ^Collector, s: ^Sample, dt: f64) {
	for &dk in m.disks[:m.ndisks] {
		cur, ok := disk_stats(m, dk.obj)
		if !ok do continue
		if dk.have && dt > 0 {
			p := dk.prev
			sample_setf(s, dk.r, 1, sig(f64(sat_sub(cur[0], p[0])) / 1024 / dt, 2))
			sample_setf(s, dk.w, 1, sig(f64(sat_sub(cur[1], p[1])) / 1024 / dt, 2))
			sample_setf(s, dk.u, 1, min(100, f64(sat_sub(cur[2], p[2])) / 1e7 / dt))
		}
		dk.prev = cur
		dk.have = true
	}
}

@(private = "file")
energy_j :: proc(v: f64, unit: string) -> f64 {
	switch unit {
	case "mJ":
		return v / 1e3
	case "uJ":
		return v / 1e6
	case "nJ":
		return v / 1e9
	}
	return v / 1e3
}

@(private = "file")
sample_power :: proc(m: ^Collector, now: u64) {
	if !m.have_ior do return
	r := &m.ior
	cur := r.createSamples(m.ior_sub, m.ior_chans, nil)
	if cur == nil do return
	prev := m.ior_prev
	prev_ns := m.ior_prev_ns
	m.ior_prev = cur
	m.ior_prev_ns = now
	if prev == nil do return
	defer CFRelease(prev)
	dt := f64(now - prev_ns) / 1e9
	if dt <= 0 do return
	delta := r.createSamplesDelta(prev, cur, nil)
	if delta == nil do return
	defer CFRelease(delta)
	arr := CFDictionaryGetValue(delta, m.k.channels)
	if arr == nil do return
	cpu_j, gpu_j, ane_j, dram_j, gpu0_j: f64
	gpu_busy, gpu_all: f64
	have_gpu_energy := false
	for i in 0 ..< CFArrayGetCount(arr) {
		it := CFArrayGetValueAtIndex(arr, i)
		if it == nil do continue
		gb: [32]u8
		grp := cf_to_str(r.channelGetGroup(it), gb[:])
		nb: [64]u8
		name := cf_to_str(r.channelGetChannelName(it), nb[:])
		if grp == "Energy Model" {
			if strings.contains(name, "DTL") do continue
			ub: [8]u8
			j := energy_j(f64(r.simpleGetIntegerValue(it, 0)), cf_to_str(r.channelGetUnitLabel(it), ub[:]))
			if name == "CPU Energy" {
				cpu_j += j
			} else if name == "GPU Energy" {
				gpu_j += j
				have_gpu_energy = true
			} else if strings.has_prefix(name, "GPU") && !strings.has_prefix(name, "GPU SRAM") {
				gpu0_j += j
			} else if strings.has_prefix(name, "ANE") {
				ane_j += j
			} else if strings.has_prefix(name, "DRAM") {
				dram_j += j
			}
		} else if grp == "GPU Stats" && name == "GPUPH" {
			sc := r.stateGetCount(it)
			for k in 0 ..< sc {
				res := f64(r.stateGetResidency(it, k))
				sb: [32]u8
				st := cf_to_str(r.stateGetNameForIndex(it, k), sb[:])
				gpu_all += res
				if st != "OFF" && st != "IDLE" && st != "DOWN" do gpu_busy += res
			}
		}
	}
	if !have_gpu_energy do gpu_j = gpu0_j
	m.power_last = {cpu_j / dt, gpu_j / dt, ane_j / dt, dram_j / dt, gpu_all > 0 ? 100 * gpu_busy / gpu_all : 0}
	m.power_have = {true, true, true, true, gpu_all > 0}
}

// SMC power keys (as macmon reads them): PSTR = whole-system power, PDBR
// (M1-M4) or PBwo (M5) = built-in display backlight. Instantaneous watts.
@(private = "file")
sample_smc :: proc(m: ^Collector, s: ^Sample) {
	if !m.have_smc do return
	if m.have_smc_sys {
		if w, ok := smc_read_float(&m.smc, fourcc("PSTR"), m.smc_sys); ok && w > 0 do sample_setf(s, m.id.p_sys, 10, f64(w))
	}
	if m.have_smc_disp {
		if w, ok := smc_read_float(&m.smc, m.smc_disp_key, m.smc_disp); ok && w >= 0 do sample_setf(s, m.id.p_disp, 10, f64(w))
	}
}

// Unified memory the GPU has in use / has allocated (bytes -> MiB).
@(private = "file")
sample_gpu_mem :: proc(m: ^Collector, s: ^Sample) {
	if m.agx == 0 do return
	ps := IORegistryEntryCreateCFProperty(m.agx, m.k.perf, nil, 0)
	if ps == nil do return
	defer CFRelease(ps)
	if CFGetTypeID(ps) != CFDictionaryGetTypeID() do return
	used, ok1 := cf_dict_i64(ps, m.k.gin)
	alloc, ok2 := cf_dict_i64(ps, m.k.galloc)
	if !ok1 || !ok2 || used < 0 || alloc <= 0 do return
	sample_set(s, m.id.gmem, used >> 20)
	sample_set(s, m.id.gmemt, alloc >> 20)
}

@(private = "file")
batt_prop :: proc(m: ^Collector, key: CFStringRef) -> (i64, bool) {
	p := IORegistryEntryCreateCFProperty(m.batt, key, nil, 0)
	if p == nil do return 0, false
	defer CFRelease(p)
	return cf_to_i64(p)
}

@(private = "file")
sample_battery :: proc(m: ^Collector, s: ^Sample) {
	if m.batt == 0 do return
	if t := IORegistryEntryCreateCFProperty(m.batt, m.k.telemetry, nil, 0); t != nil {
		defer CFRelease(t)
		if CFGetTypeID(t) == CFDictionaryGetTypeID() && !m.have_smc_sys {
			if mw, ok := cf_dict_i64(t, m.k.sys_load); ok && mw > 0 do sample_setf(s, m.id.p_sys, 10, f64(mw) / 1000)
		}
	}
	cur, ok1 := batt_prop(m, m.k.cur_cap)
	mx, ok2 := batt_prop(m, m.k.max_cap)
	if ok1 && ok2 && mx > 0 do sample_setf(s, m.id.batt, 1, 100 * f64(cur) / f64(mx))
	if e, ok := batt_prop(m, m.k.ext); ok do sample_set(s, m.id.ac, e)
}

@(private = "file")
read_temps :: proc(m: ^Collector) {
	if !m.have_hid do return
	h := &m.hid
	sum: [4]f64
	mx := [4]f64{-1000, -1000, -1000, -1000}
	cnt: [4]f64
	for t in m.temps[:m.ntemps] {
		ev := h.serviceCopyEvent(t.svc, 15, 0, 0)
		if ev == nil do continue
		v := h.eventGetFloatValue(ev, 15 << 16)
		CFRelease(ev)
		if !(v > 0 && v <= 150) do continue
		k := int(t.kind)
		sum[k] += v
		cnt[k] += 1
		mx[k] = max(mx[k], v)
	}
	for k in 0 ..< 4 {
		// CPU: hottest die sensor (matches what throttling reacts to); others: average
		m.temp_have[k] = cnt[k] > 0
		if cnt[k] > 0 do m.temp_last[k] = k == 0 ? mx[k] : sum[k] / cnt[k]
	}
}

@(private = "file")
scan_procs :: proc(m: ^Collector, s: ^Sample) {
	pids: [8192]c.int
	n := proc_listallpids(&pids[0], size_of(pids))
	if n <= 0 do return
	n = min(n, len(pids))
	ag: [3]i64
	for pid in pids[:n] {
		nb: [64]u8
		k := proc_name(pid, &nb[0], len(nb))
		if k <= 0 do continue
		if a, ok := agent_kind(string(nb[:k])); ok do ag[a] += 1
	}
	sample_set(s, m.id.procs, i64(n))
	for k in 0 ..< 3 do sample_set(s, m.id.ag[k], ag[k])
}

// Host description for clients (key=value lines).
collector_info :: proc(m: ^Collector, out: ^Buf) {
	buf_string(out, "os=macos\n")
	fs_info(&m.fs, out)
	buf_string(out, tprintf("cpu=%s\ncores=%d\n", m.cpu_name, m.ncores))
	if m.n_e > 0 do buf_string(out, tprintf("cores.e=%d\n", m.n_e))
	bt: [2]i64 // struct timeval
	bl := uint(size_of(bt))
	if sysctlbyname("kern.boottime", &bt, &bl, nil, 0) == 0 && bt[0] > 0 do buf_string(out, tprintf("boot=%d\n", bt[0]))
	if m.have_ior do buf_string(out, tprintf("gpu.m0=%s GPU\n", m.cpu_name))
	for n in m.nets[:m.nnets] {
		buf_string(out, tprintf("if.%s=%s\n", n.name, n.kind))
		if a, ok := ipv4_of(n.name); ok do buf_string(out, tprintf("addr.%s=%s\n", n.name, a))
	}
	if !m.have_ior do buf_string(out, "note.power=IOReport unavailable\n")
}
