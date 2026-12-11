// Per-process statistics for the process panel (live only, never stored).
// A port of procs.zig.
//
// The daemon scans processes only while a client asks for them (a `p`
// request in the last 10 s); otherwise this costs nothing. A scan reads, per
// process, CPU time, memory, disk bytes and (macOS) energy; rates are deltas
// against the previous scan. Names, users and command lines are looked up
// only for the rows sent. See docs/PROTOCOL.md (`p` / `P`) for the format.
//
// What each OS gives without root:
// - Linux: /proc/<pid>/stat for every process (CPU, RSS); /proc/<pid>/io
//   (disk) only for processes of the daemon's user; no per-process network;
//   energy is an estimate: CPU package power split by CPU time share ("est").
// - macOS: proc_pid_rusage for processes of the daemon's user only (others
//   are counted as unreadable): CPU time, phys_footprint, disk bytes and
//   ri_energy_nj (measured energy). Network per process comes from
//   /usr/bin/nettop, run once per refresh while a client sorts by network.
package vitals

import "core:c"
import "core:math"
import "core:slice"
import "core:strings"
import "core:sys/posix"

Proc_Key :: enum u8 {
	Cpu    = 0,
	Mem    = 1,
	Disk   = 2,
	Net    = 3,
	Energy = 4,
}
PROC_KEY_NAMES := [5]string{"cpu", "mem", "disk", "net", "energy"}

proc_key_name :: proc(k: Proc_Key) -> string {
	i := int(k)
	return i < len(PROC_KEY_NAMES) ? PROC_KEY_NAMES[i] : "cpu"
}

proc_key_from_name :: proc(s: string) -> (Proc_Key, bool) {
	for n, i in PROC_KEY_NAMES do if n == s do return Proc_Key(i), true
	return .Cpu, false
}

// One process in a scan. Rates are nil when unknown (first scan, or not
// readable for this process).
Proc_Info :: struct {
	pid:      i32,
	cpu:      Maybe(f32), // % of one core
	mem:      Maybe(u64), // bytes (Linux RSS, macOS phys_footprint)
	rd, wr:   Maybe(f64), // disk bytes/s
	rx, tx:   Maybe(f64), // network bytes/s
	watts:    Maybe(f32),
	name:     [32]u8,
	name_len: u8,
}

proc_name_str :: proc(p: ^Proc_Info) -> string {
	return string(p.name[:p.name_len])
}

proc_set_name :: proc(p: ^Proc_Info, s: string) {
	v := utf8_prefix(s, len(p.name))
	copy(p.name[:], v)
	p.name_len = u8(len(v))
}

@(private = "file")
opt_sum :: proc(a, b: Maybe(f64)) -> f64 {
	if a == nil && b == nil do return -1
	x, _ := a.?
	y, _ := b.?
	return x + y
}

// The value a sort key ranks by (higher first); -1 when unknown.
proc_rank :: proc(p: ^Proc_Info, k: Proc_Key) -> f64 {
	switch k {
	case .Mem:
		if m, ok := p.mem.?; ok do return f64(m)
		return -1
	case .Disk:
		return opt_sum(p.rd, p.wr)
	case .Net:
		return opt_sum(p.rx, p.tx)
	case .Energy:
		if w, ok := p.watts.?; ok do return f64(w)
		return -1
	case .Cpu:
	}
	if x, ok := p.cpu.?; ok do return f64(x)
	return -1
}

// Indices of the n highest-ranked processes for k (ties: lower pid).
procs_top_n :: proc(list: []Proc_Info, k: Proc_Key, n: int, allocator := context.temp_allocator) -> []u32 {
	idx := make([]u32, len(list), allocator)
	for &x, i in idx do x = u32(i)
	Ctx :: struct {
		l: []Proc_Info,
		k: Proc_Key,
	}
	cx := Ctx{list, k}
	context.user_ptr = &cx
	slice.sort_by(idx, proc(a, b: u32) -> bool {
		cx := (^Ctx)(context.user_ptr)
		ra := proc_rank(&cx.l[a], cx.k)
		rb := proc_rank(&cx.l[b], cx.k)
		if ra != rb do return ra > rb
		return cx.l[a].pid < cx.l[b].pid
	})
	return idx[:min(n, len(idx))]
}

// ---------------------------------------------------------------- Linux parsers

Stat_Fields :: struct {
	comm:      string,
	state:     u8,
	ppid:      i32,
	ticks:     u64, // utime + stime
	threads:   u32,
	start:     u64, // starttime, clock ticks after boot
	rss_pages: u64,
}

@(private = "file")
pu64 :: proc(s: string) -> u64 {
	v, ok := parse_uint(s)
	return ok ? v : 0
}

