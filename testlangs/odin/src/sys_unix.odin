#+build linux, darwin
// Unix (Linux/macOS) platform layer for sys.odin.
package vitals

import "core:c"
import "core:fmt"
import "core:strings"
import "core:sys/posix"

FD :: posix.FD
INVALID_FD :: FD(-1)
FD_STDIN :: FD(0)
FD_STDOUT :: FD(1)
FD_STDERR :: FD(2)

when IS_LINUX {
	foreign import libc "system:c"
} else {
	foreign import libc "system:System.framework"
}

Ifaddrs :: struct {
	next:    ^Ifaddrs,
	name:    cstring,
	flags:   c.uint,
	addr:    ^[16]u8,
	netmask: rawptr,
	ifu:     rawptr,
	data:    rawptr,
}

@(default_calling_convention = "c")
foreign libc {
	@(link_name = "flock") c_flock :: proc(fd: c.int, op: c.int) -> c.int ---
	@(link_name = "getifaddrs") c_getifaddrs :: proc(out: ^^Ifaddrs) -> c.int ---
	@(link_name = "freeifaddrs") c_freeifaddrs :: proc(p: ^Ifaddrs) ---
	@(link_name = "round") c_round :: proc(x: f64) -> f64 ---
	@(link_name = "fcntl") c_fcntl :: proc(fd: c.int, cmd: c.int, #c_vararg args: ..any) -> c.int ---
}

errno_err :: proc() -> Error {
	#partial switch posix.errno() {
	case .ENOENT:
		return .Not_Found
	case .EEXIST:
		return .Exists
	case .EACCES, .EPERM:
		return .Access
	}
	return .Sys
}

fd_valid :: #force_inline proc(fd: FD) -> bool {
	return fd >= 0
}

open_read :: proc(path: string) -> (FD, Error) {
	fd := posix.open(cz(path), {.CLOEXEC})
	if fd < 0 do return INVALID_FD, errno_err()
	return fd, .None
}

open_flags :: proc(path: string, flags: posix.O_Flags, mode: posix.mode_t = {}) -> (FD, Error) {
	f := flags + {.CLOEXEC}
	fd := posix.open(cz(path), f, mode)
	if fd < 0 do return INVALID_FD, errno_err()
	return fd, .None
}

open_write_trunc :: proc(path: string) -> (FD, Error) {
	return open_flags(path, {.WRONLY, .CREAT, .TRUNC}, {.IRUSR, .IWUSR})
}

open_append :: proc(path: string, trunc: bool = false) -> (FD, Error) {
	fl: posix.O_Flags = {.WRONLY, .CREAT, .APPEND}
	if trunc do fl += {.TRUNC}
	return open_flags(path, fl, {.IRUSR, .IWUSR})
}

// Open and acquire an exclusive non-blocking lock on path.
// Returns .Exists if another process already holds the lock.
open_lock :: proc(path: string) -> (FD, Error) {
	fd, err := open_flags(path, {.RDWR, .CREAT}, {.IRUSR, .IWUSR})
	if err != .None do return INVALID_FD, err
	LOCK_EX :: 2
	LOCK_NB :: 4
	if c_flock(c.int(fd), LOCK_EX | LOCK_NB) != 0 {
		posix.close(fd)
		return INVALID_FD, .Exists
	}
	return fd, .None
}

fd_close :: proc(fd: FD) {
	if fd >= 0 do posix.close(fd)
}

// One pread from offset 0 into buf, for files the kernel generates whole on
// each read (/proc/<pid>/stat, io, status; hwmon attributes).
pread_once :: proc(fd: FD, buf: []u8) -> ([]u8, Error) {
	for {
		r := posix.pread(fd, raw_data(buf), c.size_t(len(buf)), 0)
		if r < 0 {
			if posix.errno() == .EINTR do continue
			return nil, errno_err()
		}
		return buf[:r], .None
	}
}

// pread from offset 0 into buf; /proc and sysfs regenerate content on each read.
pread_all :: proc(fd: FD, buf: []u8) -> ([]u8, Error) {
	n := 0
	for n < len(buf) {
		rem := len(buf) - n
		r := posix.pread(fd, raw_data(buf[n:]), c.size_t(rem), posix.off_t(n))
		if r < 0 {
			if posix.errno() == .EINTR do continue
			return nil, errno_err()
		}
		if r == 0 do break
		n += int(r)
	}
	return buf[:n], .None
}

write_all :: proc(fd: FD, data: []u8) -> Error {
	off := 0
	for off < len(data) {
		rem := len(data) - off
		r := posix.write(fd, raw_data(data[off:]), c.size_t(rem))
		if r < 0 {
			if posix.errno() == .EINTR do continue
			return errno_err()
		}
		off += int(r)
	}
	return .None
}

