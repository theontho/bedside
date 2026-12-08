package tui

import (
	"fmt"
	"math"
	"strconv"
	"strings"

	"vitals/internal/sys"
)

// Rect is a screen rectangle.
type Rect struct{ x, y, w, h int }

type bkind int

const (
	kWide bkind = iota
	kMedium
	kNarrow
	kStrip
	kTicker
)

type bplan struct {
	kind                           bkind
	cpu, mem, disks, net, gpu, pwr Rect
	// process and sensors boxes (h = 0 when absent or toggled off)
	procs, sensors Rect
	footerY        int
}

// bopts says which boxes exist. flip is the o key: it turns the process and
// sensors boxes off where they are on by default (wide, narrow, strip) and
// on where they are off (medium, where they take the net and disks areas).
type boxOptsT struct {
	hasGpu, hasPower, procs, sensors, flip bool
}

func btopFits(w, h int) bool { return w >= 16 && h >= 2 }

func bplanFor(w, h int, hasGpu, hasPower bool) bplan {
	return planWith(w, h, boxOptsT{hasGpu: hasGpu, hasPower: hasPower})
}

// kindOf is the kind of layout a size gets (the o key depends on it).
func kindOf(w, h int) bkind {
	switch {
	case h < 6:
		return kTicker
	case h < 24 && w >= 48:
		return kStrip
	case w >= 150:
		return kWide
	case w >= 100:
		return kMedium
	case h < 12:
		return kStrip
	}
	return kNarrow
}

func planWith(w, h int, o boxOptsT) bplan {
	hasGpu, hasPower := o.hasGpu, o.hasPower
	panels := (o.procs || o.sensors) && !hasGpu
	if h < 6 {
		return bplan{kind: kTicker, footerY: h}
	}
	avail := h
	if h >= 12 {
		avail = h - 1
	}
	stripO := boxOptsT{}
	if panels && !o.flip {
		stripO = o
	}
	if h < 24 && w >= 48 {
		return stripPlan(w, avail, hasPower, stripO)
	}
	if w >= 150 && panels && !o.flip {
		return widePanels(w, avail, o)
	}
	bottom := hasGpu || hasPower
	if w >= 100 {
		wide := w >= 150
		var ch int
		if bottom {
			pc := 32
			if wide {
				pc = 34
			}
			ch = max(10, avail*pc/100)
		} else {
			ch = min(max(avail*45/100, 10), avail-10)
		}
		rest := avail - ch
		mh := rest
		if bottom {
			mh = rest * 52 / 100
		}
		bh := rest - mh
		p := bplan{kind: kMedium, cpu: Rect{w: w, h: ch}, footerY: avail}
		if wide {
			p.kind = kWide
			mw := w * 27 / 100
			dw := w * 30 / 100
			p.mem = Rect{y: ch, w: mw, h: mh}
			p.disks = Rect{x: mw, y: ch, w: dw, h: mh}
			p.net = Rect{x: mw + dw, y: ch, w: w - mw - dw, h: mh}
		} else {
			lw := w * 45 / 100
			dh := mh / 2
			p.mem = Rect{y: ch, w: lw, h: mh - dh}
			p.disks = Rect{y: ch + mh - dh, w: lw, h: dh}
			p.net = Rect{x: lw, y: ch, w: w - lw, h: mh}
		}
		by := ch + mh
		if hasGpu && hasPower {
			gw := w * 55 / 100
			p.gpu = Rect{y: by, w: gw, h: bh}
			p.pwr = Rect{x: gw, y: by, w: w - gw, h: bh}
		} else if hasGpu {
			p.gpu = Rect{y: by, w: w, h: bh}
		} else if hasPower {
			p.pwr = Rect{y: by, w: w, h: bh}
		}
		// medium with o: processes in the net area, sensors in the disks one
		if !wide && panels && o.flip {
			if o.procs {
				p.procs = p.net
				p.net = Rect{}
				if o.sensors {
					p.sensors = p.disks
					p.disks = Rect{}
				}
			} else {
				p.sensors = p.net
				p.net = Rect{}
			}
		}
		return p
	}
	if h < 12 {
		return stripPlan(w, avail, hasPower, stripO)
	}
	// narrow: stacked; boxes join in priority order while their minimum
	// heights fit, then the rest is shared by weight
	order := [...]int{0, 1, 3, 4, 5, 2, 6, 7}
	mins := [...]int{8, 4, 4, 5, 5, 5, 6, 5}
	weights := [...]int{30, 14, 12, 14, 15, 15, 24, 14}
	onP := panels && !o.flip
	present := [...]bool{true, true, true, true, hasGpu, hasPower, onP && o.procs, onP && o.sensors}
	var on [8]bool
	used := 0
	for _, i := range order {
		if !present[i] || used+mins[i] > avail {
			continue
		}
		on[i] = true
		used += mins[i]
	}
	wsum := 0
	for i := 0; i < 8; i++ {
		if on[i] {
			wsum += weights[i]
		}
	}
	var hs [8]int
	left := avail - used
	for i := 0; i < 8; i++ {
		if on[i] {
			hs[i] = mins[i] + (avail-used)*weights[i]/wsum
			left -= hs[i] - mins[i]
		}
	}
	hs[0] += left
	var rects [8]Rect
	y := 0
	for i := 0; i < 8; i++ {
		rects[i] = Rect{y: y, h: hs[i]}
		if on[i] {
			rects[i].w = w
		}
		y += hs[i]
	}
	return bplan{kind: kNarrow, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], gpu: rects[4], pwr: rects[5], procs: rects[6], sensors: rects[7], footerY: avail}
}

// widePanels: wide with the process and sensors boxes: cpu on top; on the
// left a row of mem | disks | net and a row of power | sensors; processes
// take the right 36% at full height.
func widePanels(w, avail int, o boxOptsT) bplan {
	ch := max(10, avail*34/100)
	rest := avail - ch
	pw := 0
	if o.procs {
		pw = w * 36 / 100
	}
	lw := w - pw
	row2 := o.hasPower || o.sensors
	mh := rest
	if row2 {
		mh = rest * 48 / 100
	}
	bh := rest - mh
	p := bplan{kind: kWide, cpu: Rect{w: w, h: ch}, footerY: avail}
	mw := lw * 32 / 100
	dw := lw * 32 / 100
	p.mem = Rect{y: ch, w: mw, h: mh}
	p.disks = Rect{x: mw, y: ch, w: dw, h: mh}
	p.net = Rect{x: mw + dw, y: ch, w: lw - mw - dw, h: mh}
	by := ch + mh
	if o.hasPower && o.sensors {
		ww := lw * 38 / 100
		p.pwr = Rect{y: by, w: ww, h: bh}
		p.sensors = Rect{x: ww, y: by, w: lw - ww, h: bh}
	} else if o.hasPower {
		p.pwr = Rect{y: by, w: lw, h: bh}
	} else if o.sensors {
		p.sensors = Rect{y: by, w: lw, h: bh}
	}
	if o.procs {
		p.procs = Rect{x: lw, y: ch, w: pw, h: rest}
	}
	return p
}

// stripPlan: one row of boxes, full height. Boxes join in priority order
// while their minimum widths fit; the spare width is shared by weight.
func stripPlan(w, avail int, hasPower bool, o boxOptsT) bplan {
	mins := [...]int{30, 22, 22, 22, 24, 44, 28}
	weights := [...]int{60, 16, 12, 14, 14, 40, 18}
	order := [...]int{0, 1, 3, 4, 2, 5, 6}
	present := [...]bool{true, true, true, true, hasPower, o.procs, o.sensors}
	var on [7]bool
	used := 0
	for _, i := range order {
		if !present[i] || (i != 0 && used+mins[i] > w) {
			continue
		}
		on[i] = true
		used += min(mins[i], w)
	}
	wsum := 0
	for i := 0; i < 7; i++ {
		if on[i] {
			wsum += weights[i]
		}
	}
	spare := max(0, w-used)
	var ws [7]int
	left := spare
	for i := 0; i < 7; i++ {
		if on[i] {
			extra := spare * weights[i] / wsum
			ws[i] = min(mins[i], w) + extra
			left -= extra
		}
	}
	ws[0] += left
	var rects [7]Rect
	x := 0
	for i := 0; i < 7; i++ {
		rects[i] = Rect{x: x, w: ws[i]}
		if on[i] {
			rects[i].h = avail
		}
		x += ws[i]
	}
	return bplan{kind: kStrip, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], pwr: rects[4], procs: rects[5], sensors: rects[6], footerY: avail}
}

// ---------------------------------------------------------------- colours

func titleSt() Style  { return Style{Fg: cur.Title, Bold: true} }
func hiSt() Style     { return Style{Fg: cur.HiFg, Bold: true} }
func gtext() Style    { return st(cur.GraphText) }
func divSt() Style    { return st(cur.DivLine) }
func inactive() Style { return st(cur.InactiveFg) }
func warnSt() Style   { return st(cur.Available.E) }
func pctStyle(p opt) Style {
	if !p.ok {
		return inactive()
	}
	return st(cur.Cpu.At(p.v / 100))
}
func tempStyle(t float64) Style { return st(cur.Temp.At(t / 100)) }
func pwrBoxInk() Ink {
	a, b := cur.MemBox, cur.ProcBox
	return InkRGB(uint8((uint16(a.R8())+uint16(b.R8()))/2), uint8((uint16(a.G8())+uint16(b.G8()))/2), uint8((uint16(a.B8())+uint16(b.B8()))/2))
}

