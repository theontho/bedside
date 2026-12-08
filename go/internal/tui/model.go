package tui

import (
	"math"
	"strconv"
	"strings"
	"unicode/utf8"

	"vitals/internal/series"
	"vitals/internal/sys"
)

const histN = 600

var blocks = [9]rune{' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588}

// privacy: 0 off; 1 hides host names and addresses; 2 also hardware names.
var privacy = 0

func pctColor(p opt) Style {
	if !p.ok {
		return dimSt
	}
	if p.v >= 85 {
		return fgc(ColRed)
	}
	if p.v >= 60 {
		return fgc(ColYellow)
	}
	return fgc(ColGreen)
}

// human is a compact binary size: 7.1G, 512M, 660B.
func human(nIn float64, suffix string) string {
	n := nIn
	units := [...]string{"B", "K", "M", "G", "T"}
	for i, u := range units {
		if math.Abs(n) < 1000 || i == len(units)-1 {
			if i == 0 {
				return sys.ZF(n, 0) + "B" + suffix
			}
			if math.Abs(n) < 100 {
				return sys.ZF(n, 1) + u + suffix
			}
			return sys.ZF(n, 0) + u + suffix
		}
		n /= 1024
	}
	return "?"
}

func wattsStr(w float64) string {
	if w < 10 {
		return sys.ZF(w, 1) + "W"
	}
	return sys.ZF(w, 0) + "W"
}

// ulen counts codepoints (bytes when the text is not valid UTF-8).
func ulen(s string) int {
	if !utf8.ValidString(s) {
		return len(s)
	}
	return utf8.RuneCountInString(s)
}

// ucut is the first n codepoints of s (Zig's tui.ucut: lead bytes decide the
// length, invalid bytes count one each, a sequence cut short is dropped).
func ucut(s string, n int) string {
	k, i := 0, 0
	for i < len(s) && k < n {
		l := 1
		switch c := s[i]; {
		case c < 0x80:
		case c&0xE0 == 0xC0:
			l = 2
		case c&0xF0 == 0xE0:
			l = 3
		case c&0xF8 == 0xF0:
			l = 4
		}
		if i+l > len(s) {
			break
		}
		i += l
		k++
	}
	return s[:i]
}

// vpnLabel is the tailnet interface's traffic label: "vpn" at privacy 2,
// which hides interface names (and so the VPN product).
func vpnLabel() string {
	if privacy >= 2 {
		return "vpn"
	}
	return "tailscale"
}

// masked is real, or "prefix N" when privacy is at least level.
func masked(level int, prefix string, n int, real string) string {
	if privacy < level {
		return real
	}
	return prefix + strconv.Itoa(n)
}

// zParseFloat is Zig's std.fmt.parseFloat (underscores between digits,
// hex without an exponent).
func zParseFloat(s string) (float64, bool) {
	if strings.IndexByte(s, '_') >= 0 {
		var b strings.Builder
		for i := 0; i < len(s); i++ {
			if s[i] == '_' {
				if i == 0 || i == len(s)-1 || !isHexDigit(s[i-1]) || !isHexDigit(s[i+1]) {
					return 0, false
				}
				continue
			}
			b.WriteByte(s[i])
		}
		s = b.String()
	}
	t := strings.TrimLeft(s, "+-")
	if len(t) > 2 && t[0] == '0' && (t[1] == 'x' || t[1] == 'X') && !strings.ContainsAny(t, "pP") {
		s += "p0"
	}
	v, err := strconv.ParseFloat(s, 64)
	if err != nil {
		if ne, ok := err.(*strconv.NumError); !ok || ne.Err != strconv.ErrRange {
			return 0, false
		}
	}
	return v, true
}

func isHexDigit(c byte) bool {
	return c >= '0' && c <= '9' || c >= 'a' && c <= 'f' || c >= 'A' && c <= 'F'
}

func isDigit(c byte) bool { return c >= '0' && c <= '9' }

// satSub is a - b saturated (Zig would panic on overflow).
func satSub(a, b int64) int64 {
	r := a - b
	if (b < 0 && r < a) || (b > 0 && r > a) {
		if b < 0 {
			return math.MaxInt64
		}
		return math.MinInt64
	}
	return r
}

func satAdd(a, b int64) int64 {
	if b == math.MinInt64 {
		return satSub(satSub(a, -(b+1)), 1)
	}
	return satSub(a, -b)
}

// ---------------------------------------------------------------- lookups

type looker interface {
	get(name string) opt
}

// Hist is a ring of the last histN values (NaN = missing).
type Hist struct {
	v    [histN]float32
	head int
	n    int
}

func (h *Hist) push(x opt) {
	if x.ok {
		h.v[h.head] = float32(x.v)
	} else {
		h.v[h.head] = float32(math.NaN())
	}
	h.head = (h.head + 1) % histN
	h.n = min(h.n+1, histN)
}

func (h *Hist) clear() { h.n, h.head = 0, 0 }

func (h *Hist) At(n, i int) (float32, bool) {
	if n > h.n {
		pad := n - h.n
		if i < pad {
			return 0, false
		}
		i -= pad
		n = h.n
	}
	x := h.v[(h.head+histN-n+i)%histN]
	if x != x {
		return 0, false
	}
	return x, true
}

func (h *Hist) max(n int) float32 {
	var m float32
	k := min(n, h.n)
	for i := 0; i < k; i++ {
		if x, ok := h.At(k, i); ok {
			m = float32(zmax(float64(m), float64(x)))
		}
	}
	return m
}

// Tracks: per-series history for the btop view.
type Tracks struct {
	names []string
	hist  []*Hist
	z     [][]float32
	m     map[string]int
}

func newTracks() *Tracks { return &Tracks{m: map[string]int{}} }

func (t *Tracks) clear() {
	t.names = nil
	t.hist = nil
	t.z = nil
	t.m = map[string]int{}
}

func trackWanted(name string) bool {
	sw := strings.HasPrefix
	ew := strings.HasSuffix
	if sw(name, "c.") && len(name) > 2 && isDigit(name[2]) {
		return true
	}
	if sw(name, "d.") && ew(name, ".u") {
		return true
	}
	if sw(name, "t.c.") || name == "t.cpu" {
		return true
	}
	if len(name) > 2 && (name[0] == 'g' || name[0] == 'm') && isDigit(name[1]) && ew(name, ".t") {
		return true
	}
	if len(name) > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && isDigit(name[1]) &&
		(ew(name, ".mem") || ew(name, ".vram") || ew(name, ".gtt")) {
		return true
	}
	switch name {
	case "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used":
		return true
	}
	return false
}

func (t *Tracks) sync(names []string) {
	for _, name := range names {
		if !trackWanted(name) {
			continue
		}
		if _, ok := t.m[name]; ok {
			continue
		}
		t.names = append(t.names, name)
		t.hist = append(t.hist, &Hist{})
		t.z = append(t.z, nil)
		t.m[name] = len(t.names) - 1
	}
}

func (t *Tracks) push(look looker) {
	for i, n := range t.names {
		t.hist[i].push(look.get(n))
	}
}

func (t *Tracks) find(name string) (int, bool) {
	i, ok := t.m[name]
	return i, ok
}

const maxGpus = 4

// Dir maps names to indices for the current series directory.
type Dir struct {
	names  []string
	scales []uint32
	vals   []int64
	m      map[string]int
}

func newDir() *Dir { return &Dir{m: map[string]int{}} }

func (d *Dir) reset(n int) {
	d.names = make([]string, n)
	d.scales = make([]uint32, n)
	d.vals = make([]int64, n)
	for i := range d.vals {
		d.vals[i] = series.Missing
	}
	d.m = make(map[string]int, n)
}

func (d *Dir) set(i int, name string, scale uint32) {
	d.names[i] = name
	if scale == 0 {
		scale = 1
	}
	d.scales[i] = scale
	d.m[name] = i
}

// keep only the first n entries (a directory frame cut short).
func (d *Dir) keep(n int) {
	for _, nm := range d.names[n:] {
		if i, ok := d.m[nm]; ok && i >= n {
			delete(d.m, nm)
		}
	}
	d.names, d.scales, d.vals = d.names[:n], d.scales[:n], d.vals[:n]
}

func (d *Dir) get(name string) opt {
	i, ok := d.m[name]
	if !ok {
		return none
	}
	v := d.vals[i]
	if v == series.Missing {
		return none
	}
	return some(float64(v) / float64(d.scales[i]))
}

func (d *Dir) has(name string) bool {
	_, ok := d.m[name]
	return ok
}

// Info is key=value text from the daemon or local collector.
type Info struct{ text string }

func (i *Info) set(text []byte) {
	if len(text) > 8192 {
		text = text[:8192]
	}
	i.text = string(text)
}

func (i *Info) get(key string) (string, bool) {
	s := i.text
	for {
		line := s
		nl := strings.IndexByte(s, '\n')
		if nl >= 0 {
			line = s[:nl]
		}
		if eq := strings.IndexByte(line, '='); eq >= 0 && line[:eq] == key {
			return line[eq+1:], true
		}
		if nl < 0 {
			return "", false
		}
		s = s[nl+1:]
	}
}

func (i *Info) getOr(key, d string) string {
	if v, ok := i.get(key); ok {
		return v
	}
	return d
}

func (i *Info) num(key string) opt {
	s, ok := i.get(key)
	if !ok {
		return none
	}
	v, ok := zParseFloat(s)
	if !ok || math.IsInf(v, 0) || math.IsNaN(v) {
		return none
	}
	return some(v)
}

func (i *Info) lines() []string { return strings.Split(i.text, "\n") }

// Derived values used by panels and graphs.
type Derived struct {
	cpu    opt
	gpu    [maxGpus]opt
	watts  opt
	ram    opt
	rx, tx opt
}

type PowerPart struct {
	label    string
	w, limit opt
}

type Power struct {
	total opt
	label string
	parts []PowerPart
	note  string
}

func (p *Power) add(label string, w, limit opt) {
	if len(p.parts) < 8 {
		p.parts = append(p.parts, PowerPart{label, w, limit})
	}
}

type GpuKind int

const (
	gpuNvidia GpuKind = iota
	gpuAmd
	gpuApple
)

type GpuDesc struct {
	prefix string
	kind   GpuKind
	name   string
}

// gpusOf lists "gpu.<prefix>=<name>" info lines (at most maxGpus).
func gpusOf(info *Info) []GpuDesc {
	var out []GpuDesc
	for _, line := range info.lines() {
		if !strings.HasPrefix(line, "gpu.") {
			continue
		}
		eq := strings.IndexByte(line, '=')
		if eq < 0 {
			continue
		}
		if len(out) == maxGpus {
			break
		}
		pre := line[4:eq]
		if pre == "" {
			continue // Zig indexes pre[0] here and panics
		}
		g := GpuDesc{kind: gpuApple, name: line[eq+1:]}
		if pre[0] == 'g' {
			g.kind = gpuNvidia
		} else if pre[0] == 'a' {
			g.kind = gpuAmd
		}
		if len(pre) > 8 {
			pre = pre[:8]
		}
		g.prefix = pre
		out = append(out, g)
	}
	return out
}

// powerOf is the power breakdown from a host's info and a lookup.
func powerOf(info *Info, look looker) Power {
	var p Power
	if sysw := look.get("p.sys"); sysw.ok {
		p.add("CPU", look.get("p.cpu"), none)
		p.add("GPU", look.get("p.gpu"), none)
		if a := look.get("p.ane"); a.ok && a.v > 0.05 {
			p.add("ANE", a, none)
		}
		if a := look.get("p.dram"); a.ok {
			p.add("DRAM", a, none)
		}
		if a := look.get("p.display"); a.ok && a.v > 0.05 {
			p.add("Display", a, none)
		}
		known := 0.0
		for _, pt := range p.parts {
			known += pt.w.or(0)
		}
		if sysw.v-known > 0.05 {
			p.add("Other", some(sysw.v-known), none)
		}
		p.total = sysw
		p.label = "whole Mac"
		return p
	}
	if apu := look.get("p.apu"); apu.ok {
		gfx := look.get("p.apu.gfx")
		p.add("CPU", look.get("p.apu.cpu"), none)
		if gfx.ok {
			p.add("GPU", gfx, none)
			p.add("SoC", look.get("p.apu.soc"), none)
		} else {
			p.add("GPU+SoC", look.get("p.apu.soc"), none)
		}
		p.total = apu
		p.label = "chip"
		return p
	}
	if cpuw := look.get("p.cpu"); cpuw.ok {
		p.add("CPU", cpuw, none)
		p.add("GPU", look.get("p.gpu"), none)
		p.total = some(cpuw.v + look.get("p.gpu").or(0) + look.get("p.ane").or(0))
		p.label = "chip"
		return p
	}
	pkg := look.get("p.pkg")
	p.add("CPU", pkg, none)
	gsum := 0.0
	ng := 0
	for _, g := range gpusOf(info) {
		w := look.get(g.prefix + ".pw")
		lim := look.get(g.prefix + ".pl")
		p.add("GPU", w, lim)
		if w.ok {
			gsum += w.v
			ng++
		}
	}
	if pkg.ok && ng > 0 {
		p.total = some(pkg.v + gsum)
		p.label = "CPU+GPU"
	} else if ng > 0 {
		p.total = some(gsum)
		p.label = "GPU only"
		p.note = info.getOr("note.rapl", "CPU power: RAPL is root-only (install vitals-rapl)")
	} else if pkg.ok {
		p.total = pkg
		p.label = "CPU"
	}
	return p
}

// ---------------------------------------------------------------- layout

type LayoutKey struct{ w, h, host, np, ng, style int }

// Layout is the sticky classic panel layout.
type Layout struct {
	valid bool
	key   LayoutKey
	gh    int
	side  [16]int
}

type measurer func(gh int, heights []int) int

func sumInts(h []int) int {
	t := 0
	for _, x := range h {
		t += x
	}
	return t
}

func twoColHeight(h []int) int {
	hl, hr := 0, 0
	for _, x := range h {
		if hl <= hr {
			hl += x
		} else {
			hr += x
		}
	}
	return max(hl, hr)
}

func (l *Layout) plan(key LayoutKey, rows, ncol int, measure measurer, heights []int) int {
	if l.valid && l.key == key {
		gh := l.gh
		for {
			np := measure(gh, heights)
			if np != key.np {
				break
			}
			if l.body(heights[:np], ncol)+2 <= rows {
				l.gh = gh
				return np
			}
			if gh == 0 {
				break
			}
			gh--
		}
	}
	gh := min(max(rows/3, 8), 30)
	np := 0
	for {
		np = measure(gh, heights)
		b := twoColHeight(heights[:np])
		if ncol == 1 {
			b = sumInts(heights[:np])
		}
		if b+2 <= rows || gh == 0 {
			break
		}
		gh--
	}
	hl, hr := 0, 0
	for i, x := range heights[:np] {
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

func (l *Layout) body(h []int, ncol int) int {
	var t [2]int
	for i, x := range h {
		if ncol == 1 {
			t[0] += x
		} else {
			t[l.side[i]] += x
		}
	}
	return max(t[0], t[1])
}

// sysMono is the clock loadingMsg reads (tests move it forward).
var sysMono = sys.MonoNs
