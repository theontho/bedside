#+build windows
// Native Windows platform layer for sys.odin (Win32 API via core:sys/windows).
package vitals

import "core:c"
import "core:fmt"
import "core:math"
import "core:strings"
import win "core:sys/windows"

FD :: distinct uintptr
INVALID_FD :: FD(uintptr(win.INVALID_HANDLE_VALUE))
FD_STDIN :: FD(0)
FD_STDOUT :: FD(1)
FD_STDERR :: FD(2)

@(private = "file")
win_handle :: proc(fd: FD) -> win.HANDLE {
	if fd == FD_STDIN do return win.GetStdHandle(win.STD_INPUT_HANDLE)
	if fd == FD_STDOUT do return win.GetStdHandle(win.STD_OUTPUT_HANDLE)
	if fd == FD_STDERR do return win.GetStdHandle(win.STD_ERROR_HANDLE)
	return win.HANDLE(uintptr(fd))
}

fd_valid :: #force_inline proc(fd: FD) -> bool {
	return fd != INVALID_FD && fd != 0
}

win_err :: proc() -> Error {
	e := win.GetLastError()
	switch e {
	case win.ERROR_FILE_NOT_FOUND, win.ERROR_PATH_NOT_FOUND:
		return .Not_Found
	case win.ERROR_FILE_EXISTS, win.ERROR_ALREADY_EXISTS:
		return .Exists
	case win.ERROR_ACCESS_DENIED, win.ERROR_SHARING_VIOLATION, win.ERROR_LOCK_VIOLATION:
		return .Access
	}
	return .Sys
}

// Convert UTF-8 string to NUL-terminated UTF-16 slice in temp allocator.
win_wide :: proc(s: string) -> []u16 {
	u := win.utf8_to_utf16(s, context.temp_allocator)
	out := make([]u16, len(u) + 1, context.temp_allocator)
	copy(out, u)
	out[len(u)] = 0
	return out
}

win_wstr :: proc(s: string) -> [^]u16 {
	w := win.utf8_to_wstring(s, context.temp_allocator)
	return ([^]u16)(w)
}

win_from_wide :: proc(w: []u16, allocator := context.temp_allocator) -> string {
	n := 0
	for n < len(w) && w[n] != 0 do n += 1
	s, err := win.utf16_to_utf8(w[:n], allocator)
	if err != nil do return ""
	return s
}

open_read :: proc(path: string) -> (FD, Error) {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	h := win.CreateFileW(
		w,
		win.GENERIC_READ,
		win.FILE_SHARE_READ | win.FILE_SHARE_WRITE | win.FILE_SHARE_DELETE,
		nil,
		win.OPEN_EXISTING,
		win.FILE_ATTRIBUTE_NORMAL,
		nil,
	)
	if h == win.INVALID_HANDLE_VALUE {
		e := win_err()
		if e == .Access {
			attrs := win.GetFileAttributesW(w)
			if attrs != win.INVALID_FILE_ATTRIBUTES && (attrs & win.FILE_ATTRIBUTE_DIRECTORY) != 0 {
				return INVALID_FD, .Sys
			}
		}
		return INVALID_FD, e
	}
	return FD(uintptr(h)), .None
}

open_write_trunc :: proc(path: string) -> (FD, Error) {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	h := win.CreateFileW(
		w,
		win.GENERIC_WRITE,
		win.FILE_SHARE_READ | win.FILE_SHARE_WRITE | win.FILE_SHARE_DELETE,
		nil,
		win.CREATE_ALWAYS,
		win.FILE_ATTRIBUTE_NORMAL,
		nil,
	)
	if h == win.INVALID_HANDLE_VALUE do return INVALID_FD, win_err()
	return FD(uintptr(h)), .None
}