func paintTheme(s *Screen) {
	fg, bgk := cur.MainFg, cur.MainBg
	for i := range s.Back {
		c := &s.Back[i]
		if c.St.Fg.Kind() == kDefault {
			c.St.Fg = fg
		}
		if bopts.Background && c.St.Bg.Kind() == kDefault {
			c.St.Bg = bgk
		}
	}
}

// ---------------------------------------------------------------- region

// Reg writes clipped to a rectangle.
type Reg struct {
	s *Screen
	r Rect
}

func (g Reg) put(x, y int, ch rune, sty Style) {
	if x < 0 || y < 0 || x >= g.r.w || y >= g.r.h {
		g.s.Clipped++
		return
	}
	g.s.Put(g.r.x+x, g.r.y+y, ch, sty)
}

func (g Reg) text(x, y int, str string, sty Style) int {
	if str == "" {
		return 0
	}
	if x < 0 || y < 0 || x >= g.r.w || y >= g.r.h {
		g.s.Clipped++
		return 0
	}
	return g.s.Text(g.r.x+x, g.r.y+y, str, sty, g.r.w-x)
}

func (g Reg) textR(end, y int, str string, sty Style) {
	n := ulen(str)
	if n > end {
		return
	}
	g.text(end-n, y, str, sty)
}

func (g Reg) sub(x, y, w, h int) Reg {
	cx := min(x, g.r.w)
	cy := min(y, g.r.h)
	return Reg{g.s, Rect{g.r.x + cx, g.r.y + cy, max(0, min(w, g.r.w-cx)), max(0, min(h, g.r.h-cy))}}
}

func (g Reg) graphAt(x, y, w, h int, src Source, o gopts) {
	if w <= 0 || h <= 0 {
		return
	}
	if x+w > g.r.w || y+h > g.r.h {
		g.s.Clipped++
		return
	}
	gdraw(g.s, g.r.x+x, g.r.y+y, w, h, src, o)
}

func (g Reg) meterAt(x, y, w int, pct opt) { g.meterG(x, y, w, pct, cur.Cpu) }

func (g Reg) meterG(x, y, w int, pct opt, grad Grad) {
	if w <= 0 {
		return
	}
	if x+w > g.r.w || y >= g.r.h {
		g.s.Clipped++
		return
	}
	gmeter(g.s, g.r.x+x, g.r.y+y, w, pct.v, pct.ok, mopts{grad: grad, empty: cur.MeterBg})
}

var bare = false

const bareBelow = 40

func frame(s *Screen, r Rect, col Ink) {
	g := Reg{s, r}
	if r.w < 2 || r.h < 2 {
		return
	}
	if bare {
		for x := 0; x < r.w; x++ {
			g.put(x, 0, 0x2500, st(col))
		}
		return
	}
	b := st(col)
	rd := bopts.Rounded
	c := [4]rune{0x250C, 0x2510, 0x2514, 0x2518}
	if rd {
		c = [4]rune{0x256D, 0x256E, 0x2570, 0x256F}
	}
	g.put(0, 0, c[0], b)
	g.put(r.w-1, 0, c[1], b)
	g.put(0, r.h-1, c[2], b)
	g.put(r.w-1, r.h-1, c[3], b)
	for x := 1; x < r.w-1; x++ {
		g.put(x, 0, 0x2500, b)
		g.put(x, r.h-1, 0x2500, b)
	}
	for y := 1; y < r.h-1; y++ {
		g.put(0, y, 0x2502, b)
		g.put(r.w-1, y, 0x2502, b)
	}
}

func box(s *Screen, r Rect, col Ink, num, title string) Reg {
	g := Reg{s, r}
	if r.w < 4 || r.h < 2 {
		return g.sub(0, 0, 0, 0)
	}
	frame(s, r, col)
	tag(s, r, 2, 0, col, []seg{{num, hiSt()}, {title, titleSt()}}, false)
	if bare {
		return g.sub(0, 1, r.w, r.h-1)
	}
	return g.sub(1, 1, r.w-2, r.h-2)
}

type seg struct {
	t  string
	st Style
}

func tagWidth(segs []seg) int {
	n := 2
	for _, sg := range segs {
		n += ulen(sg.t)
	}
	return n
}

func tag(s *Screen, r Rect, x, y int, col Ink, segs []seg, bottom bool) int {
	w := tagWidth(segs)
	if x < 1 || x+w+1 > r.w || w == 2 {
		return 0
	}
	g := Reg{s, r}
	l, rc := rune(0x2510), rune(0x250C)
	if bottom {
		l, rc = 0x2518, 0x2514
	}
	g.put(x, y, l, st(col))
	cx := x + 1
	for _, sg := range segs {
		cx += g.text(cx, y, sg.t, sg.st)
	}
	g.put(cx, y, rc, st(col))
	return w
}

func tagR(s *Screen, r Rect, end, y int, col Ink, segs []seg, bottom bool) int {
	w := tagWidth(segs)
	if end < w+1 {
		return 0
	}
	return tag(s, r, end-w, y, col, segs, bottom)
}

func borderText(s *Screen, r Rect, x, y int, str string, sty Style) {
	n := ulen(str)
	if x < 1 || x+n+1 > r.w {
		return
	}
	Reg{s, r}.text(x, y, str, sty)
}

// ---------------------------------------------------------------- sources

type skind int

const (
	srcNone skind = iota
	srcHist
	srcZoom
)

// Src is the live ring, or zoom buckets resampled to the graph width.
type Src struct {
	kind skind
	h    *Hist
	z    []float32
}

func (s Src) At(n, i int) (float32, bool) {
	switch s.kind {
	case srcHist:
		return s.h.At(n, i)
	case srcZoom:
		z := s.z
		if len(z) == 0 || n == 0 {
			return 0, false
		}
		lo := i * len(z) / n
		hi := max(lo+1, (i+1)*len(z)/n)
		var m float32
		ok := false
		for _, x := range z[lo:min(hi, len(z))] {
			if x == x {
				if ok {
					m = float32(zmax(float64(x), float64(m)))
				} else {
					m, ok = x, true
				}
			}
		}
		return m, ok
	}
	return 0, false
}

func srcMax(s Source, n int) float64 {
	m := 0.0
	for i := 0; i < n; i++ {
		if x, ok := s.At(n, i); ok {
			m = zmax(m, float64(x))
		}
	}
	return m
}

// MaxSrc is the max over several sources.
type MaxSrc struct{ srcs []Src }

func (m *MaxSrc) At(n, i int) (float32, bool) {
	var out float32
	ok := false
	for _, s := range m.srcs {
		if x, k := s.At(n, i); k {
			if ok {
				out = float32(zmax(float64(x), float64(out)))
			} else {
				out, ok = x, true
			}
		}
	}
	return out, ok
}

func pick(a *App, h *Hist, z []float32) Src {
	if a.zoomed() {
		return Src{kind: srcZoom, z: z}
	}
	return Src{kind: srcHist, h: h}
}

func track(a *App, name string) Src {
	i, ok := a.tracks.find(name)
	if !ok {
		return Src{}
	}
	if a.zoomed() {
		return Src{kind: srcZoom, z: a.tracks.z[i]}
	}
	return Src{kind: srcHist, h: a.tracks.hist[i]}
}

// ---------------------------------------------------------------- formatting

func rateStr(bps float64) string {
	units := [...]string{"B/s", "KiB/s", "MiB/s", "GiB/s"}
	v := bps
	i := 0
	for v >= 1024 && i < len(units)-1 {
		v /= 1024
		i++
	}
	if i == 0 {
		return sys.ZF(v, 0) + " " + units[0]
	}
	if v < 10 {
		return sys.ZF(v, 2) + " " + units[i]
	}
	if v < 100 {
		return sys.ZF(v, 1) + " " + units[i]
	}
	return sys.ZF(v, 0) + " " + units[i]
}

func niceRate(mx float64) float64 {
	unit := 1024.0
	for mx >= unit*512 && unit < 1<<40 {
		unit *= 1024
	}
	return niceTop(zmax(mx, 1024)/unit) * unit
}

func mbps(bps float64) string {
	m := bps * 8 / 1e6
	if m < 10 {
		return sys.ZF(m, 2) + " Mbps"
	}
	if m < 1000 {
		return sys.ZF(m, 1) + " Mbps"
	}
	return sys.ZF(m/1000, 2) + " Gbps"
}

func mib(v float64) string { return human(v*1048576, "") }

func uptimeStr(secs int64) string {
	if secs < 0 {
		return ""
	}
	d := secs / 86400
	h := secs % 86400 / 3600
	m := secs % 3600 / 60
	if d > 0 {
		return fmt.Sprintf("up %dd %02d:%02d", d, h, m)
	}
	return fmt.Sprintf("up %02d:%02d", h, m)
}

func cname(i int) string  { return "c." + strconv.Itoa(i) }
func tcname(i int) string { return "t.c." + strconv.Itoa(i) }

// ---------------------------------------------------------------- frame

func btopDraw(a *App) {
	s := &a.scr
	// a page taller than the window only where drawPaged says so
	a.vmax, a.vpage = 0, 0
	if lm, ok := a.loadingMsg(); ok {
		drawLoading(a, lm)
		return
	}
	pw := a.power(a.dir)
	hasPower := false
	for _, name := range a.dir.names {
		if strings.HasPrefix(name, "p.") || (len(name) > 3 && isDigit(name[1]) && strings.HasSuffix(name, ".pw")) {
			hasPower = true
		}
	}
	o := a.boxOpts(hasPower)
	p := planWith(s.W, s.H, o)
	a.pv.wantProcs, a.pv.wantSensors = false, false
	bare = s.W < bareBelow && p.kind == kNarrow
	if p.kind == kTicker {
		drawTicker(a)
		return
	}
	if p.kind == kNarrow {
		if tp, ok := tallPlan(s.W, p.footerY, o); ok {
			drawPaged(a, tp, p.footerY, &pw)
			return
		}
	}
	a.vscroll = 0
	drawBoxes(a, p, &pw)
	a.footer(p.footerY, s.W)
	paintTheme(s)
}

