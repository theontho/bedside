//go:build linux

package collect

import (
	"strconv"
	"syscall"
	"unsafe"

	"vitals/internal/procs"
	"vitals/internal/sys"
)

// Linux: /proc/<pid>/stat for every process (CPU, RSS), kept open between
// scans (pread is cheaper than open + read + close); /proc/<pid>/io (disk)
// only for processes of the daemon's user, kept open like stat for a process
// seen before that used CPU; no per-process network; energy is an estimate:
// CPU package power split by CPU time share. Files are opened relative to
// the proc root's fd (openat) and read with one pread each.
type procOS struct {
	page     uint64
	openFds  int
	fdBudget int
	procFd   int // the proc root, for openat (-1: none)
}

func (s *ProcScanner) initOS() {
	s.os.procFd = -1
	for {
		fd, err := syscall.Open(s.root, syscall.O_RDONLY|syscall.O_DIRECTORY|syscall.O_CLOEXEC, 0)
		if err == syscall.EINTR {
			continue
		}
		if err == nil {
			s.os.procFd = fd
		}
		break
	}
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
		if v.statFd >= 0 || v.ioFd >= 0 {
			s.dropFd(&v.statFd)
			s.dropFd(&v.ioFd)
			m[k] = v
		}
	}
}

func (s *ProcScanner) dropFd(fd *int) {
	if *fd < 0 {
		return
	}
	syscall.Close(*fd)
	*fd = -1
	s.os.openFds = max(s.os.openFds-1, 0)
}

// OpenFds is the number of stat and io files kept open (tests).
func (s *ProcScanner) OpenFds() int { return s.os.openFds }

// preadOnce makes one pread at offset 0: /proc/<pid>/{stat,io,status} are
// generated whole on each read, so a read returns everything that fits in
// buf (Zig's sys.preadOnce; a second pread would only see end of file).
func preadOnce(fd int, buf []byte) ([]byte, error) {
	for {
		k, err := syscall.Pread(fd, buf, 0)
		if err == syscall.EINTR {
			continue
		}
		if err != nil {
			return nil, err
		}
		return buf[:k], nil
	}
}

// openProc opens pid/file relative to the proc root, read-only, with the
// path built in a stack buffer (no allocation).
func (s *ProcScanner) openProc(pid, file string) (int, bool) {
	var pb [64]byte
	if len(pid)+1+len(file)+1 > len(pb) {
		return -1, false
	}
	n := copy(pb[:], pid)
	pb[n] = '/'
	n++
	n += copy(pb[n:], file)
	pb[n] = 0
	for {
		r, _, e := syscall.Syscall6(syscall.SYS_OPENAT, uintptr(s.os.procFd), uintptr(unsafe.Pointer(&pb[0])),
			uintptr(syscall.O_RDONLY|syscall.O_CLOEXEC), 0, 0, 0)
		if e == syscall.EINTR {
			continue
		}
		if e != 0 {
			return -1, false
		}
		return int(r), true
	}
}

// preadFd reads from offset 0 until buf is full or end of file (for
// cmdline, which is read from the process's memory in pieces).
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

// readProcFile reads pid/file: one pread (once), or until end of file.
func (s *ProcScanner) readProcFile(pid, file string, buf []byte, once bool) ([]byte, bool) {
	fd, ok := s.openProc(pid, file)
	if !ok {
		return nil, false
	}
	defer syscall.Close(fd)
	var b []byte
	var err error
	if once {
		b, err = preadOnce(fd, buf)
	} else {
		b, err = preadFd(fd, buf)
	}
	return b, err == nil
}

// readIo reads /proc/<pid>/io through the fd kept for the same process
// (old), else a fresh open. The fd is kept in *keep (within the fd budget)
// only for a process seen before that used CPU: a process's first read does
// not keep one, so idle processes do not each pin an open file. A kept fd
// that fails (the process changed its credentials) is retried by a fresh
// open. As Zig's Scanner.readIo.
func (s *ProcScanner) readIo(pid int32, same bool, name string, keep *int, buf []byte) ([]byte, bool) {
	if same {
		if o := s.prev[pid]; o.ioFd >= 0 {
			fd := o.ioFd
			o.ioFd = -1
			s.prev[pid] = o
			if t, err := preadOnce(fd, buf); err == nil {
				*keep = fd
				return t, true
			}
			syscall.Close(fd)
			s.os.openFds = max(s.os.openFds-1, 0)
		}
	}
	fd, ok := s.openProc(name, "io")
	if !ok {
		return nil, false
	}
	t, err := preadOnce(fd, buf)
	if err != nil {
		syscall.Close(fd)
		return nil, false
	}
	if same && s.os.openFds < s.os.fdBudget {
		*keep = fd
		s.os.openFds++
	} else {
		syscall.Close(fd)
	}
	return t, true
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
			if t, err := preadOnce(fd, buf[:]); err == nil {
				text, haveText = t, true
			} else {
				syscall.Close(fd)
				s.os.openFds = max(s.os.openFds-1, 0)
				fd = -1
			}
		}
		if !haveText {
			f, ok := s.openProc(name, "stat")
			if !ok {
				continue
			}
			fd = f
			t, err := preadOnce(fd, buf[:])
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
		np := procPrev{start: st.Start, cpu: st.Ticks, statFd: fd, ioFd: -1}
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
			np.ioFd = old.ioFd
			if o := s.prev[pid]; o.ioFd >= 0 {
				o.ioFd = -1
				s.prev[pid] = o
			}
			if dt > 0 && np.hasIo {
				p.Rd, p.Wr = procs.Some(0), procs.Some(0)
			}
		} else if !(same && old.ioDenied) {
			var ib [512]byte
			if t, ok := s.readIo(pid, same, name, &np.ioFd, ib[:]); ok {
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
	if t, ok := s.readProcFile(strconv.Itoa(int(p.Pid)), "status", sb[:], true); ok {
		if uid, ok := procs.ParseStatusUID(t); ok {
			user = s.userName(uid)
		}
	}
	if wantArgs {
		var cb [512]byte
		if t, ok := s.readProcFile(strconv.Itoa(int(p.Pid)), "cmdline", cb[:], false); ok {
			args = procs.Cmdline(t, 512)
		}
	}
	return user, args
}
