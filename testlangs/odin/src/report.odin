// `vitals summary`, `vitals jobs` and `vitals export`.
//
// Data comes from the daemon (local socket, or --host name/address), which
// includes the open hour; without a daemon the local chunk files are read
// directly (the last, unsealed hour is then missing).
package vitals

import "core:encoding/json"
import "core:math"
import "core:mem"
import "core:slice"
import "core:strings"
import vmem "core:mem/virtual"

// Max buckets per series fetched for statistics.
MAX_BUCKETS :: 50_000

Source :: struct {
	arena:     vmem.Arena,
	cfg:       ^Config,
	conn:      Maybe(Conn),
	info_text: string,
	names:     []string,
	interval:  u32,
	label:     string,
}

Report_Error :: enum {
	None,
	Bad_Args,
	Connect,
	Protocol,
	Bad_Range,
	Too_Large,
	Corrupt,
	Server_Error,
}

// Zig's error names, as `vitals: NAME` prints them.
report_error_name :: proc(e: Report_Error) -> string {
	switch e {
	case .None:
		return ""
	case .Bad_Args:
		return "BadArgs"
	case .Connect:
		return "Connect"
	case .Protocol:
		return "Protocol"
	case .Bad_Range:
		return "BadRange"
	case .Too_Large:
		return "TooLarge"
	case .Corrupt:
		return "Corrupt"
	case .Server_Error:
		return "ServerError"
	}
	return ""
}

// check_query's error name as a Report_Error.
query_error :: proc(msg: string) -> Report_Error {
	switch msg {
	case "":
		return .None
	case "BadRange":
		return .Bad_Range
	case "TooLarge":
		return .Too_Large
	}
	return .Protocol
}

src_alloc :: proc(s: ^Source) -> mem.Allocator {
	return vmem.arena_allocator(&s.arena)
}

source_open :: proc(s: ^Source, cfg: ^Config, host_arg: Maybe(string)) -> Report_Error {
	s.cfg = cfg
	if vmem.arena_init_growing(&s.arena) != nil do return .Protocol
	a := src_alloc(s)
	addr := cfg.socket
	if h, ok := host_arg.?; ok {
		addr = h
		for ho in cfg.hosts do if ho.name == h do addr = ho.addr
	}
	if fd, ok := proto_connect(addr); ok {
		cn := Conn{fd = fd}
		b := buf_make(context.temp_allocator)
		at := frame_begin(&b, REQ_INFO)
		frame_end(&b, at)
		at = frame_begin(&b, REQ_SUBSCRIBE)
		frame_end(&b, at)
		conn_send(&cn, buf_items(&b))
		info, e1 := conn_await(&cn, a, RESP_INFO, 5000)
		if e1 != .None {
			conn_destroy(&cn)
			return .Protocol
		}
		s.info_text = string(info)
		dir, e2 := conn_await(&cn, a, RESP_DIRECTORY, 5000)
		conn_destroy(&cn)
		if e2 != .None do return .Protocol
		// reconnect without the live subscription
		fd2, ok2 := proto_connect(addr)
		if !ok2 do return .Connect
		s.conn = Conn{fd = fd2}
		r := Reader{data = dir}
		rd_u32(&r)
		n, _ := rd_u16(&r)
		names := make([dynamic]string, 0, int(n), a)
		for _ in 0 ..< int(n) {
			nm, okn := rd_str16(&r)
			if !okn do return .Protocol
			append(&names, strings.clone(nm, a))
			rd_u32(&r)
		}
		s.names = names[:]
		iv, okv := source_num(s, "interval")
		// clamped to 1 s .. 1 day: 0 divided by zero, a huge value is no interval
		s.interval = okv ? clamp(f2u32(iv), 1, 86400) : 1
		hv, okh := source_get(s, "host")
		s.label = okh ? hv : strings.clone(addr, a)
	} else {
		if host_arg != nil {
			eprintf("vitals: cannot connect to %s\n", addr)
			return .Connect
		}
		s.names = local_names(cfg.data_dir, a)
		s.interval = cfg.interval
		hb: [256]u8
		s.label = tprintf_a(a, "%s (files; open hour not included)", hostname(hb[:]))
		ib := strings.builder_make(a)
		strings.write_string(&ib, tprintf("baseline_watts=%s\npsu_efficiency=%s\ncurrency=%s\n", fmt_float(cfg.baseline_watts, -1), fmt_float(cfg.psu_efficiency, -1), cfg.currency))
		if p, okp := cfg.price_per_kwh.?; okp do strings.write_string(&ib, tprintf("price_per_kwh=%s\n", fmt_float(p, -1)))
		s.info_text = strings.to_string(ib)
	}
	return .None
}

