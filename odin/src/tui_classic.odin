// Classic view: one column on a narrow terminal, two on a wide one, block
// graphs that grow with the space; panels for CPU, GPUs, power, network
// and disks.
package vitals

import "core:math"

// Sticky panel placement: the graph height and each panel's column are
// kept while the terminal size, host and panel set stay the same.
Layout_Key :: struct {
	w, h, host, np, ng, style: int,
}

Layout :: struct {
	valid: bool,
	key:   Layout_Key,
	gh:    int,
	side:  [16]u8,
}

@(private = "file")
sum_h :: proc(h: []int) -> int {
	t := 0
	for x in h do t += x
	return t
}

@(private = "file")
two_col_height :: proc(h: []int) -> int {
	hl, hr := 0, 0
	for x in h {
		if hl <= hr do hl += x
		else do hr += x
	}
	return max(hl, hr)
}

@(private = "file")
layout_body :: proc(l: ^Layout, h: []int, ncol: int) -> int {
	t := [2]int{0, 0}
	for x, i in h do t[ncol == 1 ? 0 : int(l.side[i])] += x
	return max(t[0], t[1])
}

@(private = "file")
layout_plan :: proc(l: ^Layout, key: Layout_Key, rows, ncol: int, app: ^App, p0: P, heights: []int) -> int {
	if l.valid && l.key == key {
		gh := l.gh
		for {
			np := panels(app, p0, gh, heights)
			if np != key.np do break
			if layout_body(l, heights[:np], ncol) + 2 <= rows {
				l.gh = gh
				return np
			}
			if gh == 0 do break
			gh -= 1
		}
	}
	gh := clamp(rows / 3, 8, 30)
	np := 0
	for {
		np = panels(app, p0, gh, heights)
		b := ncol == 1 ? sum_h(heights[:np]) : two_col_height(heights[:np])
		if b + 2 <= rows || gh == 0 do break
		gh -= 1
	}
	hl, hr := 0, 0
	for x, i in heights[:np] {
		if ncol == 1 || hl <= hr {
			l.side[i] = 0
			hl += x
		} else {
			l.side[i] = 1
			hr += x
		}
	}
	l.gh = gh
	l.key = key
	l.valid = true
	return np
}

// A panel being drawn (or measured, when dry) at column x, row y.
P :: struct {
	scr:   ^Screen,
	x, w:  int,
	y:     int,
	dry:   bool,
	lines: int,
}

@(private = "file")
prow :: proc(p: ^P) -> int {return p.y + p.lines}
@(private = "file")
pnl :: proc(p: ^P) {p.lines += 1}

@(private = "file")
ptxt :: proc(p: ^P, col: int, s: string, st: Style) -> int {
	if p.dry || col >= p.w do return ulen(s)
	return scr_text(p.scr, p.x + col, prow(p), s, st, p.w - col)
}

@(private = "file")
prep :: proc(p: ^P, col: int, ch: rune, n: int, st: Style) {
	if p.dry do return
	for i := 0; i < n && col + i < p.w; i += 1 do scr_put(p.scr, p.x + col + i, prow(p), ch, st)
}

@(private = "file")
pput :: proc(p: ^P, col: int, ch: rune, st: Style) {
	if p.dry || col >= p.w do return
	scr_put(p.scr, p.x + col, prow(p), ch, st)
}

@(private = "file")
section :: proc(p: ^P, title: string) {
	x := ptxt(p, 0, "─ ", ST_DIM)
	x += ptxt(p, x, title, ST_BOLD)
	x += ptxt(p, x, " ", ST_PLAIN)
	if x < p.w do prep(p, x, 0x2500, p.w - x, ST_DIM)
	pnl(p)
}

@(private = "file")
bar :: proc(p: ^P, col: int, pct: Maybe(f64), bw: int) {
	v, ok := pct.?
	if !ok {
		prep(p, col, 0x00B7, bw, ST_DIM)
		return
	}
	n := int(roundf(clamp(v, 0, 100) / 100 * f64(bw)))
	prep(p, col, 0x2588, n, pct_color(v))
	prep(p, col + n, 0x2591, bw - n, ST_DIM)
}

