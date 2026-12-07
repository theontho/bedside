package tui

import (
	"context"
	"errors"
	"net"
	"strconv"
	"strings"
	"time"

	"vitals/internal/codec"
	"vitals/internal/config"
	"vitals/internal/procs"
	"vitals/internal/proto"
	"vitals/internal/sys"
)

// maxFleetHosts: hosts the fleet view connects to and shows (more are
// counted in the footer); the view scrolls when they do not fit.
const maxFleetHosts = 256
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
	// liveSeen: a live frame arrived on the current connection (until then
	// a reconnected host is not "live", whatever it showed before)
	liveSeen bool
	// busiest process (daemons with procs= in their info), every 5 s
	topName  string
	topCPU   opt
	topReqNs uint64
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
	// extra: hosts in the table beyond maxFleetHosts (named in the footer)
	extra int
	// scroll: first card row shown; grid: the grid of the last frame
	scroll int
	grid   Grid
}

func newFleet(hosts []config.Host) *Fleet {
	n := min(len(hosts), maxFleetHosts)
	f := &Fleet{data: make(chan chunk, 64), dials: make(chan dialRes, maxFleetHosts), extra: len(hosts) - n}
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
	// the lookup and every address it gives (in order, as Zig: up to 10 s
	// for the lookup, then 3 s per address) run off the UI thread
	h.pendUntilNs = sys.MonoNs() + 20_000_000_000
	gen, addr, ch := f.gen, h.addr, f.dials
	go func() {
		host, port := proto.SplitHostPort(addr)
		nc, err := dialEach(host, port)
		ch <- dialRes{h: h, gen: gen, nc: nc, err: err}
	}()
}

// dialEach resolves host (at most 10 s) and connects to its addresses in
// order (3 s each) until one answers.
func dialEach(host, port string) (net.Conn, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	ips, err := net.DefaultResolver.LookupIPAddr(ctx, host)
	cancel()
	if err != nil {
		return nil, err
	}
	if len(ips) > 8 {
		ips = ips[:8]
	}
	for _, ip := range ips {
		nc, e := net.DialTimeout("tcp", net.JoinHostPort(ip.String(), port), 3*time.Second)
		if e == nil {
			return nc, nil
		}
		err = e
	}
	if err == nil {
		err = errors.New("no address")
	}
	return nil, err
}

