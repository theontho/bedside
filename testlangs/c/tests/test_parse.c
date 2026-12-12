/* parse.c fixtures (the same as parse.zig's), fs helpers, the RAPL helper
 * protocol against a fake helper, and the fs collector on this machine. */
#include <math.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/stat.h>

#include "fs.h"
#include "parse.h"
#include "rapl.h"
#include "test.h"

#define NEAR(a, b) (fabs((a) - (b)) < 1e-9)
#define S(lit) lit, sizeof(lit) - 1

static const char stat_fixture[] = "cpu  1000 50 300 8000 100 10 20 0 0 0\n"
                                   "cpu0 500 25 150 4000 50 5 10 0 0 0\n"
                                   "cpu1 500 25 150 4000 50 5 10 0 0 0\n"
                                   "intr 12345 1 2 3\n"
                                   "ctxt 999\n"
                                   "btime 1700000000\n"
                                   "processes 4242\n"
                                   "procs_running 3\n"
                                   "procs_blocked 1\n";

TEST(parse_stat_and_split) {
    cpu_ticks_t cores[4];
    proc_stat_t st;
    parse_stat(S(stat_fixture), cores, 4, &st);
    CHECK_EQ(st.ncores, 2);
    CHECK_EQ(st.total[0], 1000);
    CHECK_EQ(st.forks, 4242);
    CHECK_EQ(st.procs_running, 3);
    CHECK_EQ(st.procs_blocked, 1);
    cpu_ticks_t later;
    memcpy(later, st.total, sizeof later);
    later[0] += 60;
    later[2] += 20;
    later[3] += 100;
    later[4] += 20;
    cpu_split_t s;
    CHECK(cpu_split(st.total, later, &s));
    CHECK(NEAR(s.busy, 40));
    CHECK(NEAR(s.usr, 30));
    CHECK(NEAR(s.iow, 10));
    CHECK(!cpu_split(st.total, st.total, &s));
    /* counters going backwards count as zero, never as huge deltas */
    later[0] = 0;
    CHECK(cpu_split(st.total, later, &s));
    CHECK(s.usr == 0);
    /* only `cap` cores are kept */
    parse_stat(S(stat_fixture), cores, 1, &st);
    CHECK_EQ(st.ncores, 1);
    int64_t bt;
    CHECK(parse_btime(S(stat_fixture), &bt));
    CHECK_EQ(bt, 1700000000);
}

TEST(parse_meminfo_fixture) {
    meminfo_t m;
    parse_meminfo(S("MemTotal:       65000000 kB\n"
                    "MemFree:         1000000 kB\n"
                    "MemAvailable:   30000000 kB\n"
                    "Buffers:          100000 kB\n"
                    "Cached:         20000000 kB\n"
                    "SwapCached:            0 kB\n"
                    "SReclaimable:     500000 kB\n"
                    "SwapTotal:       8000000 kB\n"
                    "SwapFree:        7000000 kB\n"
                    "SUnreclaim:       300000 kB\n"
                    "KernelStack:       20000 kB\n"
                    "PageTables:        60000 kB\n"
                    "Percpu:            10000 kB\n"),
                  &m);
    CHECK_EQ(meminfo_wired(&m), 390000);
    CHECK_EQ(m.total, 65000000);
    CHECK_EQ(m.available, 30000000);
    CHECK_EQ(m.sreclaimable, 500000);
    CHECK_EQ(m.swap_free, 7000000);
    /* saturating sum */
    m.sunreclaim = UINT64_MAX;
    CHECK(meminfo_wired(&m) == UINT64_MAX);
}

