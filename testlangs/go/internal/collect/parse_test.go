package collect

import (
	"encoding/binary"
	"math"
	"os"
	"strings"
	"testing"
	"unicode/utf8"
)

func TestSig(t *testing.T) {
	for _, c := range []struct{ v, want float64 }{{0, 0}, {-3, 0}, {7.4, 7}, {123, 120}, {1550, 1600}, {0.04, 0}, {99.6, 100}} {
		if got := Sig(c.v, 2); got != c.want {
			t.Errorf("Sig(%v)=%v want %v", c.v, got, c.want)
		}
	}
}

func TestParseStat(t *testing.T) {
	text := "cpu  100 5 50 1000 10 1 2 3 0 0\ncpu0 50 2 25 500 5 0 1 1 0 0\ncpu1 50 3 25 500 5 1 1 2 0 0\nintr 1\nbtime 1796317102\nprocesses 12345\nprocs_running 3\nprocs_blocked 1\n"
	var cores []CpuTicks
	st := ParseStat(text, &cores)
	if st.Ncores != 2 || len(cores) != 2 || st.Total[3] != 1000 || st.Forks != 12345 || st.ProcsRunning != 3 || st.ProcsBlocked != 1 {
		t.Fatalf("%+v", st)
	}
	if b, ok := ParseBtime(text); !ok || b != 1796317102 {
		t.Fatal(b)
	}
	prev := st.Total
	cur := prev
	cur[0] += 30
	cur[2] += 10
	cur[3] += 50
	cur[4] += 10
	sp, ok := CpuSplitOf(prev, cur)
	if !ok || sp.Busy != 40 || sp.Usr != 30 || sp.Sys != 10 || sp.Iow != 10 {
		t.Fatalf("%+v", sp)
	}
	if _, ok := CpuSplitOf(cur, cur); ok {
		t.Fatal("zero delta")
	}
	// counters going backwards saturate
	if sp, ok := CpuSplitOf(cur, prev); ok {
		t.Fatalf("%+v", sp)
	}
}

func TestParseMem(t *testing.T) {
	m := ParseMeminfo("MemTotal:       65772960 kB\nMemFree:  100 kB\nMemAvailable: 200 kB\nBuffers: 1 kB\nCached: 2 kB\nSReclaimable: 3 kB\nSUnreclaim: 4 kB\nKernelStack: 5 kB\nPageTables: 6 kB\nPercpu: 7 kB\nSwapTotal: 10 kB\nSwapFree: 4 kB\n")
	if m.Total != 65772960 || m.Available != 200 || m.Wired() != 22 || m.SwapFree != 4 {
		t.Fatalf("%+v", m)
	}
	v := ParseVmstat("pswpin 5\npswpout 6\npgmajfault 7\n")
	if v != (VmStat{5, 6, 7}) {
		t.Fatal(v)
	}
}

func TestParsePressure(t *testing.T) {
	p := ParsePressure("some avg10=1.50 avg60=0.00 avg300=0.00 total=12345\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=678\n")
	if !p.HasSome || p.SomeUs != 12345 || !p.HasFull || p.FullUs != 678 || p.SomeAvg10 != 1.5 {
		t.Fatalf("%+v", p)
	}
	if p := ParsePressure("some avg10=0.00\n"); p.HasSome {
		t.Fatal("no total")
	}
}

func TestDiskNet(t *testing.T) {
	d := Diskstats(" 259       0 nvme0n1 1 2 300 4 5 6 700 8 9 1000 11 12 13 14 15\n   7 0 loop0 1 2\n", nil)
	if len(d) != 1 || d[0].Name != "nvme0n1" || d[0].RdSectors != 300 || d[0].WrSectors != 700 || d[0].IoMs != 1000 {
		t.Fatalf("%+v", d)
	}
	n := Netdev("Inter-|   Receive\n face |bytes\n  eno1: 1000 2 0 0 0 0 0 0 5000 3 0 0 0 0 0 0\n    lo: 1 2\n", nil)
	if len(n) != 1 || n[0].Name != "eno1" || n[0].Rx != 1000 || n[0].Tx != 5000 {
		t.Fatalf("%+v", n)
	}
}

func TestMisc(t *testing.T) {
	a := ParseArcstats("13 1 0x01 92 4416 1\nname type data\nhits 4 100\nmisses 4 25\nsize 4 1073741824\n")
	if a != (Arc{1073741824, 100, 25}) {
		t.Fatal(a)
	}
	if mm, ok := ParseMmStat("  4096  1024  2048 0 0 0 0 0 0\n"); !ok || mm != [3]uint64{4096, 1024, 2048} {
		t.Fatal(mm)
	}
	if l, ok := ParseLoad("1.50 2.25 3.00 2/345 6789\n"); !ok || l != [3]float64{1.5, 2.25, 3} {
		t.Fatal(l)
	}
	if v, ok := ParseCpuinfoMhz("cpu MHz\t\t: 3000.000\nx\ncpu MHz\t\t: 4000.500\n"); !ok || v != 3500.25 {
		t.Fatal(v)
	}
	if c, ok := CoreLabel("Core 7\n"); !ok || c != 7 {
		t.Fatal(c)
	}
	if _, ok := CoreLabel("Package id 0"); ok {
		t.Fatal("package")
	}
	cs := ParseCpuStat("usage_usec 300\nuser_usec 200\nsystem_usec 100\nnr_periods 0\n")
	if cs != (CpuStat{300, 200, 100}) {
		t.Fatal(cs)
	}
	io := ParseIoStat("259:0 rbytes=10 wbytes=20 rios=1\n8:0 rbytes=18446744073709551615 wbytes=1\n")
	if io != [2]uint64{18446744073709551615, 21} {
		t.Fatal(io)
	}
	if p, ok := CgroupV2Path("0::/user.slice/user-1000.slice/x.scope\n"); !ok || p != "/user.slice/user-1000.slice/x.scope" {
		t.Fatal(p)
	}
}

