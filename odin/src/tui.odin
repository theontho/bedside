// `vitals` TUI: the btop-style view (btop.odin), the classic view
// (tui_classic.odin), history zoom and scrollback from the daemon's rollups,
// a jobs view, a fleet view, host switching with a per-host cache, and
// automatic reconnection. Without a local daemon it samples this machine
// itself until the daemon answers again. `--dump WxH` renders one frame as text.
package vitals

import "base:runtime"
import "core:c"
import "core:math"
import "core:mem"
import "core:strings"
import "core:sys/posix"

TUI_MAX_GPUS :: 4
TUI_ZMAX :: 2048

tui_blocks := [9]rune{' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588}

// Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names and
// addresses; 2 also hides hardware identity (CPU/GPU models, disk names).
tui_privacy := 0
tui_quit := false
tui_wake_fd: posix.FD = -1

// ---------------------------------------------------------------- formatting

ulen :: proc(s: string) -> int {return strings.rune_count(s)}

// The first n codepoints of s (labels cut to a column width without
// splitting a UTF-8 sequence; a sequence cut short at the end is dropped).
ucut :: proc(s: string, n: int) -> string {
	k := 0
	i := 0
	for i < len(s) && k < n {
		b := s[i]
		l := b < 0x80 ? 1 : b >= 0xF0 ? 4 : b >= 0xE0 ? 3 : b >= 0xC0 ? 2 : 1
		if i + l > len(s) do break
		i += l
		k += 1
	}
	return s[:i]
}

ff :: proc(v: f64, prec: int) -> string {return fmt_float(v, prec)}

pct_color :: proc(p: Maybe(f64)) -> Style {
	v, ok := p.?
	if !ok do return ST_DIM
	if v >= 85 do return st_fgc(.Red)
	if v >= 60 do return st_fgc(.Yellow)
	return st_fgc(.Green)
}

// "1.2G", "340K", "12B" with an optional suffix ("/s").
human :: proc(n_in: f64, suffix: string) -> string {
	n := n_in
	units := [5]string{"B", "K", "M", "G", "T"}
	for u, i in units {
		if abs(n) < 1000 || i == len(units) - 1 {
			if i == 0 do return tprintf("%sB%s", ff(n, 0), suffix)
			if abs(n) < 100 do return tprintf("%s%s%s", ff(n, 1), u, suffix)
			return tprintf("%s%s%s", ff(n, 0), u, suffix)
		}
		n /= 1024
	}
	return "?"
}

watts_str :: proc(w: f64) -> string {
	if w < 10 do return tprintf("%sW", ff(w, 1))
	return tprintf("%sW", ff(w, 0))
}

// real, or "prefix N" when privacy is at least level.
masked :: proc(level: int, prefix: string, n: int, real: string) -> string {
	if tui_privacy < level do return real
	return tprintf("%s%d", prefix, n)
}

or0 :: proc(m: Maybe(f64)) -> f64 {return m.? or_else 0}

// ---------------------------------------------------------------- directory

// The daemon's series directory and the current values (scaled integers).
Tui_Dir :: struct {
	arena:  mem.Dynamic_Arena,
	names:  []string,
	scales: []u32,
	vals:   []i64,
	idx:    map[string]int,
}

dir_new :: proc() -> ^Tui_Dir {
	d := new(Tui_Dir)
	mem.dynamic_arena_init(&d.arena)
	return d
}

dir_free :: proc(d: ^Tui_Dir) {
	if d == nil do return
	mem.dynamic_arena_destroy(&d.arena)
	free(d)
}

dir_reset :: proc(d: ^Tui_Dir, n: int) {
	mem.dynamic_arena_free_all(&d.arena)
	a := mem.dynamic_arena_allocator(&d.arena)
	d.names = make([]string, n, a)
	d.scales = make([]u32, n, a)
	d.vals = make([]i64, n, a)
	for &v in d.vals do v = MISSING
	d.idx = make(map[string]int, max(n, 1), a)
}

dir_set :: proc(d: ^Tui_Dir, i: int, name: string, scale: u32) {
	a := mem.dynamic_arena_allocator(&d.arena)
	d.names[i] = strings.clone(name, a)
	d.scales[i] = scale == 0 ? 1 : scale
	d.idx[d.names[i]] = i
}

dir_get :: proc(d: ^Tui_Dir, name: string) -> Maybe(f64) {
	i, ok := d.idx[name]
	if !ok do return nil
	v := d.vals[i]
	if v == MISSING do return nil
	return f64(v) / f64(d.scales[i])
}

dir_has :: proc(d: ^Tui_Dir, name: string) -> bool {
	_, ok := d.idx[name]
	return ok
}

// ---------------------------------------------------------------- info

// The daemon's "key=value" info lines.
Tui_Info :: struct {
	buf: [8192]u8,
	len: int,
}

tinfo_set :: proc(i: ^Tui_Info, text: string) {
	i.len = copy(i.buf[:], text)
}

tinfo_text :: proc(i: ^Tui_Info) -> string {return string(i.buf[:i.len])}

tinfo_get :: proc(i: ^Tui_Info, key: string) -> (string, bool) {
	rest := tinfo_text(i)
	for line in strings.split_iterator(&rest, "\n") {
		eq := strings.index_byte(line, '=')
		if eq < 0 do continue
		if line[:eq] == key do return line[eq + 1:], true
	}
	return "", false
}

tinfo_or :: proc(i: ^Tui_Info, key: string, def: string) -> string {
	v, ok := tinfo_get(i, key)
	return ok ? v : def
}

tinfo_num :: proc(i: ^Tui_Info, key: string) -> Maybe(f64) {
	s, ok := tinfo_get(i, key)
	if !ok do return nil
	v, ok2 := parse_float(s)
	if !ok2 || math.is_nan(v) || math.is_inf(v) do return nil
	return v
}

// ---------------------------------------------------------------- lookups

// A value lookup: the current directory, or one bucket of a query result.
Look :: struct {
	d: ^Tui_Dir,
	f: ^RFrame,
	i: int,
}

look_get :: proc(l: Look, name: string) -> Maybe(f64) {
	if l.d != nil do return dir_get(l.d, name)
	s := rframe_find(l.f, name)
	if s == nil do return nil
	bk := s.b[l.i]
	if bk.n == 0 do return nil
	return f64(bk.avg) / f64(s.scale == 0 ? 1 : s.scale)
}

// ---------------------------------------------------------------- tracks

// Per-series histories for the btop view's small graphs (per core, per
// disk, temperatures, memory kinds), live and zoomed.
Tracks :: struct {
	names:   [dynamic]string,
	hist:    [dynamic]Hist,
	z:       [dynamic][]f32,
	z_arena: mem.Dynamic_Arena,
	idx:     map[string]int,
}

tracks_new :: proc() -> ^Tracks {
	t := new(Tracks)
	mem.dynamic_arena_init(&t.z_arena)
	return t
}

tracks_free :: proc(t: ^Tracks) {
	if t == nil do return
	tracks_clear(t)
	delete(t.names)
	delete(t.hist)
	delete(t.z)
	delete(t.idx)
	mem.dynamic_arena_destroy(&t.z_arena)
	free(t)
}

tracks_clear :: proc(t: ^Tracks) {
	for n in t.names do delete(n)
	clear(&t.names)
	clear(&t.hist)
	clear(&t.z)
	clear(&t.idx)
	mem.dynamic_arena_free_all(&t.z_arena)
}

@(private = "file")
is_digit :: proc(ch: u8) -> bool {return ch >= '0' && ch <= '9'}

tracks_wanted :: proc(name: string) -> bool {
	if has_prefix(name, "c.") && len(name) > 2 && is_digit(name[2]) do return true
	if has_prefix(name, "d.") && has_suffix(name, ".u") do return true
	if has_prefix(name, "t.c.") || name == "t.cpu" do return true
	if len(name) > 2 && (name[0] == 'g' || name[0] == 'm') && is_digit(name[1]) && has_suffix(name, ".t") do return true
	if len(name) > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && is_digit(name[1]) && (has_suffix(name, ".mem") || has_suffix(name, ".vram") || has_suffix(name, ".gtt")) do return true
	switch name {
	case "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used":
		return true
	}
	return false
}

tracks_sync :: proc(t: ^Tracks, names: []string) {
	for name in names {
		if !tracks_wanted(name) || name in t.idx do continue
		own := strings.clone(name)
		append(&t.names, own)
		append(&t.hist, Hist{})
		append(&t.z, []f32{})
		t.idx[own] = len(t.names) - 1
	}
}

tracks_push :: proc(t: ^Tracks, look: Look) {
	for n, i in t.names do hist_push(&t.hist[i], look_get(look, n))
}

tracks_find :: proc(t: ^Tracks, name: string) -> (int, bool) {
	i, ok := t.idx[name]
	return i, ok
}

// ---------------------------------------------------------------- power, GPUs

Derived :: struct {
	cpu:   Maybe(f64),
	gpu:   [TUI_MAX_GPUS]Maybe(f64),
	watts: Maybe(f64),
	ram:   Maybe(f64), // % of memory used
	rx:    Maybe(f64), // bytes/s, physical interfaces
	tx:    Maybe(f64),
}

Power_Part :: struct {
	label: string,
	w:     Maybe(f64),
	limit: Maybe(f64),
}

Power :: struct {
	total: Maybe(f64),
	label: string,
	parts: [8]Power_Part,
	n:     int,
	note:  string,
}

@(private = "file")
power_add :: proc(p: ^Power, label: string, w: Maybe(f64), limit: Maybe(f64)) {
	if p.n < len(p.parts) {
		p.parts[p.n] = Power_Part{label, w, limit}
		p.n += 1
	}
}

Gpu_Kind :: enum {
	Nvidia,
	Amd,
	Apple,
}

Gpu_Desc :: struct {
	prefix: string,
	kind:   Gpu_Kind,
	name:   string,
}

gpus_of :: proc(info: ^Tui_Info, out: []Gpu_Desc) -> int {
	n := 0
	rest := tinfo_text(info)
	for line in strings.split_iterator(&rest, "\n") {
		if !has_prefix(line, "gpu.") do continue
		eq := strings.index_byte(line, '=')
		if eq < 0 do continue
		if n == len(out) do break
		pre := line[4:eq]
		if len(pre) == 0 do continue
		kind: Gpu_Kind = pre[0] == 'g' ? .Nvidia : pre[0] == 'a' ? .Amd : .Apple
		out[n] = Gpu_Desc{pre[:min(len(pre), 8)], kind, line[eq + 1:]}
		n += 1
	}
	return n
}

// Power breakdown from a host's info and a value lookup.
power_of :: proc(info: ^Tui_Info, look: Look) -> Power {
	p: Power
	if sysw, ok := look_get(look, "p.sys").?; ok {
		// macOS: whole machine from the battery controller
		power_add(&p, "CPU", look_get(look, "p.cpu"), nil)
		power_add(&p, "GPU", look_get(look, "p.gpu"), nil)
		if a, ok2 := look_get(look, "p.ane").?; ok2 && a > 0.05 do power_add(&p, "ANE", a, nil)
		if a, ok2 := look_get(look, "p.dram").?; ok2 do power_add(&p, "DRAM", a, nil)
		if a, ok2 := look_get(look, "p.display").?; ok2 && a > 0.05 do power_add(&p, "Display", a, nil)
		known: f64 = 0
		for pt in p.parts[:p.n] do known += or0(pt.w)
		if sysw - known > 0.05 do power_add(&p, "Other", sysw - known, nil)
		p.total = sysw
		p.label = "whole Mac"
		return p
	}
	if apu, ok := look_get(look, "p.apu").?; ok {
		gfx := look_get(look, "p.apu.gfx")
		power_add(&p, "CPU", look_get(look, "p.apu.cpu"), nil)
		if g, gok := gfx.?; gok {
			power_add(&p, "GPU", g, nil)
			power_add(&p, "SoC", look_get(look, "p.apu.soc"), nil)
		} else {
			power_add(&p, "GPU+SoC", look_get(look, "p.apu.soc"), nil)
		}
		p.total = apu
		p.label = "chip"
		return p
	}
	if cpuw, ok := look_get(look, "p.cpu").?; ok {
		power_add(&p, "CPU", cpuw, nil)
		power_add(&p, "GPU", look_get(look, "p.gpu"), nil)
		p.total = cpuw + or0(look_get(look, "p.gpu")) + or0(look_get(look, "p.ane"))
		p.label = "chip"
		return p
	}
	pkg := look_get(look, "p.pkg")
	power_add(&p, "CPU", pkg, nil)
	gsum: f64 = 0
	ng := 0
	gd: [TUI_MAX_GPUS]Gpu_Desc
	n := gpus_of(info, gd[:])
	for g in gd[:n] {
		w := look_get(look, tprintf("%s.pw", g.prefix))
		lim := look_get(look, tprintf("%s.pl", g.prefix))
		power_add(&p, "GPU", w, lim)
		if x, ok := w.?; ok {
			gsum += x
			ng += 1
		}
	}
	if pk, ok := pkg.?; ok && ng > 0 {
		p.total = pk + gsum
		p.label = "CPU+GPU"
	} else if ng > 0 {
		p.total = gsum
		p.label = "GPU only"
		p.note = tinfo_or(info, "note.rapl", "CPU power: RAPL is root-only (install vitals-rapl)")
	} else if pk2, ok2 := pkg.?; ok2 {
		p.total = pk2
		p.label = "CPU"
	}
	return p
}

// ---------------------------------------------------------------- app

Tui_Mode :: enum {
	Live,
	H1,
	D1,
	W1,
	Mo1,
}
tui_mode_span := [5]i64{0, 3600, 86400, 7 * 86400, 30 * 86400}
tui_mode_name := [5]string{"live", "1h", "1d", "1w", "1mo"}

Tui_Style :: enum {
	Classic,
	Btop,
}

Zoom_Data :: struct {
	n:     int,
	cpu:   [TUI_ZMAX]f32,
	gpu:   [TUI_MAX_GPUS][TUI_ZMAX]f32,
	watts: [TUI_ZMAX]f32,
	ram:   [TUI_ZMAX]f32,
	rx:    [TUI_ZMAX]f32,
	tx:    [TUI_ZMAX]f32,
	kwh:   f64,
	start: i64,
	end:   i64,
	tier:  [8]u8,
	tlen:  int,
}

TUI_MAX_CACHED :: 10

Host_Cache :: struct {
	saved:      i64,
	last_t:     i64,
	interval_s: u32,
	dir:        ^Tui_Dir,
	info:       Tui_Info,
	tracks:     ^Tracks,
	h_cpu:      Hist,
	h_gpu:      [TUI_MAX_GPUS]Hist,
	h_watts:    Hist,
	h_ram:      Hist,
	h_rx:       Hist,
	h_tx:       Hist,
	jobs:       [dynamic]u8,
}

// Sampling this machine in the TUI while no local daemon runs.
Tui_Local :: struct {
	reg:    Registry,
	col:    Collector,
	sample: Sample,
}

App :: struct {
	cfg:             ^Config,
	// sampling locally (host 0 while its daemon cannot be reached), or nil
	local:           ^Tui_Local,
	scr:             Screen,
	t:               Term,
	dir:             ^Tui_Dir,
	info:            Tui_Info,
	conn:            ^Conn,
	hosts:           [dynamic]Host,
	host_i:          int,
	h_cpu:           Hist,
	h_gpu:           [TUI_MAX_GPUS]Hist,
	h_watts:         Hist,
	h_ram:           Hist,
	h_rx:            Hist,
	h_tx:            Hist,
	mode:            Tui_Mode,
	offset:          i64,
	z:               Zoom_Data,
	z_dirty:         bool,
	z_last_ns:       u64,
	z_width:         int,
	last_t:          i64,
	status_buf:      [160]u8,
	status_len:      int,
	show_jobs:       bool,
	mem_split:       bool,
	jobs:            Jobs_View,
	interval_s:      u32,
	wake:            [2]posix.FD,
	frames:          u64,
	bytes_out:       u64,
	layout:          Layout,
	style:           Tui_Style,
	tracks:          ^Tracks,
	net_sync:        bool,
	narrow:          bool,
	cache:           [TUI_MAX_CACHED]^Host_Cache,
	loaded:          int, // host whose state is loaded (-1: none)
	cache_ttl:       i64,
	have_data:       bool,
	cached_at:       i64,
	connecting:      bool,
	connect_ns:      u64,
	reconnect_at_ns: u64,
	backoff_ms:      u64,
	last_frame_ns:   u64,
	tty:             bool,
	slow_painted:    bool,
	pend_live:       [dynamic]u8,
	fleet:           ^Fleet,
	show_fleet:      bool,
}

app_status :: proc(app: ^App) -> string {return string(app.status_buf[:app.status_len])}

app_set_status :: proc(app: ^App, format: string, args: ..any) {
	app.status_len = copy(app.status_buf[:], tprintf(format, ..args))
}

app_gpus :: proc(app: ^App, out: []Gpu_Desc) -> int {return gpus_of(&app.info, out)}

app_power :: proc(app: ^App, look: Look) -> Power {return power_of(&app.info, look)}

app_look :: proc(app: ^App) -> Look {return Look{d = app.dir}}

app_iface_kind :: proc(app: ^App, name: string) -> string {
	return tinfo_or(&app.info, tprintf("if.%s", name), "")
}

app_zoomed :: proc(app: ^App) -> bool {return app.mode != .Live && app.z.n > 0}

// Derived values from a lookup (current values or one history bucket).
app_derive :: proc(app: ^App, look: Look) -> Derived {
	d := Derived{cpu = look_get(look, "cpu")}
	if u, ok := look_get(look, "mem.used").?; ok {
		if t, ok2 := look_get(look, "mem.total").?; ok2 && t > 0 do d.ram = 100 * u / t
	}
	gd: [TUI_MAX_GPUS]Gpu_Desc
	ng := app_gpus(app, gd[:])
	for g, i in gd[:ng] do d.gpu[i] = look_get(look, tprintf("%s.u", g.prefix))
	d.watts = app_power(app, look).total
	rx, tx: f64
	any := false
	for name in app.dir.names {
		if !has_prefix(name, "n.") do continue
		is_rx := has_suffix(name, ".rx")
		// "n.rx" (4 bytes) names no interface
		if (!is_rx && !has_suffix(name, ".tx")) || len(name) < 5 do continue
		kind := app_iface_kind(app, name[2:len(name) - 3])
		if kind != "ether" && kind != "wifi" do continue
		v, ok := look_get(look, name).?
		if !ok do continue
		any = true
		if is_rx do rx += v * 1024
		else do tx += v * 1024
	}
	if any {
		d.rx = rx
		d.tx = tx
	}
	return d
}

@(private = "file")
free_cached :: proc(app: ^App, i: int) {
	hc := app.cache[i]
	if hc == nil do return
	dir_free(hc.dir)
	tracks_free(hc.tracks)
	delete(hc.jobs)
	free(hc)
	app.cache[i] = nil
}

// Move the loaded host's state into the cache, leaving the app empty.
@(private = "file")
save_host :: proc(app: ^App) {
	i := app.loaded
	if i < 0 do return
	app.loaded = -1
	if i >= TUI_MAX_CACHED || len(app.dir.names) == 0 do return
	free_cached(app, i)
	hc := new(Host_Cache)
	hc^ = Host_Cache {
		saved      = now(),
		last_t     = app.last_t,
		interval_s = app.interval_s,
		dir        = app.dir,
		info       = app.info,
		tracks     = app.tracks,
		h_cpu      = app.h_cpu,
		h_gpu      = app.h_gpu,
		h_watts    = app.h_watts,
		h_ram      = app.h_ram,
		h_rx       = app.h_rx,
		h_tx       = app.h_tx,
		jobs       = app.jobs.raw,
	}
	app.jobs.raw = {}
	app.dir = dir_new()
	dir_reset(app.dir, 0)
	app.tracks = tracks_new()
	app.cache[i] = hc
}

// Restore host i from the cache if younger than the TTL; returns when it
// was saved.
@(private = "file")
restore_host :: proc(app: ^App, i: int) -> Maybe(i64) {
	if i >= TUI_MAX_CACHED do return nil
	hc := app.cache[i]
	if hc == nil do return nil
	if now() - hc.saved > app.cache_ttl {
		free_cached(app, i)
		return nil
	}
	dir_free(app.dir)
	tracks_free(app.tracks)
	app.dir = hc.dir
	app.tracks = hc.tracks
	app.info = hc.info
	app.last_t = hc.last_t
	app.interval_s = hc.interval_s
	app.h_cpu = hc.h_cpu
	app.h_gpu = hc.h_gpu
	app.h_watts = hc.h_watts
	app.h_ram = hc.h_ram
	app.h_rx = hc.h_rx
	app.h_tx = hc.h_tx
	saved := hc.saved
	if len(hc.jobs) > 0 do jobs_restore(&app.jobs, hc.jobs[:], saved)
	delete(hc.jobs)
	free(hc)
	app.cache[i] = nil
	return saved
}

// Swap the shown state to host_i: save the old host's, restore the new
// one's from the cache (marked cached) or start empty (loading).
app_switch_state :: proc(app: ^App) -> Maybe(i64) {
	save_host(app)
	jobs_reset(&app.jobs)
	since := restore_host(app, app.host_i)
	s, have := since.?
	app.cached_at = have ? s : 0
	if !have {
		hist_clear(&app.h_cpu)
		for &h in app.h_gpu do hist_clear(&h)
		hist_clear(&app.h_watts)
		hist_clear(&app.h_rx)
		hist_clear(&app.h_tx)
		hist_clear(&app.h_ram)
		tracks_clear(app.tracks)
		dir_reset(app.dir, 0)
		tinfo_set(&app.info, "")
		app.last_t = 0
	}
	app.loaded = app.host_i
	app.z_dirty = true
	app.have_data = have
	app.connect_ns = mono_ns()
	app.slow_painted = false
	app.status_len = 0
	return since
}

@(private = "file")
conn_close :: proc(app: ^App) {
	if app.conn != nil {
		conn_destroy(app.conn)
		free(app.conn)
		app.conn = nil
	}
}

app_connect_host :: proc(app: ^App) {
	conn_close(app)
	since := app_switch_state(app)
	app.connecting = true
	paint_now(app)
	defer app.connecting = false
	h := app.hosts[app.host_i]
	fd, ok := proto_connect(h.addr)
	if !ok {
		wait := schedule_reconnect(app)
		if app.host_i == 0 {
			// no daemon here: sample this machine directly meanwhile
			start_local(app)
			app_set_status(app, "no daemon on %s: sampling locally, retrying in %ds", tui_privacy >= 1 ? "this host" : h.addr, wait)
		} else {
			if tui_privacy >= 1 {
				app_set_status(app, "cannot connect to %s; retrying in %ds (r now)", app_host_name(app), wait)
			} else {
				app_set_status(app, "cannot connect to %s (%s); retrying in %ds (r now)", h.name, h.addr, wait)
			}
			if !app.have_data {
				tinfo_set(&app.info, "")
				dir_reset(app.dir, 0)
			}
		}
		return
	}
	app.reconnect_at_ns = 0
	app.backoff_ms = 0
	app.last_frame_ns = mono_ns()
	stop_local(app)
	app.conn = new(Conn)
	app.conn.fd = fd
	b := buf_make(context.temp_allocator)
	at := frame_begin(&b, REQ_INFO)
	frame_end(&b, at)
	at = frame_begin(&b, REQ_SUBSCRIBE)
	frame_end(&b, at)
	conn_send(app.conn, buf_items(&b))
	app.status_len = 0
	clear(&app.pend_live)
	app.connecting = false
	paint_now(app)
	prefill(app, since)
	if len(app.pend_live) > 0 {
		app_on_live(app, app.pend_live[:])
		clear(&app.pend_live)
	}
}

// Arm the next reconnection attempt; returns the wait in seconds.
@(private = "file")
schedule_reconnect :: proc(app: ^App) -> u64 {
	app.backoff_ms = app.backoff_ms == 0 ? 1000 : min(app.backoff_ms * 2, 10_000)
	app.reconnect_at_ns = mono_ns() + app.backoff_ms * 1_000_000
	return app.backoff_ms / 1000
}

@(private = "file")
conn_lost :: proc(app: ^App, why: string) {
	conn_close(app)
	wait := schedule_reconnect(app)
	app_set_status(app, "daemon connection %s; reconnecting in %ds (r now)", why, wait)
}

// Start sampling this machine (host 0 without a daemon); its info says
// source=local. A no-op while already sampling.
start_local :: proc(app: ^App) {
	if app.local != nil do return
	l := new(Tui_Local)
	if !collector_init(&l.col, &l.reg) {
		reg_destroy(&l.reg)
		free(l)
		return
	}
	app.local = l
	app.interval_s = max(app.cfg.interval, 1)
	hb: [128]u8
	ib := buf_make(context.temp_allocator)
	buf_string(&ib, tprintf("host=%s\nsource=local\n", hostname(hb[:])))
	// prime the rate counters; the first values come with local_sample
	sample_reset(&l.sample, reg_count(&l.reg), now())
	collector_sample(&l.col, &l.sample)
	collector_info(&l.col, &ib)
	if p, ok := app.cfg.price_per_kwh.?; ok do buf_string(&ib, tprintf("price_per_kwh=%s\ncurrency=%s\n", fmt_float(p, -1), app.cfg.currency))
	buf_string(&ib, tprintf("baseline_watts=%s\npsu_efficiency=%s\n", fmt_float(app.cfg.baseline_watts, -1), fmt_float(app.cfg.psu_efficiency, -1)))
	tinfo_set(&app.info, string(buf_items(&ib)))
}

stop_local :: proc(app: ^App) {
	l := app.local
	if l == nil do return
	collector_destroy(&l.col)
	reg_destroy(&l.reg)
	sample_destroy(&l.sample)
	free(l)
	app.local = nil
}

// One local sample into the shown values and histories.
local_sample :: proc(app: ^App) {
	l := app.local
	if l == nil do return
	sample_reset(&l.sample, reg_count(&l.reg), now())
	collector_sample(&l.col, &l.sample)
	n := reg_count(&l.reg)
	if len(app.dir.names) != n {
		dir_reset(app.dir, n)
		for sr, i in l.reg.list do dir_set(app.dir, i, sr.name, sr.scale)
		tracks_sync(app.tracks, app.dir.names)
	}
	for v, i in l.sample.vals do if i < len(app.dir.vals) do app.dir.vals[i] = v
	app.have_data = true
	app.last_t = l.sample.t
	push_derived(app, app_derive(app, app_look(app)))
	tracks_push(app.tracks, app_look(app))
}

// Fill the live rings from the daemon's recent raw history (or only the gap
// since `since` for a host restored from the cache), then seed values still
// missing from the newest bucket.
@(private = "file")
prefill :: proc(app: ^App, since: Maybe(i64)) {
	if app.conn == nil do return
	info, ok := await_frame(app, RESP_INFO, 3000)
	if !ok do return
	tinfo_set(&app.info, string(info))
	app.interval_s = u32(clamp_usize(tinfo_num(&app.info, "interval").? or_else 1, 3600))
	if app.interval_s == 0 do app.interval_s = 1
	if len(app.dir.names) == 0 {
		dir, ok2 := await_frame(app, RESP_DIRECTORY, 3000)
		if !ok2 do return
		if !app_on_directory(app, dir) do return
	}
	names := graph_names(app)
	t := now()
	iv := i64(app.interval_s)
	start := t - HIST * iv
	if s0, have := since.?; have {
		if t - s0 < iv do return
		start = max(start, s0)
	}
	b := buf_make(context.temp_allocator)
	encode_query(&b, start, t, u32(iv), names)
	if !conn_send(app.conn, buf_items(&b)) do return
	payload, ok3 := await_frame(app, RESP_RESULT, 5000)
	if !ok3 do return
	f, ok4 := decode_result(context.temp_allocator, payload)
	if !ok4 do return
	for i in 0 ..< int(f.nb) {
		look := Look{f = &f, i = i}
		push_derived(app, app_derive(app, look))
		tracks_push(app.tracks, look)
	}
	for name, di in app.dir.names {
		if app.dir.vals[di] != MISSING do continue
		sr := rframe_find(&f, name)
		if sr == nil do continue
		for k := int(f.nb) - 1; k >= 0; k -= 1 {
			bk := sr.b[k]
			if bk.n == 0 do continue
			v := f64(bk.avg) / f64(sr.scale == 0 ? 1 : sr.scale)
			app.dir.vals[di] = sat_i64(roundf(v * f64(app.dir.scales[di])))
			app.have_data = true
			break
		}
	}
}

// Wait for one frame of type want and return a copy of its payload (temp
// allocator). Directory, info and jobs frames meanwhile are applied; a live
// sample is kept for after the history.
@(private = "file")
await_frame :: proc(app: ^App, want: u8, timeout_ms: c.int) -> ([]u8, bool) {
	cn := app.conn
	if cn == nil do return nil, false
	for {
		for {
			fr, have, err := conn_poll(cn)
			if err != .None do return nil, false
			if !have do break
			if fr.ty == want do return slice_clone(fr.payload, context.temp_allocator), true
			switch fr.ty {
			case RESP_DIRECTORY:
				app_on_directory(app, fr.payload)
			case RESP_INFO:
				tinfo_set(&app.info, string(fr.payload))
			case RESP_JOBS:
				jobs_on_jobs(&app.jobs, fr.payload)
			case RESP_LIVE:
				clear(&app.pend_live)
				append(&app.pend_live, ..fr.payload)
			case RESP_ERR:
				return nil, false
			}
		}
		if conn_fill(cn, timeout_ms) != .None do return nil, false
	}
}

// Process every buffered frame from the daemon.
@(private = "file")
drain_frames :: proc(app: ^App) {
	cn := app.conn
	if cn == nil do return
	for {
		fr, have, err := conn_poll(cn)
		if err != .None || !have do break
		switch fr.ty {
		case RESP_DIRECTORY:
			app_on_directory(app, fr.payload)
		case RESP_LIVE:
			app_on_live(app, fr.payload)
		case RESP_INFO:
			tinfo_set(&app.info, string(fr.payload))
		case RESP_JOBS:
			jobs_on_jobs(&app.jobs, fr.payload)
		case RESP_RESULT:
			on_result(app, fr.payload)
		}
	}
}

app_on_directory :: proc(app: ^App, p: []u8) -> bool {
	r := Reader{data = p}
	if _, ok := rd_u32(&r); !ok do return false
	n16, ok := rd_u16(&r)
	if !ok do return false
	n := int(n16)
	// the same directory again (resubscribe, restored host): keep values
	if n == len(app.dir.names) && n > 0 {
		r2 := r
		same := true
		for i in 0 ..< n {
			name, ok1 := rd_str16(&r2)
			scale, ok2 := rd_u32(&r2)
			if !ok1 || !ok2 || name != app.dir.names[i] || (scale == 0 ? 1 : scale) != app.dir.scales[i] {
				same = false
				break
			}
		}
		if same {
			tracks_sync(app.tracks, app.dir.names)
			return true
		}
	}
	dir_reset(app.dir, n)
	for i in 0 ..< n {
		name, ok1 := rd_str16(&r)
		scale, ok2 := rd_u32(&r)
		if !ok1 || !ok2 do return false
		dir_set(app.dir, i, name, scale)
	}
	tracks_sync(app.tracks, app.dir.names)
	return true
}

app_on_live :: proc(app: ^App, p: []u8) -> bool {
	r := Reader{data = p}
	t, ok := rd_i64(&r)
	if !ok do return false
	n, ok2 := rd_u16(&r)
	if !ok2 do return false
	for i in 0 ..< int(n) {
		v, ok3 := rd_i32(&r)
		if !ok3 do return false
		if i < len(app.dir.vals) do app.dir.vals[i] = v == NONE ? MISSING : i64(v)
	}
	app.last_t = t
	app.have_data = true
	app.cached_at = 0
	d := app_derive(app, app_look(app))
	push_derived(app, d)
	tracks_push(app.tracks, app_look(app))
	return true
}

@(private = "file")
push_derived :: proc(app: ^App, d: Derived) {
	hist_push(&app.h_cpu, d.cpu)
	for i in 0 ..< TUI_MAX_GPUS do hist_push(&app.h_gpu[i], d.gpu[i])
	hist_push(&app.h_watts, d.watts)
	hist_push(&app.h_ram, d.ram)
	hist_push(&app.h_rx, d.rx)
	hist_push(&app.h_tx, d.tx)
}

// Names of the series needed for graphs (history queries).
@(private = "file")
graph_names :: proc(app: ^App) -> []string {
	out := make([dynamic]string, 0, 512, context.temp_allocator)
	fixed := [?]string{"cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall"}
	append(&out, ..fixed[:])
	for name in app.dir.names {
		if len(out) + 1 >= 512 do break
		is_gpu := len(name) > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && is_digit(name[1]) && (has_suffix(name, ".u") || has_suffix(name, ".pw"))
		is_net := has_prefix(name, "n.") && (has_suffix(name, ".rx") || has_suffix(name, ".tx"))
		if is_gpu || is_net do append(&out, name)
	}
	for name in app.tracks.names {
		if len(out) >= 512 do break
		append(&out, name)
	}
	return out[:]
}

// ---------------------------------------------------------------- zoom

@(private = "file")
refresh_zoom :: proc(app: ^App, width: int) {
	app.z_dirty = false
	app.z_last_ns = mono_ns()
	app.z_width = width
	if app.conn == nil {
		app.z.n = 0
		app_set_status(app, "history needs the daemon (vitals daemon)")
		return
	}
	span := tui_mode_span[app.mode]
	end := now() - app.offset
	start := end - span
	// braille graphs show two samples per cell
	want := app.style == .Btop ? 2 * app.scr.w : width
	nb := max(min(want, TUI_ZMAX), 8)
	step := u32(max(span / i64(nb), 1))
	b := buf_make(context.temp_allocator)
	encode_query(&b, start, end, step, graph_names(app))
	conn_send(app.conn, buf_items(&b))
	// the answer arrives through drain_frames -> on_result
}

@(private = "file")
on_result :: proc(app: ^App, payload: []u8) {
	f, ok := decode_result(context.temp_allocator, payload)
	if !ok do return
	n := min(int(f.nb), TUI_ZMAX)
	app.z.n = n
	app.z.start = f.start
	app.z.end = sat_add(f.start, sat_mul(i64(f.nb), i64(f.step)))
	app.z.tlen = copy(app.z.tier[:], f.tier)
	kwh: f64 = 0
	m32 :: proc(m: Maybe(f64)) -> f32 {
		v, ok := m.?
		return ok ? f32(v) : math.nan_f32()
	}
	for i in 0 ..< n {
		d := app_derive(app, Look{f = &f, i = i})
		app.z.cpu[i] = m32(d.cpu)
		for g in 0 ..< TUI_MAX_GPUS do app.z.gpu[g][i] = m32(d.gpu[g])
		app.z.watts[i] = m32(d.watts)
		app.z.rx[i] = m32(d.rx)
		app.z.tx[i] = m32(d.tx)
		app.z.ram[i] = m32(d.ram)
		if w, wok := d.watts.?; wok do kwh += w * f64(f.step) / 3.6e6
	}
	app.z.kwh = kwh
	mem.dynamic_arena_free_all(&app.tracks.z_arena)
	za := mem.dynamic_arena_allocator(&app.tracks.z_arena)
	for name, ti in app.tracks.names {
		app.tracks.z[ti] = {}
		sr := rframe_find(&f, name)
		if sr == nil do continue
		out := make([]f32, n, za)
		for &o, i in out {
			bk := sr.b[i]
			o = bk.n == 0 ? math.nan_f32() : f32(f64(bk.avg) / f64(sr.scale == 0 ? 1 : sr.scale))
		}
		app.tracks.z[ti] = out
	}
}

// ---------------------------------------------------------------- main loop

// Draw and flush now (connect progress, before the event loop runs).
@(private = "file")
paint_now :: proc(app: ^App) {
	if !app.tty do return
	w, h := term_size(&app.t)
	if w != app.scr.w || h != app.scr.h do scr_resize(&app.scr, w, h)
	app_draw(app)
	app.bytes_out += u64(scr_flush(&app.scr, app.t.fd_out))
}

// What panels show while the loaded host has no data yet, or "".
app_loading_msg :: proc(app: ^App) -> (string, bool) {
	if app.have_data || app.local != nil do return "", false
	host := app.hosts[app.host_i].name
	if app.connecting do return tprintf("connecting to %s…", host), true
	if app.conn == nil do return "", false // failed: the status line explains
	if mono_ns() - min(mono_ns(), app.connect_ns) > 10_000_000_000 do return tprintf("still waiting for data from %s…", host), true
	return "loading…", true
}

@(private = "file")
on_signal :: proc "c" (sig: posix.Signal) {
	if sig == .SIGTERM do tui_quit = true
	if tui_wake_fd >= 0 {
		x := u8('x')
		posix.write(tui_wake_fd, &x, 1)
	}
}

@(private = "file")
app_run :: proc(app: ^App) {
	term_enter(&app.t)
	app.tty = true
	defer term_leave(&app.t)
	if posix.pipe(&app.wake) == .OK {
		tui_wake_fd = app.wake[1]
		act: posix.sigaction_t
		act.sa_handler = on_signal
		posix.sigaction(posix.Signal(28), &act, nil)
		posix.sigaction(.SIGTERM, &act, nil)
		set_nonblock(app.wake[1], true)
		set_nonblock(app.wake[0], true)
	}
	app_connect_host(app)
	next_local_ns := mono_ns() + 300 * 1_000_000
	dirty := true
	last_age_s: i64 = 0
	for !tui_quit {
		free_all(context.temp_allocator)
		w, h := term_size(&app.t)
		if w != app.scr.w || h != app.scr.h {
			scr_resize(&app.scr, w, h)
			dirty = true
			if app.mode != .Live do app.z_dirty = true
		}
		if app.mode != .Live && (app.z_dirty || mono_ns() - app.z_last_ns > 30_000_000_000) {
			refresh_zoom(app, graph_width(app))
		}
		if !app.have_data && app.conn != nil && !app.slow_painted && mono_ns() - min(mono_ns(), app.connect_ns) > 10_000_000_000 {
			app.slow_painted = true
			dirty = true
		}
		if (app.cached_at != 0 || app.jobs.cached_at != 0 || app.show_fleet) && now() != last_age_s {
			last_age_s = now()
			dirty = true
		}
		if dirty {
			app_draw(app)
			app.bytes_out += u64(scr_flush(&app.scr, app.t.fd_out))
			app.frames += 1
			dirty = false
		}
		pfds: [3 + FLEET_MAX_HOSTS]posix.pollfd
		np := 0
		pfds[np] = {fd = 0, events = {.IN}}
		np += 1
		pfds[np] = {fd = app.wake[0], events = {.IN}}
		np += 1
		pfds[np] = {fd = app.conn != nil ? app.conn.fd : -1, events = {.IN}}
		np += 1
		if app.fleet != nil do np += fleet_fds(app.fleet, pfds[3:])
		timeout: c.int = 1000
		if app.fleet != nil do timeout = min(timeout, fleet_timeout_ms(app.fleet))
		if app.local != nil {
			t := mono_ns()
			timeout = next_local_ns > t ? c.int((next_local_ns - t) / 1_000_000 + 1) : 0
		}
		if app.reconnect_at_ns != 0 {
			t := mono_ns()
			until: c.int = app.reconnect_at_ns > t ? c.int((app.reconnect_at_ns - t) / 1_000_000 + 1) : 0
			timeout = min(timeout, until)
		}
		posix.poll(&pfds[0], posix.nfds_t(np), timeout)
		// the terminal went away: leave instead of spinning
		if pfds[0].revents & {.HUP, .ERR, .NVAL} != {} && .IN not_in pfds[0].revents do break
		if .IN in pfds[0].revents {
			kb: [64]u8
			n := posix.read(0, &kb[0], len(kb))
			if n <= 0 do break
			if on_keys(app, kb[:n]) do dirty = true
		}
		if .IN in pfds[1].revents {
			wb: [64]u8
			posix.read(app.wake[0], &wb[0], len(wb))
			dirty = true
		}
		if app.fleet != nil {
			if fleet_handle(app.fleet, pfds[3:np]) && app.show_fleet do dirty = true
			if fleet_tick(app.fleet) && app.show_fleet do dirty = true
		}
		if app.conn != nil && app.conn.broken {
			conn_lost(app, "closed")
			dirty = true
		}
		if app.conn != nil && pfds[2].revents & {.IN, .HUP} != {} {
			#partial switch conn_fill(app.conn, 0) {
			case .Closed, .Corrupt:
				conn_lost(app, "closed")
			case .None:
				app.last_frame_ns = mono_ns()
				drain_frames(app)
			}
			dirty = true
		}
		// a connection that silently died sends nothing: live frames arrive
		// every interval, so give up after 3 intervals or 10 s
		if app.conn != nil {
			quiet := max(3 * u64(app.interval_s) * 1_000_000_000, 10_000_000_000)
			if mono_ns() - min(mono_ns(), app.last_frame_ns) > quiet {
				conn_lost(app, "went silent")
				dirty = true
			}
		}
		if app.reconnect_at_ns != 0 && mono_ns() >= app.reconnect_at_ns {
			app.reconnect_at_ns = 0
			app_connect_host(app)
			dirty = true
		}
		if app.local != nil && mono_ns() >= next_local_ns {
			local_sample(app)
			next_local_ns = mono_ns() + u64(app.interval_s) * 1_000_000_000
			dirty = true
		}
		if app.show_jobs && app.conn != nil do jobs_maybe_request(&app.jobs, app.conn)
	}
}

