// TUI jobs view: live agent-coord jobs (reserved vs used cores, memory, GPU,
// power, energy) plus jobs that ended in the last 24 h, from the daemon's
// 'j' request every 2 s.
package vitals

import "core:encoding/json"
import "core:math"
import "core:mem"
import "core:slice"

JOBS_MAX_ROWS :: 48

Job_Row :: struct {
	lease, label, as, locks: string,
	wall:                    f64,
	res_cores:               f64,
	res_mem:                 f64, // bytes
	cores_now:               Maybe(f64),
	cores_avg:               f64,
	cores_p95:               f64,
	mem_now:                 Maybe(f64), // MiB
	mem_peak:                f64, // bytes
	vram:                    Maybe(f64), // MiB
	vram_peak:               f64,
	sm:                      Maybe(f64),
	sm_avg:                  f64,
	watts:                   Maybe(f64),
	e_wh:                    f64,
	end:                     f64,
	spark:                   [60]f32, // NaN: no sample
}

Jobs_View :: struct {
	arena:       mem.Dynamic_Arena,
	last_req_ns: u64,
	live:        [JOBS_MAX_ROWS]Job_Row,
	n_live:      int,
	done:        [JOBS_MAX_ROWS]Job_Row,
	n_done:      int,
	have:        bool,
	raw:         [dynamic]u8, // last answer as received (the host cache keeps it)
	cached_at:   i64,
	price:       Maybe(f64),
	currency:    string,
	macos:       bool, // jobs are process trees: measured energy, no pressure or per-process GPU
	off:         bool, // the daemon's config turns job tracking off (info jobs=0)
	// the answer says agent-coord's state.json is missing (agent_coord false;
	// an older daemon does not say, and counts as found)
	no_agent_coord: bool,
}

// job tracking is off in the daemon's config
JOBS_MSG_OFF :: "job tracking is off on this host (jobs = false in its vitals config)"
// the daemon predates job tracking on this OS (no `jobs` info key)
JOBS_MSG_OLD :: "this host's vitals daemon does not track agent-coord jobs (an older version)"
// no agent-coord state on the host: agent-coord is optional
JOBS_MSG_NO_AGENT_COORD :: "agent-coord not found on this host (no state.json): no jobs to track"

jobs_init :: proc(v: ^Jobs_View) {
	mem.dynamic_arena_init(&v.arena)
	v.currency = "$"
}

jobs_maybe_request :: proc(v: ^Jobs_View, cn: ^Conn) {
	t := mono_ns()
	if t - v.last_req_ns < 2_000_000_000 && v.last_req_ns != 0 do return
	v.last_req_ns = t
	b := buf_make(context.temp_allocator)
	at := frame_begin(&b, REQ_JOBS)
	buf_i64(&b, now() - 86400)
	frame_end(&b, at)
	conn_send(cn, buf_items(&b))
}

// A jobs answer from the daemon: fresh.
jobs_on_jobs :: proc(v: ^Jobs_View, payload: []u8) {
	clear(&v.raw)
	append(&v.raw, ..payload)
	v.cached_at = 0
	jobs_parse(v, v.raw[:])
}

// Show a cached answer saved at `saved` (marked with its age).
jobs_restore :: proc(v: ^Jobs_View, payload: []u8, saved: i64) {
	clear(&v.raw)
	append(&v.raw, ..payload)
	jobs_parse(v, v.raw[:])
	v.cached_at = v.have ? saved : 0
}

// Forget the shown list (host switch): loading until an answer comes.
jobs_reset :: proc(v: ^Jobs_View) {
	v.have = false
	v.n_live = 0
	v.n_done = 0
	v.cached_at = 0
	clear(&v.raw)
	v.last_req_ns = 0
}

@(private = "file")
jobs_parse :: proc(v: ^Jobs_View, payload: []u8) {
	mem.dynamic_arena_free_all(&v.arena)
	a := mem.dynamic_arena_allocator(&v.arena)
	val, err := json.parse(payload, json.DEFAULT_SPECIFICATION, true, a)
	if err != .None do return
	obj, ok := val.(json.Object)
	if !ok do return
	ac, isb := obj["agent_coord"].(json.Boolean)
	v.no_agent_coord = isb && !ac
	v.n_live = fill(&v.live, obj["live"])
	v.n_done = fill(&v.done, obj["done"])
	// most recent first; live jobs by power
	slice.stable_sort_by(v.done[:v.n_done], proc(x, y: Job_Row) -> bool {return x.end > y.end})
	slice.stable_sort_by(v.live[:v.n_live], proc(x, y: Job_Row) -> bool {return or0(x.watts) > or0(y.watts)})
	v.have = true
}

