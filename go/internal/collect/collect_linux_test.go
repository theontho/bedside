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

func TestRaplHelperReplyCoreMax(t *testing.T) {
	// Zig regression: once pkg max was known its token was not consumed, so
	// the next reply set core max to the pkg max
	var mx [2]uint64
	e, ok := parseHelperReply("100 - 262143328850 -", false, &mx)
	if e[0] != 100 || !ok[0] || ok[1] || mx != [2]uint64{262143328850, 0} {
		t.Fatal(e, ok, mx)
	}
	e, _ = parseHelperReply("200 - 262143328850 -", false, &mx)
	if e[0] != 200 || mx != [2]uint64{262143328850, 0} {
		t.Fatal(e, mx)
	}
	mx = [2]uint64{}
	e, ok = parseHelperReply("5 7 1000 2000", false, &mx)
	if e[1] != 7 || !ok[1] || mx != [2]uint64{1000, 2000} {
		t.Fatal(e, mx)
	}
	mx = [2]uint64{}
	e, _ = parseHelperReply("5", true, &mx)
	if e[0] != 5 || mx != [2]uint64{} {
		t.Fatal(e, mx)
	}
}

func TestMapsPathKeepsSpaces(t *testing.T) {
	l := []byte("7f0000000000-7f0000001000 r-xp 00000000 08:01 1234    /opt/my dir/libnvidia-ml.so.1")
	if string(mapsPath(l)) != "/opt/my dir/libnvidia-ml.so.1" {
		t.Fatal(string(mapsPath(l)))
	}
	if string(mapsPath([]byte("7f0000000000-7f0000001000 rw-p 00000000 00:00 0"))) != "" {
		t.Fatal("anonymous")
	}
}