graph_width :: proc(app: ^App) -> int {
	cols := app.scr.w
	if cols < 84 do return min(cols, 72)
	return (cols - 3) / 2
}

// Returns true when the screen needs a redraw.
@(private = "file")
on_keys :: proc(app: ^App, keys: []u8) -> bool {
	changed := false
	for i := 0; i < len(keys); i += 1 {
		k := keys[i]
		if k == 0x1b && i + 2 < len(keys) && keys[i + 1] == '[' {
			a := keys[i + 2]
			i += 2
			switch a {
			case 'D':
				scroll(app, 1)
			case 'C':
				scroll(app, -1)
			case 'Z':
				prev_host(app)
			case:
				continue
			}
			changed = true
			continue
		}
		switch k {
		case 'q', 'Q', 3:
			tui_quit = true
		case '\t':
			next_host(app)
		case '+', '=', 'z':
			zoom(app, -1)
		case '-', '_', 'Z':
			zoom(app, 1)
		case 'h':
			scroll(app, 1)
		case 'l':
			scroll(app, -1)
		case 'L', 'g':
			app.mode = .Live
			app.offset = 0
		case 'j', 'J':
			app.show_jobs = !app.show_jobs
			app.jobs.last_req_ns = 0
		case 'r':
			app.backoff_ms = 0
			app.reconnect_at_ns = 0
			app_connect_host(app)
		case 'b', 'B':
			app.style = app.style == .Classic ? .Btop : .Classic
			app.layout.valid = false
			if app.mode != .Live do app.z_dirty = true
		case 's', 'S':
			app.net_sync = !app.net_sync
		case 'f', 'F':
			toggle_fleet(app)
		case 'p', 'P':
			tui_privacy = (tui_privacy + 1) % 3
			app.layout.valid = false
		case '1' ..= '9':
			idx := int(k - '1')
			// in the fleet view a number opens that host
			if app.show_fleet && idx < len(app.hosts) do toggle_fleet(app)
			if idx < len(app.hosts) && idx != app.host_i {
				app.host_i = idx
				app_connect_host(app)
			}
		case:
			continue
		}
		changed = true
	}
	return changed
}