open_append :: proc(path: string, trunc: bool = false) -> (FD, Error) {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	disp: win.DWORD = trunc ? win.CREATE_ALWAYS : win.OPEN_ALWAYS
	h := win.CreateFileW(
		w,
		win.FILE_APPEND_DATA | win.GENERIC_WRITE,
		win.FILE_SHARE_READ | win.FILE_SHARE_WRITE | win.FILE_SHARE_DELETE,
		nil,
		disp,
		win.FILE_ATTRIBUTE_NORMAL,
		nil,
	)
	if h == win.INVALID_HANDLE_VALUE do return INVALID_FD, win_err()
	if !trunc {
		zero: win.LARGE_INTEGER = 0
		win.SetFilePointerEx(h, zero, nil, win.FILE_END)
	}
	return FD(uintptr(h)), .None
}

open_lock :: proc(path: string) -> (FD, Error) {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	h := win.CreateFileW(
		w,
		win.GENERIC_READ | win.GENERIC_WRITE,
		win.FILE_SHARE_READ | win.FILE_SHARE_WRITE | win.FILE_SHARE_DELETE,
		nil,
		win.OPEN_ALWAYS,
		win.FILE_ATTRIBUTE_NORMAL,
		nil,
	)
	if h == win.INVALID_HANDLE_VALUE do return INVALID_FD, win_err()
	ov: win.OVERLAPPED
	if !win.LockFileEx(h, win.LOCKFILE_EXCLUSIVE_LOCK | win.LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &ov) {
		win.CloseHandle(h)
		return INVALID_FD, .Exists
	}
	return FD(uintptr(h)), .None
}

fd_close :: proc(fd: FD) {
	if !fd_valid(fd) || fd == FD_STDOUT || fd == FD_STDERR do return
	win.CloseHandle(win.HANDLE(uintptr(fd)))
}

pread_once :: proc(fd: FD, buf: []u8) -> ([]u8, Error) {
	h := win_handle(fd)
	zero: win.LARGE_INTEGER = 0
	win.SetFilePointerEx(h, zero, nil, win.FILE_BEGIN)
	n: win.DWORD = 0
	if !win.ReadFile(h, raw_data(buf), win.DWORD(len(buf)), &n, nil) {
		return nil, win_err()
	}
	return buf[:n], .None
}

pread_all :: proc(fd: FD, buf: []u8) -> ([]u8, Error) {
	h := win_handle(fd)
	zero: win.LARGE_INTEGER = 0
	win.SetFilePointerEx(h, zero, nil, win.FILE_BEGIN)
	total := 0
	for total < len(buf) {
		n: win.DWORD = 0
		if !win.ReadFile(h, raw_data(buf[total:]), win.DWORD(len(buf) - total), &n, nil) {
			if win.GetLastError() == win.ERROR_BROKEN_PIPE do break
			return nil, win_err()
		}
		if n == 0 do break
		total += int(n)
	}
	return buf[:total], .None
}

write_all :: proc(fd: FD, data: []u8) -> Error {
	h := win_handle(fd)
	if h == nil || h == win.INVALID_HANDLE_VALUE do return .Sys
	off := 0
	for off < len(data) {
		rem := min(len(data) - off, int(max(win.DWORD)))
		n: win.DWORD = 0
		if !win.WriteFile(h, raw_data(data[off:]), win.DWORD(rem), &n, nil) {
			return win_err()
		}
		if n == 0 do return .Sys
		off += int(n)
	}
	return .None
}

read_file :: proc(path: string, max_sz: int, allocator := context.allocator) -> ([]u8, Error) {
	fd, err := open_read(path)
	if err != .None do return nil, err
	defer fd_close(fd)
	h := win_handle(fd)
	list := make([dynamic]u8, 0, 65536, allocator)
	for {
		if cap(list) - len(list) < 65536 do reserve(&list, len(list) + 65536 + cap(list))
		off := len(list)
		non_zero_resize(&list, cap(list))
		rem := len(list) - off
		n: win.DWORD = 0
		if !win.ReadFile(h, raw_data(list[off:]), win.DWORD(rem), &n, nil) {
			resize(&list, off)
			delete(list)
			return nil, win_err()
		}
		resize(&list, off + int(n))
		if n == 0 do break
		if len(list) > max_sz {
			delete(list)
			return nil, .Sys
		}
	}
	return list[:], .None
}