// Parse /proc/<pid>/stat. The command name may hold spaces and parentheses,
// so the fields start after the last ')'.
parse_proc_stat :: proc(text: string) -> (st: Stat_Fields, ok: bool) {
	open := strings.index_byte(text, '(')
	close := strings.last_index_byte(text, ')')
	if open < 0 || close < 0 || close < open || close + 2 > len(text) do return
	f: [22]string
	n := 0
	rest := text[close + 1:]
	for n < len(f) {
		for len(rest) > 0 && (rest[0] == ' ' || rest[0] == '\n') do rest = rest[1:]
		if len(rest) == 0 do break
		e := 0
		for e < len(rest) && rest[e] != ' ' && rest[e] != '\n' do e += 1
		f[n] = rest[:e]
		rest = rest[e:]
		n += 1
	}
	if n < 22 do return
	pp, okp := parse_int(f[1])
	return Stat_Fields {
			comm = text[open + 1:close],
			state = len(f[0]) > 0 ? f[0][0] : '?',
			ppid = okp && pp >= i64(min(i32)) && pp <= i64(max(i32)) ? i32(pp) : 0,
			ticks = sat_add_u64(pu64(f[11]), pu64(f[12])),
			threads = u32(min(pu64(f[17]), u64(max(u32)))),
			start = pu64(f[19]),
			rss_pages = pu64(f[21]),
		},
		true
}

// read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache).
parse_proc_io :: proc(text: string) -> (out: [2]u64, ok: bool) {
	have: [2]bool
	it := text
	keys := [2]string{"read_bytes:", "write_bytes:"}
	for line in strings.split_iterator(&it, "\n") {
		for k, i in keys {
			if strings.has_prefix(line, k) {
				v, okv := parse_uint(strings.trim(line[len(k):], " \t"))
				out[i] = v
				have[i] = okv
			}
		}
	}
	return out, have[0] && have[1]
}

// Real uid from /proc/<pid>/status ("Uid:\treal\teffective...").
parse_status_uid :: proc(text: string) -> (u32, bool) {
	it := text
	for line in strings.split_iterator(&it, "\n") {
		if !strings.has_prefix(line, "Uid:") do continue
		rest := strings.trim_left(line[4:], " \t")
		e := 0
		for e < len(rest) && rest[e] != ' ' && rest[e] != '\t' do e += 1
		v, ok := parse_uint(rest[:e])
		if !ok || v > u64(max(u32)) do return 0, false
		return u32(v), true
	}
	return 0, false
}

// /proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls
// replaced, into buf.
proc_cmdline :: proc(raw: []u8, buf: []u8) -> string {
	s := raw
	for len(s) > 0 && s[len(s) - 1] == 0 do s = s[:len(s) - 1]
	n := min(len(s), len(buf))
	for ch, i in s[:n] do buf[i] = ch < 0x20 || ch == 0x7f ? ' ' : ch
	return utf8_prefix(string(buf[:n]), n)
}

// macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
// Returns the arguments joined by spaces.
proc_args2 :: proc(raw: []u8, buf: []u8) -> string {
	if len(raw) < 4 do return ""
	argc := i32(get_u32(raw[0:4]))
	i := 4
	for i < len(raw) && raw[i] != 0 do i += 1 // exec path
	for i < len(raw) && raw[i] == 0 do i += 1 // padding
	o := 0
	for k: i32 = 0; k < argc && i < len(raw) && o < len(buf); k += 1 {
		if k > 0 {
			buf[o] = ' '
			o += 1
		}
		for i < len(raw) && raw[i] != 0 && o < len(buf) {
			ch := raw[i]
			buf[o] = ch < 0x20 || ch == 0x7f ? ' ' : ch
			o += 1
			i += 1
		}
		i += 1
	}
	return utf8_prefix(string(buf[:o]), o)
}

// One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,".
parse_nettop_line :: proc(line: string) -> (pid: i32, rx: u64, tx: u64, ok: bool) {
	it := line
	who := strings.split_iterator(&it, ",") or_return
	dot := strings.last_index_byte(who, '.')
	if dot < 0 do return
	p, okp := parse_int(who[dot + 1:])
	if !okp || p < i64(min(i32)) || p > i64(max(i32)) do return
	a := strings.split_iterator(&it, ",") or_return
	b := strings.split_iterator(&it, ",") or_return
	rx = parse_uint(a) or_return
	tx = parse_uint(b) or_return
	return i32(p), rx, tx, true
}

// ---------------------------------------------------------------- wire format

Procs_Opts :: struct {
	key:  Proc_Key,
	n:    int,
	// send command lines (the Unix socket); TCP clients get names only by default
	args: bool,
}

// Header fields of a P answer.
Procs_Header :: struct {
	sort:       Proc_Key,
	keys:       [5]bool,
	energy_est: bool,
	procs:      int,
	unreadable: int,
	window:     f64,
	// seconds between the daemon's scans (0: not sent, an older daemon)
	interval:   f64,
}

Proc_Row :: struct {
	pid:    i32,
	user:   string,
	cpu:    Maybe(f64),
	mem:    Maybe(f64),
	rd, wr: Maybe(f64),
	rx, tx: Maybe(f64),
	watts:  Maybe(f64),
	name:   string,
	args:   string,
}