tprintf_a :: proc(a: mem.Allocator, format: string, args: ..any) -> string {
	return strings.clone(tprintf(format, ..args), a)
}

source_destroy :: proc(s: ^Source) {
	if cn, ok := &s.conn.?; ok do conn_destroy(cn)
	vmem.arena_destroy(&s.arena)
}

info_get :: proc(text: string, key: string) -> (string, bool) {
	it := text
	for line in strings.split_iterator(&it, "\n") {
		eq := strings.index_byte(line, '=')
		if eq < 0 do continue
		if line[:eq] == key do return line[eq + 1:], true
	}
	return "", false
}

source_get :: proc(s: ^Source, key: string) -> (string, bool) {
	return info_get(s.info_text, key)
}

source_num :: proc(s: ^Source, key: string) -> (n: f64, ok: bool) {
	v := source_get(s, key) or_return
	return parse_float(v)
}

source_params :: proc(s: ^Source) -> Energy_Params {
	b, okb := source_num(s, "baseline_watts")
	p, okp := source_num(s, "psu_efficiency")
	return {baseline_watts = okb ? b : 30, psu_efficiency = okp ? p : 0.9}
}

// Query buckets; the frame lives in a.
source_query :: proc(s: ^Source, a: mem.Allocator, names: []string, start: i64, end: i64, step: u32) -> (RFrame, Report_Error) {
	if cn, ok := &s.conn.?; ok {
		b := buf_make(context.temp_allocator)
		encode_query(&b, start, end, step, names)
		if !conn_send(cn, buf_items(&b)) do return {}, .Protocol
		payload, err := conn_await(cn, a, RESP_RESULT, 60_000)
		if err == .Server_Error do return {}, .Server_Error
		if err != .None do return {}, .Protocol
		f, okf := decode_result(a, payload)
		// callers index series by position: a daemon must answer every name
		if !okf || len(f.series) != len(names) do return {}, .Corrupt
		return f, .None
	}
	// the daemon's limits: a huge --since must not allocate gigabytes
	if e := query_error(check_query(start, end, step, names)); e != .None do return {}, e
	tier := pick_tier(&s.cfg.tiers, start, step, now())
	res := new_result(names, start, end, step, tier.name)
	defer result_destroy(&res)
	query_files(s.cfg.data_dir, tier, &res)
	return to_frame(a, &res), .None
}

source_jobs_json :: proc(s: ^Source, a: mem.Allocator, since: i64) -> (string, Report_Error) {
	if cn, ok := &s.conn.?; ok {
		b: [13]u8
		put_u32(b[0:4], 9)
		b[4] = 'j'
		for i in 0 ..< 8 do b[5 + i] = u8(u64(since) >> (8 * uint(i)))
		if !conn_send(cn, b[:]) do return "", .Protocol
		payload, err := conn_await(cn, a, RESP_JOBS, 30_000)
		if err == .Server_Error do return "", .Server_Error
		if err != .None do return "", .Protocol
		return string(payload), .None
	}
	out := buf_make(a)
	buf_string(&out, "{\"live\":[],\"done\":[")
	append_summaries(tprintf("%s/jobs", s.cfg.data_dir), since, &out)
	buf_string(&out, "]}")
	return string(buf_items(&out)), .None
}

to_frame :: proc(a: mem.Allocator, res: ^Result) -> RFrame {
	f := RFrame {
		start  = res.start,
		step   = res.step,
		nb     = u32(res.nb),
		tier   = strings.clone(res.tier, a),
		series = make([]RSeries, len(res.series), a),
	}
	for sr, i in res.series {
		fs := &f.series[i]
		fs^ = RSeries{name = strings.clone(sr.name, a), scale = sr.scale == 0 ? 1 : sr.scale, b = make([]Bucket, res.nb, a)}
		for ag, k in sr.aggs {
			if ag.n == 0 {
				fs.b[k] = {0, NONE, NONE, NONE}
			} else {
				fs.b[k] = {i32(min(ag.n, i64(max(i32)))), clamp32(ag.min), clamp32(round_i64(ag.sum / f64(ag.n))), clamp32(ag.max)}
			}
		}
	}
	return f
}