mkdirp :: proc(path: string) -> Error {
	if len(path) == 0 do return .None
	for i in 1 ..= len(path) {
		if i == len(path) || path[i] == '/' || path[i] == '\\' {
			sub := path[:i]
			// Skip drive root like "C:" or "C:/" or UNC prefix
			if len(sub) == 2 && sub[1] == ':' do continue
			if len(sub) == 3 && sub[1] == ':' && (sub[2] == '/' || sub[2] == '\\') do continue
			if sub == "\\" || sub == "\\\\" || sub == "/" do continue
			w := win.utf8_to_wstring(sub, context.temp_allocator)
			if !win.CreateDirectoryW(w, nil) {
				e := win.GetLastError()
				if e != win.ERROR_ALREADY_EXISTS {
					return win_err()
				}
			}
		}
	}
	return .None
}

fsync_full :: proc(fd: FD) -> Error {
	h := win_handle(fd)
	if !win.FlushFileBuffers(h) do return win_err()
	return .None
}

fsync_path :: proc(path: string) -> Error {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	h := win.CreateFileW(
		w,
		win.GENERIC_WRITE,
		win.FILE_SHARE_READ | win.FILE_SHARE_WRITE | win.FILE_SHARE_DELETE,
		nil,
		win.OPEN_EXISTING,
		win.FILE_ATTRIBUTE_NORMAL,
		nil,
	)
	if h == win.INVALID_HANDLE_VALUE do return win_err()
	defer win.CloseHandle(h)
	if !win.FlushFileBuffers(h) do return win_err()
	return .None
}

fsync_dir :: proc(dir: string) {
	// Windows does not support FlushFileBuffers on directory handles without admin privileges.
	_ = dir
}

write_atomic :: proc(dir: string, name: string, data: []u8) -> Error {
	tmp := tprintf("%s/.tmp-%s", dir, name)
	final := tprintf("%s/%s", dir, name)
	fd, err := open_write_trunc(tmp)
	if err != .None do return err
	werr := write_all(fd, data)
	if werr == .None do werr = fsync_full(fd)
	fd_close(fd)
	if werr != .None {
		unlink(tmp)
		return werr
	}
	if rerr := rename_file(tmp, final); rerr != .None {
		unlink(tmp)
		return rerr
	}
	return .None
}

unlink :: proc(path: string) -> bool {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	return bool(win.DeleteFileW(w))
}

rmdir :: proc(path: string) -> bool {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	return bool(win.RemoveDirectoryW(w))
}

rename_file :: proc(from, to: string) -> Error {
	wf := win.utf8_to_wstring(from, context.temp_allocator)
	wt := win.utf8_to_wstring(to, context.temp_allocator)
	if !win.MoveFileExW(wf, wt, win.MOVEFILE_REPLACE_EXISTING | win.MOVEFILE_WRITE_THROUGH) {
		return win_err()
	}
	return .None
}

exists :: proc(path: string) -> bool {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	attr := win.GetFileAttributesW(w)
	return attr != win.INVALID_FILE_ATTRIBUTES
}

file_size :: proc(path: string) -> (u64, bool) {
	fd, err := open_read(path)
	if err != .None do return 0, false
	defer fd_close(fd)
	sz: win.LARGE_INTEGER
	if !win.GetFileSizeEx(win_handle(fd), &sz) do return 0, false
	if sz < 0 do return 0, false
	return u64(sz), true
}

@(private = "file")
FILETIME_UNIX_EPOCH :: u64(116_444_736_000_000_000)