// Show or leave the fleet view; its connections are open only while shown.
@(private = "file")
toggle_fleet :: proc(app: ^App) {
	if app.show_fleet {
		app.show_fleet = false
		if app.fleet != nil do fleet_close(app.fleet)
		app.layout.valid = false
		return
	}
	if app.fleet == nil do app.fleet = fleet_new(app.hosts[:])
	fleet_open(app.fleet)
	app.show_fleet = true
}

@(private = "file")
next_host :: proc(app: ^App) {
	if len(app.hosts) < 2 do return
	app.host_i = (app.host_i + 1) % len(app.hosts)
	app_connect_host(app)
}

@(private = "file")
prev_host :: proc(app: ^App) {
	if len(app.hosts) < 2 do return
	app.host_i = (app.host_i + len(app.hosts) - 1) % len(app.hosts)
	app_connect_host(app)
}

@(private = "file")
zoom :: proc(app: ^App, dir: int) {
	m := clamp(int(app.mode) + dir, 0, len(tui_mode_span) - 1)
	app.mode = Tui_Mode(m)
	if app.mode == .Live do app.offset = 0
	app.z_dirty = true
}

@(private = "file")
scroll :: proc(app: ^App, dir: int) {
	if app.mode == .Live {
		if dir > 0 {
			app.mode = .H1
			app.offset = 0
			app.z_dirty = true
		}
		return
	}
	span := tui_mode_span[app.mode]
	app.offset = max(0, app.offset + (span / 2) * i64(dir))
	app.z_dirty = true
}