TEST(parse_pressure_vmstat_arc_misc) {
    pressure_t p;
    parse_pressure(S("some avg10=1.50 avg60=0.80 avg300=0.10 total=123456\n"
                     "full avg10=0.00 avg60=0.00 avg300=0.00 total=789\n"),
                   &p);
    CHECK(p.has_some && p.some_us == 123456);
    CHECK(p.has_full && p.full_us == 789);
    CHECK(p.has_avg10 && NEAR(p.some_avg10, 1.5));
    parse_pressure(S("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n"), &p);
    CHECK(!p.has_full);
    vmstat_t v;
    parse_vmstat(S("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n"), &v);
    CHECK_EQ(v.pswpout, 20);
    CHECK_EQ(v.pgmajfault, 30);
    arc_t a;
    parse_arcstats(S("13 1 0x01 123 33456 1234 5678\n"
                     "name                            type data\n"
                     "hits                            4    1000\n"
                     "misses                          4    10\n"
                     "size                            4    2147483648\n"),
                   &a);
    CHECK_EQ(a.size, 2147483648LL);
    CHECK_EQ(a.misses, 10);
    CHECK_EQ(a.hits, 1000);
    uint64_t mm[3];
    CHECK(parse_mm_stat(S("4096 1024 2048 0 2048 0 0 0 0\n"), mm));
    CHECK_EQ(mm[0], 4096);
    CHECK_EQ(mm[2], 2048);
    CHECK(!parse_mm_stat(S("4096 x"), mm));
    double l[3];
    CHECK(parse_load(S("2.50 1.00 0.50 2/300 1234\n"), l));
    CHECK(NEAR(l[0], 2.5));
    CHECK(NEAR(l[2], 0.5));
    CHECK(!parse_load(S("2.50 nope"), l));
    double mhz;
    CHECK(parse_cpuinfo_mhz(S("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n"), &mhz));
    CHECK(NEAR(mhz, 3000));
    CHECK(!parse_cpuinfo_mhz(S("processor\t: 0\n"), &mhz));
    uint32_t core;
    CHECK(core_label("Core 7\n", &core) && core == 7);
    CHECK(!core_label("Package id 0\n", &core));
}

TEST(parse_diskstats_netdev) {
    const char disks[] = " 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0\n"
                         "   8       0 sda 1 2 3\n"
                         "   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0\n";
    lines_t it = lines_init(S(disks));
    disk_line_t d;
    CHECK(diskstats_next(&it, &d));
    CHECK(str_eqc(d.name, "nvme0n1"));
    CHECK_EQ(d.rd_sectors, 2048);
    CHECK_EQ(d.wr_sectors, 4096);
    CHECK_EQ(d.io_ms, 700);
    CHECK(diskstats_next(&it, &d));
    CHECK(str_eqc(d.name, "sdb"));
    CHECK(!diskstats_next(&it, &d));
    const char net[] =
        "Inter-|   Receive                                                |  Transmit\n"
        " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier "
        "compressed\n"
        "    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0\n"
        "  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0\n";
    it = lines_init(S(net));
    net_line_t n;
    CHECK(netdev_next(&it, &n));
    CHECK(str_eqc(n.name, "lo"));
    CHECK(netdev_next(&it, &n));
    CHECK(str_eqc(n.name, "eth0"));
    CHECK_EQ(n.rx, 5000);
    CHECK_EQ(n.tx, 7000);
    CHECK(!netdev_next(&it, &n));
}

TEST(parse_cgroup_files) {
    cg_cpu_stat_t c;
    parse_cpu_stat(S("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n"), &c);
    CHECK_EQ(c.usage_us, 1500);
    CHECK_EQ(c.system_us, 500);
    uint64_t io[2];
    parse_io_stat(S("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n"), io);
    CHECK_EQ(io[0], 101);
    CHECK_EQ(io[1], 202);
    /* sums saturate instead of wrapping */
    parse_io_stat(S("1:0 rbytes=18446744073709551615\n2:0 rbytes=5\n"), io);
    CHECK(io[0] == UINT64_MAX);
    str_t p;
    CHECK(cgroup_v2_path(S("0::/user.slice/x.scope\n"), &p));
    CHECK(str_eqc(p, "/user.slice/x.scope"));
    CHECK(!cgroup_v2_path(S("1:name=systemd:/x\n"), &p));
}

