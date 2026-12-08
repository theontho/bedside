package jobs

// Process trees of agent-coord leases (macOS job tracking; port of the Tree in
// jobs.zig). The walk is portable so the tests run everywhere.
//
// CPU is exact for processes reaped inside the tree: a vanished member's last
// counted time becomes a credit of its parent that offsets the jump of the
// parent's child time when it reaps it. Disk bytes and energy are own counters
// only: a child's activity after its last sample (and all of a child that
// lived less than one 2 s tick) is not counted. Processes that leave the tree
// (reparented to launchd) stop counting.

import (
	"math"
	"sort"
)

// procEntry is one process of the system process table (KERN_PROC_ALL).
type procEntry struct {
	pid, ppid int32
	startUs   uint64
}

// procUsage holds the cumulative counters of one process (proc_pid_rusage):
// CPU in ns (own and of its reaped children), disk bytes, energy nJ, and its
// footprint now.
type procUsage struct {
	u, s, cu, cs, rd, wr, e, mem uint64
	hasE                         bool
}

// procSource is the process table and per-process counters (macOS).
type procSource interface {
	// load takes a snapshot of every process, sorted by ppid, then pid.
	load(out []procEntry) ([]procEntry, bool)
	read(pid int32) (procUsage, bool)
}

const treeMaxMembers = 4096

type treeMember struct {
	pid, ppid int32
	startUs   uint64
	use       procUsage
	// CPU already counted for vanished children that the parent's reaped
	// child time has not absorbed yet
	credU, credS uint64
	readOK       bool
}

// procTree is a lease's process tree: its members at the last tick and
// monotonic totals.
type procTree struct {
	members, next        []treeMember
	u, s, rd, wr, e, mem uint64
	hasE                 bool
}

func sortProcEntries(p []procEntry) {
	sort.Slice(p, func(a, b int) bool {
		if p[a].ppid != p[b].ppid {
			return p[a].ppid < p[b].ppid
		}
		return p[a].pid < p[b].pid
	})
}

func addu(a, b uint64) uint64 {
	if a+b < a {
		return math.MaxUint64
	}
	return a + b
}

func treeByPid(list []treeMember, pid int32) *treeMember {
	i := sort.Search(len(list), func(k int) bool { return list[k].pid >= pid })
	if i < len(list) && list[i].pid == pid {
		return &list[i]
	}
	return nil
}

func treeFind(list []treeMember, pid int32, startUs uint64) *treeMember {
	if m := treeByPid(list, pid); m != nil && m.startUs == startUs {
		return m
	}
	return nil
}

// sample walks the tree of root in procs (sorted by ppid, then pid) and adds
// what its members used since the last call. False: the root is gone (or its
// pid now names another process).
func (tr *procTree) sample(procs []procEntry, root int32, rootStartUs uint64, read func(int32) (procUsage, bool)) bool {
	ri := -1
	for i, p := range procs {
		if p.pid == root {
			ri = i
			break
		}
	}
	if ri < 0 || procs[ri].startUs != rootStartUs {
		return false
	}
	tr.next = append(tr.next[:0], treeMember{pid: procs[ri].pid, ppid: procs[ri].ppid, startUs: procs[ri].startUs})
	// breadth of the walk: members are appended in visit order
	for k := 0; k < len(tr.next); k++ {
		pid := tr.next[k].pid
		lo := sort.Search(len(procs), func(i int) bool { return procs[i].ppid >= pid })
		for i := lo; i < len(procs) && procs[i].ppid == pid; i++ {
			c := procs[i]
			if c.pid == pid || c.pid <= 0 {
				continue
			}
			if len(tr.next) >= treeMaxMembers {
				break
			}
			tr.next = append(tr.next, treeMember{pid: c.pid, ppid: c.ppid, startUs: c.startUs})
		}
	}
	sort.Slice(tr.next, func(a, b int) bool { return tr.next[a].pid < tr.next[b].pid })
	for i := range tr.next {
		if u, ok := read(tr.next[i].pid); ok {
			tr.next[i].use = u
			tr.next[i].readOK = true
		}
	}
	old := tr.members
	for i := range tr.next {
		m := &tr.next[i]
		if m.readOK {
			continue
		}
		// unreadable now: keep the last counters
		if o := treeFind(old, m.pid, m.startUs); o != nil {
			m.use = o.use
			m.use.mem = 0
		}
	}
	// members that vanished: their counted CPU goes to the parent's credit
	for i := range old {
		o := &old[i]
		if treeFind(tr.next, o.pid, o.startUs) != nil {
			continue
		}
		if p := treeByPid(tr.next, o.ppid); p != nil {
			p.credU = addu(p.credU, addu(addu(o.use.u, o.use.cu), o.credU))
			p.credS = addu(p.credS, addu(addu(o.use.s, o.use.cs), o.credS))
		}
	}
	var totalMem uint64
	anyE := false
	for i := range tr.next {
		m := &tr.next[i]
		var o treeMember
		if op := treeFind(old, m.pid, m.startUs); op != nil {
			o = *op
		}
		dcu := satSub(m.use.cu, o.use.cu)
		cred := addu(o.credU, m.credU)
		take := min(dcu, cred)
		dcu -= take
		m.credU = cred - take
		tr.u = addu(tr.u, addu(satSub(m.use.u, o.use.u), dcu))
		dcs := satSub(m.use.cs, o.use.cs)
		cred = addu(o.credS, m.credS)
		take = min(dcs, cred)
		dcs -= take
		m.credS = cred - take
		tr.s = addu(tr.s, addu(satSub(m.use.s, o.use.s), dcs))
		tr.rd = addu(tr.rd, satSub(m.use.rd, o.use.rd))
		tr.wr = addu(tr.wr, satSub(m.use.wr, o.use.wr))
		tr.e = addu(tr.e, satSub(m.use.e, o.use.e))
		if m.readOK {
			totalMem = addu(totalMem, m.use.mem)
		}
		anyE = anyE || m.use.hasE
	}
	tr.mem = totalMem
	tr.hasE = anyE
	tr.members, tr.next = tr.next, tr.members
	return true
}
