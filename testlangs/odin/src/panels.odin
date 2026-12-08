// The btop view's process and sensors boxes: request state (answers from
// the daemon's `p` / `n` requests, or the local collector), key handling.
// Requests are sent only while a box is on screen and only to daemons that
// advertise them (`procs=` / `sensors=1` info keys), so older daemons never
// see an unknown request. The boxes are drawn in btop.odin.
package vitals

import "core:strings"

PANEL_MAX_ROWS :: 500
PANEL_MAX_SENSORS :: 1024

// Hotkeys of the sort keys, in Proc_Key order.
SORT_KEYS := [5]u8{'c', 'm', 'd', 'n', 'e'}

Panel_State :: struct {
	key:          Proc_Key,
	scroll:       int,
	praw:         [dynamic]u8,
	hdr:          Procs_Header,
	rows:         [PANEL_MAX_ROWS]Proc_Row,
	nrows:        int,
	have_procs:   bool,
	sraw:         [dynamic]u8,
	ents:         [PANEL_MAX_SENSORS]Sensor_Entry,
	nents:        int,
	have_sensors: bool,
	p_req_ns:     u64,
	s_req_ns:     u64,
	// set while drawing: the boxes are on screen (requests are made only then)
	want_procs:   bool,
	want_sensors: bool,
	// process rows that fit in the box (scroll paging, request size)
	visible:      int,
}

pv_init :: proc(p: ^Panel_State) {
	p.visible = 20
}

pv_destroy :: proc(p: ^Panel_State) {
	delete(p.praw)
	delete(p.sraw)
}

// Another host: nothing of the previous one stays.
pv_reset :: proc(p: ^Panel_State) {
	p.nrows = 0
	p.nents = 0
	p.have_procs = false
	p.have_sensors = false
	p.p_req_ns = 0
	p.s_req_ns = 0
	p.scroll = 0
	p.hdr = {}
}

pv_on_procs :: proc(p: ^Panel_State, payload: []u8) {
	clear(&p.praw)
	append(&p.praw, ..payload)
	p.nrows = procs_parse(string(p.praw[:]), &p.hdr, p.rows[:])
	p.have_procs = true
}

pv_on_sensors :: proc(p: ^Panel_State, payload: []u8) {
	clear(&p.sraw)
	append(&p.sraw, ..payload)
	p.nents = sensors_parse(string(p.sraw[:]), p.ents[:])
	p.have_sensors = true
}

@(private = "file")
want_rows :: proc(p: ^Panel_State) -> int {
	return min(PANEL_MAX_ROWS, max(40, p.scroll + p.visible + 20))
}

// Ask the daemon for what the visible boxes show: processes every sampling
// interval, at least 2 s and at least the daemon's scan interval
// (`interval=` in the P header: 4 s on hosts with many processes), sensors
// every 5 s. Old daemons (no info key) are never asked.
pv_maybe_request :: proc(p: ^Panel_State, cn: ^Conn, info: ^Tui_Info, interval_s: u32) {
	now := mono_ns()
	// the first answer after a pause has no rates (window=0): ask again in 1 s
	// (the daemon rescans at most every `interval` s, so asking faster gains
	// nothing)
	scan_s: u64 = p.hdr.interval >= 1 && p.hdr.interval <= 60 ? u64(p.hdr.interval) : 0
	every: u64 = p.have_procs && p.hdr.window == 0 ? 1_000_000_000 : max(u64(interval_s), 2, scan_s) * 1_000_000_000
	if p.want_procs && supports_procs(info) && (p.p_req_ns == 0 || sat_sub_u64(now, p.p_req_ns) >= every) {
		p.p_req_ns = now
		b: [8]u8
		put_u32(b[0:4], 4)
		b[4] = 'p'
		b[5] = u8(p.key)
		n := u16(want_rows(p))
		b[6] = u8(n)
		b[7] = u8(n >> 8)
		conn_send(cn, b[:])
	}
	if p.want_sensors && supports_sensors(info) && (p.s_req_ns == 0 || sat_sub_u64(now, p.s_req_ns) >= 5_000_000_000) {
		p.s_req_ns = now
		b: [5]u8
		put_u32(b[0:4], 1)
		b[4] = 'n'
		conn_send(cn, b[:])
	}
}

