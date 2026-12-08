// btop-style view (`b` toggles it, --style btop): rounded boxes with titles
// in the border, a braille CPU graph beside per-core rows (GPU totals
// mirrored below it), memory, disks and a mirrored network graph.
//
// Layout depends on the terminal size only (never on content): wide (CPU on
// top, mem | disks | net below), medium (CPU on top, mem over disks beside
// net), narrow (stacked; borderless under 40 columns), strip (short and
// wide: one row of boxes) and ticker (under 6 rows: unboxed lines).
package vitals

import "core:math"
import "core:slice"
import "core:strings"

Rect :: struct {
	x, y, w, h: int,
}

Bt_Kind :: enum {
	Wide,
	Medium,
	Narrow,
	Strip,
	Ticker,
}

Bt_Plan :: struct {
	kind:                       Bt_Kind,
	cpu, mem, disks, net:       Rect,
	gpu, power:                 Rect, // h = 0 when absent
	// process and sensors boxes (h = 0 when absent or toggled off)
	procs, sensors:             Rect,
	footer_y:                   int,
}

// Which boxes exist. `flip` is the `o` key: it turns the process and sensors
// boxes off where they are on by default (wide, narrow, strip) and on where
// they are off (medium, where they take the net and disks areas).
Box_Opts :: struct {
	has_gpu:   bool,
	has_power: bool,
	procs:     bool,
	sensors:   bool,
	flip:      bool,
}

// Smallest terminal the btop view draws on; smaller ones use classic.
bt_fits :: proc(w, h: int) -> bool {return w >= 16 && h >= 2}

bt_plan :: proc(w, h: int, has_gpu, has_power: bool) -> Bt_Plan {
	return bt_plan_with(w, h, {has_gpu = has_gpu, has_power = has_power})
}

// The kind of layout a size gets (the `o` key's meaning depends on it).
bt_kind_of :: proc(w, h: int) -> Bt_Kind {
	if h < 6 do return .Ticker
	if h < 24 && w >= 48 do return .Strip
	if w >= 150 do return .Wide
	if w >= 100 do return .Medium
	if h < 12 do return .Strip
	return .Narrow
}

bt_plan_with :: proc(w, h: int, o: Box_Opts) -> Bt_Plan {
	has_gpu := o.has_gpu
	has_power := o.has_power
	panels := (o.procs || o.sensors) && !has_gpu
	if h < 6 do return Bt_Plan{kind = .Ticker, footer_y = h}
	// short panes give the footer row to the boxes
	avail := h >= 12 ? h - 1 : h
	if h < 24 && w >= 48 do return strip_plan(w, avail, has_power, panels && !o.flip ? o : {})
	if w >= 150 && panels && !o.flip do return wide_panels(w, avail, o)
	bottom := has_gpu || has_power
	if w >= 100 {
		wide := w >= 150
		ch := bottom ? max(10, avail * (wide ? 34 : 32) / 100) : clamp(avail * 45 / 100, 10, avail - 10)
		rest := avail - ch
		mh := bottom ? rest * 52 / 100 : rest
		bh := rest - mh
		p := Bt_Plan{kind = wide ? .Wide : .Medium, cpu = {w = w, h = ch}, footer_y = avail}
		if wide {
			mw := w * 27 / 100
			dw := w * 30 / 100
			p.mem = {0, ch, mw, mh}
			p.disks = {mw, ch, dw, mh}
			p.net = {mw + dw, ch, w - mw - dw, mh}
		} else {
			lw := w * 45 / 100
			dh := mh / 2
			p.mem = {0, ch, lw, mh - dh}
			p.disks = {0, ch + mh - dh, lw, dh}
			p.net = {lw, ch, w - lw, mh}
		}
		by := ch + mh
		if has_gpu && has_power {
			gw := w * 55 / 100
			p.gpu = {0, by, gw, bh}
			p.power = {gw, by, w - gw, bh}
		} else if has_gpu {
			p.gpu = {0, by, w, bh}
		} else if has_power {
			p.power = {0, by, w, bh}
		}
		// medium with `o`: processes in the net area, sensors in the disks one
		if !wide && panels && o.flip {
			if o.procs {
				p.procs = p.net
				p.net = {}
				if o.sensors {
					p.sensors = p.disks
					p.disks = {}
				}
			} else {
				p.sensors = p.net
				p.net = {}
			}
		}
		return p
	}
	if h < 12 do return strip_plan(w, avail, has_power, panels && !o.flip ? o : {})
	// narrow: stacked; boxes join in priority order while their minimum
	// heights fit, then the rest is shared by weight
	order := [8]int{0, 1, 3, 4, 5, 2, 6, 7} // cpu mem net gpu power disks procs sensors
	mins := [8]int{8, 4, 4, 5, 5, 5, 6, 5} // cpu mem disks net gpu power procs sensors
	weights := [8]int{30, 14, 12, 14, 15, 15, 24, 14}
	on_p := panels && !o.flip
	present := [8]bool{true, true, true, true, has_gpu, has_power, on_p && o.procs, on_p && o.sensors}
	on: [8]bool
	used := 0
	for i in order {
		if !present[i] || used + mins[i] > avail do continue
		on[i] = true
		used += mins[i]
	}
	wsum := 0
	for i in 0 ..< 8 do if on[i] do wsum += weights[i]
	hs: [8]int
	left := avail - used
	for i in 0 ..< 8 {
		if !on[i] do continue
		hs[i] = mins[i] + (avail - used) * weights[i] / wsum
		left -= hs[i] - mins[i]
	}
	hs[0] += left // rounding goes to the CPU box
	rects: [8]Rect
	y := 0
	for i in 0 ..< 8 {
		rects[i] = {0, y, on[i] ? w : 0, hs[i]}
		y += hs[i]
	}
	return Bt_Plan{kind = .Narrow, cpu = rects[0], mem = rects[1], disks = rects[2], net = rects[3], gpu = rects[4], power = rects[5], procs = rects[6], sensors = rects[7], footer_y = avail}
}

// Wide with the process and sensors boxes: cpu on top; on the left a row of
// mem | disks | net and a row of power | sensors; processes take the right
// 36% at full height.
@(private = "file")
wide_panels :: proc(w, avail: int, o: Box_Opts) -> Bt_Plan {
	ch := max(10, avail * 34 / 100)
	rest := avail - ch
	pw := o.procs ? w * 36 / 100 : 0
	lw := w - pw
	row2 := o.has_power || o.sensors
	mh := row2 ? rest * 48 / 100 : rest
	bh := rest - mh
	p := Bt_Plan{kind = .Wide, cpu = {w = w, h = ch}, footer_y = avail}
	mw := lw * 32 / 100
	dw := lw * 32 / 100
	p.mem = {0, ch, mw, mh}
	p.disks = {mw, ch, dw, mh}
	p.net = {mw + dw, ch, lw - mw - dw, mh}
	by := ch + mh
	if o.has_power && o.sensors {
		ww := lw * 38 / 100
		p.power = {0, by, ww, bh}
		p.sensors = {ww, by, lw - ww, bh}
	} else if o.has_power {
		p.power = {0, by, lw, bh}
	} else if o.sensors {
		p.sensors = {0, by, lw, bh}
	}
	if o.procs do p.procs = {lw, ch, pw, rest}
	return p
}

// One row of boxes, full height: cpu, mem, disks, net, power from the left.
@(private = "file")
strip_plan :: proc(w, avail: int, has_power: bool, o: Box_Opts) -> Bt_Plan {
	mins := [7]int{30, 22, 22, 22, 24, 44, 28} // cpu mem disks net power procs sensors
	weights := [7]int{60, 16, 12, 14, 14, 40, 18}
	order := [7]int{0, 1, 3, 4, 2, 5, 6}
	present := [7]bool{true, true, true, true, has_power, o.procs, o.sensors}
	on: [7]bool
	used := 0
	for i in order {
		if !present[i] || (i != 0 && used + mins[i] > w) do continue
		on[i] = true
		used += min(mins[i], w)
	}
	wsum := 0
	for i in 0 ..< 7 do if on[i] do wsum += weights[i]
	spare := max(w - used, 0)
	ws: [7]int
	left := spare
	for i in 0 ..< 7 {
		if !on[i] do continue
		extra := spare * weights[i] / wsum
		ws[i] = min(mins[i], w) + extra
		left -= extra
	}
	ws[0] += left
	rects: [7]Rect
	x := 0
	for i in 0 ..< 7 {
		rects[i] = {x, 0, ws[i], on[i] ? avail : 0}
		x += ws[i]
	}
	return Bt_Plan{kind = .Strip, cpu = rects[0], mem = rects[1], disks = rects[2], net = rects[3], power = rects[4], procs = rects[5], sensors = rects[6], footer_y = avail}
}

// ---------------------------------------------------------------- colours

@(private = "file")
T :: proc() -> ^Bt_Theme {return &bt_cur}
@(private = "file")
st :: proc(k: Ink) -> Style {return Style{fg = k}}
@(private = "file")
PLAIN :: Style{}
@(private = "file")
BOLD :: Style{bold = true}
@(private = "file")
title_st :: proc() -> Style {return Style{fg = T().title, bold = true}}
@(private = "file")
hi_st :: proc() -> Style {return Style{fg = T().hi_fg, bold = true}}
@(private = "file")
gtext :: proc() -> Style {return st(T().graph_text)}
@(private = "file")
div_st :: proc() -> Style {return st(T().div_line)}
@(private = "file")
inactive :: proc() -> Style {return st(T().inactive_fg)}
@(private = "file")
warn_st :: proc() -> Style {return st(T().available.e)}

// Number coloured by value on the cpu gradient (btop colours percentages so).
bt_pct_style :: proc(p: Maybe(f64)) -> Style {
	v, ok := p.?
	if !ok do return st(T().inactive_fg)
	return st(grad_at(T().cpu, v / 100))
}
@(private = "file")
temp_style :: proc(t: f64) -> Style {return st(grad_at(T().temp, t / 100))}

@(private = "file")
blend :: proc(a, b: Ink) -> Ink {
	return ink_rgb(u8((u16(ink_r(a)) + u16(ink_r(b))) / 2), u8((u16(ink_g(a)) + u16(ink_g(b))) / 2), u8((u16(ink_b(a)) + u16(ink_b(b))) / 2))
}
@(private = "file")
pwr_box_ink :: proc() -> Ink {return blend(T().mem_box, T().proc_box)}

// Fill default colours with the theme's: main_fg for text, main_bg for the
// background when theme_background is on.
bt_paint_theme :: proc(s: ^Screen) {
	fg := T().main_fg
	bgk := T().main_bg
	paint_bg := bt_opts.background
	for &c in s.back {
		if c.st.fg.kind == .Default do c.st.fg = fg
		if paint_bg && c.st.bg.kind == .Default do c.st.bg = bgk
	}
}

// ---------------------------------------------------------------- region writer

// Writes clipped to a rectangle; a write that starts outside it counts in
// Screen.clipped.
Reg :: struct {
	s: ^Screen,
	r: Rect,
}

reg_put :: proc(g: Reg, x, y: int, ch: rune, sty: Style) {
	if x < 0 || y < 0 || x >= g.r.w || y >= g.r.h {
		g.s.clipped += 1
		return
	}
	scr_put(g.s, g.r.x + x, g.r.y + y, ch, sty)
}

// Text at (x, y), cut at the region's right edge; returns cells used.
reg_text :: proc(g: Reg, x, y: int, str: string, sty: Style) -> int {
	if len(str) == 0 do return 0
	if x < 0 || y < 0 || x >= g.r.w || y >= g.r.h {
		g.s.clipped += 1
		return 0
	}
	return scr_text(g.s, g.r.x + x, g.r.y + y, str, sty, g.r.w - x)
}

// Right-aligned text ending at column end (exclusive).
reg_text_r :: proc(g: Reg, end, y: int, str: string, sty: Style) {
	n := ulen(str)
	if n > end do return
	reg_text(g, end - n, y, str, sty)
}

reg_sub :: proc(g: Reg, x, y, w, h: int) -> Reg {
	cx := min(x, g.r.w)
	cy := min(y, g.r.h)
	return Reg{g.s, {g.r.x + cx, g.r.y + cy, max(0, min(w, g.r.w - cx)), max(0, min(h, g.r.h - cy))}}
}