// "{d:3.0}%"
@(private = "file")
pct3 :: proc(v: f64) -> string {return tprintf("%s%%", lpad(ff(v, 0), 3))}

// RAM split as Activity Monitor shows it: one stacked bar plus a legend.
@(private = "file")
ram_stacked :: proc(p: ^P, d: ^Tui_Dir, mt: f64, right: string, rw: int, linux: bool) {
	Seg :: struct {
		name: string,
		v:    f64,
		st:   Style,
	}
	app_ := or0(dir_get(d, "mem.app"))
	wired := or0(dir_get(d, "mem.wired"))
	comp_v := dir_get(d, "mem.comp")
	if _, ok := comp_v.?; !ok do comp_v = dir_get(d, "zram.mem")
	_, has_comp := comp_v.?
	comp := or0(comp_v)
	free := or0(dir_get(d, "mem.free"))
	rest := max(0, mt - app_ - wired - comp - free)
	cache := min(dir_get(d, "mem.cache").? or_else rest, rest)
	all := [4]Seg{{linux ? "used" : "app", app_, st_fgc(.Yellow)}, {linux ? "kernel" : "wired", wired, st_fgc(.Red)}, {linux ? "zram" : "comp", comp, st_fgc(.Magenta)}, {"cache", cache, st_fgc(.Cyan)}}
	segs_b: [4]Seg
	ns := 0
	for sg, i in all {
		if i == 2 && !has_comp do continue
		segs_b[ns] = sg
		ns += 1
	}
	segs := segs_b[:ns]
	used := app_ + wired + comp
	pct := 100 * used / mt
	value := pct3(pct)
	vw := max(4, ulen(value))
	need := 4 + 1 + 1 + vw + 1 + rw
	bw := p.w > need + 4 ? p.w - need : 4
	ptxt(p, 0, "RAM", ST_BOLD)
	x := 5
	acc: f64 = 0
	drawn := 0
	for sg in segs {
		acc += sg.v
		upto := int(roundf(clamp(acc / mt, 0, 1) * f64(bw)))
		if upto > drawn {
			prep(p, x + drawn, 0x2588, upto - drawn, sg.st)
			drawn = upto
		}
	}
	if bw > drawn do prep(p, x + drawn, 0x2591, bw - drawn, ST_DIM)
	x += bw + 1
	x += vw - ulen(value)
	x += ptxt(p, x, value, pct_color(pct))
	x += 1
	rl := ulen(right)
	if rw > rl do x += rw - rl
	ptxt(p, x, right, ST_PLAIN)
	pnl(p)
	// legend: ■app ■wired ■comp ■cache free (trailing items dropped when narrow)
	lx := 4
	broke := false
	for sg in segs {
		t := tprintf("%s %s", sg.name, human(sg.v * 1048576, ""))
		if lx > 5 do lx += 1
		if lx + 1 + ulen(t) > p.w {
			broke = true
			break
		}
		lx += ptxt(p, lx, "■", sg.st)
		lx += ptxt(p, lx, t, ST_DIM)
		lx += 1
	}
	if !broke {
		t := tprintf("free %s", human(free * 1048576, ""))
		if lx > 5 do lx += 1
		if lx + ulen(t) <= p.w do ptxt(p, lx, t, ST_DIM)
	}
	pnl(p)
}

// LABEL ████░░░ 42% right   (bar fills the width left over).
@(private = "file")
bar_line :: proc(p: ^P, label: string, pct: Maybe(f64), right: string, rw: int, value_in: Maybe(string), lw: int) {
	value: string
	if v, ok := value_in.?; ok do value = v
	else if v2, ok2 := pct.?; ok2 do value = pct3(v2)
	else do value = " n/a"
	vw := max(4, ulen(value))
	need := lw + 1 + 1 + vw + 1 + rw
	bw := p.w > need + 4 ? p.w - need : 4
	ptxt(p, 0, label, ST_BOLD)
	x := lw + 1
	bar(p, x, pct, bw)
	x += bw + 1
	x += vw - ulen(value)
	x += ptxt(p, x, value, pct_color(pct))
	x += 1
	rl := ulen(right)
	if rw > rl do x += rw - rl
	ptxt(p, x, right, ST_PLAIN)
	pnl(p)
}

