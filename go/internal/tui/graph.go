package tui

import "math"

// Zig's @min/@max on floats return the non-NaN operand.
func zmin(a, b float64) float64 {
	if math.IsNaN(a) {
		return b
	}
	if math.IsNaN(b) {
		return a
	}
	return math.Min(a, b)
}
func zmax(a, b float64) float64 {
	if math.IsNaN(a) {
		return b
	}
	if math.IsNaN(b) {
		return a
	}
	return math.Max(a, b)
}

// zclamp is std.math.clamp: @max(lo, @min(v, hi)).
func zclamp(v, lo, hi float64) float64 { return zmax(lo, zmin(v, hi)) }

// roundU converts a non-negative bounded float (already clamped) to int.
func roundU(v float64) int { return int(math.Round(v)) }

type gdir int

const (
	dirUp gdir = iota
	dirDown
)

type colorBy int

const (
	byHeight colorBy = iota
	byValue
)

// Grad is a three-stop colour gradient.
type Grad struct{ S, M, E Ink }

func (g Grad) At(fracIn float64) Ink {
	f := math.Round(zclamp(fracIn, 0, 1)*200) / 200
	a, b, k := g.S, g.M, f*2
	if f >= 0.5 {
		a, b, k = g.M, g.E, (f-0.5)*2
	}
	return InkRGB(mix(a.R8(), b.R8(), k), mix(a.G8(), b.G8(), k), mix(a.B8(), b.B8(), k))
}

func mix(a, b uint8, k float64) uint8 {
	v := float64(a) + (float64(b)-float64(a))*k
	return uint8(roundU(zclamp(v, 0, 255)))
}

var defaultGrad = Grad{InkRGB(0x77, 0xca, 0x9b), InkRGB(0xcb, 0xc0, 0x6c), InkRGB(0xdc, 0x4c, 0x4c)}

func gradient(frac float64) Ink { return defaultGrad.At(frac) }

var (
	graphBg    = InkRGB(0x24, 0x26, 0x2b)
	meterBgInk = InkRGB(0x40, 0x40, 0x40)
)

var upLeft = [4]uint{6, 2, 1, 0}
var upRight = [4]uint{7, 5, 4, 3}

func cell(l, r int, d gdir) rune {
	var bits uint
	for k := 0; k < min(l, 4); k++ {
		if d == dirUp {
			bits |= 1 << upLeft[k]
		} else {
			bits |= 1 << upLeft[3-k]
		}
	}
	for k := 0; k < min(r, 4); k++ {
		if d == dirUp {
			bits |= 1 << upRight[k]
		} else {
			bits |= 1 << upRight[3-k]
		}
	}
	return rune(0x2800 + bits)
}

// Source is a graph source: At(n, i) is sample i (0 = oldest) of the last n.
type Source interface {
	At(n, i int) (float32, bool)
}

func level(x float32, ok bool, top float64, h int) int {
	if !ok {
		return 0
	}
	if !(top > 0) || !(x > 0) {
		return 0
	}
	dots := float64(h * 4)
	lv := roundU(zclamp(float64(x)/top, 0, 1) * dots)
	return max(lv, 1)
}

type gopts struct {
	top        float64
	dir        gdir
	color      colorBy
	grad       Grad
	background bool
	baseline   *Ink
}

func gopt() gopts { return gopts{top: 100, grad: defaultGrad} }

func inkp(k Ink) *Ink { return &k }

// gdraw draws the last 2w samples of src into the w×h cells at (x, y).
func gdraw(s *Screen, x, y, w, h int, src Source, o gopts) {
	if w <= 0 || h <= 0 {
		return
	}
	n := 2 * w
	for cx := 0; cx < w; cx++ {
		vl, okl := src.At(n, 2*cx)
		vr, okr := src.At(n, 2*cx+1)
		ll := level(vl, okl, o.top, h)
		lr := level(vr, okr, o.top, h)
		a, b := 0.0, 0.0
		if okl {
			a = float64(vl)
		}
		if okr {
			b = float64(vr)
		}
		vmax := zmax(a, b)
		for r := 0; r < h; r++ {
			base := r * 4
			if o.dir == dirUp {
				base = (h - 1 - r) * 4
			}
			fl := min(4, max(0, ll-base))
			fr := min(4, max(0, lr-base))
			var sty Style
			if o.background {
				sty.Bg = graphBg
			}
			if fl == 0 && fr == 0 {
				baseRow := r == 0
				if o.dir == dirUp {
					baseRow = r == h-1
				}
				if o.baseline != nil && baseRow {
					s.Put(x+cx, y+r, cell(1, 1, o.dir), Style{Fg: *o.baseline})
					continue
				}
				s.Put(x+cx, y+r, ' ', sty)
				continue
			}
			var frac float64
			if o.color == byHeight {
				if o.dir == dirUp {
					frac = float64(h-r) / float64(h)
				} else {
					frac = float64(r+1) / float64(h)
				}
			} else if o.top > 0 {
				frac = vmax / o.top
			}
			sty.Fg = o.grad.At(frac)
			s.Put(x+cx, y+r, cell(fl, fr, o.dir), sty)
		}
	}
}

type mopts struct {
	grad    Grad
	empty   Ink
	reverse bool
}

// gmeter is a one-row gradient meter of w cells for pct (0..100).
func gmeter(s *Screen, x, y, w int, pct float64, ok bool, o mopts) {
	if !ok {
		s.Repeat(x, y, 0x25A0, w, Style{Fg: o.empty})
		return
	}
	fw := float64(w)
	n := roundU(zclamp(pct, 0, 100) / 100 * fw)
	for i := 0; i < w; i++ {
		pos := (float64(i) + 1) / fw
		if i < n {
			f := pos
			if o.reverse {
				f = 1 - pos + 1/fw
			}
			s.Put(x+i, y, 0x25A0, Style{Fg: o.grad.At(f)})
		} else {
			s.Put(x+i, y, 0x25A0, Style{Fg: o.empty})
		}
	}
}

// niceTop rounds a positive maximum up to 1, 2 or 5 × 10^k.
func niceTop(mx float64) float64 {
	if !(mx > 0) {
		return 1
	}
	e := math.Floor(math.Log10(mx))
	p := math.Pow(10, e)
	for _, m := range [...]float64{1, 2, 5, 10} {
		if m*p >= mx*(1-1e-12) {
			return m * p
		}
	}
	return 10 * p
}

// Slice is a slice of samples as a source (NaN = missing).
type Slice []float32

func (z Slice) At(n, i int) (float32, bool) {
	l := len(z)
	if n > l {
		if i < n-l {
			return 0, false
		}
		i -= n - l
		n = l
	}
	x := z[l-n+i]
	if x != x {
		return 0, false
	}
	return x, true
}
