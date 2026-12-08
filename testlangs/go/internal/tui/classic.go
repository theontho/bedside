package tui

import (
	"fmt"
	"math"
	"strconv"
	"strings"
	"time"

	"vitals/internal/sys"
)

func (a *App) draw() {
	s := &a.scr
	s.Clear()
	a.hits.clear()
	// only the btop host view has a page taller than the window
	a.vmax, a.vpage = 0, 0
	a.procsOnScreen = false
	// the boxes drawn below ask again: none shown means no requests
	a.pv.wantProcs, a.pv.wantSensors = false, false
	var tiny bool
	if a.style == styleBtop && !a.showJobs {
		tiny = s.W < 16 || s.H < 2
	} else {
		tiny = s.W < 20 || s.H < 5
	}
	if tiny {
		s.Text(0, 0, "vitals: too small", dimSt, s.W)
		return
	}
	if a.showFleet && a.fleet != nil {
		a.fleet.draw(s, a.status, &a.hits)
		return
	}
	if a.showJobs {
		a.jobs.price = a.info.num("price_per_kwh")
		a.jobs.currency = a.info.getOr("currency", "$")
		a.jobs.macos = a.info.getOr("os", "") == "macos"
		if lm, ok := a.loadingMsg(); ok && a.connecting {
			s.Text(0, 0, a.hostName(), bold, s.W)
			s.Text(0, 2, lm, dimSt, s.W)
			return
		}
		// jobs=1: tracked; jobs=0: off in its config
		tracked := -1
		jv, jok := a.info.get("jobs")
		a.jobs.off = jok && jv == "0"
		if _, ok := a.info.get("host"); ok {
			tracked = 0
			if jok && jv == "1" {
				tracked = 1
			}
		}
		a.jobs.draw(s, a.hostName(), a.conn != nil, tracked)
		// its footer, when drawn, starts with "j back"
		if s.W >= 6 {
			ok := true
			for i, ch := range "j back" {
				ok = ok && s.Back[(s.H-1)*s.W+i].Ch == ch
			}
			if ok {
				a.hits.add(0, s.H-1, 6, 1, Act{kind: actKey, n: 'j'})
			}
		}
		return
	}
	if a.style == styleBtop && btopFits(s.W, s.H) {
		btopDraw(a)
		return
	}
	if lm, ok := a.loadingMsg(); ok {
		s.Text(0, 0, a.hostName(), bold, s.W)
		s.Text(max(0, s.W-ulen(lm))/2, s.H/2, lm, dimSt, s.W)
		a.footer(s.H-1, s.W)
		return
	}
	cols, rows := s.W, s.H
	ncol := 2
	colw := (cols - 3) / 2
	if cols < 84 {
		ncol = 1
		colw = min(cols, 72)
	}
	a.narrow = ncol == 1
	var heights [16]int
	p0 := P{scr: s, x: 0, w: colw, y: 0, dry: true}
	measure := func(gh int, out []int) int { return a.panels(p0, gh, out) }
	key := LayoutKey{w: cols, h: rows, host: a.hostI, np: measure(0, heights[:]), ng: len(a.gpus()), style: 0}
	np := a.layout.plan(key, rows, ncol, measure, heights[:])
	gh := a.layout.gh
	d := a.derive(a.dir)
	if ncol == 1 {
		a.header(d, colw)
		y := 1
		for pi := 0; pi < np; pi++ {
			a.panel(pi, P{scr: s, x: 0, w: colw, y: y}, gh)
			y += heights[pi]
		}
		a.footer(y, colw)
	} else {
		a.header(d, cols)
		yl, yr := 1, 1
		for pi := 0; pi < np; pi++ {
			if a.layout.side[pi] == 0 {
				a.panel(pi, P{scr: s, x: 0, w: colw, y: yl}, gh)
				yl += heights[pi]
			} else {
				a.panel(pi, P{scr: s, x: colw + 3, w: colw, y: yr}, gh)
				yr += heights[pi]
			}
		}
		bottom := max(yl, yr)
		for y := 1; y < min(bottom, rows); y++ {
			s.Put(colw+1, y, 0x2502, dimSt)
		}
		a.footer(bottom, cols)
	}
}

