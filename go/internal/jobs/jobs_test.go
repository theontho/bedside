package jobs

import (
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
	"vitals/internal/store"
)

func TestLeasesSlice(t *testing.T) {
	s := `{"leases": [{"id": "L1", "label": "a ] b", "locks": ["gpu","nas"], "cores": 4.0, "granted": 1796600000.5}, {"id": "L2", "x": {"y": [1]}}, {"label":"noid"}], "queue": [], "messages": [{"text": "x"}]}`
	sl := leasesSlice([]byte(s))
	if !strings.HasPrefix(string(sl), `[{"id": "L1"`) || !strings.HasSuffix(string(sl), "}]") {
		t.Fatalf("slice %q", sl)
	}
	ls, ok := parseLeases([]byte(s))
	if !ok || len(ls) != 2 {
		t.Fatalf("%v %v", ls, ok)
	}
	if !ls[0].GpuLock || ls[0].Locks != "gpu,nas" || ls[0].Cores != 4 || ls[0].Label != "a ] b" {
		t.Fatalf("%+v", ls[0])
	}
	if leasesSlice([]byte(`{"leases": 5}`)) != nil || func() bool { _, ok := parseLeases([]byte(`{"leases": [}}`)); return ok }() {
		t.Fatal("bad input accepted")
	}
}

func TestJSONStr(t *testing.T) {
	var b codec.Buf
	JSONStr(&b, "a\"b\\c\nd\re\tf\x01\x1fé")
	if string(b.B) != `"a\"b\\c\nd\re\tf\u0001\u001fé"` {
		t.Fatalf("%s", b.B)
	}
}

func TestMonth(t *testing.T) {
	if monthName(1_796_600_000) != "2026-12" || monthName(-5) != "1970-01" {
		t.Fatal(monthName(1_796_600_000))
	}
	if monthStart(2026, 12) != 1_796_083_200 || monthStart(2027, 1) != 1_798_761_600 {
		t.Fatal(monthStart(2026, 12))
	}
	if dayStart(1_796_600_123) != 1_796_515_200 {
		t.Fatal(dayStart(1_796_600_123))
	}
}

func writeBlock(t *testing.T, dir string, lease, unit string, start int64, block *[ns][BlockSlots]int32, tail []byte) {
	var p codec.Buf
	var sc codec.Scratch
	encodeBlock(&p, &sc, lease, unit, start, block)
	path := filepath.Join(dir, sysItoa(dayStart(start))+".vjs")
	f, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_APPEND, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	f.Write(frame(p.B))
	f.Write(tail)
	f.Close()
}

func sysItoa(v int64) string { return strconv.FormatInt(v, 10) }
func itoa(v int64) string    { return strconv.FormatInt(v, 10) }

func emptyBlock() *[ns][BlockSlots]int32 {
	var b [ns][BlockSlots]int32
	for s := range b {
		for i := range b[s] {
			b[s][i] = math.MinInt32
		}
	}
	return &b
}

func TestBlockRoundTrip(t *testing.T) {
	dir := t.TempDir()
	b := emptyBlock()
	for i := 0; i < BlockSlots; i++ {
		b[sCpu][i] = int32(i * 10)
	}
	b[sMem][3] = 512
	start := int64(1_796_600_000)
	writeBlock(t, dir, "L42", "agent-coord-L42-1.scope", start, b, []byte{9, 0, 0}) // torn tail
	// a hostile block: start near i64 max must be ignored, not overflow
	writeBlock(t, dir, "L42", "x", math.MaxInt64-10, b, nil)
	res := ReadJobSeries(dir, "L42", 0, start+1000)
	cpu := res.Find("cpu")
	if cpu.Scale != 100 || cpu.Aggs[0].N != 1 || cpu.Aggs[1].Max != 10 {
		t.Fatalf("%+v", cpu.Aggs[:2])
	}
	if res.Find("mem").Aggs[3].Min != 512 || res.Start != start {
		t.Fatal("mem")
	}
	// by unit too
	if r := ReadJobSeries(dir, "agent-coord-L42-1.scope", 0, start); r.Find("cpu").Aggs[2].Max != 20 {
		t.Fatal("by unit")
	}
}

