#+build windows
// Native Windows collector, modeled directly on src/collect/windows.rs.
// Uses Win32 and Native APIs (no WMI, no PDH, no administrator rights):
// - CPU per logical processor: NtQuerySystemInformation(SystemProcessorPerformanceInformation)
// - Load average, procs, coding agents: NtQuerySystemInformation(SystemProcessInformation)
// - Memory: GlobalMemoryStatusEx, K32GetPerformanceInfo, NtQuerySystemInformation(SystemPageFileInformation)
// - Disks: IOCTL_DISK_PERFORMANCE on \\.\PhysicalDrive0..15
// - Network: GetIfTable2 / GetIfEntry2 / FreeMibTable
// - Filesystems: fixed drives (fs.odin)
// - Battery: GetSystemPowerStatus
// - CPU clock: CallNtPowerInformation(ProcessorInformation)
package vitals

import "core:math"
import "core:strings"
import win "core:sys/windows"

@(private = "file")
WIN_MAX_CORES :: 1024
@(private = "file")
WIN_MAX_DISKS :: 16
@(private = "file")
WIN_MAX_NETS :: 16
@(private = "file")
WIN_RESCAN_NS :: u64(60_000_000_000)
@(private = "file")
WIN_MEDIUM_NS :: u64(5_000_000_000)
@(private = "file")
WIN_LOAD_NS :: u64(5_000_000_000)

@(private = "file")
SystemProcessInformation :: u32(5)
@(private = "file")
SystemProcessorPerformanceInformation :: u32(8)
@(private = "file")
SystemPageFileInformation :: u32(18)
@(private = "file")
STATUS_INFO_LENGTH_MISMATCH :: i32(-1073741820) // 0xC0000004
@(private = "file")
ProcessorInformation :: u32(11)
@(private = "file")
IOCTL_DISK_PERFORMANCE :: u32(0x0007_0020)
@(private = "file")
RRF_RT_REG_SZ :: u32(0x00000002)

@(private = "file")
Win_Proc_Perf_Info :: struct {
	IdleTime:       i64,
	KernelTime:     i64,
	UserTime:       i64,
	DpcTime:        i64,
	InterruptTime:  i64,
	InterruptCount: u32,
	_pad:           u32,
}
#assert(size_of(Win_Proc_Perf_Info) == 48)

@(private = "file")
Win_Unicode_String :: struct {
	Length:        u16,
	MaximumLength: u16,
	Buffer:        [^]u16,
}

Win_Sys_Proc_Info :: struct {
	NextEntryOffset:              u32,
	NumberOfThreads:              u32,
	WorkingSetPrivateSize:        i64,
	HardFaultCount:               u32,
	NumberOfThreadsHighWatermark: u32,
	CycleTime:                    u64,
	CreateTime:                   i64,
	UserTime:                     i64,
	KernelTime:                   i64,
	ImageName:                    Win_Unicode_String,
	BasePriority:                 i32,
	UniqueProcessId:              uintptr,
	InheritedFromUniqueProcessId: uintptr,
	HandleCount:                  u32,
	SessionId:                    u32,
	UniqueProcessKey:             uintptr,
	PeakVirtualSize:              uintptr,
	VirtualSize:                  uintptr,
	PageFaultCount:               u32,
	PeakWorkingSetSize:           uintptr,
	WorkingSetSize:               uintptr,
	QuotaPeakPagedPoolUsage:      uintptr,
	QuotaPagedPoolUsage:          uintptr,
	QuotaPeakNonPagedPoolUsage:   uintptr,
	QuotaNonPagedPoolUsage:       uintptr,
	PagefileUsage:                uintptr,
	PeakPagefileUsage:            uintptr,
	PrivatePageCount:             uintptr,
	ReadOperationCount:           i64,
	WriteOperationCount:          i64,
	OtherOperationCount:          i64,
	ReadTransferCount:            i64,
	WriteTransferCount:           i64,
	OtherTransferCount:           i64,
}
#assert(size_of(Win_Sys_Proc_Info) == 256)

Win_Sys_Thread_Info :: struct {
	KernelTime:      i64,
	UserTime:        i64,
	CreateTime:      i64,
	WaitTime:        u32,
	StartAddress:    rawptr,
	UniqueProcess:   uintptr,
	UniqueThread:    uintptr,
	Priority:        i32,
	BasePriority:    i32,
	ContextSwitches: u32,
	ThreadState:     u32,
	WaitReason:      u32,
}
#assert(size_of(Win_Sys_Thread_Info) == 80)