reg_graph :: proc(g: Reg, x, y, w, h: int, src: Gsrc, o: Graph_Opts) {
	if w <= 0 || h <= 0 do return
	if x + w > g.r.w || y + h > g.r.h {
		g.s.clipped += 1
		return
	}
	graph_draw(g.s, g.r.x + x, g.r.y + y, w, h, src, o)
}

@(private = "file")
reg_meter_g :: proc(g: Reg, x, y, w: int, pct: Maybe(f64), grad: Grad) {
	if w <= 0 do return
	if x + w > g.r.w || y >= g.r.h {
		g.s.clipped += 1
		return
	}
	graph_meter(g.s, g.r.x + x, g.r.y + y, w, pct, Meter_Opts{grad = grad, empty = T().meter_bg})
}

@(private = "file")
reg_meter :: proc(g: Reg, x, y, w: int, pct: Maybe(f64)) {reg_meter_g(g, x, y, w, pct, T().cpu)}

// Skinny terminals (under 40 columns): boxes keep only their top rule with
// its tags; no sides or bottom.
@(private = "file")
bare := false
BT_BARE_BELOW :: 40

@(private = "file")
frame :: proc(s: ^Screen, r: Rect, col: Ink) {
	g := Reg{s, r}
	if r.w < 2 || r.h < 2 do return
	if bare {
		for x in 0 ..< r.w do reg_put(g, x, 0, 0x2500, st(col))
		return
	}
	b := st(col)
	rd := bt_opts.rounded
	reg_put(g, 0, 0, rd ? 0x256D : 0x250C, b)
	reg_put(g, r.w - 1, 0, rd ? 0x256E : 0x2510, b)
	reg_put(g, 0, r.h - 1, rd ? 0x2570 : 0x2514, b)
	reg_put(g, r.w - 1, r.h - 1, rd ? 0x256F : 0x2518, b)
	for x in 1 ..< r.w - 1 {
		reg_put(g, x, 0, 0x2500, b)
		reg_put(g, x, r.h - 1, 0x2500, b)
	}
	for y in 1 ..< r.h - 1 {
		reg_put(g, 0, y, 0x2502, b)
		reg_put(g, r.w - 1, y, 0x2502, b)
	}
}

// A piece of a border tag: text and its style.
Seg :: struct {
	t:  string,
	st: Style,
}

@(private = "file")
tag_width :: proc(segs: []Seg) -> int {
	n := 2
	for sg in segs do n += ulen(sg.t)
	return n
}

// "┐text┌" set into the top border (or "┘text└" into the bottom one) of r
// at column x; skipped when it does not fit. Returns its width (0 if not).
@(private = "file")
tag :: proc(s: ^Screen, r: Rect, x, y: int, col: Ink, segs: []Seg, bottom: bool) -> int {
	w := tag_width(segs)
	if x < 1 || x + w + 1 > r.w || w == 2 do return 0
	g := Reg{s, r}
	reg_put(g, x, y, bottom ? 0x2518 : 0x2510, st(col))
	cx := x + 1
	for sg in segs do cx += reg_text(g, cx, y, sg.t, sg.st)
	reg_put(g, cx, y, bottom ? 0x2514 : 0x250C, st(col))
	return w
}

@(private = "file")
tag_r :: proc(s: ^Screen, r: Rect, end, y: int, col: Ink, segs: []Seg, bottom: bool) -> int {
	w := tag_width(segs)
	if end < w + 1 do return 0
	return tag(s, r, end - w, y, col, segs, bottom)
}

// btop's box: frame plus "┐title┌"; returns the inner region.
@(private = "file")
box :: proc(s: ^Screen, r: Rect, col: Ink, title: string) -> Reg {
	g := Reg{s, r}
	if r.w < 4 || r.h < 2 do return reg_sub(g, 0, 0, 0, 0)
	frame(s, r, col)
	tag(s, r, 2, 0, col, {{"", hi_st()}, {title, title_st()}}, false)
	if bare do return reg_sub(g, 0, 1, r.w, r.h - 1)
	return reg_sub(g, 1, 1, r.w - 2, r.h - 2)
}

// Text set into a border row of r at column x (skipped if it won't fit).
@(private = "file")
border_text :: proc(s: ^Screen, r: Rect, x, y: int, str: string, sty: Style) {
	n := ulen(str)
	if x < 1 || x + n + 1 > r.w do return
	reg_text(Reg{s, r}, x, y, str, sty)
}

// ---------------------------------------------------------------- sources

@(private = "file")
pick :: proc(app: ^App, h: ^Hist, z: []f32) -> Gsrc {
	return app_zoomed(app) ? gsrc_zoom(z) : gsrc_hist(h)
}

@(private = "file")
track :: proc(app: ^App, name: string) -> Gsrc {
	i, ok := tracks_find(app.tracks, name)
	if !ok do return Gsrc{}
	if app_zoomed(app) do return gsrc_zoom(app.tracks.z[i])
	return gsrc_hist(&app.tracks.hist[i])
}

// ---------------------------------------------------------------- formatting

// Byte rate with binary units: "1.21 MiB/s".
rate_str :: proc(bps: f64) -> string {
	units := [4]string{"B/s", "KiB/s", "MiB/s", "GiB/s"}
	v := bps
	i := 0
	for v >= 1024 && i < len(units) - 1 {
		v /= 1024
		i += 1
	}
	if i == 0 do return tprintf("%s %s", ff(v, 0), units[0])
	if v < 10 do return tprintf("%s %s", ff(v, 2), units[i])
	if v < 100 do return tprintf("%s %s", ff(v, 1), units[i])
	return tprintf("%s %s", ff(v, 0), units[i])
}

// Graph scale for a byte rate: 1, 2 or 5 x 10^k of the unit it is shown in.
nice_rate :: proc(mx: f64) -> f64 {
	unit: f64 = 1024
	for mx >= unit * 512 && unit < f64(u64(1) << 40) do unit *= 1024
	return nice_top(max(mx, 1024) / unit) * unit
}

@(private = "file")
mbps :: proc(bps: f64) -> string {
	m := bps * 8 / 1e6
	if m < 10 do return tprintf("%s Mbps", ff(m, 2))
	if m < 1000 do return tprintf("%s Mbps", ff(m, 1))
	return tprintf("%s Gbps", ff(m / 1000, 2))
}

@(private = "file")
mib :: proc(v: f64) -> string {return human(v * 1048576, "")}

uptime_str :: proc(secs: i64) -> string {
	if secs < 0 do return ""
	d := secs / 86400
	h := (secs % 86400) / 3600
	m := (secs % 3600) / 60
	if d > 0 do return tprintf("up %dd %02d:%02d", d, h, m)
	return tprintf("up %02d:%02d", h, m)
}

@(private = "file")
pctf :: proc(p: Maybe(f64), none := "") -> string {
	v, ok := p.?
	return ok ? tprintf("%s%%", ff(v, 0)) : none
}

// ---------------------------------------------------------------- frame

bt_draw :: proc(app: ^App) {
	s := &app.scr
	// a page taller than the window only where draw_paged says so
	app.vmax = 0
	app.vpage = 0
	if lm, have := app_loading_msg(app); have {
		draw_loading(app, lm)
		return
	}
	pw := app_power(app, app_look(app))
	// presence from the series directory, not from this sample's values
	has_power := false
	for name in app.dir.names {
		if has_prefix(name, "p.") || (len(name) > 3 && name[1] >= '0' && name[1] <= '9' && has_suffix(name, ".pw")) do has_power = true
	}
	// the GPU lives in the CPU box (mirrored graph, GPU row and detail line)
	o := app_box_opts(app, has_power)
	p := bt_plan_with(s.w, s.h, o)
	app.pv.want_procs = false
	app.pv.want_sensors = false
	bare = s.w < BT_BARE_BELOW && p.kind == .Narrow
	if p.kind == .Ticker {
		draw_ticker(app)
		return
	}
	if p.kind == .Narrow {
		if tp, ok := bt_tall_plan(s.w, p.footer_y, o).?; ok {
			draw_paged(app, tp, p.footer_y, &pw)
			return
		}
	}
	app.vscroll = 0
	draw_boxes(app, p, &pw)
	app_footer(app, p.footer_y, s.w)
	bt_paint_theme(s)
}

@(private = "file")
draw_boxes :: proc(app: ^App, p: Bt_Plan, pw: ^Power) {
	cpu_box(app, p.cpu, p.kind == .Narrow || (p.kind == .Strip && p.cpu.w < 90))
	if p.mem.h > 0 do mem_box(app, p.mem)
	if p.disks.h > 0 do disk_box(app, p.disks)
	if p.net.h > 0 do net_box(app, p.net)
	if p.power.h > 0 do power_box(app, p.power, pw)
	if p.procs.h > 0 do proc_box(app, p.procs)
	if p.sensors.h > 0 do sensors_box(app, p.sensors)
}

// Heights a stacked box needs to be readable (cpu mem disks net gpu power
// procs sensors). A narrow window that cannot give every present box this
// much (a phone in portrait, a short split) gets a page this tall that
// scrolls, instead of dropping or squeezing boxes.
@(private = "file")
TALL_H := [8]int{14, 8, 7, 8, 9, 9, 14, 9}

// The narrow plan as a page taller than avail rows, or nil when the boxes
// fit (the normal narrow plan is used). Depends on the size and the boxes
// present only, like every plan.
bt_tall_plan :: proc(w, avail: int, o: Box_Opts) -> Maybe(Bt_Plan) {
	panels := (o.procs || o.sensors) && !o.has_gpu && !o.flip
	present := [8]bool{true, true, true, true, o.has_gpu, o.has_power, panels && o.procs, panels && o.sensors}
	total := 0
	for on, i in present do if on do total += TALL_H[i]
	if total <= avail do return nil
	rects: [8]Rect
	y := 0
	for i in 0 ..< 8 {
		hh := present[i] ? TALL_H[i] : 0
		rects[i] = {0, y, present[i] ? w : 0, hh}
		y += hh
	}
	return Bt_Plan{kind = .Narrow, cpu = rects[0], mem = rects[1], disks = rects[2], net = rects[3], gpu = rects[4], power = rects[5], procs = rects[6], sensors = rects[7], footer_y = total}
}

// Draw the tall page off screen, then show its rows from app.vscroll.
@(private = "file")
draw_paged :: proc(app: ^App, tp: Bt_Plan, avail: int, pw: ^Power) {
	w := app.scr.w
	total := tp.footer_y
	scr_resize_grid(&app.vscr, w, total)
	app.vmax = total - avail
	app.vpage = avail
	app.vscroll = min(app.vscroll, app.vmax)
	scr_clear(&app.vscr)
	app.vscr.clipped = 0
	app.scr, app.vscr = app.vscr, app.scr
	app.hits.dy = app.vscroll
	app.hits.clip_h = avail
	draw_boxes(app, tp, pw)
	bt_paint_theme(&app.scr)
	app.scr, app.vscr = app.vscr, app.scr
	app.hits.dy = 0
	app.hits.clip_h = max(int)
	s := &app.scr
	s.clipped += app.vscr.clipped
	copy(s.back[:avail * w], app.vscr.back[app.vscroll * w:][:avail * w])
	app_footer(app, avail, w)
	bt_paint_theme(s)
}

// Box frames with the message in each body until the host's data arrives.
@(private = "file")
draw_loading :: proc(app: ^App, msg: string) {
	s := &app.scr
	p := bt_plan(s.w, s.h, false, false)
	bare = s.w < BT_BARE_BELOW && p.kind == .Narrow
	if p.kind == .Ticker {
		scr_text(s, 0, 0, app_host_name(app), title_st(), s.w)
		if s.h > 1 do scr_text(s, 0, 1, msg, PLAIN, s.w)
		bt_paint_theme(s)
		return
	}
	Lb :: struct {
		r:   Rect,
		col: Ink,
		t:   string,
	}
	boxes := [4]Lb{{p.cpu, T().cpu_box, "cpu"}, {p.mem, T().mem_box, "mem"}, {p.disks, T().mem_box, "disks"}, {p.net, T().net_box, "net"}}
	for b in boxes {
		if b.r.h == 0 do continue
		in_ := box(s, b.r, b.col, b.t)
		if in_.r.w == 0 || in_.r.h == 0 do continue
		m := ucut(msg, in_.r.w)
		reg_text(in_, max(in_.r.w - ulen(m), 0) / 2, in_.r.h / 2, m, PLAIN)
	}
	tag(s, p.cpu, 8, 0, T().cpu_box, {{app_host_name(app), title_st()}}, false)
	app_footer(app, p.footer_y, s.w)
	bt_paint_theme(s)
}

