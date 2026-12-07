package tui

import (
	"net"
	"strconv"
	"strings"
	"time"

	"vitals/internal/codec"
	"vitals/internal/config"
	"vitals/internal/proto"
	"vitals/internal/sys"
)

const maxFleetHosts = 16
const maxGpuRows = 2

type fstate int

const (
	fsIdle fstate = iota
	fsConnecting
	fsLive
	fsDown
)

type dialRes struct {
	h   *FHost
	gen uint64
	nc  net.Conn
	err error
}

// FHost is one host of the fleet view.
type FHost struct {
	name, addr    string
	idx           int
	conn          *fconn
	pending       bool
	pendGen       uint64
	pendUntilNs   uint64
	state         fstate
	dir           *Dir
	info          Info
	have          bool
	lastT         int64
	lastFrameNs   uint64
	reconnectAtNs uint64
	backoffMs     uint64
	intervalS     uint32
	dup           bool
	prefilled     bool
	filled        bool
	hCpu          Hist
	hGpu          [maxGpuRows]Hist
	hRam          Hist
	hWatts        Hist
}

func (h *FHost) label() string {
	return masked(1, "host ", h.idx+1, h.info.getOr("host", h.name))
}

// Fleet is every host at once.
type Fleet struct {
	hosts  []*FHost
	isOpen bool
	data   chan chunk
	dials  chan dialRes
	gen    uint64
}

func newFleet(hosts []config.Host) *Fleet {
	n := min(len(hosts), maxFleetHosts)
	f := &Fleet{data: make(chan chunk, 64), dials: make(chan dialRes, maxFleetHosts)}
	for i, h := range hosts[:n] {
		f.hosts = append(f.hosts, &FHost{name: h.Name, addr: h.Addr, idx: i, dir: newDir(), intervalS: 1})
	}
	return f
}

func (f *Fleet) open() {
	f.isOpen = true
	for _, h := range f.hosts {
		h.backoffMs = 0
		h.reconnectAtNs = 0
		if h.conn == nil && !h.pending && !h.dup {
			f.startConnect(h)
		}
	}
}

func (f *Fleet) close() {
	f.isOpen = false
	for _, h := range f.hosts {
		if h.conn != nil {
			h.conn.close()
		}
		h.conn = nil
		h.pending = false
		h.reconnectAtNs = 0
		h.state = fsIdle
	}
}

func (f *Fleet) startConnect(h *FHost) {
	h.state = fsConnecting
	if _, ok := proto.IsUnixAddr(h.addr); ok {
		nc, err := proto.Dial(h.addr)
		if err != nil {
			f.failed(h)
			return
		}
		f.established(h, nc)
		return
	}
	f.gen++
	h.pending = true
	h.pendGen = f.gen
	h.pendUntilNs = sys.MonoNs() + 3_000_000_000
	gen, addr, ch := f.gen, h.addr, f.dials
	go func() {
		host, port := proto.SplitHostPort(addr)
		nc, err := net.DialTimeout("tcp", net.JoinHostPort(host, port), 3*time.Second)
		ch <- dialRes{h: h, gen: gen, nc: nc, err: err}
	}()
}

func (f *Fleet) established(h *FHost, nc net.Conn) {
	h.conn = newFconn(nc, f.data)
	if h.conn.send(append(proto.SimpleReq(proto.ReqInfo), proto.SimpleReq(proto.ReqSubscribe)...)) != nil {
		f.lost(h)
		return
	}
	h.state = fsLive
	h.prefilled = false
	h.filled = false
	h.backoffMs = 0
	h.reconnectAtNs = 0
	h.lastFrameNs = sys.MonoNs()
}

func fschedule(h *FHost) {
	if h.backoffMs == 0 {
		h.backoffMs = 1000
	} else {
		h.backoffMs = min(h.backoffMs*2, 10_000)
	}
	h.reconnectAtNs = sys.MonoNs() + h.backoffMs*1_000_000
	h.state = fsDown
}

func (f *Fleet) failed(h *FHost) {
	h.pending = false
	fschedule(h)
}

func (f *Fleet) lost(h *FHost) {
	if h.conn != nil {
		h.conn.close()
	}
	h.conn = nil
	fschedule(h)
}