@(private = "file")
Win_Memory_Status_Ex :: struct {
	dwLength:                u32,
	dwMemoryLoad:            u32,
	ullTotalPhys:            u64,
	ullAvailPhys:            u64,
	ullTotalPageFile:        u64,
	ullAvailPageFile:        u64,
	ullTotalVirtual:         u64,
	ullAvailVirtual:         u64,
	ullAvailExtendedVirtual: u64,
}

@(private = "file")
Win_Perf_Info :: struct {
	cb:                u32,
	CommitTotal:       uintptr,
	CommitLimit:       uintptr,
	CommitPeak:        uintptr,
	PhysicalTotal:     uintptr,
	PhysicalAvailable: uintptr,
	SystemCache:       uintptr,
	KernelTotal:       uintptr,
	KernelPaged:       uintptr,
	KernelNonpaged:    uintptr,
	PageSize:          uintptr,
	HandleCount:       u32,
	ProcessCount:      u32,
	ThreadCount:       u32,
}

@(private = "file")
Win_Proc_Power_Info :: struct {
	Number:           u32,
	MaxMhz:           u32,
	CurrentMhz:       u32,
	MhzLimit:         u32,
	MaxIdleState:     u32,
	CurrentIdleState: u32,
}

@(private = "file")
Win_Power_Status :: struct {
	ACLineStatus:        u8,
	BatteryFlag:         u8,
	BatteryLifePercent:  u8,
	SystemStatusFlag:    u8,
	BatteryLifeTime:     u32,
	BatteryFullLifeTime: u32,
}

@(private = "file")
Win_Disk_Perf :: struct {
	BytesRead:           i64,
	BytesWritten:        i64,
	ReadTime:            i64,
	WriteTime:           i64,
	IdleTime:            i64,
	ReadCount:           u32,
	WriteCount:          u32,
	QueueDepth:          u32,
	SplitCount:          u32,
	QueryTime:           i64,
	StorageDeviceNumber: u32,
	StorageManagerName:  [8]u16,
}
#assert(size_of(Win_Disk_Perf) == 88)

@(private = "file")
Win_Guid :: struct {
	d1: u32,
	d2: u16,
	d3: u16,
	d4: [8]u8,
}

@(private = "file")
Win_Mib_If_Row2 :: struct {
	InterfaceLuid:               u64,
	InterfaceIndex:              u32,
	InterfaceGuid:               Win_Guid,
	Alias:                       [257]u16,
	Description:                 [257]u16,
	PhysicalAddressLength:       u32,
	PhysicalAddress:             [32]u8,
	PermanentPhysicalAddress:    [32]u8,
	Mtu:                         u32,
	Type:                        u32,
	TunnelType:                  u32,
	MediaType:                   u32,
	PhysicalMediumType:          u32,
	AccessType:                  u32,
	DirectionType:               u32,
	InterfaceAndOperStatusFlags: u8,
	OperStatus:                  u32,
	AdminStatus:                 u32,
	MediaConnectState:           u32,
	NetworkGuid:                 Win_Guid,
	ConnectionType:              u32,
	TransmitLinkSpeed:           u64,
	ReceiveLinkSpeed:            u64,
	InOctets:                    u64,
	InUcastPkts:                 u64,
	InNUcastPkts:                u64,
	InDiscards:                  u64,
	InErrors:                    u64,
	InUnknownProtos:             u64,
	InUcastOctets:               u64,
	InMulticastOctets:           u64,
	InBroadcastOctets:           u64,
	OutOctets:                   u64,
	OutUcastPkts:                u64,
	OutNUcastPkts:               u64,
	OutDiscards:                 u64,
	OutErrors:                   u64,
	OutUcastOctets:              u64,
	OutMulticastOctets:          u64,
	OutBroadcastOctets:          u64,
	OutQLen:                     u64,
}
#assert(size_of(Win_Mib_If_Row2) == 1352)

@(private = "file")
Win_Mib_If_Table2 :: struct {
	NumEntries: u32,
	Table:      [1]Win_Mib_If_Row2,
}

foreign import win_col_kernel32 "system:kernel32.lib"
foreign import win_col_ntdll "system:ntdll.lib"
foreign import win_col_powrprof "system:powrprof.lib"
foreign import win_col_iphlpapi "system:iphlpapi.lib"
foreign import win_col_advapi32 "system:advapi32.lib"

