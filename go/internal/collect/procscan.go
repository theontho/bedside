package collect

import (
	"os/user"
	"strconv"

	"vitals/internal/codec"
	"vitals/internal/procs"
	"vitals/internal/sys"
)

// ProcScanner reads every process for the process panel, on demand (see
// procs.zig): rates are deltas against the previous scan. Names, users and
// command lines are looked up only for the rows sent.
type ProcScanner struct {
	list       []procs.Proc
	prev, next map[int32]procPrev
	LastNs     uint64
	windowS    float64
	unreadable int
	users      map[uint32]string
	energyEst  bool
	os         procOS // per-OS state
}

type procPrev struct {
	start    uint64
	cpu      uint64 // Linux clock ticks; macOS ns
	rd, wr   uint64
	hasIo    bool
	energy   uint64 // nJ
	hasE     bool
	ioDenied bool
	statFd   int // Linux: /proc/<pid>/stat kept open (-1: none)
}

// ProcOpts are the options of one answer.
type ProcOpts struct {
	Key  int
	N    int
	Args bool // send command lines
}

func NewProcScanner() *ProcScanner {
	s := &ProcScanner{prev: map[int32]procPrev{}, next: map[int32]procPrev{}, users: map[uint32]string{}, energyEst: sys.IsLinux}
	s.initOS()
	return s
}

// Reset forgets previous readings (a scan after a long pause would average
// rates over the whole pause).
func (s *ProcScanner) Reset() {
	s.closeFds(s.prev)
	clear(s.prev)
	s.LastNs = 0
}

// Keys are the sort keys this host can answer.
func (s *ProcScanner) Keys() [procs.NKeys]bool {
	var k [procs.NKeys]bool
	for i := range k {
		k[i] = true
	}
	k[procs.KeyNet] = s.netOK()
	return k
}

// KeysText is "cpu,mem,disk,energy" (with net where supported).
func (s *ProcScanner) KeysText() string {
	var b []byte
	for i, on := range s.Keys() {
		if !on {
			continue
		}
		if len(b) > 0 {
			b = append(b, ',')
		}
		b = append(b, procs.KeyNames[i]...)
	}
	return string(b)
}

// Scan reads every process; rates are against the previous scan. cpuW is the
// CPU package power for the Linux energy estimate (ok false: none).
func (s *ProcScanner) Scan(nowNs uint64, cpuW float64, haveW bool) {
	dt := 0.0
	if s.LastNs > 0 && nowNs > s.LastNs {
		dt = float64(nowNs-s.LastNs) / 1e9
	}
	s.list = s.list[:0]
	clear(s.next)
	s.unreadable = 0
	s.scanOS(dt, cpuW, haveW)
	s.closeFds(s.prev) // processes that are gone
	s.prev, s.next = s.next, s.prev
	s.windowS = dt
	s.LastNs = nowNs
	s.afterScan(nowNs)
}

// userName is the user of a uid, cached (getpwuid once per uid).
func (s *ProcScanner) userName(uid uint32) string {
	if n, ok := s.users[uid]; ok {
		return n
	}
	n := strconv.FormatUint(uint64(uid), 10)
	if u, err := user.LookupId(n); err == nil {
		n = utf8PrefixZ(u.Username, 23)
	}
	s.users[uid] = n
	return n
}

func utf8PrefixZ(s string, max int) string { return Utf8Prefix(s, max) }

// Write is the answer: header, then the top o.N rows for o.Key.
func (s *ProcScanner) Write(out *codec.Buf, o ProcOpts) {
	energy := "measured"
	if s.energyEst {
		energy = "est"
	}
	out.String("sort=" + procs.KeyName(o.Key) + "\nkeys=" + s.KeysText() + "\nenergy=" + energy +
		"\nprocs=" + strconv.Itoa(len(s.list)+s.unreadable) + "\nunreadable=" + strconv.Itoa(s.unreadable) +
		"\nwindow=" + sys.ZF(s.windowS, 2) + "\n\n")
	for _, i := range procs.TopN(s.list, o.Key, min(o.N, 500)) {
		p := &s.list[i]
		user, args := s.details(p, o.Args)
		procs.WriteRow(out, p, user, args)
	}
}