// localTm is Zig's sys.localTm: times from another host or disk are clamped
// to years 0..9999 (less a day each side).
func localTm(t int64) time.Time {
	return sys.LocalTm(min(max(t, -62_167_219_200+86400), 253_402_300_799-86400))
}

func clockStr(t int64) string {
	tm := localTm(t)
	return fmt.Sprintf("%02d:%02d:%02d", tm.Hour(), tm.Minute(), tm.Second())
}

func (a *App) clockT() int64 {
	if a.lastT > 0 {
		return a.lastT
	}
	return sys.Now()
}

func (a *App) header(d Derived, w int) {
	s := &a.scr
	host := a.hostName()
	clock := clockStr(a.clockT())
	pw := ""
	if d.watts.ok {
		pw = "↯" + wattsStr(d.watts.v)
	}
	used := ulen(host) + len(clock) + ulen(pw)
	gap := 1
	if w > used {
		gap = w - used
	}
	x := s.Text(0, 0, host, bold, w)
	if cl := a.cachedLabel(); cl != "" && x+ulen(cl)+2 < gap/2+x {
		x += s.Text(x, 0, cl, dimSt, w-x)
	}
	x += gap / 2
	x += s.Text(x, 0, pw, fgc(ColYellow), w-min(x, w))
	x += gap - gap/2
	s.Text(x, 0, clock, dimSt, w-min(x, w))
}

func (a *App) footer(y, w int) {
	s := &a.scr
	if y >= s.H {
		return
	}
	// a page taller than the window: rows above and below, kept in view
	up, down := "", ""
	if a.vscroll > 0 {
		up = "▲ " + strconv.Itoa(a.vscroll) + " rows"
	}
	if a.vscroll < a.vmax {
		down = "▼ " + strconv.Itoa(a.vmax-a.vscroll) + " rows"
	}
	pgUp := &Act{kind: actNav, n: navPageUp}
	pgDn := &Act{kind: actNav, n: navPageDown}
	if a.status != "" {
		hintLine(s, y, w, []Hint{{t: a.status, st: stylep(fgc(ColYellow))}, {t: up, act: pgUp}, {t: down, act: pgDn}}, 1, &a.hits)
		return
	}
	mode := modeName[a.mode]
	if a.offset > 0 {
		mode += " -" + strconv.FormatInt(floorDiv64(a.offset, 3600), 10) + "h"
	}
	isBtop := a.style == styleBtop
	key := func(k byte) *Act { return &Act{kind: actKey, n: int(k)} }
	sty := "b btop"
	syncT := ""
	if isBtop {
		sty = "b classic"
		syncT = "s sync"
		if a.netSync {
			syncT = "s unsync"
		}
	}
	oT := ""
	if isBtop && a.panelsAvail() {
		oT = "o procs"
		if a.pv.wantProcs || a.pv.wantSensors {
			oT = "o hide procs"
		}
	}
	hostT := ""
	if len(a.hosts) > 1 {
		hostT = "tab host"
	}
	priv := "p privacy:all"
	switch privacy {
	case 0:
		priv = "p privacy"
	case 1:
		priv = "p privacy:names"
	}
	segs := []Hint{
		{t: "q quits"},
		{t: mode},
		{t: "+", act: key('+')},
		{t: "/", join: true},
		{t: "-", act: key('-'), join: true},
		{t: " zoom", join: true},
		{t: "←", act: key('h')},
		{t: "→", act: key('l'), join: true},
		{t: " scroll", join: true},
		{t: sty, act: key('b')},
		{t: syncT, act: key('s')},
		{t: oT, act: key('o')},
		{t: hostT, act: key('\t')},
		{t: "j jobs", act: key('j')},
		{t: priv, act: key('p')},
		{t: strconv.FormatUint(uint64(a.intervalS), 10) + "s"},
		{t: up, act: pgUp},
		{t: down, act: pgDn},
	}
	hintLine(s, y, w, segs, len(segs)-2, &a.hits)
}

// P is a classic panel writer (dry: only measure lines).
type P struct {
	scr     *Screen
	x, w, y int
	dry     bool
	lines   int
}