@(default_calling_convention = "system")
foreign win_col_kernel32 {
	@(link_name = "GetActiveProcessorCount")
	win_GetActiveProcessorCount :: proc(GroupNumber: u16) -> u32 ---
	@(link_name = "GlobalMemoryStatusEx")
	win_GlobalMemoryStatusEx :: proc(lpBuffer: ^Win_Memory_Status_Ex) -> win.BOOL ---
	@(link_name = "K32GetPerformanceInfo")
	win_K32GetPerformanceInfo :: proc(pPerformanceInformation: ^Win_Perf_Info, cb: u32) -> win.BOOL ---
	@(link_name = "GetSystemPowerStatus")
	win_GetSystemPowerStatus :: proc(lpSystemPowerStatus: ^Win_Power_Status) -> win.BOOL ---
	@(link_name = "DeviceIoControl")
	win_DeviceIoControl :: proc(
		hDevice: win.HANDLE,
		dwIoControlCode: u32,
		lpInBuffer: rawptr,
		nInBufferSize: u32,
		lpOutBuffer: rawptr,
		nOutBufferSize: u32,
		lpBytesReturned: ^u32,
		lpOverlapped: rawptr,
	) -> win.BOOL ---
	@(link_name = "GetTickCount64")
	win_GetTickCount64 :: proc() -> u64 ---
}

@(default_calling_convention = "system")
foreign win_col_ntdll {
	@(link_name = "NtQuerySystemInformation")
	win_NtQuerySystemInformation :: proc(SystemInformationClass: u32, SystemInformation: rawptr, SystemInformationLength: u32, ReturnLength: ^u32) -> i32 ---
}

@(default_calling_convention = "system")
foreign win_col_powrprof {
	@(link_name = "CallNtPowerInformation")
	win_CallNtPowerInformation :: proc(InformationLevel: u32, InputBuffer: rawptr, InputBufferLength: u32, OutputBuffer: rawptr, OutputBufferLength: u32) -> i32 ---
}

@(default_calling_convention = "system")
foreign win_col_iphlpapi {
	@(link_name = "GetIfTable2")
	win_GetIfTable2 :: proc(Table: ^^Win_Mib_If_Table2) -> u32 ---
	@(link_name = "GetIfEntry2")
	win_GetIfEntry2 :: proc(Row: ^Win_Mib_If_Row2) -> u32 ---
	@(link_name = "FreeMibTable")
	win_FreeMibTable :: proc(Memory: rawptr) ---
}

@(default_calling_convention = "system")
foreign win_col_advapi32 {
	@(link_name = "RegGetValueW")
	win_RegGetValueW :: proc(
		hkey: win.HKEY,
		lpSubKey: win.LPCWSTR,
		lpValue: win.LPCWSTR,
		dwFlags: u32,
		pdwType: ^u32,
		pvData: rawptr,
		pcbData: ^u32,
	) -> i32 ---
}

@(private = "file")
Win_Ids :: struct {
	cpu, usr, sys:                       u32,
	load1, load5, load15, run:           u32,
	mtotal, mavail, mused, mcache:       u32,
	mfree, mwired, mapp:                 u32,
	swused, swtotal:                     u32,
	procs:                               u32,
	ag:                                  [3]u32,
	cmax, cbusy, mhz:                    u32,
}

@(private = "file")
Win_Disk :: struct {
	name: string,
	h:    win.HANDLE,
	ids:  [3]u32,
	prev: Maybe([4]u64),
}

@(private = "file")
Win_Net :: struct {
	luid:  u64,
	index: u32,
	name:  string,
	kind:  string,
	ids:   [4]u32,
	prev:  Maybe([2]u64),
	seen:  bool,
}

Collector :: struct {
	reg:         ^Registry,
	id:          Win_Ids,
	core_ids:    [dynamic]u32,
	prev:        [dynamic]Win_Proc_Perf_Info,
	cur:         [dynamic]Win_Proc_Perf_Info,
	ncores:      int,
	prev_ns:     u64,
	disks:       [dynamic]Win_Disk,
	nets:        [dynamic]Win_Net,
	last_scan:   u64,
	last_medium: u64,
	have_medium: bool,
	mhz_last:    Maybe(f64),
	fs:          Fs,
	cpu_name:    string,
	boot:        i64,
	load:        [3]f64,
	have_load:   bool,
	last_load:   u64,
	have_ll:     bool,
	proc_buf:    [dynamic]u64,
	pf_buf:      [dynamic]u64,
	batt_ids:    [3]u32,
	has_batt:    bool,
	busy:        [dynamic]f64,
}