func TestAppendSummariesSorted(t *testing.T) {
	dir := t.TempDir()
	os.WriteFile(dir+"/2026-12.jsonl", []byte(`{"v":1,"lease":"B","end":1796600000}`+"\n"+"garbage\n"), 0o600)
	os.WriteFile(dir+"/2026-11.jsonl", []byte(`{"v":1,"lease":"A","end":1794000000}`+"\n"+`{"v":1,"lease":"old","end":5}`+"\n"), 0o600)
	os.WriteFile(dir+"/2026-10.jsonl", []byte(`{"v":1,"lease":"Z","end":1791000000}`+"\n"), 0o600)
	var b codec.Buf
	AppendSummaries(dir, 1_793_000_000, &b)
	if string(b.B) != `{"v":1,"lease":"A","end":1794000000},{"v":1,"lease":"B","end":1796600000}` {
		t.Fatalf("%s", b.B)
	}
}

func TestRetention(t *testing.T) {
	dir := t.TempDir()
	for _, n := range []string{"1796515200.vjs", "1700000000.vjs", "2026-12.jsonl", "2023-01.jsonl", "live.state"} {
		os.WriteFile(dir+"/"+n, nil, 0o600)
	}
	old := retentionNames(dir, 1_796_600_000-180*86400)
	if len(old) != 2 || !(strings.Contains(strings.Join(old, " "), "1700000000.vjs") && strings.Contains(strings.Join(old, " "), "2023-01.jsonl")) {
		t.Fatal(old)
	}
}

// A fake cgroup tree driven through tick: discovery, sampling, JSON,
// live.state, block flush and the summary at the end.
func TestTrackerFakeCgroup(t *testing.T) {
	root := t.TempDir()
	data := t.TempDir()
	coord := t.TempDir()
	os.WriteFile(coord+"/state.json", []byte(`{"leases":[{"id":"L7","agent":"w1","label":"build \"x\"","repo":"r","cores":2,"mem":4096,"granted":1796599990,"locks":["gpu"]}]}`), 0o600)
	unit := root + "/app.slice/agent-coord-L7-99.scope"
	os.MkdirAll(unit, 0o700)
	os.MkdirAll(root+"/app.slice/agent-coord.service", 0o700)
	os.MkdirAll(root+"/app.slice/unrelated.service", 0o700)
	usage := uint64(1_000_000)
	write := func() {
		os.WriteFile(unit+"/cpu.stat", []byte("usage_usec "+itoa(int64(usage))+"\nuser_usec "+itoa(int64(usage*3/4))+"\nsystem_usec "+itoa(int64(usage/4))+"\n"), 0o600)
		os.WriteFile(unit+"/memory.current", []byte("104857600\n"), 0o600)
		os.WriteFile(unit+"/memory.peak", []byte("209715200\n"), 0o600)
		os.WriteFile(unit+"/io.stat", []byte("259:0 rbytes=1048576 wbytes=2048 rios=1\n8:0 rbytes=1 wbytes=1\n"), 0o600)
		os.WriteFile(unit+"/cpu.pressure", []byte("some avg10=0.00 avg60=0.00 avg300=0.00 total=500000\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"), 0o600)
	}
	write()
	cfg := &config.Config{DataDir: data, AgentCoordDir: coord, CgroupRoot: root, JobsRetention: 180 * 86400}
	tr, err := newTracker(cfg, nil)
	if err != nil {
		t.Fatal(err)
	}
	now := int64(1_796_600_000)
	tr.nowFn = func() int64 { return now }
	sh := &collect.Shared{DtS: 1, BusyUs: 2e6, PkgW: 100, HasPkg: true}
	for i := 0; i < 5; i++ {
		tr.tick(now, sh)
		time.Sleep(20 * time.Millisecond)
		usage += 20_000
		write()
		now++
	}
	if len(tr.jobs) != 1 || tr.jobs[0].lease.Label != `build "x"` || tr.jobs[0].start != 1796599990 {
		t.Fatalf("jobs %d", len(tr.jobs))
	}
	j := tr.jobs[0]
	if j.memPeak != 209715200 || j.io[0] != 1048577 || j.eCpuJ <= 0 || j.last[sCpu] == codec.Missing {
		t.Fatalf("%+v", j.io)
	}
	var b codec.Buf
	tr.WriteJSON(&b, 0)
	var v struct {
		Live []map[string]any `json:"live"`
		Done []any            `json:"done"`
	}
	if err := json.Unmarshal(b.B, &v); err != nil {
		t.Fatalf("%v: %s", err, b.B)
	}
	if len(v.Live) != 1 || v.Live[0]["lease"] != "L7" || v.Live[0]["locks"] != "gpu" || len(v.Live[0]["spark"].([]any)) != 60 {
		t.Fatalf("%s", b.B)
	}
	if !strings.HasPrefix(string(b.B), `{"live":[{"v":1,"lease":"L7","unit":"agent-coord-L7-99.scope","label":"build \"x\"","as":"w1","repo":"r","locks":"gpu","start":1796599990,"wall":15,"res_cores":2.00,"res_mem":4096,`) {
		t.Fatalf("%s", b.B)
	}
	tr.persist()
	st, _ := os.ReadFile(data + "/jobs/live.state")
	if f := strings.Fields(string(st)); len(f) != 10 || f[0] != "agent-coord-L7-99.scope" || f[1] != "1796599990" || f[5] != "209715200" {
		t.Fatalf("live.state %q", st)
	}
	// restart: a new tracker restores the accumulators
	tr2, _ := newTracker(cfg, nil)
	tr2.nowFn = tr.nowFn
	tr2.tick(now+1, sh)
	if len(tr2.jobs) != 1 || tr2.jobs[0].memPeak != 209715200 {
		t.Fatal("restore")
	}
	tr2.Close()
	// series of the live job (open block)
	res, err := tr.Series("L7")
	if err != nil || countN(res, "mem") == 0 {
		t.Fatal("series")
	}
	// the cgroup goes away: the job finishes > 10 s later
	os.RemoveAll(unit)
	closeJob(j)
	now++
	for i := 0; i < 8; i++ {
		now += 2
		tr.tick(now, sh)
	}
	if len(tr.jobs) != 0 {
		t.Fatal("not finished")
	}
	b.Clear()
	AppendSummaries(data+"/jobs", 1, &b)
	var sum map[string]any
	if err := json.Unmarshal(b.B, &sum); err != nil || sum["end"] == nil || sum["mem_peak"].(float64) != 209715200 {
		t.Fatalf("%v %s", err, b.B)
	}
	vjs, _ := filepath.Glob(data + "/jobs/*.vjs")
	if len(vjs) != 1 {
		t.Fatal(vjs)
	}
	if r := ReadJobSeries(data+"/jobs", "L7", 0, now); countN(r, "cpu") == 0 {
		t.Fatal("no cpu in vjs")
	}
	tr.Close()
}