func drawBoxes(a *App, p bplan, pw *Power) {
	cpuBox(a, p.cpu, p.kind == kNarrow || (p.kind == kStrip && p.cpu.w < 90))
	if p.mem.h > 0 {
		memBox(a, p.mem)
	}
	if p.disks.h > 0 {
		diskBox(a, p.disks)
	}
	if p.net.h > 0 {
		netBox(a, p.net)
	}
	if p.pwr.h > 0 {
		powerBox(a, p.pwr, pw)
	}
	if p.procs.h > 0 {
		procBox(a, p.procs)
	}
	if p.sensors.h > 0 {
		sensorsBox(a, p.sensors)
	}
}

// tallH: heights a stacked box needs to be readable (cpu mem disks net gpu
// power procs sensors). A narrow window that cannot give every present box
// this much gets a page this tall that scrolls.
var tallH = [8]int{14, 8, 7, 8, 9, 9, 14, 9}

// tallPlan is the narrow plan as a page taller than avail rows (false when
// the boxes fit).
func tallPlan(w, avail int, o boxOptsT) (bplan, bool) {
	panels := (o.procs || o.sensors) && !o.hasGpu && !o.flip
	present := [8]bool{true, true, true, true, o.hasGpu, o.hasPower, panels && o.procs, panels && o.sensors}
	total := 0
	for i, on := range present {
		if on {
			total += tallH[i]
		}
	}
	if total <= avail {
		return bplan{}, false
	}
	var rects [8]Rect
	y := 0
	for i := 0; i < 8; i++ {
		hh := 0
		if present[i] {
			hh = tallH[i]
			rects[i] = Rect{y: y, w: w, h: hh}
		} else {
			rects[i] = Rect{y: y}
		}
		y += hh
	}
	return bplan{kind: kNarrow, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], gpu: rects[4], pwr: rects[5], procs: rects[6], sensors: rects[7], footerY: total}, true
}

// drawPaged draws the tall page off screen, then shows its rows from
// a.vscroll.
func drawPaged(a *App, tp bplan, avail int, pw *Power) {
	w := a.scr.W
	total := tp.footerY
	a.vscr.resizeGrid(w, total)
	a.vmax = total - avail
	a.vpage = avail
	a.vscroll = min(a.vscroll, a.vmax)
	a.vscr.Clear()
	a.vscr.Clipped = 0
	a.scr, a.vscr = a.vscr, a.scr
	a.hits.dy = a.vscroll
	a.hits.clipH = avail
	drawBoxes(a, tp, pw)
	paintTheme(&a.scr)
	a.scr, a.vscr = a.vscr, a.scr
	a.hits.dy = 0
	a.hits.clipH = -1
	s := &a.scr
	s.Clipped += a.vscr.Clipped
	copy(s.Back[:avail*w], a.vscr.Back[a.vscroll*w:a.vscroll*w+avail*w])
	a.footer(avail, w)
	paintTheme(s)
}

func drawLoading(a *App, msg string) {
	s := &a.scr
	p := bplanFor(s.W, s.H, false, false)
	bare = s.W < bareBelow && p.kind == kNarrow
	if p.kind == kTicker {
		s.Text(0, 0, a.hostName(), titleSt(), s.W)
		if s.H > 1 {
			s.Text(0, 1, msg, plain, s.W)
		}
		paintTheme(s)
		return
	}
	boxes := []struct {
		r   Rect
		col Ink
		t   string
	}{{p.cpu, cur.CpuBox, "cpu"}, {p.mem, cur.MemBox, "mem"}, {p.disks, cur.MemBox, "disks"}, {p.net, cur.NetBox, "net"}}
	for _, b := range boxes {
		if b.r.h == 0 {
			continue
		}
		in := box(s, b.r, b.col, "", b.t)
		if in.r.w == 0 || in.r.h == 0 {
			continue
		}
		m := ucut(msg, in.r.w)
		in.text(max(0, in.r.w-ulen(m))/2, in.r.h/2, m, plain)
	}
	tag(s, p.cpu, 8, 0, cur.CpuBox, []seg{{a.hostName(), titleSt()}}, false)
	a.footer(p.footerY, s.W)
	paintTheme(s)
}

func drawTicker(a *App) {
	s := &a.scr
	g := Reg{s, Rect{w: s.W, h: s.H}}
	dv := a.derive(a.dir)
	{
		cl := a.cachedLabel()
		x := g.text(0, 0, a.hostName(), titleSt())
		if cl != "" {
			x += g.text(x, 0, cl, gtext())
		}
		pw := a.power(a.dir)
		pws := ""
		if pw.total.ok {
			pws = "↯" + wattsStr(pw.total.v) + " "
		}
		rx, tx := "-", "-"
		if dv.rx.ok {
			rx = mbps(dv.rx.v)
		}
		if dv.tx.ok {
			tx = mbps(dv.tx.v)
		}
		right := pws + "▼" + rx + " ▲" + tx
		if len(right) > 64 {
			right = ""
		}
		if x+2+ulen(right) <= s.W {
			g.textR(s.W, 0, right, plain)
		}
	}
	y := 1
	if y < s.H {
		cpuLine(a, g.sub(0, y, s.W, 1))
		y++
	}
	gr := gpuRows(a)
	if y < s.H && dv.ram.ok {
		tot := a.dir.get("mem.total").or(0)
		right := mib(tot*dv.ram.v/100) + "/" + mib(tot)
		meterLine(g.sub(0, y, s.W, 1), "RAM", dv.ram, Src{}, 100, right)
		y++
	}
	for _, r := range gr {
		if y >= s.H {
			break
		}
		gpuLine(a, g.sub(0, y, s.W, 1), r)
		y++
	}
	if y < s.H && a.status != "" {
		g.text(0, y, a.status, warnSt())
	}
	paintTheme(s)
}

func meterLine(g Reg, label string, pct opt, hist Src, top float64, right string) {
	w := g.r.w
	g.text(0, 0, label, bold)
	lw := ulen(label) + 1
	rw := ulen(right)
	room := max(0, w-(lw+5+1+rw))
	spark := 0
	if hist.kind != srcNone && room >= 20 {
		spark = room / 3
	}
	mw := room
	if spark > 0 {
		mw = max(0, room-(spark+1))
	}
	if mw > 0 {
		g.meterG(lw, 0, mw, pct, cur.Used)
	}
	ps := "n/a"
	if pct.ok {
		ps = sys.ZF(pct.v, 0) + "%"
	}
	g.textR(lw+mw+5, 0, ps, pctStyle(pct))
	if spark > 0 {
		g.graphAt(lw+mw+6, 0, spark, 1, hist, gopts{top: top, color: byValue, grad: cur.Used, baseline: inkp(cur.InactiveFg)})
	}
	g.textR(w, 0, right, plain)
}

// ---------------------------------------------------------------- power

func powerBox(a *App, r Rect, pw *Power) {
	s := &a.scr
	in := box(s, r, pwrBoxInk(), "", "power")
	if in.r.w < 12 || in.r.h < 1 {
		return
	}
	d := a.dir
	x := in.text(0, 0, "↯ ", warnSt())
	if pw.total.ok {
		x += in.text(x, 0, wattsStr(pw.total.v), bold)
		x += in.text(x, 0, " total · "+pw.label, plain)
	} else {
		x += in.text(x, 0, "total n/a", plain)
	}
	if b := d.get("batt"); b.ok {
		ac := ""
		if d.get("ac").or(0) > 0 {
			ac = " AC"
		}
		e := "batt " + sys.ZF(b.v, 0) + "%" + ac
		if x+2+ulen(e) <= in.r.w {
			in.textR(in.r.w, 0, e, plain)
		}
	}
	price := a.info.num("price_per_kwh")
	hasCost := price.ok && (a.zoomed() || pw.total.ok)
	hasNote := pw.note != ""
	tail := 0
	if hasCost {
		tail++
	}
	if hasNote {
		tail++
	}
	partsRows := min(len(pw.parts), max(0, in.r.h-(1+tail)))
	gh := max(0, in.r.h-(1+partsRows+tail))
	y := 1
	if gh > 0 {
		src := pick(a, &a.hWatts, a.z.watts[:a.z.n])
		limits := 0.0
		for _, pt := range pw.parts {
			limits += pt.limit.or(0)
		}
		top := niceTop(zmax(zmax(srcMax(src, 2*in.r.w), limits), 1))
		o := gopt()
		o.top, o.grad = top, cur.Cpu
		in.graphAt(0, y, in.r.w, gh, src, o)
		if in.r.w > 10 {
			in.text(0, y, wattsStr(top), plain)
		}
		y += gh
	}
	ref := pw.total.or(1)
	lw := 4
	for _, pt := range pw.parts {
		ref = zmax(ref, pt.w.or(0))
		lw = max(lw, len(pt.label))
	}
	for _, pt := range pw.parts[:partsRows] {
		g := in.sub(0, y, in.r.w, 1)
		y++
		g.text(0, 0, pt.label, bold)
		if !pt.w.ok {
			g.textR(g.r.w, 0, "n/a", plain)
			continue
		}
		w := pt.w.v
		var share string
		if pt.limit.ok {
			share = wattsStr(w) + " of " + sys.ZF(pt.limit.v, 0) + "W"
		} else if pw.total.ok {
			share = wattsStr(w) + " " + fmt3(100*w/ref)
		} else {
			share = wattsStr(w)
		}
		rw := ulen(share)
		if g.r.w > lw+1+rw+2 {
			g.meterAt(lw+1, 0, g.r.w-lw-1-rw-1, some(100*w/pt.limit.or(ref)))
		}
		g.textR(g.r.w, 0, share, plain)
	}
	if hasCost && y < in.r.h {
		cur_ := a.info.getOr("currency", "$")
		var line string
		if a.zoomed() {
			line = fmt.Sprintf("%s window: %s kWh = %s%s (%s%s/kWh)", modeName[a.mode], sys.ZF(a.z.kwh, 2), cur_, sys.ZF(a.z.kwh*price.v, 2), cur_, sys.ZF(price.v, 2))
			if len(line) > 128 {
				line = ""
			}
		} else {
			line = costLine(a, *pw, price.v, cur_)
		}
		in.text(0, y, line, plain)
		y++
	}
	if hasNote && y < in.r.h {
		in.text(0, y, pw.note, plain)
	}
}

