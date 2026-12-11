// Package sys holds small OS helpers and the text formatting rules the CLI
// and the TUI share with the Zig implementation (so output matches byte for
// byte).
package sys

import (
	"math"
	"strconv"
	"strings"
)

// shortest returns the shortest round-trip decimal digits of |v| as an
// integer mantissa m and exponent e (v = m * 10^e), with trailing zeros
// dropped. bits is 64 or 32 (f32 values are formatted through their own
// shortest form, as Zig does).
func shortest(v float64, bits int) (uint64, int) {
	var sb [32]byte
	s := strconv.AppendFloat(sb[:0], math.Abs(v), 'e', -1, bits) // "d.ddde±XX"
	m := uint64(0)
	nd := 0
	i := 0
	for ; i < len(s) && s[i] != 'e'; i++ {
		if c := s[i]; c >= '0' && c <= '9' {
			m = m*10 + uint64(c-'0')
			nd++
		}
	}
	exp := 0
	neg := false
	i++ // 'e'
	if i < len(s) && (s[i] == '+' || s[i] == '-') {
		neg = s[i] == '-'
		i++
	}
	for ; i < len(s); i++ {
		exp = exp*10 + int(s[i]-'0')
	}
	if neg {
		exp = -exp
	}
	for m != 0 && m%10 == 0 {
		m /= 10
		nd--
	}
	if m == 0 {
		return 0, 0
	}
	return m, exp - (nd - 1)
}

func decLen(v uint64) int {
	n := 1
	for v >= 10 {
		v /= 10
		n++
	}
	return n
}

func pow10ish(n uint64) bool {
	for n != 0 {
		if n%10 != 0 {
			return false
		}
		n /= 10
	}
	return true
}

// ZF formats v the way Zig's `{d}` (prec < 0) or `{d:.N}` (prec = N) does:
// the shortest round-trip digits in plain decimal notation, and for a fixed
// precision those shortest digits rounded half up.
func ZF(v float64, prec int) string {
	var b [64]byte
	return string(appendZF(b[:0], v, prec, 64))
}

// ZF32 is ZF for a value that Zig holds as an f32.
func ZF32(v float32, prec int) string {
	var b [64]byte
	return string(appendZF(b[:0], float64(v), prec, 32))
}

// AppendZF appends ZF(v, prec) to dst without allocating.
func AppendZF(dst []byte, v float64, prec int) []byte { return appendZF(dst, v, prec, 64) }

// AppendZF32 appends ZF32(v, prec) to dst without allocating.
func AppendZF32(dst []byte, v float32, prec int) []byte {
	return appendZF(dst, float64(v), prec, 32)
}

func appendZF(dst []byte, v float64, prec, bits int) []byte {
	if math.IsNaN(v) {
		if math.Signbit(v) {
			return append(dst, "-nan"...)
		}
		return append(dst, "nan"...)
	}
	if math.IsInf(v, 0) {
		if v < 0 {
			return append(dst, "-inf"...)
		}
		return append(dst, "inf"...)
	}
	neg := math.Signbit(v)
	if neg {
		dst = append(dst, '-')
	}
	// integer fast path: a whole number below 2^53 (2^24 for an f32) is its
	// own shortest form, and no precision rounds it
	a := math.Abs(v)
	lim := 0x1p53
	if bits == 32 {
		lim = 0x1p24
	}
	if a < lim && a == math.Trunc(a) {
		dst = strconv.AppendUint(dst, uint64(a), 10)
		if prec > 0 {
			dst = append(dst, '.')
			for i := 0; i < prec; i++ {
				dst = append(dst, '0')
			}
		}
		return dst
	}
	m, e := shortest(v, bits)
	olen := decLen(m)
	if prec >= 0 {
		roundDigit := 0
		if e > 0 {
			roundDigit = (olen - 1) + prec + e
		} else {
			minExp := -e
			if prec+olen > minExp {
				roundDigit = prec + olen - minExp
			}
		}
		if roundDigit < olen {
			for i := roundDigit + 1; i < olen; i++ {
				m /= 10
				e++
			}
			if m%10 >= 5 {
				m = m/10 + 1
				e++
				if pow10ish(m) {
					m /= 10
					e++
				}
			}
		}
		olen = decLen(m)
	}
	var db [24]byte
	digits := strconv.AppendUint(db[:0], m, 10)
	dp := e + olen
	switch {
	case dp <= 0:
		dst = append(dst, '0')
		return appendFrac(dst, -dp, digits[:olen], prec)
	case dp >= olen:
		dst = append(dst, digits[:olen]...)
		for i := olen; i < dp; i++ {
			dst = append(dst, '0')
		}
		if prec > 0 {
			dst = append(dst, '.')
			for i := 0; i < prec; i++ {
				dst = append(dst, '0')
			}
		}
		return dst
	default:
		dst = append(dst, digits[:dp]...)
		return appendFrac(dst, 0, digits[dp:olen], prec)
	}
}

