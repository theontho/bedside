//go:build linux

package collect

import (
	"strconv"
	"syscall"

	"vitals/internal/procs"
	"vitals/internal/sys"
)

// Linux: /proc/<pid>/stat for every process (CPU, RSS), kept open between
// scans (pread is cheaper than open + read + close); /proc/<pid>/io (disk)
// only for processes of the daemon's user; no per-process network; energy is
// an estimate: CPU package power split by CPU time share.
type procOS struct {
	page     uint64
	openFds  int
	fdBudget int
}

func (s *ProcScanner) initOS() {
	s.os.page = uint64(syscall.Getpagesize())
	// the Go runtime has already raised the soft limit to the hard one
	var rl syscall.Rlimit
	if syscall.Getrlimit(syscall.RLIMIT_NOFILE, &rl) == nil {
		want := min(rl.Max, 16384)
		if rl.Cur < want {
			rl.Cur = want
			_ = syscall.Setrlimit(syscall.RLIMIT_NOFILE, &rl)
			_ = syscall.Getrlimit(syscall.RLIMIT_NOFILE, &rl)
		}
		s.os.fdBudget = int(min(rl.Cur, 16384)) - 512
		if s.os.fdBudget < 0 {
			s.os.fdBudget = 0
		}
	}
}

func (s *ProcScanner) netOK() bool            { return false }
func (s *ProcScanner) WantNet(nowNs uint64)   {}
func (s *ProcScanner) afterScan(nowNs uint64) {}

func (s *ProcScanner) closeFds(m map[int32]procPrev) {
	for k, v := range m {
		if v.statFd >= 0 {
			syscall.Close(v.statFd)
			v.statFd = -1
			m[k] = v
			s.os.openFds = max(s.os.openFds-1, 0)
		}
	}
}

// OpenFds is the number of stat files kept open (tests).
func (s *ProcScanner) OpenFds() int { return s.os.openFds }

// preadFd reads from offset 0 until buf is full or EOF.
func preadFd(fd int, buf []byte) ([]byte, error) {
	n := 0
	for n < len(buf) {
		k, err := syscall.Pread(fd, buf[n:], int64(n))
		if err == syscall.EINTR {
			continue
		}
		if err != nil {
			return nil, err
		}
		if k == 0 {
			break
		}
		n += k
	}
	return buf[:n], nil
}

func readProcFile(path string, buf []byte) ([]byte, bool) {
	fd, err := syscall.Open(path, syscall.O_RDONLY|syscall.O_CLOEXEC, 0)
	if err != nil {
		return nil, false
	}
	defer syscall.Close(fd)
	b, err := preadFd(fd, buf)
	return b, err == nil
}

func (s *ProcScanner) scanOS(dt, cpuW float64, haveW bool) {
	var totalDticks uint64
	var buf [1024]byte
	for _, name := range sys.ListDir(s.root) {
		if name == "" || name[0] < '0' || name[0] > '9' {
			continue
		}
		pid64, err := strconv.ParseInt(name, 10, 32)
		if err != nil {
			continue
		}
		pid := int32(pid64)
		// the stat fd kept from the last scan (a read fails once its process
		// is gone, even if the pid was reused), else open it
		fd := -1
		var text []byte
		haveText := false
		if o, ok := s.prev[pid]; ok && o.statFd >= 0 {
			fd = o.statFd
			o.statFd = -1
			s.prev[pid] = o
			if t, err := preadFd(fd, buf[:]); err == nil {
				text, haveText = t, true
			} else {
				syscall.Close(fd)
				s.os.openFds = max(s.os.openFds-1, 0)
				fd = -1
			}
		}
		if !haveText {
			f, err := syscall.Open(s.root+"/"+name+"/stat", syscall.O_RDONLY|syscall.O_CLOEXEC, 0)
			if err != nil {
				continue
			}
			fd = f
			t, err := preadFd(fd, buf[:])
			if err == nil {
				text, haveText = t, true
			}
			if !haveText || s.os.openFds >= s.os.fdBudget {
				syscall.Close(fd)
				fd = -1
			} else {
				s.os.openFds++
			}
			if !haveText {
				continue
			}
		}
		st, ok := procs.ParseStat(text)
		if !ok {
			if fd >= 0 {
				syscall.Close(fd)
				s.os.openFds = max(s.os.openFds-1, 0)
			}
			continue
		}
		p := procs.Proc{Pid: pid, Mem: procs.Some(float64(st.RssPages * s.os.page))}
		p.SetName(st.Comm)
		old, had := s.prev[pid]
		same := had && old.start == st.Start
		np := procPrev{start: st.Start, cpu: st.Ticks, statFd: fd}
		if same && dt > 0 {
			dtk := satSubU(st.Ticks, old.cpu)
			totalDticks += dtk
			p.CPU = procs.Some(procs.F32(float64(dtk) / 100.0 / dt * 100))
		}
		// storage I/O: readable for our own processes only; a denied process
		// is not retried. A process that used no CPU since the last scan
		// (it cannot have issued I/O) keeps its counters
		idle := same && st.Ticks == old.cpu && !old.ioDenied
		if idle {
			np.rd, np.wr, np.hasIo, np.ioDenied = old.rd, old.wr, old.hasIo, old.ioDenied
			if dt > 0 && np.hasIo {
				p.Rd, p.Wr = procs.Some(0), procs.Some(0)
			}
		} else if !(same && old.ioDenied) {
			var ib [512]byte
			if t, ok := readProcFile(s.root+"/"+name+"/io", ib[:]); ok {
				if r, w, ok := procs.ParseIo(t); ok {
					np.rd, np.wr, np.hasIo = r, w, true
					if same && dt > 0 && old.hasIo {
						p.Rd = procs.Some(float64(satSubU(r, old.rd)) / dt)
						p.Wr = procs.Some(float64(satSubU(w, old.wr)) / dt)
					}
				}
			} else {
				np.ioDenied = true
			}
		} else {
			np.ioDenied = true
		}
		s.next[pid] = np
		s.list = append(s.list, p)
	}
	// energy estimate: package power split by each process's CPU time
	if haveW && totalDticks > 0 && dt > 0 {
		for i := range s.list {
			p := &s.list[i]
			old, ok1 := s.prev[p.Pid]
			cur, ok2 := s.next[p.Pid]
			if ok1 && ok2 && old.start == cur.start {
				share := float64(satSubU(cur.cpu, old.cpu)) / float64(totalDticks)
				p.Watts = procs.Some(procs.F32(share * cpuW))
			}
		}
	}
}

// details are the user and (if wanted) the command line of a row.
func (s *ProcScanner) details(p *procs.Proc, wantArgs bool) (string, string) {
	user, args := "", ""
	var sb [2048]byte
	if t, ok := readProcFile(s.root+"/"+strconv.Itoa(int(p.Pid))+"/status", sb[:]); ok {
		if uid, ok := procs.ParseStatusUID(t); ok {
			user = s.userName(uid)
		}
	}
	if wantArgs {
		var cb [512]byte
		if t, ok := readProcFile(s.root+"/"+strconv.Itoa(int(p.Pid))+"/cmdline", cb[:]); ok {
			args = procs.Cmdline(t, 512)
		}
	}
	return user, args
}