@(private = "file")
win_net_name :: proc(alias: string, allocator := context.allocator) -> string {
	b := strings.builder_make(context.temp_allocator)
	prev_dash := false
	for ch in transmute([]u8)alias {
		if ch >= 'A' && ch <= 'Z' {
			strings.write_byte(&b, ch + 32)
			prev_dash = false
		} else if (ch >= 'a' && ch <= 'z') || (ch >= '0' && ch <= '9') || ch == '_' || ch == '-' {
			strings.write_byte(&b, ch)
			prev_dash = ch == '-'
		} else if !prev_dash {
			strings.write_byte(&b, '-')
			prev_dash = true
		}
	}
	t := strings.trim(strings.to_string(b), "-")
	if len(t) == 0 do return strings.clone("if", allocator)
	if len(t) > 32 do t = t[:32]
	return strings.clone(t, allocator)
}

@(private = "file")
win_damp :: proc(load: ^[3]f64, n: f64, dt: f64) {
	periods := [3]f64{60.0, 300.0, 900.0}
	for i in 0 ..< 3 {
		e := math.exp(-dt / periods[i])
		load[i] = load[i] * e + n * (1.0 - e)
	}
}

@(private = "file")
win_reg_string :: proc(subkey, value: string) -> string {
	wsub := win.utf8_to_wstring(subkey, context.temp_allocator)
	wval := win.utf8_to_wstring(value, context.temp_allocator)
	buf: [256]u16
	sz: u32 = size_of(buf)
	if win_RegGetValueW(win.HKEY_LOCAL_MACHINE, wsub, wval, RRF_RT_REG_SZ, nil, &buf[0], &sz) != 0 {
		return ""
	}
	n := int(sz / 2)
	if n > len(buf) do n = len(buf)
	return win_from_wide(buf[:n], context.temp_allocator)
}

@(private = "file")
win_disk_perf :: proc(h: win.HANDLE) -> (Win_Disk_Perf, bool) {
	p: Win_Disk_Perf
	ret: u32 = 0
	ok := win_DeviceIoControl(h, IOCTL_DISK_PERFORMANCE, nil, 0, &p, size_of(Win_Disk_Perf), &ret, nil)
	return p, bool(ok)
}

@(private = "file")
win_cpu_mhz :: proc(n: int) -> (f64, bool) {
	if n <= 0 do return 0, false
	v := make([]Win_Proc_Power_Info, n, context.temp_allocator)
	sz := u32(n * size_of(Win_Proc_Power_Info))
	if win_CallNtPowerInformation(ProcessorInformation, nil, 0, raw_data(v), sz) != 0 do return 0, false
	sum: f64 = 0
	k := 0
	for p in v {
		if p.CurrentMhz > 0 {
			sum += f64(p.CurrentMhz)
			k += 1
		}
	}
	if k == 0 do return 0, false
	return sum / f64(k), true
}