func coreSummary(a *App, nc int) string {
	if nc == 0 {
		return ""
	}
	d := a.dir
	top, topv, hot := 0, -1.0, 0
	for i := 0; i < nc; i++ {
		v := d.get(cname(i)).or(0)
		if v > topv {
			topv = v
			top = i
		}
		if v >= 90 {
			hot++
		}
	}
	ep := ""
	if e := d.get("cpu.e"); e.ok {
		if pp := d.get("cpu.p"); pp.ok {
			ep = "E " + sys.ZF(e.v, 0) + "% P " + sys.ZF(pp.v, 0) + "% · "
		}
	}
	hots := ""
	if hot > 0 {
		hots = fmt.Sprintf(" · %d of %d ≥90%%", hot, nc)
	}
	return fmt.Sprintf("%smax c%d %s%%%s", ep, top, sys.ZF(topv, 0), hots)
}

func countCores(a *App) int {
	n := 0
	for n < 512 {
		if !a.dir.has(cname(n)) {
			break
		}
		n++
	}
	return n
}

func cpuWatts(a *App) opt {
	d := a.dir
	if v := d.get("p.pkg"); v.ok {
		return v
	}
	if v := d.get("p.apu.cpu"); v.ok {
		return v
	}
	if d.get("p.sys").ok || d.get("p.gpu").ok {
		return d.get("p.cpu")
	}
	return none
}

type GpuRow struct {
	label                          string
	prefix                         string
	util, used, total, temp, watts opt
	gi                             int
	kind                           GpuKind
}

func gpuRows(a *App) []GpuRow {
	gd := a.gpus()
	d := a.dir
	var out []GpuRow
	for gi, g := range gd {
		pre := g.prefix
		row := GpuRow{label: "GPU", gi: gi, kind: g.kind, prefix: pre}
		if len(gd) > 1 {
			row.label = "GPU" + strconv.Itoa(gi)
		}
		row.util = d.get(pre + ".u")
		switch g.kind {
		case gpuNvidia:
			row.used = d.get(pre + ".mem")
			row.total = d.get(pre + ".memt")
			row.temp = d.get(pre + ".t")
			row.watts = d.get(pre + ".pw")
		case gpuAmd:
			row.used = d.get(pre + ".vram")
			row.total = d.get(pre + ".vramt")
			row.temp = d.get("t.agpu")
			if !row.temp.ok {
				row.temp = d.get(pre + ".t")
			}
			row.watts = d.get("p.apu.gfx")
			if !row.watts.ok {
				row.watts = d.get(pre + ".pw")
			}
		default:
			row.used = d.get(pre + ".mem")
			row.total = d.get(pre + ".memt")
			row.temp = d.get(pre + ".t")
			row.watts = d.get("p.gpu")
		}
		out = append(out, row)
	}
	return out
}

func cpuBox(a *App, r Rect, narrow bool) {
	s := &a.scr
	d := a.dir
	col := cur.CpuBox
	in := box(s, r, col, "", "cpu")
	if in.r.w == 0 || in.r.h == 0 {
		return
	}
	{
		hx := 9
		cl := a.cachedLabel()
		host := a.hostName()
		hostW := tagWidth([]seg{{host, plain}, {cl, plain}})
		x := hx + min(hostW, 6)
		var zl string
		if a.zoomed() {
			zl = "zoom " + modeName[a.mode]
		} else {
			zl = strconv.Itoa(int(a.intervalS)) + "s"
		}
		end := r.w - 1
		end = max(0, end-tagR(s, r, end, 0, col, []seg{{zl, titleSt()}}, false))
		if bopts.Battery {
			if b := d.get("batt"); b.ok {
				charging := d.get("ac").or(0) > 0
				sym := "▼"
				if b.v >= 99.5 && charging {
					sym = "■"
				} else if charging {
					sym = "▲"
				}
				bt := "BAT" + sym + " " + sys.ZF(b.v, 0) + "% "
				mw := 10
				full := tagWidth([]seg{{bt, plain}}) + mw
				short := tagWidth([]seg{{bt[:len(bt)-1], plain}})
				if end > x+full+1 {
					bx := end - full
					tag(s, r, bx, 0, col, []seg{{bt, titleSt()}}, false)
					g := Reg{s, r}
					mx := bx + 1 + ulen(bt)
					g.put(mx+mw, 0, 0x250C, st(col))
					gmeter(s, r.x+mx, r.y, mw, b.v, true, mopts{grad: cur.Cpu, empty: cur.MeterBg, reverse: true})
					end = bx
				} else if end > x+short+1 {
					end = max(0, end-tagR(s, r, end, 0, col, []seg{{bt[:len(bt)-1], titleSt()}}, false))
				} else {
					tiny := sym + sys.ZF(b.v, 0) + "%"
					if end > x+ulen(tiny)+3 {
						end = max(0, end-tagR(s, r, end, 0, col, []seg{{tiny, titleSt()}}, false))
					}
				}
			}
		}
		if w := a.power(a.dir).total; w.ok {
			t := "↯" + wattsStr(w.v)
			if end > hx+hostW+ulen(t)+3 {
				end = max(0, end-tagR(s, r, end, 0, col, []seg{{t, warnSt()}}, false))
			}
		}
		{
			room := max(0, end-(hx+1))
			x = hx
			if hostW <= room {
				x += tag(s, r, hx, 0, col, []seg{{host, titleSt()}, {cl, gtext()}}, false)
			} else if room >= 5 {
				x += tag(s, r, hx, 0, col, []seg{{ucut(host, room-2), titleSt()}}, false)
			}
		}
		clock := clockStr(a.clockT())
		cw := ulen(clock) + 2
		cx := max(0, r.w-cw) / 2
		if cx > x+1 && cx+cw+1 < end {
			tag(s, r, cx, 0, col, []seg{{clock, titleSt()}}, false)
		}
	}
	if a.zoomed() {
		zl := sys.FmtLocal(a.z.start)[5:] + " → " + sys.FmtLocal(a.z.end)[5:] + " (" + a.z.tier + ")"
		if len(zl) > 80 {
			zl = ""
		}
		if !bare {
			tag(s, r, 2, r.h-1, col, []seg{{zl, warnSt()}}, true)
		}
	}
	nc := countCores(a)
	gr := gpuRows(a)
	ng := len(gr)
	hasLoad := d.has("load1")
	b2i := func(b bool) int {
		if b {
			return 1
		}
		return 0
	}
	if narrow {
		w := in.r.w
		numRows := coreNumberRows(a, nc, w)
		nd := 0
		for _, g := range gr {
			if hasDetail(a, g) {
				nd++
			}
		}
		ndet := 0
		if nd > 0 && in.r.h >= 1+numRows+ng+nd+b2i(hasLoad)+4 {
			ndet = 1
		}
		lines := 1 + numRows + ng + ndet*nd + b2i(hasLoad)
		summaryOn := nc > 0 && in.r.h >= lines+4
		if summaryOn {
			lines++
		}
		gh := 1
		if in.r.h > lines+1 {
			gh = in.r.h - lines
		}
		cpuGraph(a, in.sub(0, 0, w, gh), ng)
		y := gh
		if y < in.r.h {
			cpuLine(a, in.sub(0, y, w, 1))
			y++
		}
		if y < in.r.h {
			y += coreNumbers(a, in.sub(0, y, w, in.r.h-y), nc)
		}
		if summaryOn && y < in.r.h {
			in.text(0, y, coreSummary(a, nc), gtext())
			y++
		}
		for _, g := range gr {
			if y >= in.r.h {
				break
			}
			gpuLine(a, in.sub(0, y, w, 1), g)
			y++
			if ndet == 1 && y < in.r.h && gpuDetail(a, in.sub(0, y, w, 1), g) {
				y++
			}
		}
		if hasLoad && y < in.r.h {
			loadLine(a, in.sub(0, y, w, 1), false)
		}
		return
	}
	lw := max(3, ulen("C"+strconv.Itoa(max(0, nc-1))))
	baseRows := 1 + ng + b2i(hasLoad)
	ndetRows := 0
	for _, g := range gr {
		if hasDetail(a, g) {
			ndetRows++
		}
	}
	det := 0
	if ndetRows > 0 && in.r.h >= 2+baseRows+ndetRows+(nc+1)/2 {
		det = 1
	}
	fixedRows := baseRows + det*ndetRows
	availRows := max(0, in.r.h-(2+fixedRows))
	cols := 1
	if nc >= 4 {
		cols = 2
	}
	for availRows > 0 && cols*availRows < nc {
		cols++
	}
	coreRows := 0
	if nc > 0 {
		coreRows = min(availRows, (nc+cols-1)/cols)
	}
	tempOn := bopts.Coretemp && d.has("t.c.0")
	maxPanel := in.r.w * 48 / 100
	tempW := 0
	gw := 16
	if tempOn {
		tempW = 1 + 5 + 6
		gw = 10
	}
	ew, panelW := 0, 0
	for {
		ew = lw + 1 + gw + 5 + tempW
		panelW = cols*ew + (cols - 1) + 2
		if panelW <= maxPanel || gw == 0 {
			break
		}
		gw--
	}
	panelW = min(maxPanel, max(panelW, 44))
	ew = (panelW - 2 - (cols - 1)) / cols
	gw = max(0, ew-(lw+1+5+tempW))
	panelH := min(in.r.h, 2+coreRows+fixedRows)
	graphW := in.r.w - panelW
	cpuGraph(a, in.sub(0, 0, graphW, in.r.h), ng)
	pr := Rect{x: in.r.x + graphW, y: in.r.y + (in.r.h-panelH)/2, w: panelW, h: panelH}
	frame(s, pr, cur.DivLine)
	pin := Reg{s, pr}.sub(1, 1, max(0, pr.w-2), max(0, pr.h-2))
	{
		model := a.cpuModel()
		freq := ""
		if bopts.CpuFreq {
			if m := d.get("cpu.mhz"); m.ok {
				if m.v >= 1000 {
					freq = sys.ZF(m.v/1000, 1) + " GHz"
				} else {
					freq = sys.ZF(m.v, 0) + " MHz"
				}
				if len(freq) > 24 {
					freq = ""
				}
			}
		}
		fw := 0
		if freq != "" {
			fw = ulen(freq) + 3
		}
		tag(s, pr, 2, 0, cur.DivLine, []seg{{ucut(model, max(0, pr.w-(fw+6))), titleSt()}}, false)
		if freq != "" {
			tagR(s, pr, pr.w-1, 0, cur.DivLine, []seg{{freq, titleSt()}}, false)
		}
		if sum := coreSummary(a, nc); sum != "" && pr.h > 2 {
			tag(s, pr, 2, pr.h-1, cur.DivLine, []seg{{sum, gtext()}}, true)
		}
	}
	if pin.r.w == 0 || pin.r.h == 0 {
		return
	}
	y := 0
	cpuLine(a, pin.sub(0, y, pin.r.w, 1))
	y++
	if coreRows > 0 {
		for i := 0; i < nc; i++ {
			c := i / coreRows
			row := i % coreRows
			if c >= cols || y+row >= pin.r.h {
				continue
			}
			x0 := c * (ew + 1)
			if c > 0 {
				pin.put(x0-1, y+row, 0x2502, divSt())
			}
			coreEntry(a, pin.sub(x0, y+row, ew, 1), i, lw, gw, tempOn)
		}
		y += coreRows
	}
	if hasLoad && y < pin.r.h {
		loadLine(a, pin.sub(0, y, pin.r.w, 1), true)
		y++
	}
	for _, g := range gr {
		if y >= pin.r.h {
			break
		}
		gpuLine(a, pin.sub(0, y, pin.r.w, 1), g)
		y++
		if det == 1 && y < pin.r.h && gpuDetail(a, pin.sub(0, y, pin.r.w, 1), g) {
			y++
		}
	}
}