// Multi-row block graph of the last w values, h rows tall.
@(private = "file")
cgraph :: proc(p: ^P, src: Gsrc, h: int, top: f64, tint: Maybe(Style)) {
	w := p.w
	for r := h - 1; r >= 0; r -= 1 {
		if !p.dry {
			for i in 0 ..< w {
				v := gsrc_at(src, w, i)
				lv := 0
				if !math.is_nan(v) {
					frac := top > 0 ? max(0, f64(v)) / top : 0
					lv = int(roundf(min(1.0, frac) * f64(h * 8)))
					if v > 0 && lv == 0 do lv = 1
				}
				cell := lv > r * 8 ? min(8, lv - r * 8) : 0
				if cell > 0 {
					st, ok := tint.?
					if !ok do st = top == 100 ? pct_color(math.is_nan(v) ? nil : Maybe(f64)(f64(v))) : ST_DIM
					pput(p, i, tui_blocks[cell], st)
				} else if r == 0 {
					pput(p, i, 0x2581, ST_DIM)
				}
			}
		}
		pnl(p)
	}
}

@(private = "file")
last_z :: proc(v: []f32) -> Maybe(f64) {
	for i := len(v) - 1; i >= 0; i -= 1 do if !math.is_nan(v[i]) do return f64(v[i])
	return nil
}

// Narrow layouts: per-core percentages as compact numbers that wrap.
@(private = "file")
core_numbers :: proc(p: ^P, cores: []f64, brk: Maybe(int)) {
	x := 0
	b, has_brk := brk.?
	for v, i in cores {
		t := tprintf("%d", u32(roundf(clamp(v, 0, 100))))
		sep := has_brk && b == i && i > 0
		need := (x > 0 ? 1 : 0) + (sep ? 2 : 0) + len(t)
		if x > 0 && x + need > p.w {
			pnl(p)
			x = 0
		}
		if x > 0 do x += 1
		if sep {
			pput(p, x, 0x2502, ST_DIM)
			x += 2
		}
		x += ptxt(p, x, t, pct_color(v))
	}
	pnl(p)
}

@(private = "file")
core_strip :: proc(p: ^P, cores: []f64, h: int, groups: Maybe([2]int)) {
	n := len(cores)
	if n == 0 do return
	w := p.w
	g, has_groups := groups.?
	gap := 2 * n - 1 <= w ? 1 : 0
	room := w - (has_groups ? 1 : 0)
	cw := clamp(max((room + gap) / n - gap, 0), 1, 5)
	per_line := max(1, (w + gap) / (cw + gap))
	brk := -1
	if has_groups && gap == 1 && n * (cw + gap) + 1 <= w do brk = g[0]
	for start := 0; start < n; start += per_line {
		chunk := cores[start:min(n, start + per_line)]
		for r := h - 1; r >= 0; r -= 1 {
			x := 0
			for v, i in chunk {
				if start + i == brk {
					pput(p, x, 0x2502, ST_DIM)
					x += 1
				}
				lv := int(roundf(clamp(v, 0, 100) / 100 * f64(h * 8)))
				if v >= 1 && lv == 0 do lv = 1
				cell := lv > r * 8 ? min(8, lv - r * 8) : 0
				if cell > 0 do prep(p, x, tui_blocks[cell], cw, pct_color(v))
				else if r == 0 do prep(p, x, 0x2581, cw, ST_DIM)
				x += cw
				if gap == 1 && i < len(chunk) - 1 do x += 1
			}
			pnl(p)
		}
		// per-core percentage under each column (needs 2+ cells per core)
		if cw >= 2 {
			x := 0
			for v, i in chunk {
				if start + i == brk {
					pput(p, x, 0x2502, ST_DIM)
					x += 1
				}
				pct := u32(roundf(clamp(v, 0, 100)))
				txt := cw >= 4 ? tprintf("%d%%", pct) : tprintf("%d", min(pct, cw >= 3 ? 100 : 99))
				pad := max(cw - len(txt), 0)
				ptxt(p, x + pad, txt, pct_color(v))
				x += cw
				if gap == 1 && i < len(chunk) - 1 do x += 1
			}
			pnl(p)
		}
	}
}