proc_row_rank :: proc(r: ^Proc_Row, k: Proc_Key) -> f64 {
	switch k {
	case .Mem:
		if m, ok := r.mem.?; ok do return m
		return -1
	case .Disk:
		return opt_sum(r.rd, r.wr)
	case .Net:
		return opt_sum(r.rx, r.tx)
	case .Energy:
		if w, ok := r.watts.?; ok do return w
		return -1
	case .Cpu:
	}
	if x, ok := r.cpu.?; ok do return x
	return -1
}

@(private = "file")
opt_num :: proc(s: string) -> Maybe(f64) {
	if len(s) == 0 || s == "-" do return nil
	v, ok := parse_float(s)
	if !ok || !finite(v) do return nil
	return v
}

finite :: #force_inline proc(v: f64) -> bool {
	return v - v == 0
}

@(private = "file")
next_tab :: proc(it: ^string) -> (string, bool) {
	return strings.split_iterator(it, "\t")
}

// Parse a P payload: header lines (key=value) up to an empty line, then one
// tab-separated row per process. Slices point into text. Unknown header keys
// and extra columns are ignored.
procs_parse :: proc(text: string, hdr: ^Procs_Header, rows: []Proc_Row) -> int {
	hdr^ = {}
	it := text
	for line in strings.split_iterator(&it, "\n") {
		if len(line) == 0 do break
		eq := strings.index_byte(line, '=')
		if eq < 0 do continue
		k, v := line[:eq], line[eq + 1:]
		switch k {
		case "sort":
			hdr.sort, _ = proc_key_from_name(v)
		case "keys":
			ki := v
			for name in strings.split_iterator(&ki, ",") {
				if kk, ok := proc_key_from_name(name); ok do hdr.keys[int(kk)] = true
			}
		case "energy":
			hdr.energy_est = v == "est"
		case "procs":
			x, ok := parse_uint(v)
			hdr.procs = ok ? int(min(x, u64(max(int)))) : 0
		case "unreadable":
			x, ok := parse_uint(v)
			hdr.unreadable = ok ? int(min(x, u64(max(int)))) : 0
		case "window":
			w, _ := opt_num(v).?
			hdr.window = w
		case "interval":
			w, _ := opt_num(v).?
			hdr.interval = w
		}
	}
	n := 0
	for line in strings.split_iterator(&it, "\n") {
		if n == len(rows) do break
		if len(line) == 0 do continue
		f := line
		r: Proc_Row
		ps := next_tab(&f) or_continue
		pid, okp := parse_int(ps)
		if !okp || pid < i64(min(i32)) || pid > i64(max(i32)) do continue
		r.pid = i32(pid)
		r.user, _ = next_tab(&f)
		s: string
		s, _ = next_tab(&f);r.cpu = opt_num(s)
		s, _ = next_tab(&f);r.mem = opt_num(s)
		s, _ = next_tab(&f);r.rd = opt_num(s)
		s, _ = next_tab(&f);r.wr = opt_num(s)
		s, _ = next_tab(&f);r.rx = opt_num(s)
		s, _ = next_tab(&f);r.tx = opt_num(s)
		s, _ = next_tab(&f);r.watts = opt_num(s)
		r.name, _ = next_tab(&f)
		r.args, _ = next_tab(&f)
		rows[n] = r
		n += 1
	}
	return n
}

// Text field with tabs and line breaks replaced (they delimit the format).
text_field :: proc(out: ^Buf, s: string) {
	for i in 0 ..< len(s) {
		ch := s[i]
		buf_byte(out, ch == '\t' || ch == '\n' || ch == '\r' ? ' ' : ch)
	}
}

@(private = "file")
put_num :: proc(out: ^Buf, v: Maybe(f64), prec: int) {
	x, ok := v.?
	if !ok || !finite(x) {
		buf_string(out, "-")
		return
	}
	buf_string(out, fmt_float(x, prec))
}

@(private = "file")
mf32 :: proc(v: Maybe(f32)) -> Maybe(f64) {
	if x, ok := v.?; ok do return f64(x)
	return nil
}

// Write one row (see procs_parse for the column order).
procs_write_row :: proc(out: ^Buf, p: ^Proc_Info, user: string, args: string) {
	buf_string(out, tprintf("%d\t", p.pid))
	text_field(out, user)
	buf_byte(out, '\t')
	put_num(out, mf32(p.cpu), 1)
	buf_byte(out, '\t')
	mem: Maybe(f64)
	if m, ok := p.mem.?; ok do mem = f64(m)
	put_num(out, mem, 0)
	buf_byte(out, '\t')
	put_num(out, p.rd, 0)
	buf_byte(out, '\t')
	put_num(out, p.wr, 0)
	buf_byte(out, '\t')
	put_num(out, p.rx, 0)
	buf_byte(out, '\t')
	put_num(out, p.tx, 0)
	buf_byte(out, '\t')
	put_num(out, mf32(p.watts), 3)
	buf_byte(out, '\t')
	text_field(out, proc_name_str(p))
	buf_byte(out, '\t')
	text_field(out, args)
	buf_byte(out, '\n')
}

// ---------------------------------------------------------------- users