// s[:n] in bytes (as Zig slices), backed off to a UTF-8 boundary.
// Under 6 rows: no boxes, one line each for CPU, RAM and GPUs.
@(private = "file")
draw_ticker :: proc(app: ^App) {
	s := &app.scr
	g := Reg{s, {0, 0, s.w, s.h}}
	y := 0
	dv := app_derive(app, app_look(app))
	{
		cl := app_cached_label(app)
		x := reg_text(g, 0, 0, app_host_name(app), title_st())
		if len(cl) > 0 do x += reg_text(g, x, 0, cl, gtext())
		pw := app_power(app, app_look(app))
		pws := ""
		if t, ok := pw.total.?; ok do pws = tprintf("↯%s ", watts_str(t))
		rxs := "-"
		if v, ok := dv.rx.?; ok do rxs = mbps(v)
		txs := "-"
		if v, ok := dv.tx.?; ok do txs = mbps(v)
		right := tprintf("%s▼%s ▲%s", pws, rxs, txs)
		if x + 2 + ulen(right) <= s.w do reg_text_r(g, s.w, 0, right, PLAIN)
		y = 1
	}
	if y < s.h {
		cpu_line(app, reg_sub(g, 0, y, s.w, 1))
		y += 1
	}
	gr: [TUI_MAX_GPUS]Gpu_Row
	ng := gpu_rows(app, gr[:])
	if ram, ok := dv.ram.?; ok && y < s.h {
		tot := or0(dir_get(app.dir, "mem.total"))
		right := tprintf("%s/%s", mib(tot * ram / 100), mib(tot))
		meter_line(reg_sub(g, 0, y, s.w, 1), "RAM", ram, Gsrc{}, 100, right)
		y += 1
	}
	for r in gr[:ng] {
		if y >= s.h do break
		gpu_line(app, reg_sub(g, 0, y, s.w, 1), r)
		y += 1
	}
	if y < s.h && app.status_len > 0 do reg_text(g, 0, y, app_status(app), warn_st())
	bt_paint_theme(s)
}

// "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history.
@(private = "file")
meter_line :: proc(g: Reg, label: string, pct: Maybe(f64), hist: Gsrc, top: f64, right: string) {
	w := g.r.w
	reg_text(g, 0, 0, label, BOLD)
	lw := ulen(label) + 1
	rw := ulen(right)
	room := max(w - (lw + 5 + 1 + rw), 0)
	spark := hist.kind != .None && room >= 20 ? room / 3 : 0
	mw := max(room - (spark > 0 ? spark + 1 : 0), 0)
	if mw > 0 do reg_meter_g(g, lw, 0, mw, pct, T().used)
	reg_text_r(g, lw + mw + 5, 0, pctf(pct, "n/a"), bt_pct_style(pct))
	if spark > 0 do reg_graph(g, lw + mw + 6, 0, spark, 1, hist, graph_opts(top = top, color = .Value, grad = T().used, baseline = T().inactive_fg))
	reg_text_r(g, w, 0, right, PLAIN)
}

// ---------------------------------------------------------------- power

@(private = "file")
power_box :: proc(app: ^App, r: Rect, pw: ^Power) {
	s := &app.scr
	in_ := box(s, r, pwr_box_ink(), "power")
	if in_.r.w < 12 || in_.r.h < 1 do return
	d := app.dir
	x := reg_text(in_, 0, 0, "↯ ", warn_st())
	if t, ok := pw.total.?; ok {
		x += reg_text(in_, x, 0, watts_str(t), BOLD)
		x += reg_text(in_, x, 0, tprintf(" total · %s", pw.label), PLAIN)
	} else {
		x += reg_text(in_, x, 0, "total n/a", PLAIN)
	}
	if b, ok := dir_get(d, "batt").?; ok {
		e := tprintf("batt %s%%%s", ff(b, 0), or0(dir_get(d, "ac")) > 0 ? " AC" : "")
		if x + 2 + ulen(e) <= in_.r.w do reg_text_r(in_, in_.r.w, 0, e, PLAIN)
	}
	// bottom-up: note, cost, parts; the graph takes what is left
	price, has_price := tinfo_num(&app.info, "price_per_kwh").?
	has_cost := has_price && (app_zoomed(app) || pw.total != nil)
	has_note := len(pw.note) > 0
	tail := (has_cost ? 1 : 0) + (has_note ? 1 : 0)
	parts_rows := min(pw.n, max(in_.r.h - (1 + tail), 0))
	gh := max(in_.r.h - (1 + parts_rows + tail), 0)
	y := 1
	if gh > 0 {
		src := pick(app, &app.h_watts, app.z.watts[:app.z.n])
		limits: f64 = 0
		for pt in pw.parts[:pw.n] do limits += or0(pt.limit)
		top := nice_top(max(max(gsrc_max(src, 2 * in_.r.w), limits), 1))
		reg_graph(in_, 0, y, in_.r.w, gh, src, graph_opts(top = top, grad = T().cpu))
		if in_.r.w > 10 do reg_text(in_, 0, y, watts_str(top), PLAIN)
		y += gh
	}
	ref := pw.total.? or_else 1
	lw := 4
	for pt in pw.parts[:pw.n] {
		ref = max(ref, or0(pt.w))
		lw = max(lw, len(pt.label))
	}
	for pt in pw.parts[:parts_rows] {
		g := reg_sub(in_, 0, y, in_.r.w, 1)
		y += 1
		reg_text(g, 0, 0, pt.label, BOLD)
		w, ok := pt.w.?
		if !ok {
			reg_text_r(g, g.r.w, 0, "n/a", PLAIN)
			continue
		}
		share: string
		if l, lok := pt.limit.?; lok do share = tprintf("%s of %sW", watts_str(w), ff(l, 0))
		else if pw.total != nil do share = tprintf("%s %s%%", watts_str(w), lpad(ff(100 * w / ref, 0), 3))
		else do share = watts_str(w)
		rw := ulen(share)
		if g.r.w > lw + 1 + rw + 2 do reg_meter(g, lw + 1, 0, g.r.w - lw - 1 - rw - 1, 100 * w / (pt.limit.? or_else ref))
		reg_text_r(g, g.r.w, 0, share, PLAIN)
	}
	if has_cost && y < in_.r.h {
		cur := tinfo_or(&app.info, "currency", "$")
		line: string
		if app_zoomed(app) {
			line = tprintf("%s window: %s kWh = %s%s (%s%s/kWh)", tui_mode_name[app.mode], ff(app.z.kwh, 2), cur, ff(app.z.kwh * price, 2), cur, ff(price, 2))
		} else {
			line = cost_line(app, pw.total.?, pw.label, price, cur)
		}
		reg_text(in_, 0, y, line, PLAIN)
		y += 1
	}
	if has_note && y < in_.r.h do reg_text(in_, 0, y, pw.note, PLAIN)
}

// "E 36% P 27% · max c2 57% · 3 of 12 ≥90%".
@(private = "file")
core_summary :: proc(app: ^App, nc: int) -> string {
	if nc == 0 do return ""
	d := app.dir
	top := 0
	topv: f64 = -1
	hot := 0
	for i in 0 ..< nc {
		v := or0(dir_get(d, tprintf("c.%d", i)))
		if v > topv {
			topv = v
			top = i
		}
		if v >= 90 do hot += 1
	}
	ep := ""
	if e, ok := dir_get(d, "cpu.e").?; ok {
		if pp, ok2 := dir_get(d, "cpu.p").?; ok2 do ep = tprintf("E %s%% P %s%% · ", ff(e, 0), ff(pp, 0))
	}
	hots := hot > 0 ? tprintf(" · %d of %d ≥90%%", hot, nc) : ""
	return tprintf("%smax c%d %s%%%s", ep, top, ff(topv, 0), hots)
}

@(private = "file")
count_cores :: proc(app: ^App) -> int {
	n := 0
	for n < 512 && dir_has(app.dir, tprintf("c.%d", n)) do n += 1
	return n
}

@(private = "file")
cpu_watts :: proc(app: ^App) -> Maybe(f64) {
	d := app.dir
	if v, ok := dir_get(d, "p.pkg").?; ok do return v
	if v, ok := dir_get(d, "p.apu.cpu").?; ok do return v
	if dir_get(d, "p.sys") != nil || dir_get(d, "p.gpu") != nil do return dir_get(d, "p.cpu")
	return nil
}

Gpu_Row :: struct {
	label:  string,
	prefix: string,
	util:   Maybe(f64),
	used:   Maybe(f64),
	total:  Maybe(f64),
	temp:   Maybe(f64),
	watts:  Maybe(f64),
	gi:     int,
	kind:   Gpu_Kind,
}

@(private = "file")
gpu_rows :: proc(app: ^App, out: []Gpu_Row) -> int {
	gd: [TUI_MAX_GPUS]Gpu_Desc
	ng := app_gpus(app, gd[:])
	d := app.dir
	n := 0
	for g, gi in gd[:ng] {
		if n == len(out) do break
		pre := g.prefix
		row := Gpu_Row{label = ng > 1 ? tprintf("GPU%d", gi) : "GPU", gi = gi, kind = g.kind, prefix = pre}
		row.util = dir_get(d, tprintf("%s.u", pre))
		switch g.kind {
		case .Nvidia:
			row.used = dir_get(d, tprintf("%s.mem", pre))
			row.total = dir_get(d, tprintf("%s.memt", pre))
			row.temp = dir_get(d, tprintf("%s.t", pre))
			row.watts = dir_get(d, tprintf("%s.pw", pre))
		case .Amd:
			row.used = dir_get(d, tprintf("%s.vram", pre))
			row.total = dir_get(d, tprintf("%s.vramt", pre))
			row.temp = dir_get(d, "t.agpu")
			if row.temp == nil do row.temp = dir_get(d, tprintf("%s.t", pre))
			row.watts = dir_get(d, "p.apu.gfx")
			if row.watts == nil do row.watts = dir_get(d, tprintf("%s.pw", pre))
		case .Apple:
			row.used = dir_get(d, tprintf("%s.mem", pre))
			row.total = dir_get(d, tprintf("%s.memt", pre))
			row.temp = dir_get(d, tprintf("%s.t", pre))
			row.watts = dir_get(d, "p.gpu")
		}
		out[n] = row
		n += 1
	}
	return n
}

