// Braille graphs (2x4 dots per cell) with btop-style gradients, meters and
// the graph sources they read (live rings, zoom buckets, maxima of several).
package vitals

import "core:math"

Graph_Dir :: enum {
	Up,
	Down,
}

Color_By :: enum {
	Height,
	Value,
}

Grad :: struct {
	s, m, e: Ink,
}

grad_at :: proc(g: Grad, frac_in: f64) -> Ink {
	f := roundf(clamp(frac_in, 0, 1) * 200) / 200
	a := f < 0.5 ? g.s : g.m
	b := f < 0.5 ? g.m : g.e
	k := f < 0.5 ? f * 2 : (f - 0.5) * 2
	mix :: proc(a, b: u8, k: f64) -> u8 {
		v := f64(a) + (f64(b) - f64(a)) * k
		return u8(roundf(clamp(v, 0, 255)))
	}
	return ink_rgb(mix(ink_r(a), ink_r(b), k), mix(ink_g(a), ink_g(b), k), mix(ink_b(a), ink_b(b), k))
}

DEFAULT_GRAD :: Grad{{0x77ca9b, .Rgb}, {0xcbc06c, .Rgb}, {0xdc4c4c, .Rgb}}
GRAPH_BG :: Ink{0x24262b, .Rgb}
METER_BG :: Ink{0x404040, .Rgb}

@(private = "file")
up_left := [4]u8{6, 2, 1, 0}
@(private = "file")
up_right := [4]u8{7, 5, 4, 3}

graph_cell :: proc(l, r: int, dir: Graph_Dir) -> rune {
	bits: u32 = 0
	for k in 0 ..< min(l, 4) do bits |= 1 << (dir == .Up ? up_left[k] : up_left[3 - k])
	for k in 0 ..< min(r, 4) do bits |= 1 << (dir == .Up ? up_right[k] : up_right[3 - k])
	return rune(0x2800 + bits)
}

// Dots lit (0..4h) for v against top; at least one for any positive value.
graph_level :: proc(v: f32, top: f64, h: int) -> int {
	if math.is_nan(v) do return 0
	if !(top > 0) || !(v > 0) do return 0
	dots := f64(h * 4)
	lv := int(roundf(clamp(f64(v) / top, 0, 1) * dots))
	return max(lv, 1)
}

// ---------------------------------------------------------------- sources

HIST :: 600

Hist :: struct {
	v:    [HIST]f32,
	head: int,
	len:  int,
}

hist_push :: proc(h: ^Hist, x: Maybe(f64)) {
	if y, ok := x.?; ok do h.v[h.head] = f32(y)
	else do h.v[h.head] = math.nan_f32()
	h.head = (h.head + 1) % HIST
	h.len = min(h.len + 1, HIST)
}

hist_clear :: proc(h: ^Hist) {
	h.len = 0
	h.head = 0
}

// The i-th of the last n values (NaN: missing or before the history starts).
hist_at :: proc(h: ^Hist, n, i: int) -> f32 {
	if n > h.len {
		pad := n - h.len
		if i < pad do return math.nan_f32()
		return hist_at(h, h.len, i - pad)
	}
	return h.v[(h.head + HIST - n + i) % HIST]
}

hist_max :: proc(h: ^Hist, n: int) -> f32 {
	m: f32 = 0
	k := min(n, h.len)
	for i in 0 ..< k {
		x := hist_at(h, k, i)
		if !math.is_nan(x) do m = max(m, x)
	}
	return m
}

Gsrc_Kind :: enum {
	None,
	Hist, // live ring
	Tail, // the last n values of a slice (classic zoom)
	Zoom, // zoom buckets resampled to the graph width (btop)
	Max, // maximum over several sources
}

Gsrc :: struct {
	kind: Gsrc_Kind,
	h:    ^Hist,
	z:    []f32,
	m:    ^Max_Src,
}

Max_Src :: struct {
	srcs: [8]Gsrc,
	n:    int,
}

gsrc_hist :: proc(h: ^Hist) -> Gsrc {return Gsrc{kind = .Hist, h = h}}
gsrc_tail :: proc(z: []f32) -> Gsrc {return Gsrc{kind = .Tail, z = z}}
gsrc_zoom :: proc(z: []f32) -> Gsrc {return Gsrc{kind = .Zoom, z = z}}