@(private = "file")
Passwd :: struct {
	name: cstring,
}

foreign import procs_libc "system:c"
@(default_calling_convention = "c")
foreign procs_libc {
	@(link_name = "getpwuid") procs_getpwuid :: proc(uid: u32) -> ^Passwd ---
}

// uid -> user name, cached (getpwuid once per uid).
@(private = "file")
user_name :: proc(s: ^Proc_Scanner, uid: u32) -> string {
	if v, ok := s.users[uid]; ok do return strings.clone(string(cstring(raw_data(v[:]))), context.temp_allocator)
	v: [24]u8
	if pw := procs_getpwuid(uid); pw != nil && pw.name != nil {
		k := utf8_prefix(string(pw.name), len(v) - 1)
		copy(v[:], k)
	} else {
		k := tprintf("%d", uid)
		copy(v[:len(v) - 1], k)
	}
	s.users[uid] = v
	return strings.clone(string(cstring(raw_data(v[:]))), context.temp_allocator)
}

// ---------------------------------------------------------------- scanner

@(private = "file")
Proc_Prev :: struct {
	start:     u64,
	cpu:       u64, // Linux clock ticks; macOS ns
	rd, wr:    Maybe(u64),
	energy:    Maybe(u64), // nJ
	io_denied: bool,
	// Linux: /proc/<pid>/stat kept open (pread is ~2.5x cheaper than
	// openat + read + close); owned by whichever map holds the entry.
	// io_fd likewise for /proc/<pid>/io (see read_io)
	stat_fd:   posix.FD,
	io_fd:     posix.FD,
}

// ---------------------------------------------------------------- scan period

// How often to scan while a client wants process data. A scan costs about
// the same per process (mostly the kernel generating /proc/<pid>/stat), so
// a host with many processes scans half as often: every 2 s up to about
// 1,000 processes, every 4 s above. The choice is made from the last scan's
// count (processes seen, unreadable ones included) with hysteresis so it
// does not flap: 2 s -> 4 s above PROCS_LARGE_ABOVE, 4 s -> 2 s below
// PROCS_SMALL_BELOW. Rates are always over the actual time between the two
// scans, so they stay right at either period.
PROCS_PERIOD_SMALL :: u64(2_000_000_000)
PROCS_PERIOD_LARGE :: u64(4_000_000_000)
PROCS_LARGE_ABOVE :: 1100
PROCS_SMALL_BELOW :: 900

// The period after a scan that saw `procs` processes, from the current one.
procs_next_period :: proc(cur: u64, procs: int) -> u64 {
	if cur == PROCS_PERIOD_LARGE do return procs < PROCS_SMALL_BELOW ? PROCS_PERIOD_SMALL : PROCS_PERIOD_LARGE
	return procs > PROCS_LARGE_ABOVE ? PROCS_PERIOD_LARGE : PROCS_PERIOD_SMALL
}

// The mean CPU package power over a scan window, for the Linux energy
// split: add each sample taken since the last scan, take the mean at the
// next one, so a 4 s window splits 4 s of power, not the last second's.
Power_Mean :: struct {
	sum: f64,
	n:   u32,
}

power_mean_add :: proc(m: ^Power_Mean, w: Maybe(f64)) {
	x, ok := w.?
	if !ok || math.is_nan(x) || math.is_inf(x) do return
	m.sum += x
	m.n += 1
}

// The mean since the last take (`fallback` when nothing was added); clears.
power_mean_take :: proc(m: ^Power_Mean, fallback: Maybe(f64)) -> Maybe(f64) {
	r := m.n > 0 ? Maybe(f64)(m.sum / f64(m.n)) : fallback
	m^ = {}
	return r
}

Proc_Scanner :: struct {
	list:       [dynamic]Proc_Info,
	prev:       map[i32]Proc_Prev,
	next:       map[i32]Proc_Prev,
	last_ns:    u64,
	window_s:   f64,
	unreadable: int,
	// scan period chosen from the last scan's count (procs_next_period)
	period_ns:  u64,
	// "/proc", or a fake one in tests (not owned)
	root:       cstring,
	users:      map[u32][24]u8,
	energy_est: bool,
	// Linux
	proc_fd:    posix.FD,
	page:       u64,
	// stat files kept open, and how many may be (below RLIMIT_NOFILE)
	open_fds:   int,
	fd_budget:  int,
	// macOS
	pids:       [dynamic]c.int,
	tb_num:     u64,
	tb_den:     u64,
	// network (macOS nettop), on demand
	net_until:  u64,
	net_last:   u64,
	net_prev:   map[i32][2]u64,
	net_rates:  map[i32][2]f64,
	net_ok:     bool,
	args_buf:   []u8,
	// proc_pid_rusage v6 works on this kernel
	v6_ok:      bool,
}

procs_init :: proc(s: ^Proc_Scanner) {
	procs_init_at(s, "/proc")
}