TEST(parse_numbers_sig_gpu_metrics) {
    uint64_t u;
    int64_t i;
    CHECK(parse_u64(S("18446744073709551615"), &u) && u == UINT64_MAX);
    CHECK(!parse_u64(S("18446744073709551616"), &u));
    CHECK(!parse_u64(S(""), &u));
    CHECK(!parse_u64(S("-1"), &u));
    CHECK(!parse_u64(S("12a"), &u));
    CHECK(parse_i64(S(" -42\n"), &i) && i == -42);
    CHECK(parse_i64(S("-9223372036854775808"), &i) && i == INT64_MIN);
    CHECK(!parse_i64(S("9223372036854775808"), &i));
    CHECK(!parse_i64(S("-+1"), &i));
    CHECK(sig(1234, 2) == 1200);
    CHECK(sig(7.2, 2) == 7);
    CHECK(sig(-1, 2) == 0);
    CHECK(sig(NAN, 2) == 0);
    CHECK(sig(0.123, 2) == 0); /* rounded to whole units, as Zig */
    uint8_t b[80] = {0};
    b[2] = 2;
    b[40] = 15;
    wr_le32(b + 42, 6000 | (4000u << 16));
    b[46] = b[47] = 0xFF;
    apu_split_t s;
    CHECK(parse_gpu_metrics_v2(b, sizeof b, &s));
    CHECK(NEAR(s.cpu, 6));
    CHECK(NEAR(s.soc, 4));
    CHECK(!s.has_gfx);
    CHECK(s.has_socket && s.socket == 15);
    CHECK(!parse_gpu_metrics_v2(b, 63, &s));
    b[42] = b[43] = 0xFF;
    CHECK(!parse_gpu_metrics_v2(b, sizeof b, &s));
    /* implausible CPU power against the socket total is rejected */
    wr_le32(b + 42, 60000 | (4000u << 16));
    CHECK(!parse_gpu_metrics_v2(b, sizeof b, &s));
}

TEST(agent_kind_and_cpu_name) {
    CHECK_EQ(agent_kind("2.1.30"), 0);
    CHECK_EQ(agent_kind("claude"), 0);
    CHECK_EQ(agent_kind("codex"), 1);
    CHECK_EQ(agent_kind("node-MainThread"), 2);
    CHECK_EQ(agent_kind("bash"), -1);
    CHECK_EQ(agent_kind("1.2"), -1);
    CHECK_EQ(agent_kind(""), -1);
    char buf[48];
    clean_cpu_name("AMD Ryzen 5 5600X 6-Core Processor", buf, sizeof buf);
    CHECK_STR(buf, "Ryzen 5 5600X 6-Core");
    clean_cpu_name("Intel(R) Core(TM) i9-14900K", buf, sizeof buf);
    CHECK_STR(buf, "i9-14900K");
    clean_cpu_name("AMD Ryzen AI 9 HX 370 w/ Radeon 890M", buf, sizeof buf);
    CHECK_STR(buf, "Ryzen AI 9 HX");
    char tiny[5];
    clean_cpu_name("Ryzen 5 5600X", tiny, sizeof tiny);
    CHECK_STR(tiny, "Ryze");
}

TEST(fs_labels) {
    char b[81];
    fs_label_for("/", 1, b, sizeof b);
    CHECK_STR(b, "root");
    fs_label_for("/mnt/models", 1, b, sizeof b);
    CHECK_STR(b, "models");
    fs_label_for("/Volumes/My Disk", 1, b, sizeof b);
    CHECK_STR(b, "My_Disk");
    fs_label_for("/mnt/", 1, b, sizeof b);
    CHECK_STR(b, "mnt");
    fs_label_for("/mnt/a/data", 2, b, sizeof b);
    CHECK_STR(b, "a-data");
    fs_label_for("/mnt/a/data", 5, b, sizeof b);
    CHECK_STR(b, "mnt-a-data");
    char u[64];
    unescape_mount(S("/mnt/a\\040b"), u, sizeof u);
    CHECK_STR(u, "/mnt/a b");
    unescape_mount(S("/x\\9"), u, sizeof u);
    CHECK_STR(u, "/x\\9");
}

TEST(fs_sample_local) {
    registry_t reg = {0};
    sample_t s = {0};
    fs_t *f = fs_new();
    sample_reset(&s, 0, 0);
    fs_sample(f, &reg, &s, 1);
    buf_t info = {0};
    fs_info(f, &info);
    buf_byte(&info, 0);
    /* every machine this runs on has a root filesystem over 1 GiB */
#ifdef _WIN32
    int u = reg_find(&reg, "fs.c.used"), z = reg_find(&reg, "fs.c.size");
#else
    int u = reg_find(&reg, "fs.root.used"), z = reg_find(&reg, "fs.root.size");
#endif
    CHECK(u >= 0 && z >= 0);
    if (u >= 0 && z >= 0) {
        CHECK(sample_get(&s, (uint32_t)z) > 1000);
        CHECK(sample_get(&s, (uint32_t)u) <= sample_get(&s, (uint32_t)z));
    }
#ifdef _WIN32
    CHECK(strstr((const char *)info.p, "fs.c=C:\\\n") != NULL);
#else
    CHECK(strstr((const char *)info.p, "fs.root=/\n") != NULL);
#endif
    /* cached values are rewritten without a refresh */
    size_t n = reg.n;
    sample_reset(&s, reg.n, 0);
    fs_sample(f, &reg, &s, 2);
    CHECK_EQ(reg.n, n);
    if (z >= 0) CHECK(sample_get(&s, (uint32_t)z) > 1000);
    buf_free(&info);
    fs_free(f);
    sample_free(&s);
    reg_free(&reg);
}

