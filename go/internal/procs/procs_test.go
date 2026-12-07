package procs

import (
	"encoding/binary"
	"math"
	"testing"

	"vitals/internal/codec"
)

func TestParseStatHostileName(t *testing.T) {
	text := "4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n"
	st, ok := ParseStat([]byte(text))
	if !ok || st.Comm != "tmux: server (x) " || st.State != 'S' || st.Ppid != 1 || st.Ticks != 165 || st.Threads != 3 || st.Start != 99887766 || st.RssPages != 2468 {
		t.Fatal(st)
	}
	for _, bad := range []string{"12 (x) S 1 2", "garbage"} {
		if _, ok := ParseStat([]byte(bad)); ok {
			t.Fatal(bad)
		}
	}
}

func TestParseIoStatusCmdline(t *testing.T) {
	r, w, ok := ParseIo([]byte("rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n"))
	if !ok || r != 4096 || w != 8192 {
		t.Fatal(r, w)
	}
	if _, _, ok := ParseIo([]byte("rchar: 1\n")); ok {
		t.Fatal("partial io")
	}
	if u, ok := ParseStatusUID([]byte("Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n")); !ok || u != 1000 {
		t.Fatal(u)
	}
	if c := Cmdline([]byte("python3\x00-c\x00print(1)\t\x00"), 64); c != "python3 -c print(1) " {
		t.Fatalf("%q", c)
	}
}

func TestProcArgs2Nettop(t *testing.T) {
	raw := make([]byte, 4)
	binary.LittleEndian.PutUint32(raw, 2)
	raw = append(raw, "/bin/zsh\x00\x00\x00zsh\x00-l\x00HOME=/x\x00"...)
	if a := ProcArgs2(raw, 64); a != "zsh -l" {
		t.Fatalf("%q", a)
	}
	pid, rx, _, ok := NettopLine("com.apple.WebKi.8123,3141120,3747468,")
	if !ok || pid != 8123 || rx != 3141120 {
		t.Fatal(pid, rx)
	}
	if _, _, _, ok := NettopLine(",bytes_in,bytes_out,"); ok {
		t.Fatal("header line")
	}
}

func TestTopN(t *testing.T) {
	list := []Proc{
		{Pid: 10, CPU: Some(5), Mem: Some(300), Rd: Some(10), Wr: Some(0), Watts: Some(0.5)},
		{Pid: 11, CPU: Some(50), Mem: Some(100)},
		{Pid: 12, Mem: Some(900), Rd: Some(0), Wr: Some(1000), Rx: Some(5), Watts: Some(2)},
		{Pid: 13, CPU: Some(50), Mem: Some(200)},
	}
	exp := [][2]int32{{11, 13}, {12, 10}, {12, 10}, {12, 10}, {12, 10}}
	for k, e := range exp {
		top := TopN(list, k, 2)
		if len(top) != 2 || list[top[0]].Pid != e[0] || list[top[1]].Pid != e[1] {
			t.Fatal(k, top)
		}
	}
	if all := TopN(list, KeyCPU, 99); list[all[3]].Pid != 12 {
		t.Fatal("unknown cpu last")
	}
}

func TestPRoundTrip(t *testing.T) {
	var b codec.Buf
	b.String("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n")
	p := Proc{Pid: 77, CPU: Some(F32(12.34)), Mem: Some(1 << 30), Rd: Some(512), Watts: Some(1.5)}
	p.SetName("my\tproc")
	WriteRow(&b, &p, "alice", "my proc --flag\twith tab")
	b.String("88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n")
	h, rows := Parse(string(b.B), 4)
	if len(rows) != 2 || h.Sort != KeyMem || !h.Keys[KeyDisk] || h.Keys[KeyNet] || !h.EnergyEst || h.Procs != 412 || h.Unreadable != 3 || h.Interval != 4 {
		t.Fatal(h, rows)
	}
	r := rows[0]
	if r.Pid != 77 || r.User != "alice" || r.CPU.V != 12.3 || r.Mem.V != 1<<30 || r.Wr.Ok || r.Rx.Ok || r.Name != "my proc" || r.Args != "my proc --flag with tab" {
		t.Fatal(r)
	}
	if rows[1].Name != "sh" || rows[1].Mem.Ok {
		t.Fatal(rows[1])
	}
	if _, rows := Parse("", 4); len(rows) != 0 {
		t.Fatal()
	}
	if h, rows := Parse("sort=bogus\n\nnot-a-pid\tx\n", 4); len(rows) != 0 || h.Sort != KeyCPU {
		t.Fatal()
	}
}

func TestScanPeriod(t *testing.T) {
	S, L := PeriodSmallNs, PeriodLargeNs
	for _, c := range []struct {
		cur  uint64
		n    int
		want uint64
	}{{S, 0, S}, {S, 1100, S}, {S, 1101, L}, {L, 1101, L}, {L, 1000, L}, {L, 900, L}, {L, 899, S}, {S, 1000, S}} {
		if got := NextPeriod(c.cur, c.n); got != c.want {
			t.Errorf("NextPeriod(%d, %d) = %d, want %d", c.cur, c.n, got, c.want)
		}
	}
	var m PowerMean
	if w, ok := m.Take(7, true); !ok || w != 7 {
		t.Fatal(w, ok)
	}
	if _, ok := m.Take(0, false); ok {
		t.Fatal("fallback none")
	}
	m.Add(10, true)
	m.Add(5, false)
	m.Add(math.NaN(), true)
	m.Add(20, true)
	if w, ok := m.Take(99, true); !ok || w != 15 {
		t.Fatal(w, ok)
	}
	if w, ok := m.Take(99, true); !ok || w != 99 { // cleared
		t.Fatal(w, ok)
	}
}