// handle applies one received chunk or dial result; true when it changed
// something.
func (f *Fleet) handle(k *chunk, d *dialRes) bool {
	if d != nil {
		h := d.h
		if !h.pending || h.pendGen != d.gen || !f.isOpen {
			if d.nc != nil {
				d.nc.Close()
			}
			return false
		}
		h.pending = false
		if d.err != nil {
			f.failed(h)
		} else {
			f.established(h, d.nc)
		}
		return true
	}
	if k != nil {
		for _, h := range f.hosts {
			if h.conn == nil || h.conn != k.c {
				continue
			}
			if !h.conn.add(*k) {
				f.lost(h)
				return true
			}
			h.lastFrameNs = sys.MonoNs()
			f.drain(h)
			return true
		}
	}
	return false
}

func (f *Fleet) tick() bool {
	if !f.isOpen {
		return false
	}
	now := sys.MonoNs()
	changed := false
	for _, h := range f.hosts {
		if h.dup {
			continue
		}
		if h.pending && now >= h.pendUntilNs {
			f.failed(h)
			changed = true
		}
		if h.conn != nil {
			quiet := max(3*uint64(h.intervalS)*1_000_000_000, 10_000_000_000)
			if now-min(now, h.lastFrameNs) > quiet {
				f.lost(h)
				changed = true
			}
		}
		if h.conn == nil && !h.pending && h.reconnectAtNs != 0 && now >= h.reconnectAtNs {
			h.reconnectAtNs = 0
			f.startConnect(h)
			changed = true
		}
	}
	return changed
}

func (f *Fleet) timeout() time.Duration {
	if !f.isOpen {
		return time.Second
	}
	now := sys.MonoNs()
	t := uint64(1_000_000_000)
	for _, h := range f.hosts {
		if h.reconnectAtNs != 0 {
			t = min(t, h.reconnectAtNs-min(h.reconnectAtNs, now))
		}
		if h.pending {
			t = min(t, h.pendUntilNs-min(h.pendUntilNs, now))
		}
	}
	return time.Duration(t/1_000_000+1) * time.Millisecond
}

// gather waits (headless) until every visible host has data or failed.
func (f *Fleet) gather(ms uint64) {
	until := sys.MonoNs() + ms*1_000_000
	for sys.MonoNs() < until {
		done := true
		active := false
		for _, h := range f.hosts {
			if !h.dup && !(h.have && h.filled) && h.state != fsDown {
				done = false
			}
			if f.isOpen && (h.conn != nil || h.pending) {
				active = true
			}
		}
		if done || !active {
			break
		}
		t := time.NewTimer(100 * time.Millisecond)
		select {
		case k := <-f.data:
			f.handle(&k, nil)
		case d := <-f.dials:
			f.handle(nil, &d)
		case <-t.C:
		}
		t.Stop()
		now := sys.MonoNs()
		for _, h := range f.hosts {
			if h.pending && now >= h.pendUntilNs {
				f.failed(h)
			}
		}
	}
}

func (f *Fleet) drain(h *FHost) {
	cn := h.conn
	for cn != nil {
		fr, err := cn.poll()
		if err != nil || fr == nil {
			return
		}
		switch fr.ty {
		case 'D':
			_ = fOnDirectory(h, fr.payload)
			if !h.prefilled {
				f.prefill(h)
			}
		case 'L':
			_ = fOnLive(h, fr.payload)
		case 'R':
			f.onResult(h, fr.payload)
		case 'I':
			h.info.set(fr.payload)
			if iv := h.info.num("interval"); iv.ok {
				h.intervalS = uint32(max(1, sys.ClampInt(iv.v, 3600)))
			}
			f.markDup(h)
			if h.conn != cn {
				return
			}
		}
	}
}

const prefillSamples = 300

var prefillNames = []string{"cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"}

func (f *Fleet) prefill(h *FHost) {
	h.prefilled = true
	if h.conn == nil {
		return
	}
	names := append([]string(nil), prefillNames...)
	for _, g := range gpusOf(&h.info) {
		if len(names)+2 > 24 {
			break
		}
		names = append(names, g.prefix+".u", g.prefix+".pw")
	}
	step := h.intervalS
	end := sys.Now()
	var b codec.Buf
	proto.EncodeQuery(&b, end-prefillSamples*int64(step), end, step, names)
	_ = h.conn.send(b.B)
}

