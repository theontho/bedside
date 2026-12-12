#+build windows
// Windows process scanning via NtQuerySystemInformation(SystemProcessInformation).
// Modeled on src/win/procs.rs.
package vitals

import "core:strings"
import win "core:sys/windows"

foreign import win_procs_ntdll "system:ntdll.lib"
foreign import win_procs_kernel32 "system:kernel32.lib"
foreign import win_procs_advapi32 "system:advapi32.lib"

@(private = "file")
WIN_SYSTEM_PROCESS_INFORMATION :: 5
@(private = "file")
WIN_STATUS_INFO_LENGTH_MISMATCH :: i32(-1073741820) // 0xC0000004
@(private = "file")
WIN_PROCESS_QUERY_LIMITED_INFORMATION :: u32(0x1000)
@(private = "file")
WIN_TOKEN_QUERY :: u32(0x0008)
@(private = "file")
WIN_TOKEN_USER :: u32(1)

@(private = "file")
Win_Unicode_String :: struct {
	Length:        u16,
	MaximumLength: u16,
	Buffer:        [^]u16,
}

@(private = "file")
Win_System_Process_Information :: struct {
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

#assert(size_of(Win_System_Process_Information) == 256)

@(default_calling_convention = "stdcall")
foreign win_procs_ntdll {
	@(link_name = "NtQuerySystemInformation")
	win_procs_NtQuerySystemInformation :: proc(
		SystemInformationClass: u32,
		SystemInformation: rawptr,
		SystemInformationLength: u32,
		ReturnLength: ^u32,
	) -> i32 ---
}

@(default_calling_convention = "stdcall")
foreign win_procs_kernel32 {
	@(link_name = "OpenProcess")
	win_procs_OpenProcess :: proc(dwDesiredAccess: u32, bInheritHandle: win.BOOL, dwProcessId: u32) -> win.HANDLE ---
}

@(default_calling_convention = "stdcall")
foreign win_procs_advapi32 {
	@(link_name = "OpenProcessToken")
	win_procs_OpenProcessToken :: proc(ProcessHandle: win.HANDLE, DesiredAccess: u32, TokenHandle: ^win.HANDLE) -> win.BOOL ---
	@(link_name = "GetTokenInformation")
	win_procs_GetTokenInformation :: proc(
		TokenHandle: win.HANDLE,
		TokenInformationClass: u32,
		TokenInformation: rawptr,
		TokenInformationLength: u32,
		ReturnLength: ^u32,
	) -> win.BOOL ---
	@(link_name = "LookupAccountSidW")
	win_procs_LookupAccountSidW :: proc(
		lpSystemName: [^]u16,
		Sid: rawptr,
		Name: [^]u16,
		cchName: ^u32,
		ReferencedDomainName: [^]u16,
		cchReferencedDomainName: ^u32,
		peUse: ^u32,
	) -> win.BOOL ---
}

procs_init_os :: proc(s: ^Proc_Scanner, root: cstring) {
	_ = s
	_ = root
}

procs_scan_os :: proc(s: ^Proc_Scanner, dt: f64, cpu_w: Maybe(f64)) {
	_ = cpu_w
	if len(s.win_buf) == 0 {
		resize(&s.win_buf, 64 * 1024)
	}
	ok := false
	for _ in 0 ..< 5 {
		ret: u32
		st := win_procs_NtQuerySystemInformation(
			WIN_SYSTEM_PROCESS_INFORMATION,
			raw_data(s.win_buf),
			u32(len(s.win_buf) * 8),
			&ret,
		)
		if st == WIN_STATUS_INFO_LENGTH_MISMATCH {
			need := max(int(ret), len(s.win_buf) * 8) * 5 / 4
			resize(&s.win_buf, (need + 7) / 8)
			continue
		}
		ok = st == 0
		break
	}
	if !ok do return

	base := ([^]u8)(raw_data(s.win_buf))
	total := len(s.win_buf) * 8
	off := 0
	for {
		if off + size_of(Win_System_Process_Information) > total do break
		e := (^Win_System_Process_Information)(base[off:])
		pid := i32(e.UniqueProcessId)
		if pid > 0 {
			p := Proc_Info {
				pid = pid,
				mem = e.WorkingSetPrivateSize > 0 ? u64(e.WorkingSetPrivateSize) : 0,
			}
			if e.ImageName.Buffer != nil && e.ImageName.Length > 0 {
				wlen := int(e.ImageName.Length) / 2
				name := win.utf16_to_utf8(e.ImageName.Buffer[:wlen], context.temp_allocator) or_else ""
				proc_set_name(&p, name)
			} else {
				proc_set_name(&p, "System")
			}
			cpu_ns := u64(max(e.UserTime, 0) + max(e.KernelTime, 0)) * 100
			rd := u64(max(e.ReadTransferCount, 0))
			wr := u64(max(e.WriteTransferCount, 0))
			np := Proc_Prev {
				start   = u64(e.CreateTime),
				cpu     = cpu_ns,
				rd      = rd,
				wr      = wr,
				stat_fd = INVALID_FD,
				io_fd   = INVALID_FD,
			}
			if old, has_old := s.prev[pid]; has_old && old.start == np.start && dt > 0 {
				p.cpu = f32(f64(sat_sub_u64(cpu_ns, old.cpu)) / 1e9 / dt * 100)
				if r0, ok0 := old.rd.?; ok0 {
					p.rd = f64(sat_sub_u64(rd, r0)) / dt
				}
				if w0, ok1 := old.wr.?; ok1 {
					p.wr = f64(sat_sub_u64(wr, w0)) / dt
				}
			}
			s.next[pid] = np
			append(&s.list, p)
		}
		if e.NextEntryOffset == 0 do break
		off += int(e.NextEntryOffset)
	}
}

procs_after_scan_os :: proc(s: ^Proc_Scanner, now_ns: u64) {
	_ = s
	_ = now_ns
}

procs_want_net_os :: proc(s: ^Proc_Scanner, now_ns: u64) {
	_ = s
	_ = now_ns
}

@(private = "file")
win_proc_user :: proc(pid: i32) -> string {
	h := win_procs_OpenProcess(WIN_PROCESS_QUERY_LIMITED_INFORMATION, false, u32(pid))
	if h == nil || h == win.INVALID_HANDLE_VALUE do return ""
	defer win.CloseHandle(h)

	tok: win.HANDLE
	if !win_procs_OpenProcessToken(h, WIN_TOKEN_QUERY, &tok) do return ""
	defer win.CloseHandle(tok)

	buf: [64]u64
	got: u32
	if !win_procs_GetTokenInformation(tok, WIN_TOKEN_USER, &buf[0], size_of(buf), &got) do return ""
	sid := rawptr(uintptr(buf[0]))
	if sid == nil do return ""

	name: [128]u16
	dom: [128]u16
	nn: u32 = len(name)
	dn: u32 = len(dom)
	use: u32
	if !win_procs_LookupAccountSidW(nil, sid, &name[0], &nn, &dom[0], &dn, &use) do return ""
	return win.utf16_to_utf8(name[:nn], context.temp_allocator) or_else ""
}

procs_row_extra :: proc(s: ^Proc_Scanner, p: ^Proc_Info, want_args: bool, ab: []u8) -> (user: string, args: string) {
	_ = s
	_ = want_args
	_ = ab
	return win_proc_user(p.pid), ""
}

run_capture :: proc(argv: []string, out: ^[dynamic]u8, ms: u64) -> bool {
	_ = argv
	_ = out
	_ = ms
	return false
}
