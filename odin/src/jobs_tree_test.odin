// Process tree accounting (jobs_tree.odin), as the Zig test.
package vitals

import "core:testing"

@(private = "file")
Fake_Usage :: map[i32]Proc_Usage

@(private = "file")
fake_read :: proc(ctx: rawptr, pid: i32) -> (Proc_Usage, bool) {
	m := (^Fake_Usage)(ctx)
	u, ok := m[pid]
	return u, ok
}

@(test)
test_process_tree_reaped_children_counted_once :: proc(t: ^testing.T) {
	u: Fake_Usage
	defer delete(u)
	tr: Proc_Tree
	defer proc_tree_destroy(&tr)
	// root 10 -> child 11 -> grandchild 12; 99 is unrelated
	p1 := [?]Proc_Entry{{99, 1, 1}, {10, 1, 5}, {11, 10, 6}, {12, 11, 7}}
	proc_entries_sort(p1[:])
	u[99] = {u = 1000}
	u[10] = {u = 100, mem = 1}
	u[11] = {u = 200, s = 20, rd = 5, mem = 2}
	u[12] = {u = 300, e = 7, mem = 4, has_e = true}
	testing.expect(t, proc_tree_sample(&tr, p1[:], 10, 5, fake_read, &u))
	testing.expect_value(t, tr.u, 600)
	testing.expect_value(t, tr.mem, 7)
	testing.expect(t, tr.has_e)
	// 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
	p2 := [?]Proc_Entry{{99, 1, 1}, {10, 1, 5}, {11, 10, 6}}
	proc_entries_sort(p2[:])
	u[11] = {u = 210, s = 20, cu = 350, rd = 9, mem = 2}
	testing.expect(t, proc_tree_sample(&tr, p2[:], 10, 5, fake_read, &u))
	testing.expect_value(t, tr.u, 660)
	testing.expect_value(t, tr.rd, 9)
	testing.expect_value(t, tr.e, 7)
	// 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
	// lived and was reaped in between (child time +40)
	p3 := [?]Proc_Entry{{10, 1, 5}, {14, 1, 9}}
	proc_entries_sort(p3[:])
	u[10] = {u = 100, cu = 210 + 350 + 40, mem = 1}
	testing.expect(t, proc_tree_sample(&tr, p3[:], 10, 5, fake_read, &u))
	testing.expect_value(t, tr.u, 700)
	testing.expect_value(t, tr.s, 20)
	// a pid reused by another process: the root is gone
	p4 := [?]Proc_Entry{{10, 1, 50}}
	testing.expect(t, !proc_tree_sample(&tr, p4[:], 10, 5, fake_read, &u))
	testing.expect(t, !proc_tree_sample(&tr, nil, 10, 5, fake_read, &u))
}
