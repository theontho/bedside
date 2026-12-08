// The Zig fix-up round 3 (parity/REPORT.md, "Fixes on branch zig-fixes3"):
// the adaptive process scan period, the mean package power over a scan
// window, interval= in the P header, and the LZMA range-coder end check.
#include <fcntl.h>
#include <sys/stat.h>
#include <math.h>
#include <stdlib.h>
#include <unistd.h>

#import "VTProcs.h"
#import "VTXz.h"
#import "test.h"

TEST(scan_period_2s_up_to_about_1000_processes_4s_above_with_hysteresis) {
    const uint64_t S = PROCS_PERIOD_SMALL_NS, L = PROCS_PERIOD_LARGE_NS;
    CHECK(procs_next_period(S, 0) == S);
    CHECK(procs_next_period(S, 1100) == S);
    CHECK(procs_next_period(S, 1101) == L);
    CHECK(procs_next_period(L, 1101) == L);
    CHECK(procs_next_period(L, 1000) == L); // between: no flapping
    CHECK(procs_next_period(L, 900) == L);
    CHECK(procs_next_period(L, 899) == S);
    CHECK(procs_next_period(S, 1000) == S);
    power_mean_t m = {0};
    double w = 0;
    CHECK(power_mean_take(&m, true, 7, &w) && w == 7);
    CHECK(!power_mean_take(&m, false, 0, &w));
    power_mean_add(&m, true, 10);
    power_mean_add(&m, false, 5);
    power_mean_add(&m, true, NAN);
    power_mean_add(&m, true, 20);
    CHECK(power_mean_take(&m, true, 99, &w) && w == 15);
    CHECK(power_mean_take(&m, true, 99, &w) && w == 99); // cleared
}

TEST(p_header_carries_interval) {
    const char *t = "sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n";
    phdr_t h;
    prow_t rows[1];
    procs_parse(t, strlen(t), &h, rows, 1);
    CHECK(h.interval == 4);
    CHECK_EQ(h.procs, 412);
    const char *old = "sort=cpu\nwindow=1.00\n\n";
    procs_parse(old, strlen(old), &h, rows, 1);
    CHECK(h.interval == 0); // older daemon: not sent
}

static size_t unhex3(const char *h, uint8_t *out) {
    size_t n = 0;
    for (; h[0] && h[1]; h += 2) {
        unsigned v;
        sscanf(h, "%2x", &v);
        out[n++] = (uint8_t)v;
    }
    return n;
}

static int xz_try(const uint8_t *in, size_t n, const char **err, buf_t *out) {
    *err = NULL;
    out->len = 0;
    return xz_decode(in, n, out, err);
}

TEST(xz_an_lzma_chunk_whose_range_coder_does_not_end_at_code_0_is_corrupt) {
    // python lzma.compress(text, check=CHECK_CRC32, preset=0): one LZMA
    // chunk, its data at bytes 30..85
    const char *text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n";
    uint8_t good[128];
    size_t n = unhex3("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a", good);
    buf_t out = {0};
    const char *err;
    CHECK(xz_try(good, n, &err, &out) == 0 && out.len == strlen(text) && !memcmp(out.p, text, out.len));
    // the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
    uint8_t bad[128];
    memcpy(bad, good, n);
    bad[84] ^= 0x01;
    CHECK(xz_try(bad, n, &err, &out) != 0 && err && !strcmp(err, "ReadFailed"));
    // every one of the 440 single-bit flips of the LZMA data is rejected
    int decoded = 0;
    for (int i = 30; i < 85; i++)
        for (int bit = 0; bit < 8; bit++) {
            uint8_t y[128];
            memcpy(y, good, n);
            y[i] ^= (uint8_t)(1u << bit);
            if (xz_try(y, n, &err, &out) == 0) {
                fprintf(stderr, "  flip %d.%d decoded\n", i, bit);
                decoded++;
            }
        }
    CHECK_EQ(decoded, 0);
    buf_free(&out);
}

#if VT_LINUX
static void put(const char *dir, const char *name, const char *text) {
    mkdir(dir, 0700);
    char p[512];
    snprintf(p, sizeof p, "%s/%s", dir, name);
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0);
    if (fd < 0) return;
    CHECK(write(fd, text, strlen(text)) == (ssize_t)strlen(text));
    close(fd);
}

static void fake_proc(const char *root, int pid, unsigned long long ticks, unsigned long long start,
                      unsigned long long rd) {
    char d[512], t[512];
    snprintf(d, sizeof d, "%s/%d", root, pid);
    snprintf(t, sizeof t, "%d (x y) S 1 1 1 0 -1 0 0 0 0 0 %llu 0 0 0 20 0 1 0 %llu 100 25 0\n", pid, ticks, start);
    put(d, "stat", t);
    snprintf(t, sizeof t, "rchar: 1\nread_bytes: %llu\nwrite_bytes: 0\n", rd);
    put(d, "io", t);
}