@(private = "file")
cpu_box :: proc(app: ^App, r: Rect, narrow: bool) {
	s := &app.scr
	d := app.dir
	col := T().cpu_box
	in_ := box(s, r, col, "cpu")
	if in_.r.w == 0 || in_.r.h == 0 do return
	// top border: host (and cache age), clock, then from the right the
	// interval/zoom control, battery and total power
	{
		hx :: 9
		cl := app_cached_label(app)
		host := app_host_name(app)
		host_w := tag_width({{host, PLAIN}, {cl, PLAIN}})
		// the right-hand tags may squeeze the host name down to 6 columns
		x := hx + min(host_w, 6)
		// right to left by priority: interval, battery (its meter goes
		// first when short of room), power; the centred clock only takes
		// what is left, so narrow windows keep the battery
		zl := app_zoomed(app) ? tprintf("zoom %s", tui_mode_name[app.mode]) : tprintf("%ds", app.interval_s)
		end := r.w - 1
		end = max(end - tag_r(s, r, end, 0, col, {{zl, title_st()}}, false), 0)
		if bt_opts.battery {
			if b, ok := dir_get(d, "batt").?; ok {
				charging := or0(dir_get(d, "ac")) > 0
				sym := b >= 99.5 && charging ? "■" : charging ? "▲" : "▼"
				bt := tprintf("BAT%s %s%% ", sym, ff(b, 0))
				mw := 10
				full := tag_width({{bt, PLAIN}}) + mw
				short := tag_width({{bt[:len(bt) - 1], PLAIN}})
				if end > x + full + 1 {
					bx := end - full
					tag(s, r, bx, 0, col, {{bt, title_st()}}, false)
					// the meter sits inside the tag, before its closing corner
					g := Reg{s, r}
					mx := bx + 1 + ulen(bt)
					reg_put(g, mx + mw, 0, 0x250C, st(col))
					graph_meter(s, r.x + mx, r.y, mw, b, Meter_Opts{grad = T().cpu, empty = T().meter_bg, reverse = true})
					end = bx
				} else if end > x + short + 1 {
					end = max(end - tag_r(s, r, end, 0, col, {{bt[:len(bt) - 1], title_st()}}, false), 0)
				} else {
					// skinny: "■100%"
					tiny := tprintf("%s%s%%", sym, ff(b, 0))
					if end > x + ulen(tiny) + 3 do end = max(end - tag_r(s, r, end, 0, col, {{tiny, title_st()}}, false), 0)
				}
			}
		}
		if w, ok := app_power(app, app_look(app)).total.?; ok {
			t := tprintf("↯%s", watts_str(w))
			// power does not squeeze the host name (only the battery may)
			if end > hx + host_w + ulen(t) + 3 do end = max(end - tag_r(s, r, end, 0, col, {{t, warn_st()}}, false), 0)
		}
		// host, truncated to the room the right-hand tags left
		{
			room := max(end - (hx + 1), 0)
			x = hx
			if host_w <= room {
				x += tag(s, r, hx, 0, col, {{host, title_st()}, {cl, gtext()}}, false)
			} else if room >= 5 {
				x += tag(s, r, hx, 0, col, {{ucut(host, room - 2), title_st()}}, false)
			}
		}
		clock := app_clock(app)
		cw := ulen(clock) + 2
		cx := max(r.w - cw, 0) / 2
		if cx > x + 1 && cx + cw + 1 < end do tag(s, r, cx, 0, col, {{clock, title_st()}}, false)
	}
	if app_zoomed(app) {
		zl := tprintf("%s → %s (%s)", fmt_local(app.z.start)[5:], fmt_local(app.z.end)[5:], string(app.z.tier[:app.z.tlen]))
		if !bare do tag(s, r, 2, r.h - 1, col, {{zl, warn_st()}}, true)
	}
	nc := count_cores(app)
	gr: [TUI_MAX_GPUS]Gpu_Row
	ng := gpu_rows(app, gr[:])
	has_load := dir_has(d, "load1")

	if narrow {
		// graph on top, then the CPU line, compact per-core numbers, GPUs, load
		w := in_.r.w
		num_rows := core_number_rows(app, nc, w)
		nd := 0
		for g in gr[:ng] do if has_detail(app, g) do nd += 1
		ndet := nd > 0 && in_.r.h >= 1 + num_rows + ng + nd + (has_load ? 1 : 0) + 4 ? 1 : 0
		lines := 1 + num_rows + ng + ndet * nd + (has_load ? 1 : 0)
		summary_on := nc > 0 && in_.r.h >= lines + 4
		if summary_on do lines += 1
		gh := in_.r.h > lines + 1 ? in_.r.h - lines : 1
		cpu_graph(app, reg_sub(in_, 0, 0, w, gh), ng)
		y := gh
		if y < in_.r.h {
			cpu_line(app, reg_sub(in_, 0, y, w, 1))
			y += 1
		}
		if y < in_.r.h do y += core_numbers(app, reg_sub(in_, 0, y, w, in_.r.h - y), nc)
		if summary_on && y < in_.r.h {
			reg_text(in_, 0, y, core_summary(app, nc), gtext())
			y += 1
		}
		for g in gr[:ng] {
			if y >= in_.r.h do break
			gpu_line(app, reg_sub(in_, 0, y, w, 1), g)
			y += 1
			if ndet == 1 && y < in_.r.h && gpu_detail(app, reg_sub(in_, 0, y, w, 1), g) do y += 1
		}
		if has_load && y < in_.r.h do load_line(app, reg_sub(in_, 0, y, w, 1), false)
		return
	}

	// inner info box on the right, sized to its content and centred
	lw := max(3, ulen(tprintf("C%d", max(nc - 1, 0))))
	// the GPU detail line is optional: only when the cores still fit in
	// two columns with it
	base_rows := 1 + ng + (has_load ? 1 : 0)
	ndet_rows := 0
	for g in gr[:ng] do if has_detail(app, g) do ndet_rows += 1
	det := ndet_rows > 0 && in_.r.h >= 2 + base_rows + ndet_rows + (nc + 1) / 2 ? 1 : 0
	fixed_rows := base_rows + det * ndet_rows
	avail_rows := max(in_.r.h - (2 + fixed_rows), 0)
	cols := nc >= 4 ? 2 : 1
	for avail_rows > 0 && cols * avail_rows < nc do cols += 1
	core_rows := nc == 0 ? 0 : min(avail_rows, (nc + cols - 1) / cols)
	// per-core temperatures only where the host reports them
	temp_on := bt_opts.coretemp && dir_has(d, "t.c.0")
	max_panel := in_.r.w * 48 / 100
	temp_w := temp_on ? 1 + 5 + 6 : 0
	gw := temp_on ? 10 : 16
	ew := 0
	panel_w := 0
	for {
		ew = lw + 1 + gw + 5 + temp_w
		panel_w = cols * ew + (cols - 1) + 2
		if panel_w <= max_panel || gw == 0 do break
		gw -= 1
	}
	panel_w = min(max_panel, max(panel_w, 44))
	ew = (panel_w - 2 - (cols - 1)) / cols
	gw = max(ew - (lw + 1 + 5 + temp_w), 0)
	panel_h := min(in_.r.h, 2 + core_rows + fixed_rows)
	graph_w := in_.r.w - panel_w
	cpu_graph(app, reg_sub(in_, 0, 0, graph_w, in_.r.h), ng)
	pr := Rect{in_.r.x + graph_w, in_.r.y + (in_.r.h - panel_h) / 2, panel_w, panel_h}
	frame(s, pr, T().div_line)
	pin := reg_sub(Reg{s, pr}, 1, 1, max(pr.w - 2, 0), max(pr.h - 2, 0))
	{
		model := app_cpu_model(app)
		freq := ""
		if bt_opts.cpu_freq {
			if m, ok := dir_get(d, "cpu.mhz").?; ok do freq = m >= 1000 ? tprintf("%s GHz", ff(m / 1000, 1)) : tprintf("%s MHz", ff(m, 0))
		}
		fw := len(freq) > 0 ? ulen(freq) + 3 : 0
		tag(s, pr, 2, 0, T().div_line, {{ucut(model, pr.w - (fw + 6)), title_st()}}, false)
		if len(freq) > 0 do tag_r(s, pr, pr.w - 1, 0, T().div_line, {{freq, title_st()}}, false)
		sum := core_summary(app, nc)
		if len(sum) > 0 && pr.h > 2 do tag(s, pr, 2, pr.h - 1, T().div_line, {{sum, gtext()}}, true)
	}
	if pin.r.w == 0 || pin.r.h == 0 do return
	y := 0
	cpu_line(app, reg_sub(pin, 0, y, pin.r.w, 1))
	y += 1
	if core_rows > 0 {
		for i in 0 ..< nc {
			c := i / core_rows
			row := i % core_rows
			if c >= cols || y + row >= pin.r.h do continue
			x0 := c * (ew + 1)
			if c > 0 do reg_put(pin, x0 - 1, y + row, 0x2502, div_st())
			core_entry(app, reg_sub(pin, x0, y + row, ew, 1), i, lw, gw, temp_on)
		}
		y += core_rows
	}
	if has_load && y < pin.r.h {
		load_line(app, reg_sub(pin, 0, y, pin.r.w, 1), true)
		y += 1
	}
	for g in gr[:ng] {
		if y >= pin.r.h do break
		gpu_line(app, reg_sub(pin, 0, y, pin.r.w, 1), g)
		y += 1
		if det == 1 && y < pin.r.h && gpu_detail(app, reg_sub(pin, 0, y, pin.r.w, 1), g) do y += 1
	}
}

// The GPU details as one dim line under the GPU row: SM clock and throttle
// reason (NVIDIA), power against its limit, the shared pool (AMD GTT).
@(private = "file")
has_detail :: proc(app: ^App, row: Gpu_Row) -> bool {
	d := app.dir
	pre := row.prefix
	switch row.kind {
	case .Nvidia:
		return dir_has(d, tprintf("%s.sm", pre)) || dir_has(d, tprintf("%s.pl", pre))
	case .Amd:
		return dir_has(d, tprintf("%s.gttt", pre)) || dir_has(d, tprintf("%s.pl", pre))
	case .Apple:
		return dir_has(d, tprintf("%s.pl", pre))
	}
	return false
}

@(private = "file")
gpu_detail :: proc(app: ^App, g: Reg, row: Gpu_Row) -> bool {
	d := app.dir
	pre := row.prefix
	parts: [4]string
	np := 0
	warn := false
	if row.kind == .Nvidia {
		if clk, ok := dir_get(d, tprintf("%s.sm", pre)).?; ok {
			thr: u32 = 0
			if v, ok2 := dir_get(d, tprintf("%s.thr", pre)).?; ok2 do thr = u32(clamp_usize(v, int(max(u32))))
			why := thr & 0x20 != 0 || thr & 0x40 != 0 ? " · thermal throttle" : thr & 0x4 != 0 ? " · power cap" : ""
			if len(why) > 0 do warn = true
			parts[np] = tprintf("%s MHz%s", ff(clk, 0), why)
			np += 1
		}
	}
	if w, ok := row.watts.?; ok {
		if l, ok2 := dir_get(d, tprintf("%s.pl", pre)).?; ok2 && l > 0 {
			parts[np] = tprintf("%s of %sW (%s%%)", watts_str(w), ff(l, 0), ff(100 * w / l, 0))
			np += 1
		}
	}
	if row.kind == .Amd {
		if u, ok := dir_get(d, tprintf("%s.gtt", pre)).?; ok {
			if t, ok2 := dir_get(d, tprintf("%s.gttt", pre)).?; ok2 && t > 0 {
				parts[np] = tprintf("shared %s/%s", mib(u), mib(t))
				np += 1
			}
		}
	}
	if np == 0 do return false
	x := 4
	for t, i in parts[:np] {
		sep := i > 0 ? 3 : 0
		if x + sep + ulen(t) > g.r.w do break
		if i > 0 do x += reg_text(g, x, 0, " · ", gtext())
		x += reg_text(g, x, 0, t, warn && i == 0 ? warn_st() : gtext())
	}
	return true
}

// btop's CPU graph: total CPU upward; the lower half shows the GPU total
// downward on GPU hosts, or the CPU again inverted, or nothing.
@(private = "file")
cpu_graph :: proc(app: ^App, g: Reg, ng: int) {
	w := g.r.w
	h := g.r.h
	if w == 0 || h == 0 do return
	cpu_src := pick(app, &app.h_cpu, app.z.cpu[:app.z.n])
	grad := T().cpu
	defer if bt_opts.uptime {
		if boot, ok := tinfo_num(&app.info, "boot").?; ok {
			t := app.last_t > 0 ? app.last_t : now()
			u := tprintf(" %s", uptime_str(sat_sub(t, sat_i64(boot))))
			if h >= 3 && w > ulen(u) + 2 do reg_text(g, 0, h - 1, u, gtext())
		}
	}
	if bt_opts.single_graph || h < 4 {
		reg_graph(g, 0, 0, w, h, cpu_src, graph_opts(grad = grad))
		return
	}
	// GPU totals below whenever the host has any GPU
	gd: [TUI_MAX_GPUS]Gpu_Desc
	ms: Max_Src
	ngd := min(ng, app_gpus(app, gd[:]))
	for gi in 0 ..< ngd {
		if ms.n == len(ms.srcs) do continue
		ms.srcs[ms.n] = pick(app, &app.h_gpu[gi], app.z.gpu[gi][:app.z.n])
		ms.n += 1
	}
	if ms.n > 0 {
		up := (h - 1) / 2
		dn := h - 1 - up
		reg_graph(g, 0, 0, w, up, cpu_src, graph_opts(grad = grad))
		// separator: "────total─▲▼─gpu-totals────"
		for x in 0 ..< w do reg_put(g, x, up, 0x2500, div_st())
		lbl := "total ▲▼ gpu-totals"
		lx := max(w - ulen(lbl), 0) / 2
		if w > ulen(lbl) + 2 do reg_text(g, lx, up, lbl, gtext())
		reg_graph(g, 0, up + 1, w, dn, Gsrc{kind = .Max, m = &ms}, graph_opts(grad = grad, dir = bt_opts.invert_lower ? .Down : .Up))
		return
	}
	up := (h + 1) / 2
	reg_graph(g, 0, 0, w, up, cpu_src, graph_opts(grad = grad))
	reg_graph(g, 0, up, w, h - up, cpu_src, graph_opts(grad = grad, dir = bt_opts.invert_lower ? .Down : .Up))
}

// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W"
@(private = "file")
cpu_line :: proc(app: ^App, g: Reg) {
	d := app.dir
	w := g.r.w
	cpu := dir_get(d, "cpu")
	temp := dir_get(d, "t.cpu")
	tv, has_temp := temp.?
	ttxt := has_temp ? tprintf("%s°C", ff(tv, 0)) : ""
	watts := ""
	if x, ok := cpu_watts(app).?; ok do watts = watts_str(x)
	right := 5
	if len(ttxt) > 0 do right += 1 + ulen(ttxt)
	if len(watts) > 0 do right += 1 + ulen(watts)
	spark := has_temp && w >= 4 + right + 16 ? 5 : 0
	mw := max(w - (4 + right + (spark > 0 ? spark + 1 : 0)), 0)
	reg_text(g, 0, 0, "CPU", BOLD)
	if mw > 0 do reg_meter(g, 4, 0, mw, cpu)
	x := 4 + mw
	reg_text_r(g, x + 5, 0, pctf(cpu), bt_pct_style(cpu))
	x += 5
	if spark > 0 {
		reg_graph(g, x + 1, 0, spark, 1, track(app, "t.cpu"), graph_opts(grad = T().temp, color = .Value, baseline = T().inactive_fg))
		x += spark + 1
	}
	if len(ttxt) > 0 {
		x += 1
		x += reg_text(g, x, 0, ttxt, temp_style(tv))
	}
	if len(watts) > 0 && x + 1 + ulen(watts) <= w do reg_text(g, x + 1, 0, watts, PLAIN)
}

// "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C"
@(private = "file")
core_entry :: proc(app: ^App, g: Reg, i, lw, gw: int, temp_on: bool) {
	reg_text(g, 0, 0, tprintf("C%d", i), BOLD)
	x := lw + 1
	name := tprintf("c.%d", i)
	if gw > 0 {
		reg_graph(g, x, 0, gw, 1, track(app, name), graph_opts(grad = T().cpu, color = .Value, baseline = T().inactive_fg))
		x += gw
	}
	v := dir_get(app.dir, name)
	reg_text_r(g, x + 5, 0, pctf(v), bt_pct_style(v))
	x += 5
	if temp_on {
		tname := tprintf("t.c.%d", i)
		if x + 6 <= g.r.w do reg_graph(g, x + 1, 0, 5, 1, track(app, tname), graph_opts(grad = T().temp, color = .Value, baseline = T().inactive_fg))
		x += 6
		if t, ok := dir_get(app.dir, tname).?; ok do reg_text_r(g, min(g.r.w, x + 6), 0, tprintf("%s°C", ff(t, 0)), temp_style(t))
	}
}

@(private = "file")
cores_brk :: proc(app: ^App, nc: int) -> int {
	if e, ok := tinfo_num(&app.info, "cores.e").?; ok do return clamp_usize(e, nc)
	return -1
}

// Per-core percentages as compact numbers ("51 50 │ 72 53 ..."), wrapping.
@(private = "file")
core_number_rows :: proc(app: ^App, nc, w: int) -> int {
	rows := 1
	x := 0
	brk := cores_brk(app, nc)
	for i in 0 ..< nc {
		v := or0(dir_get(app.dir, tprintf("c.%d", i)))
		l := v >= 99.5 ? 3 : v >= 9.5 ? 2 : 1
		need := (x > 0 ? 1 : 0) + (brk == i && i > 0 ? 2 : 0) + l
		if x > 0 && x + need > w {
			rows += 1
			x = 0
		}
		x += need
	}
	return nc == 0 ? 0 : rows
}

@(private = "file")
core_numbers :: proc(app: ^App, g: Reg, nc: int) -> int {
	if nc == 0 do return 0
	x, y := 0, 0
	brk := cores_brk(app, nc)
	for i in 0 ..< nc {
		v := dir_get(app.dir, tprintf("c.%d", i))
		t := ff(clamp(or0(v), 0, 100), 0)
		sep := brk == i && i > 0
		need := (x > 0 ? 1 : 0) + (sep ? 2 : 0) + len(t)
		if x > 0 && x + need > g.r.w {
			y += 1
			x = 0
		}
		if y >= g.r.h do return y
		if x > 0 do x += 1
		if sep {
			reg_put(g, x, y, 0x2502, PLAIN)
			x += 2
		}
		x += reg_text(g, x, y, t, bt_pct_style(v))
	}
	return y + 1
}

// "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W"; fields drop from the right.
@(private = "file")
gpu_line :: proc(app: ^App, g: Reg, row: Gpu_Row) {
	w := g.r.w
	mem := ""
	if u, ok := row.used.?; ok {
		if t, ok2 := row.total.?; ok2 do mem = tprintf("%s/%s", mib(u), mib(t))
	}
	tv, has_temp := row.temp.?
	temp := has_temp ? tprintf("%s°C", ff(tv, 0)) : ""
	watts := ""
	if x, ok := row.watts.?; ok do watts = watts_str(x)
	lw := max(4, ulen(row.label) + 1)
	// optional parts, dropped from the right: watts, temp, temp history,
	// memory, util history
	lens := [5]int{6, ulen(mem), 6, ulen(temp), ulen(watts)}
	if len(mem) == 0 do lens[1] = 0
	if !has_temp do lens[2] = 0
	right := 5
	for l in lens do if l > 0 do right += 1 + l
	k := len(lens)
	for k > 0 && lw + 8 + right > w {
		k -= 1
		if lens[k] > 0 do right -= 1 + lens[k]
		lens[k] = 0
	}
	mw := max(w - (lw + right), 0)
	reg_text(g, 0, 0, row.label, BOLD)
	if mw > 0 do reg_meter(g, lw, 0, mw, row.util)
	x := lw + mw
	reg_text_r(g, x + 5, 0, pctf(row.util), bt_pct_style(row.util))
	x += 5
	if lens[0] > 0 {
		reg_graph(g, x + 1, 0, 5, 1, pick(app, &app.h_gpu[row.gi], app.z.gpu[row.gi][:app.z.n]), graph_opts(grad = T().cpu, color = .Value, baseline = T().inactive_fg))
		x += 6
	}
	if lens[1] > 0 {
		x += 1
		x += reg_text(g, x, 0, mem, PLAIN)
	}
	if lens[2] > 0 {
		reg_graph(g, x + 1, 0, 5, 1, track(app, tprintf("%s.t", row.prefix)), graph_opts(grad = T().temp, color = .Value, baseline = T().inactive_fg))
		x += 6
	}
	if lens[3] > 0 {
		x += 1
		x += reg_text(g, x, 0, temp, temp_style(tv))
	}
	if lens[4] > 0 {
		x += 1
		x += reg_text(g, x, 0, watts, PLAIN)
	}
}

// "Load avg: 9.32 9.42 9.36", right-aligned in the info box.
@(private = "file")
load_line :: proc(app: ^App, g: Reg, right: bool) {
	d := app.dir
	l1, ok := dir_get(d, "load1").?
	if !ok do return
	t: string
	if l5, ok5 := dir_get(d, "load5").?; ok5 {
		t = tprintf("%s %s %s", ff(l1, 2), ff(l5, 2), ff(or0(dir_get(d, "load15")), 2))
	} else {
		t = ff(l1, 2)
	}
	nc := tinfo_num(&app.info, "cores").? or_else 1
	x0 := right ? max(g.r.w - (10 + ulen(t)), 0) : 0
	x := x0 + reg_text(g, x0, 0, "Load avg: ", PLAIN)
	reg_text(g, x, 0, t, bt_pct_style(100 * l1 / max(nc, 1)))
}

// ---------------------------------------------------------------- memory

// vitals' four memory kinds in the theme's hues: app = used, wired =
// available, comp = a blend of used and cached, cache = cached.
mem_inks :: proc() -> [4]Ink {
	t := T()
	return {t.used.e, t.available.e, blend(t.used.e, t.cached.e), t.cached.m}
}

@(private = "file")
mem_names_mac := [4]string{"app", "wired", "comp", "cache"}
@(private = "file")
mem_names_linux := [4]string{"used", "kernel", "zram", "cache"}

@(private = "file")
mem_box :: proc(app: ^App, r: Rect) {
	s := &app.scr
	d := app.dir
	in_ := box(s, r, T().mem_box, "mem")
	if in_.r.w < 8 || in_.r.h == 0 do return
	if pm, ok := dir_get(d, "psi.mem").?; ok && pm >= 1 {
		if !bare do border_text(s, r, 2, r.h - 1, tprintf(" memory pressure %s%% stalled · io %s%% ", ff(pm, 0), ff(or0(dir_get(d, "psi.io")), 0)), warn_st())
	}
	total, ok := dir_get(d, "mem.total").?
	if !ok {
		reg_text(in_, 0, 0, "no memory data", PLAIN)
		return
	}
	if app.mem_split {
		mem_split(app, in_, total)
		return
	}
	inks := mem_inks()
	comp_name := dir_has(d, "mem.comp") ? "mem.comp" : dir_has(d, "zram.mem") ? "zram.mem" : ""
	v := [4]f64{or0(dir_get(d, "mem.app")), or0(dir_get(d, "mem.wired")), len(comp_name) > 0 ? or0(dir_get(d, comp_name)) : 0, 0}
	free := or0(dir_get(d, "mem.free"))
	rest := max(0, total - v[0] - v[1] - v[2] - free)
	v[3] = min(dir_get(d, "mem.cache").? or_else rest, rest)
	used := v[0] + v[1] + v[2]
	pct := 100 * used / max(total, 1)
	// narrow boxes: used only, so the meter keeps at least 6 cells
	full := tprintf("%s/%s", mib(used), mib(total))
	right := in_.r.w >= 4 + 6 + 5 + ulen(full) + 1 ? full : mib(used)
	reg_text(in_, 0, 0, "RAM", BOLD)
	bw := max(in_.r.w - (4 + 5 + ulen(right) + 1), 0)
	if bw > 0 {
		acc: f64 = 0
		drawn := 0
		for k in 0 ..< 4 {
			if k == 2 && len(comp_name) == 0 do continue
			acc += v[k]
			upto := int(roundf(clamp(acc / total, 0, 1) * f64(bw)))
			for ; drawn < upto; drawn += 1 do reg_put(in_, 4 + drawn, 0, 0x25A0, Style{fg = inks[k]})
		}
		for ; drawn < bw; drawn += 1 do reg_put(in_, 4 + drawn, 0, 0x25A0, Style{fg = T().meter_bg})
	}
	reg_text_r(in_, 4 + bw + 5, 0, tprintf("%s%%", ff(pct, 0)), bt_pct_style(pct))
	reg_text_r(in_, in_.r.w, 0, right, PLAIN)
	if in_.r.h < 2 do return
	// legend, wrapped onto a second row when the box is narrow
	x := 0
	ly := 1
	linux := tinfo_or(&app.info, "os", "") == "linux"
	names := linux ? &mem_names_linux : &mem_names_mac
	avail := dir_get(d, "mem.avail")
	for k in 0 ..< 6 {
		if k == 2 && len(comp_name) == 0 do continue
		if k == 5 && (!linux || avail == nil) do continue
		t: string
		if k < 4 do t = tprintf("%s %s", names[k], mib(v[k]))
		else if k == 4 do t = tprintf("free %s", mib(free))
		else do t = tprintf("avail %s", mib(avail.?))
		tst := k < 4 ? PLAIN : st(T().free.m)
		need := ulen(t) + (k < 4 ? 1 : 0)
		if x > 0 && x + need > in_.r.w {
			if ly + 1 >= max(in_.r.h - 1, 0) do break
			ly += 1
			x = 0
		}
		if k < 4 do x += reg_text(in_, x, ly, "■", Style{fg = inks[k]})
		x += reg_text(in_, x, ly, t, tst) + 1
	}
	if in_.r.h < ly + 2 do return
	// the rest: the same stack over time, as a braille area chart
	srcs := [4]Gsrc{track(app, "mem.app"), track(app, "mem.wired"), len(comp_name) > 0 ? track(app, comp_name) : Gsrc{}, track(app, "mem.cache")}
	stacked_graph(reg_sub(in_, 0, ly + 1, in_.r.w, in_.r.h - ly - 1), srcs[:], inks[:], total)
}