func (p *P) row() int { return p.y + p.lines }
func (p *P) nl()      { p.lines++ }
func (p *P) txt(col int, s string, sty Style) int {
	if p.dry || col >= p.w {
		return ulen(s)
	}
	return p.scr.Text(p.x+col, p.row(), s, sty, p.w-col)
}
func (p *P) rep(col int, ch rune, n int, sty Style) {
	if p.dry {
		return
	}
	for i := 0; i < n && col+i < p.w; i++ {
		p.scr.Put(p.x+col+i, p.row(), ch, sty)
	}
}
func (p *P) put(col int, ch rune, sty Style) {
	if p.dry || col >= p.w {
		return
	}
	p.scr.Put(p.x+col, p.row(), ch, sty)
}

func section(p *P, title string) {
	x := p.txt(0, "─ ", dimSt)
	x += p.txt(x, title, bold)
	x += p.txt(x, " ", plain)
	if x < p.w {
		p.rep(x, 0x2500, p.w-x, dimSt)
	}
	p.nl()
}

func bar(p *P, col int, pct opt, bw int) {
	if !pct.ok {
		p.rep(col, 0x00B7, bw, dimSt)
		return
	}
	n := roundU(zclamp(pct.v, 0, 100) / 100 * float64(bw))
	p.rep(col, 0x2588, n, pctColor(pct))
	p.rep(col+n, 0x2591, bw-n, dimSt)
}

// fmt3 is Zig's "{d:3.0}%".
func fmt3(v float64) string { return sys.PadR(sys.ZF(v, 0), 3) + "%" }

func ramStacked(p *P, d *Dir, mt float64, right string, rw int, linux bool) {
	type seg struct {
		name string
		v    float64
		st   Style
	}
	app := d.get("mem.app").or(0)
	wired := d.get("mem.wired").or(0)
	compV := d.get("mem.comp")
	if !compV.ok {
		compV = d.get("zram.mem")
	}
	comp := compV.or(0)
	free := d.get("mem.free").or(0)
	rest := zmax(0, mt-app-wired-comp-free)
	cache := zmin(d.get("mem.cache").or(rest), rest)
	n := func(l, m string) string {
		if linux {
			return l
		}
		return m
	}
	all := []seg{
		{n("used", "app"), app, fgc(ColYellow)},
		{n("kernel", "wired"), wired, fgc(ColRed)},
		{n("zram", "comp"), comp, fgc(ColMagenta)},
		{"cache", cache, fgc(ColCyan)},
	}
	var segs []seg
	for i, sg := range all {
		if i == 2 && !compV.ok {
			continue
		}
		segs = append(segs, sg)
	}
	used := app + wired + comp
	pct := 100 * used / mt
	value := fmt3(pct)
	vw := max(4, ulen(value))
	need := 4 + 1 + 1 + vw + 1 + rw
	bw := 4
	if p.w > need+4 {
		bw = p.w - need
	}
	p.txt(0, "RAM", bold)
	x := 5
	acc := 0.0
	drawn := 0
	for _, sg := range segs {
		acc += sg.v
		upto := roundU(zclamp(acc/mt, 0, 1) * float64(bw))
		if upto > drawn {
			p.rep(x+drawn, 0x2588, upto-drawn, sg.st)
			drawn = upto
		}
	}
	if bw > drawn {
		p.rep(x+drawn, 0x2591, bw-drawn, dimSt)
	}
	x += bw + 1
	x += vw - ulen(value)
	x += p.txt(x, value, pctColor(some(pct)))
	x++
	if rl := ulen(right); rw > rl {
		x += rw - rl
	}
	p.txt(x, right, plain)
	p.nl()
	lx := 4
	broke := false
	for _, sg := range segs {
		t := sg.name + " " + human(sg.v*1048576, "")
		if lx > 5 {
			lx++
		}
		if lx+1+ulen(t) > p.w {
			broke = true
			break
		}
		lx += p.txt(lx, "■", sg.st)
		lx += p.txt(lx, t, dimSt)
		lx++
	}
	if !broke {
		t := "free " + human(free*1048576, "")
		if lx > 5 {
			lx++
		}
		if lx+ulen(t) <= p.w {
			p.txt(lx, t, dimSt)
		}
	}
	p.nl()
}