@(private = "file")
ft_to_u64 :: proc(ft: win.FILETIME) -> u64 {
	return (u64(ft.dwHighDateTime) << 32) | u64(ft.dwLowDateTime)
}

mtime_ns :: proc(path: string) -> (i64, bool) {
	w := win.utf8_to_wstring(path, context.temp_allocator)
	info: win.WIN32_FILE_ATTRIBUTE_DATA
	if !win.GetFileAttributesExW(w, win.GetFileExInfoStandard, &info) do return 0, false
	ticks := ft_to_u64(info.ftLastWriteTime)
	if ticks < FILETIME_UNIX_EPOCH do return 0, true
	return i64(ticks - FILETIME_UNIX_EPOCH) * 100, true
}

list_dir :: proc(path: string, allocator := context.allocator) -> ([]string, bool) {
	pattern := tprintf("%s\\*", path)
	w := win.utf8_to_wstring(pattern, context.temp_allocator)
	fd: win.WIN32_FIND_DATAW
	h := win.FindFirstFileW(w, &fd)
	if h == win.INVALID_HANDLE_VALUE {
		if win.GetLastError() == win.ERROR_FILE_NOT_FOUND {
			out := make([dynamic]string, allocator)
			return out[:], true
		}
		return nil, false
	}
	defer win.FindClose(h)
	out := make([dynamic]string, allocator)
	for {
		name := win_from_wide(fd.cFileName[:], context.temp_allocator)
		if name != "." && name != ".." && len(name) > 0 {
			append(&out, strings.clone(name, allocator))
		}
		if !win.FindNextFileW(h, &fd) do break
	}
	return out[:], true
}

now_ns :: proc() -> i64 {
	ft: win.FILETIME
	win.GetSystemTimeAsFileTime(&ft)
	ticks := ft_to_u64(ft)
	if ticks < FILETIME_UNIX_EPOCH do return 0
	return i64(ticks - FILETIME_UNIX_EPOCH) * 100
}

now :: proc() -> i64 {
	ft: win.FILETIME
	win.GetSystemTimeAsFileTime(&ft)
	ticks := ft_to_u64(ft)
	if ticks < FILETIME_UNIX_EPOCH do return 0
	return i64((ticks - FILETIME_UNIX_EPOCH) / 10_000_000)
}

@(private = "file")
qpc_freq: i64

mono_ns :: proc() -> u64 {
	if qpc_freq == 0 {
		f: win.LARGE_INTEGER
		win.QueryPerformanceFrequency(&f)
		qpc_freq = i64(f)
		if qpc_freq <= 0 do qpc_freq = 1
	}
	c: win.LARGE_INTEGER
	win.QueryPerformanceCounter(&c)
	// Avoid overflow: (c / freq) * 1e9 + (c % freq) * 1e9 / freq
	q := u64(c)
	f := u64(qpc_freq)
	return (q / f) * 1_000_000_000 + ((q % f) * 1_000_000_000) / f
}

getenv :: proc(name: string) -> (string, bool) {
	w := win.utf8_to_wstring(name, context.temp_allocator)
	n := win.GetEnvironmentVariableW(w, nil, 0)
	if n == 0 do return "", false
	buf := make([]u16, n, context.temp_allocator)
	got := win.GetEnvironmentVariableW(w, raw_data(buf), n)
	if got == 0 do return "", false
	return win_from_wide(buf[:got], context.temp_allocator), true
}

sleep_ms :: proc(ms: u64) {
	win.Sleep(win.DWORD(min(ms, u64(max(win.DWORD)))))
}

hostname :: proc(buf: []u8) -> string {
	wbuf: [256]u16
	sz: win.DWORD = len(wbuf)
	if !win_GetComputerNameExW(1, raw_data(wbuf[:]), &sz) { // ComputerNameDnsHostname = 1
		sz = len(wbuf)
		if !win_GetComputerNameW(raw_data(wbuf[:]), &sz) do return "localhost"
	}
	s := win_from_wide(wbuf[:sz], context.temp_allocator)
	if len(s) == 0 do return "localhost"
	if i := strings.index_byte(s, '.'); i >= 0 do s = s[:i]
	k := min(len(s), len(buf))
	copy(buf[:k], s[:k])
	return string(buf[:k])
}