collector_init :: proc(w: ^Collector, reg: ^Registry) -> bool {
	w^ = {}
	w.reg = reg
	w.boot = now() - i64(win_GetTickCount64() / 1000)
	id := &w.id
	id.cpu = reg_add(reg, "cpu", 10)
	id.usr = reg_add(reg, "cpu.usr", 1)
	id.sys = reg_add(reg, "cpu.sys", 1)
	id.load1 = reg_add(reg, "load1", 100)
	id.load5 = reg_add(reg, "load5", 100)
	id.load15 = reg_add(reg, "load15", 100)
	id.run = reg_add(reg, "procs.run", 1)
	id.mtotal = reg_add(reg, "mem.total", 1)
	id.mavail = reg_add(reg, "mem.avail", 1)
	id.mused = reg_add(reg, "mem.used", 1)
	id.mcache = reg_add(reg, "mem.cache", 1)
	id.mfree = reg_add(reg, "mem.free", 1)
	id.mwired = reg_add(reg, "mem.wired", 1)
	id.mapp = reg_add(reg, "mem.app", 1)
	id.swused = reg_add(reg, "swap.used", 1)
	id.swtotal = reg_add(reg, "swap.total", 1)
	id.procs = reg_add(reg, "procs", 1)
	id.ag = {reg_add(reg, "ag.claude", 1), reg_add(reg, "ag.codex", 1), reg_add(reg, "ag.node", 1)}
	id.cmax = reg_add(reg, "cpu.max", 10)
	id.cbusy = reg_add(reg, "cpu.nbusy", 1)
	id.mhz = reg_add(reg, "cpu.mhz", 1)

	raw_cpu := win_reg_string("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString")
	if len(raw_cpu) == 0 {
		w.cpu_name = strings.clone("CPU")
	} else {
		w.cpu_name = clean_cpu_name(raw_cpu, context.allocator)
	}

	ps: Win_Power_Status
	if win_GetSystemPowerStatus(&ps) && ps.BatteryFlag != 128 && ps.BatteryFlag != 255 {
		w.has_batt = true
		w.batt_ids = {reg_add(reg, "batt", 1), reg_add(reg, "ac", 1), reg_add(reg, "batt.min", 1)}
	}

	win_scan_disks(w)
	w.last_scan = mono_ns()
	return true
}

collector_destroy :: proc(w: ^Collector) {
	delete(w.core_ids)
	delete(w.prev)
	delete(w.cur)
	for d in w.disks {
		if d.h != nil && d.h != win.INVALID_HANDLE_VALUE do win.CloseHandle(d.h)
		delete(d.name)
	}
	delete(w.disks)
	for n in w.nets do delete(n.name)
	delete(w.nets)
	delete(w.cpu_name)
	delete(w.proc_buf)
	delete(w.pf_buf)
	delete(w.busy)
}

@(private = "file")
win_scan_disks :: proc(w: ^Collector) {
	for n in 0 ..< WIN_MAX_DISKS {
		name := tprintf("disk%d", n)
		found := false
		for d in w.disks do if d.name == name { found = true; break }
		if found do continue
		path := tprintf("\\\\.\\PhysicalDrive%d", n)
		wpath := win.utf8_to_wstring(path, context.temp_allocator)
		h := win.CreateFileW(wpath, 0, win.FILE_SHARE_READ | win.FILE_SHARE_WRITE, nil, win.OPEN_EXISTING, 0, nil)
		if h == win.INVALID_HANDLE_VALUE do continue
		if _, ok := win_disk_perf(h); !ok {
			win.CloseHandle(h)
			continue
		}
		ids := [3]u32 {
			reg_add(w.reg, tprintf("d.%s.r", name), 1),
			reg_add(w.reg, tprintf("d.%s.w", name), 1),
			reg_add(w.reg, tprintf("d.%s.u", name), 1),
		}
		append(&w.disks, Win_Disk{name = strings.clone(name), h = h, ids = ids})
	}
}

collector_sample :: proc(w: ^Collector, s: ^Sample) {
	now_ns := mono_ns()
	rescan := now_ns - w.last_scan >= WIN_RESCAN_NS
	if rescan {
		win_scan_disks(w)
		w.last_scan = now_ns
	}
	dt := w.prev_ns != 0 ? f64(now_ns - w.prev_ns) / 1e9 : 0.0
	win_sample_cpu(w, s)
	if !w.have_ll || now_ns - w.last_load >= WIN_LOAD_NS {
		ldt := w.have_ll ? f64(now_ns - w.last_load) / 1e9 : 0.0
		w.last_load = now_ns
		w.have_ll = true
		win_sample_procs(w, s, ldt)
	}
	if w.have_load {
		sample_setf(s, w.id.load1, 100, w.load[0])
		sample_setf(s, w.id.load5, 100, w.load[1])
		sample_setf(s, w.id.load15, 100, w.load[2])
	}
	win_sample_mem(w, s)
	win_sample_disks(w, s, dt)
	win_sample_nets(w, s, dt, rescan || w.prev_ns == 0)
	if !w.have_medium || now_ns - w.last_medium >= WIN_MEDIUM_NS {
		w.last_medium = now_ns
		w.have_medium = true
		if mhz, ok := win_cpu_mhz(max(w.ncores, 1)); ok {
			w.mhz_last = mhz
		}
	}
	if mhz, ok := w.mhz_last.?; ok {
		sample_setf(s, w.id.mhz, 1, mhz)
	}
	win_sample_battery(w, s)
	fs_sample(&w.fs, w.reg, s, now_ns)
	w.prev_ns = now_ns
}