// Series names from the newest raw chunks (no daemon running).
@(private = "file")
local_names :: proc(root: string, a: mem.Allocator) -> []string {
	dir := strings.clone(tier_dir(root, "raw"), context.temp_allocator)
	starts := list_chunks(dir, context.temp_allocator)
	list := make([dynamic]string, a)
	i := len(starts)
	seen := 0
	for i > 0 && seen < 3 {
		seen += 1
		i -= 1
		data, err := read_chunk(dir, starts[i], context.temp_allocator)
		if err != .None do continue
		cr, ok := chunk_open(data)
		if !ok do continue
		for {
			e, more, ok2 := chunk_next(&cr)
			if !ok2 || !more do break
			dup := false
			for n in list do dup = dup || n == e.name
			if !dup do append(&list, strings.clone(e.name, a))
		}
	}
	return list[:]
}

real_value :: proc(v: i32, scale: u32) -> f64 {
	return f64(v) / f64(max(scale, 1))
}

pick_step :: proc(interval_in: u32, span: i64, cap_: int) -> u32 {
	interval := max(interval_in, 1)
	per := div_floor(sat_add(span, i64(cap_) - 1), i64(cap_))
	// at most a year per bucket (a span of thousands of years is not data)
	step := u32(clamp(per, i64(interval), max(365 * 86400, i64(interval))))
	if step > 60 {
		step = (step + 59) / 60 * 60
	} else {
		step = (step + interval - 1) / interval * interval
	}
	return step
}

fmt_time :: proc(t: i64) -> string {
	return fmt_local(t)
}

@(private = "file")
parse_since :: proc(args_since: Maybe(string), default: string) -> (i64, bool) {
	txt := args_since.? or_else default
	if t, ok := parse_time(txt, now()); ok do return t, true
	d, ok := parse_duration(txt)
	if !ok {
		eprintf("vitals: bad --since '%s' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n", txt)
		return 0, false
	}
	return now() - d, true
}

@(private = "file")
json_num :: proc(out: ^Out, v: Maybe(f64)) {
	if x, ok := v.?; ok {
		if !math.is_nan(x) && !math.is_inf(x) do out_write(out, fmt_float(x, 3))
		else do out_write(out, "null")
	} else {
		out_write(out, "null")
	}
}

json_str_buf :: proc(b: ^Buf, s: string) {
	buf_byte(b, '"')
	for i in 0 ..< len(s) {
		ch := s[i]
		switch ch {
		case '"':
			buf_string(b, "\\\"")
		case '\\':
			buf_string(b, "\\\\")
		case '\n':
			buf_string(b, "\\n")
		case '\r':
			buf_string(b, "\\r")
		case '\t':
			buf_string(b, "\\t")
		case 0 ..= 8, 11, 12, 14 ..= 31:
			buf_string(b, tprintf("\\u%04x", ch))
		case:
			buf_byte(b, ch)
		}
	}
	buf_byte(b, '"')
}

@(private = "file")
json_str :: proc(out: ^Out, s: string) {
	b := buf_make(context.temp_allocator)
	json_str_buf(&b, s)
	out_write(out, string(buf_items(&b)))
}

// ---------------------------------------------------------------- summary

@(private = "file")
Stats :: struct {
	name:  string,
	unit:  string,
	avg:   f64,
	p5:    f64,
	p50:   f64,
	p95:   f64,
	max:   f64,
	thr:   Maybe(f64),
	above: Maybe(f64),
}

@(private = "file")
quantile :: proc(v: []f64, p: f64) -> f64 {
	idx := int(roundf(p * f64(len(v) - 1)))
	return v[idx]
}

@(private = "file")
compute_stats :: proc(s: ^RSeries) -> (Stats, bool) {
	vals := make([dynamic]f64, context.temp_allocator)
	sum: f64 = 0
	n: f64 = 0
	mx := math.inf_f64(-1)
	thr, has_thr := default_threshold(s.name)
	above: f64 = 0
	for bk in s.b {
		if bk.n <= 0 do continue
		v := real_value(bk.avg, s.scale)
		w := f64(bk.n)
		append(&vals, v)
		sum += v * w
		n += w
		mx = max(mx, real_value(bk.max, s.scale))
		if has_thr && v > thr do above += w
	}
	if len(vals) == 0 do return {}, false
	slice.sort(vals[:])
	st := Stats {
		name = s.name,
		unit = unit_suffix(unit_of(s.name)),
		avg  = sum / n,
		p5   = quantile(vals[:], 0.05),
		p50  = quantile(vals[:], 0.5),
		p95  = quantile(vals[:], 0.95),
		max  = mx,
	}
	if has_thr {
		st.thr = thr
		st.above = 100 * above / n
	}
	return st, true
}