#ifdef __linux__
static char *fake_helper(const char *dir, const char *name, const char *body) {
    char *p = xasprintf("%s/%s", dir, name);
    FILE *fp = fopen(p, "w");
    fputs(body, fp);
    fclose(fp);
    chmod(p, 0755);
    return p;
}

TEST(rapl_helper_protocol) {
#ifndef _WIN32
    signal(SIGPIPE, SIG_IGN); /* the daemon ignores it too */
#endif
    char *dir = test_tmpdir("rapl");
    /* extended helper: counters advance by 2 J per request, pkg wraps once */
    char *ext = fake_helper(dir, "ext",
                            "#!/bin/sh\n"
                            "echo 100\n"
                            "e=1000000; while read -r line; do\n"
                            "  echo \"$e 500 1000000000 - \"; e=$((e + 2000000)); done\n");
    rapl_t r;
    memset(&r, 0, sizeof r);
    r.fds[0] = r.fds[1] = r.to = r.from = -1;
    r.pid = -1;
    r.problem = "";
    CHECK(rapl_try_helper(&r, ext));
    CHECK(r.mode == RAPL_HELPER);
    CHECK(!r.legacy);
    double w[2];
    bool has[2];
    rapl_watts(&r, 1000000000ULL, w, has);
    CHECK(!has[0] && !has[1]);
    CHECK_EQ(r.max[0], 1000000000);
    CHECK_EQ(r.max[1], 0);
    rapl_watts(&r, 2000000000ULL, w, has);
    CHECK(has[0] && NEAR(w[0], 2));
    CHECK(has[1] && NEAR(w[1], 0));
    /* wrap: a counter below the previous one uses max_energy_range */
    r.prev[0] = 999000000;
    rapl_watts(&r, 3000000000ULL, w, has);
    CHECK(has[0] && w[0] > 0 && w[0] < 10);
    rapl_free(&r);
    CHECK(r.mode == RAPL_NONE);
    /* legacy helper answers with one number */
    char *leg = fake_helper(dir, "legacy", "#!/bin/sh\necho 5\nwhile read -r line; do echo 7; done\n");
    memset(&r, 0, sizeof r);
    r.fds[0] = r.fds[1] = r.to = r.from = -1;
    r.pid = -1;
    r.problem = "";
    CHECK(rapl_try_helper(&r, leg));
    CHECK(r.legacy);
    rapl_free(&r);
    /* a helper that prints garbage is refused */
    char *bad = fake_helper(dir, "bad", "#!/bin/sh\necho hello\nsleep 5\n");
    memset(&r, 0, sizeof r);
    r.fds[0] = r.fds[1] = r.to = r.from = -1;
    r.pid = -1;
    r.problem = "";
    CHECK(!rapl_try_helper(&r, bad));
    CHECK(r.mode == RAPL_NONE);
    /* a helper that dies mid-run turns RAPL off with a note */
    char *dies = fake_helper(dir, "dies", "#!/bin/sh\necho 1\nread -r l; echo '1 2 3 4'\n");
    memset(&r, 0, sizeof r);
    r.fds[0] = r.fds[1] = r.to = r.from = -1;
    r.pid = -1;
    r.problem = "";
    CHECK(rapl_try_helper(&r, dies));
    rapl_watts(&r, 1, w, has);
    CHECK(r.mode == RAPL_NONE);
    CHECK_STR(r.problem, "vitals-rapl helper stopped answering");
    rapl_free(&r);
    free(ext);
    free(leg);
    free(bad);
    free(dies);
    test_rmtree(dir);
    free(dir);
}
#endif