// Braille stacked area chart: each sample stacks srcs[0..] from the bottom;
// a cell takes the colour of the segment covering most of its dots.
stacked_graph :: proc(g: Reg, srcs: []Gsrc, inks: []Ink, top: f64) {
	w := g.r.w
	h := g.r.h
	if w == 0 || h == 0 || !(top > 0) do return
	n := 2 * w
	dots := h * 4
	cum: [2][5]int
	ns := len(srcs)
	for cx in 0 ..< w {
		for sub in 0 ..< 2 {
			acc: f64 = 0
			cum[sub][0] = 0
			for src, k in srcs {
				x := gsrc_at(src, n, 2 * cx + sub)
				if !math.is_nan(x) do acc += f64(x)
				cum[sub][k + 1] = int(roundf(clamp(acc / top, 0, 1) * f64(dots)))
			}
		}
		for row in 0 ..< h {
			base := (h - 1 - row) * 4 // dots below this row
			fl := min(4, max(cum[0][ns] - base, 0))
			fr := min(4, max(cum[1][ns] - base, 0))
			cs := Style{}
			if fl == 0 && fr == 0 {
				reg_put(g, cx, row, ' ', cs)
				continue
			}
			best, best_n := 0, 0
			for k in 0 ..< ns {
				cnt := 0
				for sub in 0 ..< 2 {
					lo := max(cum[sub][k], base)
					hi := min(cum[sub][k + 1], base + 4)
					cnt += max(hi - lo, 0)
				}
				if cnt > best_n {
					best_n = cnt
					best = k
				}
			}
			cs.fg = inks[best]
			reg_put(g, cx, row, graph_cell(fl, fr, .Up), cs)
		}
	}
}

@(private = "file")
mem_grad :: proc(series: string) -> Grad {
	if has_suffix(series, ".avail") do return T().available
	if has_suffix(series, ".cache") do return T().cached
	if has_suffix(series, ".free") do return T().free
	return T().used
}

// mem_graphs = "split": one labelled history per kind.
@(private = "file")
mem_split :: proc(app: ^App, in_: Reg, total: f64) {
	d := app.dir
	Item :: struct {
		label, series: string,
	}
	mac_items := [5]Item{{"App", "mem.app"}, {"Wired", "mem.wired"}, {"Compressed", "mem.comp"}, {"Cached", "mem.cache"}, {"Free", "mem.free"}}
	linux_items := [6]Item{{"Used", "mem.app"}, {"Kernel", "mem.wired"}, {"Zram", "zram.mem"}, {"Cached", "mem.cache"}, {"Free", "mem.free"}, {"Available", "mem.avail"}}
	items := tinfo_or(&app.info, "os", "") == "macos" ? mac_items[:] : linux_items[:]
	reg_text(in_, 0, 0, "Total:", BOLD)
	reg_text_r(in_, in_.r.w, 0, mib(total), BOLD)
	rows := in_.r.h - 1
	k := len(items)
	per := rows / k
	for it, i in items {
		v := dir_get(d, it.series)
		pct: Maybe(f64)
		val := "-"
		if x, ok := v.?; ok {
			pct = 100 * x / max(total, 1)
			val = mib(x)
		}
		ptxt := pctf(pct)
		src := track(app, it.series)
		if per >= 2 {
			y := 1 + i * per
			x := reg_text(in_, 0, y, tprintf("%s:", it.label), PLAIN)
			reg_text_r(in_, max(x + 5, 16), y, ptxt, bt_pct_style(pct))
			reg_text_r(in_, in_.r.w, y, val, PLAIN)
			reg_graph(in_, 0, y + 1, in_.r.w, per - 1, src, graph_opts(top = total, grad = mem_grad(it.series)))
		} else {
			y := 1 + i
			if y >= in_.r.h do break
			lw := in_.r.w >= 30 ? 12 : 6
			reg_text(in_, 0, y, tprintf("%s:", ucut(it.label, lw - 1)), PLAIN)
			reg_text_r(in_, lw + 4, y, ptxt, bt_pct_style(pct))
			vw := ulen(val)
			gx := lw + 5
			if in_.r.w > gx + vw + 2 do reg_graph(in_, gx, y, in_.r.w - gx - vw - 1, 1, src, graph_opts(top = total, color = .Value, grad = mem_grad(it.series)))
			reg_text_r(in_, in_.r.w, y, val, PLAIN)
		}
	}
}

// ---------------------------------------------------------------- disks

Disk_Kind :: enum {
	Fs,
	Swap,
	Bare,
}

Disk_Ent :: struct {
	label:  string,
	kind:   Disk_Kind,
	size:   f64,
	used:   f64,
	ms:     Max_Src,
	has_io: bool,
	rd:     f64,
	wr:     f64,
	util:   Maybe(f64),
}

// Rows an entry takes in layout mode m (4: name, IO, Used, Free; 3: no
// Free; 2: name with rates, Used; 1: one line).
@(private = "file")
ent_rows :: proc(e: ^Disk_Ent, m: int) -> int {
	switch e.kind {
	case .Fs:
		return m
	case .Swap:
		return m == 4 ? 3 : m >= 2 ? 2 : 1
	case .Bare:
		return m >= 2 ? 2 : 1
	}
	return 1
}

@(private = "file")
disk_box :: proc(app: ^App, r: Rect) {
	s := &app.scr
	d := app.dir
	in_ := box(s, r, T().mem_box, "disks")
	if in_.r.w < 12 || in_.r.h == 0 do return
	ents: [24]Disk_Ent
	n := 0
	// the only disk, when filesystems do not name theirs (macOS)
	only_disk := ""
	ndisk := 0
	for name in d.names {
		if has_prefix(name, "d.") && has_suffix(name, ".u") && len(name) >= 4 {
			ndisk += 1
			only_disk = name[2:len(name) - 2]
		}
	}
	if ndisk != 1 do only_disk = ""
	for name in d.names {
		if n + 2 >= len(ents) do break
		if !has_prefix(name, "fs.") || !has_suffix(name, ".size") || len(name) < 8 do continue
		label := name[3:len(name) - 5]
		e := Disk_Ent{label = label, kind = .Fs}
		e.size = or0(dir_get(d, name))
		e.used = or0(dir_get(d, tprintf("fs.%s.used", label)))
		devs := tinfo_or(&app.info, tprintf("fs.%s.dev", label), only_disk)
		for dev in strings.split_iterator(&devs, ",") {
			if len(dev) == 0 do continue
			src := track(app, tprintf("d.%s.u", dev))
			if src.kind == .None do continue
			if e.ms.n < len(e.ms.srcs) {
				e.ms.srcs[e.ms.n] = src
				e.ms.n += 1
			}
			e.has_io = true
			e.rd += or0(dir_get(d, tprintf("d.%s.r", dev)))
			e.wr += or0(dir_get(d, tprintf("d.%s.w", dev)))
		}
		ents[n] = e
		n += 1
	}
	swap_total := or0(dir_get(d, "swap.total"))
	if bt_opts.swap_disk && swap_total > 0 {
		ents[n] = Disk_Ent{label = "swap", kind = .Swap, size = swap_total, used = or0(dir_get(d, "swap.used"))}
		n += 1
	}
	// disks under no listed filesystem get an I/O entry
	if len(only_disk) == 0 {
		for name in d.names {
			if n == len(ents) do break
			if !has_prefix(name, "d.") || !has_suffix(name, ".u") || len(name) < 4 do continue
			dev := name[2:len(name) - 2]
			claimed := false
			for &e in ents[:n] {
				if e.kind != .Fs do continue
				devs := tinfo_or(&app.info, tprintf("fs.%s.dev", e.label), "")
				for x in strings.split_iterator(&devs, ",") do if x == dev do claimed = true
			}
			if claimed do continue
			e := Disk_Ent{label = dev, kind = .Bare, has_io = true}
			e.ms.srcs[0] = track(app, name)
			e.ms.n = 1
			e.rd = or0(dir_get(d, tprintf("d.%s.r", dev)))
			e.wr = or0(dir_get(d, tprintf("d.%s.w", dev)))
			e.util = dir_get(d, name)
			ents[n] = e
			n += 1
		}
	}
	if n == 0 {
		reg_text(in_, 0, 0, "no filesystems", PLAIN)
		return
	}
	// the most detailed mode that fits every entry
	mode := 4
	for mode > 1 {
		need := 0
		for &e in ents[:n] do need += ent_rows(&e, mode)
		if need <= in_.r.h do break
		mode -= 1
	}
	y := 0
	for &e, ei in ents[:n] {
		if y >= in_.r.h do break
		g := reg_sub(in_, 0, y, in_.r.w, ent_rows(&e, mode))
		y += ent_rows(&e, mode)
		ec := e
		if e.kind != .Swap do ec.label = masked(2, "disk", ei + 1, e.label)
		disk_entry(g, &ec, mode)
	}
}

@(private = "file")
disk_entry :: proc(g: Reg, e: ^Disk_Ent, mode: int) {
	w := g.r.w
	lw := min(max(ulen(e.label), 4), 12)
	pct: Maybe(f64) = e.size > 0 ? 100 * e.used / e.size : nil
	if mode == 1 {
		// name ■■■■ 45% 420G/1.9T   (or: name IO ⣀⣤ ▼1M ▲2M 12%)
		reg_text(g, 0, 0, ucut(e.label, lw), title_st())
		if e.kind == .Bare {
			io_line(g, lw + 1, e, true)
			return
		}
		tail := tprintf("%s/%s", mib(e.used), mib(e.size))
		mx := lw + 1
		room := max(w - (mx + 5 + ulen(tail) + 1), 0)
		if room > 0 do reg_meter_g(g, mx, 0, room, pct, T().used)
		reg_text_r(g, mx + room + 5, 0, pctf(pct), bt_pct_style(pct))
		reg_text_r(g, w, 0, tail, PLAIN)
		return
	}
	// header: "name ───── ▼1.2M ▲300K ── 1.81T"
	reg_text(g, 0, 0, ucut(e.label, lw), title_st())
	size_s := e.kind == .Bare ? "" : mib(e.size)
	x := min(len(e.label), lw)
	end := max(w - (ulen(size_s) + 1), 0)
	rates := e.has_io && bt_opts.io_stat ? tprintf(" ▼%s ▲%s ", human(e.rd * 1024, ""), human(e.wr * 1024, "")) : ""
	rx := max(end - ulen(rates), 0)
	for ; x < max(w - ulen(size_s), 0); x += 1 do reg_put(g, x, 0, 0x2500, div_st())
	if len(rates) > 0 && rx > lw + 2 do reg_text(g, rx, 0, rates, PLAIN)
	if len(size_s) > 0 do reg_text_r(g, w, 0, size_s, PLAIN)
	y := 1
	// IO row (modes 3 and 4)
	if (mode >= 3 || e.kind == .Bare) && e.has_io && y < g.r.h {
		io_line(reg_sub(g, 0, y, w, 1), 0, e, false)
		y += 1
	}
	if e.kind == .Bare do return
	// Used / Free
	rows_left := max(g.r.h - y, 0)
	Field :: struct {
		l:    string,
		v:    f64,
		grad: Grad,
	}
	fields := [2]Field{{"Used:", e.used, T().used}, {"Free:", max(0, e.size - e.used), T().free}}
	for f in fields[:min(rows_left, 2)] {
		fp: Maybe(f64) = e.size > 0 ? 100 * f.v / e.size : nil
		vs := mib(f.v)
		reg_text(g, 1, y, f.l, PLAIN)
		reg_text_r(g, 11, y, pctf(fp), bt_pct_style(fp))
		mx := 12
		if w > mx + ulen(vs) + 2 do reg_meter_g(g, mx, y, w - mx - ulen(vs) - 1, fp, f.grad)
		reg_text_r(g, w, y, vs, PLAIN)
		y += 1
	}
}

// " IO% ⣀⣀⣤⣶" (and with rates: "▼1M ▲2M 12%" at the end).
@(private = "file")
io_line :: proc(g: Reg, x0: int, e: ^Disk_Ent, rates: bool) {
	w := g.r.w
	tail := ""
	if rates {
		u := ""
		if v, ok := e.util.?; ok do u = tprintf("%s%%", lpad(ff(v, 0), 3))
		tail = tprintf("▼%s ▲%s %s", human(e.rd * 1024, ""), human(e.wr * 1024, ""), u)
	}
	tx := max(w - ulen(tail), 0)
	if len(tail) > 0 && tx > x0 + 1 do reg_text_r(g, w, 0, tail, PLAIN)
	reg_text(g, x0 + 1, 0, "IO%", PLAIN)
	gx := x0 + 5
	gend := len(tail) > 0 ? max(tx - 1, 0) : max(w - 1, 0)
	if gend > gx + 2 do reg_graph(g, gx, 0, gend - gx, 1, Gsrc{kind = .Max, m = &e.ms}, graph_opts(grad = T().cpu, color = .Value, baseline = T().inactive_fg))
}