func countN(r *store.Result, name string) int64 {
	n := int64(0)
	for _, a := range r.Find(name).Aggs {
		n += a.N
	}
	return n
}

// An empty job key is answered with a (here empty) result, not an error,
// as Zig's Tracker.series (parity hostile-client-answers k-empty).
func TestSeriesEmptyKeyIsNoError(t *testing.T) {
	tr := &Tracker{dir: t.TempDir(), nowFn: func() int64 { return 1_796_000_000 }}
	res, err := tr.Series("")
	if err != nil || res == nil {
		t.Fatalf("Series(\"\") = %v, %v", res, err)
	}
	if countN(res, "cpu") != 0 {
		t.Fatal("data for an empty key")
	}
}

func TestJobOfCgroup(t *testing.T) {
	tr := &Tracker{jobs: []*job{{unit: "a.service", alive: true}}}
	if tr.jobOfCgroup("/user.slice/app.slice/xa.service") != nil {
		t.Fatal("substring matched")
	}
	if tr.jobOfCgroup("/user.slice/app.slice/a.service/sub") == nil || tr.jobOfCgroup("/x/a.service") == nil {
		t.Fatal("no match")
	}
}

// ---- ported from Zig main (e778660)

func TestMonthNameClamps(t *testing.T) {
	if monthName(math.MinInt64) != "1970-01" || monthName(math.MaxInt64) != "9999-12" {
		t.Fatal(monthName(math.MinInt64), monthName(math.MaxInt64))
	}
}