// A scanner reading processes under `root` (Linux; tests use a fake one).
procs_init_at :: proc(s: ^Proc_Scanner, root: cstring) {
	s^ = {}
	s.root = root
	s.period_ns = PROCS_PERIOD_SMALL
	s.energy_est = IS_LINUX
	s.proc_fd = -1
	s.page = 4096
	s.tb_num = 1
	s.tb_den = 1
	when IS_LINUX {
		s.proc_fd = posix.open(root, {.DIRECTORY, .CLOEXEC})
		ps := posix.sysconf(._PAGESIZE)
		if ps > 0 do s.page = u64(ps)
		// room for a stat fd per process: raise the soft limit toward the
		// hard one, and leave 512 for clients and collectors
		rl: posix.rlimit
		if posix.getrlimit(.NOFILE, &rl) == .OK {
			want := min(rl.rlim_max, 16384)
			if rl.rlim_cur < want {
				rl.rlim_cur = want
				posix.setrlimit(.NOFILE, &rl)
				posix.getrlimit(.NOFILE, &rl)
			}
			s.fd_budget = int(sat_sub_u64(u64(min(rl.rlim_cur, 16384)), 512))
		}
	}
	when IS_MACOS {
		tb: Timebase_Info
		if mach_timebase_info(&tb) == 0 && tb.denom > 0 {
			s.tb_num = u64(tb.numer)
			s.tb_den = u64(tb.denom)
		}
		s.net_ok = posix.access("/usr/bin/nettop", {.X_OK}) == .OK
	}
}

@(private = "file")
close_fds :: proc(s: ^Proc_Scanner, m: ^map[i32]Proc_Prev) {
	for _, &v in m {
		drop_fd(s, &v.stat_fd)
		drop_fd(s, &v.io_fd)
	}
}

@(private = "file")
drop_fd :: proc(s: ^Proc_Scanner, fd: ^posix.FD) {
	if fd^ < 0 do return
	posix.close(fd^)
	fd^ = -1
	s.open_fds = max(s.open_fds - 1, 0)
}

procs_destroy :: proc(s: ^Proc_Scanner) {
	close_fds(s, &s.prev)
	close_fds(s, &s.next)
	if s.proc_fd >= 0 do posix.close(s.proc_fd)
	delete(s.list)
	delete(s.prev)
	delete(s.next)
	delete(s.pids)
	delete(s.users)
	delete(s.net_prev)
	delete(s.net_rates)
	delete(s.args_buf)
}

// Forget previous readings (a scan after a long pause would average rates
// over the whole pause).
// The period is kept: it follows the host's process count, not the client.
procs_reset :: proc(s: ^Proc_Scanner) {
	close_fds(s, &s.prev)
	clear(&s.prev)
	s.last_ns = 0
	s.window_s = 0
}

// Time from the last scan to the next one. A scan without rates (the first
// after a pause) is followed by one at the short period, so a client that
// just opened the box sees rates as soon as on a small host.
procs_period_now :: proc(s: ^Proc_Scanner) -> u64 {
	return s.window_s == 0 ? PROCS_PERIOD_SMALL : s.period_ns
}

// A scan is due at `now` (`slack`: how early a periodic caller may be).
procs_due :: proc(s: ^Proc_Scanner, now_ns: u64, slack_ns: u64) -> bool {
	return s.last_ns == 0 || sat_sub_u64(now_ns, s.last_ns) + slack_ns >= procs_period_now(s)
}

// Sort keys this host can answer.
procs_keys :: proc(s: ^Proc_Scanner) -> [5]bool {
	k := [5]bool{true, true, true, true, true}
	k[int(Proc_Key.Net)] = IS_MACOS && s.net_ok
	return k
}

procs_keys_text :: proc(s: ^Proc_Scanner) -> string {
	b := strings.builder_make(context.temp_allocator)
	for on, i in procs_keys(s) {
		if !on do continue
		if strings.builder_len(b) > 0 do strings.write_byte(&b, ',')
		strings.write_string(&b, PROC_KEY_NAMES[i])
	}
	return strings.to_string(b)
}

// Read every process; rates are against the previous scan. cpu_w is the CPU
// package power for the Linux energy estimate (nil: none).
procs_scan :: proc(s: ^Proc_Scanner, now_ns: u64, cpu_w: Maybe(f64)) {
	dt: f64 = s.last_ns > 0 && now_ns > s.last_ns ? f64(now_ns - s.last_ns) / 1e9 : 0
	clear(&s.list)
	clear(&s.next)
	s.unreadable = 0
	when IS_LINUX do scan_linux(s, dt, cpu_w)
	when IS_MACOS do scan_mac(s, dt)
	close_fds(s, &s.prev) // processes that are gone
	s.prev, s.next = s.next, s.prev
	s.window_s = dt
	s.last_ns = now_ns
	s.period_ns = procs_next_period(s.period_ns, len(s.list) + s.unreadable)
	when IS_MACOS {
		if now_ns < s.net_until && sat_sub_u64(now_ns, s.net_last) >= 4900 * 1_000_000 do sample_net(s, now_ns)
		if len(s.net_rates) > 0 && now_ns < s.net_until {
			for &p in s.list {
				if r, ok := s.net_rates[p.pid]; ok {
					p.rx = r[0]
					p.tx = r[1]
				}
			}
		}
	}
}

