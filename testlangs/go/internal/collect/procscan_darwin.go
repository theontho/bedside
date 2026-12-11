//go:build darwin

package collect

/*
#include <stdlib.h>
#include "macos_darwin.h"
*/
import "C"

import (
	"bytes"
	"context"
	"os"
	"os/exec"
	"strings"
	"time"
	"unsafe"

	"vitals/internal/procs"
	"vitals/internal/sys"
)

// macOS: proc_pid_rusage for processes of the daemon's user only (others are
// counted as unreadable): CPU time, phys_footprint, disk bytes and
// ri_energy_nj (measured energy). Network per process comes from
// /usr/bin/nettop, run once per refresh while a client sorts by network.
type procOS struct {
	pids     []C.int
	tbNum    uint64
	tbDen    uint64
	netOk    bool
	netUntil uint64
	netLast  uint64
	netPrev  map[int32][2]uint64
	netRates map[int32][2]float64
	argsBuf  []byte
	v6Ok     bool // proc_pid_rusage v6 works on this kernel
}

func (s *ProcScanner) initOS() {
	s.os.tbNum, s.os.tbDen = 1, 1
	var n, d C.uint32_t
	if C.vg_timebase(&n, &d) == 0 {
		s.os.tbNum, s.os.tbDen = uint64(n), uint64(d)
	}
	if st, err := os.Stat("/usr/bin/nettop"); err == nil && st.Mode()&0o111 != 0 {
		s.os.netOk = true
	}
	s.os.netPrev = map[int32][2]uint64{}
	s.os.netRates = map[int32][2]float64{}
}

func (s *ProcScanner) netOK() bool                   { return s.os.netOk }
func (s *ProcScanner) closeFds(m map[int32]procPrev) {}
func (s *ProcScanner) OpenFds() int                  { return 0 }

// listAllPids sizes the buffer from the kernel's count (plus slack; a full
// buffer is grown and asked again).
func (s *ProcScanner) listAllPids() []C.int {
	for {
		need := int(C.vg_listpids_need())
		want := max(need, 64) + 64
		if len(s.os.pids) < want {
			s.os.pids = make([]C.int, want+want/4)
		}
		n := int(C.vg_listpids(&s.os.pids[0], C.int(len(s.os.pids))))
		if n <= 0 {
			return nil
		}
		if n < len(s.os.pids) {
			return s.os.pids[:n]
		}
		s.os.pids = make([]C.int, len(s.os.pids)*2)
	}
}

func (s *ProcScanner) scanOS(dt, _ float64, _ bool) {
	var f [80]C.uint64_t
	for _, cpid := range s.listAllPids() {
		pid := int32(cpid)
		if pid <= 0 {
			continue
		}
		energyOk := true
		if C.vg_rusage(cpid, 6, &f[0]) != 0 {
			energyOk = false
			// macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6
			// worked, a failure means no access: skip the second call.
			if s.os.v6Ok || C.vg_rusage(cpid, 4, &f[0]) != 0 {
				s.unreadable++
				continue
			}
		}
		if energyOk {
			s.os.v6Ok = true
		}
		u := func(i int) uint64 { return uint64(f[i]) }
		cpuTicks := u(0) + u(1)
		if cpuTicks < u(0) {
			cpuTicks = ^uint64(0)
		}
		cpuNs := mulSat(cpuTicks, s.os.tbNum) / s.os.tbDen
		var energy uint64
		hasE := false
		if energyOk && u(40) > 0 {
			energy, hasE = u(40), true
		} else if u(31) > 0 {
			energy, hasE = u(31), true
		}
		p := procs.Proc{Pid: pid, Mem: procs.Some(float64(u(7)))}
		np := procPrev{start: u(8), cpu: cpuNs, rd: u(16), wr: u(17), hasIo: true, energy: energy, hasE: hasE, statFd: -1, ioFd: -1}
		if old, ok := s.prev[pid]; ok && old.start == np.start && dt > 0 {
			p.CPU = procs.Some(procs.F32(float64(satSubU(cpuNs, old.cpu)) / 1e9 / dt * 100))
			p.Rd = procs.Some(float64(satSubU(np.rd, old.rd)) / dt)
			p.Wr = procs.Some(float64(satSubU(np.wr, old.wr)) / dt)
			if hasE && old.hasE {
				p.Watts = procs.Some(procs.F32(float64(satSubU(energy, old.energy)) / 1e9 / dt))
			}
		}
		s.next[pid] = np
		s.list = append(s.list, p)
	}
}