@(private = "file")
summary_wanted :: proc(name: string) -> bool {
	return !strings.has_prefix(name, "c.")
}

@(private = "file")
EnergyStats :: struct {
	kwh:       f64,
	covered_s: f64,
	avg_w:     f64,
	idle_w:    Maybe(f64),
	method:    Maybe(Energy_Method),
}

FrameLook :: struct {
	f: ^RFrame,
	i: int,
}

frame_look_get :: proc(ctx: rawptr, name: string) -> (f64, bool) {
	l := cast(^FrameLook)ctx
	s := rframe_find(l.f, name)
	if s == nil do return 0, false
	bk := s.b[l.i]
	if bk.n <= 0 do return 0, false
	return real_value(bk.avg, s.scale), true
}

@(private = "file")
compute_energy :: proc(src: ^Source, a: mem.Allocator, start: i64, end: i64, step: u32) -> EnergyStats {
	inputs := make([dynamic]string, context.temp_allocator)
	energy_inputs(src.names, &inputs)
	es: EnergyStats
	if len(inputs) == 0 do return es
	f, qe := source_query(src, a, inputs[:], start, end, step)
	if qe != .None do return es
	ws := make([dynamic]f64, context.temp_allocator)
	p := source_params(src)
	j: f64 = 0
	for i in 0 ..< int(f.nb) {
		n: i32 = 0
		for s in f.series do n = max(n, s.b[i].n)
		if n <= 0 do continue
		fl := FrameLook{&f, i}
		wl, okw := wall_power({&fl, frame_look_get}, src.names, p)
		if !okw do continue
		es.method = wl.method
		secs := f64(n) * f64(src.interval)
		covered := min(secs, f64(step))
		j += wl.w * covered
		es.covered_s += covered
		append(&ws, wl.w)
	}
	es.kwh = j / 3.6e6
	if es.covered_s > 0 do es.avg_w = j / es.covered_s
	if len(ws) > 0 {
		slice.sort(ws[:])
		es.idle_w = ws[int(roundf(0.05 * f64(len(ws) - 1)))]
	}
	return es
}