roundf :: proc(x: f64) -> f64 {
	if math.is_nan(x) || math.is_inf(x) do return x
	if x >= 0 do return math.floor(x + 0.5)
	return math.ceil(x - 0.5)
}

foreign import win_sys_kernel32 "system:kernel32.lib"
@(default_calling_convention = "system")
foreign win_sys_kernel32 {
	@(link_name = "TzSpecificLocalTimeToSystemTime")
	win_TzSpecificLocalTimeToSystemTime :: proc(lpTimeZoneInformation: rawptr, lpLocalTime: ^win.SYSTEMTIME, lpUniversalTime: ^win.SYSTEMTIME) -> win.BOOL ---
	@(link_name = "GetComputerNameExW")
	win_GetComputerNameExW :: proc(NameType: u32, lpBuffer: [^]u16, nSize: ^win.DWORD) -> win.BOOL ---
	@(link_name = "GetComputerNameW")
	win_GetComputerNameW :: proc(lpBuffer: [^]u16, nSize: ^win.DWORD) -> win.BOOL ---
}

proc_exit :: proc(code: c.int) -> ! {
	win.ExitProcess(u32(code))
}

local_tm :: proc(t: i64) -> Local_TM {
	clamped := clamp(t, 0, 253_402_300_799 - 86400)
	ticks := u64(clamped) * 10_000_000 + FILETIME_UNIX_EPOCH
	ft := win.FILETIME {
		dwLowDateTime  = win.DWORD(ticks & 0xFFFF_FFFF),
		dwHighDateTime = win.DWORD(ticks >> 32),
	}
	utc_st, loc_st: win.SYSTEMTIME
	win.FileTimeToSystemTime(&ft, &utc_st)
	if !win.SystemTimeToTzSpecificLocalTime(nil, &utc_st, &loc_st) {
		loc_st = utc_st
	}
	return Local_TM {
		tm_sec  = c.int(loc_st.second),
		tm_min  = c.int(loc_st.minute),
		tm_hour = c.int(loc_st.hour),
		tm_mday = c.int(loc_st.day),
		tm_mon  = c.int(loc_st.month) - 1,
		tm_year = c.int(loc_st.year) - 1900,
	}
}

mktime_local :: proc(year, mon, mday, hour, min, sec: c.int) -> i64 {
	loc_st := win.SYSTEMTIME {
		year   = u16(clamp(year, 1970, 9999)),
		month  = u16(clamp(mon, 1, 12)),
		day    = u16(clamp(mday, 1, 31)),
		hour   = u16(clamp(hour, 0, 23)),
		minute = u16(clamp(min, 0, 59)),
		second = u16(clamp(sec, 0, 59)),
	}
	utc_st: win.SYSTEMTIME
	if !win_TzSpecificLocalTimeToSystemTime(nil, &loc_st, &utc_st) {
		utc_st = loc_st
	}
	ft: win.FILETIME
	if !win.SystemTimeToFileTime(&utc_st, &ft) do return 0
	ticks := ft_to_u64(ft)
	if ticks < FILETIME_UNIX_EPOCH do return 0
	return i64((ticks - FILETIME_UNIX_EPOCH) / 10_000_000)
}

process_cpu_us :: proc() -> i64 {
	ct, et, kt, ut: win.FILETIME
	if !win.GetProcessTimes(win.GetCurrentProcess(), &ct, &et, &kt, &ut) do return 0
	return i64((ft_to_u64(kt) + ft_to_u64(ut)) / 10)
}

get_pid :: proc() -> i32 {
	return i32(win.GetCurrentProcessId())
}