gsrc_at :: proc(s: Gsrc, n, i: int) -> f32 {
	switch s.kind {
	case .None:
		return math.nan_f32()
	case .Hist:
		return hist_at(s.h, n, i)
	case .Tail:
		l := len(s.z)
		if n > l {
			if i < n - l do return math.nan_f32()
			return s.z[i - (n - l)]
		}
		return s.z[l - n + i]
	case .Zoom:
		z := s.z
		if len(z) == 0 || n == 0 do return math.nan_f32()
		lo := i * len(z) / n
		hi := max(lo + 1, (i + 1) * len(z) / n)
		m := math.nan_f32()
		for x in z[lo:min(hi, len(z))] {
			if math.is_nan(x) do continue
			m = math.is_nan(m) ? x : max(x, m)
		}
		return m
	case .Max:
		out := math.nan_f32()
		for k in 0 ..< s.m.n {
			x := gsrc_at(s.m.srcs[k], n, i)
			if math.is_nan(x) do continue
			out = math.is_nan(out) ? x : max(x, out)
		}
		return out
	}
	return math.nan_f32()
}

gsrc_max :: proc(s: Gsrc, n: int) -> f64 {
	m: f64 = 0
	for i in 0 ..< n {
		x := gsrc_at(s, n, i)
		if !math.is_nan(x) do m = max(m, f64(x))
	}
	return m
}

// Max over the last n values of a slice (classic ZSrc.max).
tail_max :: proc(z: []f32, n: int) -> f32 {
	m: f32 = 0
	k := min(n, len(z))
	for x in z[len(z) - k:] do if !math.is_nan(x) do m = max(m, x)
	return m
}

// ---------------------------------------------------------------- drawing

Graph_Opts :: struct {
	top:        f64,
	dir:        Graph_Dir,
	color:      Color_By,
	grad:       Grad,
	background: bool,
	baseline:   Maybe(Ink),
}

graph_opts :: proc(top: f64 = 100, dir: Graph_Dir = .Up, color: Color_By = .Height, grad := DEFAULT_GRAD, baseline: Maybe(Ink) = nil) -> Graph_Opts {
	return Graph_Opts{top = top, dir = dir, color = color, grad = grad, baseline = baseline}
}

// Braille graph of the last 2*w values at (x, y), w x h cells.
graph_draw :: proc(s: ^Screen, x, y, w, h: int, src: Gsrc, o: Graph_Opts) {
	if w <= 0 || h <= 0 do return
	n := 2 * w
	for cx in 0 ..< w {
		vl := gsrc_at(src, n, 2 * cx)
		vr := gsrc_at(src, n, 2 * cx + 1)
		ll := graph_level(vl, o.top, h)
		lr := graph_level(vr, o.top, h)
		vmax := max(math.is_nan(vl) ? 0 : f64(vl), math.is_nan(vr) ? 0 : f64(vr))
		for r in 0 ..< h {
			base := o.dir == .Up ? (h - 1 - r) * 4 : r * 4
			fl := min(4, max(ll - base, 0))
			fr := min(4, max(lr - base, 0))
			st := Style{bg = o.background ? GRAPH_BG : Ink{}}
			if fl == 0 && fr == 0 {
				base_row := o.dir == .Up ? r == h - 1 : r == 0
				if bl, ok := o.baseline.?; ok && base_row {
					scr_put(s, x + cx, y + r, graph_cell(1, 1, o.dir), Style{fg = bl})
					continue
				}
				scr_put(s, x + cx, y + r, ' ', st)
				continue
			}
			frac: f64
			switch o.color {
			case .Height:
				frac = f64(o.dir == .Up ? h - r : r + 1) / f64(h)
			case .Value:
				frac = o.top > 0 ? vmax / o.top : 0
			}
			st.fg = grad_at(o.grad, frac)
			scr_put(s, x + cx, y + r, graph_cell(fl, fr, o.dir), st)
		}
	}
}

Meter_Opts :: struct {
	grad:    Grad,
	empty:   Ink,
	reverse: bool,
}

// A row of ■ filled to pct along the gradient.
graph_meter :: proc(s: ^Screen, x, y, w: int, pct: Maybe(f64), o: Meter_Opts) {
	v, ok := pct.?
	if !ok {
		scr_repeat(s, x, y, 0x25A0, w, Style{fg = o.empty})
		return
	}
	fw := f64(w)
	n := int(roundf(clamp(v, 0, 100) / 100 * fw))
	for i in 0 ..< w {
		pos := (f64(i) + 1) / fw
		if i < n {
			scr_put(s, x + i, y, 0x25A0, Style{fg = grad_at(o.grad, o.reverse ? 1 - pos + 1 / fw : pos)})
		} else {
			scr_put(s, x + i, y, 0x25A0, Style{fg = o.empty})
		}
	}
}

// Graph scale: 1, 2 or 5 x 10^k at or above max.
nice_top :: proc(mx: f64) -> f64 {
	if !(mx > 0) do return 1
	e := math.floor(math.log10(mx))
	p := math.pow(10.0, e)
	for m in ([4]f64{1, 2, 5, 10}) do if m * p >= mx * (1 - 1e-12) do return m * p
	return 10 * p
}