// ---------------------------------------------------------------- network

@(private = "file")
net_box :: proc(app: ^App, r: Rect) {
	s := &app.scr
	d := app.dir
	col := T().net_box
	in_ := box(s, r, col, "net")
	if in_.r.w < 10 || in_.r.h < 2 do return
	// physical interfaces: the busiest names the box, totals are summed
	best := ""
	best_tot: f64 = -1
	rx_tot, tx_tot: Maybe(f64)
	for name in d.names {
		if !has_prefix(name, "n.") || !has_suffix(name, ".rxtot") || len(name) < 8 do continue
		ifn := name[2:len(name) - 6]
		kind := app_iface_kind(app, ifn)
		if kind != "ether" && kind != "wifi" do continue
		rt := or0(dir_get(d, name))
		tt := or0(dir_get(d, tprintf("n.%s.txtot", ifn)))
		rx_tot = or0(rx_tot) + rt
		tx_tot = or0(tx_tot) + tt
		if rt + tt > best_tot {
			best_tot = rt + tt
			best = ifn
		}
	}
	if len(best) == 0 {
		// no totals yet (older daemon): first physical interface with a rate
		for name in d.names {
			if !has_prefix(name, "n.") || !has_suffix(name, ".rx") || len(name) < 5 do continue
			ifn := name[2:len(name) - 3]
			kind := app_iface_kind(app, ifn)
			if kind == "ether" || kind == "wifi" {
				best = ifn
				break
			}
		}
	}
	// title: "┐192.168.1.5┌" after the name; right: "┐sync┌┐en0┌"
	{
		x := 2 + tag_width({{"net", PLAIN}})
		ip := len(best) > 0 && tui_privacy == 0 ? tinfo_or(&app.info, tprintf("addr.%s", best), "") : ""
		x += tag(s, r, x, 0, col, {{ip, title_st()}}, false)
		end := r.w - 1
		if tui_privacy < 2 do end = max(end - tag_r(s, r, end, 0, col, {{best, title_st()}}, false), 0)
		sync_st := app.net_sync ? title_st() : inactive()
		if end > x + 8 do tag_r(s, r, end, 0, col, {{"s", hi_st()}, {"ync", sync_st}}, false)
	}
	{
		ts_rx, ts_tx: Maybe(f64)
		for name in d.names {
			if !has_prefix(name, "n.") || len(name) < 6 do continue
			is_rx := has_suffix(name, ".rx")
			if !is_rx && !has_suffix(name, ".tx") do continue
			if app_iface_kind(app, name[2:len(name) - 3]) != "tailscale" do continue
			v := or0(dir_get(d, name)) * 1024
			if is_rx do ts_rx = or0(ts_rx) + v
			else do ts_tx = or0(ts_tx) + v
		}
		if ts_rx != nil || ts_tx != nil {
			t := tprintf("%s ▼%s ▲%s", vpn_label(), rate_str(or0(ts_rx)), rate_str(or0(ts_tx)))
			if !bare do tag_r(s, r, r.w - 1, r.h - 1, col, {{t, gtext()}}, true)
		}
	}
	der := app_derive(app, app_look(app))
	zoomed := app_zoomed(app)
	rx_src := pick(app, &app.h_rx, app.z.rx[:app.z.n])
	tx_src := pick(app, &app.h_tx, app.z.tx[:app.z.n])
	// rates box on the right when there is room, else two lines below
	ib_w := 27
	side := in_.r.w >= ib_w + 20 && in_.r.h >= 6
	info_rows := side ? 0 : min(2, max(in_.r.h - 2, 0))
	gw := side ? in_.r.w - ib_w : in_.r.w
	gh_total := in_.r.h - info_rows
	up_h := (gh_total + 1) / 2
	dn_h := gh_total - up_h
	n := 2 * gw
	rx_max := gsrc_max(rx_src, n)
	tx_max := gsrc_max(tx_src, n)
	rtop := nice_rate(rx_max)
	ttop := nice_rate(tx_max)
	if app.net_sync {
		rtop = max(rtop, ttop)
		ttop = rtop
	}
	reg_graph(in_, 0, 0, gw, up_h, rx_src, graph_opts(top = rtop, dir = .Up, grad = T().download))
	reg_graph(in_, 0, up_h, gw, dn_h, tx_src, graph_opts(top = ttop, dir = .Down, grad = T().upload))
	// scale labels: top-left and bottom-left
	if gw > 8 {
		reg_text(in_, 0, 0, human(rtop, ""), gtext())
		if dn_h > 0 do reg_text(in_, 0, gh_total - 1, human(ttop, ""), gtext())
	}
	rx := or0(der.rx)
	tx := or0(der.tx)
	if side {
		per := in_.r.h >= 10 ? 3 : in_.r.h >= 8 ? 2 : 1
		gap := in_.r.h >= 2 * per + 3 ? 1 : 0
		bh := 2 * per + gap + 2
		br := Rect{in_.r.x + gw, in_.r.y + max(in_.r.h - bh, 0) / 2, ib_w, min(bh, in_.r.h)}
		frame(s, br, T().div_line)
		tag(s, br, 2, 0, T().div_line, {{"download", title_st()}}, false)
		tag(s, br, 2, br.h - 1, T().div_line, {{"upload", title_st()}}, true)
		g := reg_sub(Reg{s, br}, 1, 1, br.w - 2, max(br.h - 2, 0))
		net_info(g, 0, per, "▼", T().download.e, rx, rx_max, rx_tot, zoomed)
		net_info(g, per + gap, per, "▲", T().upload.e, tx, tx_max, tx_tot, zoomed)
	} else if info_rows > 0 {
		y0 := gh_total
		reg_text(in_, 0, y0, tprintf("▼ %s  ▲ %s", rate_str(rx), rate_str(tx)), PLAIN)
		if info_rows > 1 {
			t2: string
			if rt, ok := rx_tot.?; ok do t2 = tprintf("Total ▼ %s ▲ %s", mib(rt), mib(or0(tx_tot)))
			else do t2 = tprintf("Top ▼ %s ▲ %s", rate_str(rx_max), rate_str(tx_max))
			reg_text(in_, 0, y0 + 1, t2, PLAIN)
		}
	}
}

@(private = "file")
net_info :: proc(g: Reg, y, rows: int, arrow: string, col: Ink, now_v, top: f64, total: Maybe(f64), zoomed: bool) {
	if rows == 0 || y >= g.r.h do return
	reg_text(g, 0, y, arrow, st(col))
	reg_text(g, 2, y, tprintf("%s (%s)", rate_str(now_v), mbps(now_v)), PLAIN)
	if rows > 1 && y + 1 < g.r.h {
		reg_text(g, 0, y + 1, arrow, st(col))
		reg_text(g, 2, y + 1, zoomed ? "Peak:" : "Top:", PLAIN)
		reg_text_r(g, g.r.w, y + 1, rate_str(top), PLAIN)
	}
	if rows > 2 && y + 2 < g.r.h {
		if t, ok := total.?; ok {
			reg_text(g, 0, y + 2, arrow, st(col))
			reg_text(g, 2, y + 2, "Total:", PLAIN)
			reg_text_r(g, g.r.w, y + 2, mib(t), PLAIN)
		}
	}
}

// ---------------------------------------------------------------- processes

@(private = "file")
Pcol :: enum {
	Pid,
	Name,
	User,
	Cpu,
	Mem,
	Disk,
	Net,
	Energy,
}

// A byte rate for a column headed "/s": "1.2M", "0".
@(private = "file")
prate :: proc(v: Maybe(f64)) -> string {
	x, ok := v.?
	if !ok do return "-"
	if x < 0.5 do return "0"
	return human(x, "")
}

@(private = "file")
is_sort_col :: proc(c: Pcol, k: Proc_Key) -> bool {
	switch k {
	case .Cpu:
		return c == .Cpu
	case .Mem:
		return c == .Mem
	case .Disk:
		return c == .Disk
	case .Net:
		return c == .Net
	case .Energy:
		return c == .Energy
	}
	return false
}

