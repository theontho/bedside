//go:build linux

package collect

import (
	"fmt"
	"math"
	"os"
	"path/filepath"
	"testing"

	"vitals/internal/codec"
	"vitals/internal/procs"
)

func fakeProcFile(t *testing.T, root string, pid int, name, text string) {
	t.Helper()
	dir := filepath.Join(root, fmt.Sprint(pid))
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, name), []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
}

func fakeProc(t *testing.T, root string, pid int, ticks, start, rd uint64) {
	fakeProcFile(t, root, pid, "stat", fmt.Sprintf("%d (x y) S 1 1 1 0 -1 0 0 0 0 0 %d 0 0 0 20 0 1 0 %d 100 25 0\n", pid, ticks, start))
	fakeProcFile(t, root, pid, "io", fmt.Sprintf("rchar: 1\nread_bytes: %d\nwrite_bytes: 0\n", rd))
}

func fakeStatOnly(t *testing.T, root string, pid int) {
	fakeProcFile(t, root, pid, "stat", fmt.Sprintf("%d (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 %d 100 25 0\n", pid, pid))
}

func findProc(s *ProcScanner, pid int32) *procs.Proc {
	for i := range s.list {
		if s.list[i].Pid == pid {
			return &s.list[i]
		}
	}
	return nil
}

// Zig's "Linux fake proc root: the period follows the process count; rates
// over the elapsed time" (zig-fixes3).
func TestProcScanPeriodFakeRoot(t *testing.T) {
	root := t.TempDir()
	fakeProc(t, root, 100, 1000, 77, 0)
	fakeProc(t, root, 200, 500, 88, 0)
	// 1,148 idle processes: 1,150 in all
	for i := 0; i < 1148; i++ {
		fakeStatOnly(t, root, 1000+i)
	}
	s := newProcScannerAt(root)
	defer s.Reset()
	const ms = uint64(1_000_000)
	if s.PeriodNs != procs.PeriodSmallNs {
		t.Fatal(s.PeriodNs)
	}
	s.Scan(1000*ms, 10, true)
	if len(s.list) != 1150 {
		t.Fatal(len(s.list))
	}
	// above 1,100: 4 s, but the scan after a first reading comes at 2 s
	if s.PeriodNs != procs.PeriodLargeNs || s.PeriodNow() != procs.PeriodSmallNs {
		t.Fatal(s.PeriodNs, s.PeriodNow())
	}
	if s.Due(2900*ms, 0) || !s.Due(3000*ms, 0) {
		t.Fatal("due at 2 s")
	}
	s.Scan(3000*ms, 10, true)
	if s.PeriodNow() != procs.PeriodLargeNs {
		t.Fatal(s.PeriodNow())
	}
	if s.Due(6900*ms, 0) || !s.Due(6900*ms, 100*ms) || !s.Due(7000*ms, 0) {
		t.Fatal("due at 4 s")
	}
	var b codec.Buf
	s.Write(&b, ProcOpts{N: 1})
	if h, _ := procs.Parse(string(b.B), 1); h.Interval != 4 || h.Procs != 1150 {
		t.Fatal(string(b.B))
	}

	// 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
	// too; package power over the window is 12 W: rates are per second of
	// the 4 s, not of 2 s
	fakeProc(t, root, 100, 1200, 77, 8192)
	fakeProc(t, root, 200, 700, 88, 0)
	s.Scan(7000*ms, 12, true)
	p := findProc(s, 100)
	if math.Abs(s.windowS-4) > 1e-9 || math.Abs(p.CPU.V-50) > 0.001 || p.Rd.V != 2048 || math.Abs(p.Watts.V-6) > 0.001 {
		t.Fatal(s.windowS, *p)
	}
	if q := findProc(s, 200); math.Abs(q.Watts.V-6) > 0.001 {
		t.Fatal(*q)
	}
	if q := findProc(s, 1000); !q.CPU.Ok || q.CPU.V != 0 {
		t.Fatal(*q)
	}

	rm := func(from, to int) {
		for i := from; i < to; i++ {
			if err := os.RemoveAll(filepath.Join(root, fmt.Sprint(1000+i))); err != nil {
				t.Fatal(err)
			}
		}
	}
	// down to 950 (between the thresholds): stays at 4 s
	rm(948, 1148)
	s.Scan(11000*ms, 10, true)
	if len(s.list) != 950 || s.PeriodNs != procs.PeriodLargeNs {
		t.Fatal(len(s.list), s.PeriodNs)
	}
	// below 900: back to 2 s
	rm(848, 948)
	s.Scan(15000*ms, 10, true)
	if len(s.list) != 850 || s.PeriodNs != procs.PeriodSmallNs {
		t.Fatal(len(s.list), s.PeriodNs)
	}
	// up to 1,050 (between): stays at 2 s
	for i := 848; i < 1048; i++ {
		fakeStatOnly(t, root, 1000+i)
	}
	s.Scan(17000*ms, 10, true)
	if len(s.list) != 1050 || s.PeriodNs != procs.PeriodSmallNs {
		t.Fatal(len(s.list), s.PeriodNs)
	}
	// a pause keeps the period (it follows the host) but needs a new window
	s.Reset()
	if !s.Due(17001*ms, 0) || s.PeriodNow() != procs.PeriodSmallNs {
		t.Fatal("after reset")
	}
}