@(private = "file")
win_sample_cpu :: proc(w: ^Collector, s: ^Sample) {
	n := clamp(int(win_GetActiveProcessorCount(0xFFFF)), 1, WIN_MAX_CORES)
	resize(&w.cur, n)
	sz := size_of(Win_Proc_Perf_Info)
	ret: u32 = 0
	if win_NtQuerySystemInformation(SystemProcessorPerformanceInformation, raw_data(w.cur), u32(n * sz), &ret) != 0 {
		return
	}
	n = min(int(ret) / sz, n)
	for len(w.core_ids) < n {
		append(&w.core_ids, reg_add(w.reg, tprintf("c.%d", len(w.core_ids)), 1))
	}
	if len(w.prev) == n {
		tot, idle, user: u64 = 0, 0, 0
		clear(&w.busy)
		for i in 0 ..< n {
			c := w.cur[i]
			p := w.prev[i]
			di := u64(max(c.IdleTime - p.IdleTime, 0))
			dk := u64(max(c.KernelTime - p.KernelTime, 0))
			du := u64(max(c.UserTime - p.UserTime, 0))
			t := dk + du
			tot += t
			idle += min(di, t)
			user += du
			if t > 0 {
				b := 100.0 * f64(t - min(di, t)) / f64(t)
				sample_setf(s, w.core_ids[i], 1, b)
				append(&w.busy, b)
			}
		}
		if tot > 0 {
			b := f64(tot - idle)
			sample_setf(s, w.id.cpu, 10, 100.0 * b / f64(tot))
			sample_setf(s, w.id.usr, 1, 100.0 * f64(user) / f64(tot))
			sample_setf(s, w.id.sys, 1, 100.0 * max(b - f64(user), 0.0) / f64(tot))
		}
		if len(w.busy) > 0 {
			mx: f64 = 0
			nb: i64 = 0
			for b in w.busy {
				if b > mx do mx = b
				if b >= 50.0 do nb += 1
			}
			sample_setf(s, w.id.cmax, 10, mx)
			sample_set(s, w.id.cbusy, nb)
		}
	}
	w.ncores = n
	resize(&w.prev, n)
	copy(w.prev[:n], w.cur[:n])
}

win_query_procs_buf :: proc(buf: ^[dynamic]u64) -> ([]u8, bool) {
	if len(buf^) == 0 do resize(buf, 64 * 1024)
	for _ in 0 ..< 5 {
		ret: u32 = 0
		st := win_NtQuerySystemInformation(SystemProcessInformation, raw_data(buf^), u32(len(buf^) * 8), &ret)
		if st == STATUS_INFO_LENGTH_MISMATCH {
			want := max(int(ret), len(buf^) * 8) * 5 / 4
			resize(buf, (want + 7) / 8)
			continue
		}
		if st != 0 do return nil, false
		n := min(int(ret), len(buf^) * 8)
		if n == 0 do n = len(buf^) * 8
		return ([^]u8)(raw_data(buf^))[:n], true
	}
	return nil, false
}

@(private = "file")
win_sample_procs :: proc(w: ^Collector, s: ^Sample, dt: f64) {
	raw, ok := win_query_procs_buf(&w.proc_buf)
	if !ok do return
	n: i64 = 0
	run: u32 = 0
	ag: [3]i64
	off := 0
	total := len(raw)
	for off + size_of(Win_Sys_Proc_Info) <= total {
		e := (^Win_Sys_Proc_Info)(&raw[off])
		pid := u32(e.UniqueProcessId)
		if pid != 0 {
			n += 1
			nt := int(e.NumberOfThreads)
			t0 := off + size_of(Win_Sys_Proc_Info)
			tsz := size_of(Win_Sys_Thread_Info)
			if t0 + nt * tsz <= total {
				for k in 0 ..< nt {
					th := (^Win_Sys_Thread_Info)(&raw[t0 + k * tsz])
					if th.ThreadState == 1 || th.ThreadState == 2 || th.ThreadState == 7 {
						run += 1
					}
				}
			}
			if e.ImageName.Buffer != nil && e.ImageName.Length > 0 {
				wlen := int(e.ImageName.Length) / 2
				name := win_from_wide(e.ImageName.Buffer[:wlen], context.temp_allocator)
				lower := strings.to_lower(name, context.temp_allocator)
				if strings.has_suffix(lower, ".exe") do lower = lower[:len(lower) - 4]
				if k, oka := agent_kind(lower); oka {
					ag[k] += 1
				}
			}
		}
		if e.NextEntryOffset == 0 do break
		off += int(e.NextEntryOffset)
	}
	if len(w.proc_buf) > 4 << 20 {
		clear(&w.proc_buf)
		shrink(&w.proc_buf)
	}
	sample_set(s, w.id.procs, n)
	sample_set(s, w.id.run, i64(run))
	for i in 0 ..< 3 do sample_set(s, w.id.ag[i], ag[i])
	r := f64(run)
	if !w.have_load {
		w.load = {r, r, r}
		w.have_load = true
	} else if dt > 0 {
		win_damp(&w.load, r, dt)
	}
}