// ---------------------------------------------------------------- drawing

app_draw :: proc(app: ^App) {
	s := &app.scr
	scr_clear(s)
	tiny := app.style == .Btop && !app.show_jobs ? (s.w < 16 || s.h < 2) : (s.w < 20 || s.h < 5)
	if tiny {
		scr_text(s, 0, 0, "vitals: too small", ST_DIM, s.w)
		return
	}
	if app.show_fleet && app.fleet != nil {
		fleet_draw(app.fleet, s, app_status(app))
		return
	}
	if app.show_jobs {
		app.jobs.price = tinfo_num(&app.info, "price_per_kwh")
		app.jobs.currency = tinfo_or(&app.info, "currency", "$")
		lm, have := app_loading_msg(app)
		if have && app.connecting {
			scr_text(s, 0, 0, app_host_name(app), ST_BOLD, s.w)
			scr_text(s, 0, 2, lm, ST_DIM, s.w)
			return
		}
		// the daemon advertises job tracking with jobs=1; only judge once
		// the host's info has arrived
		tracked: Maybe(bool)
		if _, ok := tinfo_get(&app.info, "host"); ok {
			_, j := tinfo_get(&app.info, "jobs")
			tracked = j
		}
		jobs_draw(&app.jobs, s, app_host_name(app), app.conn != nil, tracked)
		return
	}
	if app.style == .Btop && bt_fits(s.w, s.h) {
		bt_draw(app)
		return
	}
	classic_draw(app)
}