// barLine: LABEL ████░░░ 42% right. value "" with hasValue false = pct.
func barLine(p *P, label string, pct opt, right string, rw int, value string, hasValue bool, lw int) {
	if !hasValue {
		if pct.ok {
			value = fmt3(pct.v)
		} else {
			value = " n/a"
		}
	}
	vw := max(4, ulen(value))
	need := lw + 1 + 1 + vw + 1 + rw
	bw := 4
	if p.w > need+4 {
		bw = p.w - need
	}
	p.txt(0, label, bold)
	x := lw + 1
	bar(p, x, pct, bw)
	x += bw + 1
	x += vw - ulen(value)
	x += p.txt(x, value, pctColor(pct))
	x++
	if rl := ulen(right); rw > rl {
		x += rw - rl
	}
	p.txt(x, right, plain)
	p.nl()
}

// cgraph is the classic multi-row block graph of the last w values.
func cgraph(p *P, src Source, h int, top float64, tint *Style) {
	w := p.w
	for r := h - 1; r >= 0; r-- {
		if !p.dry {
			for i := 0; i < w; i++ {
				x, ok := src.At(w, i)
				lv := 0
				if ok {
					frac := 0.0
					if top > 0 {
						frac = zmax(0, float64(x)) / top
					}
					lv = roundU(zmin(1.0, frac) * float64(h*8))
					if x > 0 && lv == 0 {
						lv = 1
					}
				}
				c := 0
				if lv > r*8 {
					c = min(8, lv-r*8)
				}
				if c > 0 {
					var st Style
					if tint != nil {
						st = *tint
					} else if top == 100 {
						o := none
						if ok {
							o = some(float64(x))
						}
						st = pctColor(o)
					} else {
						st = dimSt
					}
					p.put(i, blocks[c], st)
				} else if r == 0 {
					p.put(i, 0x2581, dimSt)
				}
			}
		}
		p.nl()
	}
}

func stylep(s Style) *Style { return &s }

func zsrcMax(v []float32, n int) float32 {
	var m float32
	k := min(n, len(v))
	for _, x := range v[len(v)-k:] {
		if x == x {
			m = float32(zmax(float64(m), float64(x)))
		}
	}
	return m
}

func lastZ(v []float32) opt {
	for i := len(v) - 1; i >= 0; i-- {
		if v[i] == v[i] {
			return some(float64(v[i]))
		}
	}
	return none
}

func pctU(v float64) int { return roundU(zclamp(v, 0, 100)) }

func coreNumbersC(p *P, cores []float64, brk int) {
	x := 0
	for i, v := range cores {
		t := strconv.Itoa(pctU(v))
		sep := brk >= 0 && brk == i && i > 0
		need := len(t)
		if x > 0 {
			need++
		}
		if sep {
			need += 2
		}
		if x > 0 && x+need > p.w {
			p.nl()
			x = 0
		}
		if x > 0 {
			x++
		}
		if sep {
			p.put(x, 0x2502, dimSt)
			x += 2
		}
		x += p.txt(x, t, pctColor(some(v)))
	}
	p.nl()
}

func coreStrip(p *P, cores []float64, h int, groups []int) {
	n := len(cores)
	if n == 0 {
		return
	}
	w := p.w
	gap := 0
	if 2*n-1 <= w {
		gap = 1
	}
	room := w
	if groups != nil {
		room--
	}
	cw := min(max((room+gap)/n-gap, 1), 5)
	if (room+gap)/n < gap {
		cw = 1
	}
	perLine := max(1, (w+gap)/(cw+gap))
	brk := -1
	if groups != nil && gap == 1 && n*(cw+gap)+1 <= w {
		brk = groups[0]
	}
	for start := 0; start < n; start += perLine {
		chunk := cores[start:min(n, start+perLine)]
		for r := h - 1; r >= 0; r-- {
			x := 0
			for i, v := range chunk {
				if brk >= 0 && start+i == brk {
					p.put(x, 0x2502, dimSt)
					x++
				}
				lv := roundU(zclamp(v, 0, 100) / 100 * float64(h*8))
				if v >= 1 && lv == 0 {
					lv = 1
				}
				c := 0
				if lv > r*8 {
					c = min(8, lv-r*8)
				}
				if c > 0 {
					p.rep(x, blocks[c], cw, pctColor(some(v)))
				} else if r == 0 {
					p.rep(x, 0x2581, cw, dimSt)
				}
				x += cw
				if gap == 1 && i < len(chunk)-1 {
					x++
				}
			}
			p.nl()
		}
		if cw >= 2 {
			x := 0
			for i, v := range chunk {
				if brk >= 0 && start+i == brk {
					p.put(x, 0x2502, dimSt)
					x++
				}
				pct := pctU(v)
				var t string
				if cw >= 4 {
					t = strconv.Itoa(pct) + "%"
				} else {
					lim := 99
					if cw >= 3 {
						lim = 100
					}
					t = strconv.Itoa(min(pct, lim))
				}
				pad := max(0, cw-len(t))
				p.txt(x+pad, t, pctColor(some(v)))
				x += cw
				if gap == 1 && i < len(chunk)-1 {
					x++
				}
			}
			p.nl()
		}
	}
}