// "<a><b>" as a C string in pb (no allocation); "" when it does not fit.
@(private = "file")
proc_path :: proc(pb: []u8, a: string, b: string) -> cstring {
	n := len(a) + len(b)
	if n + 1 > len(pb) do return ""
	copy(pb, a)
	copy(pb[len(a):], b)
	pb[n] = 0
	return cstring(raw_data(pb))
}

// Read a file under /proc. once: files generated whole on each read (see
// pread_once); cmdline is read from the process's memory and keeps pread_all.
@(private = "file")
read_at :: proc(dirfd: posix.FD, path: cstring, buf: []u8, once: bool) -> ([]u8, bool) {
	if dirfd < 0 || len(path) == 0 do return nil, false
	fd := posix.openat(dirfd, path, {.CLOEXEC})
	if fd < 0 do return nil, false
	defer posix.close(fd)
	t: []u8
	err: Error
	if once do t, err = pread_once(fd, buf)
	else do t, err = pread_all(fd, buf)
	return t, err == .None
}

// /proc/<pid>/io through the fd kept for the same process (old), else a
// fresh open. The fd is kept in keep (within the fd budget) only for a
// process seen before that used CPU: a process's first read does not keep
// one, so idle processes do not each pin an open file and its page-sized
// kernel buffer. A kept fd that fails (the process changed its credentials)
// is retried by a fresh open, as without kept fds.
when IS_LINUX {
	@(private = "file")
	read_io :: proc(s: ^Proc_Scanner, old: ^Proc_Prev, name: string, keep: ^posix.FD, buf: []u8) -> ([]u8, bool) {
		if old != nil && old.io_fd >= 0 {
			fd := old.io_fd
			old.io_fd = -1
			if t, err := pread_once(fd, buf); err == .None {
				keep^ = fd
				return t, true
			}
			posix.close(fd)
			s.open_fds = max(s.open_fds - 1, 0)
		}
		pb: [48]u8
		z := proc_path(pb[:], name, "/io")
		if len(z) == 0 do return nil, false
		fd := posix.openat(s.proc_fd, z, {.CLOEXEC})
		if fd < 0 do return nil, false
		t, err := pread_once(fd, buf)
		if err != .None {
			posix.close(fd)
			return nil, false
		}
		if old != nil && s.open_fds < s.fd_budget {
			keep^ = fd
			s.open_fds += 1
		} else {
			posix.close(fd)
		}
		return t, true
	}
}

when IS_LINUX {
	@(private = "file")
	scan_linux :: proc(s: ^Proc_Scanner, dt: f64, cpu_w: Maybe(f64)) {
		if s.proc_fd < 0 do return
		d := posix.opendir(s.root)
		if d == nil do return
		defer posix.closedir(d)
		total_dticks: u64 = 0
		buf: [1024]u8
		for {
			ent := posix.readdir(d)
			if ent == nil do break
			name := string(cstring(raw_data(ent.d_name[:])))
			if len(name) == 0 || name[0] < '0' || name[0] > '9' do continue
			pid64, okp := parse_int(name)
			if !okp || pid64 > i64(max(i32)) do continue
			pid := i32(pid64)
			// the stat fd kept from the last scan (a read fails once its
			// process is gone, even if the pid was reused), else open it
			// the previous reading; its fds move to the new one or stay for
			// close_fds (a process that is gone)
			oldp, has_old := &s.prev[pid]
			fd: posix.FD = -1
			text: []u8
			have := false
			if o := oldp; has_old && o.stat_fd >= 0 {
				fd = o.stat_fd
				o.stat_fd = -1
				t, err := pread_once(fd, buf[:])
				if err == .None {
					text = t
					have = true
				} else {
					posix.close(fd)
					s.open_fds = max(s.open_fds - 1, 0)
					fd = -1
				}
			}
			if !have {
				pb: [48]u8
				z := proc_path(pb[:], name, "/stat")
				if len(z) == 0 do continue
				fd = posix.openat(s.proc_fd, z, {.CLOEXEC})
				if fd < 0 do continue
				t, err := pread_once(fd, buf[:])
				if err == .None {
					text = t
					have = true
				}
				if !have || s.open_fds >= s.fd_budget {
					posix.close(fd)
					fd = -1
				} else {
					s.open_fds += 1
				}
			}
			if !have do continue
			st, okst := parse_proc_stat(string(text))
			if !okst {
				if fd >= 0 {
					posix.close(fd)
					s.open_fds = max(s.open_fds - 1, 0)
				}
				continue
			}
			p := Proc_Info {
				pid = pid,
				mem = st.rss_pages * s.page,
			}
			proc_set_name(&p, st.comm)
			old: Proc_Prev
			if has_old do old = oldp^
			same := has_old && old.start == st.start
			np := Proc_Prev {
				start   = st.start,
				cpu     = st.ticks,
				stat_fd = fd,
				io_fd   = -1,
			}
			if same && dt > 0 {
				dtk := sat_sub_u64(st.ticks, old.cpu)
				total_dticks += dtk
				p.cpu = f32(f64(dtk) / 100.0 / dt * 100)
			}
			// storage I/O: readable for our own processes only; a denied
			// process is not retried. A process that used no CPU since the
			// last scan (it cannot have issued I/O) keeps its counters. Its
			// fd is kept like stat's (only for the same process: a reused
			// pid opens afresh)
			idle := same && st.ticks == old.cpu && !old.io_denied
			if idle {
				np.rd = old.rd
				np.wr = old.wr
				np.io_denied = old.io_denied
				np.io_fd = old.io_fd
				oldp.io_fd = -1
				if dt > 0 && np.rd != nil {
					p.rd = 0
					p.wr = 0
				}
			} else if !(same && old.io_denied) {
				ib: [512]u8
				if io_text, ok := read_io(s, same ? oldp : nil, name, &np.io_fd, ib[:]); ok {
					if io, okio := parse_proc_io(string(io_text)); okio {
						np.rd = io[0]
						np.wr = io[1]
						if same && dt > 0 {
							r0, ok0 := old.rd.?
							w0, ok1 := old.wr.?
							if ok0 && ok1 {
								p.rd = f64(sat_sub_u64(io[0], r0)) / dt
								p.wr = f64(sat_sub_u64(io[1], w0)) / dt
							}
						}
					}
				} else {
					np.io_denied = true
				}
			} else {
				np.io_denied = true
			}
			s.next[pid] = np
			append(&s.list, p)
		}
		// energy estimate: package power split by each process's CPU time
		if w, okw := cpu_w.?; okw && total_dticks > 0 && dt > 0 {
			for &p in s.list {
				old, ok1 := s.prev[p.pid]
				cur, ok2 := s.next[p.pid]
				if !ok1 || !ok2 || old.start != cur.start do continue
				share := f64(sat_sub_u64(cur.cpu, old.cpu)) / f64(total_dticks)
				p.watts = f32(share * w)
			}
		}
	}
}