// The process box: a header row and one row per process, sorted by the
// chosen key; the sort keys the host offers are tags in the top border, the
// scroll position in the bottom one.
proc_box :: proc(app: ^App, r: Rect) {
	s := &app.scr
	pv := &app.pv
	pv.want_procs = true
	// the wheel over the box scrolls the list
	app.procs_on_screen = hits_add(&app.hits, r.x, r.y, r.w, r.h, {kind = .Procs})
	col := T().proc_box
	in_ := box(s, r, col, "proc")
	// sort keys, right-aligned in the top border: "c cpu" with the hotkey
	// lit; narrower: "c▼ m d"; narrower still: only the active key. The
	// title ("proc", 8 columns with its corner) is never overwritten.
	{
		full_w, short_w := 0, 0
		for i in 0 ..< len(SORT_KEYS) {
			if !has_key(&app.info, Proc_Key(i)) do continue
			act := pv.key == Proc_Key(i) ? 1 : 0
			full_w += 2 + 2 + len(PROC_KEY_NAMES[i]) + act
			short_w += 2 + 1 + act
		}
		title_w :: 9
		mode := full_w + title_w <= r.w ? 2 : short_w + title_w <= r.w ? 1 : 0
		end := max(r.w - 1, 0)
		for i := len(SORT_KEYS) - 1; i >= 0; i -= 1 {
			k := Proc_Key(i)
			if !has_key(&app.info, k) do continue
			active := pv.key == k
			if mode == 0 && !active do continue
			kb := SORT_KEYS[i:i + 1]
			t2 := mode == 2 ? tprintf(" %s%s", PROC_KEY_NAMES[i], active ? "▼" : "") : active ? "▼" : ""
			segs := [2]Seg{{string(kb), hi_st()}, {t2, active ? title_st() : inactive()}}
			if end < title_w + tag_width(segs[:]) do break
			w := tag_r(s, r, end, 0, col, segs[:], false)
			if w == 0 do break
			// a click on the tag sorts as its key does
			hits_add(&app.hits, r.x + end - w, r.y, w, 1, {kind = .Key, v = int(SORT_KEYS[i])})
			end -= w
		}
	}
	if in_.r.w < 14 || in_.r.h < 2 do return
	if !pv.have_procs {
		m, have := app_loading_msg(app)
		if !have do m = "loading…"
		reg_text(in_, max(in_.r.w - ulen(m), 0) / 2, in_.r.h / 2, ucut(m, in_.r.w), PLAIN)
		return
	}
	W := in_.r.w
	H := in_.r.h
	pv.visible = H - 1
	if pv.scroll > pv_max_scroll(pv) do pv.scroll = pv_max_scroll(pv)
	hdr := &pv.hdr
	// command lines come only over the Unix socket (proc_args = "local")
	any_args, net_data := false, false
	for &row in pv.rows[:pv.nrows] {
		if len(row.args) > 0 do any_args = true
		if row.rx != nil || row.tx != nil do net_data = true
	}
	// columns (right to left priority: what is dropped first when narrow)
	Want :: struct {
		c:  Pcol,
		w:  int,
		on: bool,
	}
	want := [7]Want {
		{.Pid, 8, true}, // Linux pids reach 7 digits
		{.User, 9, tui_privacy == 0 && W >= 66},
		{.Cpu, 6, true},
		{.Mem, 7, true},
		{.Disk, 8, hdr.keys[int(Proc_Key.Disk)]},
		{.Net, 8, hdr.keys[int(Proc_Key.Net)] && (net_data || pv.key == .Net)},
		{.Energy, 7, hdr.keys[int(Proc_Key.Energy)]},
	}
	on: [7]bool
	for x, i in want do on[i] = x.on
	NAME_MIN :: 14
	drop_order := [6]Pcol{.User, .Net, .Disk, .Energy, .Pid, .Mem}
	for {
		used := 0
		for x, i in want do if on[i] do used += x.w
		if used + NAME_MIN <= W do break
		dropped := false
		drop: for dc in drop_order {
			for x, i in want {
				if x.c == dc && on[i] && !is_sort_col(dc, pv.key) {
					on[i] = false
					dropped = true
					break drop
				}
			}
		}
		if !dropped do break
	}
	fixed := 0
	for x, i in want do if on[i] do fixed += x.w
	name_w := max(W - fixed, 0)
	// header row, laid out as the rows are: without the pid column the
	// name comes first
	{
		x := 0
		hs := title_st()
		prog := tui_privacy == 0 && any_args && name_w >= 18 ? "Program  Command" : "Program"
		if !on[0] {
			reg_text(in_, 0, 0, prog, hs)
			x = name_w
		}
		for c_, i in want {
			if !on[i] do continue
			if c_.c == .Pid {
				reg_text_r(in_, x + c_.w - 1, 0, "Pid", hs)
				x += c_.w
				reg_text(in_, x, 0, prog, hs)
				x += name_w
				continue
			}
			label := ""
			#partial switch c_.c {
			case .User:
				label = "User"
			case .Cpu:
				label = "Cpu%"
			case .Mem:
				label = "Mem"
			case .Disk:
				label = "Disk/s"
			case .Net:
				label = "Net/s"
			case .Energy:
				label = hdr.energy_est ? "W est" : "Watts"
			}
			if c_.c == .User {
				reg_text(in_, x, 0, label, hs)
			} else {
				reg_text_r(in_, x + c_.w, 0, label, is_sort_col(c_.c, pv.key) ? hi_st() : hs)
			}
			x += c_.w
		}
	}
	// rows
	y := 1
	for ri := pv.scroll; y < H && ri < pv.nrows; ri += 1 {
		row := &pv.rows[ri]
		x := 0
		if !on[0] {
			proc_name(in_, 0, y, name_w, row, ri)
			x = name_w
		}
		for c_, i in want {
			if !on[i] do continue
			switch c_.c {
			case .Pid:
				reg_text_r(in_, x + c_.w - 1, y, tprintf("%d", row.pid), gtext())
				x += c_.w
				proc_name(in_, x, y, name_w, row, ri)
				x += name_w
				continue
			case .User:
				reg_text(in_, x, y, ucut(row.user, c_.w - 1), inactive())
			case .Cpu:
				t := "-"
				pst: Maybe(f64)
				if v, ok := row.cpu.?; ok {
					t = v >= 100 ? fmt_float(v, 0) : fmt_float(v, 1)
					pst = min(v, 100)
				}
				reg_text_r(in_, x + c_.w, y, t, bt_pct_style(pst))
			case .Mem:
				t := "-"
				if v, ok := row.mem.?; ok do t = human(v, "")
				reg_text_r(in_, x + c_.w, y, t, PLAIN)
			case .Disk:
				t := row.rd == nil && row.wr == nil ? "-" : prate((row.rd.? or_else 0) + (row.wr.? or_else 0))
				reg_text_r(in_, x + c_.w, y, t, PLAIN)
			case .Net:
				t := row.rx == nil && row.tx == nil ? "-" : prate((row.rx.? or_else 0) + (row.tx.? or_else 0))
				reg_text_r(in_, x + c_.w, y, t, PLAIN)
			case .Energy:
				t := "-"
				if v, ok := row.watts.?; ok do t = v >= 10 ? fmt_float(v, 1) : fmt_float(v, 2)
				reg_text_r(in_, x + c_.w, y, t, PLAIN)
			case .Name:
			}
			x += c_.w
		}
		y += 1
	}
	if pv.nrows == 0 do reg_text(in_, 0, 1, "no readable processes", inactive())
	// bottom border: position and what was not readable
	if !bare && r.h >= 3 {
		total := max(max(hdr.procs - hdr.unreadable, 0), pv.nrows)
		first := min(pv.scroll + 1, pv.nrows)
		last := min(pv.scroll + H - 1, pv.nrows)
		pos := total > H - 1 ? tprintf("↑↓ %d-%d/%d", first, last, total) : tprintf("%d processes", total)
		w1 := tag(s, r, 2, r.h - 1, col, {{pos, gtext()}}, true)
		if hdr.unreadable > 0 {
			t := tprintf("%d other users' not readable", hdr.unreadable)
			if 2 + w1 + ulen(t) + 6 <= r.w do tag_r(s, r, max(r.w - 1, 0), r.h - 1, col, {{t, inactive()}}, true)
		}
	}
}

// Program name, then (privacy off, room left) its command line dimmed.
// Privacy 1 hides command lines and users, 2 also program names.
@(private = "file")
proc_name :: proc(in_: Reg, x, y, w: int, row: ^Proc_Row, i: int) {
	if w < 2 do return
	name := tui_privacy >= 2 ? tprintf("process %d", i + 1) : len(row.name) > 0 ? row.name : "?"
	nw := min(ulen(name), w - 1)
	reg_text(in_, x, y, ucut(name, nw), PLAIN)
	if tui_privacy > 0 || len(row.args) == 0 do return
	room := w - (nw + 2)
	if room < 6 do return
	tail := args_tail(row.name, row.args)
	if len(tail) > 0 do reg_text(in_, x + nw + 1, y, ucut(tail, room), inactive())
}

// ---------------------------------------------------------------- sensors

@(private = "file")
unit_text :: proc(e: ^Sensor_Entry) -> string {
	v, ok := e.value.?
	if !ok do return len(e.text) > 0 ? e.text : "-"
	switch e.unit {
	case "C":
		return tprintf("%s°C", fmt_float(v, 0))
	case "rpm":
		return tprintf("%srpm", fmt_float(v, 0))
	case "V":
		return tprintf("%sV", fmt_float(v, 2))
	case "A":
		return tprintf("%sA", fmt_float(v, 2))
	case "W":
		return tprintf("%sW", fmt_float(v, abs(v) < 10 ? 2 : 1))
	case "%":
		return tprintf("%s%%", fmt_float(v, 0))
	case "min":
		m := u64(max(v, 0))
		return tprintf("%dh%02dm", m / 60, m % 60)
	case "mAh":
		return tprintf("%smAh", fmt_float(v, 0))
	case "Wh":
		return tprintf("%sWh", fmt_float(v, 1))
	}
	return fmt_float(v, 0)
}

@(private = "file")
value_style :: proc(e: ^Sensor_Entry) -> Style {
	v, ok := e.value.?
	if !ok do return inactive()
	if e.unit == "C" do return temp_style(v)
	if m, okm := e.max.?; okm && m > 0 do return bt_pct_style(100 * v / m)
	return PLAIN
}

@(private = "file")
Group_Span :: struct {
	name:   string,
	first:  int,
	n:      int,
	shown:  int,
	max:    Maybe(f64),
	temps:  bool,
}

// Entries by group rank (unknown groups by name), then in arrival order.
@(private = "file")
group_less :: proc(a, b: u32) -> bool {
	p := (^Panel_State)(context.user_ptr)
	ga := sensor_group_rank(p.ents[a].group)
	gb := sensor_group_rank(p.ents[b].group)
	if ga != gb do return ga < gb
	if ga == len(SENSOR_GROUPS) && p.ents[a].group != p.ents[b].group do return p.ents[a].group < p.ents[b].group
	return a < b
}

@(private = "file")
value_greater :: proc(a, b: u32) -> bool {
	p := (^Panel_State)(context.user_ptr)
	return (p.ents[a].value.? or_else -1e9) > (p.ents[b].value.? or_else -1e9)
}

// The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
// board, power, other, voltage, current) flowing down columns. When not
// every reading fits, each group shows its hottest (largest) readings and
// how many more it has.
sensors_box :: proc(app: ^App, r: Rect) {
	s := &app.scr
	pv := &app.pv
	pv.want_sensors = true
	col := T().cpu_box
	in_ := box(s, r, col, "sensors")
	if in_.r.w < 12 || in_.r.h < 1 do return
	if !pv.have_sensors {
		m, have := app_loading_msg(app)
		if !have do m = "loading…"
		reg_text(in_, max(in_.r.w - ulen(m), 0) / 2, in_.r.h / 2, ucut(m, in_.r.w), PLAIN)
		return
	}
	if pv.nents == 0 {
		reg_text(in_, 0, 0, "no sensors readable on this host", inactive())
		return
	}
	n := pv.nents
	idx := make([]u32, n, context.temp_allocator)
	for i in 0 ..< n do idx[i] = u32(i)
	ctx := context
	context.user_ptr = pv
	slice.sort_by(idx, group_less)
	context = ctx
	spans: [32]Group_Span
	ns := 0
	for e, i in idx {
		g := pv.ents[e].group
		if ns == 0 || spans[ns - 1].name != g {
			if ns == len(spans) do break
			spans[ns] = {name = g, first = i}
			ns += 1
		}
		sp := &spans[ns - 1]
		sp.n += 1
		if v, ok := pv.ents[e].value.?; ok && pv.ents[e].unit == "C" {
			sp.temps = true
			sp.max = max(sp.max.? or_else v, v)
		}
	}
	CW_MIN :: 24
	ncols := max(1, min(in_.r.w / CW_MIN, 6))
	cw := in_.r.w / ncols
	budget := ncols * in_.r.h
	// too little room for a header and a reading per group: one summary line
	// per group (its hottest or largest reading)
	if budget < 2 * ns {
		for sp, gi in spans[:ns] {
			cx := gi / in_.r.h
			if cx >= ncols do break
			g := reg_sub(in_, cx * cw, 0, cw - 1, in_.r.h)
			y := gi % in_.r.h
			best := -1
			for e in idx[sp.first:sp.first + sp.n] {
				v, ok := pv.ents[e].value.?
				if !ok do continue
				if sp.temps && pv.ents[e].unit != "C" do continue
				if best < 0 || v > pv.ents[best].value.? do best = int(e)
			}
			reg_text(g, 0, y, sp.name, title_st())
			cnt := tprintf(" %d", sp.n)
			if ulen(sp.name) + ulen(cnt) + 10 <= g.r.w do reg_text(g, ulen(sp.name), y, cnt, inactive())
			if best >= 0 do reg_text_r(g, g.r.w, y, unit_text(&pv.ents[best]), value_style(&pv.ents[best]))
		}
		return
	}
	// one header line per group, then entries round-robin across groups
	left := max(budget - ns, 0)
	progress := true
	for left > 0 && progress {
		progress = false
		for &sp in spans[:ns] {
			if left == 0 do break
			if sp.shown < sp.n {
				sp.shown += 1
				left -= 1
				progress = true
			}
		}
	}
	// a group whose header alone would end a column moves to the next one
	cx, cy := 0, 0
	pick := make([]u32, n, context.temp_allocator)
	for &sp in spans[:ns] {
		if cx >= ncols do break
		if cy + 1 >= in_.r.h && sp.shown > 0 && cy > 0 {
			cx += 1
			cy = 0
			if cx >= ncols do break
		}
		g := reg_sub(in_, cx * cw, 0, cw - 1, in_.r.h)
		// header: name, and "+N" / max temperature when entries are hidden
		reg_text(g, 0, cy, sp.name, title_st())
		if sp.shown < sp.n {
			more := tprintf("+%d", sp.n - sp.shown)
			if mx, ok := sp.max.?; ok && sp.temps do more = tprintf("+%d max %s°C", sp.n - sp.shown, fmt_float(mx, 0))
			if ulen(sp.name) + 1 + ulen(more) <= g.r.w do reg_text_r(g, g.r.w, cy, more, inactive())
		}
		cy += 1
		// the shown entries: all in order, or the largest values first
		pk := pick[:sp.n]
		copy(pk, idx[sp.first:sp.first + sp.n])
		if sp.shown < sp.n {
			context.user_ptr = pv
			slice.sort_by(pk, value_greater)
			context = ctx
		}
		shown := 0
		for e, k in pk {
			if shown == sp.shown do break
			if cy >= in_.r.h {
				cx += 1
				cy = 0
				if cx >= ncols do break
			}
			gg := reg_sub(in_, cx * cw, 0, cw - 1, in_.r.h)
			ent := &pv.ents[e]
			val := unit_text(ent)
			nb: [32]u8
			label := tui_privacy >= 2 ? fmt_cut(nb[:], tprintf("%s %d", sp.name, k + 1)) : ent.label
			room := max(gg.r.w - (ulen(val) + 1), 0)
			reg_text(gg, 0, cy, ucut(label, room), PLAIN)
			reg_text_r(gg, gg.r.w, cy, val, value_style(ent))
			cy += 1
			shown += 1
		}
	}
}
