// Thin libc wrappers and small helpers shared by every part of vitals.
package vitals

import "base:intrinsics"
import "base:runtime"
import "core:c"
import "core:fmt"
import "core:math"
import "core:slice"
import "core:strconv"
import "core:strings"
import "core:sys/posix"

IS_LINUX :: ODIN_OS == .Linux
IS_MACOS :: ODIN_OS == .Darwin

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

Error :: enum {
	None,
	Not_Found,
	Exists,
	Access,
	Sys,
	Name_Too_Long,
	Corrupt,
	Out_Of_Memory,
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

// Null-terminated copy of s in the temp allocator.
cz :: proc(s: string) -> cstring {
	return strings.clone_to_cstring(s, context.temp_allocator)
}

// fmt into the temp allocator.
tprintf :: fmt.tprintf

open_read :: proc(path: string) -> (posix.FD, Error) {
	fd := posix.open(cz(path), {.CLOEXEC})
	if fd < 0 do return -1, errno_err()
	return fd, .None
}

open_flags :: proc(path: string, flags: posix.O_Flags, mode: posix.mode_t = {}) -> (posix.FD, Error) {
	f := flags + {.CLOEXEC}
	fd := posix.open(cz(path), f, mode)
	if fd < 0 do return -1, errno_err()
	return fd, .None
}

fd_close :: proc(fd: posix.FD) {
	posix.close(fd)
}

// One pread from offset 0 into buf, for files the kernel generates whole on
// each read (/proc/<pid>/stat, io, status; hwmon attributes): a buffer
// larger than the content gets all of it, so this saves the extra pread that
// pread_all makes to see end of file.
pread_once :: proc(fd: posix.FD, buf: []u8) -> ([]u8, Error) {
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
pread_all :: proc(fd: posix.FD, buf: []u8) -> ([]u8, Error) {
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

write_all :: proc(fd: posix.FD, data: []u8) -> Error {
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

write_str :: proc(fd: posix.FD, s: string) {
	write_all(fd, transmute([]u8)s)
}

// Read a small file (sysfs attribute) into buf; returns trimmed content.
read_small :: proc(path: string, buf: []u8) -> (string, bool) {
	fd, err := open_read(path)
	if err != .None do return "", false
	defer fd_close(fd)
	s, e2 := pread_all(fd, buf)
	if e2 != .None do return "", false
	return strings.trim(string(s), " \t\r\n"), true
}

read_file :: proc(path: string, max: int, allocator := context.allocator) -> ([]u8, Error) {
	fd, err := open_read(path)
	if err != .None do return nil, err
	defer fd_close(fd)
	list := make([dynamic]u8, 0, 65536, allocator)
	for {
		// grow geometrically and without zeroing: a fixed 64 KiB step copied
		// the buffer once per step, quadratic in the file size (a 14 MB
		// import CSV used 1.6 GB)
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

// Make a file's data and metadata durable, like fsync. On macOS fsync() only
// hands the data to the drive, which may keep it in its write cache;
// F_FULLFSYNC also flushes that cache. It falls back to fsync() where the
// file system does not support it.
fsync_full :: proc(fd: posix.FD) -> posix.result {
	when IS_MACOS {
		if c_fcntl(c.int(fd), F_FULLFSYNC) == 0 do return .OK
	}
	return posix.fsync(fd)
}

fsync_dir :: proc(dir: string) {
	fd := posix.open(cz(dir), {.CLOEXEC, .DIRECTORY})
	if fd < 0 do return
	fsync_full(fd)
	posix.close(fd)
}

// Write data to dir/name atomically: temp file, fsync, rename, fsync dir.
write_atomic :: proc(dir: string, name: string, data: []u8) -> Error {
	tmp := tprintf("%s/.tmp-%s", dir, name)
	final := tprintf("%s/%s", dir, name)
	fd, err := open_flags(tmp, {.WRONLY, .CREAT, .TRUNC}, {.IRUSR, .IWUSR})
	if err != .None do return err
	werr := write_all(fd, data)
	if werr == .None && fsync_full(fd) != .OK do werr = errno_err()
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

unlink :: proc(path: string) {
	posix.unlink(cz(path))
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

// Directory entry names (skips . and ..), allocated in `allocator`.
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

free_strings :: proc(list: []string) {
	for s in list do delete(s)
	delete(list)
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

// First IPv4 address of interface `name` as dotted text.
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

// True when addr ("host:port" or "host") names this machine.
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

// Float to i64 that cannot trap: NaN is 0, out-of-range values saturate.
sat_i64 :: proc(v: f64) -> i64 {
	if math.is_nan(v) do return 0
	if v >= 9223372036854775808.0 do return max(i64)
	if v <= -9223372036854775808.0 do return min(i64)
	return i64(v)
}

// Times from disk or the network outside ±2^62 s cannot be real and would
// overflow slot arithmetic (start + i * interval); callers skip them.
SANE_TIME :: i64(1) << 62
sane_time :: #force_inline proc(t: i64) -> bool {
	return t > -SANE_TIME && t < SANE_TIME
}

// Saturating i64 arithmetic (Zig's +| -| *|). Odin wraps on overflow,
// which turns an extreme time from a client or a file into a wild index.
sat_add :: proc(a, b: i64) -> i64 {
	r, o := intrinsics.overflow_add(a, b)
	if o do return b > 0 ? max(i64) : min(i64)
	return r
}
sat_sub :: proc(a, b: i64) -> i64 {
	r, o := intrinsics.overflow_sub(a, b)
	if o do return b < 0 ? max(i64) : min(i64)
	return r
}
sat_mul :: proc(a, b: i64) -> i64 {
	r, o := intrinsics.overflow_mul(a, b)
	if o do return (a < 0) != (b < 0) ? min(i64) : max(i64)
	return r
}
// a - b, or false when it overflows.
checked_sub :: proc(a, b: i64) -> (i64, bool) {
	r, o := intrinsics.overflow_sub(a, b)
	return r, !o
}
sat_add_u64 :: proc(a, b: u64) -> u64 {
	r, o := intrinsics.overflow_add(a, b)
	return o ? max(u64) : r
}
sat_sub_u64 :: #force_inline proc(a, b: u64) -> u64 {
	return a > b ? a - b : 0
}

// The longest prefix of s of at most max bytes that does not end in the
// middle of a UTF-8 sequence.
utf8_prefix :: proc(s: string, max_len: int) -> string {
	if len(s) <= max_len do return s
	n := max_len
	for n > 0 && s[n] & 0xC0 == 0x80 do n -= 1
	return s[:n]
}

// `s` copied into `buf` as Zig's sys.fmtCut formats into a fixed buffer:
// text that does not fit is cut rather than dropped, to the longest prefix
// that ends on a UTF-8 boundary and leaves room for "…" (3 bytes), then "…".
// A buffer under 3 bytes keeps the cut prefix only.
fmt_cut :: proc(buf: []u8, s: string) -> string {
	if len(s) <= len(buf) {
		copy(buf, s)
		return string(buf[:len(s)])
	}
	ELL :: "\u2026"
	if len(buf) < len(ELL) {
		k := len(utf8_prefix(s, max(len(buf) - 1, 0)))
		copy(buf, s[:k])
		return string(buf[:k])
	}
	k := len(utf8_prefix(s, len(buf) - len(ELL)))
	copy(buf, s[:k])
	copy(buf[k:], ELL)
	return string(buf[:k + len(ELL)])
}

// Float to int clamped to [0, m] (NaN is 0).
clamp_usize :: proc(v: f64, m: int) -> int {
	if math.is_nan(v) || v <= 0 do return 0
	if v >= f64(m) do return m
	return int(v)
}

// round() half away from zero, like Zig's @round.
roundf :: proc(x: f64) -> f64 {
	return c_round(x)
}

// i64(round(x)) saturating.
round_i64 :: proc(x: f64) -> i64 {
	return sat_i64(c_round(x))
}

// Parse a base-10 integer with an optional sign (Zig std.fmt.parseInt style).
parse_int :: proc(s: string) -> (i64, bool) {
	if len(s) == 0 do return 0, false
	i := 0
	neg := false
	if s[0] == '-' || s[0] == '+' {
		neg = s[0] == '-'
		i = 1
	}
	if i >= len(s) do return 0, false
	v: u64 = 0
	for ; i < len(s); i += 1 {
		ch := s[i]
		if ch == '_' do continue
		if ch < '0' || ch > '9' do return 0, false
		nv := v * 10 + u64(ch - '0')
		if nv / 10 != v do return 0, false
		v = nv
	}
	if neg {
		if v > u64(max(i64)) + 1 do return 0, false
		return -i64(v), true
	}
	if v > u64(max(i64)) do return 0, false
	return i64(v), true
}

parse_uint :: proc(s: string) -> (u64, bool) {
	if len(s) == 0 do return 0, false
	v: u64 = 0
	for ch in transmute([]u8)s {
		if ch < '0' || ch > '9' do return 0, false
		nv := v * 10 + u64(ch - '0')
		if nv / 10 != v do return 0, false
		v = nv
	}
	return v, true
}

parse_float :: proc(s: string) -> (f64, bool) {
	if len(s) == 0 do return 0, false
	return strconv.parse_f64(s)
}

// ---------------------------------------------------------------- output

// Buffered writer for CLI output.
Out :: struct {
	fd:  posix.FD,
	buf: [dynamic]u8,
}

out_make :: proc(fd: posix.FD = 1) -> Out {
	return Out{fd = fd, buf = make([dynamic]u8, 0, 8192)}
}

out_write :: proc(o: ^Out, s: string) {
	append(&o.buf, s)
	if len(o.buf) > 65536 do out_flush(o)
}

out_printf :: proc(o: ^Out, format: string, args: ..any) {
	s := fmt.tprintf(format, ..args)
	out_write(o, s)
}

out_flush :: proc(o: ^Out) {
	write_all(o.fd, o.buf[:])
	clear(&o.buf)
}

out_destroy :: proc(o: ^Out) {
	out_flush(o)
	delete(o.buf)
}

eprintf :: proc(format: string, args: ..any) {
	s := fmt.tprintf(format, ..args)
	write_all(2, transmute([]u8)s)
}

// ---------------------------------------------------------------- floats (Zig-compatible)

// Shortest round-trip decimal digits of |v| and the position of the decimal
// point (value = 0.DIGITS × 10^dp). Returns false for NaN/Inf.
@(private = "file")
shortest_digits :: proc(v: f64, digits: ^[32]u8) -> (n: int, dp: int, ok: bool) {
	if math.is_nan(v) || math.is_inf(v) do return 0, 0, false
	// Fast path: an exact integer below 2^53 (most exported cells: counters,
	// bytes, MHz). Its neighbours are at most 1 apart, so its shortest
	// round-trip digits are its own decimal digits.
	if av := abs(v); av < 1 << 53 && av == math.trunc(av) {
		u := u64(av)
		if u == 0 {
			digits[0] = '0'
			return 1, 1, true
		}
		tmp: [20]u8
		k := len(tmp)
		for u > 0 {
			k -= 1
			tmp[k] = u8('0' + u % 10)
			u /= 10
		}
		dp = len(tmp) - k
		n = dp
		for n > 1 && tmp[k + n - 1] == '0' do n -= 1
		copy(digits[:], tmp[k:k + n])
		return n, dp, true
	}
	buf: [64]u8
	s := string(strconv.generic_ftoa(buf[:], abs(v), 'e', -1, 64, {}))
	// "d.ddde+XX" or "de+XX"
	e := strings.index_byte(s, 'e')
	if e < 0 do return 0, 0, false
	for ch in transmute([]u8)s[:e] {
		if ch >= '0' && ch <= '9' {
			digits[n] = ch
			n += 1
		}
	}
	exp, _ := parse_int(s[e + 1:])
	// strip trailing zeros
	for n > 1 && digits[n - 1] == '0' do n -= 1
	if n == 1 && digits[0] == '0' do return 1, 1, true
	return n, int(exp) + 1, true
}

// Append fmt_float(v, -1) (Zig's `{d}`) to buf without allocating anything else.
append_float :: proc(buf: ^[dynamic]u8, v: f64) {
	if math.is_nan(v) {
		append(buf, "nan")
		return
	}
	if math.is_inf(v) {
		append(buf, v > 0 ? "inf" : "-inf")
		return
	}
	digits: [32]u8
	n, dp, _ := shortest_digits(v, &digits)
	if math.sign_bit(v) do append(buf, '-')
	if dp <= 0 {
		append(buf, "0.")
		for _ in 0 ..< -dp do append(buf, '0')
		append(buf, string(digits[:n]))
	} else if dp >= n {
		append(buf, string(digits[:n]))
		for _ in 0 ..< dp - n do append(buf, '0')
	} else {
		append(buf, string(digits[:dp]))
		append(buf, '.')
		append(buf, string(digits[dp:n]))
	}
}

// Append the decimal digits of v, zero-padded to at least width digits.
append_int :: proc(buf: ^[dynamic]u8, v: i64, width := 1) {
	tmp: [24]u8
	k := len(tmp)
	u := v < 0 ? u64(-(v + 1)) + 1 : u64(v)
	for u > 0 || len(tmp) - k < width {
		k -= 1
		tmp[k] = u8('0' + u % 10)
		u /= 10
	}
	if v < 0 do append(buf, '-')
	append(buf, string(tmp[k:]))
}

// Format like Zig's `{d}` (prec < 0) or `{d:.N}`: shortest digits, then the
// precision is applied by rounding those digits half up.
fmt_float :: proc(v: f64, prec: int, allocator := context.temp_allocator) -> string {
	if math.is_nan(v) do return "nan"
	if math.is_inf(v) do return v > 0 ? "inf" : "-inf"
	b := strings.builder_make(allocator)
	if prec < 0 {
		append_float(&b.buf, v)
		return strings.to_string(b)
	}
	digits: [32]u8
	n, dp, _ := shortest_digits(v, &digits)
	if math.sign_bit(v) do strings.write_byte(&b, '-')
	// keep = number of significant digits that survive
	keep := dp + prec
	d := make([dynamic]u8, 0, 400, context.temp_allocator)
	if keep < 0 {
		// rounds to zero
		n = 0
		dp = 0
	} else {
		if keep < n {
			round_up := digits[keep] >= '5'
			n = keep
			if round_up {
				i := n - 1
				for i >= 0 {
					if digits[i] == '9' {
						digits[i] = '0'
						i -= 1
					} else {
						digits[i] += 1
						break
					}
				}
				if i < 0 {
					// carry out: 999 -> 1000
					for j := n; j > 0; j -= 1 do digits[j] = digits[j - 1]
					digits[0] = '1'
					n += 1
					dp += 1
				}
			}
		}
	}
	// integer part
	if dp <= 0 {
		append(&d, '0')
	} else {
		for i in 0 ..< dp do append(&d, i < n ? digits[i] : '0')
	}
	if prec > 0 {
		append(&d, '.')
		for k in 0 ..< prec {
			idx := dp + k
			append(&d, idx >= 0 && idx < n ? digits[idx] : '0')
		}
	}
	strings.write_string(&b, string(d[:]))
	return strings.to_string(b)
}

// Right-align s in width w.
lpad :: proc(s: string, w: int) -> string {
	n := strings.rune_count(s)
	if n >= w do return s
	return strings.concatenate({strings.repeat(" ", w - n, context.temp_allocator), s}, context.temp_allocator)
}

// Left-align s in width w.
rpad :: proc(s: string, w: int) -> string {
	n := strings.rune_count(s)
	if n >= w do return s
	return strings.concatenate({s, strings.repeat(" ", w - n, context.temp_allocator)}, context.temp_allocator)
}

// Parse a duration like 30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds.
parse_duration :: proc(s: string) -> (i64, bool) {
	if len(s) == 0 do return 0, false
	i := 0
	for i < len(s) && s[i] >= '0' && s[i] <= '9' do i += 1
	if i == 0 do return 0, false
	n, ok := parse_int(s[:i])
	if !ok do return 0, false
	unit := s[i:]
	mult: i64
	switch unit {
	case "", "s":
		mult = 1
	case "m", "min":
		mult = 60
	case "h":
		mult = 3600
	case "d":
		mult = 86400
	case "w":
		mult = 7 * 86400
	case "mo":
		mult = 30 * 86400
	case "y":
		mult = 365 * 86400
	case:
		return 0, false
	}
	r, o := intrinsics.overflow_mul(n, mult)
	if o do return 0, false
	return r, true
}

local_tm :: proc(t: i64) -> posix.tm {
	tm: posix.tm
	// years 0..9999 only: times can come from another host or from disk
	tt := posix.time_t(clamp(t, -62_167_219_200 + 86400, 253_402_300_799 - 86400))
	posix.localtime_r(&tt, &tm)
	return tm
}

// "2026-12-06 14:05" in local time.
fmt_local :: proc(t: i64) -> string {
	tm := local_tm(t)
	return tprintf("%04d-%02d-%02d %02d:%02d", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

// Parse an absolute time: epoch seconds, "YYYY-MM-DD", "YYYY-MM-DD[T ]HH:MM[:SS]" (local),
// or a duration ago.
parse_time :: proc(s: string, now_s: i64) -> (i64, bool) {
	if d, ok := parse_duration(s); ok {
		if strings.index_any(s, "smhdwy") < 0 && d > 1_000_000_000 do return d, true
		return now_s - d, true
	}
	if len(s) < 10 || s[4] != '-' || s[7] != '-' do return 0, false
	tm: posix.tm
	y, ok1 := parse_int(s[0:4])
	mo, ok2 := parse_int(s[5:7])
	dd, ok3 := parse_int(s[8:10])
	if !ok1 || !ok2 || !ok3 do return 0, false
	tm.tm_year = c.int(y - 1900)
	tm.tm_mon = c.int(mo - 1)
	tm.tm_mday = c.int(dd)
	tm.tm_isdst = -1
	if len(s) >= 16 && (s[10] == 'T' || s[10] == ' ') {
		h, okh := parse_int(s[11:13])
		mi, okm := parse_int(s[14:16])
		if !okh || !okm do return 0, false
		tm.tm_hour = c.int(h)
		tm.tm_min = c.int(mi)
		if len(s) >= 19 {
			sec, oks := parse_int(s[17:19])
			tm.tm_sec = oks ? c.int(sec) : 0
		}
	}
	return i64(posix.mktime(&tm)), true
}

human_bytes :: proc(n: f64) -> string {
	units := [?]string{"B", "KiB", "MiB", "GiB", "TiB"}
	v := n
	i := 0
	for abs(v) >= 1024 && i + 1 < len(units) {
		v /= 1024
		i += 1
	}
	if i == 0 do return tprintf("%s B", fmt_float(v, 0))
	return tprintf("%s %s", fmt_float(v, 1), units[i])
}

// mem.indexOf helpers
contains :: strings.contains
has_prefix :: strings.has_prefix
has_suffix :: strings.has_suffix

sort_i64 :: proc(a: []i64) {
	slice.sort(a)
}

_ :: runtime

posix_rename :: proc(from, to: cstring) -> bool {
	return posix.rename(from, to) == 0
}
