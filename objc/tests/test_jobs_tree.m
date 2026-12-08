// Process tree accounting for macOS jobs (VTJobsTree.m), as the Zig test.
#import "VTJobs.h"
#import "test.h"

static VTProcUsage tree_use[128];
static bool tree_have[128];

static bool tree_read(void *_Nullable ctx, int32_t pid, VTProcUsage *out) {
    if (pid < 0 || pid >= 128 || !tree_have[pid]) return false;
    *out = tree_use[pid];
    return true;
}

static void tree_set(int32_t pid, VTProcUsage u) {
    tree_use[pid] = u;
    tree_have[pid] = true;
}

TEST(jobs_process_tree_reaped_children_counted_once) {
    VTProcTree tr = {0};
    // root 10 -> child 11 -> grandchild 12; 99 is unrelated
    VTProcEntry p1[] = {{99, 1, 1}, {10, 1, 5}, {11, 10, 6}, {12, 11, 7}};
    vt_proc_entries_sort(p1, 4);
    tree_set(99, (VTProcUsage){.u = 1000});
    tree_set(10, (VTProcUsage){.u = 100, .mem = 1});
    tree_set(11, (VTProcUsage){.u = 200, .s = 20, .rd = 5, .mem = 2});
    tree_set(12, (VTProcUsage){.u = 300, .e = 7, .mem = 4, .has_e = true});
    CHECK(vt_proc_tree_sample(&tr, p1, 4, 10, 5, tree_read, NULL));
    CHECK(tr.u == 600 && tr.mem == 7 && tr.has_e);
    // 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
    VTProcEntry p2[] = {{99, 1, 1}, {10, 1, 5}, {11, 10, 6}};
    vt_proc_entries_sort(p2, 3);
    tree_set(11, (VTProcUsage){.u = 210, .s = 20, .cu = 350, .rd = 9, .mem = 2});
    CHECK(vt_proc_tree_sample(&tr, p2, 3, 10, 5, tree_read, NULL));
    CHECK(tr.u == 660 && tr.rd == 9 && tr.e == 7);
    // 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
    // lived and was reaped in between (child time +40)
    VTProcEntry p3[] = {{10, 1, 5}, {14, 1, 9}};
    vt_proc_entries_sort(p3, 2);
    tree_set(10, (VTProcUsage){.u = 100, .cu = 210 + 350 + 40, .mem = 1});
    CHECK(vt_proc_tree_sample(&tr, p3, 2, 10, 5, tree_read, NULL));
    CHECK(tr.u == 700 && tr.s == 20);
    // a pid reused by another process: the root is gone
    VTProcEntry p4[] = {{10, 1, 50}};
    CHECK(!vt_proc_tree_sample(&tr, p4, 1, 10, 5, tree_read, NULL));
    CHECK(!vt_proc_tree_sample(&tr, NULL, 0, 10, 5, tree_read, NULL));
    vt_proc_tree_free(&tr);
}