// appendFrac appends the fraction: lead zeros, then digits; for prec >= 0
// cut or zero-padded to prec digits (no point at all for prec 0).
func appendFrac(dst []byte, lead int, digits []byte, prec int) []byte {
	if prec == 0 {
		return dst
	}
	dst = append(dst, '.')
	n := lead + len(digits)
	if prec < 0 || prec >= n {
		for i := 0; i < lead; i++ {
			dst = append(dst, '0')
		}
		dst = append(dst, digits...)
		for i := n; i < prec; i++ {
			dst = append(dst, '0')
		}
		return dst
	}
	for i := 0; i < min(lead, prec); i++ {
		dst = append(dst, '0')
	}
	if prec > lead {
		dst = append(dst, digits[:prec-lead]...)
	}
	return dst
}

// PadL left-aligns s in a field of w bytes (Zig `{s:<w}`; Zig counts bytes).
func PadL(s string, w int) string {
	if len(s) >= w {
		return s
	}
	return s + strings.Repeat(" ", w-len(s))
}

// PadR right-aligns s in a field of w bytes (Zig `{s:>w}`).
func PadR(s string, w int) string {
	if len(s) >= w {
		return s
	}
	return strings.Repeat(" ", w-len(s)) + s
}

// PadC centres s in a field of w bytes (Zig `{s:^w}`: the extra space goes right).
func PadC(s string, w int) string {
	if len(s) >= w {
		return s
	}
	p := w - len(s)
	return strings.Repeat(" ", p/2) + s + strings.Repeat(" ", (p+1)/2)
}

// HumanBytes is "512 B", "1.5 KiB", ... (sys.humanBytes).
func HumanBytes(n float64) string {
	units := [...]string{"B", "KiB", "MiB", "GiB", "TiB"}
	v := n
	i := 0
	for math.Abs(v) >= 1024 && i+1 < len(units) {
		v /= 1024
		i++
	}
	if i == 0 {
		return ZF(v, 0) + " B"
	}
	return ZF(v, 1) + " " + units[i]
}

// SatI64 converts a float to int64 without panicking: NaN is 0 and
// out-of-range values saturate (for values from another host or from disk).
func SatI64(v float64) int64 {
	if math.IsNaN(v) {
		return 0
	}
	if v >= 0x1p63 {
		return math.MaxInt64
	}
	if v <= -0x1p63 {
		return math.MinInt64
	}
	return int64(v)
}

// ClampInt converts a float to an int in [0, max] (NaN is 0).
func ClampInt(v float64, max int) int {
	if math.IsNaN(v) || v <= 0 {
		return 0
	}
	if v >= float64(max) {
		return max
	}
	return int(v)
}

// RoundI64 is Zig's @intFromFloat(@round(v)) made total: half away from zero,
// saturating.
func RoundI64(v float64) int64 { return SatI64(math.Round(v)) }
