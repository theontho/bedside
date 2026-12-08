package jobs

import (
	"os"
	"strings"
	"testing"
	"time"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
)

func TestProcessTreeReapedChildrenCountedOnce(t *testing.T) {
	u := map[int32]procUsage{}
	read := func(pid int32) (procUsage, bool) { x, ok := u[pid]; return x, ok }
	sorted := func(p ...procEntry) []procEntry { sortProcEntries(p); return p }
	var tr procTree
	// root 10 -> child 11 -> grandchild 12; 99 is unrelated
	p1 := sorted(procEntry{99, 1, 1}, procEntry{10, 1, 5}, procEntry{11, 10, 6}, procEntry{12, 11, 7})
	u[99] = procUsage{u: 1000}
	u[10] = procUsage{u: 100, mem: 1}
	u[11] = procUsage{u: 200, s: 20, rd: 5, mem: 2}
	u[12] = procUsage{u: 300, e: 7, mem: 4, hasE: true}
	if !tr.sample(p1, 10, 5, read) || tr.u != 600 || tr.mem != 7 || !tr.hasE {
		t.Fatalf("1: %+v", tr)
	}
	// 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
	p2 := sorted(procEntry{99, 1, 1}, procEntry{10, 1, 5}, procEntry{11, 10, 6})
	u[11] = procUsage{u: 210, s: 20, cu: 350, rd: 9, mem: 2}
	if !tr.sample(p2, 10, 5, read) || tr.u != 660 || tr.rd != 9 || tr.e != 7 {
		t.Fatalf("2: %+v", tr)
	}
	// 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
	// lived and was reaped in between (child time +40)
	p3 := sorted(procEntry{10, 1, 5}, procEntry{14, 1, 9})
	u[10] = procUsage{u: 100, cu: 210 + 350 + 40, mem: 1}
	if !tr.sample(p3, 10, 5, read) || tr.u != 700 || tr.s != 20 {
		t.Fatalf("3: %+v", tr)
	}
	// a pid reused by another process: the root is gone
	if tr.sample([]procEntry{{10, 1, 50}}, 10, 5, read) || tr.sample(nil, 10, 5, read) {
		t.Fatal("gone root")
	}
}

// fakeProcs is a process table for the tracker's macOS path.
type fakeProcs struct {
	procs []procEntry
	use   map[int32]procUsage
}

func (f *fakeProcs) load(out []procEntry) ([]procEntry, bool) {
	out = append(out, f.procs...)
	sortProcEntries(out)
	return out, true
}

func (f *fakeProcs) read(pid int32) (procUsage, bool) { u, ok := f.use[pid]; return u, ok }

func TestTrackerProcessTrees(t *testing.T) {
	data := t.TempDir()
	coord := t.TempDir()
	os.WriteFile(coord+"/state.json", []byte(`{"leases":[{"id":"L7","agent":"w1","label":"t","cores":1,"granted":1796599990,"pid":4242},{"id":"L8","agent":"w1","label":"nopid","cores":1}]}`), 0o600)
	cfg := &config.Config{DataDir: data, AgentCoordDir: coord, JobsRetention: 180 * 86400}
	tr, err := newTracker(cfg, nil)
	if err != nil {
		t.Fatal(err)
	}
	fp := &fakeProcs{procs: []procEntry{{4242, 1, 1796599995_000000}, {4243, 4242, 1796599996_000000}}, use: map[int32]procUsage{}}
	tr.src = fp
	now := int64(1_796_600_000)
	tr.nowFn = func() int64 { return now }
	cpu := uint64(0)
	for i := 0; i < 3; i++ {
		fp.use[4242] = procUsage{u: cpu, mem: 1 << 20, e: cpu, hasE: true}
		fp.use[4243] = procUsage{u: cpu, wr: cpu / 1000, mem: 2 << 20}
		tr.tick(now, &collect.Shared{})
		time.Sleep(20 * time.Millisecond)
		cpu += 1_000_000_000
		now += Interval
	}
	if len(tr.jobs) != 1 || tr.jobs[0].unit != "pid-4242" || tr.jobs[0].memPeak != 3<<20 || tr.jobs[0].io[1] != 2_000_000 {
		t.Fatalf("jobs %d %+v", len(tr.jobs), tr.jobs)
	}
	var b codec.Buf
	tr.WriteJSON(&b, 0)
	s := string(b.B)
	if !strings.Contains(s, `"psi_cpu_s":null,"psi_mem_s":null,"psi_io_s":null,"vram_peak":null,"sm_avg":null,"gpu_active_s":null`) ||
		!strings.Contains(s, `"cpu_user_s":4.0`) || !strings.Contains(s, `"w":`) {
		t.Fatal(s)
	}
	// the root exits: the job ends 10 s after it was last seen
	fp.procs = nil
	for i := 0; i < 7; i++ {
		tr.tick(now, &collect.Shared{})
		now += Interval
	}
	if len(tr.jobs) != 0 {
		t.Fatalf("jobs %d", len(tr.jobs))
	}
}
