/* Job files (every platform) and, on Linux, the tracker against a fake
 * cgroup tree and agent-coord state.json. */
#include <signal.h>
#ifndef _WIN32
#include <sys/wait.h>
#endif
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

#include "jobs.h"
#include "json.h"
#include "test.h"

TEST(jobs_leases_slice_extracts_array) {
    const char s[] = "{\"leases\": [{\"id\": \"L1\", \"label\": \"a ] b\", \"locks\": [\"gpu\"], \"cores\": 4.0}, "
                     "{\"id\": \"L2\", \"x\": {\"y\": [1]}}], \"queue\": [], \"messages\": [{\"text\": \"x\"}]}";
    str_t sl;
    CHECK(jobs_leases_slice(s, sizeof s - 1, &sl));
    CHECK(sl.n > 14 && !memcmp(sl.p, "[{\"id\": \"L1\"", 12));
    CHECK(sl.p[sl.n - 2] == '}' && sl.p[sl.n - 1] == ']');
    jval_t v;
    CHECK_EQ(json_parse(sl.p, sl.n, &v), 0);
    CHECK(v.type == J_ARR && v.n == 2);
    json_free(&v);
    CHECK(!jobs_leases_slice("", 0, &sl));
    const char bad[] = "{\"leases\": 5}";
    CHECK(!jobs_leases_slice(bad, sizeof bad - 1, &sl));
    const char torn[] = "{\"leases\": [{\"id\": \"L1\"";
    CHECK(!jobs_leases_slice(torn, sizeof torn - 1, &sl));
    const char esc[] = "{\"leases\":[\"a\\\"]\"]}";
    CHECK(jobs_leases_slice(esc, sizeof esc - 1, &sl));
    CHECK_EQ(sl.n, 8);
}

static void write_frame(buf_t *out, const buf_t *p) {
    buf_u32(out, (uint32_t)p->len);
    buf_u32(out, crc32(p->p, p->len));
    buf_bytes(out, p->p, p->len);
}

TEST(jobs_block_encode_and_read_back) {
    char *dir = test_tmpdir("jobs");
    static int32_t block[JOBS_NSERIES][JOBS_BLOCK_SLOTS];
    for (int s = 0; s < JOBS_NSERIES; s++)
        for (int i = 0; i < JOBS_BLOCK_SLOTS; i++) block[s][i] = INT32_MIN;
    for (int i = 0; i < JOBS_BLOCK_SLOTS; i++) block[0][i] = i * 10;
    block[2][3] = 512;
    scratch_t sc = {0};
    buf_t p = {0}, frame = {0};
    const int64_t start = 1796600000;
    jobs_encode_block(&p, &sc, "L42", "agent-coord-L42-1.scope", start, block);
    write_frame(&frame, &p);
    /* a second job in the same file is skipped by key */
    buf_t p2 = {0};
    jobs_encode_block(&p2, &sc, "L7", "agent-coord-L7-1.scope", start, block);
    write_frame(&frame, &p2);
    /* a block whose start is absurd must not overflow the range math */
    buf_t p3 = {0};
    jobs_encode_block(&p3, &sc, "L42", "x", INT64_MAX - 10, block);
    write_frame(&frame, &p3);
    buf_bytes(&frame, "\x09\x00\x00", 3); /* torn tail */
    char name[64];
    snprintf(name, sizeof name, "%lld.vjs", (long long)(start - start % 86400));
    CHECK_EQ(write_atomic(dir, name, frame.p, frame.len), 0);
    result_t res;
    jobs_read_series(dir, str_c("L42"), 0, &res);
    series_result_t *cpu = result_find(&res, "cpu");
    CHECK(cpu != NULL);
    if (cpu) {
        CHECK_EQ(cpu->scale, 100);
        CHECK_EQ(cpu->aggs[0].n, 1);
        CHECK_EQ(cpu->aggs[1].max, 10);
    }
    series_result_t *mem = result_find(&res, "mem");
    CHECK(mem && mem->aggs[3].min == 512);
    CHECK(!strcmp(res.tier, "job"));
    CHECK_EQ(res.start, start);
    CHECK_EQ(res.step, 2);
    result_free(&res);
    /* lookup by unit works too; unknown keys give an empty 1-bucket result */
    jobs_read_series(dir, str_c("agent-coord-L7-1.scope"), 0, &res);
    CHECK(result_find(&res, "cpu")->aggs[2].n == 1);
    result_free(&res);
    jobs_read_series(dir, str_c("nope"), 0, &res);
    CHECK_EQ(res.nb, 1);
    CHECK_EQ(res.start, 0);
    result_free(&res);
    buf_free(&p);
    buf_free(&p2);
    buf_free(&p3);
    buf_free(&frame);
    scratch_free(&sc);
    test_rmtree(dir);
    free(dir);
}