// mulSat is Zig's *| for u64 (saturating), then the division follows.
func mulSat(a, b uint64) uint64 {
	if a != 0 && b > ^uint64(0)/a {
		return ^uint64(0)
	}
	return a * b
}

func (s *ProcScanner) afterScan(nowNs uint64) {
	if nowNs < s.os.netUntil && nowNs-min(nowNs, s.os.netLast) >= 4900_000_000 {
		s.sampleNet(nowNs)
	}
	if len(s.os.netRates) > 0 && nowNs < s.os.netUntil {
		for i := range s.list {
			if r, ok := s.os.netRates[s.list[i].Pid]; ok {
				s.list[i].Rx, s.list[i].Tx = procs.Some(r[0]), procs.Some(r[1])
			}
		}
	}
}

// sampleNet reads per-process network bytes from one run of nettop. Its
// counters are per open socket, so a closed socket lowers a total: such
// deltas count as 0.
func (s *ProcScanner) sampleNet(nowNs uint64) {
	if !s.os.netOk {
		return
	}
	dt := 0.0
	if s.os.netLast > 0 {
		dt = float64(nowNs-s.os.netLast) / 1e9
	}
	s.os.netLast = nowNs
	out, ok := runCapture([]string{"/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"}, 1500*time.Millisecond)
	if !ok {
		return
	}
	cur := map[int32][2]uint64{}
	clear(s.os.netRates)
	for _, line := range strings.Split(string(out), "\n") {
		pid, rx, tx, ok := procs.NettopLine(line)
		if !ok {
			continue
		}
		cur[pid] = [2]uint64{rx, tx}
		if dt > 0 {
			if p, ok := s.os.netPrev[pid]; ok {
				s.os.netRates[pid] = [2]float64{float64(satSubU(rx, p[0])) / dt, float64(satSubU(tx, p[1])) / dt}
			}
		}
	}
	s.os.netPrev = cur
}

// WantNet keeps network sampling on while a client sorts by network.
func (s *ProcScanner) WantNet(nowNs uint64) {
	if !s.os.netOk {
		return
	}
	was := nowNs < s.os.netUntil
	s.os.netUntil = nowNs + 10e9
	if !was {
		s.os.netLast = 0
		s.sampleNet(nowNs)
	}
}

// runCapture runs a program (no shell, empty environment) and collects its
// stdout, waiting at most d.
func runCapture(argv []string, d time.Duration) ([]byte, bool) {
	ctx, cancel := context.WithTimeout(context.Background(), d)
	defer cancel()
	cmd := exec.CommandContext(ctx, argv[0], argv[1:]...)
	cmd.Env = []string{}
	var out bytes.Buffer
	cmd.Stdout = &limitWriter{b: &out, max: 4 << 20}
	if err := cmd.Start(); err != nil {
		return nil, false
	}
	_ = cmd.Wait()
	return out.Bytes(), true
}

type limitWriter struct {
	b   *bytes.Buffer
	max int
}

func (w *limitWriter) Write(p []byte) (int, error) {
	if room := w.max - w.b.Len(); room > 0 {
		w.b.Write(p[:min(len(p), room)])
	}
	return len(p), nil
}

// details are the user and (if wanted) the command line of a row; the name
// is replaced by proc_name's longer one.
func (s *ProcScanner) details(p *procs.Proc, wantArgs bool) (string, string) {
	user, args := "", ""
	var nb [64]C.char
	if k := C.vg_proc_name(C.int(p.Pid), &nb[0], 64); k > 0 {
		p.SetName(C.GoStringN(&nb[0], k))
	}
	var uid C.uint32_t
	var comm [17]C.char
	if C.vg_proc_short(C.int(p.Pid), &uid, &comm[0]) == 0 {
		user = s.userName(uint32(uid))
		if p.Name == "" {
			p.SetName(C.GoString(&comm[0]))
		}
	}
	if wantArgs {
		// the argument area includes the environment: it can be far over a
		// page, and a short buffer fails the call
		if s.os.argsBuf == nil {
			s.os.argsBuf = make([]byte, 256*1024)
		}
		n := C.vg_procargs(C.int(p.Pid), (*C.char)(unsafe.Pointer(&s.os.argsBuf[0])), C.long(len(s.os.argsBuf)))
		if n >= 0 {
			args = procs.ProcArgs2(s.os.argsBuf[:n], 512)
		}
	}
	_ = sys.IsMacOS
	return user, args
}