/* Random and mutated input through every parser (run under ASan + UBSan). */
TEST(parse_fuzz) {
    static const char *seeds[] = {stat_fixture,
                                  "MemTotal: 1 kB\nSwapFree: 2 kB\n",
                                  "some avg10=1.5 total=9\nfull total=1\n",
                                  " 8 0 sda 1 2 3 4 5 6 7 8 9 10 11 12\n",
                                  "  eth0: 1 2 3 4 5 6 7 8 9 10\n",
                                  "size 4 5\nhits 4 1\n",
                                  "0::/a.scope\n",
                                  "8:0 rbytes=1 wbytes=2\n",
                                  "cpu MHz : 1.5\n"};
    uint64_t x = 0x9E3779B97F4A7C15ULL;
    char buf[300];
    for (int it = 0; it < 20000; it++) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        size_t n;
        if (it % 2) {
            n = x % sizeof buf;
            for (size_t i = 0; i < n; i++) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                static const char alpha[] = "0123456789 \t\n:=-+.cpuMHzsometotal\\";
                buf[i] = (it % 4 == 1) ? (char)(x & 0xff) : alpha[x % (sizeof alpha - 1)];
            }
        } else {
            const char *s = seeds[x % ARRAY_LEN(seeds)];
            n = strlen(s) < sizeof buf ? strlen(s) : sizeof buf;
            memcpy(buf, s, n);
            if (n) buf[(x >> 8) % n] = (char)(x >> 16);
            n = n ? (x >> 24) % (n + 1) : 0;
        }
        cpu_ticks_t cores[2];
        proc_stat_t st;
        parse_stat(buf, n, cores, 2, &st);
        meminfo_t m;
        parse_meminfo(buf, n, &m);
        vmstat_t v;
        parse_vmstat(buf, n, &v);
        pressure_t p;
        parse_pressure(buf, n, &p);
        lines_t li = lines_init(buf, n);
        disk_line_t d;
        while (diskstats_next(&li, &d)) CHECK(d.name.p >= buf && d.name.p + d.name.n <= buf + n);
        li = lines_init(buf, n);
        net_line_t nl;
        while (netdev_next(&li, &nl)) CHECK(nl.name.p >= buf && nl.name.p + nl.name.n <= buf + n);
        arc_t a;
        parse_arcstats(buf, n, &a);
        uint64_t mm[3], io[2];
        parse_mm_stat(buf, n, mm);
        double l[3], mhz;
        parse_load(buf, n, l);
        parse_cpuinfo_mhz(buf, n, &mhz);
        int64_t bt;
        parse_btime(buf, n, &bt);
        cg_cpu_stat_t cs;
        parse_cpu_stat(buf, n, &cs);
        parse_io_stat(buf, n, io);
        str_t cg;
        if (cgroup_v2_path(buf, n, &cg)) CHECK(cg.p + cg.n <= buf + n);
        apu_split_t sp;
        parse_gpu_metrics_v2((const uint8_t *)buf, n, &sp);
        char z[300], o[48];
        memcpy(z, buf, n);
        z[n] = 0;
        uint32_t core;
        core_label(z, &core);
        agent_kind(z);
        clean_cpu_name(z, o, sizeof o);
        CHECK(strlen(o) < sizeof o);
        fs_label_for(z, 3, o, sizeof o);
        unescape_mount(buf, n, o, sizeof o);
        CHECK(strlen(o) < sizeof o);
    }
}

TEST(fs_same_last_component_gets_distinct_labels) {
    const char *m[] = {"/mnt/a/data", "/mnt/b/data", "/srv/models", "/x/data", "/y/data"};
    char out[5][81];
    fs_pick_labels(m, 5, out);
    CHECK_STR(out[0], "a-data");
    CHECK_STR(out[1], "b-data");
    CHECK_STR(out[2], "models");
    CHECK_STR(out[3], "x-data");
    CHECK_STR(out[4], "y-data");
    /* the same path twice: whole paths still clash, so "-2" */
    const char *d[] = {"/mnt/data", "/mnt/data"};
    fs_pick_labels(d, 2, out);
    CHECK_STR(out[0], "mnt-data");
    CHECK_STR(out[1], "mnt-data-2");
}

TEST(clean_cpu_name_cuts_on_utf8_boundary) {
    char buf[8]; /* 7 bytes, as Zig's [7]u8 */
    clean_cpu_name("AMD Ryzen \xc3\xa9\xc3\xa9", buf, sizeof buf);
    CHECK_STR(buf, "Ryzen ");
}

