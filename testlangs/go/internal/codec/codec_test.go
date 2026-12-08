package codec

import (
	"math"
	"math/rand/v2"
	"slices"
	"testing"
)

func roundTrip(t *testing.T, slots []int64) int {
	t.Helper()
	var s Scratch
	var out Buf
	if err := s.EncodeColumn(&out, slots); err != nil {
		t.Fatal(err)
	}
	back := make([]int64, len(slots))
	r := NewReader(out.B)
	if _, err := DecodeColumn(r, back, nil); err != nil {
		t.Fatal(err)
	}
	if r.Pos != len(out.B) {
		t.Fatalf("consumed %d of %d", r.Pos, len(out.B))
	}
	if !slices.Equal(slots, back) {
		t.Fatalf("mismatch")
	}
	return out.Len()
}

func TestZigzagVarint(t *testing.T) {
	for _, c := range []int64{0, 1, -1, 2, -2, math.MaxInt64, math.MinInt64 + 1, math.MinInt64} {
		if Unzigzag(Zigzag(c)) != c {
			t.Fatal(c)
		}
	}
	if Zigzag(-1) != 1 || Zigzag(1) != 2 {
		t.Fatal("zigzag")
	}
	var b Buf
	cases := []uint64{0, 1, 127, 128, 300, 1 << 35, math.MaxUint64}
	for _, c := range cases {
		b.Varint(c)
	}
	r := NewReader(b.B)
	for _, c := range cases {
		if v, err := r.Varint(); err != nil || v != c {
			t.Fatal(c, v, err)
		}
	}
	if _, err := r.Varint(); err == nil {
		t.Fatal("read past end")
	}
	// 11-byte and overlong 10th byte varints are corrupt
	if _, err := NewReader([]byte{0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02}).Varint(); err == nil {
		t.Fatal("accepted > 2^64")
	}
}

func TestSimple8b(t *testing.T) {
	r := rand.New(rand.NewPCG(1, 2))
	vals := make([]uint64, 1000)
	for i := range vals {
		if i%97 >= 50 {
			vals[i] = r.Uint64() >> (4 + r.IntN(60))
		}
	}
	var b Buf
	n := Simple8bEncode(&b, vals)
	out := make([]uint64, len(vals))
	if err := Simple8bDecode(NewReader(b.B), n, out); err != nil || !slices.Equal(vals, out) {
		t.Fatal("simple8b", err)
	}
}

func TestColumnModes(t *testing.T) {
	c := make([]int64, 3600)
	for i := range c {
		c[i] = 42
	}
	if roundTrip(t, c) >= 10 {
		t.Fatal("constant too big")
	}
	for i := range c {
		c[i] = Missing
	}
	if roundTrip(t, c) >= 6 {
		t.Fatal("empty too big")
	}
	for i := range c {
		c[i] = int64(i)*7 + 1000
	}
	if roundTrip(t, c) >= 150 {
		t.Fatal("ramp too big")
	}
	for i := range c {
		if i%600 < 30 {
			c[i] = Missing
		} else {
			c[i] = int64(i % 17)
		}
	}
	roundTrip(t, c)
	roundTrip(t, []int64{5})
	roundTrip(t, []int64{5, -9})
	roundTrip(t, []int64{Missing, 3})
	roundTrip(t, []int64{math.MaxInt32, math.MinInt32, 0, math.MaxInt32})
}

func TestColumnFuzz(t *testing.T) {
	r := rand.New(rand.NewPCG(0xC0FFEE, 0))
	buf := make([]int64, 4000)
	for iter := 0; iter < 400; iter++ {
		slots := buf[:1+r.IntN(len(buf))]
		style := r.IntN(5)
		amp := int64(1) << r.IntN(40)
		x := r.Int64N(2*amp+1) - amp
		for i := range slots {
			switch style {
			case 0:
				x = r.Int64N(2*amp+1) - amp
			case 1:
				x += r.Int64N(7) - 3
			case 2:
				x += 5
			case 3:
				if r.IntN(2) == 0 {
					x = 0
				} else {
					x = amp
				}
			default:
				x = r.Int64N(1<<32) - (1 << 31)
			}
			if r.IntN(100) < 3 {
				slots[i] = Missing
			} else {
				slots[i] = x
			}
		}
		roundTrip(t, slots)
	}
}

func TestDecodeGarbage(t *testing.T) {
	r := rand.New(rand.NewPCG(7, 7))
	bytes := make([]byte, 256)
	out := make([]int64, 500)
	var u []uint64
	for iter := 0; iter < 20000; iter++ {
		n := r.IntN(len(bytes))
		for i := 0; i < n; i++ {
			bytes[i] = byte(r.IntN(256))
		}
		m := 1 + r.IntN(len(out))
		u, _ = DecodeColumn(NewReader(bytes[:n]), out[:m], u)
	}
}

func FuzzDecodeColumn(f *testing.F) {
	var s Scratch
	var b Buf
	s.EncodeColumn(&b, []int64{1, 2, 3, Missing, 9, 9, 9})
	f.Add(b.B, 7)
	f.Fuzz(func(t *testing.T, data []byte, n int) {
		if n <= 0 || n > 5000 {
			return
		}
		DecodeColumn(NewReader(data), make([]int64, n), nil)
	})
}