cmd_summary :: proc(cfg: ^Config, host: Maybe(string), since_arg: Maybe(string), as_json: bool) -> Report_Error {
	src: Source
	if e := source_open(&src, cfg, host); e != .None do return e
	defer source_destroy(&src)
	now := now()
	start_raw, ok := parse_since(since_arg, "7d")
	if !ok do return .Bad_Args
	span := now - start_raw
	step := pick_step(src.interval, span, MAX_BUCKETS)
	start := start_raw - (start_raw %% i64(step))
	stats := make([dynamic]Stats)
	defer delete(stats)
	qa: vmem.Arena
	if vmem.arena_init_growing(&qa) != nil do return .Protocol
	defer vmem.arena_destroy(&qa)
	sa := src_alloc(&src)
	tier := ""
	coverage: f64 = 0
	for name in src.names {
		if !summary_wanted(name) do continue
		vmem.arena_free_all(&qa)
		f, qe := source_query(&src, vmem.arena_allocator(&qa), {name}, start, now, step)
		if qe != .None do return qe
		tier = strings.clone(f.tier, sa)
		if name == "cpu" {
			n: f64 = 0
			for bk in f.series[0].b do if bk.n > 0 do n += f64(bk.n)
			per_bucket := f64(step) / f64(src.interval)
			coverage = 100 * n / (per_bucket * f64(f.nb))
		}
		st, okst := compute_stats(&f.series[0])
		if !okst do continue
		st.name = strings.clone(st.name, sa)
		append(&stats, st)
		free_all(context.temp_allocator)
	}
	vmem.arena_free_all(&qa)
	es := compute_energy(&src, vmem.arena_allocator(&qa), start, now, step)
	price, has_price := source_num(&src, "price_per_kwh")
	cur, okc := source_get(&src, "currency")
	if !okc do cur = "$"
	out := out_make()
	defer out_destroy(&out)
	if as_json {
		out_write(&out, "{\"host\":")
		json_str(&out, src.label)
		out_printf(&out, ",\"start\":%d,\"end\":%d,\"step\":%d,\"tier\":", start, now, step)
		json_str(&out, tier)
		out_write(&out, ",\"coverage_pct\":")
		json_num(&out, coverage)
		out_write(&out, ",\"series\":[")
		for s, i in stats {
			if i > 0 do out_write(&out, ",")
			out_write(&out, "{\"name\":")
			json_str(&out, s.name)
			out_write(&out, ",\"unit\":")
			json_str(&out, s.unit)
			out_write(&out, ",\"avg\":")
			json_num(&out, s.avg)
			out_write(&out, ",\"p5\":")
			json_num(&out, s.p5)
			out_write(&out, ",\"p50\":")
			json_num(&out, s.p50)
			out_write(&out, ",\"p95\":")
			json_num(&out, s.p95)
			out_write(&out, ",\"max\":")
			json_num(&out, s.max)
			out_write(&out, ",\"threshold\":")
			json_num(&out, s.thr)
			out_write(&out, ",\"above_pct\":")
			json_num(&out, s.above)
			out_write(&out, "}")
		}
		out_write(&out, "],\"energy\":{\"kwh\":")
		json_num(&out, es.kwh)
		out_write(&out, ",\"avg_w\":")
		json_num(&out, es.avg_w)
		out_write(&out, ",\"covered_s\":")
		json_num(&out, es.covered_s)
		out_write(&out, ",\"cost\":")
		json_num(&out, has_price ? Maybe(f64)(es.kwh * price) : nil)
		out_write(&out, ",\"currency\":")
		json_str(&out, cur)
		out_write(&out, ",\"idle_w\":")
		json_num(&out, es.idle_w)
		out_write(&out, ",\"idle_kwh_year\":")
		iw, has_iw := es.idle_w.?
		json_num(&out, has_iw ? Maybe(f64)(iw * 8.766) : nil)
		out_write(&out, ",\"idle_cost_year\":")
		json_num(&out, has_iw && has_price ? Maybe(f64)(iw * 8.766 * price) : nil)
		out_write(&out, ",\"method\":")
		m, has_m := es.method.?
		json_str(&out, has_m ? tprintf("%v", m) : "none")
		out_write(&out, "}}\n")
		return .None
	}
	out_printf(&out, "%s  ·  %s → %s  ·  coverage %s%%  ·  %s tier, %ds buckets\n\n", src.label, fmt_time(start), fmt_time(now), fmt_float(coverage, 1), tier, step)
	out_printf(&out, "%-18s %6s %9s %9s %9s %9s %9s  %s\n", "series", "unit", "avg", "p5", "p50", "p95", "max", "time above")
	for s in stats {
		above := ""
		if p, okp := s.above.?; okp do above = tprintf("%s%% >%s", lpad(fmt_float(p, 1), 5), fmt_float(s.thr.?, -1))
		out_printf(&out, "%-18s %6s %s %s %s %s %s  %s\n", s.name, s.unit, lpad(fmt_float(s.avg, 1), 9), lpad(fmt_float(s.p5, 1), 9), lpad(fmt_float(s.p50, 1), 9), lpad(fmt_float(s.p95, 1), 9), lpad(fmt_float(s.max, 1), 9), above)
	}
	out_write(&out, "\n")
	if m, okm := es.method.?; okm {
		out_printf(&out, "energy   %s kWh over %s h  ·  avg %s W  ·  %s\n", fmt_float(es.kwh, 2), fmt_float(es.covered_s / 3600, 1), fmt_float(es.avg_w, 0), method_text(m))
		if has_price do out_printf(&out, "cost     %s%s at %s%s/kWh\n", cur, fmt_float(es.kwh * price, 2), cur, fmt_float(price, -1))
		if w, okw := es.idle_w.?; okw {
			out_printf(&out, "idle     floor (p5) %s W  ·  %s kWh/year", fmt_float(w, 0), fmt_float(w * 8.766, 0))
			if has_price do out_printf(&out, "  ·  %s%s/year", cur, fmt_float(w * 8.766 * price, 0))
			out_write(&out, "\n")
		}
	} else {
		out_write(&out, "energy   no power series recorded\n")
	}
	return .None
}

// ---------------------------------------------------------------- jobs

@(private = "file")
JobRow :: struct {
	key:         string,
	count:       int,
	live:        int,
	wall:        f64,
	res_core_s:  f64,
	used_core_s: f64,
	p95_max:     f64,
	mem_peak:    f64,
	res_mem:     f64,
	vram_peak:   f64,
	gpu_s:       f64,
	wh:          f64,
	last_end:    f64,
}