static void fake_stat_only(const char *root, int pid) {
    char d[512], t[512];
    snprintf(d, sizeof d, "%s/%d", root, pid);
    snprintf(t, sizeof t, "%d (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 %d 100 25 0\n", pid, pid);
    put(d, "stat", t);
}

static void rm_pid(const char *root, int pid) {
    char p[512];
    snprintf(p, sizeof p, "%s/%d/stat", root, pid);
    unlink(p);
    snprintf(p, sizeof p, "%s/%d", root, pid);
    rmdir(p);
}

static const proc_t *find_proc(const pscanner_t *s, int32_t pid) {
    for (size_t i = 0; i < pscanner_count(s); i++)
        if (pscanner_list(s)[i].pid == pid) return &pscanner_list(s)[i];
    return NULL;
}

TEST(linux_fake_proc_root_period_follows_the_process_count_rates_over_elapsed_time) {
    NSString *dir = VTTestTmpdir("fakeproc-period");
    const char *root = dir.UTF8String;
    fake_proc(root, 100, 1000, 77, 0);
    fake_proc(root, 200, 500, 88, 0);
    // 1,148 idle processes: 1,150 in all
    for (int i = 0; i < 1148; i++) fake_stat_only(root, 1000 + i);
    pscanner_t *s = pscanner_new_at(root);
    const uint64_t ms = 1000000ULL;
    CHECK(pscanner_period(s) == PROCS_PERIOD_SMALL_NS);
    pscanner_scan(s, 1000 * ms, true, 10);
    CHECK_EQ(pscanner_count(s), 1150);
    // above 1,100: 4 s, but the scan after a first reading comes at 2 s
    CHECK(pscanner_period(s) == PROCS_PERIOD_LARGE_NS);
    CHECK(pscanner_period_now(s) == PROCS_PERIOD_SMALL_NS);
    CHECK(!pscanner_due(s, 2900 * ms, 0) && pscanner_due(s, 3000 * ms, 0));
    pscanner_scan(s, 3000 * ms, true, 10);
    CHECK(pscanner_period_now(s) == PROCS_PERIOD_LARGE_NS);
    CHECK(!pscanner_due(s, 6900 * ms, 0) && pscanner_due(s, 6900 * ms, 100 * ms) && pscanner_due(s, 7000 * ms, 0));
    buf_t b = {0};
    pscanner_write(s, &b, PK_CPU, 1, false);
    phdr_t h;
    prow_t rows[1];
    procs_parse((const char *)b.p, b.len, &h, rows, 1);
    CHECK(h.interval == 4);
    CHECK_EQ(h.procs, 1150);
    buf_free(&b);

    // 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
    // too; package power over the window is 12 W: rates are per second of
    // the 4 s, not of 2 s
    fake_proc(root, 100, 1200, 77, 8192);
    fake_proc(root, 200, 700, 88, 0);
    pscanner_scan(s, 7000 * ms, true, 12);
    const proc_t *p = find_proc(s, 100);
    CHECK(fabs(pscanner_window(s) - 4) < 1e-9);
    CHECK(p && p->has_cpu && fabs(p->cpu - 50) < 0.001);
    CHECK(p && p->has_rd && p->rd == 2048);
    CHECK(p && p->has_watts && fabs(p->watts - 6) < 0.001); // half the ticks
    const proc_t *q = find_proc(s, 200);
    CHECK(q && q->has_watts && fabs(q->watts - 6) < 0.001);
    const proc_t *z = find_proc(s, 1000);
    CHECK(z && z->has_cpu && z->cpu == 0);

    // down to 950 (between the thresholds): stays at 4 s
    for (int i = 948; i < 1148; i++) rm_pid(root, 1000 + i);
    pscanner_scan(s, 11000 * ms, true, 10);
    CHECK_EQ(pscanner_count(s), 950);
    CHECK(pscanner_period(s) == PROCS_PERIOD_LARGE_NS);
    // below 900: back to 2 s
    for (int i = 848; i < 948; i++) rm_pid(root, 1000 + i);
    pscanner_scan(s, 15000 * ms, true, 10);
    CHECK_EQ(pscanner_count(s), 850);
    CHECK(pscanner_period(s) == PROCS_PERIOD_SMALL_NS);
    // up to 1,050 (between): stays at 2 s
    for (int i = 848; i < 1048; i++) fake_stat_only(root, 1000 + i);
    pscanner_scan(s, 17000 * ms, true, 10);
    CHECK_EQ(pscanner_count(s), 1050);
    CHECK(pscanner_period(s) == PROCS_PERIOD_SMALL_NS);
    // a pause keeps the period (it follows the host) but needs a new window
    pscanner_reset(s);
    CHECK(pscanner_due(s, 17001 * ms, 0));
    CHECK(pscanner_period_now(s) == PROCS_PERIOD_SMALL_NS);
    pscanner_free(s);
    VTTestRmtree(dir);
}
#endif
