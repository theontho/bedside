// Cross-platform helpers shared by every part of vitals.
// OS-specific implementations live in sys_unix.odin and sys_windows.odin.
package vitals

import "base:intrinsics"
import "base:runtime"
import "core:c"
import "core:fmt"
import "core:math"
import "core:slice"
import "core:strconv"
import "core:strings"

IS_LINUX :: ODIN_OS == .Linux
IS_MACOS :: ODIN_OS == .Darwin
IS_WINDOWS :: ODIN_OS == .Windows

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

Local_TM :: struct {
	tm_sec:  c.int,
	tm_min:  c.int,
	tm_hour: c.int,
	tm_mday: c.int,
	tm_mon:  c.int,
	tm_year: c.int,
}

// Null-terminated copy of s in the temp allocator.
cz :: proc(s: string) -> cstring {
	return strings.clone_to_cstring(s, context.temp_allocator)
}

// fmt into the temp allocator.
tprintf :: fmt.tprintf

write_str :: proc(fd: FD, s: string) {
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

free_strings :: proc(list: []string) {
	for s in list do delete(s)
	delete(list)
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

// i64(round(x)) saturating.
round_i64 :: proc(x: f64) -> i64 {
	return sat_i64(roundf(x))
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
	fd:  FD,
	buf: [dynamic]u8,
}

out_make :: proc(fd: FD = FD_STDOUT) -> Out {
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
	write_all(FD_STDERR, transmute([]u8)s)
}

// ---------------------------------------------------------------- floats (Zig-compatible)

@(private = "file")
shortest_digits :: proc(v: f64, digits: ^[32]u8) -> (n: int, dp: int, ok: bool) {
	if math.is_nan(v) || math.is_inf(v) do return 0, 0, false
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
	e := strings.index_byte(s, 'e')
	if e < 0 do return 0, 0, false
	for ch in transmute([]u8)s[:e] {
		if ch >= '0' && ch <= '9' {
			digits[n] = ch
			n += 1
		}
	}
	exp, _ := parse_int(s[e + 1:])
	for n > 1 && digits[n - 1] == '0' do n -= 1
	if n == 1 && digits[0] == '0' do return 1, 1, true
	return n, int(exp) + 1, true
}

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
	keep := dp + prec
	d := make([dynamic]u8, 0, 400, context.temp_allocator)
	if keep < 0 {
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
					for j := n; j > 0; j -= 1 do digits[j] = digits[j - 1]
					digits[0] = '1'
					n += 1
					dp += 1
				}
			}
		}
	}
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

lpad :: proc(s: string, w: int) -> string {
	n := strings.rune_count(s)
	if n >= w do return s
	return strings.concatenate({strings.repeat(" ", w - n, context.temp_allocator), s}, context.temp_allocator)
}

rpad :: proc(s: string, w: int) -> string {
	n := strings.rune_count(s)
	if n >= w do return s
	return strings.concatenate({s, strings.repeat(" ", w - n, context.temp_allocator)}, context.temp_allocator)
}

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
	y, ok1 := parse_int(s[0:4])
	mo, ok2 := parse_int(s[5:7])
	dd, ok3 := parse_int(s[8:10])
	if !ok1 || !ok2 || !ok3 do return 0, false
	h, mi, sec: i64 = 0, 0, 0
	if len(s) >= 16 && (s[10] == 'T' || s[10] == ' ') {
		okh, okm: bool
		h, okh = parse_int(s[11:13])
		mi, okm = parse_int(s[14:16])
		if !okh || !okm do return 0, false
		if len(s) >= 19 {
			if sc, oks := parse_int(s[17:19]); oks do sec = sc
		}
	}
	return mktime_local(c.int(y), c.int(mo), c.int(dd), c.int(h), c.int(mi), c.int(sec)), true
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

contains :: strings.contains
has_prefix :: strings.has_prefix
has_suffix :: strings.has_suffix

sort_i64 :: proc(a: []i64) {
	slice.sort(a)
}

_ :: runtime
