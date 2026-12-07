//go:build linux

package collect

import (
	"fmt"
	"os"
	"sort"
	"strings"
	"testing"
	"time"

	"vitals/internal/codec"
	"vitals/internal/series"
)

// TestBenchSample mirrors `vitals bench-sample` (run with VITALS_BENCH=N).
func TestBenchSample(t *testing.T) {
	nstr := os.Getenv("VITALS_BENCH")
	if nstr == "" {
		t.Skip("set VITALS_BENCH=N")
	}
	var n int
	fmt.Sscan(nstr, &n)
	reg := series.NewRegistry()
	col, err := New(reg)
	if err != nil {
		t.Fatal(err)
	}
	defer col.Close()
	var s series.Sample
	s.Reset(reg.Count(), time.Now().Unix())
	col.Sample(&s)
	ProfileEnabled = true
	for i := 0; i < n; i++ {
		time.Sleep(100 * time.Millisecond)
		s.Reset(reg.Count(), time.Now().Unix())
		col.Sample(&s)
	}
	var out []string
	for i, sr := range reg.List {
		v := s.Get(uint32(i))
		if v == series.Missing {
			out = append(out, sr.Name+"=-")
		} else {
			out = append(out, fmt.Sprintf("%s=%d/%d", sr.Name, v, sr.Scale))
		}
	}
	fmt.Printf("%d series\n%s\n", reg.Count(), strings.Join(out, "  "))
	var b codec.Buf
	col.Info(&b)
	fmt.Printf("INFO\n%s", b.B)
	names, ns := col.(*Linux).Profile()
	for i := range names {
		fmt.Printf("  %-9s %d us\n", names[i], ns[i]/uint64(n)/1000)
	}
	sorted := append([]string(nil), out...)
	sort.Strings(sorted)
}
