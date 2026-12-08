// Process trees of agent-coord leases (macOS job tracking; port of the Tree in
// jobs.zig). The walk is portable so the tests run everywhere.
//
// CPU is exact for processes reaped inside the tree: a vanished member's last
// counted time becomes a credit of its parent that offsets the jump of the
// parent's child time when it reaps it. Disk bytes and energy are own counters
// only: a child's activity after its last sample (and all of a child that
// lived less than one 2 s tick) is not counted. Processes that leave the tree
// (reparented to launchd) stop counting.
package vitals

import "core:slice"

// One process of the system process table (macOS KERN_PROC_ALL).
Proc_Entry :: struct {
	pid, ppid: i32,
	start_us:  u64,
}

// Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and of
// its reaped children), disk bytes, energy nJ, and its footprint now.
Proc_Usage :: struct {
	u, s, cu, cs, rd, wr, e, mem: u64,
	has_e:                        bool,
}

TREE_MAX_MEMBERS :: 4096

Tree_Member :: struct {
	pid, ppid:      i32,
	start_us:       u64,
	use:            Proc_Usage,
	// CPU already counted for vanished children that the parent's reaped child
	// time has not absorbed yet
	cred_u, cred_s: u64,
	read_ok:        bool,
}

// A lease's process tree: its members at the last tick and monotonic totals.
Proc_Tree :: struct {
	members, next:         [dynamic]Tree_Member,
	u, s, rd, wr, e, mem:  u64,
	has_e:                 bool,
}

// A process's counters, or false.
Proc_Reader :: #type proc(ctx: rawptr, pid: i32) -> (Proc_Usage, bool)

// By ppid, then pid.
proc_entries_sort :: proc(p: []Proc_Entry) {
	slice.sort_by(p, proc(a, b: Proc_Entry) -> bool {return a.ppid != b.ppid ? a.ppid < b.ppid : a.pid < b.pid})
}

proc_tree_destroy :: proc(tr: ^Proc_Tree) {
	delete(tr.members)
	delete(tr.next)
}

@(private = "file")
addu :: #force_inline proc(a, b: u64) -> u64 {
	return a + b < a ? max(u64) : a + b
}

@(private = "file")
subs0 :: #force_inline proc(a, b: u64) -> u64 {
	return a > b ? a - b : 0
}

@(private = "file")
tree_by_pid :: proc(list: []Tree_Member, pid: i32) -> ^Tree_Member {
	lo, hi := 0, len(list)
	for lo < hi {
		mid := (lo + hi) / 2
		if list[mid].pid < pid do lo = mid + 1
		else do hi = mid
	}
	return lo < len(list) && list[lo].pid == pid ? &list[lo] : nil
}

@(private = "file")
tree_find :: proc(list: []Tree_Member, pid: i32, start_us: u64) -> ^Tree_Member {
	m := tree_by_pid(list, pid)
	return m != nil && m.start_us == start_us ? m : nil
}

// Walk the tree of root in procs (sorted by ppid, then pid) and add what its
// members used since the last call. False: the root is gone (or its pid now
// names another process).
proc_tree_sample :: proc(tr: ^Proc_Tree, procs: []Proc_Entry, root: i32, root_start_us: u64, read: Proc_Reader, ctx: rawptr) -> bool {
	ri := -1
	for p, i in procs {
		if p.pid == root {
			ri = i
			break
		}
	}
	if ri < 0 || procs[ri].start_us != root_start_us do return false
	clear(&tr.next)
	append(&tr.next, Tree_Member{pid = procs[ri].pid, ppid = procs[ri].ppid, start_us = procs[ri].start_us})
	// breadth of the walk: members are appended in visit order
	for k := 0; k < len(tr.next); k += 1 {
		pid := tr.next[k].pid
		lo, hi := 0, len(procs)
		for lo < hi {
			mid := (lo + hi) / 2
			if procs[mid].ppid < pid do lo = mid + 1
			else do hi = mid
		}
		for i := lo; i < len(procs) && procs[i].ppid == pid; i += 1 {
			c := procs[i]
			if c.pid == pid || c.pid <= 0 do continue
			if len(tr.next) >= TREE_MAX_MEMBERS do break
			append(&tr.next, Tree_Member{pid = c.pid, ppid = c.ppid, start_us = c.start_us})
		}
	}
	slice.sort_by(tr.next[:], proc(a, b: Tree_Member) -> bool {return a.pid < b.pid})
	for &m in tr.next {
		if u, ok := read(ctx, m.pid); ok {
			m.use = u
			m.read_ok = true
		}
	}
	old := tr.members[:]
	for &m in tr.next {
		if m.read_ok do continue
		// unreadable now: keep the last counters
		if o := tree_find(old, m.pid, m.start_us); o != nil {
			m.use = o.use
			m.use.mem = 0
		}
	}
	// members that vanished: their counted CPU goes to the parent's credit
	for &o in old {
		if tree_find(tr.next[:], o.pid, o.start_us) != nil do continue
		if p := tree_by_pid(tr.next[:], o.ppid); p != nil {
			p.cred_u = addu(p.cred_u, addu(addu(o.use.u, o.use.cu), o.cred_u))
			p.cred_s = addu(p.cred_s, addu(addu(o.use.s, o.use.cs), o.cred_s))
		}
	}
	total_mem: u64 = 0
	any_e := false
	for &m in tr.next {
		o: Tree_Member
		if op := tree_find(old, m.pid, m.start_us); op != nil do o = op^
		dcu := subs0(m.use.cu, o.use.cu)
		cred := addu(o.cred_u, m.cred_u)
		take := min(dcu, cred)
		dcu -= take
		m.cred_u = cred - take
		tr.u = addu(tr.u, addu(subs0(m.use.u, o.use.u), dcu))
		dcs := subs0(m.use.cs, o.use.cs)
		cred = addu(o.cred_s, m.cred_s)
		take = min(dcs, cred)
		dcs -= take
		m.cred_s = cred - take
		tr.s = addu(tr.s, addu(subs0(m.use.s, o.use.s), dcs))
		tr.rd = addu(tr.rd, subs0(m.use.rd, o.use.rd))
		tr.wr = addu(tr.wr, subs0(m.use.wr, o.use.wr))
		tr.e = addu(tr.e, subs0(m.use.e, o.use.e))
		if m.read_ok do total_mem = addu(total_mem, m.use.mem)
		any_e = any_e || m.use.has_e
	}
	tr.mem = total_mem
	tr.has_e = any_e
	tr.members, tr.next = tr.next, tr.members
	return true
}