@(private = "file")
jstr :: proc(x: json.Value) -> string {
	s, ok := x.(json.String)
	return ok ? string(s) : ""
}

@(private = "file")
jnum :: proc(x: json.Value) -> Maybe(f64) {
	#partial switch t in x {
	case json.Integer:
		return f64(t)
	case json.Float:
		return f64(t)
	}
	return nil
}

@(private = "file")
fill :: proc(rows: ^[JOBS_MAX_ROWS]Job_Row, arr: json.Value) -> int {
	list, ok := arr.(json.Array)
	if !ok do return 0
	n := 0
	for o in list {
		m, ok2 := o.(json.Object)
		if !ok2 || n == JOBS_MAX_ROWS do continue
		r := Job_Row {
			lease     = jstr(m["lease"]),
			label     = jstr(m["label"]),
			as        = jstr(m["as"]),
			locks     = jstr(m["locks"]),
			wall      = or0(jnum(m["wall"])),
			res_cores = or0(jnum(m["res_cores"])),
			res_mem   = or0(jnum(m["res_mem"])),
			cores_avg = or0(jnum(m["cores_avg"])),
			cores_p95 = or0(jnum(m["cores_p95"])),
			mem_peak  = or0(jnum(m["mem_peak"])),
			vram_peak = or0(jnum(m["vram_peak"])),
			sm_avg    = or0(jnum(m["sm_avg"])),
			e_wh      = or0(jnum(m["e_wh"])),
			end       = or0(jnum(m["end"])),
		}
		for &x in r.spark do x = math.nan_f32()
		if nw, ok3 := m["now"].(json.Object); ok3 {
			r.cores_now = jnum(nw["cpu"])
			r.mem_now = jnum(nw["mem"])
			r.vram = jnum(nw["vram"])
			r.sm = jnum(nw["sm"])
			r.watts = jnum(nw["w"])
		}
		if sp, ok3 := m["spark"].(json.Array); ok3 {
			for e, i in sp {
				if i >= len(r.spark) do break
				if f, ok4 := jnum(e).?; ok4 do r.spark[i] = f32(f)
			}
		}
		rows[n] = r
		n += 1
	}
	return n
}

@(private = "file")
dur :: proc(s_in: f64) -> string {
	s := u64(clamp_usize(s_in, max(int)))
	if s < 3600 do return tprintf("%dm%02ds", s / 60, s % 60)
	if s < 86400 do return tprintf("%dh%02dm", s / 3600, s % 3600 / 60)
	return tprintf("%dd%02dh", s / 86400, s % 86400 / 3600)
}

@(private = "file")
row_name :: proc(r: ^Job_Row) -> string {return len(r.label) > 0 ? r.label : r.lease}

@(private = "file")
cost_str :: proc(v: ^Jobs_View, wh: f64) -> string {
	p, ok := v.price.?
	if !ok do return ""
	return tprintf(" %s%s", v.currency, ff(wh / 1000 * p, 2))
}

@(private = "file")
w_str :: proc(w: Maybe(f64)) -> string {
	x, ok := w.?
	return ok ? watts_str(x) : "n/a"
}