func hasDetail(a *App, row GpuRow) bool {
	d := a.dir
	pre := row.prefix
	switch row.kind {
	case gpuNvidia:
		return d.has(pre+".sm") || d.has(pre+".pl")
	case gpuAmd:
		return d.has(pre+".gttt") || d.has(pre+".pl")
	}
	return d.has(pre + ".pl")
}

func gpuDetail(a *App, g Reg, row GpuRow) bool {
	d := a.dir
	pre := row.prefix
	var parts []string
	warn := false
	if row.kind == gpuNvidia {
		if clk := d.get(pre + ".sm"); clk.ok {
			thr := uint32(0)
			if v := d.get(pre + ".thr"); v.ok {
				thr = uint32(sys.ClampInt(v.v, math.MaxUint32))
			}
			why := ""
			if thr&0x20 != 0 || thr&0x40 != 0 {
				why = " · thermal throttle"
			} else if thr&0x4 != 0 {
				why = " · power cap"
			}
			if why != "" {
				warn = true
			}
			t := sys.ZF(clk.v, 0) + " MHz" + why
			if len(t) > 48 {
				t = ""
			}
			parts = append(parts, t)
		}
	}
	if row.watts.ok {
		if l := d.get(pre + ".pl"); l.ok && l.v > 0 {
			w := row.watts.v
			t := wattsStr(w) + " of " + sys.ZF(l.v, 0) + "W (" + sys.ZF(100*w/l.v, 0) + "%)"
			if len(t) > 40 {
				t = ""
			}
			parts = append(parts, t)
		}
	}
	if row.kind == gpuAmd {
		if u := d.get(pre + ".gtt"); u.ok {
			if t := d.get(pre + ".gttt"); t.ok && t.v > 0 {
				parts = append(parts, "shared "+mib(u.v)+"/"+mib(t.v))
			}
		}
	}
	if len(parts) == 0 {
		return false
	}
	x := 4
	for i, t := range parts {
		sep := 0
		if i > 0 {
			sep = 3
		}
		if x+sep+ulen(t) > g.r.w {
			break
		}
		if i > 0 {
			x += g.text(x, 0, " · ", gtext())
		}
		sty := gtext()
		if warn && i == 0 {
			sty = warnSt()
		}
		x += g.text(x, 0, t, sty)
	}
	return true
}

func cpuGraph(a *App, g Reg, ng int) {
	w, h := g.r.w, g.r.h
	if w == 0 || h == 0 {
		return
	}
	cpuSrc := pick(a, &a.hCpu, a.z.cpu[:a.z.n])
	grad := cur.Cpu
	defer func() {
		if !bopts.Uptime {
			return
		}
		boot := a.info.num("boot")
		if !boot.ok {
			return
		}
		u := " " + uptimeStr(satSub(a.clockT(), sys.SatI64(boot.v)))
		if len(u) > 40 {
			u = ""
		}
		if h >= 3 && w > ulen(u)+2 {
			g.text(0, h-1, u, gtext())
		}
	}()
	o := gopt()
	o.grad = grad
	if bopts.SingleGraph || h < 4 {
		g.graphAt(0, 0, w, h, cpuSrc, o)
		return
	}
	var ms MaxSrc
	nGpu := min(ng, len(a.gpus()))
	for gi := 0; gi < nGpu; gi++ {
		if len(ms.srcs) == 8 {
			continue
		}
		ms.srcs = append(ms.srcs, pick(a, &a.hGpu[gi], a.z.gpu[gi][:a.z.n]))
	}
	lower := o
	lower.dir = dirUp
	if bopts.InvertLower {
		lower.dir = dirDown
	}
	if len(ms.srcs) > 0 {
		up := (h - 1) / 2
		dn := h - 1 - up
		g.graphAt(0, 0, w, up, cpuSrc, o)
		for x := 0; x < w; x++ {
			g.put(x, up, 0x2500, divSt())
		}
		lbl := "total ▲▼ gpu-totals"
		lx := max(0, w-ulen(lbl)) / 2
		if w > ulen(lbl)+2 {
			g.text(lx, up, lbl, gtext())
		}
		g.graphAt(0, up+1, w, dn, &ms, lower)
		return
	}
	up := (h + 1) / 2
	g.graphAt(0, 0, w, up, cpuSrc, o)
	g.graphAt(0, up, w, h-up, cpuSrc, lower)
}

func cpuLine(a *App, g Reg) {
	d := a.dir
	w := g.r.w
	cpu := d.get("cpu")
	temp := d.get("t.cpu")
	ttxt := ""
	if temp.ok {
		ttxt = sys.ZF(temp.v, 0) + "°C"
		if len(ttxt) > 16 {
			ttxt = ""
		}
	}
	watts := ""
	if x := cpuWatts(a); x.ok {
		watts = wattsStr(x.v)
	}
	right := 5
	if ttxt != "" {
		right += 1 + ulen(ttxt)
	}
	if watts != "" {
		right += 1 + ulen(watts)
	}
	spark := 0
	if temp.ok && w >= 4+right+16 {
		spark = 5
	}
	sp := 0
	if spark > 0 {
		sp = spark + 1
	}
	mw := max(0, w-(4+right+sp))
	g.text(0, 0, "CPU", bold)
	if mw > 0 {
		g.meterAt(4, 0, mw, cpu)
	}
	x := 4 + mw
	cs := ""
	if cpu.ok {
		cs = sys.ZF(cpu.v, 0) + "%"
		if len(cs) > 8 {
			cs = ""
		}
	}
	g.textR(x+5, 0, cs, pctStyle(cpu))
	x += 5
	if spark > 0 {
		g.graphAt(x+1, 0, spark, 1, track(a, "t.cpu"), gopts{top: 100, grad: cur.Temp, color: byValue, baseline: inkp(cur.InactiveFg)})
		x += spark + 1
	}
	if ttxt != "" {
		x++
		x += g.text(x, 0, ttxt, tempStyle(temp.v))
	}
	if watts != "" && x+1+ulen(watts) <= w {
		g.text(x+1, 0, watts, plain)
	}
}