// Standalone TUI: the same answers from an in-process scanner and collector.
pv_local_refresh :: proc(p: ^Panel_State, sc: ^Proc_Scanner, pw: ^Power_Mean, col: ^Collector, sample: ^Sample, cpu_w: Maybe(f64)) {
	b := buf_make(context.temp_allocator)
	if p.want_procs {
		if p.key == .Net do procs_want_net(sc, mono_ns())
		// every refresh on small hosts (as before); at the long period on
		// hosts with many processes, re-sorting the last scan in between
		// when the key or the scroll position changed
		now0 := mono_ns()
		scan := sc.period_ns <= PROCS_PERIOD_SMALL || sc.window_s == 0 || procs_due(sc, now0, 100_000_000)
		if scan do procs_scan(sc, now0, power_mean_take(pw, cpu_w))
		if scan || p.p_req_ns == 0 {
			p.p_req_ns = now0
			procs_write(sc, &b, {key = p.key, n = want_rows(p), args = true})
			pv_on_procs(p, buf_items(&b))
		}
	}
	now := mono_ns()
	if p.want_sensors && (p.s_req_ns == 0 || sat_sub_u64(now, p.s_req_ns) >= 5_000_000_000) {
		p.s_req_ns = now
		b2 := buf_make(context.temp_allocator)
		buf_string(&b2, "t=0\n\n")
		collector_sensor_list(col, &b2, sample)
		pv_on_sensors(p, buf_items(&b2))
	}
}

// A key for the boxes; true when handled. Sort keys the host does not offer
// do nothing (they are not shown either).
pv_on_key :: proc(p: ^Panel_State, k: u8, info: ^Tui_Info) -> bool {
	for sk, i in SORT_KEYS {
		if k != sk do continue
		if !has_key(info, Proc_Key(i)) do return false
		p.key = Proc_Key(i)
		p.scroll = 0
		p.p_req_ns = 0
		return true
	}
	return false
}

// Scroll the process list by n rows (negative: up).
pv_scroll_by :: proc(p: ^Panel_State, n: int) {
	p.scroll = clamp(p.scroll + n, 0, pv_max_scroll(p))
	p.p_req_ns = 0
}

pv_max_scroll :: proc(p: ^Panel_State) -> int {
	total := max(max(p.hdr.procs - p.hdr.unreadable, 0), p.nrows)
	return max(min(total, PANEL_MAX_ROWS) - p.visible, 0)
}

supports_procs :: proc(info: ^Tui_Info) -> bool {
	v, ok := tinfo_get(info, "procs")
	return ok && len(v) > 0
}

supports_sensors :: proc(info: ^Tui_Info) -> bool {
	_, ok := tinfo_get(info, "sensors")
	return ok
}

has_key :: proc(info: ^Tui_Info, k: Proc_Key) -> bool {
	v, _ := tinfo_get(info, "procs")
	rest := v
	for name in strings.split_iterator(&rest, ",") do if name == proc_key_name(k) do return true
	return false
}

// The command line without what the name already says: arguments after
// argv[0] when argv[0] is the program itself, else argv[0]'s base name and
// the arguments.
args_tail :: proc(name, args: string) -> string {
	// a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
	if len(args) > 0 && args[0] == '/' && len(name) > 0 {
		pos := 0
		for pos <= len(args) {
			rel := strings.index(args[pos:], name)
			if rel < 0 do break
			at := pos + rel
			end := at + len(name)
			if at > 0 && args[at - 1] == '/' && (end == len(args) || args[end] == ' ') {
				if strings.index_byte(args[:at], ' ') < 0 || strings.index(args[:at], ".app/") >= 0 {
					return strings.trim_left(args[end:], " ")
				}
			}
			pos = at + 1
		}
	}
	sp := strings.index_byte(args, ' ')
	if sp < 0 do sp = len(args)
	argv0 := args[:sp]
	slash := strings.last_index_byte(argv0, '/')
	if slash < 0 do return args
	base := argv0[slash + 1:]
	rest := strings.trim_left(args[sp:], " ")
	// macOS truncates p_comm to 16 bytes
	if base == name || (len(name) >= 15 && strings.has_prefix(base, name)) do return rest
	return args[len(argv0) - len(base):]
}