get_uid :: proc() -> u32 {
	return 0
}

ignore_sigpipe :: proc() {
	// No SIGPIPE on Windows.
}

is_tty :: proc(fd: FD) -> bool {
	h := win_handle(fd)
	if h == nil || h == win.INVALID_HANDLE_VALUE do return false
	mode: win.DWORD
	return bool(win.GetConsoleMode(h, &mode))
}

read_symlink :: proc(path: string, buf: []u8) -> (string, bool) {
	_ = path
	_ = buf
	return "", false
}

// IPv4 helpers on Windows (using GetAdaptersAddresses / iphlpapi).
// ipv4_of looks up by interface index string (e.g. "12") or friendly name.
ipv4_of :: proc(name: string, allocator := context.temp_allocator) -> (string, bool) {
	addrs := win_ipv4_addrs()
	for a in addrs {
		if a.idx_str == name || a.alias == name {
			return strings.clone(a.ip, allocator), true
		}
	}
	return "", false
}

is_local_addr :: proc(addr: string) -> bool {
	host := addr
	if i := strings.last_index_byte(addr, ':'); i >= 0 do host = addr[:i]
	if host == "localhost" || strings.has_prefix(host, "127.") do return true
	addrs := win_ipv4_addrs()
	for a in addrs {
		if a.ip == host do return true
	}
	return false
}

Win_IPv4_Entry :: struct {
	idx_str: string,
	alias:   string,
	ip:      string,
}

win_ipv4_addrs :: proc() -> []Win_IPv4_Entry {
	out := make([dynamic]Win_IPv4_Entry, context.temp_allocator)
	sz: win.ULONG = 16384
	buf := make([]u8, sz, context.temp_allocator)
	flags := win.GAA_Flags{.Skip_Anycast, .Skip_Multicast, .Skip_DNS_Server}
	rc := win.GetAdaptersAddresses(.IPv4, flags, nil, ([^]win.IP_Adapter_Addresses)(raw_data(buf)), &sz)
	if rc == 111 { // ERROR_BUFFER_OVERFLOW
		buf = make([]u8, sz, context.temp_allocator)
		rc = win.GetAdaptersAddresses(.IPv4, flags, nil, ([^]win.IP_Adapter_Addresses)(raw_data(buf)), &sz)
	}
	if rc != win.NO_ERROR do return out[:]
	for aa := (^win.IP_Adapter_Addresses)(raw_data(buf)); aa != nil; aa = aa.Next {
		idx_str := tprintf("%d", aa.Raw.Anonymous.IfIndex)
		alias := ""
		if aa.FriendlyName != nil {
			alias = win.wstring_to_utf8(aa.FriendlyName, allocator = context.temp_allocator) or_else ""
		}
		for ua := aa.FirstUnicastAddress; ua != nil; ua = ua.Next {
			sa := ua.Address.lpSockaddr
			if sa == nil || sa.sa_family != u16(win.AF_INET) do continue
			b := ([^]u8)(sa)
			ip := tprintf("%d.%d.%d.%d", b[4], b[5], b[6], b[7])
			append(&out, Win_IPv4_Entry{idx_str = idx_str, alias = alias, ip = ip})
		}
	}
	return out[:]
}

fd_pipe :: proc() -> (r, w: FD, ok: bool) {
	hr, hw: win.HANDLE
	if !win.CreatePipe(&hr, &hw, nil, 0) do return INVALID_FD, INVALID_FD, false
	return FD(uintptr(hr)), FD(uintptr(hw)), true
}

fd_read :: proc(fd: FD, buf: []u8) -> int {
	h := win_handle(fd)
	if h == nil || h == win.INVALID_HANDLE_VALUE do return -1
	got: win.DWORD
	if !win.ReadFile(h, raw_data(buf), win.DWORD(len(buf)), &got, nil) do return -1
	return int(got)
}