func coreEntry(a *App, g Reg, i, lw, gw int, tempOn bool) {
	g.text(0, 0, "C"+strconv.Itoa(i), bold)
	x := lw + 1
	name := cname(i)
	if gw > 0 {
		g.graphAt(x, 0, gw, 1, track(a, name), gopts{top: 100, grad: cur.Cpu, color: byValue, baseline: inkp(cur.InactiveFg)})
		x += gw
	}
	v := a.dir.get(name)
	ps := ""
	if v.ok {
		ps = sys.ZF(v.v, 0) + "%"
		if len(ps) > 8 {
			ps = ""
		}
	}
	g.textR(x+5, 0, ps, pctStyle(v))
	x += 5
	if tempOn {
		tname := tcname(i)
		if x+6 <= g.r.w {
			g.graphAt(x+1, 0, 5, 1, track(a, tname), gopts{top: 100, grad: cur.Temp, color: byValue, baseline: inkp(cur.InactiveFg)})
		}
		x += 6
		if t := a.dir.get(tname); t.ok {
			ts := sys.ZF(t.v, 0) + "°C"
			if len(ts) > 16 {
				ts = ""
			}
			g.textR(min(g.r.w, x+6), 0, ts, tempStyle(t.v))
		}
	}
}

func coresBreak(a *App, nc int) int {
	if e := a.info.num("cores.e"); e.ok {
		return sys.ClampInt(e.v, nc)
	}
	return -1
}

func coreNumberRows(a *App, nc, w int) int {
	rows, x := 1, 0
	brk := coresBreak(a, nc)
	for i := 0; i < nc; i++ {
		v := a.dir.get(cname(i)).or(0)
		l := 1
		if v >= 99.5 {
			l = 3
		} else if v >= 9.5 {
			l = 2
		}
		need := l
		if x > 0 {
			need++
		}
		if brk >= 0 && brk == i && i > 0 {
			need += 2
		}
		if x > 0 && x+need > w {
			rows++
			x = 0
		}
		x += need
	}
	if nc == 0 {
		return 0
	}
	return rows
}

func coreNumbers(a *App, g Reg, nc int) int {
	if nc == 0 {
		return 0
	}
	x, y := 0, 0
	brk := coresBreak(a, nc)
	for i := 0; i < nc; i++ {
		v := a.dir.get(cname(i))
		t := sys.ZF(zclamp(v.or(0), 0, 100), 0)
		sep := brk >= 0 && brk == i && i > 0
		need := len(t)
		if x > 0 {
			need++
		}
		if sep {
			need += 2
		}
		if x > 0 && x+need > g.r.w {
			y++
			x = 0
		}
		if y >= g.r.h {
			return y
		}
		if x > 0 {
			x++
		}
		if sep {
			g.put(x, y, 0x2502, plain)
			x += 2
		}
		x += g.text(x, y, t, pctStyle(v))
	}
	return y + 1
}

func gpuLine(a *App, g Reg, row GpuRow) {
	w := g.r.w
	mem := ""
	if row.used.ok && row.total.ok {
		mem = mib(row.used.v) + "/" + mib(row.total.v)
	}
	temp := ""
	if row.temp.ok {
		temp = sys.ZF(row.temp.v, 0) + "°C"
		if len(temp) > 16 {
			temp = ""
		}
	}
	watts := ""
	if row.watts.ok {
		watts = wattsStr(row.watts.v)
	}
	lw := max(4, ulen(row.label)+1)
	lens := [5]int{6, ulen(mem), 6, ulen(temp), ulen(watts)}
	if mem == "" {
		lens[1] = 0
	}
	if !row.temp.ok {
		lens[2] = 0
	}
	right := 5
	for _, l := range lens {
		if l > 0 {
			right += 1 + l
		}
	}
	k := len(lens)
	for k > 0 && lw+8+right > w {
		k--
		if lens[k] > 0 {
			right -= 1 + lens[k]
		}
		lens[k] = 0
	}
	mw := max(0, w-(lw+right))
	g.text(0, 0, row.label, bold)
	if mw > 0 {
		g.meterAt(lw, 0, mw, row.util)
	}
	x := lw + mw
	us := ""
	if row.util.ok {
		us = sys.ZF(row.util.v, 0) + "%"
		if len(us) > 8 {
			us = ""
		}
	}
	g.textR(x+5, 0, us, pctStyle(row.util))
	x += 5
	if lens[0] > 0 {
		g.graphAt(x+1, 0, 5, 1, pick(a, &a.hGpu[row.gi], a.z.gpu[row.gi][:a.z.n]), gopts{top: 100, grad: cur.Cpu, color: byValue, baseline: inkp(cur.InactiveFg)})
		x += 6
	}
	if lens[1] > 0 {
		x++
		x += g.text(x, 0, mem, plain)
	}
	if lens[2] > 0 {
		g.graphAt(x+1, 0, 5, 1, track(a, row.prefix+".t"), gopts{top: 100, grad: cur.Temp, color: byValue, baseline: inkp(cur.InactiveFg)})
		x += 6
	}
	if lens[3] > 0 {
		x++
		x += g.text(x, 0, temp, tempStyle(row.temp.v))
	}
	if lens[4] > 0 {
		x++
		x += g.text(x, 0, watts, plain)
	}
}

func loadLine(a *App, g Reg, right bool) {
	d := a.dir
	l1 := d.get("load1")
	if !l1.ok {
		return
	}
	var t string
	if l5 := d.get("load5"); l5.ok {
		t = sys.ZF(l1.v, 2) + " " + sys.ZF(l5.v, 2) + " " + sys.ZF(d.get("load15").or(0), 2)
	} else {
		t = sys.ZF(l1.v, 2)
	}
	if len(t) > 64 {
		t = ""
	}
	nc := a.info.num("cores").or(1)
	x0 := 0
	if right {
		x0 = max(0, g.r.w-(10+ulen(t)))
	}
	x := x0 + g.text(x0, 0, "Load avg: ", plain)
	g.text(x, 0, t, pctStyle(some(100*l1.v/zmax(nc, 1))))
}

// ---------------------------------------------------------------- memory

func memInks() [4]Ink {
	u, c := cur.Used.E, cur.Cached.E
	comp := InkRGB(uint8((uint16(u.R8())+uint16(c.R8()))/2), uint8((uint16(u.G8())+uint16(c.G8()))/2), uint8((uint16(u.B8())+uint16(c.B8()))/2))
	return [4]Ink{u, cur.Available.E, comp, cur.Cached.M}
}

var memNamesMac = [4]string{"app", "wired", "comp", "cache"}
var memNamesLinux = [4]string{"used", "kernel", "zram", "cache"}

func memBox(a *App, r Rect) {
	s := &a.scr
	d := a.dir
	in := box(s, r, cur.MemBox, "", "mem")
	if in.r.w < 8 || in.r.h == 0 {
		return
	}
	if pm := d.get("psi.mem"); pm.ok && pm.v >= 1 {
		t := " memory pressure " + sys.ZF(pm.v, 0) + "% stalled · io " + sys.ZF(d.get("psi.io").or(0), 0) + "% "
		if len(t) > 64 {
			t = ""
		}
		if !bare {
			borderText(s, r, 2, r.h-1, t, warnSt())
		}
	}
	total := d.get("mem.total")
	if !total.ok {
		in.text(0, 0, "no memory data", plain)
		return
	}
	if a.memSplit {
		memSplit(a, in, total.v)
		return
	}
	inks := memInks()
	compName := ""
	if d.has("mem.comp") {
		compName = "mem.comp"
	} else if d.has("zram.mem") {
		compName = "zram.mem"
	}
	v := [4]float64{d.get("mem.app").or(0), d.get("mem.wired").or(0), 0, 0}
	if compName != "" {
		v[2] = d.get(compName).or(0)
	}
	free := d.get("mem.free").or(0)
	rest := zmax(0, total.v-v[0]-v[1]-v[2]-free)
	v[3] = zmin(d.get("mem.cache").or(rest), rest)
	used := v[0] + v[1] + v[2]
	pct := 100 * used / zmax(total.v, 1)
	full := mib(used) + "/" + mib(total.v)
	right := mib(used)
	if in.r.w >= 4+6+5+ulen(full)+1 {
		right = full
	}
	in.text(0, 0, "RAM", bold)
	bw := max(0, in.r.w-(4+5+ulen(right)+1))
	if bw > 0 {
		acc := 0.0
		drawn := 0
		for k := 0; k < 4; k++ {
			if k == 2 && compName == "" {
				continue
			}
			acc += v[k]
			upto := roundU(zclamp(acc/total.v, 0, 1) * float64(bw))
			for ; drawn < upto; drawn++ {
				in.put(4+drawn, 0, 0x25A0, Style{Fg: inks[k]})
			}
		}
		for ; drawn < bw; drawn++ {
			in.put(4+drawn, 0, 0x25A0, Style{Fg: cur.MeterBg})
		}
	}
	ps := sys.ZF(pct, 0) + "%"
	if len(ps) > 8 {
		ps = ""
	}
	in.textR(4+bw+5, 0, ps, pctStyle(some(pct)))
	in.textR(in.r.w, 0, right, plain)
	if in.r.h < 2 {
		return
	}
	x, ly := 0, 1
	names := &memNamesMac
	if a.info.getOr("os", "") == "linux" {
		names = &memNamesLinux
	}
	avail := d.get("mem.avail")
	linux := names == &memNamesLinux
	for k := 0; k < 6; k++ {
		if k == 2 && compName == "" {
			continue
		}
		if k == 5 && (!linux || !avail.ok) {
			continue
		}
		var t string
		switch {
		case k < 4:
			t = names[k] + " " + mib(v[k])
		case k == 4:
			t = "free " + mib(free)
		default:
			t = "avail " + mib(avail.v)
		}
		tst := plain
		if k >= 4 {
			tst = st(cur.Free.M)
		}
		need := ulen(t)
		if k < 4 {
			need++
		}
		if x > 0 && x+need > in.r.w {
			if ly+1 >= max(0, in.r.h-1) {
				break
			}
			ly++
			x = 0
		}
		if k < 4 {
			x += in.text(x, ly, "■", Style{Fg: inks[k]})
		}
		x += in.text(x, ly, t, tst) + 1
	}
	if in.r.h < ly+2 {
		return
	}
	srcs := []Src{track(a, "mem.app"), track(a, "mem.wired"), {}, track(a, "mem.cache")}
	if compName != "" {
		srcs[2] = track(a, compName)
	}
	stackedGraph(in.sub(0, ly+1, in.r.w, in.r.h-ly-1), srcs, inks[:], total.v)
}