// tracked: nil while the host's info is unknown, false when its daemon does
// not track agent-coord jobs (jobs = false, or an older daemon).
jobs_draw :: proc(v: ^Jobs_View, s: ^Screen, host: string, connected: bool, tracked: Maybe(bool)) {
	y := 0
	scr_text(s, 0, y, host, ST_BOLD, s.w)
	hw := ulen(host) // columns, not bytes
	tx := hw + scr_text(s, hw, y, " · jobs", ST_DIM, max(s.w - hw, 0))
	if v.cached_at != 0 && v.have {
		age := max(0, now() - v.cached_at)
		scr_text(s, tx, y, tprintf(" · cached %ds ago", age), ST_DIM, max(s.w - tx, 0))
	}
	y += 1
	if !connected {
		scr_text(s, 0, y + 1, "jobs need a daemon (vitals daemon)", ST_DIM, s.w)
		return
	}
	tr, known := tracked.?
	if !known {
		scr_text(s, 0, y + 1, "loading…", ST_DIM, s.w)
		return
	}
	if !tr {
		scr_text(s, 0, y + 1, v.off ? JOBS_MSG_OFF : JOBS_MSG_OLD, ST_DIM, s.w)
		return
	}
	if !v.have {
		scr_text(s, 0, y + 1, "loading…", ST_DIM, s.w)
		return
	}
	w := s.w
	// live jobs: two lines each
	scr_repeat(s, 0, y, 0x2500, w, ST_DIM)
	scr_text(s, 2, y, tprintf(" running %d ", v.n_live), ST_BOLD, w)
	y += 1
	if v.n_live == 0 {
		scr_text(s, 0, y, v.no_agent_coord ? JOBS_MSG_NO_AGENT_COORD : "no agent-coord jobs running", ST_DIM, w)
		y += 1
	}
	name_w := min(28, w / 4)
	for &r in v.live[:v.n_live] {
		if y + 2 >= s.h do break
		scr_text(s, 0, y, row_name(&r), ST_BOLD, name_w)
		x := name_w + 1
		lb: [256]u8
		scr_text(s, x, y, fmt_cut(lb[:], tprintf("%s %s", r.as, r.lease)), ST_DIM, max(w - x, 0))
		wall := dur(r.wall)
		if w > len(wall) do scr_text(s, w - len(wall), y, wall, ST_DIM, len(wall))
		y += 1
		// cores: used/reserved bar + sparkline
		cn := or0(r.cores_now)
		pct: Maybe(f64) = r.res_cores > 0 ? cn / r.res_cores * 100 : nil
		head := tprintf("CPU %s/%s", lpad(ff(cn, 2), 5), rpad(ff(r.res_cores, 1), 4))
		x = scr_text(s, 0, y, head, pct_color(pct), w)
		x += 1
		sw := min(30, w / 4)
		top := f32(max(r.res_cores, 1))
		for q in r.spark do if !math.is_nan(q) do top = max(top, q)
		for i in 0 ..< sw {
			val := r.spark[len(r.spark) - sw + i]
			if math.is_nan(val) do continue
			// spark values come from the daemon: negative ones must not index before the table
			lvl := clamp_usize(roundf(f64(val / top * 8)), 8)
			sty := r.res_cores > 0 && f64(val) > r.res_cores * 1.05 ? st_fgc(.Red) : st_fgc(.Cyan)
			scr_put(s, x + i, y, tui_blocks[lvl], sty)
		}
		x += sw + 2
		mem_s := tprintf("mem %s pk %s/%s", human(or0(r.mem_now) * 1024 * 1024, ""), human(r.mem_peak, ""), r.res_mem > 0 ? human(r.res_mem, "") : "-")
		x += scr_text(s, x, y, mem_s, ST_PLAIN, max(w - x, 0)) + 2
		if r.vram != nil || r.vram_peak > 0 {
			g := tprintf("GPU %s%% %s", ff(or0(r.sm), 0), human(or0(r.vram) * 1024 * 1024, ""))
			x += scr_text(s, x, y, g, pct_color(r.sm), max(w - x, 0)) + 2
		}
		pw := tprintf("%s %sWh%s", w_str(r.watts), ff(r.e_wh, 1), cost_str(v, r.e_wh))
		if w > x + len(pw) do scr_text(s, w - len(pw), y, pw, st_fgc(.Yellow), len(pw))
		else do scr_text(s, x, y, pw, st_fgc(.Yellow), max(w - x, 0))
		y += 1
	}
	// finished jobs: one line each
	if y + 2 < s.h {
		scr_repeat(s, 0, y, 0x2500, w, ST_DIM)
		scr_text(s, 2, y, tprintf(" ended in 24h: %d ", v.n_done), ST_BOLD, w)
		y += 1
	}
	for &r in v.done[:v.n_done] {
		if y + 1 >= s.h do break
		scr_text(s, 0, y, row_name(&r), ST_PLAIN, name_w)
		tm := local_tm(sat_i64(r.end))
		line := tprintf("%02d:%02d %s cores %s/%s p95 %s  pk %s  %sWh%s", tm.tm_hour, tm.tm_min, lpad(dur(r.wall), 7), ff(r.cores_avg, 1), ff(r.res_cores, 1), ff(r.cores_p95, 1), human(r.mem_peak, ""), ff(r.e_wh, 1), cost_str(v, r.e_wh))
		over := r.res_cores > 0 && r.cores_p95 > r.res_cores * 1.1
		scr_text(s, name_w + 1, y, line, over ? st_fgc(.Yellow) : ST_DIM, max(w - (name_w + 1), 0))
		y += 1
	}
	scr_text(s, 0, s.h - 1, v.macos ? "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a" : "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM", ST_DIM, w)
}