@(private = "file")
panels :: proc(app: ^App, p0: P, gh: int, heights: []int) -> int {
	n := 0
	for i in 0 ..< 2 + TUI_MAX_GPUS + 3 {
		h, ok := panel(app, i, p0, gh)
		if !ok do continue
		heights[n] = h
		n += 1
	}
	return n
}

// Draw panel k (cpu, gpus, power, network, disk); false if absent.
@(private = "file")
panel :: proc(app: ^App, k: int, p0: P, gh: int) -> (int, bool) {
	gd: [TUI_MAX_GPUS]Gpu_Desc
	ng := app_gpus(app, gd[:])
	p := p0
	if k == 0 {
		cpu_panel(app, &p, gh)
	} else if k <= ng {
		gpu_panel(app, &p, gh, gd[k - 1], k - 1)
	} else if k == ng + 1 {
		power_panel(app, &p, gh)
	} else if k == ng + 2 {
		net_panel(app, &p, gh)
	} else if k == ng + 3 {
		if !disk_panel(app, &p) do return 0, false
	} else {
		return 0, false
	}
	return p.lines, true
}

@(private = "file")
right_width :: proc(w: int) -> int {return clamp(w / 3, 6, 13)}

@(private = "file")
temp_str :: proc(t: Maybe(f64)) -> string {
	v, ok := t.?
	return ok ? tprintf("%s°C", ff(v, 0)) : ""
}

@(private = "file")
cpu_panel :: proc(app: ^App, p: ^P, gh: int) {
	d := app.dir
	section(p, app_cpu_model(app))
	rw := right_width(p.w)
	temp := temp_str(dir_get(d, "t.cpu"))
	cpu := app_zoomed(app) ? last_z(app.z.cpu[:app.z.n]) : dir_get(d, "cpu")
	bar_line(p, "CPU", cpu, temp, rw, nil, 4)
	if gh > 0 {
		src := app_zoomed(app) ? gsrc_tail(app.z.cpu[:app.z.n]) : gsrc_hist(&app.h_cpu)
		cgraph(p, src, gh, 100, nil)
	}
	cores_buf: [256]f64
	nc := 0
	for nc < len(cores_buf) {
		name := tprintf("c.%d", nc)
		v, ok := dir_get(d, name).?
		if !ok {
			if !dir_has(d, name) do break
			cores_buf[nc] = 0
			nc += 1
			continue
		}
		cores_buf[nc] = v
		nc += 1
	}
	if nc > 0 {
		ch := gh == 0 ? 1 : gh <= 4 ? 2 : 3
		groups: Maybe([2]int)
		// cores.e comes from the daemon: never more than the cores shown
		if e, ok := tinfo_num(&app.info, "cores.e").?; ok {
			ne := clamp_usize(e, nc)
			groups = [2]int{ne, nc - ne}
		}
		if app.narrow {
			brk: Maybe(int)
			if g, ok := groups.?; ok do brk = g[0]
			core_numbers(p, cores_buf[:nc], brk)
		} else {
			core_strip(p, cores_buf[:nc], ch, groups)
		}
		top, hot := 0, 0
		for v, i in cores_buf[:nc] {
			if v > cores_buf[top] do top = i
			if v >= 90 do hot += 1
		}
		detail := ""
		if e, ok := dir_get(d, "cpu.e").?; ok {
			if pp, ok2 := dir_get(d, "cpu.p").?; ok2 do detail = tprintf("E %s%%  P %s%%  ·  ", ff(e, 0), ff(pp, 0))
		}
		line := hot > 0 ? tprintf("%smax c%d %s%%  ·  %d of %d ≥90%%", detail, top, ff(cores_buf[top], 0), hot, nc) : tprintf("%smax c%d %s%%  ·  %d cores", detail, top, ff(cores_buf[top], 0), nc)
		ptxt(p, 0, line, ST_DIM)
		pnl(p)
	}
	// RAM / swap (MiB series)
	if mt, ok := dir_get(d, "mem.total").?; ok {
		mu := or0(dir_get(d, "mem.used"))
		right := tprintf("%s/%s", human(mu * 1048576, ""), human(mt * 1048576, ""))
		if dir_get(d, "mem.app") != nil && mt > 0 {
			ram_stacked(p, d, mt, right, rw, tinfo_or(&app.info, "os", "") == "linux")
		} else {
			bar_line(p, "RAM", mt > 0 ? Maybe(f64)(100 * mu / mt) : nil, right, rw, nil, 4)
		}
		if gh > 0 {
			rh := max(1, gh / 2)
			src := app_zoomed(app) ? gsrc_tail(app.z.ram[:app.z.n]) : gsrc_hist(&app.h_ram)
			cgraph(p, src, rh, 100, nil)
		}
	}
	if st, ok := dir_get(d, "swap.total").?; ok && st > 0 {
		su := or0(dir_get(d, "swap.used"))
		right := tprintf("%s/%s", human(su * 1048576, ""), human(st * 1048576, ""))
		bar_line(p, "SWAP", 100 * su / st, right, rw, nil, 4)
	}
	if pm, ok := dir_get(d, "psi.mem").?; ok && pm >= 1 {
		ptxt(p, 0, tprintf("memory pressure %s%% stalled  io %s%%", ff(pm, 0), ff(or0(dir_get(d, "psi.io")), 0)), st_fgc(.Yellow))
		pnl(p)
	}
}

