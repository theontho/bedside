package tui

// The btop view's process and sensors boxes (panels.zig): request state
// (answers from the daemon's p / n requests, or the local collector), key
// handling and drawing. Requests are sent only while a box is on screen and
// only to daemons that advertise them (procs= / sensors=1 info keys).

import (
	"encoding/binary"
	"math"
	"sort"
	"strconv"
	"strings"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/procs"
	"vitals/internal/sensors"
	"vitals/internal/series"
	"vitals/internal/sys"
)

const (
	maxProcRows = 500
	maxSensors  = 1024
)

// sortKeys are the hotkeys of the sort keys, in procs key order.
var sortKeys = [...]byte{'c', 'm', 'd', 'n', 'e'}

type pvState struct {
	key         int
	scroll      int
	hdr         procs.Header
	rows        []procs.Row
	haveProcs   bool
	ents        []sensors.Entry
	haveSensors bool
	pReqNs      uint64
	sReqNs      uint64
	// set while drawing: the boxes are on screen (requests only then)
	wantProcs   bool
	wantSensors bool
	visible     int // process rows that fit in the box
}

func newPv() pvState { return pvState{visible: 20} }

// reset: another host, nothing of the previous one stays.
func (p *pvState) reset() {
	p.rows = nil
	p.ents = nil
	p.haveProcs, p.haveSensors = false, false
	p.pReqNs, p.sReqNs = 0, 0
	p.scroll = 0
	p.hdr = procs.Header{}
}

func (p *pvState) onProcs(payload []byte) {
	p.hdr, p.rows = procs.Parse(string(payload), maxProcRows)
	p.haveProcs = true
}

func (p *pvState) onSensors(payload []byte) {
	p.ents = sensors.Parse(string(payload), maxSensors)
	p.haveSensors = true
}

func (p *pvState) wantRows() int { return min(maxProcRows, max(40, p.scroll+p.visible+20)) }

// maybeRequest asks the daemon for what the visible boxes show: processes
// every sampling interval, at least 2 s and at least the daemon's scan
// interval (interval= in the P header: 4 s on hosts with many processes),
// sensors every 5 s.
func (p *pvState) maybeRequest(cn *fconn, info *Info, intervalS uint32) {
	now := sys.MonoNs()
	// the first answer after a pause has no rates (window=0): ask again in 1 s
	// (the daemon rescans at most every interval s, so asking faster gains
	// nothing)
	scanS := uint64(0)
	if p.hdr.Interval >= 1 && p.hdr.Interval <= 60 {
		scanS = uint64(p.hdr.Interval)
	}
	every := max(uint64(intervalS), 2, scanS) * 1_000_000_000
	if p.haveProcs && p.hdr.Window == 0 {
		every = 1_000_000_000
	}
	if p.wantProcs && supportsProcs(info) && (p.pReqNs == 0 || now-min(now, p.pReqNs) >= every) {
		p.pReqNs = now
		b := make([]byte, 8)
		binary.LittleEndian.PutUint32(b, 4)
		b[4] = 'p'
		b[5] = byte(p.key)
		binary.LittleEndian.PutUint16(b[6:], uint16(p.wantRows()))
		cn.sendBg(b)
	}
	if p.wantSensors && supportsSensors(info) && (p.sReqNs == 0 || now-min(now, p.sReqNs) >= 5_000_000_000) {
		p.sReqNs = now
		cn.sendBg([]byte{1, 0, 0, 0, 'n'})
	}
}