func (f *Fleet) established(h *FHost, nc net.Conn) {
	h.conn = newFconn(nc, f.data)
	if h.conn.send(append(proto.SimpleReq(proto.ReqInfo), proto.SimpleReq(proto.ReqSubscribe)...)) != nil {
		f.lost(h)
		return
	}
	h.state = fsLive
	h.liveSeen = false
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
		if h.conn != nil && h.have {
			if v, _ := h.info.get("procs"); v != "" && now-min(now, h.topReqNs) >= 5_000_000_000 {
				h.topReqNs = now
				_ = h.conn.send([]byte{4, 0, 0, 0, 'p', 0, 1, 0}) // cpu, n = 1
			}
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
			if !h.dup && !(h.liveSeen && h.filled) && h.state != fsDown {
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
		case 'P':
			onTop(h, fr.payload)
		case 'I':
			h.info.set(fr.payload)
			if iv := h.info.num("interval"); iv.ok {
				h.intervalS = uint32(max(1, sys.ClampInt(iv.v, 3600)))
			}
			f.markDups()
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

// markDups hides every host that reports the same name as an earlier,
// visible one. Run over all hosts after each info frame, so the earlier
// entry wins whichever host answers first.
func (f *Fleet) markDups() {
	for i, h := range f.hosts {
		if h.dup {
			continue
		}
		name, ok := h.info.get("host")
		if !ok {
			continue
		}
		for _, o := range f.hosts[:i] {
			if o.dup {
				continue
			}
			if on, ok := o.info.get("host"); ok && on == name {
				// hidden for good: its connection and a reconnect in progress
				h.dup = true
				if h.conn != nil {
					h.conn.close()
				}
				h.conn = nil
				h.pending = false
				h.reconnectAtNs = 0
				h.state = fsIdle
				break
			}
		}
	}
}

// onTop keeps the busiest process: 32 characters, then at most 32 bytes
// ending on a character boundary (a daemon other than ours may send any
// name).
func onTop(h *FHost, payload []byte) {
	_, rows := procs.Parse(string(payload), 1)
	if len(rows) == 0 {
		h.topName = ""
		return
	}
	h.topName = sys.Utf8Prefix(ucut(rows[0].Name, 32), 32)
	h.topCPU = opt{rows[0].CPU.V, rows[0].CPU.Ok}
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
	h.liveSeen = true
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

// cardMin is the smallest card that shows CPU, RAM and the info line
// (border included): below it the view scrolls instead of squeezing.
const cardMin = 5

// Grid is cards in a grid: cols per row, rows in all, vis of them on screen
// from row first; avail rows for the cards (the rest is the footer).
type Grid struct {
	cols, rows, vis, first, avail int
	footer                        bool
}

func (g Grid) scrolls() bool   { return g.vis < g.rows }
func (g Grid) maxFirst() int   { return g.rows - g.vis }
func (g Grid) above() int      { return g.first * g.cols }
func (g Grid) below(n int) int { return max(0, n-(g.first+g.vis)*g.cols) }

// rowH is the height of visible row ri (the first rows get the remainder).
func (g Grid) rowH(ri int) int {
	if g.vis == 0 {
		return 0
	}
	h := g.avail / g.vis
	if ri < g.avail%g.vis {
		h++
	}
	return h
}

func gridFor(w, h, n, scroll int) Grid {
	g := Grid{cols: 1, footer: h >= 12}
	g.avail = h
	if g.footer {
		g.avail = h - 1
	}
	switch {
	case n == 0:
		g.cols = 1
	case h < 24:
		g.cols = min(max(w/32, 1), n)
	case n >= 2 && (w >= 160 || (w >= 100 && g.avail/n < 6)):
		g.cols = 2
	}
	g.rows = (n + g.cols - 1) / g.cols
	g.vis = g.rows
	if g.rows > 0 && g.avail/g.rows < cardMin {
		// a short pane that scrolls gets a footer row for the "more" counts
		if !g.footer && h >= 4 {
			g.footer = true
			g.avail = h - 1
		}
		g.vis = min(max(g.avail/cardMin, 1), g.rows)
	}
	g.first = min(scroll, g.rows-g.vis)
	return g
}

// draw is the whole fleet view: cards in a grid, then the footer (or
// status). Clickable things go to hits.
func (f *Fleet) draw(s *Screen, status string, hits *Hits) {
	var vis []*FHost
	for _, h := range f.hosts {
		if !h.dup {
			vis = append(vis, h)
		}
	}
	nv := len(vis)
	g := gridFor(s.W, s.H, nv, f.scroll)
	f.grid = g
	f.scroll = g.first
	y := 0
	for vi := 0; vi < g.vis; vi++ {
		ri := g.first + vi
		bh := g.rowH(vi)
		first := ri * g.cols
		inRow := min(g.cols, nv-first)
		x := 0
		for ci := 0; ci < inRow; ci++ {
			bw := s.W / inRow
			if ci < s.W%inRow {
				bw++
			}
			h := vis[first+ci]
			hostBox(s, Rect{x, y, bw, bh}, h, first+ci)
			if hits != nil {
				hits.add(x, y, bw, bh, Act{kind: actHost, n: h.idx})
			}
			x += bw
		}
		y += bh
	}
	if g.footer {
		fy := s.H - 1
		up, down := g.above(), g.below(nv)
		var more [2]Hint
		more[0] = Hint{act: &Act{kind: actNav, n: navPageUp}}
		more[1] = Hint{act: &Act{kind: actNav, n: navPageDown}}
		if up > 0 {
			more[0].t = "▲ " + strconv.Itoa(up) + " more"
		}
		if down > 0 {
			more[1].t = "▼ " + strconv.Itoa(down) + " more"
		}
		if status != "" {
			hintLine(s, fy, s.W, []Hint{{t: status, st: stylep(st(cur.Available.E))}, more[0], more[1]}, 1, hits)
		} else {
			extra := ""
			if f.extra > 0 {
				extra = "+" + strconv.Itoa(f.extra) + " not shown"
			}
			segs := []Hint{
				{t: "q quits"},
				{t: "f host view", act: &Act{kind: actKey, n: 'f'}},
				{t: "1-" + strconv.Itoa(max(min(len(f.hosts), 9), 1)) + " open a host"},
				{t: strconv.Itoa(nv) + " hosts"},
				{t: extra},
				more[0], more[1],
			}
			hintLine(s, fy, s.W, segs, len(segs)-2, hits)
		}
	}
	paintTheme(s)
}

func stateLabel(h *FHost) (string, bool) {
	now := sys.MonoNs()
	switch h.state {
	case fsLive:
		if h.have && h.liveSeen {
			age := (now - min(now, h.lastFrameNs)) / 1_000_000_000
			if age > 2*uint64(h.intervalS) {
				return strconv.FormatUint(age, 10) + "s ago", true
			}
			return "live", false
		}
		if h.have {
			return "reconnected · waiting…", true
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
	// the busiest process (its name hidden at privacy 2)
	if h.topName != "" && h.topCPU.ok {
		if privacy >= 2 {
			parts = append(parts, cap48("top "+sys.ZF(h.topCPU.v, 0)+"%"))
		} else {
			parts = append(parts, cap48("top "+h.topName+" "+sys.ZF(h.topCPU.v, 0)+"%"))
		}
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
