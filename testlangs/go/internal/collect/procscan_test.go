package collect

import (
	"os"
	"testing"
	"time"

	"vitals/internal/codec"
	"vitals/internal/procs"
	"vitals/internal/sys"
)

func TestProcScanLive(t *testing.T) {
	s := NewProcScanner()
	s.Scan(sys.MonoNs(), 10, true)
	time.Sleep(50 * time.Millisecond)
	s.Scan(sys.MonoNs(), 10, true)
	me := int32(os.Getpid())
	found := false
	for _, p := range s.list {
		if p.Pid == me {
			found = true
			if !p.Mem.Ok || p.Mem.V <= 0 || !p.CPU.Ok {
				t.Fatal(p)
			}
		}
	}
	if !found {
		t.Fatal("own process missing")
	}
	var b codec.Buf
	s.Write(&b, ProcOpts{Key: procs.KeyMem, N: 5})
	_, rows := procs.Parse(string(b.B), 8)
	if len(rows) == 0 || len(rows) > 5 || rows[0].Name == "" || (len(rows) > 1 && rows[0].Mem.V < rows[1].Mem.V) {
		t.Fatal(string(b.B))
	}
}

func TestProcScanResetDropsFds(t *testing.T) {
	s := NewProcScanner()
	s.Scan(sys.MonoNs(), 0, false)
	n1 := s.OpenFds()
	if sys.IsLinux && n1 == 0 {
		t.Fatal("no stat fds kept")
	}
	time.Sleep(20 * time.Millisecond)
	s.Scan(sys.MonoNs(), 10, true)
	if s.OpenFds() > n1+64 {
		t.Fatal("fds grow", n1, s.OpenFds())
	}
	s.Reset()
	if s.OpenFds() != 0 {
		t.Fatal("fds after reset", s.OpenFds())
	}
}