// " · cached 12s ago" while the shown values come from the host cache.
app_cached_label :: proc(app: ^App) -> string {
	if app.cached_at == 0 do return ""
	return tprintf(" · cached %ds ago", max(0, now() - app.cached_at))
}

app_host_name :: proc(app: ^App) -> string {
	return masked(1, "host ", app.host_i + 1, tinfo_or(&app.info, "host", app.hosts[app.host_i].name))
}

// The CPU model, or "CPU" at privacy 2.
app_cpu_model :: proc(app: ^App) -> string {
	if tui_privacy >= 2 do return "CPU"
	return tinfo_or(&app.info, "cpu", "CPU")
}

app_clock :: proc(app: ^App) -> string {
	tm := local_tm(app.last_t > 0 ? app.last_t : now())
	return tprintf("%02d:%02d:%02d", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

app_footer :: proc(app: ^App, y: int, w: int) {
	s := &app.scr
	if y >= s.h do return
	if app.status_len > 0 {
		scr_text(s, 0, y, app_status(app), st_fgc(.Yellow), w)
		return
	}
	m := tui_mode_name[app.mode]
	off := app.offset > 0 ? tprintf(" -%dh", app.offset / 3600) : ""
	hosts_hint := len(app.hosts) > 1 ? " · tab host" : ""
	sty := app.style == .Btop ? "b classic" : "b btop"
	sync_hint := app.style == .Btop ? (app.net_sync ? " · s unsync" : " · s sync") : ""
	priv := tui_privacy == 0 ? " · p privacy" : tui_privacy == 1 ? " · p privacy:names" : " · p privacy:all"
	txt := tprintf("q quits · %s%s · +/- zoom · ←→ scroll · %s%s · j jobs%s%s · %ds", m, off, sty, sync_hint, hosts_hint, priv, app.interval_s)
	scr_text(s, 0, y, txt, ST_DIM, w)
}

// ---------------------------------------------------------------- dump

// Render one frame as plain text (testing/screenshots): `vitals --dump 120x40`.
@(private = "file")
dump :: proc(app: ^App, spec: string, ansi: bool) -> bool {
	x := strings.index_byte(spec, 'x')
	if x < 0 do return false
	w, ok1 := parse_uint(spec[:x])
	h, ok2 := parse_uint(spec[x + 1:])
	// as Zig: 0x0 prints an empty frame; over 900x1000 is not a terminal
	if !ok1 || !ok2 || w > 900 || h > 1000 do return false
	scr_resize(&app.scr, int(w), int(h))
	if !app.show_fleet do app_connect_host(app)
	out := out_make(1)
	defer out_destroy(&out)
	// fleet: one live frame from every host, at most 3 s
	if app.show_fleet && app.fleet != nil do fleet_gather(app.fleet, 3000)
	// gather ~2 samples
	until := mono_ns() + 2500 * 1_000_000
	for !app.show_fleet && mono_ns() < until {
		if app.local != nil {
			local_sample(app)
			sleep_ms(u64(app.interval_s) * 1000)
		} else if app.conn != nil {
			if app.show_jobs do jobs_maybe_request(&app.jobs, app.conn)
			conn_fill(app.conn, 200)
			drain_frames(app)
		} else {
			sleep_ms(50)
		}
	}
	if app.mode != .Live {
		refresh_zoom(app, graph_width(app))
		if app.conn != nil {
			t_end := mono_ns() + 3000 * 1_000_000
			for app.z.n == 0 && mono_ns() < t_end {
				conn_fill(app.conn, 200)
				drain_frames(app)
			}
		}
	}
	app_draw(app)
	sb := strings.builder_make(context.temp_allocator)
	for y in 0 ..< app.scr.h {
		strings.builder_reset(&sb)
		have := false
		cur: Style
		for xx in 0 ..< app.scr.w {
			cell := app.scr.back[y * app.scr.w + xx]
			if ansi && (!have || cur != cell.st) {
				term_sgr(&sb, cell.st)
				cur = cell.st
				have = true
			}
			strings.write_rune(&sb, cell.ch)
		}
		line := strings.to_string(sb)
		if ansi {
			out_write(&out, line)
			out_write(&out, "\x1b[0m")
		} else {
			out_write(&out, strings.trim_right(line, " "))
		}
		out_write(&out, "\n")
	}
	out_write(&out, "----\n")
	return true
}

run_tui :: proc(cfg: ^Config, args: ^Args) {
	dump_spec, dump_ansi_on: string
	have_dump := false
	if d, ok := args_opt(args, "--dump").?; ok {
		dump_spec = d
		have_dump = true
	}
	if d, ok := args_opt(args, "--dump-ansi").?; ok {
		if !have_dump do dump_spec = d
		have_dump = true
		dump_ansi_on = d
	}
	ansi := len(dump_ansi_on) > 0
	if !have_dump && (!posix.isatty(0) || !posix.isatty(1)) {
		eprintf("vitals: the TUI needs a terminal (use --dump WxH for text output)\n")
		posix.exit(2)
	}
	dump_zoom := 0
	if z, ok := args_opt(args, "--zoom").?; ok {
		// as Zig: an unparsable level is 0; past the last mode is an error
		if v, ok2 := parse_uint(z); ok2 && v <= 255 do dump_zoom = int(v)
		if dump_zoom >= len(Tui_Mode) {
			eprintf("vitals: --zoom takes 0 to %d\n", len(Tui_Mode) - 1)
			posix.exit(2)
		}
	}
	if pv, ok := args_opt(args, "--privacy").?; ok {
		v, ok2 := parse_uint(pv)
		tui_privacy = ok2 ? int(min(v, 2)) : 1
	}
	term_color_mode = ansi ? .Truecolor : term_detect_color_mode()
	app := new(App)
	app.cfg = cfg
	app.loaded = -1
	app.interval_s = 1
	app.wake = {-1, -1}
	app.dir = dir_new()
	dir_reset(app.dir, 0)
	app.tracks = tracks_new()
	app.z_dirty = true
	jobs_init(&app.jobs)
	app.t = Term{fd_in = 0, fd_out = 1}
	app.style = cfg.style == "classic" ? .Classic : .Btop
	app.mem_split = cfg.mem_graphs == "split"
	app.cache_ttl = cfg.cache_ttl
	bt_load(cfg.btop_theme)
	app.net_sync = bt_opts.net_sync
	if st, ok := args_opt(args, "--style").?; ok do app.style = st == "classic" ? .Classic : .Btop
	append(&app.hosts, Host{name = "local", addr = cfg.socket})
	// a hosts entry for this machine would be a second tab of the same
	// host: the local socket already is it
	self_name := ""
	for h in cfg.hosts {
		if is_local_addr(h.addr) {
			self_name = h.name
			continue
		}
		append(&app.hosts, h)
	}
	if h, ok := args_opt(args, "--host").?; ok {
		found := len(self_name) > 0 && self_name == h
		for x, i in app.hosts {
			if x.name == h {
				app.host_i = i
				found = true
			}
		}
		if !found {
			append(&app.hosts, Host{name = h, addr = h})
			app.host_i = len(app.hosts) - 1
		}
	}
	if args_flag(args, "--fleet") do toggle_fleet(app)
	if have_dump {
		if dump_zoom > 0 do app.mode = Tui_Mode(dump_zoom)
		if args_flag(args, "--jobs") do app.show_jobs = true
		if !dump(app, dump_spec, ansi) {
			eprintf("vitals: bad --dump size '%s' (want WxH)\n", dump_spec)
			posix.exit(2)
		}
		return
	}
	t0 := mono_ns()
	app_run(app)
	if _, ok := getenv("VITALS_STATS"); ok {
		ru: posix.rusage
		posix.getrusage(.SELF, &ru)
		cpu_us := (i64(ru.ru_utime.tv_sec) + i64(ru.ru_stime.tv_sec)) * 1_000_000 + i64(ru.ru_utime.tv_usec) + i64(ru.ru_stime.tv_usec)
		wall_s := f64(mono_ns() - t0) / 1e9
		rss_kib := IS_MACOS ? i64(ru.ru_maxrss) / 1024 : i64(ru.ru_maxrss)
		eprintf("tui: %ss wall, %d ms CPU (%s%% of a core), max RSS %d KiB, %d frames, %d bytes out\n", ff(wall_s, 1), cpu_us / 1000, ff(f64(cpu_us) / 1e4 / wall_s, 3), rss_kib, app.frames, app.bytes_out)
	}
}

_ :: runtime