when IS_MACOS {
	@(private = "file")
	scan_mac :: proc(s: ^Proc_Scanner, dt: f64) {
		pids := list_all_pids(&s.pids)
		ri: Rusage_V6
		for pid in pids {
			if pid <= 0 do continue
			energy_ok := true
			if proc_pid_rusage(pid, 6, &ri) != 0 {
				energy_ok = false
				// macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6
				// worked, a failure means no access: skip the second call.
				if s.v6_ok || proc_pid_rusage(pid, 4, &ri) != 0 {
					s.unreadable += 1
					continue
				}
			}
			if energy_ok do s.v6_ok = true
			cpu_ns := mul_div_u64(sat_add_u64(ri.f[0], ri.f[1]), s.tb_num, s.tb_den)
			energy: Maybe(u64)
			if energy_ok && ri.f[40] > 0 {
				energy = ri.f[40]
			} else if ri.f[31] > 0 {
				energy = ri.f[31]
			}
			p := Proc_Info {
				pid = i32(pid),
				mem = ri.f[7],
			}
			np := Proc_Prev {
				start   = ri.f[8],
				cpu     = cpu_ns,
				rd      = ri.f[16],
				wr      = ri.f[17],
				energy  = energy,
				stat_fd = -1,
				io_fd   = -1,
			}
			if old, ok := s.prev[i32(pid)]; ok && old.start == np.start && dt > 0 {
				p.cpu = f32(f64(sat_sub_u64(cpu_ns, old.cpu)) / 1e9 / dt * 100)
				r0, _ := old.rd.?
				w0, _ := old.wr.?
				p.rd = f64(sat_sub_u64(ri.f[16], r0)) / dt
				p.wr = f64(sat_sub_u64(ri.f[17], w0)) / dt
				if e, oke := energy.?; oke {
					if e0, oke0 := old.energy.?; oke0 do p.watts = f32(f64(sat_sub_u64(e, e0)) / 1e9 / dt)
				}
			}
			s.next[i32(pid)] = np
			append(&s.list, p)
		}
	}

	// a * num / den without wrapping (Zig's u64 multiply would trap; the
	// product of a CPU time and the timebase numerator can pass 2^64)
	@(private = "file")
	mul_div_u64 :: proc(a, num, den: u64) -> u64 {
		if den == 0 do return 0
		r := u128(a) * u128(num) / u128(den)
		return r > u128(max(u64)) ? max(u64) : u64(r)
	}

	// Per-process network bytes from one run of nettop (macOS). Its
	// counters are per open socket, so a closed socket lowers a total: such
	// deltas count as 0.
	@(private = "file")
	sample_net :: proc(s: ^Proc_Scanner, now_ns: u64) {
		if !s.net_ok do return
		dt: f64 = s.net_last > 0 ? f64(now_ns - s.net_last) / 1e9 : 0
		s.net_last = now_ns
		out := make([dynamic]u8, context.temp_allocator)
		if !run_capture({"/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"}, &out, 1500) do return
		cur: map[i32][2]u64
		clear(&s.net_rates)
		it := string(out[:])
		for line in strings.split_iterator(&it, "\n") {
			pid, rx, tx, ok := parse_nettop_line(line)
			if !ok do continue
			cur[pid] = {rx, tx}
			if dt > 0 {
				if p, okp := s.net_prev[pid]; okp do s.net_rates[pid] = {f64(sat_sub_u64(rx, p[0])) / dt, f64(sat_sub_u64(tx, p[1])) / dt}
			}
		}
		delete(s.net_prev)
		s.net_prev = cur
	}
}