// localRefresh: the standalone TUI's answers from an in-process scanner and
// collector.
func (p *pvState) localRefresh(sc *collect.ProcScanner, pw *procs.PowerMean, col collect.Collector, sample *series.Sample, cpuW opt) {
	var b codec.Buf
	if p.wantProcs {
		if p.key == procs.KeyNet {
			sc.WantNet(sys.MonoNs())
		}
		// every refresh on small hosts (as before); at the long period on
		// hosts with many processes, re-sorting the last scan in between
		// when the key or the scroll position changed
		now0 := sys.MonoNs()
		scan := sc.PeriodNs <= procs.PeriodSmallNs || sc.WindowS() == 0 || sc.Due(now0, 100_000_000)
		if scan {
			w, ok := pw.Take(cpuW.v, cpuW.ok)
			sc.Scan(now0, w, ok)
		}
		if scan || p.pReqNs == 0 {
			p.pReqNs = now0
			sc.Write(&b, collect.ProcOpts{Key: p.key, N: p.wantRows()})
			p.onProcs(b.B)
		}
	}
	now := sys.MonoNs()
	if p.wantSensors && (p.sReqNs == 0 || now-min(now, p.sReqNs) >= 5_000_000_000) {
		p.sReqNs = now
		b.B = b.B[:0]
		b.String("t=0\n\n")
		col.SensorList(&b, sample)
		p.onSensors(b.B)
	}
}

// onKey: a sort key; true when handled. Keys the host does not offer do
// nothing (they are not shown either).
func (p *pvState) onKey(k byte, info *Info) bool {
	for i, sk := range sortKeys {
		if k == sk {
			if !hasKey(info, i) {
				return false
			}
			p.key = i
			p.scroll = 0
			p.pReqNs = 0
			return true
		}
	}
	return false
}

// scrollBy scrolls the process list by n rows (negative: up).
func (p *pvState) scrollBy(n int) {
	p.scroll = min(max(p.scroll+n, 0), p.maxScroll())
	p.pReqNs = 0
}

func (p *pvState) maxScroll() int {
	total := max(p.hdr.Procs-p.hdr.Unreadable, len(p.rows), 0)
	return max(min(total, maxProcRows)-p.visible, 0)
}

func supportsProcs(info *Info) bool {
	v, _ := info.get("procs")
	return v != ""
}

func supportsSensors(info *Info) bool {
	_, ok := info.get("sensors")
	return ok
}

func hasKey(info *Info, k int) bool {
	v, _ := info.get("procs")
	for _, name := range strings.Split(v, ",") {
		if name == procs.KeyName(k) {
			return true
		}
	}
	return false
}

// ---------------------------------------------------------------- drawing

// capB is Zig's bufPrint into an n-byte buffer: too long gives "".
func capB(s string, n int) string {
	if len(s) > n {
		return ""
	}
	return s
}

// rate is a byte rate for a column headed "/s": "1.2M", "0".
func rate(v float64) string {
	if v < 0.5 {
		return "0"
	}
	return capB(human(v, ""), 24)
}

// argsTail is the command line without what the name already says.
func argsTail(name, args string) string {
	// a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
	if len(args) > 0 && args[0] == '/' && name != "" {
		for pos := 0; pos <= len(args); {
			at := strings.Index(args[pos:], name)
			if at < 0 {
				break
			}
			at += pos
			end := at + len(name)
			if at > 0 && args[at-1] == '/' && (end == len(args) || args[end] == ' ') {
				if !strings.Contains(args[:at], " ") || strings.Contains(args[:at], ".app/") {
					return strings.TrimLeft(args[end:], " ")
				}
			}
			pos = at + 1
		}
	}
	sp := strings.IndexByte(args, ' ')
	if sp < 0 {
		sp = len(args)
	}
	argv0 := args[:sp]
	sl := strings.LastIndexByte(argv0, '/')
	if sl < 0 {
		return args
	}
	base := argv0[sl+1:]
	rest := strings.TrimLeft(args[sp:], " ")
	// macOS truncates p_comm to 16 bytes
	if base == name || (len(name) >= 15 && strings.HasPrefix(base, name)) {
		return rest
	}
	return args[len(argv0)-len(base):]
}

const (
	colPid = iota
	colName
	colUser
	colCPU
	colMem
	colDisk
	colNet
	colEnergy
)

func isSortCol(c, k int) bool {
	switch k {
	case procs.KeyCPU:
		return c == colCPU
	case procs.KeyMem:
		return c == colMem
	case procs.KeyDisk:
		return c == colDisk
	case procs.KeyNet:
		return c == colNet
	case procs.KeyEnergy:
		return c == colEnergy
	}
	return false
}