func (f *Fleet) onResult(h *FHost, payload []byte) {
	r, err := proto.DecodeResult(payload)
	if err != nil {
		return
	}
	gd := gpusOf(&h.info)
	h.hCpu.clear()
	h.hRam.clear()
	h.hWatts.clear()
	for i := range h.hGpu {
		h.hGpu[i].clear()
	}
	from := 0
	if int(r.Nb) > histN {
		from = int(r.Nb) - histN
	}
	for i := from; i < int(r.Nb); i++ {
		lk := rlook{f: r, i: i, zero: true}
		h.hCpu.push(lk.get("cpu"))
		for gi := 0; gi < maxGpuRows; gi++ {
			v := none
			if gi < len(gd) {
				v = lk.get(gd[gi].prefix + ".u")
			}
			h.hGpu[gi].push(v)
		}
		h.hRam.push(ramPct(lk))
		h.hWatts.push(powerOf(&h.info, lk).total)
	}
	if h.have {
		pushFHist(h)
	}
	h.filled = true
}

func (f *Fleet) markDup(h *FHost) {
	name, ok := h.info.get("host")
	if !ok {
		return
	}
	for _, o := range f.hosts {
		if o == h {
			break
		}
		if o.dup {
			continue
		}
		on, ok := o.info.get("host")
		if !ok {
			continue
		}
		if on == name {
			h.dup = true
			if h.conn != nil {
				h.conn.close()
			}
			h.conn = nil
			h.state = fsIdle
			return
		}
	}
}

func fOnDirectory(h *FHost, p []byte) error {
	names, scales, n, hdr, err := parseDirectory(p)
	if hdr {
		setDirectory(h.dir, names, scales, n)
	}
	return err
}

func fOnLive(h *FHost, p []byte) error {
	r := codec.NewReader(p)
	t, err := r.I64()
	if err != nil {
		return err
	}
	n, err := r.U16()
	if err != nil {
		return err
	}
	for i := 0; i < int(n); i++ {
		v, err := r.I32()
		if err != nil {
			return err
		}
		if i < len(h.dir.vals) {
			if v == proto.None {
				h.dir.vals[i] = codec.Missing
			} else {
				h.dir.vals[i] = int64(v)
			}
		}
	}
	h.lastT = t
	h.have = true
	pushFHist(h)
	return nil
}

func pushFHist(h *FHost) {
	d := h.dir
	h.hCpu.push(d.get("cpu"))
	gd := gpusOf(&h.info)
	for i := 0; i < maxGpuRows; i++ {
		v := none
		if i < len(gd) {
			v = d.get(gd[i].prefix + ".u")
		}
		h.hGpu[i].push(v)
	}
	h.hRam.push(ramPct(d))
	h.hWatts.push(powerOf(&h.info, d).total)
}

func ramPct(look looker) opt {
	u := look.get("mem.used")
	if !u.ok {
		return none
	}
	t := look.get("mem.total")
	if !t.ok {
		return none
	}
	if t.v > 0 {
		return some(100 * u.v / t.v)
	}
	return none
}

// ---------------------------------------------------------------- drawing

func fPctStyle(p opt) Style {
	if !p.ok {
		return st(cur.InactiveFg)
	}
	return st(cur.Cpu.At(p.v / 100))
}