jstr :: proc(o: json.Object, key: string) -> string {
	v, ok := o[key]
	if !ok do return ""
	if s, ok2 := v.(json.String); ok2 do return string(s)
	return ""
}

jnum :: proc(o: json.Object, key: string) -> f64 {
	v, ok := o[key]
	if !ok do return 0
	#partial switch x in v {
	case json.Integer:
		return f64(x)
	case json.Float:
		return f64(x)
	}
	return 0
}

// Group the daemon's J reply into rows. The reply comes from the socket or
// the network: anything but a JSON object is Corrupt.
job_rows :: proc(a: mem.Allocator, text: string, key_field: Maybe(string)) -> ([dynamic]JobRow, Report_Error) {
	v, perr := json.parse_string(text, json.DEFAULT_SPECIFICATION, true, a)
	if perr != .None do return nil, .Corrupt
	root, isobj := v.(json.Object)
	if !isobj do return nil, .Corrupt
	rows := make([dynamic]JobRow, a)
	{
		for part in ([2]string{"live", "done"}) {
			arrv, oka := root[part]
			if !oka do continue
			arr, isarr := arrv.(json.Array)
			if !isarr do continue
			for ov in arr {
				m, ism := ov.(json.Object)
				if !ism do continue
				kf, haskf := key_field.?
				key := haskf ? jstr(m, kf) : jstr(m, "lease")
				row: ^JobRow = nil
				if haskf {
					for &r in rows do if r.key == key do row = &r
				}
				if row == nil {
					append(&rows, JobRow{key = !haskf && len(jstr(m, "label")) > 0 ? jstr(m, "label") : key})
					row = &rows[len(rows) - 1]
				}
				r := row
				wall := jnum(m, "wall")
				r.count += 1
				if part == "live" do r.live += 1
				r.wall += wall
				r.res_core_s += jnum(m, "res_cores") * wall
				r.used_core_s += jnum(m, "cores_avg") * wall
				r.p95_max = max(r.p95_max, jnum(m, "cores_p95"))
				r.mem_peak = max(r.mem_peak, jnum(m, "mem_peak"))
				r.res_mem = max(r.res_mem, jnum(m, "res_mem"))
				r.vram_peak = max(r.vram_peak, jnum(m, "vram_peak"))
				r.gpu_s += jnum(m, "gpu_active_s")
				r.wh += jnum(m, "e_wh")
				_, has_end := m["end"]
				r.last_end = max(r.last_end, has_end ? jnum(m, "end") : f64(now()))
			}
		}
	}
	return rows, .None
}

// Why `vitals jobs` lists nothing: tracking off (info jobs=0), agent-coord not
// installed (the answer's agent_coord is false), or no jobs.
@(private = "file")
no_jobs_note :: proc(a: mem.Allocator, text: string, jobs_info: string, has_info: bool) -> string {
	if has_info && jobs_info == "0" do return JOBS_MSG_OFF
	v, perr := json.parse_string(text, json.DEFAULT_SPECIFICATION, true, a)
	if perr == .None {
		if obj, ok := v.(json.Object); ok {
			if ac, isb := obj["agent_coord"].(json.Boolean); isb && !ac do return JOBS_MSG_NO_AGENT_COORD
		}
	}
	return "no agent-coord jobs in this period"
}