func zf1or0(v float64, big float64) string {
	if v >= big {
		return capB(sys.ZF(v, 0), 24)
	}
	return capB(sys.ZF(v, 1), 24)
}

// procBox is the process box: a header row and one row per process, sorted
// by the chosen key; the sort keys the host offers are tags in the top
// border, the scroll position in the bottom one.
func procBox(a *App, r Rect) {
	s := &a.scr
	pv := &a.pv
	pv.wantProcs = true
	// the wheel over the box scrolls the list
	a.procsOnScreen = a.hits.add(r.x, r.y, r.w, r.h, Act{kind: actProcs})
	col := cur.ProcBox
	in := box(s, r, col, "", "proc")
	{
		fullW, shortW := 0, 0
		for i := range sortKeys {
			if !hasKey(&a.info, i) {
				continue
			}
			act := 0
			if pv.key == i {
				act = 1
			}
			fullW += 2 + 2 + len(procs.KeyNames[i]) + act
			shortW += 2 + 1 + act
		}
		const titleW = 9
		mode := 0
		if fullW+titleW <= r.w {
			mode = 2
		} else if shortW+titleW <= r.w {
			mode = 1
		}
		end := r.w - 1
		for i := len(sortKeys) - 1; i >= 0; i-- {
			if !hasKey(&a.info, i) {
				continue
			}
			active := pv.key == i
			if mode == 0 && !active {
				continue
			}
			t1 := ""
			if mode == 2 {
				t1 = " " + procs.KeyNames[i]
				if active {
					t1 += "▼"
				}
			} else if active {
				t1 = "▼"
			}
			st1 := inactive()
			if active {
				st1 = titleSt()
			}
			segs := []seg{{t: string(sortKeys[i]), st: hiSt()}, {t: t1, st: st1}}
			if end < titleW+tagWidth(segs) {
				break
			}
			w := tagR(s, r, end, 0, col, segs, false)
			if w == 0 {
				break
			}
			// a click on the tag sorts as its key does
			a.hits.add(r.x+end-w, r.y, w, 1, Act{kind: actKey, n: int(sortKeys[i])})
			end -= w
		}
	}
	if in.r.w < 14 || in.r.h < 2 {
		return
	}
	if !pv.haveProcs {
		m, ok := a.loadingMsg()
		if !ok {
			m = "loading…"
		}
		in.text(max(in.r.w-ulen(m), 0)/2, in.r.h/2, ucut(m, in.r.w), plain)
		return
	}
	W, H := in.r.w, in.r.h
	pv.visible = H - 1
	if pv.scroll > pv.maxScroll() {
		pv.scroll = pv.maxScroll()
	}
	hdr := &pv.hdr
	anyArgs, netData := false, false
	for i := range pv.rows {
		if pv.rows[i].Args != "" {
			anyArgs = true
		}
		if pv.rows[i].Rx.Ok || pv.rows[i].Tx.Ok {
			netData = true
		}
	}
	type wc struct {
		c, w int
		on   bool
	}
	want := []wc{
		{colPid, 8, true},
		{colUser, 9, privacy == 0 && W >= 66},
		{colCPU, 6, true},
		{colMem, 7, true},
		{colDisk, 8, hdr.Keys[procs.KeyDisk]},
		{colNet, 8, hdr.Keys[procs.KeyNet] && (netData || pv.key == procs.KeyNet)},
		{colEnergy, 7, hdr.Keys[procs.KeyEnergy]},
	}
	const nameMin = 14
	dropOrder := []int{colUser, colNet, colDisk, colEnergy, colPid, colMem}
	for {
		used := 0
		for _, x := range want {
			if x.on {
				used += x.w
			}
		}
		if used+nameMin <= W {
			break
		}
		dropped := false
		for _, dc := range dropOrder {
			for i := range want {
				if want[i].c == dc && want[i].on && !isSortCol(dc, pv.key) {
					want[i].on = false
					dropped = true
					break
				}
			}
			if dropped {
				break
			}
		}
		if !dropped {
			break
		}
	}
	fixed := 0
	for _, x := range want {
		if x.on {
			fixed += x.w
		}
	}
	nameW := max(W-fixed, 0)
	// header row, laid out as the rows are
	{
		x := 0
		hs := titleSt()
		prog := "Program"
		if privacy == 0 && anyArgs && nameW >= 18 {
			prog = "Program  Command"
		}
		if !want[0].on {
			in.text(0, 0, prog, hs)
			x = nameW
		}
		for _, c := range want {
			if !c.on {
				continue
			}
			if c.c == colPid {
				in.textR(x+c.w-1, 0, "Pid", hs)
				x += c.w
				in.text(x, 0, prog, hs)
				x += nameW
				continue
			}
			label := ""
			switch c.c {
			case colUser:
				label = "User"
			case colCPU:
				label = "Cpu%"
			case colMem:
				label = "Mem"
			case colDisk:
				label = "Disk/s"
			case colNet:
				label = "Net/s"
			case colEnergy:
				label = "Watts"
				if hdr.EnergyEst {
					label = "W est"
				}
			}
			if c.c == colUser {
				in.text(x, 0, label, hs)
			} else {
				sty := hs
				if isSortCol(c.c, pv.key) {
					sty = hiSt()
				}
				in.textR(x+c.w, 0, label, sty)
			}
			x += c.w
		}
	}
	// rows
	for y, ri := 1, pv.scroll; y < H && ri < len(pv.rows); y, ri = y+1, ri+1 {
		row := &pv.rows[ri]
		x := 0
		if !want[0].on {
			procName(in, 0, y, nameW, row, ri)
			x = nameW
		}
		for _, c := range want {
			if !c.on {
				continue
			}
			switch c.c {
			case colPid:
				in.textR(x+c.w-1, y, strconv.Itoa(int(row.Pid)), gtext())
				x += c.w
				procName(in, x, y, nameW, row, ri)
				x += nameW
				continue
			case colUser:
				in.text(x, y, ucut(row.User, c.w-1), inactive())
			case colCPU:
				t := "-"
				ps := opt{}
				if row.CPU.Ok {
					t = zf1or0(row.CPU.V, 100)
					ps = some(math.Min(row.CPU.V, 100))
				}
				in.textR(x+c.w, y, t, pctStyle(ps))
			case colMem:
				t := "-"
				if row.Mem.Ok {
					t = capB(human(row.Mem.V, ""), 24)
				}
				in.textR(x+c.w, y, t, plain)
			case colDisk:
				t := "-"
				if row.Rd.Ok || row.Wr.Ok {
					t = rate(row.Rd.V + row.Wr.V)
				}
				in.textR(x+c.w, y, t, plain)
			case colNet:
				t := "-"
				if row.Rx.Ok || row.Tx.Ok {
					t = rate(row.Rx.V + row.Tx.V)
				}
				in.textR(x+c.w, y, t, plain)
			case colEnergy:
				t := "-"
				if row.Watts.Ok {
					if row.Watts.V >= 10 {
						t = capB(sys.ZF(row.Watts.V, 1), 24)
					} else {
						t = capB(sys.ZF(row.Watts.V, 2), 24)
					}
				}
				in.textR(x+c.w, y, t, plain)
			}
			x += c.w
		}
	}
	if len(pv.rows) == 0 {
		in.text(0, 1, "no readable processes", inactive())
	}
	// bottom border: position and what was not readable
	if !bare && r.h >= 3 {
		nr := len(pv.rows)
		total := max(hdr.Procs-hdr.Unreadable, nr, 0)
		first := min(pv.scroll+1, nr)
		last := min(pv.scroll+H-1, nr)
		pos := strconv.Itoa(total) + " processes"
		if total > H-1 {
			pos = "↑↓ " + strconv.Itoa(first) + "-" + strconv.Itoa(last) + "/" + strconv.Itoa(total)
		}
		w1 := tag(s, r, 2, r.h-1, col, []seg{{t: pos, st: gtext()}}, true)
		if hdr.Unreadable > 0 {
			t := strconv.Itoa(hdr.Unreadable) + " other users' not readable"
			if 2+w1+ulen(t)+6 <= r.w {
				tagR(s, r, r.w-1, r.h-1, col, []seg{{t: t, st: inactive()}}, true)
			}
		}
	}
}