func fframe(s *Screen, r Rect, col Ink) {
	g := Reg{s, r}
	if r.w < 2 || r.h < 2 {
		return
	}
	b := st(col)
	c := [4]rune{0x250C, 0x2510, 0x2514, 0x2518}
	if bopts.Rounded {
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

func ftag(s *Screen, r Rect, x, y int, col Ink, segs []seg) int {
	return tag(s, r, x, y, col, segs, y > 0)
}

func ftagR(s *Screen, r Rect, end, y int, col Ink, segs []seg) int {
	w := tagWidth(segs)
	if end < w+1 {
		return 0
	}
	return ftag(s, r, end-w, y, col, segs)
}

func boxInk(i int) Ink {
	switch i % 4 {
	case 0:
		return cur.CpuBox
	case 1:
		return cur.MemBox
	case 2:
		return cur.NetBox
	}
	return cur.ProcBox
}

var superscript = [...]string{"¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"}

func (f *Fleet) draw(s *Screen, status string) {
	var vis []*FHost
	for _, h := range f.hosts {
		if !h.dup {
			vis = append(vis, h)
		}
	}
	nv := len(vis)
	footer := s.H >= 12
	availH := s.H
	if footer {
		availH = max(0, s.H-1)
	}
	shown := nv
	cols := 1
	if nv == 0 {
		cols = 1
	} else if s.H < 24 {
		cols = min(max(s.W/32, 1), nv)
	} else if nv >= 2 && (s.W >= 160 || (s.W >= 100 && availH/nv < 6)) {
		cols = 2
	}
	rows := (shown + cols - 1) / max(cols, 1)
	for rows > 0 && availH/rows < 3 {
		shown -= min(shown, cols)
		rows = (shown + cols - 1) / cols
	}
	y := 0
	for ri := 0; ri < rows; ri++ {
		bh := availH / rows
		if ri < availH%rows {
			bh++
		}
		first := ri * cols
		inRow := min(cols, shown-first)
		x := 0
		for ci := 0; ci < inRow; ci++ {
			bw := s.W / inRow
			if ci < s.W%inRow {
				bw++
			}
			hostBox(s, Rect{x, y, bw, bh}, vis[first+ci], first+ci)
			x += bw
		}
		y += bh
	}
	if footer {
		fy := s.H - 1
		if status != "" {
			s.Text(0, fy, status, st(cur.Available.E), s.W)
		} else {
			more := ""
			if shown < nv {
				more = " · +" + strconv.Itoa(nv-shown) + " not shown"
			}
			t := "q quits · f host view · 1-" + strconv.Itoa(max(min(len(f.hosts), 9), 1)) + " open a host · " + strconv.Itoa(nv) + " hosts" + more
			s.Text(0, fy, t, dimSt, s.W)
		}
	}
	paintTheme(s)
}

func stateLabel(h *FHost) (string, bool) {
	now := sys.MonoNs()
	switch h.state {
	case fsLive:
		if h.have {
			age := (now - min(now, h.lastFrameNs)) / 1_000_000_000
			if age > 2*uint64(h.intervalS) {
				return strconv.FormatUint(age, 10) + "s ago", true
			}
			return "live", false
		}
		return "loading…", false
	case fsConnecting:
		return "connecting…", false
	case fsIdle:
		if h.have {
			return "paused", false
		}
		return "", false
	}
	secs := max(1, (h.reconnectAtNs-min(h.reconnectAtNs, now)+1_000_000_000-1)/1_000_000_000)
	if h.have {
		return "lost · retrying in " + strconv.FormatUint(secs, 10) + "s", true
	}
	return "unreachable, retrying in " + strconv.FormatUint(secs, 10) + "s", true
}

func hostBox(s *Screen, r Rect, h *FHost, i int) {
	if r.w < 4 || r.h < 2 {
		return
	}
	col := boxInk(i)
	fframe(s, r, col)
	num := ""
	if h.idx < len(superscript) {
		num = superscript[h.idx]
	}
	name := h.label()
	x := 2
	x += ftag(s, r, x, 0, col, []seg{{num, hiSt()}, {ucut(name, max(0, r.w-6)), titleSt()}})
	slT, slWarn := stateLabel(h)
	pw := none
	if h.have {
		pw = powerOf(&h.info, h.dir).total
	}
	end := r.w - 1
	if pw.ok {
		t := "↯" + wattsStr(pw.v)
		if end > x+ulen(t)+4 {
			end = max(0, end-ftagR(s, r, end, 0, col, []seg{{t, st(cur.Available.E)}}))
		}
	}
	if h.have {
		if bp := h.dir.get("batt"); bp.ok {
			charging := h.dir.get("ac").or(0) > 0
			sym := "▼"
			if bp.v >= 99.5 && charging {
				sym = "■"
			} else if charging {
				sym = "▲"
			}
			bt := "BAT" + sym + " " + sys.ZF(bp.v, 0) + "%"
			bst := titleSt()
			if bp.v < 20 && !charging {
				bst = warnSt()
			}
			mw := 8
			if end > x+ulen(bt)+mw+3+12 {
				w := ulen(bt) + 1 + mw + 2
				bx := end - w
				ftag(s, r, bx, 0, col, []seg{{bt, bst}})
				mx := bx + 1 + ulen(bt)
				s.Put(r.x+mx, r.y, ' ', Style{})
				gmeter(s, r.x+mx+1, r.y, mw, bp.v, true, mopts{grad: cur.Cpu, empty: cur.MeterBg, reverse: true})
				s.Put(r.x+mx+1+mw, r.y, 0x250C, st(col))
				end = bx
			} else if end > x+ulen(bt)+4+12 {
				end = max(0, end-ftagR(s, r, end, 0, col, []seg{{bt, bst}}))
			}
		}
	}
	if slT != "" && end > x+ulen(slT)+3 {
		sty := gtext()
		if slWarn {
			sty = warnSt()
		}
		ftagR(s, r, end, 0, col, []seg{{slT, sty}})
	}
	if model, ok := h.info.get("cpu"); ok && r.h > 2 && privacy < 2 {
		if mc := ucut(model, max(0, r.w-8)); ulen(mc) > 4 {
			ftag(s, r, 2, r.h-1, col, []seg{{mc, gtext()}})
		}
	}
	in := Reg{s, r}.sub(1, 1, r.w-2, r.h-2)
	if in.r.w == 0 || in.r.h == 0 {
		return
	}
	if !h.have {
		msg := slT
		if msg == "" {
			msg = "waiting…"
		}
		m := ucut(msg, in.r.w)
		sty := gtext()
		if slWarn {
			sty = warnSt()
		}
		in.text(max(0, in.r.w-ulen(m))/2, in.r.h/2, m, sty)
		return
	}
	fbody(in, h)
}

func fbody(in Reg, h *FHost) {
	d := h.dir
	gd := gpusOf(&h.info)
	H := in.r.h
	hasRam := d.has("mem.total")
	wantGpu := min(len(gd), maxGpuRows)
	left := max(0, H-1)
	ramOn := hasRam && left > 0
	if ramOn {
		left--
	}
	infoOn := left > 0
	if infoOn {
		left--
	}
	wantGpu = min(wantGpu, left)
	left -= wantGpu
	y := 0
	if left >= 2 {
		gh := left
		w := in.r.w
		mirror := wantGpu > 0 && gh >= 4
		upH := gh
		if mirror {
			upH = gh - gh/2
		}
		o := gopt()
		o.grad = cur.Cpu
		in.graphAt(0, 0, w, upH, &h.hCpu, o)
		if mirror {
			o2 := o
			o2.dir = dirDown
			in.graphAt(0, upH, w, gh-upH, &h.hGpu[0], o2)
		}
		in.text(0, 0, "cpu", gtext())
		if mirror {
			in.text(0, gh-1, "gpu", gtext())
		}
		y = gh
	}
	{
		right := ""
		if t := d.get("t.cpu"); t.ok {
			right = sys.ZF(t.v, 0) + "°C"
			if len(right) > 16 {
				right = ""
			}
		}
		meterRow(in.sub(0, y, in.r.w, 1), "CPU", d.get("cpu"), &h.hCpu, right, cur.Cpu)
		y++
	}
	for gi := 0; gi < wantGpu; gi++ {
		g := gd[gi]
		pre := g.prefix
		mk, tk := "mem", "memt"
		if g.kind == gpuAmd {
			mk, tk = "vram", "vramt"
		}
		used := d.get(pre + "." + mk)
		total := d.get(pre + "." + tk)
		right := ""
		if used.ok && total.ok && total.v > 0 {
			right = human(used.v*1048576, "") + "/" + human(total.v*1048576, "")
		}
		label := "GPU"
		if len(gd) > 1 {
			label = "GPU" + strconv.Itoa(gi)
		}
		meterRow(in.sub(0, y, in.r.w, 1), label, d.get(pre+".u"), &h.hGpu[gi], right, cur.Cpu)
		y++
	}
	if ramOn {
		ramRow(in.sub(0, y, in.r.w, 1), d)
		y++
	}
	if infoOn {
		infoRow(in.sub(0, y, in.r.w, 1), h)
	}
}

func meterRow(g Reg, label string, pct opt, hist *Hist, rightIn string, grad Grad) {
	w := g.r.w
	lw := max(ulen(label), 3) + 1
	ps := "n/a"
	if pct.ok {
		ps = sys.ZF(pct.v, 0) + "%"
		if len(ps) > 8 {
			ps = ""
		}
	}
	if w < lw+5 {
		g.text(0, 0, label, Style{Bold: true})
		g.textR(w, 0, ps, fPctStyle(pct))
		return
	}
	right := rightIn
	if w < lw+5+4+ulen(right)+1 {
		right = ""
	}
	rw := 0
	if right != "" {
		rw = ulen(right) + 1
	}
	room := w - lw - 5 - rw
	spark := 0
	if room >= 24 {
		spark = room / 3
	}
	mw := room
	if spark > 0 {
		mw = max(0, room-(spark+1))
	}
	g.text(0, 0, label, Style{Bold: true})
	if mw > 0 {
		if lw+mw > g.r.w || g.r.h == 0 {
			g.s.Clipped++
		} else {
			gmeter(g.s, g.r.x+lw, g.r.y, mw, pct.v, pct.ok, mopts{grad: grad, empty: cur.MeterBg})
		}
	}
	g.textR(lw+mw+5, 0, ps, fPctStyle(pct))
	if spark > 0 {
		g.graphAt(lw+mw+6, 0, spark, 1, hist, gopts{top: 100, color: byValue, grad: grad, baseline: inkp(cur.InactiveFg)})
	}
	if right != "" {
		g.textR(w, 0, right, Style{})
	}
}

func ramRow(g Reg, d *Dir) {
	total := d.get("mem.total")
	if !total.ok {
		return
	}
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
	if v[0] == 0 && v[1] == 0 {
		v[0] = d.get("mem.used").or(0)
	}
	free := d.get("mem.free").or(0)
	rest := zmax(0, total.v-v[0]-v[1]-v[2]-free)
	v[3] = zmin(d.get("mem.cache").or(rest), rest)
	used := v[0] + v[1] + v[2]
	pct := 100 * used / zmax(total.v, 1)
	w := g.r.w
	right := human(used*1048576, "") + "/" + human(total.v*1048576, "")
	if w < 4+5+4+ulen(right)+1 {
		right = ""
	}
	rw := 0
	if right != "" {
		rw = ulen(right) + 1
	}
	g.text(0, 0, "RAM", Style{Bold: true})
	bw := max(0, w-(4+5+rw))
	inks := memInks()
	if bw > 0 {
		acc := 0.0
		drawn := 0
		for k := 0; k < 4; k++ {
			acc += v[k]
			upto := roundU(zclamp(acc/total.v, 0, 1) * float64(bw))
			for ; drawn < upto; drawn++ {
				g.put(4+drawn, 0, 0x25A0, Style{Fg: inks[k]})
			}
		}
		for ; drawn < bw; drawn++ {
			g.put(4+drawn, 0, 0x25A0, Style{Fg: cur.MeterBg})
		}
	}
	if w >= 4+bw+5 {
		ps := sys.ZF(pct, 0) + "%"
		if len(ps) > 8 {
			ps = ""
		}
		g.textR(4+bw+5, 0, ps, fPctStyle(some(pct)))
	}
	if right != "" {
		g.textR(w, 0, right, Style{})
	}
}

func infoRow(g Reg, h *FHost) {
	d := h.dir
	var parts []string
	rx, tx := 0.0, 0.0
	anyNet := false
	disk, tmax := none, none
	for _, name := range d.names {
		if strings.HasPrefix(name, "n.") {
			isRx := strings.HasSuffix(name, ".rx")
			if !isRx && !strings.HasSuffix(name, ".tx") {
				continue
			}
			ifn, ok := netIfname(name)
			if !ok {
				continue
			}
			kind := ""
			if len(ifn)+3 <= 64 {
				kind = h.info.getOr("if."+ifn, "")
			}
			if kind != "ether" && kind != "wifi" {
				continue
			}
			v := d.get(name)
			if !v.ok {
				continue
			}
			anyNet = true
			if isRx {
				rx += v.v * 1024
			} else {
				tx += v.v * 1024
			}
		} else if strings.HasPrefix(name, "d.") && strings.HasSuffix(name, ".u") {
			if u := d.get(name); u.ok {
				disk = some(zmax(disk.or(0), u.v))
			}
		} else if strings.HasPrefix(name, "t.") || (len(name) > 3 && isDigit(name[1]) && strings.HasSuffix(name, ".t")) {
			if t := d.get(name); t.ok && t.v > 0 && t.v < 150 {
				tmax = some(zmax(tmax.or(0), t.v))
			}
		}
	}
	cap48 := func(s string) string {
		if len(s) > 48 {
			return ""
		}
		return s
	}
	if anyNet {
		parts = append(parts, cap48("▼"+human(rx, "/s")+" ▲"+human(tx, "/s")))
	}
	if disk.ok {
		parts = append(parts, cap48("disk "+sys.ZF(disk.v, 0)+"%"))
	}
	if tmax.ok {
		parts = append(parts, cap48("max "+sys.ZF(tmax.v, 0)+"°C"))
	}
	if l := d.get("load1"); l.ok {
		parts = append(parts, cap48("load "+sys.ZF(l.v, 1)))
	}
	x := 0
	for i, t := range parts {
		sep := 0
		if i > 0 {
			sep = 3
		}
		if x+sep+ulen(t) > g.r.w {
			continue
		}
		if i > 0 && x > 0 {
			x += g.text(x, 0, " · ", gtext())
		}
		x += g.text(x, 0, t, Style{})
	}
}
