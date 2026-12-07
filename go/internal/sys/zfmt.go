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
	s := strconv.FormatFloat(math.Abs(v), 'e', -1, bits) // "d.ddde±XX"
	ePos := strings.IndexByte(s, 'e')
	exp, _ := strconv.Atoi(s[ePos+1:])
	var m uint64
	nd := 0
	for i := 0; i < ePos; i++ {
		if c := s[i]; c >= '0' && c <= '9' {
			m = m*10 + uint64(c-'0')
			nd++
		}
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
func ZF(v float64, prec int) string { return zfmt(v, prec, 64) }

// ZF32 is ZF for a value that Zig holds as an f32.
func ZF32(v float32, prec int) string { return zfmt(float64(v), prec, 32) }

func zfmt(v float64, prec, bits int) string {
	if math.IsNaN(v) {
		if math.Signbit(v) {
			return "-nan"
		}
		return "nan"
	}
	if math.IsInf(v, 0) {
		if v < 0 {
			return "-inf"
		}
		return "inf"
	}
	neg := math.Signbit(v)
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
	digits := strconv.FormatUint(m, 10)
	var b strings.Builder
	if neg {
		b.WriteByte('-')
	}
	dp := e + olen
	switch {
	case dp <= 0:
		b.WriteString("0.")
		dpi := b.Len()
		for i := 0; i < -dp; i++ {
			b.WriteByte('0')
		}
		b.WriteString(digits[:olen])
		if prec >= 0 {
			s := b.String()
			for i := len(s) - dpi; i < prec; i++ {
				s += "0"
			}
			end := dpi + prec
			if prec == 0 {
				end--
			}
			return s[:end]
		}
	case dp >= olen:
		b.WriteString(digits[:olen])
		for i := olen; i < dp; i++ {
			b.WriteByte('0')
		}
		if prec > 0 {
			b.WriteByte('.')
			for i := 0; i < prec; i++ {
				b.WriteByte('0')
			}
		}
	default:
		b.WriteString(digits[:dp])
		b.WriteByte('.')
		dpi := b.Len()
		b.WriteString(digits[dp:olen])
		if prec >= 0 {
			s := b.String()
			for i := olen - dp; i < prec; i++ {
				s += "0"
			}
			end := dpi + prec
			if prec == 0 {
				end--
			}
			return s[:end]
		}
	}
	return b.String()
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