func (a *App) panels(p0 P, gh int, heights []int) int {
	n := 0
	for i := 0; i < 2+maxGpus+3; i++ {
		h, ok := a.panel(i, p0, gh)
		if !ok {
			continue
		}
		heights[n] = h
		n++
	}
	return n
}

func (a *App) panel(k int, p0 P, gh int) (int, bool) {
	gd := a.gpus()
	ng := len(gd)
	p := p0
	switch {
	case k == 0:
		a.cpuPanel(&p, gh)
	case k <= ng:
		a.gpuPanel(&p, gh, gd[k-1], k-1)
	case k == ng+1:
		a.powerPanel(&p, gh)
	case k == ng+2:
		a.netPanel(&p, gh)
	case k == ng+3:
		if !a.diskPanel(&p) {
			return 0, false
		}
	default:
		return 0, false
	}
	return p.lines, true
}

func rightWidth(w int) int { return min(max(w/3, 6), 13) }

func (a *App) cpuPanel(p *P, gh int) {
	d := a.dir
	section(p, a.cpuModel())
	rw := rightWidth(p.w)
	temp := ""
	if t := d.get("t.cpu"); t.ok {
		temp = sys.ZF(t.v, 0) + "°C"
	}
	cpu := d.get("cpu")
	if a.zoomed() {
		cpu = lastZ(a.z.cpu[:a.z.n])
	}
	barLine(p, "CPU", cpu, temp, rw, "", false, 4)
	if gh > 0 {
		if a.zoomed() {
			cgraph(p, Slice(a.z.cpu[:a.z.n]), gh, 100, nil)
		} else {
			cgraph(p, &a.hCpu, gh, 100, nil)
		}
	}
	var cores []float64
	for nc := 0; nc < 256; nc++ {
		name := "c." + strconv.Itoa(nc)
		v := d.get(name)
		if !v.ok {
			if !d.has(name) {
				break
			}
			cores = append(cores, 0)
			continue
		}
		cores = append(cores, v.v)
	}
	nc := len(cores)
	if nc > 0 {
		ch := 3
		if gh == 0 {
			ch = 1
		} else if gh <= 4 {
			ch = 2
		}
		var groups []int
		if e := a.info.num("cores.e"); e.ok {
			ne := sys.ClampInt(e.v, nc)
			groups = []int{ne, nc - ne}
		}
		if a.narrow {
			brk := -1
			if groups != nil {
				brk = groups[0]
			}
			coreNumbersC(p, cores, brk)
		} else {
			coreStrip(p, cores, ch, groups)
		}
		top, hot := 0, 0
		for i, v := range cores {
			if v > cores[top] {
				top = i
			}
			if v >= 90 {
				hot++
			}
		}
		detail := ""
		if e := d.get("cpu.e"); e.ok {
			if pp := d.get("cpu.p"); pp.ok {
				detail = "E " + sys.ZF(e.v, 0) + "%  P " + sys.ZF(pp.v, 0) + "%  ·  "
			}
		}
		var line string
		if hot > 0 {
			line = fmt.Sprintf("%smax c%d %s%%  ·  %d of %d ≥90%%", detail, top, sys.ZF(cores[top], 0), hot, nc)
		} else {
			line = fmt.Sprintf("%smax c%d %s%%  ·  %d cores", detail, top, sys.ZF(cores[top], 0), nc)
		}
		p.txt(0, line, dimSt)
		p.nl()
	}
	if mt := d.get("mem.total"); mt.ok {
		mu := d.get("mem.used").or(0)
		right := human(mu*1048576, "") + "/" + human(mt.v*1048576, "")
		if d.get("mem.app").ok && mt.v > 0 {
			ramStacked(p, d, mt.v, right, rw, a.info.getOr("os", "") == "linux")
		} else {
			pc := none
			if mt.v > 0 {
				pc = some(100 * mu / mt.v)
			}
			barLine(p, "RAM", pc, right, rw, "", false, 4)
		}
		if gh > 0 {
			rh := max(1, gh/2)
			if a.zoomed() {
				cgraph(p, Slice(a.z.ram[:a.z.n]), rh, 100, nil)
			} else {
				cgraph(p, &a.hRam, rh, 100, nil)
			}
		}
	}
	if st := d.get("swap.total"); st.ok && st.v > 0 {
		su := d.get("swap.used").or(0)
		right := human(su*1048576, "") + "/" + human(st.v*1048576, "")
		barLine(p, "SWAP", some(100*su/st.v), right, rw, "", false, 4)
	}
	if pm := d.get("psi.mem"); pm.ok && pm.v >= 1 {
		p.txt(0, "memory pressure "+sys.ZF(pm.v, 0)+"% stalled  io "+sys.ZF(d.get("psi.io").or(0), 0)+"%", fgc(ColYellow))
		p.nl()
	}
}