@(private = "file")
gpu_panel :: proc(app: ^App, p: ^P, gh: int, g: Gpu_Desc, gi: int) {
	d := app.dir
	pre := g.prefix
	section(p, tui_privacy >= 2 ? "GPU" : g.name)
	rw := right_width(p.w)
	tkey := g.kind == .Amd ? "t.agpu" : tprintf("%s.t", pre)
	temp := temp_str(dir_get(d, tkey))
	util := app_zoomed(app) ? last_z(app.z.gpu[gi][:app.z.n]) : dir_get(d, tprintf("%s.u", pre))
	bar_line(p, "GPU", util, temp, rw, nil, 4)
	if gh > 0 {
		src := app_zoomed(app) ? gsrc_tail(app.z.gpu[gi][:app.z.n]) : gsrc_hist(&app.h_gpu[gi])
		cgraph(p, src, gh, 100, nil)
	}
	mems: [2][3]string
	switch g.kind {
	case .Nvidia:
		mems = {{"VRAM", "mem", "memt"}, {"", "", ""}}
	case .Amd:
		mems = {{"VRAM", "vram", "vramt"}, {"SHRD", "gtt", "gttt"}}
	case .Apple:
		mems = {{"GMEM", "mem", "memt"}, {"", "", ""}}
	}
	for m in mems {
		if len(m[0]) == 0 do continue
		used, ok1 := dir_get(d, tprintf("%s.%s", pre, m[1])).?
		total, ok2 := dir_get(d, tprintf("%s.%s", pre, m[2])).?
		if !ok1 || !ok2 || total <= 0 do continue
		right := tprintf("%s/%s", human(used * 1048576, ""), human(total * 1048576, ""))
		bar_line(p, m[0], 100 * used / total, right, rw, nil, 4)
	}
	if g.kind == .Nvidia {
		if clk, ok := dir_get(d, tprintf("%s.sm", pre)).?; ok {
			thr := dir_get(d, tprintf("%s.thr", pre))
			t: u32 = 0
			if x, ok2 := thr.?; ok2 do t = u32(clamp_usize(x, int(max(u32))))
			why := t & 0x20 != 0 || t & 0x40 != 0 ? "  thermal throttle" : t & 0x4 != 0 ? "  power cap" : ""
			ptxt(p, 0, tprintf("%s MHz%s", ff(clk, 0), why), len(why) > 0 ? st_fgc(.Yellow) : ST_DIM)
			pnl(p)
		}
	}
}