read_file :: proc(path: string, max: int, allocator := context.allocator) -> ([]u8, Error) {
	fd, err := open_read(path)
	if err != .None do return nil, err
	defer fd_close(fd)
	list := make([dynamic]u8, 0, 65536, allocator)
	for {
		if cap(list) - len(list) < 65536 do reserve(&list, len(list) + 65536 + cap(list))
		off := len(list)
		non_zero_resize(&list, cap(list))
		rem := len(list) - off
		r := posix.read(fd, raw_data(list[off:]), c.size_t(rem))
		if r < 0 {
			resize(&list, off)
			if posix.errno() == .EINTR do continue
			delete(list)
			return nil, errno_err()
		}
		resize(&list, off + int(r))
		if r == 0 do break
		if len(list) > max {
			delete(list)
			return nil, .Sys
		}
	}
	return list[:], .None
}

mkdirp :: proc(path: string) -> Error {
	for i in 1 ..= len(path) {
		if i == len(path) || path[i] == '/' {
			if posix.mkdir(cz(path[:i]), {.IRUSR, .IWUSR, .IXUSR}) != .OK {
				if posix.errno() != .EEXIST do return errno_err()
			}
		}
	}
	return .None
}

F_FULLFSYNC :: 51 // macOS <sys/fcntl.h>

fsync_full :: proc(fd: FD) -> Error {
	when IS_MACOS {
		if c_fcntl(c.int(fd), F_FULLFSYNC) == 0 do return .None
	}
	return posix.fsync(fd) == .OK ? .None : errno_err()
}

fsync_path :: proc(path: string) -> Error {
	fd, err := open_flags(path, {})
	if err != .None do return err
	defer posix.close(fd)
	return fsync_full(fd)
}

fsync_dir :: proc(dir: string) {
	fd := posix.open(cz(dir), {.CLOEXEC, .DIRECTORY})
	if fd < 0 do return
	fsync_full(fd)
	posix.close(fd)
}

write_atomic :: proc(dir: string, name: string, data: []u8) -> Error {
	tmp := tprintf("%s/.tmp-%s", dir, name)
	final := tprintf("%s/%s", dir, name)
	fd, err := open_write_trunc(tmp)
	if err != .None do return err
	werr := write_all(fd, data)
	if werr == .None do werr = fsync_full(fd)
	posix.close(fd)
	if werr != .None {
		posix.unlink(cz(tmp))
		return werr
	}
	if posix.rename(cz(tmp), cz(final)) != 0 {
		e := errno_err()
		posix.unlink(cz(tmp))
		return e
	}
	fsync_dir(dir)
	return .None
}

unlink :: proc(path: string) -> bool {
	return posix.unlink(cz(path)) == .OK
}

rmdir :: proc(path: string) -> bool {
	return posix.rmdir(cz(path)) == .OK
}

rename_file :: proc(from, to: string) -> Error {
	if posix.rename(cz(from), cz(to)) != 0 do return errno_err()
	return .None
}

exists :: proc(path: string) -> bool {
	return posix.access(cz(path)) == .OK
}

file_size :: proc(path: string) -> (u64, bool) {
	fd, err := open_read(path)
	if err != .None do return 0, false
	defer fd_close(fd)
	end := posix.lseek(fd, 0, .END)
	if end < 0 do return 0, false
	return u64(end), true
}

mtime_ns :: proc(path: string) -> (i64, bool) {
	st: posix.stat_t
	if posix.stat(cz(path), &st) != .OK do return 0, false
	return i64(st.st_mtim.tv_sec) * 1_000_000_000 + i64(st.st_mtim.tv_nsec), true
}

list_dir :: proc(path: string, allocator := context.allocator) -> ([]string, bool) {
	d := posix.opendir(cz(path))
	if d == nil do return nil, false
	defer posix.closedir(d)
	out := make([dynamic]string, allocator)
	for {
		ent := posix.readdir(d)
		if ent == nil do break
		name := string(cstring(raw_data(ent.d_name[:])))
		if name == "." || name == ".." do continue
		append(&out, strings.clone(name, allocator))
	}
	return out[:], true
}

now_ns :: proc() -> i64 {
	ts: posix.timespec
	posix.clock_gettime(.REALTIME, &ts)
	return i64(ts.tv_sec) * 1_000_000_000 + i64(ts.tv_nsec)
}

now :: proc() -> i64 {
	ts: posix.timespec
	posix.clock_gettime(.REALTIME, &ts)
	return i64(ts.tv_sec)
}