func (a *App) gpuPanel(p *P, gh int, g GpuDesc, gi int) {
	d := a.dir
	pre := g.prefix
	if privacy >= 2 {
		section(p, "GPU")
	} else {
		section(p, g.name)
	}
	rw := rightWidth(p.w)
	tkey := pre + ".t"
	if g.kind == gpuAmd {
		tkey = "t.agpu"
	}
	temp := ""
	if t := d.get(tkey); t.ok {
		temp = sys.ZF(t.v, 0) + "°C"
	}
	util := d.get(pre + ".u")
	if a.zoomed() {
		util = lastZ(a.z.gpu[gi][:a.z.n])
	}
	barLine(p, "GPU", util, temp, rw, "", false, 4)
	if gh > 0 {
		if a.zoomed() {
			cgraph(p, Slice(a.z.gpu[gi][:a.z.n]), gh, 100, nil)
		} else {
			cgraph(p, &a.hGpu[gi], gh, 100, nil)
		}
	}
	var mems [][3]string
	switch g.kind {
	case gpuNvidia:
		mems = [][3]string{{"VRAM", "mem", "memt"}}
	case gpuAmd:
		mems = [][3]string{{"VRAM", "vram", "vramt"}, {"SHRD", "gtt", "gttt"}}
	default:
		mems = [][3]string{{"GMEM", "mem", "memt"}}
	}
	for _, m := range mems {
		used := d.get(pre + "." + m[1])
		if !used.ok {
			continue
		}
		total := d.get(pre + "." + m[2])
		if !total.ok || total.v <= 0 {
			continue
		}
		right := human(used.v*1048576, "") + "/" + human(total.v*1048576, "")
		barLine(p, m[0], some(100*used.v/total.v), right, rw, "", false, 4)
	}
	if g.kind == gpuNvidia {
		sm := d.get(pre + ".sm")
		thr := d.get(pre + ".thr")
		if sm.ok {
			t := uint32(0)
			if thr.ok {
				t = uint32(sys.ClampInt(thr.v, math.MaxUint32))
			}
			why := ""
			if t&0x20 != 0 || t&0x40 != 0 {
				why = "  thermal throttle"
			} else if t&0x4 != 0 {
				why = "  power cap"
			}
			sty := dimSt
			if why != "" {
				sty = fgc(ColYellow)
			}
			p.txt(0, sys.ZF(sm.v, 0)+" MHz"+why, sty)
			p.nl()
		}
	}
}