@(private = "file")
power_panel :: proc(app: ^App, p: ^P, gh: int) {
	pw := app_power(app, app_look(app))
	section(p, "Power")
	x := ptxt(p, 0, "↯ ", st_fgc(.Yellow))
	if t, ok := pw.total.?; ok {
		x += ptxt(p, x, watts_str(t), ST_BOLD)
		x += ptxt(p, x, tprintf(" total · %s", pw.label), ST_DIM)
	} else {
		x += ptxt(p, x, "total n/a", ST_DIM)
	}
	extra := ""
	if b, ok := dir_get(app.dir, "batt").?; ok {
		ac := or0(dir_get(app.dir, "ac"))
		extra = tprintf("batt %s%%%s", ff(b, 0), ac > 0 ? " AC" : "")
	}
	if len(extra) > 0 && x + 2 + ulen(extra) <= p.w do ptxt(p, p.w - ulen(extra), extra, ST_DIM)
	pnl(p)
	if gh > 0 {
		if app_zoomed(app) {
			z := app.z.watts[:app.z.n]
			cgraph(p, gsrc_tail(z), max(1, gh / 2), max(f64(tail_max(z, p.w)), 1), st_fgc(.Yellow))
		} else if hist_max(&app.h_watts, p.w) > 0 {
			limits: f64 = 0
			for pt in pw.parts[:pw.n] do limits += or0(pt.limit)
			cgraph(p, gsrc_hist(&app.h_watts), max(1, gh / 2), max(max(f64(hist_max(&app.h_watts, p.w)), limits), 1), st_fgc(.Yellow))
		}
	}
	ref := pw.total.? or_else 1
	lw := 4
	for pt in pw.parts[:pw.n] {
		ref = max(ref, or0(pt.w))
		lw = max(lw, len(pt.label))
	}
	rw := right_width(p.w)
	for pt in pw.parts[:pw.n] {
		w, ok := pt.w.?
		if !ok {
			bar_line(p, pt.label, nil, "", rw, "n/a", lw)
			continue
		}
		right := ""
		if l, lok := pt.limit.?; lok do right = tprintf("of %sW", ff(l, 0))
		else if pw.total != nil do right = tprintf("%s%% of total", ff(100 * w / ref, 0))
		bar_line(p, pt.label, 100 * w / (pt.limit.? or_else ref), right, rw, watts_str(w), lw)
	}
	// cost line
	if price, ok := tinfo_num(&app.info, "price_per_kwh").?; ok {
		cur := tinfo_or(&app.info, "currency", "$")
		if app_zoomed(app) {
			ptxt(p, 0, tprintf("%s window: %s kWh = %s%s (%s%s/kWh)", tui_mode_name[app.mode], ff(app.z.kwh, 2), cur, ff(app.z.kwh * price, 2), cur, ff(price, 2)), ST_DIM)
			pnl(p)
		} else if t, tok := pw.total.?; tok {
			ptxt(p, 0, cost_line(app, t, pw.label, price, cur), ST_DIM)
			pnl(p)
		}
	}
	if len(pw.note) > 0 {
		ptxt(p, 0, pw.note, ST_DIM)
		pnl(p)
	}
}