// procName: the program name, then (privacy off, room left) its command
// line dimmed. Privacy 1 hides command lines and users, 2 also names.
func procName(in Reg, x, y, w int, row *procs.Row, i int) {
	if w < 2 {
		return
	}
	name := row.Name
	if privacy >= 2 {
		name = "process " + strconv.Itoa(i+1)
	} else if name == "" {
		name = "?"
	}
	nw := min(ulen(name), w-1)
	in.text(x, y, ucut(name, nw), plain)
	if privacy > 0 || row.Args == "" {
		return
	}
	room := max(w-(nw+2), 0)
	if room < 6 {
		return
	}
	if tail := argsTail(row.Name, row.Args); tail != "" {
		in.text(x+nw+1, y, ucut(tail, room), inactive())
	}
}

// ---------------------------------------------------------------- sensors

func unitText(e *sensors.Entry) string {
	if !e.Value.Ok {
		if e.Text != "" {
			return e.Text
		}
		return "-"
	}
	v := e.Value.V
	var t string
	switch e.Unit {
	case "C":
		t = sys.ZF(v, 0) + "°C"
	case "rpm":
		t = sys.ZF(v, 0) + "rpm"
	case "V":
		t = sys.ZF(v, 2) + "V"
	case "A":
		t = sys.ZF(v, 2) + "A"
	case "W":
		if math.Abs(v) < 10 {
			t = sys.ZF(v, 2) + "W"
		} else {
			t = sys.ZF(v, 1) + "W"
		}
	case "%":
		t = sys.ZF(v, 0) + "%"
	case "min":
		// Zig: @intFromFloat(@max(v, 0)) (a value past u64 would panic there)
		m := uint64(math.Max(v, 0))
		mm := strconv.FormatUint(m%60, 10)
		if len(mm) < 2 {
			mm = "0" + mm
		}
		t = strconv.FormatUint(m/60, 10) + "h" + mm + "m"
	case "mAh":
		t = sys.ZF(v, 0) + "mAh"
	case "Wh":
		t = sys.ZF(v, 1) + "Wh"
	default:
		t = sys.ZF(v, 0)
	}
	return capB(t, 24)
}

