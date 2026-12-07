package sys

import (
	"math"
	"os"
	"strconv"
	"strings"
	"testing"
)

// testdata/zfmt-zig.txt holds 4000 values printed by Zig 0.17.1 as
// bits|{d}|{d:.0}|{d:.1}|{d:.2}|{d:.3}|f32 {d}|f32 {d:.1}|f32 {d:.0}.
func TestZFMatchesZig(t *testing.T) {
	data, err := os.ReadFile("testdata/zfmt-zig.txt")
	if err != nil {
		t.Fatal(err)
	}
	bad := 0
	for _, line := range strings.Split(strings.TrimSpace(string(data)), "\n") {
		f := strings.Split(line, "|")
		bits, _ := strconv.ParseUint(f[0], 16, 64)
		v := math.Float64frombits(bits)
		v32 := float32(v)
		got := []string{ZF(v, -1), ZF(v, 0), ZF(v, 1), ZF(v, 2), ZF(v, 3), ZF32(v32, -1), ZF32(v32, 1), ZF32(v32, 0)}
		for i, g := range got {
			if g != f[i+1] {
				bad++
				if bad < 20 {
					t.Errorf("%v (%s) col %d: got %q want %q", v, f[0], i, g, f[i+1])
				}
			}
		}
	}
	if bad > 0 {
		t.Fatalf("%d mismatches", bad)
	}
}

func TestParseDuration(t *testing.T) {
	cases := map[string]int64{"7d": 7 * 86400, "90": 90, "30m": 1800, "2w": 14 * 86400, "1y": 365 * 86400}
	for s, want := range cases {
		if got, ok := ParseDuration(s); !ok || got != want {
			t.Errorf("%s: %d %v", s, got, ok)
		}
	}
	if _, ok := ParseDuration("x"); ok {
		t.Error("x parsed")
	}
	if v, ok := ParseDuration("99999999999999999y"); !ok || v != math.MaxInt64 {
		t.Error("no saturation")
	}
}