TEST(fs_disk_lists_hold_more_than_a_dozen_disks) {
    buf_t s = {0};
    char nb[24];
    for (int i = 0; i < 40; i++) {
        snprintf(nb, sizeof nb, "nvme%dn1", i);
        fs_append_disk(&s, nb);
    }
    fs_append_disk(&s, "nvme3n1");
    size_t commas = 0;
    for (size_t i = 0; i < s.len; i++) commas += s.p[i] == ',';
    CHECK_EQ(commas + 1, 40);
    CHECK(s.len > 9 && !memcmp(s.p + s.len - 9, ",nvme39n1", 9));
    buf_free(&s);
}

TEST(fs_udev_records_past_4KiB_and_long_pool_names_match) {
    buf_t rec = {0};
    for (int i = 0; i < 120; i++) buf_printf(&rec, "S:disk/by-id/wwn-0x5000c500%08d-part1\n", i);
    buf_cstr(&rec, "E:ID_FS_TYPE=zfs_member\n");
    char pool[201];
    memset(pool, 'p', 200);
    pool[200] = 0;
    buf_printf(&rec, "E:ID_FS_LABEL=%s\n", pool);
    CHECK(rec.len > 4096);
    CHECK(fs_zfs_member_of((const char *)rec.p, rec.len, pool));
    CHECK(!fs_zfs_member_of((const char *)rec.p, rec.len, "p"));
    CHECK(!fs_zfs_member_of(S("E:ID_FS_LABEL=tank\n"), "tank"));
    CHECK(fs_zfs_member_of(S("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank"), "tank"));
    buf_free(&rec);
}

static int statfs_calls;
static size_t statfs_maxlen;
static bool fake_statfs(const char *path, fs_statfs_t *st) {
    statfs_calls++;
    if (strlen(path) > statfs_maxlen) statfs_maxlen = strlen(path);
    st->bsize = 4096;
    st->blocks = 1 << 20;
    st->bfree = 1 << 19;
    st->bavail = 1 << 19;
    return true;
}

TEST(fs_mounts_with_paths_longer_than_1024_skipped) {
    buf_t t = {0};
    buf_cstr(&t, "/dev/nvme0n1p2 / ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/sda1 /mnt/");
    for (int i = 0; i < 1100; i++) buf_byte(&t, 'x');
    buf_cstr(&t, " xfs rw 0 0\n/dev/sdb1 /mnt/a\\040b");
    for (size_t i = 0; i < 1020 - 8; i++) buf_byte(&t, 'y');
    buf_cstr(&t, " ext4 rw 0 0\ntank/home /home zfs rw 0 0\n");
    static char mounts[8][1025], keys[8][1025];
    statfs_calls = 0;
    statfs_maxlen = 0;
    size_t n = fs_test_parse_mounts((const char *)t.p, t.len, fake_statfs, mounts, keys, 8);
    CHECK_EQ(n, 3);
    CHECK_EQ(statfs_calls, 3);
    CHECK_STR(mounts[0], "/");
    CHECK_EQ(strlen(mounts[1]), 1020);
    CHECK(starts_with(mounts[1], "/mnt/a b"));
    CHECK_STR(keys[2], "tank");
    CHECK(statfs_maxlen < 1100);
    buf_free(&t);
}

TEST(fs_label_suffixes_kept_near_80_bytes) {
    char b[81], lng[81];
    memset(lng, 'L', 80);
    lng[80] = 0;
    fs_suffixed(lng, 2, b);
    CHECK_EQ(strlen(b), 80);
    CHECK(ends_with(b, "L-2"));
    fs_suffixed("data", 12, b);
    CHECK_STR(b, "data-12");
    char path[81];
    path[0] = '/';
    memset(path + 1, 'm', 79);
    path[80] = 0;
    const char *m[] = {path, path};
    char out[2][81];
    fs_pick_labels(m, 2, out);
    CHECK(strcmp(out[0], out[1]) != 0);
    CHECK(ends_with(out[1], "-2"));
}

TEST(fs_three_filesystems_at_same_path) {
    const char *m[] = {"/data", "/data", "/data", "/data"};
    char out[4][81];
    fs_pick_labels(m, 4, out);
    CHECK_STR(out[0], "data");
    CHECK_STR(out[1], "data-2");
    CHECK_STR(out[2], "data-3");
    CHECK_STR(out[3], "data-4");
}