@(private = "file")
win_sample_mem :: proc(w: ^Collector, s: ^Sample) {
	mib :: #force_inline proc(b: u64) -> i64 {
		return i64(sat_add_u64(b, 1 << 19) >> 20)
	}
	m := Win_Memory_Status_Ex{dwLength = size_of(Win_Memory_Status_Ex)}
	pi := Win_Perf_Info{cb = size_of(Win_Perf_Info)}
	ok := bool(win_GlobalMemoryStatusEx(&m))
	ok_pi := bool(win_K32GetPerformanceInfo(&pi, pi.cb))
	if ok {
		used := sat_sub_u64(m.ullTotalPhys, m.ullAvailPhys)
		sample_set(s, w.id.mtotal, mib(m.ullTotalPhys))
		sample_set(s, w.id.mavail, mib(m.ullAvailPhys))
		sample_set(s, w.id.mused, mib(used))
		if ok_pi {
			page := u64(pi.PageSize)
			wired := u64(pi.KernelNonpaged) * page
			cache := u64(pi.SystemCache) * page
			sample_set(s, w.id.mwired, mib(wired))
			sample_set(s, w.id.mcache, mib(cache))
			sample_set(s, w.id.mfree, mib(sat_sub_u64(m.ullAvailPhys, cache)))
			sample_set(s, w.id.mapp, mib(sat_sub_u64(used, wired)))
		}
	}
	if swt, swu, okp := win_pagefiles(w); okp {
		sample_set(s, w.id.swtotal, mib(swt))
		sample_set(s, w.id.swused, mib(swu))
	}
}

@(private = "file")
win_pagefiles :: proc(w: ^Collector) -> (total: u64, used: u64, ok: bool) {
	if len(w.pf_buf) == 0 do resize(&w.pf_buf, 512)
	ret: u32 = 0
	if win_NtQuerySystemInformation(SystemPageFileInformation, raw_data(w.pf_buf), u32(len(w.pf_buf) * 8), &ret) != 0 {
		return 0, 0, false
	}
	base := ([^]u8)(raw_data(w.pf_buf))
	off := 0
	page := u64(4096)
	for off + 16 <= int(ret) {
		f := ([^]u32)(&base[off])
		total += u64(f[1]) * page
		used += u64(f[2]) * page
		if f[0] == 0 do break
		off += int(f[0])
	}
	return total, used, true
}

@(private = "file")
win_sample_disks :: proc(w: ^Collector, s: ^Sample, dt: f64) {
	for &d in w.disks {
		p, ok := win_disk_perf(d.h)
		if !ok do continue
		cur := [4]u64{u64(max(p.BytesRead, 0)), u64(max(p.BytesWritten, 0)), u64(max(p.IdleTime, 0)), u64(max(p.QueryTime, 0))}
		if o, okp := d.prev.?; okp && dt > 0 {
			sample_setf(s, d.ids[0], 1, f64(sat_sub_u64(cur[0], o[0])) / 1024.0 / dt)
			sample_setf(s, d.ids[1], 1, f64(sat_sub_u64(cur[1], o[1])) / 1024.0 / dt)
			q := sat_sub_u64(cur[3], o[3])
			if q > 0 {
				idle := min(sat_sub_u64(cur[2], o[2]), q)
				sample_setf(s, d.ids[2], 1, 100.0 * f64(q - idle) / f64(q))
			}
		}
		d.prev = cur
	}
}