func stackedGraph(g Reg, srcs []Src, inks []Ink, top float64) {
	w, h := g.r.w, g.r.h
	if w == 0 || h == 0 || !(top > 0) {
		return
	}
	n := 2 * w
	dots := h * 4
	var cum [2][5]int
	ns := len(srcs)
	for cx := 0; cx < w; cx++ {
		for sub := 0; sub < 2; sub++ {
			acc := 0.0
			cum[sub][0] = 0
			for k, src := range srcs {
				if x, ok := src.At(n, 2*cx+sub); ok {
					acc += float64(x)
				}
				cum[sub][k+1] = roundU(zclamp(acc/top, 0, 1) * float64(dots))
			}
		}
		for row := 0; row < h; row++ {
			base := (h - 1 - row) * 4
			fl := min(4, max(0, cum[0][ns]-base))
			fr := min(4, max(0, cum[1][ns]-base))
			var cs Style
			if fl == 0 && fr == 0 {
				g.put(cx, row, ' ', cs)
				continue
			}
			best, bestN := 0, 0
			for k := 0; k < ns; k++ {
				cnt := 0
				for sub := 0; sub < 2; sub++ {
					lo := max(cum[sub][k], base)
					hi := min(cum[sub][k+1], base+4)
					cnt += max(0, hi-lo)
				}
				if cnt > bestN {
					bestN = cnt
					best = k
				}
			}
			cs.Fg = inks[best]
			g.put(cx, row, cell(fl, fr, dirUp), cs)
		}
	}
}

func memGrad(series string) Grad {
	switch {
	case strings.HasSuffix(series, ".avail"):
		return cur.Available
	case strings.HasSuffix(series, ".cache"):
		return cur.Cached
	case strings.HasSuffix(series, ".free"):
		return cur.Free
	}
	return cur.Used
}

func memSplit(a *App, in Reg, total float64) {
	d := a.dir
	type item struct{ label, series string }
	var items []item
	if a.info.getOr("os", "") == "macos" {
		items = []item{{"App", "mem.app"}, {"Wired", "mem.wired"}, {"Compressed", "mem.comp"}, {"Cached", "mem.cache"}, {"Free", "mem.free"}}
	} else {
		items = []item{{"Used", "mem.app"}, {"Kernel", "mem.wired"}, {"Zram", "zram.mem"}, {"Cached", "mem.cache"}, {"Free", "mem.free"}, {"Available", "mem.avail"}}
	}
	in.text(0, 0, "Total:", bold)
	in.textR(in.r.w, 0, mib(total), bold)
	rows := in.r.h - 1
	per := rows / len(items)
	for i, it := range items {
		v := d.get(it.series)
		pct := none
		val := "-"
		ptxt := ""
		if v.ok {
			pct = some(100 * v.v / zmax(total, 1))
			val = mib(v.v)
			ptxt = sys.ZF(pct.v, 0) + "%"
			if len(ptxt) > 8 {
				ptxt = ""
			}
		}
		src := track(a, it.series)
		if per >= 2 {
			y := 1 + i*per
			x := in.text(0, y, it.label+":", plain)
			in.textR(max(x+5, 16), y, ptxt, pctStyle(pct))
			in.textR(in.r.w, y, val, plain)
			in.graphAt(0, y+1, in.r.w, per-1, src, gopts{top: total, grad: memGrad(it.series)})
		} else {
			y := 1 + i
			if y >= in.r.h {
				break
			}
			lw := 6
			if in.r.w >= 30 {
				lw = 12
			}
			lab := ucut(it.label, lw-1) + ":"
			in.text(0, y, lab, plain)
			in.textR(lw+4, y, ptxt, pctStyle(pct))
			vw := ulen(val)
			gx := lw + 5
			if in.r.w > gx+vw+2 {
				in.graphAt(gx, y, in.r.w-gx-vw-1, 1, src, gopts{top: total, color: byValue, grad: memGrad(it.series)})
			}
			in.textR(in.r.w, y, val, plain)
		}
	}
}

// ---------------------------------------------------------------- disks

type dkind int

const (
	dkFs dkind = iota
	dkSwap
	dkBare
)

type DiskEnt struct {
	label      string
	kind       dkind
	size, used float64
	ms         MaxSrc
	hasIO      bool
	rd, wr     float64
	util       opt
}

func (e *DiskEnt) rows(m int) int {
	switch e.kind {
	case dkFs:
		return m
	case dkSwap:
		if m == 4 {
			return 3
		}
		if m >= 2 {
			return 2
		}
		return 1
	}
	if m >= 2 {
		return 2
	}
	return 1
}

func splitComma(s string) []string { return strings.Split(s, ",") }

func diskBox(a *App, r Rect) {
	s := &a.scr
	d := a.dir
	in := box(s, r, cur.MemBox, "", "disks")
	if in.r.w < 12 || in.r.h == 0 {
		return
	}
	const maxEnts = 24
	var ents []DiskEnt
	onlyDisk, haveOnly := "", false
	ndisk := 0
	for _, name := range d.names {
		if strings.HasPrefix(name, "d.") && strings.HasSuffix(name, ".u") && len(name) >= 4 {
			ndisk++
			onlyDisk, haveOnly = name[2:len(name)-2], true
		}
	}
	if ndisk != 1 {
		onlyDisk, haveOnly = "", false
	}
	infoKey := func(label string) (string, bool) {
		if len("fs.")+len(label)+len(".dev") > 96 {
			return "", false
		}
		return a.info.get("fs." + label + ".dev")
	}
	for _, name := range d.names {
		if len(ents)+2 >= maxEnts {
			break
		}
		if !strings.HasPrefix(name, "fs.") || !strings.HasSuffix(name, ".size") || len(name) < 8 {
			continue
		}
		label := name[3 : len(name)-5]
		e := DiskEnt{label: label, kind: dkFs}
		e.size = d.get(name).or(0)
		e.used = d.get("fs." + label + ".used").or(0)
		devs, ok := infoKey(label)
		if !ok {
			devs = onlyDisk
		}
		for _, dev := range splitComma(devs) {
			if dev == "" {
				continue
			}
			src := track(a, "d."+dev+".u")
			if src.kind == srcNone {
				continue
			}
			if len(e.ms.srcs) < 8 {
				e.ms.srcs = append(e.ms.srcs, src)
			}
			e.hasIO = true
			e.rd += d.get("d." + dev + ".r").or(0)
			e.wr += d.get("d." + dev + ".w").or(0)
		}
		ents = append(ents, e)
	}
	swapTotal := d.get("swap.total").or(0)
	if bopts.SwapDisk && swapTotal > 0 {
		ents = append(ents, DiskEnt{label: "swap", kind: dkSwap, size: swapTotal, used: d.get("swap.used").or(0)})
	}
	if !haveOnly {
		for _, name := range d.names {
			if len(ents) == maxEnts {
				break
			}
			if !strings.HasPrefix(name, "d.") || !strings.HasSuffix(name, ".u") || len(name) < 4 {
				continue
			}
			dev := name[2 : len(name)-2]
			claimed := false
			for _, e := range ents {
				if e.kind != dkFs {
					continue
				}
				devs, _ := infoKey(e.label)
				for _, x := range splitComma(devs) {
					if x == dev {
						claimed = true
					}
				}
			}
			if claimed {
				continue
			}
			e := DiskEnt{label: dev, kind: dkBare, hasIO: true}
			e.ms.srcs = []Src{track(a, name)}
			e.rd = d.get("d." + dev + ".r").or(0)
			e.wr = d.get("d." + dev + ".w").or(0)
			e.util = d.get(name)
			ents = append(ents, e)
		}
	}
	if len(ents) == 0 {
		in.text(0, 0, "no filesystems", plain)
		return
	}
	mode := 4
	for mode > 1 {
		need := 0
		for i := range ents {
			need += ents[i].rows(mode)
		}
		if need <= in.r.h {
			break
		}
		mode--
	}
	y := 0
	for ei := range ents {
		e := &ents[ei]
		if y >= in.r.h {
			break
		}
		g := in.sub(0, y, in.r.w, e.rows(mode))
		y += e.rows(mode)
		ec := *e
		if e.kind != dkSwap {
			ec.label = masked(2, "disk", ei+1, e.label)
		}
		diskEntry(g, &ec, mode)
	}
}