cmd_jobs :: proc(cfg: ^Config, host: Maybe(string), since_arg: Maybe(string), by: Maybe(string), as_json: bool) -> Report_Error {
	src: Source
	if e := source_open(&src, cfg, host); e != .None do return e
	defer source_destroy(&src)
	since, ok := parse_since(since_arg, "7d")
	if !ok do return .Bad_Args
	arena: vmem.Arena
	if vmem.arena_init_growing(&arena) != nil do return .Protocol
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	text, je := source_jobs_json(&src, a, since)
	if je != .None do return je
	out := out_make()
	defer out_destroy(&out)
	if as_json && by == nil {
		out_write(&out, text)
		out_write(&out, "\n")
		return .None
	}
	key_field: Maybe(string)
	if b, okb := by.?; okb {
		switch b {
		case "label", "as", "repo":
			key_field = b
		case "agent", "requester":
			key_field = "as"
		case:
			eprintf("vitals: --by takes label, as (requester) or repo\n")
			return .Bad_Args
		}
	}
	rows, re := job_rows(a, text, key_field)
	if re != .None do return re
	slice.stable_sort_by(rows[:], proc(x, y: JobRow) -> bool {return x.wh > y.wh})
	price, has_price := source_num(&src, "price_per_kwh")
	cur, okc := source_get(&src, "currency")
	if !okc do cur = "$"
	if as_json {
		out_write(&out, "[")
		for r, i in rows {
			if i > 0 do out_write(&out, ",")
			out_write(&out, "{\"key\":")
			json_str(&out, r.key)
			out_printf(
				&out,
				",\"jobs\":%d,\"live\":%d,\"wall_s\":%s,\"reserved_core_h\":%s,\"used_core_h\":%s,\"cores_p95_max\":%s,\"mem_peak\":%s,\"res_mem\":%s,\"vram_peak\":%s,\"gpu_active_s\":%s,\"wh\":%s,\"cost\":",
				r.count,
				r.live,
				fmt_float(r.wall, 0),
				fmt_float(r.res_core_s / 3600, 2),
				fmt_float(r.used_core_s / 3600, 2),
				fmt_float(r.p95_max, 2),
				fmt_float(r.mem_peak, 0),
				fmt_float(r.res_mem, 0),
				fmt_float(r.vram_peak, 0),
				fmt_float(r.gpu_s, 0),
				fmt_float(r.wh, 2),
			)
			json_num(&out, has_price ? Maybe(f64)(r.wh / 1000 * price) : nil)
			out_write(&out, "}")
		}
		out_write(&out, "]\n")
		return .None
	}
	kf, haskf := key_field.?
	out_printf(&out, "%s  ·  jobs since %s%s\n\n", src.label, fmt_time(since), src.conn == nil ? " (finished jobs only)" : "")
	out_printf(&out, "%-30s %4s %8s %13s %5s %15s %7s %6s %9s %8s\n", haskf ? kf : "job", "n", "wall", "core-h used/res", "p95", "mem peak/res", "vram", "gpu-h", "energy", "cost")
	for r in rows {
		key := len(r.key) == 0 ? "(none)" : (len(r.key) > 30 ? r.key[:30] : r.key)
		out_printf(
			&out,
			"%-30s %4d %8s %13s %s %15s %7s %s %9s %8s%s\n",
			key,
			r.count,
			fmt_dur(r.wall),
			tprintf("%s/%s", fmt_float(r.used_core_s / 3600, 1), fmt_float(r.res_core_s / 3600, 1)),
			lpad(fmt_float(r.p95_max, 1), 5),
			tprintf("%s/%s", fmt_bytes_pos(r.mem_peak), r.res_mem > 0 ? fmt_bytes_pos(r.res_mem) : "-"),
			r.vram_peak > 0 ? fmt_bytes_pos(r.vram_peak) : "-",
			lpad(fmt_float(r.gpu_s / 3600, 1), 6),
			tprintf("%sWh", fmt_float(r.wh, 1)),
			has_price ? tprintf("%s%s", cur, fmt_float(r.wh / 1000 * price, 2)) : "-",
			r.live > 0 ? "  (running)" : "",
		)
	}
	if len(rows) == 0 {
		ji, jok := source_get(&src, "jobs")
		out_printf(&out, "%s\n", no_jobs_note(a, text, ji, jok))
	}
	return .None
}

fmt_dur :: proc(s_in: f64) -> string {
	s := u64(max(s_in, 0))
	if s < 3600 do return tprintf("%dm%02ds", s / 60, s % 60)
	if s < 86400 * 2 do return tprintf("%dh%02dm", s / 3600, s % 3600 / 60)
	return tprintf("%dd%02dh", s / 86400, s % 86400 / 3600)
}

@(private = "file")
fmt_bytes_pos :: proc(n: f64) -> string {
	return human_bytes(max(n, 0))
}

// ---------------------------------------------------------------- export