func TestAppendSummariesExtremeSince(t *testing.T) {
	dir := t.TempDir()
	os.WriteFile(dir+"/2026-11.jsonl", []byte(`{"lease":"b","end":1793000000}`+"\n"), 0o600)
	os.WriteFile(dir+"/2027-01.jsonl", []byte(`{"lease":"c","end":1799000000}`+"\n"), 0o600)
	os.WriteFile(dir+"/2026-10.jsonl", []byte(`{"lease":"a","end":1790000000}`+"\n"), 0o600)
	var b codec.Buf
	AppendSummaries(dir, 1, &b)
	if string(b.B) != `{"lease":"a","end":1790000000},{"lease":"b","end":1793000000},{"lease":"c","end":1799000000}` {
		t.Fatalf("%s", b.B)
	}
	b.Clear()
	AppendSummaries(dir, math.MaxInt64, &b)
	if b.Len() != 0 {
		t.Fatal("max since")
	}
	AppendSummaries(dir, math.MinInt64, &b)
	if b.Len() == 0 {
		t.Fatal("min since")
	}
}

func TestGrantTime(t *testing.T) {
	for _, g := range []float64{0, math.NaN(), 1e300, math.Inf(1), -5} {
		if grantTime(g, 5) != 5 {
			t.Fatal(g)
		}
	}
	if grantTime(1_790_000_000.5, 5) != 1_790_000_000 {
		t.Fatal("grant")
	}
}

func TestStrCut(t *testing.T) {
	long := []byte(strings.Repeat("u", 300))
	if !strFits(string(long[:255])) || strFits(string(long)) {
		t.Fatal("fits")
	}
	long[254], long[255], long[256] = 0xe2, 0x82, 0xac // a 3-byte character at the limit
	s := strCut(string(long))
	if len(s) != 254 || !utf8.ValidString(s) {
		t.Fatal(len(s))
	}
	ls, _ := parseLeases([]byte(`{"leases":[{"id":"L1","label":"` + string(long) + `","locks":["` + strings.Repeat("x", 60) + `","gpu","` + strings.Repeat("y", 40) + `"]}]}`))
	if len(ls[0].Label) != 254 || ls[0].Locks != strings.Repeat("x", 60)+",gpu" || !ls[0].GpuLock {
		t.Fatalf("%d %q", len(ls[0].Label), ls[0].Locks)
	}
}

func TestReadJobSeriesHostile(t *testing.T) {
	dir := t.TempDir()
	b := emptyBlock()
	for s := range b {
		for i := range b[s] {
			b[s][i] = 7
		}
	}
	good := int64(1_796_600_000)
	var data []byte
	var sc codec.Scratch
	for _, st := range []int64{math.MaxInt64 - 100, math.MinInt64 + 5, good} {
		var p codec.Buf
		encodeBlock(&p, &sc, "L9", "u", st, b)
		data = append(data, frame(p.B)...)
	}
	// a block whose cpu series claims a scale beyond u32
	var p codec.Buf
	p.Str("L9")
	p.Str("u")
	p.I64(good + 300)
	p.U32(Interval)
	p.U32(BlockSlots)
	p.Varint(1)
	p.Str("cpu")
	p.Varint(1 << 40)
	ones := make([]int64, BlockSlots)
	for i := range ones {
		ones[i] = 1
	}
	sc.EncodeColumn(&p, ones)
	data = append(data, frame(p.B)...)
	os.WriteFile(filepath.Join(dir, sysItoa(dayStart(good))+".vjs"), data, 0o600)
	os.WriteFile(filepath.Join(dir, "9223372036854775807.vjs"), data, 0o600)
	res := ReadJobSeries(dir, "L9", 1_796_000_000, good+1000)
	cpu := res.Find("cpu")
	if countN(res, "cpu") != BlockSlots {
		t.Fatalf("n=%d", countN(res, "cpu"))
	}
	for _, a := range cpu.Aggs {
		if a.N > 0 && (a.Min != 7 || a.Max != 7) {
			t.Fatalf("%+v", a)
		}
	}
	// an absurd start hint is ignored
	if r := ReadJobSeries(dir, "L9", math.MaxInt64-1, good+1000); r.Start != good {
		t.Fatal(r.Start)
	}
}