func valueStyle(e *sensors.Entry) Style {
	if !e.Value.Ok {
		return inactive()
	}
	if e.Unit == "C" {
		return tempStyle(e.Value.V)
	}
	if e.Max.Ok && e.Max.V > 0 {
		return pctStyle(some(100 * e.Value.V / e.Max.V))
	}
	return plain
}

type groupSpan struct {
	name            string
	first, n, shown int
	max             opt
	temps           bool
}

// sensorsBox: groups (cpu, gpu, soc, memory, drives, battery, fans, board,
// power, other, voltage, current) flowing down columns. When not every
// reading fits, each group shows its hottest (largest) readings and how
// many more it has.
func sensorsBox(a *App, r Rect) {
	s := &a.scr
	pv := &a.pv
	pv.wantSensors = true
	in := box(s, r, cur.CpuBox, "", "sensors")
	if in.r.w < 12 || in.r.h < 1 {
		return
	}
	if !pv.haveSensors {
		m, ok := a.loadingMsg()
		if !ok {
			m = "loading…"
		}
		in.text(max(in.r.w-ulen(m), 0)/2, in.r.h/2, ucut(m, in.r.w), plain)
		return
	}
	n := len(pv.ents)
	if n == 0 {
		in.text(0, 0, "no sensors readable on this host", inactive())
		return
	}
	ents := pv.ents
	idx := make([]int, n)
	for i := range idx {
		idx[i] = i
	}
	sort.SliceStable(idx, func(x, y int) bool {
		a, b := idx[x], idx[y]
		ga, gb := sensors.GroupRank(ents[a].Group), sensors.GroupRank(ents[b].Group)
		if ga != gb {
			return ga < gb
		}
		if ga == len(sensors.Groups) && ents[a].Group != ents[b].Group {
			return ents[a].Group < ents[b].Group
		}
		return a < b
	})
	var spans []groupSpan
	for i, e := range idx {
		g := ents[e].Group
		if len(spans) == 0 || spans[len(spans)-1].name != g {
			if len(spans) == 32 {
				break
			}
			spans = append(spans, groupSpan{name: g, first: i})
		}
		sp := &spans[len(spans)-1]
		sp.n++
		if ents[e].Value.Ok && ents[e].Unit == "C" {
			v := ents[e].Value.V
			sp.temps = true
			if sp.max.ok {
				sp.max = some(math.Max(sp.max.v, v))
			} else {
				sp.max = some(v)
			}
		}
	}
	ns := len(spans)
	ncols := max(1, min(in.r.w/24, 6))
	cw := in.r.w / ncols
	budget := ncols * in.r.h
	// too little room for a header and a reading per group: one summary
	// line per group (its hottest or largest reading)
	if budget < 2*ns {
		for gi, sp := range spans {
			cx := gi / in.r.h
			if cx >= ncols {
				break
			}
			g := in.sub(cx*cw, 0, cw-1, in.r.h)
			y := gi % in.r.h
			best := -1
			for _, e := range idx[sp.first : sp.first+sp.n] {
				if !ents[e].Value.Ok {
					continue
				}
				if sp.temps && ents[e].Unit != "C" {
					continue
				}
				if best < 0 || ents[e].Value.V > ents[best].Value.V {
					best = e
				}
			}
			g.text(0, y, sp.name, titleSt())
			cnt := " " + strconv.Itoa(sp.n)
			if ulen(sp.name)+ulen(cnt)+10 <= g.r.w {
				g.text(ulen(sp.name), y, cnt, inactive())
			}
			if best >= 0 {
				g.textR(g.r.w, y, unitText(&ents[best]), valueStyle(&ents[best]))
			}
		}
		return
	}
	// one header line per group, then entries round-robin across groups
	left := max(budget-ns, 0)
	for progress := true; left > 0 && progress; {
		progress = false
		for k := range spans {
			if left == 0 {
				break
			}
			if spans[k].shown < spans[k].n {
				spans[k].shown++
				left--
				progress = true
			}
		}
	}
	cx, cy := 0, 0
	for _, sp := range spans {
		if cx >= ncols {
			break
		}
		// a group whose header alone would end a column moves to the next
		if cy+1 >= in.r.h && sp.shown > 0 && cy > 0 {
			cx++
			cy = 0
			if cx >= ncols {
				break
			}
		}
		g := in.sub(cx*cw, 0, cw-1, in.r.h)
		g.text(0, cy, sp.name, titleSt())
		if sp.shown < sp.n {
			more := "+" + strconv.Itoa(sp.n-sp.shown)
			if sp.temps && sp.max.ok {
				more += " max " + sys.ZF(sp.max.v, 0) + "°C"
			}
			more = capB(more, 32)
			if ulen(sp.name)+1+ulen(more) <= g.r.w {
				g.textR(g.r.w, cy, more, inactive())
			}
		}
		cy++
		pick := append([]int(nil), idx[sp.first:sp.first+sp.n]...)
		if sp.shown < sp.n {
			val := func(e int) float64 {
				if ents[e].Value.Ok {
					return ents[e].Value.V
				}
				return -1e9
			}
			sort.SliceStable(pick, func(x, y int) bool { return val(pick[x]) > val(pick[y]) })
		}
		shown := 0
		for k, e := range pick {
			if shown == sp.shown {
				break
			}
			if cy >= in.r.h {
				cx++
				cy = 0
				if cx >= ncols {
					break
				}
			}
			gg := in.sub(cx*cw, 0, cw-1, in.r.h)
			ent := &ents[e]
			val := unitText(ent)
			label := ent.Label
			if privacy >= 2 {
				label = sys.FmtCut(sp.name+" "+strconv.Itoa(k+1), 32)
			}
			room := max(gg.r.w-(ulen(val)+1), 0)
			gg.text(0, cy, ucut(label, room), plain)
			gg.textR(gg.r.w, cy, val, valueStyle(ent))
			cy++
			shown++
		}
	}
}