func TestAgentKind(t *testing.T) {
	for comm, want := range map[string]int{"claude": 0, "2.1.3": 0, "2.1": -1, "1.2.3.4": -1, "codex": 1, "node": 2, "node-MainThread": 2, "nodejs": -1, "": -1} {
		if got := AgentKind(comm); got != want {
			t.Errorf("%q: %d want %d", comm, got, want)
		}
	}
}

func TestCleanCpuName(t *testing.T) {
	for raw, want := range map[string]string{
		"AMD Ryzen 5 5600X 6-Core Processor":               "Ryzen 5 5600X 6-Core",
		"AMD Ryzen 3 PRO 5350GE with Radeon Graphics":      "Ryzen 3 PRO 5350GE",
		"Intel(R) Core(TM) i7-8700K CPU @ 3.70GHz":         "i7-8700K @ 3.70GHz",
		"13th Gen Intel(R) Core(TM) i9-13900K":             "13th Gen i9-13900K",
		"AMD EPYC 9654 96-Core Processor with a long tail": "EPYC 9654 96-Core with",
	} {
		if got := CleanCpuName(raw); got != want {
			t.Errorf("%q: %q want %q", raw, got, want)
		}
	}
}

func TestGpuMetrics(t *testing.T) {
	b := make([]byte, 128)
	b[2] = 2
	put := func(off int, v uint16) { binary.LittleEndian.PutUint16(b[off:], v) }
	put(40, 30)
	put(42, 20000)
	put(44, 5000)
	put(46, 3000)
	sp, ok := ParseGpuMetricsV2(b)
	if !ok || !sp.HasSocket || sp.Socket != 30 || sp.Cpu != 20 || sp.Soc != 5 || !sp.HasGfx || sp.Gfx != 3 {
		t.Fatalf("%+v", sp)
	}
	put(42, 60000) // cpu > socket*1.5+5: garbage
	if _, ok := ParseGpuMetricsV2(b); ok {
		t.Fatal("implausible accepted")
	}
	put(42, 0xFFFF)
	if _, ok := ParseGpuMetricsV2(b); ok {
		t.Fatal("ffff")
	}
	b[2] = 1
	if _, ok := ParseGpuMetricsV2(b); ok {
		t.Fatal("v1")
	}
}

// ---- ported from Zig main (3ceb4d8)

func TestSaturatingSums(t *testing.T) {
	io := ParseIoStat("8:0 rbytes=18446744073709551615 wbytes=1\n8:16 rbytes=5 wbytes=2\n")
	if io != [2]uint64{math.MaxUint64, 3} {
		t.Fatal(io)
	}
	if (MemInfo{SUnreclaim: math.MaxUint64, Percpu: 10}).Wired() != math.MaxUint64 {
		t.Fatal("wired")
	}
	if ToI64(math.MaxUint64) != math.MaxInt64 {
		t.Fatal("toI64")
	}
}

func TestWrapDelta(t *testing.T) {
	for _, c := range [][4]uint64{{15, 10, 100, 5}, {5, 90, 100, 15}, {5, 90, 0, 0}, {5, 500, 100, 0}} {
		if got := WrapDelta(c[0], c[1], c[2]); got != c[3] {
			t.Errorf("%v: %d", c, got)
		}
	}
}

func TestReadCpuTopo(t *testing.T) {
	root := t.TempDir()
	os.MkdirAll(root+"/cpu0/topology", 0o700)
	os.WriteFile(root+"/cpu0/topology/core_id", []byte("3\n"), 0o600)
	os.WriteFile(root+"/cpu0/topology/physical_package_id", []byte("1\n"), 0o600)
	if tp, ok := ReadCpuTopo(root, 0); !ok || tp != (Topo{3, 1}) {
		t.Fatal(tp)
	}
	if _, ok := ReadCpuTopo(root, 1); ok {
		t.Fatal("cpu1")
	}
}

func TestUtf8Prefix(t *testing.T) {
	if Utf8Prefix("ab", 5) != "ab" || Utf8Prefix("aé", 2) != "a" || Utf8Prefix("aéb", 3) != "aé" {
		t.Fatal("prefix")
	}
	long := []byte(strings.Repeat("a", 256))
	long[254], long[255] = 0xc3, 0xa9 // é straddling the 255-byte limit
	if s := Utf8Prefix(string(long), 255); len(s) != 254 || !utf8.ValidString(s) {
		t.Fatal(len(s))
	}
	// cleanCpuName keeps valid UTF-8 (Go does not cut names)
	if s := CleanCpuName("AMD Ryzen éé"); s != "Ryzen éé" {
		t.Fatal(s)
	}
}