func (a *App) powerPanel(p *P, gh int) {
	pw := a.power(a.dir)
	section(p, "Power")
	x := p.txt(0, "↯ ", fgc(ColYellow))
	if pw.total.ok {
		x += p.txt(x, wattsStr(pw.total.v), bold)
		x += p.txt(x, " total · "+pw.label, dimSt)
	} else {
		x += p.txt(x, "total n/a", dimSt)
	}
	extra := ""
	if b := a.dir.get("batt"); b.ok {
		ac := ""
		if a.dir.get("ac").or(0) > 0 {
			ac = " AC"
		}
		extra = "batt " + sys.ZF(b.v, 0) + "%" + ac
	}
	if extra != "" && x+2+ulen(extra) <= p.w {
		p.txt(p.w-ulen(extra), extra, dimSt)
	}
	p.nl()
	if gh > 0 {
		if a.zoomed() {
			z := a.z.watts[:a.z.n]
			cgraph(p, Slice(z), max(1, gh/2), zmax(float64(zsrcMax(z, p.w)), 1), stylep(fgc(ColYellow)))
		} else if a.hWatts.max(p.w) > 0 {
			limits := 0.0
			for _, pt := range pw.parts {
				limits += pt.limit.or(0)
			}
			cgraph(p, &a.hWatts, max(1, gh/2), zmax(zmax(float64(a.hWatts.max(p.w)), limits), 1), stylep(fgc(ColYellow)))
		}
	}
	ref := pw.total.or(1)
	lw := 4
	for _, pt := range pw.parts {
		ref = zmax(ref, pt.w.or(0))
		lw = max(lw, len(pt.label))
	}
	rw := rightWidth(p.w)
	for _, pt := range pw.parts {
		if !pt.w.ok {
			barLine(p, pt.label, none, "", rw, "n/a", true, lw)
			continue
		}
		w := pt.w.v
		right := ""
		if pt.limit.ok {
			right = "of " + sys.ZF(pt.limit.v, 0) + "W"
		} else if pw.total.ok {
			right = sys.ZF(100*w/ref, 0) + "% of total"
		}
		barLine(p, pt.label, some(100*w/pt.limit.or(ref)), right, rw, wattsStr(w), true, lw)
	}
	if price := a.info.num("price_per_kwh"); price.ok {
		cur := a.info.getOr("currency", "$")
		if a.zoomed() {
			line := fmt.Sprintf("%s window: %s kWh = %s%s (%s%s/kWh)", modeName[a.mode], sys.ZF(a.z.kwh, 2), cur, sys.ZF(a.z.kwh*price.v, 2), cur, sys.ZF(price.v, 2))
			if len(line) > 128 {
				line = ""
			}
			p.txt(0, line, dimSt)
			p.nl()
		} else if pw.total.ok {
			p.txt(0, costLine(a, pw, price.v, cur), dimSt)
			p.nl()
		}
	}
	if pw.note != "" {
		p.txt(0, pw.note, dimSt)
		p.nl()
	}
}

func costLine(a *App, pw Power, price float64, cur string) string {
	t := pw.total.v
	wallKnown := pw.label == "whole Mac"
	base := a.info.num("baseline_watts").or(30)
	eff := a.info.num("psu_efficiency").or(0.9)
	plug := a.dir.get("p.wall")
	wall := (t + base) / eff
	if plug.ok {
		wall = plug.v
	} else if wallKnown {
		wall = t
	}
	approx := "≈"
	if plug.ok || wallKnown {
		approx = ""
	}
	tail := " wall est."
	if plug.ok {
		tail = " wall"
	} else if wallKnown {
		tail = ""
	}
	line := cur + sys.ZF(wall/1000*price, 3) + "/h · " + cur + sys.ZF(wall*24/1000*price, 2) + "/day at " + approx + sys.ZF(wall, 0) + "W" + tail
	if len(line) > 128 {
		return ""
	}
	return line
}