@(private = "file")
win_scan_nets :: proc(w: ^Collector) {
	tbl: ^Win_Mib_If_Table2
	if win_GetIfTable2(&tbl) != 0 || tbl == nil do return
	defer win_FreeMibTable(tbl)
	rows := ([^]Win_Mib_If_Row2)(&tbl.Table[0])[:tbl.NumEntries]
	for &r in rows {
		if len(w.nets) >= WIN_MAX_NETS do break
		exists := false
		for n in w.nets do if n.luid == r.InterfaceLuid { exists = true; break }
		if exists do continue
		alias := win_from_wide(r.Alias[:], context.temp_allocator)
		hw := (r.InterfaceAndOperStatusFlags & 1) != 0
		filter := (r.InterfaceAndOperStatusFlags & 2) != 0
		lower_alias := strings.to_lower(alias, context.temp_allocator)
		kind: string
		if strings.has_prefix(lower_alias, "tailscale") {
			kind = "tailscale"
		} else if !hw || filter {
			continue
		} else if r.Type == 71 {
			kind = "wifi"
		} else if r.Type == 6 {
			kind = "ether"
		} else {
			continue
		}
		name := win_net_name(alias, context.temp_allocator)
		dup := false
		for n in w.nets do if n.name == name { dup = true; break }
		if dup do name = tprintf("%s-%d", name, r.InterfaceIndex)
		ids := [4]u32 {
			reg_add(w.reg, tprintf("n.%s.rx", name), 1),
			reg_add(w.reg, tprintf("n.%s.tx", name), 1),
			reg_add(w.reg, tprintf("n.%s.rxt", name), 1),
			reg_add(w.reg, tprintf("n.%s.txt", name), 1),
		}
		append(&w.nets, Win_Net {
			luid  = r.InterfaceLuid,
			index = r.InterfaceIndex,
			name  = strings.clone(name),
			kind  = kind,
			ids   = ids,
		})
	}
}

@(private = "file")
win_sample_nets :: proc(w: ^Collector, s: ^Sample, dt: f64, rescan: bool) {
	if rescan do win_scan_nets(w)
	for &n in w.nets {
		row: Win_Mib_If_Row2
		row.InterfaceLuid = n.luid
		n.seen = win_GetIfEntry2(&row) == 0
		if !n.seen {
			n.prev = nil
			continue
		}
		cur := [2]u64{row.InOctets, row.OutOctets}
		if o, okp := n.prev.?; okp && dt > 0 {
			sample_setf(s, n.ids[0], 1, f64(sat_sub_u64(cur[0], o[0])) / 1024.0 / dt)
			sample_setf(s, n.ids[1], 1, f64(sat_sub_u64(cur[1], o[1])) / 1024.0 / dt)
		}
		sample_set(s, n.ids[2], i64(cur[0] >> 20))
		sample_set(s, n.ids[3], i64(cur[1] >> 20))
		n.prev = cur
	}
}

@(private = "file")
win_sample_battery :: proc(w: ^Collector, s: ^Sample) {
	if !w.has_batt do return
	ps: Win_Power_Status
	if !win_GetSystemPowerStatus(&ps) do return
	if ps.BatteryLifePercent <= 100 do sample_set(s, w.batt_ids[0], i64(ps.BatteryLifePercent))
	if ps.ACLineStatus <= 1 do sample_set(s, w.batt_ids[1], i64(ps.ACLineStatus))
	if ps.BatteryLifeTime != max(u32) && ps.ACLineStatus == 0 {
		sample_set(s, w.batt_ids[2], i64(ps.BatteryLifeTime / 60))
	}
}

collector_sensor_list :: proc(w: ^Collector, out: ^Buf, s: ^Sample) {
	_ = w
	_ = out
	_ = s
}

collector_info :: proc(w: ^Collector, out: ^Buf) {
	buf_string(out, "os=windows\n")
	fs_info(&w.fs, out)
	buf_string(out, tprintf("cpu=%s\ncores=%d\nboot=%d\n", w.cpu_name, w.ncores, w.boot))
	addrs := win_ipv4_addrs()
	for n in w.nets {
		if !n.seen do continue
		buf_string(out, tprintf("if.%s=%s\n", n.name, n.kind))
		idx_s := tprintf("%d", n.index)
		for a in addrs {
			if a.idx_str == idx_s {
				buf_string(out, tprintf("addr.%s=%s\n", n.name, a.ip))
				break
			}
		}
	}
}