// Keep network sampling on while a client sorts by network.
procs_want_net :: proc(s: ^Proc_Scanner, now_ns: u64) {
	when IS_MACOS {
		if !s.net_ok do return
		was := now_ns < s.net_until
		s.net_until = now_ns + 10_000_000_000
		if !was {
			s.net_last = 0
			sample_net(s, now_ns)
		}
	}
}

// Answer: header, then the top o.n rows for o.key.
procs_write :: proc(s: ^Proc_Scanner, out: ^Buf, o: Procs_Opts) {
	buf_string(out, tprintf("sort=%s\nkeys=%s\nenergy=%s\nprocs=%d\nunreadable=%d\nwindow=%s\ninterval=%d\n\n", proc_key_name(o.key), procs_keys_text(s), s.energy_est ? "est" : "measured", len(s.list) + s.unreadable, s.unreadable, fmt_float(s.window_s, 2), s.period_ns / 1_000_000_000))
	top := procs_top_n(s.list[:], o.key, min(o.n, 500))
	ab: [512]u8
	for i in top {
		p := &s.list[i]
		user := ""
		args := ""
		when IS_LINUX {
			sb: [2048]u8
			pb: [48]u8
			if t, ok := read_at(s.proc_fd, proc_path(pb[:], tprintf("%d", p.pid), "/status"), sb[:], true); ok {
				if uid, oku := parse_status_uid(string(t)); oku do user = user_name(s, uid)
			}
			if o.args {
				cb: [512]u8
				if t, ok := read_at(s.proc_fd, proc_path(pb[:], tprintf("%d", p.pid), "/cmdline"), cb[:], false); ok do args = proc_cmdline(t, ab[:])
			}
		}
		when IS_MACOS {
			nb: [64]u8
			k := proc_name(c.int(p.pid), &nb[0], len(nb))
			if k > 0 do proc_set_name(p, string(nb[:k]))
			si: Bsd_Short_Info
			if proc_pidinfo(c.int(p.pid), 13, 0, &si, size_of(Bsd_Short_Info)) == size_of(Bsd_Short_Info) {
				user = user_name(s, si.uid)
				if p.name_len == 0 do proc_set_name(p, string(cstring(raw_data(si.comm[:]))))
			}
			if o.args {
				// the argument area includes the environment: it can be far
				// over a page, and a short buffer fails the call
				if len(s.args_buf) == 0 do s.args_buf = make([]u8, 256 * 1024)
				ln := uint(len(s.args_buf))
				mib := [3]c.int{1, 49, c.int(p.pid)} // CTL_KERN, KERN_PROCARGS2
				if sysctl(&mib[0], 3, raw_data(s.args_buf), &ln, nil, 0) == 0 do args = proc_args2(s.args_buf[:ln], ab[:])
			}
		}
		procs_write_row(out, p, user, args)
	}
}

// Run a program (no shell) and collect its stdout, waiting at most ms.
run_capture :: proc(argv: []string, out: ^[dynamic]u8, ms: u64) -> bool {
	p: [2]posix.FD
	if posix.pipe(&p) != .OK do return false
	av := make([]cstring, len(argv) + 1, context.temp_allocator)
	for a, i in argv do av[i] = cz(a)
	envp := [1]cstring{nil}
	pid := posix.fork()
	if pid < 0 {
		posix.close(p[0])
		posix.close(p[1])
		return false
	}
	if pid == 0 {
		posix.dup2(p[1], 1)
		devnull := posix.open("/dev/null", {.RDWR})
		if devnull >= 0 {
			posix.dup2(devnull, 0)
			posix.dup2(devnull, 2)
		}
		posix.execve(av[0], raw_data(av), raw_data(envp[:]))
		posix._exit(127)
	}
	posix.close(p[1])
	defer posix.close(p[0])
	deadline := mono_ns() + ms * 1_000_000
	buf: [8192]u8
	for {
		now := mono_ns()
		if now >= deadline do break
		pfd := [1]posix.pollfd{{fd = p[0], events = {.IN}}}
		if posix.poll(&pfd[0], 1, c.int((deadline - now) / 1_000_000 + 1)) <= 0 do break
		n := posix.read(p[0], &buf[0], len(buf))
		if n <= 0 do break
		append(out, ..buf[:n])
		if len(out) > 4 << 20 do break
	}
	st: c.int
	if posix.waitpid(pid, &st, {.NOHANG}) == 0 {
		posix.kill(pid, .SIGKILL)
		posix.waitpid(pid, &st, {})
	}
	return true
}
