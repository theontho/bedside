package store

import "math/bits"

// int128 is the two's-complement 128-bit accumulator Zig's bucketize uses
// (an i128 sum), so means of huge values round exactly as in Zig.
type int128 struct {
	hi int64
	lo uint64
}

func (a *int128) add(v int64) {
	var c uint64
	a.lo, c = bits.Add64(a.lo, uint64(v), 0)
	ext := int64(0)
	if v < 0 {
		ext = -1
	}
	a.hi = a.hi + ext + int64(c)
}

func (a int128) neg() int128 {
	lo, b := bits.Sub64(0, a.lo, 0)
	hi := -a.hi - int64(b)
	return int128{hi, lo}
}

// avgHalfUp returns floor((2*sum + n) / (2*n)) for n > 0.
func (a int128) avgHalfUp(n int64) int64 {
	// x = 2*sum + n
	x := int128{a.hi<<1 | int64(a.lo>>63), a.lo << 1}
	x.add(n)
	d := uint64(2 * n)
	negative := x.hi < 0
	if negative {
		x = x.neg()
	}
	h := uint64(x.hi)
	q1, r1 := h/d, h%d
	q0, r := bits.Div64(r1, x.lo, d)
	_ = q1 // the mean fits in 64 bits
	if negative {
		q := q0
		if r != 0 {
			q++
		}
		return -int64(q)
	}
	return int64(q0)
}
