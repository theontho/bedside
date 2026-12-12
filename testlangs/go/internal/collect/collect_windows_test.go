//go:build windows

package collect

import (
	"math"
	"strings"
	"testing"
	"time"
	"unsafe"

	"vitals/internal/codec"
	"vitals/internal/series"
	"vitals/internal/sys"
)

func TestWindowsStructSizes(t *testing.T) {
	if got := unsafe.Sizeof(sysProcessInfoStruct{}); got != 256 {
		t.Fatalf("sysProcessInfoStruct size = %d, want 256", got)
	}
	if got := unsafe.Sizeof(sysThreadInfoStruct{}); got != 80 {
		t.Fatalf("sysThreadInfoStruct size = %d, want 80", got)
	}
	if got := unsafe.Sizeof(mibIfRow2{}); got != 1352 {
		t.Fatalf("mibIfRow2 size = %d, want 1352", got)
	}
	if got := unsafe.Sizeof(diskPerformance{}); got != 88 {
		t.Fatalf("diskPerformance size = %d, want 88", got)
	}
}

func TestWindowsNamesAndLoad(t *testing.T) {
	if got := winNetName("Ethernet 2"); got != "ethernet-2" {
		t.Fatalf("winNetName = %q", got)
	}
	if got := winNetName("Wi-Fi"); got != "wi-fi" {
		t.Fatalf("winNetName = %q", got)
	}
	var l [3]float64
	for range 60 {
		winDamp(&l, 4.0, 1.0)
	}
	want := 4.0 * (1.0 - math.Exp(-1.0))
	if math.Abs(l[0]-want) > 1e-9 {
		t.Fatalf("load1 = %v, want %v", l[0], want)
	}
	if !(l[0] > l[1] && l[1] > l[2]) {
		t.Fatalf("load order = %v", l)
	}
}

func TestWindowsCollectorSampleAndInfo(t *testing.T) {
	reg := series.NewRegistry()
	col, err := New(reg)
	if err != nil {
		t.Fatal(err)
	}
	defer col.Close()

	var s series.Sample
	s.Reset(reg.Count(), sys.Now())
	if err := col.Sample(&s); err != nil {
		t.Fatal(err)
	}
	time.Sleep(50 * time.Millisecond)
	s.Reset(reg.Count(), sys.Now())
	if err := col.Sample(&s); err != nil {
		t.Fatal(err)
	}

	var info codec.Buf
	col.Info(&info)
	if !strings.Contains(string(info.B), "os=windows\n") {
		t.Fatalf("missing os=windows in info: %q", string(info.B))
	}
	if id, ok := reg.Find("mem.total"); !ok || s.Vals[id] <= 0 {
		t.Fatalf("mem.total not populated: ok=%v", ok)
	}
	if id, ok := reg.Find("cpu"); !ok || s.Vals[id] == series.Missing {
		t.Fatalf("cpu not populated on second sample: ok=%v", ok)
	}

	ps := NewProcScanner()
	ps.Scan(sys.MonoNs(), 0, false)
	if len(ps.list) == 0 {
		t.Fatal("ProcScanner returned 0 processes")
	}
}
