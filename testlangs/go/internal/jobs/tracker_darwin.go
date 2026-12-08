//go:build darwin

package jobs

import (
	"encoding/binary"

	"vitals/internal/collect"
	"vitals/internal/config"
)

// macProcs is the process table (sysctl KERN_PROC_ALL) and proc_pid_rusage.
type macProcs struct {
	raw          []byte
	tbNum, tbDen uint64
	v6OK         bool
}

// load parses struct kinfo_proc (LP64, arm64 and x86_64: 648 bytes;
// kp_proc.p_starttime (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560).
func (m *macProcs) load(out []procEntry) ([]procEntry, bool) {
	const kp = 648
	b, ok := collect.KinfoAll(&m.raw)
	if !ok {
		return out, false
	}
	le := binary.LittleEndian
	for i := 0; i+kp <= len(b); i += kp {
		r := b[i : i+kp]
		sec := int64(le.Uint64(r[0:]))
		usec := int32(le.Uint32(r[8:]))
		out = append(out, procEntry{
			pid:     int32(le.Uint32(r[40:])),
			ppid:    int32(le.Uint32(r[560:])),
			startUs: uint64(max(sec, 0))*1_000_000 + uint64(max(usec, 0)),
		})
	}
	sortProcEntries(out)
	return out, true
}

// read is proc_pid_rusage: v6 for energy, v4 before macOS 14.
func (m *macProcs) read(pid int32) (procUsage, bool) {
	var f [80]uint64
	v6 := true
	if !collect.Rusage(pid, 6, &f) {
		v6 = false
		if m.v6OK || !collect.Rusage(pid, 4, &f) {
			return procUsage{}, false
		}
	}
	if v6 {
		m.v6OK = true
	}
	ns := func(x uint64) uint64 {
		if x > ^uint64(0)/m.tbNum {
			return ^uint64(0) / m.tbDen
		}
		return x * m.tbNum / m.tbDen
	}
	u := procUsage{u: ns(f[0]), s: ns(f[1]), cu: ns(f[10]), cs: ns(f[11]), rd: f[16], wr: f[17], mem: f[7], hasE: v6}
	if v6 {
		u.e = f[40]
	}
	return u, true
}

// NewTracker creates the job tracker: on macOS each lease's process tree.
func NewTracker(cfg *config.Config, col collect.Collector) (*Tracker, error) {
	t, err := newTracker(cfg, nil)
	if err != nil {
		return nil, err
	}
	m := &macProcs{}
	m.tbNum, m.tbDen = collect.Timebase()
	t.src = m
	return t, nil
}