cmd_export :: proc(cfg: ^Config, host: Maybe(string), since_arg: Maybe(string), until_arg: Maybe(string), step_arg: Maybe(string), series_arg: Maybe(string), with_wall: bool) -> Report_Error {
	src: Source
	if e := source_open(&src, cfg, host); e != .None do return e
	defer source_destroy(&src)
	start_raw, ok := parse_since(since_arg, "1d")
	if !ok do return .Bad_Args
	end := now()
	if u, oku := until_arg.?; oku {
		t, okt := parse_time(u, now())
		if !okt do return .Bad_Args
		end = t
	}
	if end <= start_raw do return .Bad_Args
	// the store cannot hold times outside ±2^62 s; refusing them here keeps
	// the bucket arithmetic below from overflowing
	if !sane_time(start_raw) || !sane_time(end) do return .Bad_Args
	span := end - start_raw
	step: u32
	if sarg, oks := step_arg.?; oks {
		d, okd := parse_duration(sarg)
		if !okd || d < 0 || d > i64(max(u32)) do return .Bad_Args
		step = u32(d)
	} else {
		step = pick_step(src.interval, span, 200_000)
	}
	step = max(step, src.interval)
	if div_floor(span, i64(step)) > 200_000 do step = pick_step(src.interval, span, 200_000)
	start := start_raw - (start_raw %% i64(step))
	// before the columns are allocated (daemon or not)
	if e := query_error(check_query(start, end, step, {})); e != .None do return e
	names := make([dynamic]string)
	defer delete(names)
	if list, okl := series_arg.?; okl {
		for n in strings.split(list, ",", context.temp_allocator) do if len(n) > 0 do append(&names, n)
	} else {
		for n in src.names do if summary_wanted(n) do append(&names, n)
	}
	arena: vmem.Arena
	if vmem.arena_init_growing(&arena) != nil do return .Protocol
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	// each column's answer (payload and decoded frame) lives in its own
	// arena, reset after the column is copied out: only the columns stay
	qa: vmem.Arena
	if vmem.arena_init_growing(&qa) != nil do return .Protocol
	defer vmem.arena_destroy(&qa)
	nb := int(div_floor(end - start + i64(step) - 1, i64(step)))
	cols := make([][]f64, len(names), a)
	for n, ci in names {
		col := make([]f64, nb, a)
		for &x in col do x = math.nan_f64()
		vmem.arena_free_all(&qa)
		f, qe := source_query(&src, vmem.arena_allocator(&qa), {n}, start, end, step)
		if qe != .None do return qe
		s := &f.series[0]
		for bk, i in s.b do if bk.n > 0 && i < nb do col[i] = real_value(bk.avg, s.scale)
		cols[ci] = col
	}
	wall_col: []f64
	if with_wall {
		inputs := make([dynamic]string, context.temp_allocator)
		energy_inputs(src.names, &inputs)
		if len(inputs) > 0 {
			vmem.arena_free_all(&qa)
			f, qe := source_query(&src, vmem.arena_allocator(&qa), inputs[:], start, end, step)
			if qe != .None do return qe
			wc := make([]f64, nb, a)
			for &x in wc do x = math.nan_f64()
			p := source_params(&src)
			for i in 0 ..< min(nb, int(f.nb)) {
				fl := FrameLook{&f, i}
				if w, okw := wall_power({&fl, frame_look_get}, src.names, p); okw do wc[i] = w.w
			}
			wall_col = wc
		}
	}
	out := out_make()
	defer out_destroy(&out)
	out_write(&out, "time,unix")
	for n in names do out_printf(&out, ",%s", n)
	if wall_col != nil do out_write(&out, ",wall_w")
	out_write(&out, "\n")
	for i in 0 ..< nb {
		any := false
		for col in cols do any = any || !math.is_nan(col[i])
		if !any do continue
		t := start + i64(i) * i64(step)
		tm := local_tm(t)
		// written straight into the output buffer: no formatting call or
		// temporary string per cell
		ob := &out.buf
		append_int(ob, i64(tm.tm_year) + 1900, 4)
		append(ob, '-')
		append_int(ob, i64(tm.tm_mon) + 1, 2)
		append(ob, '-')
		append_int(ob, i64(tm.tm_mday), 2)
		append(ob, 'T')
		append_int(ob, i64(tm.tm_hour), 2)
		append(ob, ':')
		append_int(ob, i64(tm.tm_min), 2)
		append(ob, ':')
		append_int(ob, i64(tm.tm_sec), 2)
		append(ob, ',')
		append_int(ob, t)
		for col in cols {
			append(ob, ',')
			if !math.is_nan(col[i]) do append_float(ob, col[i])
		}
		if wall_col != nil {
			append(ob, ',')
			if !math.is_nan(wall_col[i]) do append(ob, fmt_float(wall_col[i], 1))
		}
		out_write(&out, "\n")
		if i % 4096 == 0 do free_all(context.temp_allocator)
	}
	return .None
}