TEST(jobs_month_math) {
    char m[8];
    month_name(1796600000, m);
    CHECK_STR(m, "2026-12");
    CHECK_EQ(jobs_month_start(2026, 12), 1796083200);
    CHECK_EQ(jobs_month_start(2027, 1), 1798761600);
    CHECK_EQ(jobs_month_start(1970, 1), 0);
}

#ifdef __linux__
#include "collect.h"

static void put(const char *dir, const char *name, const char *text) {
    char *p = xasprintf("%s/%s", dir, name);
    FILE *f = fopen(p, "w");
    fputs(text, f);
    fclose(f);
    free(p);
}

TEST(jobs_tracker_fake_cgroups) {
    char *root = test_tmpdir("tracker");
    char *cg = xasprintf("%s/cg", root), *slice = xasprintf("%s/cg/app.slice", root);
    char *scope = xasprintf("%s/agent-coord-L9-123.scope", slice), *ac = xasprintf("%s/ac", root);
    char *data = xasprintf("%s/data", root);
    mkdirp(scope);
    mkdirp(ac);
    put(ac, "state.json",
        "{\"leases\": [{\"id\": \"L9\", \"agent\": \"bob\", \"label\": \"build \\\"x\\\"\", \"repo\": \"r\", "
        "\"cores\": 4, \"mem\": 1073741824, \"granted\": 1000, \"locks\": [\"gpu\", \"nas\"]}]}");
    put(scope, "cpu.stat", "usage_usec 1000000\nuser_usec 800000\nsystem_usec 200000\n");
    put(scope, "memory.current", "104857600\n");
    put(scope, "memory.peak", "209715200\n");
    put(scope, "io.stat", "8:0 rbytes=0 wbytes=0\n");
    put(scope, "cpu.pressure", "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n");
    config_t cfg;
    memset(&cfg, 0, sizeof cfg);
    cfg.data_dir = data;
    cfg.agent_coord_dir = ac;
    cfg.cgroup_root = cg;
    cfg.jobs_retention = 86400 * 30;
    registry_t reg = {0};
    collector_t *col = collector_new(&reg);
    tracker_t *t = tracker_new(&cfg, col);
    CHECK(t != NULL);
    int64_t now = now_s();
    now -= now % 2;
    tracker_tick(t, now, col);
    sleep_ms(1100);
    put(scope, "cpu.stat", "usage_usec 3000000\nuser_usec 2500000\nsystem_usec 500000\n");
    tracker_tick(t, now + 2, col);
    buf_t j = {0};
    tracker_json(t, &j, 0);
    buf_byte(&j, 0);
    const char *js = (const char *)j.p;
    CHECK(strstr(js, "\"lease\":\"L9\"") != NULL);
    CHECK(strstr(js, "\"label\":\"build \\\"x\\\"\"") != NULL);
    CHECK(strstr(js, "\"locks\":\"gpu,nas\"") != NULL);
    CHECK(strstr(js, "\"start\":1000,") != NULL);
    CHECK(strstr(js, "\"mem_peak\":209715200") != NULL);
    CHECK(strstr(js, "\"cpu_user_s\":2.5") != NULL);
    CHECK(strstr(js, "\"now\":{\"cpu\":") != NULL);
    jval_t v;
    CHECK_EQ(json_parse(js, strlen(js), &v), 0);
    json_free(&v);
    result_t res;
    CHECK_EQ(tracker_series(t, str_c("L9"), &res), 0);
    series_result_t *cpu = result_find(&res, "cpu");
    bool any = false;
    for (size_t b = 0; cpu && b < res.nb; b++) any = any || cpu->aggs[b].n > 0;
    CHECK(any);
    result_free(&res);
    buf_free(&j);
    tracker_free(t);
    /* tracker_free persists the live accumulators for a restart */
    char *ls = xasprintf("%s/jobs/live.state", data);
    char lb[256];
    const char *st = read_small(ls, lb, sizeof lb);
    CHECK(st && starts_with(st, "agent-coord-L9-123.scope 1000 "));
    free(ls);
    collector_free(col);
    reg_free(&reg);
    test_rmtree(root);
    free(root);
    free(cg);
    free(slice);
    free(scope);
    free(ac);
    free(data);
}
#endif

typedef struct {
    int32_t pid;
    proc_usage_t u;
} fake_use_t;

