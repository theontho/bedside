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

// ---------------------------------------------------------------- scanner

Proc_Prev :: struct {
	start:     u64,
	cpu:       u64, // Linux clock ticks; macOS/Windows ns
	rd, wr:    Maybe(u64),
	energy:    Maybe(u64), // nJ
	io_denied: bool,
	// Linux: /proc/<pid>/stat kept open (pread is ~2.5x cheaper than
	// openat + read + close); owned by whichever map holds the entry.
	// io_fd likewise for /proc/<pid>/io (see read_io)
	stat_fd:   FD,
	io_fd:     FD,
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
	proc_fd:    FD,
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
	// Windows NtQuerySystemInformation scratch buffer
	win_buf:    [dynamic]u64,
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
	s.proc_fd = INVALID_FD
	s.page = 4096
	s.tb_num = 1
	s.tb_den = 1
	procs_init_os(s, root)
}

@(private = "file")
close_fds :: proc(s: ^Proc_Scanner, m: ^map[i32]Proc_Prev) {
	for _, &v in m {
		drop_fd(s, &v.stat_fd)
		drop_fd(s, &v.io_fd)
	}
}

@(private = "file")
drop_fd :: proc(s: ^Proc_Scanner, fd: ^FD) {
	if fd^ == INVALID_FD do return
	fd_close(fd^)
	fd^ = INVALID_FD
	s.open_fds = max(s.open_fds - 1, 0)
}

procs_destroy :: proc(s: ^Proc_Scanner) {
	close_fds(s, &s.prev)
	close_fds(s, &s.next)
	if s.proc_fd != INVALID_FD do fd_close(s.proc_fd)
	delete(s.list)
	delete(s.prev)
	delete(s.next)
	delete(s.pids)
	delete(s.users)
	delete(s.net_prev)
	delete(s.net_rates)
	delete(s.args_buf)
	delete(s.win_buf)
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
	k := [5]bool{true, true, true, true, !IS_WINDOWS}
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
	procs_scan_os(s, dt, cpu_w)
	close_fds(s, &s.prev) // processes that are gone
	s.prev, s.next = s.next, s.prev
	s.window_s = dt
	s.last_ns = now_ns
	s.period_ns = procs_next_period(s.period_ns, len(s.list) + s.unreadable)
	procs_after_scan_os(s, now_ns)
}

// Keep network sampling on while a client sorts by network.
procs_want_net :: proc(s: ^Proc_Scanner, now_ns: u64) {
	procs_want_net_os(s, now_ns)
}

// Answer: header, then the top o.n rows for o.key.
procs_write :: proc(s: ^Proc_Scanner, out: ^Buf, o: Procs_Opts) {
	buf_string(out, tprintf("sort=%s\nkeys=%s\nenergy=%s\nprocs=%d\nunreadable=%d\nwindow=%s\ninterval=%d\n\n", proc_key_name(o.key), procs_keys_text(s), s.energy_est ? "est" : "measured", len(s.list) + s.unreadable, s.unreadable, fmt_float(s.window_s, 2), s.period_ns / 1_000_000_000))
	top := procs_top_n(s.list[:], o.key, min(o.n, 500))
	ab: [512]u8
	for i in top {
		p := &s.list[i]
		user, args := procs_row_extra(s, p, o.args, ab[:])
		procs_write_row(out, p, user, args)
	}
}