// "$0.012/h · $0.29/day at ≈120W wall est." (shared with the btop view).
cost_line :: proc(app: ^App, t: f64, label: string, price: f64, cur: string) -> string {
	wall_known := label == "whole Mac"
	base := tinfo_num(&app.info, "baseline_watts").? or_else 30
	eff := tinfo_num(&app.info, "psu_efficiency").? or_else 0.9
	plug := dir_get(app.dir, "p.wall")
	pl, has_plug := plug.?
	wall := has_plug ? pl : wall_known ? t : (t + base) / eff
	approx := has_plug || wall_known ? "" : "≈"
	tail := has_plug ? " wall" : wall_known ? "" : " wall est."
	return tprintf("%s%s/h · %s%s/day at %s%sW%s", cur, ff(wall / 1000 * price, 3), cur, ff(wall * 24 / 1000 * price, 2), approx, ff(wall, 0), tail)
}

// Disks: rates and busy % per physical disk, then space per filesystem.
@(private = "file")
disk_panel :: proc(app: ^App, p: ^P) -> bool {
	d := app.dir
	any := false
	for name in d.names {
		if has_prefix(name, "d.") || has_prefix(name, "fs.") {
			any = true
			break
		}
	}
	if !any do return false
	section(p, "Disk")
	rw := right_width(p.w)
	lw := 4
	for name in d.names do if has_prefix(name, "d.") && has_suffix(name, ".u") do lw = max(lw, min(max(ulen(name) - 4, 0), 10))
	disk_i := 0
	for name in d.names {
		if !has_prefix(name, "d.") || !has_suffix(name, ".u") || len(name) < 4 do continue
		dn := name[2:len(name) - 2]
		r := or0(dir_get(d, tprintf("d.%s.r", dn)))
		w := or0(dir_get(d, tprintf("d.%s.w", dn)))
		u := dir_get(d, name)
		right := tprintf("▼%s ▲%s", human(r * 1024, ""), human(w * 1024, ""))
		disk_i += 1
		shown := masked(2, "disk", disk_i, dn)
		bar_line(p, ucut(shown, lw), u, right, max(rw, ulen(right)), nil, lw)
	}
	vol_i := 0
	for name in d.names {
		if !has_prefix(name, "fs.") || !has_suffix(name, ".size") || len(name) < 8 do continue
		lbl := name[3:len(name) - 5]
		size, ok := dir_get(d, name).?
		if !ok do continue
		used, ok2 := dir_get(d, tprintf("fs.%s.used", lbl)).?
		if !ok2 do continue
		right := tprintf("%s/%s", human(used * 1048576, ""), human(size * 1048576, ""))
		vol_i += 1
		vl := masked(2, "vol", vol_i, lbl)
		bar_line(p, ucut(vl, lw), size > 0 ? Maybe(f64)(100 * used / size) : nil, right, max(rw, ulen(right)), nil, lw)
	}
	return true
}

@(private = "file")
net_panel :: proc(app: ^App, p: ^P, gh: int) {
	section(p, "Network")
	d := app_derive(app, app_look(app))
	half := p.w / 2
	x := ptxt(p, 0, "▼ ", st_fgc(.Cyan))
	ptxt(p, x, human(or0(d.rx), "/s"), ST_BOLD)
	x = half
	x += ptxt(p, x, "▲ ", st_fgc(.Magenta))
	ptxt(p, x, human(or0(d.tx), "/s"), ST_BOLD)
	pnl(p)
	nh := gh > 0 ? max(1, gh / 2) : 1
	top: f64 = 1
	if app_zoomed(app) {
		zr := app.z.rx[:app.z.n]
		zt := app.z.tx[:app.z.n]
		top = max(1, max(f64(tail_max(zr, p.w)), f64(tail_max(zt, p.w))))
		cgraph(p, gsrc_tail(zr), nh, top, st_fgc(.Cyan))
		cgraph(p, gsrc_tail(zt), nh, top, st_fgc(.Magenta))
	} else {
		top = max(1, max(f64(hist_max(&app.h_rx, p.w)), f64(hist_max(&app.h_tx, p.w))))
		cgraph(p, gsrc_hist(&app.h_rx), nh, top, st_fgc(.Cyan))
		cgraph(p, gsrc_hist(&app.h_tx), nh, top, st_fgc(.Magenta))
	}
	line := tprintf("peak %s", human(top, "/s"))
	// tailscale separately
	ts_rx, ts_tx: Maybe(f64)
	for name in app.dir.names {
		if !has_prefix(name, "n.") || len(name) < 6 do continue
		if app_iface_kind(app, name[2:len(name) - 3]) != "tailscale" do continue
		if has_suffix(name, ".rx") do ts_rx = or0(ts_rx) + or0(dir_get(app.dir, name)) * 1024
		if has_suffix(name, ".tx") do ts_tx = or0(ts_tx) + or0(dir_get(app.dir, name)) * 1024
	}
	if ts_rx != nil || ts_tx != nil {
		line = tprintf("%s  ·  %s ▼%s ▲%s", line, vpn_label(), human(or0(ts_rx), "/s"), human(or0(ts_tx), "/s"))
	}
	if app_zoomed(app) {
		line = tprintf("%s  ·  %s → %s (%s)", line, fmt_local(app.z.start)[5:], fmt_local(app.z.end)[5:], string(app.z.tier[:app.z.tlen]))
	}
	ptxt(p, 0, line, ST_DIM)
	pnl(p)
}