static bool fake_read(void *ctx, int32_t pid, proc_usage_t *out) {
    for (fake_use_t *f = ctx; f->pid; f++)
        if (f->pid == pid) {
            *out = f->u;
            return true;
        }
    return false;
}

TEST(jobs_process_tree_reaped_children_counted_once) {
    proc_tree_t tr = {0};
    /* root 10 -> child 11 -> grandchild 12; 99 is unrelated */
    proc_entry_t p1[] = {{99, 1, 1}, {10, 1, 5}, {11, 10, 6}, {12, 11, 7}};
    proc_entries_sort(p1, 4);
    fake_use_t u[] = {{99, {.u = 1000}}, {10, {.u = 100, .mem = 1}}, {11, {.u = 200, .s = 20, .rd = 5, .mem = 2}},
                      {12, {.u = 300, .e = 7, .has_e = true, .mem = 4}}, {0, {0}}};
    CHECK(proc_tree_sample(&tr, p1, 4, 10, 5, fake_read, u));
    CHECK_EQ(tr.u, 600);
    CHECK_EQ(tr.mem, 7);
    CHECK(tr.has_e);
    /* 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10 */
    proc_entry_t p2[] = {{99, 1, 1}, {10, 1, 5}, {11, 10, 6}};
    proc_entries_sort(p2, 3);
    u[2].u = (proc_usage_t){.u = 210, .s = 20, .cu = 350, .rd = 9, .mem = 2};
    CHECK(proc_tree_sample(&tr, p2, 3, 10, 5, fake_read, u));
    CHECK_EQ(tr.u, 660);
    CHECK_EQ(tr.rd, 9);
    CHECK_EQ(tr.e, 7);
    /* 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
     * lived and was reaped in between (child time +40) */
    proc_entry_t p3[] = {{10, 1, 5}, {14, 1, 9}};
    proc_entries_sort(p3, 2);
    u[1].u = (proc_usage_t){.u = 100, .cu = 210 + 350 + 40, .mem = 1};
    CHECK(proc_tree_sample(&tr, p3, 2, 10, 5, fake_read, u));
    CHECK_EQ(tr.u, 700);
    CHECK_EQ(tr.s, 20);
    /* a pid reused by another process: the root is gone */
    proc_entry_t p4[] = {{10, 1, 50}};
    CHECK(!proc_tree_sample(&tr, p4, 1, 10, 5, fake_read, u));
    CHECK(!proc_tree_sample(&tr, p4, 0, 10, 5, fake_read, u));
    proc_tree_free(&tr);
}

#ifdef __APPLE__
#include "collect.h"

/* The tracker against a real process tree: this test's own child. */
TEST(jobs_tracker_macos_process_tree) {
    char *root = test_tmpdir("mactracker");
    char *ac = xasprintf("%s/ac", root), *data = xasprintf("%s/data", root);
    mkdirp(ac);
    pid_t child = fork();
    if (child == 0) {
        volatile uint64_t x = 0;
        for (;;) x++;
    }
    char *state = xasprintf("{\"leases\": [{\"id\": \"L7\", \"agent\": \"bob\", \"label\": \"t\", \"pid\": %d, "
                            "\"cores\": 1, \"mem\": 1073741824, \"granted\": %lld}]}",
                            (int)child, (long long)now_s());
    char *sp = xasprintf("%s/state.json", ac);
    FILE *f = fopen(sp, "w");
    fputs(state, f);
    fclose(f);
    config_t cfg;
    memset(&cfg, 0, sizeof cfg);
    cfg.data_dir = data;
    cfg.agent_coord_dir = ac;
    cfg.jobs_retention = 86400 * 30;
    registry_t reg = {0};
    collector_t *col = collector_new(&reg);
    tracker_t *t = tracker_new(&cfg, col);
    CHECK(t != NULL);
    int64_t now = now_s();
    now -= now % 2;
    tracker_tick(t, now, col);
    sleep_ms(1100);
    tracker_tick(t, now + 2, col);
    buf_t j = {0};
    tracker_json(t, &j, 0);
    buf_byte(&j, 0);
    const char *js = (const char *)j.p;
    char unit[64];
    snprintf(unit, sizeof unit, "\"unit\":\"pid-%d\"", (int)child);
    CHECK(strstr(js, "\"lease\":\"L7\"") != NULL);
    CHECK(strstr(js, unit) != NULL);
    CHECK(strstr(js, "\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null") != NULL);
    CHECK(strstr(js, "\"now\":{\"cpu\":") != NULL);
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
    buf_free(&j);
    tracker_free(t);
    collector_free(col);
    reg_free(&reg);
    test_rmtree(root);
    free(root);
    free(ac);
    free(data);
    free(state);
    free(sp);
}
#endif