mono_ns :: proc() -> u64 {
	ts: posix.timespec
	posix.clock_gettime(.MONOTONIC, &ts)
	return u64(ts.tv_sec) * 1_000_000_000 + u64(ts.tv_nsec)
}

getenv :: proc(name: string) -> (string, bool) {
	v := posix.getenv(cz(name))
	if v == nil do return "", false
	return string(v), true
}

sleep_ms :: proc(ms: u64) {
	ts := posix.timespec {
		tv_sec  = posix.time_t(ms / 1000),
		tv_nsec = c.long((ms % 1000) * 1_000_000),
	}
	for posix.nanosleep(&ts, &ts) != .OK {}
}

hostname :: proc(buf: []u8) -> string {
	if posix.gethostname(raw_data(buf), c.size_t(len(buf))) != .OK do return "localhost"
	s := string(cstring(raw_data(buf)))
	if i := strings.index_byte(s, '.'); i >= 0 do return s[:i]
	return s
}

ipv4_of :: proc(name: string, allocator := context.temp_allocator) -> (string, bool) {
	head: ^Ifaddrs
	if c_getifaddrs(&head) != 0 do return "", false
	defer c_freeifaddrs(head)
	for it := head; it != nil; it = it.next {
		if string(it.name) != name do continue
		a := it.addr
		if a == nil do continue
		fam := IS_MACOS ? a[1] : a[0]
		if fam != 2 do continue
		return fmt.aprintf("%d.%d.%d.%d", a[4], a[5], a[6], a[7], allocator = allocator), true
	}
	return "", false
}

is_local_addr :: proc(addr: string) -> bool {
	host := addr
	if i := strings.last_index_byte(addr, ':'); i >= 0 do host = addr[:i]
	if host == "localhost" || strings.has_prefix(host, "127.") do return true
	head: ^Ifaddrs
	if c_getifaddrs(&head) != 0 do return false
	defer c_freeifaddrs(head)
	for it := head; it != nil; it = it.next {
		a := it.addr
		if a == nil do continue
		fam := IS_MACOS ? a[1] : a[0]
		if fam != 2 do continue
		if tprintf("%d.%d.%d.%d", a[4], a[5], a[6], a[7]) == host do return true
	}
	return false
}

roundf :: proc(x: f64) -> f64 {
	return c_round(x)
}

local_tm :: proc(t: i64) -> Local_TM {
	tm: posix.tm
	tt := posix.time_t(clamp(t, -62_167_219_200 + 86400, 253_402_300_799 - 86400))
	posix.localtime_r(&tt, &tm)
	return Local_TM {
		tm_sec  = tm.tm_sec,
		tm_min  = tm.tm_min,
		tm_hour = tm.tm_hour,
		tm_mday = tm.tm_mday,
		tm_mon  = tm.tm_mon,
		tm_year = tm.tm_year,
	}
}

mktime_local :: proc(year, mon, mday, hour, min, sec: c.int) -> i64 {
	tm: posix.tm
	tm.tm_year = year - 1900
	tm.tm_mon = mon - 1
	tm.tm_mday = mday
	tm.tm_hour = hour
	tm.tm_min = min
	tm.tm_sec = sec
	tm.tm_isdst = -1
	return i64(posix.mktime(&tm))
}

process_cpu_us :: proc() -> i64 {
	ru: posix.rusage
	posix.getrusage(.SELF, &ru)
	return (i64(ru.ru_utime.tv_sec) + i64(ru.ru_stime.tv_sec)) * 1_000_000 + i64(ru.ru_utime.tv_usec) + i64(ru.ru_stime.tv_usec)
}

get_pid :: proc() -> i32 {
	return i32(posix.getpid())
}

get_uid :: proc() -> u32 {
	return u32(posix.getuid())
}

ignore_sigpipe :: proc() {
	posix.signal(.SIGPIPE, auto_cast posix.SIG_IGN)
}

is_tty :: proc(fd: FD) -> bool {
	return bool(posix.isatty(fd))
}

read_symlink :: proc(path: string, buf: []u8) -> (string, bool) {
	n := posix.readlink(cz(path), raw_data(buf), c.size_t(len(buf)))
	if n <= 0 do return "", false
	return string(buf[:n]), true
}

fd_pipe :: proc() -> (r, w: FD, ok: bool) {
	p: [2]posix.FD
	if posix.pipe(&p) != .OK do return INVALID_FD, INVALID_FD, false
	return FD(p[0]), FD(p[1]), true
}

fd_read :: proc(fd: FD, buf: []u8) -> int {
	n := posix.read(fd, raw_data(buf), len(buf))
	return int(n)
}

proc_exit :: proc(code: c.int) -> ! {
	posix.exit(code)
}