@(private = "file")
header :: proc(app: ^App, d: Derived, w: int) {
	s := &app.scr
	host := app_host_name(app)
	clock := app_clock(app)
	pw := ""
	if x, ok := d.watts.?; ok do pw = tprintf("↯%s", watts_str(x))
	used := ulen(host) + len(clock) + ulen(pw)
	gap := w > used ? w - used : 1
	x := scr_text(s, 0, 0, host, ST_BOLD, w)
	cl := app_cached_label(app)
	if len(cl) > 0 && x + ulen(cl) + 2 < gap / 2 + x do x += scr_text(s, x, 0, cl, ST_DIM, w - x)
	x += gap / 2
	x += scr_text(s, x, 0, pw, st_fgc(.Yellow), w - min(x, w))
	x += gap - gap / 2
	scr_text(s, x, 0, clock, ST_DIM, w - min(x, w))
}

classic_draw :: proc(app: ^App) {
	s := &app.scr
	if lm, have := app_loading_msg(app); have {
		// classic has no frames to keep: host line, message, footer
		scr_text(s, 0, 0, app_host_name(app), ST_BOLD, s.w)
		scr_text(s, max(s.w - ulen(lm), 0) / 2, s.h / 2, lm, ST_DIM, s.w)
		app_footer(app, s.h - 1, s.w)
		return
	}
	cols := s.w
	rows := s.h
	ncol := cols < 84 ? 1 : 2
	colw := ncol == 1 ? min(cols, 72) : (cols - 3) / 2
	app.narrow = ncol == 1
	heights: [16]int
	p0 := P{scr = s, x = 0, w = colw, y = 0, dry = true}
	gd: [TUI_MAX_GPUS]Gpu_Desc
	key := Layout_Key{w = cols, h = rows, host = app.host_i, np = panels(app, p0, 0, heights[:]), ng = app_gpus(app, gd[:]), style = 0}
	np := layout_plan(&app.layout, key, rows, ncol, app, p0, heights[:])
	gh := app.layout.gh
	d := app_derive(app, app_look(app))
	header(app, d, ncol == 1 ? colw : cols)
	if ncol == 1 {
		y := 1
		for pi in 0 ..< np {
			panel(app, pi, P{scr = s, x = 0, w = colw, y = y}, gh)
			y += heights[pi]
		}
		app_footer(app, y, colw)
	} else {
		yl, yr := 1, 1
		for pi in 0 ..< np {
			if app.layout.side[pi] == 0 {
				panel(app, pi, P{scr = s, x = 0, w = colw, y = yl}, gh)
				yl += heights[pi]
			} else {
				panel(app, pi, P{scr = s, x = colw + 3, w = colw, y = yr}, gh)
				yr += heights[pi]
			}
		}
		bottom := max(yl, yr)
		for y in 1 ..< min(bottom, rows) do scr_put(s, colw + 1, y, 0x2502, ST_DIM)
		app_footer(app, bottom, cols)
	}
}