func (a *App) diskPanel(p *P) bool {
	d := a.dir
	any := false
	for _, name := range d.names {
		if strings.HasPrefix(name, "d.") || strings.HasPrefix(name, "fs.") {
			any = true
			break
		}
	}
	if !any {
		return false
	}
	section(p, "Disk")
	rw := rightWidth(p.w)
	lw := 4
	for _, name := range d.names {
		if strings.HasPrefix(name, "d.") && strings.HasSuffix(name, ".u") && len(name) >= 4 {
			lw = max(lw, min(max(0, ulen(name)-4), 10))
		}
	}
	diskI := 0
	for _, name := range d.names {
		if !strings.HasPrefix(name, "d.") || !strings.HasSuffix(name, ".u") || len(name) < 4 {
			continue
		}
		dn := name[2 : len(name)-2]
		r := d.get("d." + dn + ".r").or(0)
		w := d.get("d." + dn + ".w").or(0)
		u := d.get(name)
		right := "▼" + human(r*1024, "") + " ▲" + human(w*1024, "")
		diskI++
		shown := masked(2, "disk", diskI, dn)
		barLine(p, ucut(shown, lw), u, right, max(rw, ulen(right)), "", false, lw)
	}
	volI := 0
	for _, name := range d.names {
		if !strings.HasPrefix(name, "fs.") || !strings.HasSuffix(name, ".size") || len(name) < 8 {
			continue
		}
		lbl := name[3 : len(name)-5]
		size := d.get(name)
		if !size.ok {
			continue
		}
		used := d.get("fs." + lbl + ".used")
		if !used.ok {
			continue
		}
		right := human(used.v*1048576, "") + "/" + human(size.v*1048576, "")
		volI++
		vl := masked(2, "vol", volI, lbl)
		pc := none
		if size.v > 0 {
			pc = some(100 * used.v / size.v)
		}
		barLine(p, ucut(vl, lw), pc, right, max(rw, ulen(right)), "", false, lw)
	}
	return true
}

func (a *App) netPanel(p *P, gh int) {
	section(p, "Network")
	d := a.derive(a.dir)
	half := p.w / 2
	x := p.txt(0, "▼ ", fgc(ColCyan))
	p.txt(x, human(d.rx.or(0), "/s"), bold)
	x = half
	x += p.txt(x, "▲ ", fgc(ColMagenta))
	p.txt(x, human(d.tx.or(0), "/s"), bold)
	p.nl()
	nh := 1
	if gh > 0 {
		nh = max(1, gh/2)
	}
	var top float64
	if a.zoomed() {
		zr, zt := a.z.rx[:a.z.n], a.z.tx[:a.z.n]
		top = zmax(1, zmax(float64(zsrcMax(zr, p.w)), float64(zsrcMax(zt, p.w))))
		cgraph(p, Slice(zr), nh, top, stylep(fgc(ColCyan)))
		cgraph(p, Slice(zt), nh, top, stylep(fgc(ColMagenta)))
	} else {
		top = zmax(1, zmax(float64(a.hRx.max(p.w)), float64(a.hTx.max(p.w))))
		cgraph(p, &a.hRx, nh, top, stylep(fgc(ColCyan)))
		cgraph(p, &a.hTx, nh, top, stylep(fgc(ColMagenta)))
	}
	line := "peak " + human(top, "/s")
	tsRx, tsTx := none, none
	for _, name := range a.dir.names {
		if !strings.HasPrefix(name, "n.") || len(name) < 6 {
			continue
		}
		if a.ifaceKind(name[2:len(name)-3]) != "tailscale" {
			continue
		}
		if strings.HasSuffix(name, ".rx") {
			tsRx = some(tsRx.or(0) + a.dir.get(name).or(0)*1024)
		}
		if strings.HasSuffix(name, ".tx") {
			tsTx = some(tsTx.or(0) + a.dir.get(name).or(0)*1024)
		}
	}
	if tsRx.ok || tsTx.ok {
		l2 := line + "  ·  " + vpnLabel() + " ▼" + human(tsRx.or(0), "/s") + " ▲" + human(tsTx.or(0), "/s")
		if len(l2) <= 128 {
			line = l2
		}
	}
	if a.zoomed() {
		l3 := line + "  ·  " + sys.FmtLocal(a.z.start)[5:] + " → " + sys.FmtLocal(a.z.end)[5:] + " (" + a.z.tier + ")"
		if len(l3) <= 160 {
			line = l3
		}
	}
	p.txt(0, line, dimSt)
	p.nl()
}