func diskEntry(g Reg, e *DiskEnt, mode int) {
	w := g.r.w
	lw := min(max(ulen(e.label), 4), 12)
	pct := none
	if e.size > 0 {
		pct = some(100 * e.used / e.size)
	}
	pstr := func(p opt) string {
		if !p.ok {
			return ""
		}
		s := sys.ZF(p.v, 0) + "%"
		if len(s) > 8 {
			return ""
		}
		return s
	}
	if mode == 1 {
		g.text(0, 0, ucut(e.label, lw), titleSt())
		if e.kind == dkBare {
			ioLine(g, lw+1, e, true)
			return
		}
		tail := mib(e.used) + "/" + mib(e.size)
		mx := lw + 1
		room := max(0, w-(mx+5+ulen(tail)+1))
		if room > 0 {
			g.meterG(mx, 0, room, pct, cur.Used)
		}
		g.textR(mx+room+5, 0, pstr(pct), pctStyle(pct))
		g.textR(w, 0, tail, plain)
		return
	}
	g.text(0, 0, ucut(e.label, lw), titleSt())
	sizeS := ""
	if e.kind != dkBare {
		sizeS = mib(e.size)
	}
	x := min(len(e.label), lw)
	end := max(0, w-(ulen(sizeS)+1))
	rates := ""
	if e.hasIO && bopts.IoStat {
		rates = " ▼" + human(e.rd*1024, "") + " ▲" + human(e.wr*1024, "") + " "
	}
	rx := max(0, end-ulen(rates))
	for ; x < max(0, w-ulen(sizeS)); x++ {
		g.put(x, 0, 0x2500, divSt())
	}
	if rates != "" && rx > lw+2 {
		g.text(rx, 0, rates, plain)
	}
	if sizeS != "" {
		g.textR(w, 0, sizeS, plain)
	}
	y := 1
	if mode >= 3 || e.kind == dkBare {
		if e.hasIO && y < g.r.h {
			ioLine(g.sub(0, y, w, 1), 0, e, false)
			y++
		}
	}
	if e.kind == dkBare {
		return
	}
	rowsLeft := max(0, g.r.h-y)
	fields := []struct {
		l    string
		v    float64
		grad Grad
	}{{"Used:", e.used, cur.Used}, {"Free:", zmax(0, e.size-e.used), cur.Free}}
	for _, f := range fields[:min(rowsLeft, 2)] {
		fp := none
		if e.size > 0 {
			fp = some(100 * f.v / e.size)
		}
		vs := mib(f.v)
		g.text(1, y, f.l, plain)
		g.textR(11, y, pstr(fp), pctStyle(fp))
		mx := 12
		if w > mx+ulen(vs)+2 {
			g.meterG(mx, y, w-mx-ulen(vs)-1, fp, f.grad)
		}
		g.textR(w, y, vs, plain)
		y++
	}
}

func ioLine(g Reg, x0 int, e *DiskEnt, rates bool) {
	w := g.r.w
	tail := ""
	if rates {
		u := ""
		if e.util.ok {
			u = fmt3(e.util.v)
		}
		tail = "▼" + human(e.rd*1024, "") + " ▲" + human(e.wr*1024, "") + " " + u
	}
	tx := max(0, w-ulen(tail))
	if tail != "" && tx > x0+1 {
		g.textR(w, 0, tail, plain)
	}
	g.text(x0+1, 0, "IO%", plain)
	gx := x0 + 5
	gend := max(0, w-1)
	if tail != "" {
		gend = max(0, tx-1)
	}
	if gend > gx+2 {
		g.graphAt(gx, 0, gend-gx, 1, &e.ms, gopts{top: 100, grad: cur.Cpu, color: byValue, baseline: inkp(cur.InactiveFg)})
	}
}

// ---------------------------------------------------------------- network

func netBox(a *App, r Rect) {
	s := &a.scr
	d := a.dir
	col := cur.NetBox
	in := box(s, r, col, "", "net")
	if in.r.w < 10 || in.r.h < 2 {
		return
	}
	best := ""
	bestTot := -1.0
	rxTot, txTot := none, none
	for _, name := range d.names {
		if !strings.HasPrefix(name, "n.") || !strings.HasSuffix(name, ".rxtot") || len(name) < 8 {
			continue
		}
		ifn := name[2 : len(name)-6]
		kind := a.ifaceKind(ifn)
		if kind != "ether" && kind != "wifi" {
			continue
		}
		rt := d.get(name).or(0)
		tt := d.get("n." + ifn + ".txtot").or(0)
		rxTot = some(rxTot.or(0) + rt)
		txTot = some(txTot.or(0) + tt)
		if rt+tt > bestTot {
			bestTot = rt + tt
			best = ifn
		}
	}
	if best == "" {
		for _, name := range d.names {
			if strings.HasPrefix(name, "n.") && strings.HasSuffix(name, ".rx") {
				ifn, ok := netIfname(name)
				if !ok {
					continue
				}
				kind := a.ifaceKind(ifn)
				if kind == "ether" || kind == "wifi" {
					best = ifn
					break
				}
			}
		}
	}
	{
		x := 2 + tagWidth([]seg{{"net", plain}})
		ip := ""
		if best != "" && privacy == 0 && len(best)+5 <= 64 {
			ip = a.info.getOr("addr."+best, "")
		}
		x += tag(s, r, x, 0, col, []seg{{ip, titleSt()}}, false)
		end := r.w - 1
		if privacy < 2 {
			end = max(0, end-tagR(s, r, end, 0, col, []seg{{best, titleSt()}}, false))
		}
		syncSt := inactive()
		if a.netSync {
			syncSt = titleSt()
		}
		if end > x+8 {
			tagR(s, r, end, 0, col, []seg{{"s", hiSt()}, {"ync", syncSt}}, false)
		}
	}
	{
		tsRx, tsTx := none, none
		for _, name := range d.names {
			if !strings.HasPrefix(name, "n.") || len(name) < 6 {
				continue
			}
			isRx := strings.HasSuffix(name, ".rx")
			if !isRx && !strings.HasSuffix(name, ".tx") {
				continue
			}
			if a.ifaceKind(name[2:len(name)-3]) != "tailscale" {
				continue
			}
			v := d.get(name).or(0) * 1024
			if isRx {
				tsRx = some(tsRx.or(0) + v)
			} else {
				tsTx = some(tsTx.or(0) + v)
			}
		}
		if tsRx.ok || tsTx.ok {
			t := vpnLabel() + " ▼" + rateStr(tsRx.or(0)) + " ▲" + rateStr(tsTx.or(0))
			if !bare {
				tagR(s, r, r.w-1, r.h-1, col, []seg{{t, gtext()}}, true)
			}
		}
	}
	der := a.derive(a.dir)
	zoomed := a.zoomed()
	rxSrc := pick(a, &a.hRx, a.z.rx[:a.z.n])
	txSrc := pick(a, &a.hTx, a.z.tx[:a.z.n])
	const ibW = 27
	side := in.r.w >= ibW+20 && in.r.h >= 6
	infoRows := 0
	if !side {
		infoRows = min(2, max(0, in.r.h-2))
	}
	gw := in.r.w
	if side {
		gw = in.r.w - ibW
	}
	ghTotal := in.r.h - infoRows
	upH := (ghTotal + 1) / 2
	dnH := ghTotal - upH
	n := 2 * gw
	rxMax := srcMax(rxSrc, n)
	txMax := srcMax(txSrc, n)
	rtop := niceRate(rxMax)
	ttop := niceRate(txMax)
	if a.netSync {
		rtop = zmax(rtop, ttop)
		ttop = rtop
	}
	in.graphAt(0, 0, gw, upH, rxSrc, gopts{top: rtop, dir: dirUp, grad: cur.Download})
	in.graphAt(0, upH, gw, dnH, txSrc, gopts{top: ttop, dir: dirDown, grad: cur.Upload})
	if gw > 8 {
		in.text(0, 0, human(rtop, ""), gtext())
		if dnH > 0 {
			in.text(0, ghTotal-1, human(ttop, ""), gtext())
		}
	}
	rx := der.rx.or(0)
	tx := der.tx.or(0)
	if side {
		per := 1
		if in.r.h >= 10 {
			per = 3
		} else if in.r.h >= 8 {
			per = 2
		}
		gap := 0
		if in.r.h >= 2*per+3 {
			gap = 1
		}
		bh := 2*per + gap + 2
		br := Rect{x: in.r.x + gw, y: in.r.y + max(0, in.r.h-bh)/2, w: ibW, h: min(bh, in.r.h)}
		frame(s, br, cur.DivLine)
		tag(s, br, 2, 0, cur.DivLine, []seg{{"download", titleSt()}}, false)
		tag(s, br, 2, br.h-1, cur.DivLine, []seg{{"upload", titleSt()}}, true)
		g := Reg{s, br}.sub(1, 1, br.w-2, max(0, br.h-2))
		netInfo(g, 0, per, "▼", cur.Download.E, rx, rxMax, rxTot, zoomed)
		netInfo(g, per+gap, per, "▲", cur.Upload.E, tx, txMax, txTot, zoomed)
	} else if infoRows > 0 {
		y0 := ghTotal
		in.text(0, y0, "▼ "+rateStr(rx)+"  ▲ "+rateStr(tx), plain)
		if infoRows > 1 {
			var t2 string
			if rxTot.ok {
				t2 = "Total ▼ " + mib(rxTot.v) + " ▲ " + mib(txTot.or(0))
			} else {
				t2 = "Top ▼ " + rateStr(rxMax) + " ▲ " + rateStr(txMax)
			}
			in.text(0, y0+1, t2, plain)
		}
	}
}

func netInfo(g Reg, y, rows int, arrow string, col Ink, now, top float64, total opt, zoomed bool) {
	if rows == 0 || y >= g.r.h {
		return
	}
	g.text(0, y, arrow, st(col))
	g.text(2, y, rateStr(now)+" ("+mbps(now)+")", plain)
	if rows > 1 && y+1 < g.r.h {
		g.text(0, y+1, arrow, st(col))
		l := "Top:"
		if zoomed {
			l = "Peak:"
		}
		g.text(2, y+1, l, plain)
		g.textR(g.r.w, y+1, rateStr(top), plain)
	}
	if rows > 2 && y+2 < g.r.h && total.ok {
		g.text(0, y+2, arrow, st(col))
		g.text(2, y+2, "Total:", plain)
		g.textR(g.r.w, y+2, mib(total.v), plain)
	}
}
