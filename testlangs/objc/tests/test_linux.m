// Linux collectors: parser fixtures (the same as parse.zig's) and fuzzing,
// the RAPL helper protocol against fake helpers, a collector smoke test, and
// the job tracker against a fake cgroup tree and agent-coord state.json.
#import "test.h"

#import "VTCommon.h"

#if VT_LINUX
#import "VTConfig.h"
#import "VTJSON.h"
#import "VTJobs.h"
#import "linux/VTCollectLinux.h"
#import "linux/VTLinuxParse.h"
#import "linux/VTRapl.h"

#include <math.h>
#include <signal.h>
#include <spawn.h>
#include <sys/wait.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define NEAR(a, b) (fabs((a) - (b)) < 1e-9)
#define S(lit) lit, sizeof(lit) - 1

static BOOL text_is(VTText t, const char *s) { return vt_text_eq(t, s); }

static NSString *tmp_dir(NSString *tag) {
    NSString *base = VTEnv("TMPDIR", @"/tmp");
    NSString *tmpl = [base stringByAppendingPathComponent:[NSString stringWithFormat:@"vt-%@-XXXXXX", tag]];
    char *p = strdup(tmpl.fileSystemRepresentation);
    NSString *out = mkdtemp(p) ? [NSString stringWithUTF8String:p] : nil;
    free(p);
    return out;
}

static void rm_tree(NSString *dir) {
    if (dir.length > 8) [[NSFileManager defaultManager] removeItemAtPath:dir error:NULL];
}

static void put(NSString *dir, NSString *name, NSString *text) {
    [[text dataUsingEncoding:NSUTF8StringEncoding] writeToFile:[dir stringByAppendingPathComponent:name] atomically:NO];
}

static const char statFixture[] = "cpu  1000 50 300 8000 100 10 20 0 0 0\n"
                                  "cpu0 500 25 150 4000 50 5 10 0 0 0\n"
                                  "cpu1 500 25 150 4000 50 5 10 0 0 0\n"
                                  "intr 12345 1 2 3\n"
                                  "ctxt 999\n"
                                  "btime 1700000000\n"
                                  "processes 4242\n"
                                  "procs_running 3\n"
                                  "procs_blocked 1\n";

TEST(linux_parse_stat_and_split) {
    VTCpuTicks cores[4];
    VTProcStat st;
    vt_parse_stat(S(statFixture), cores, 4, &st);
    CHECK_EQ(st.ncores, 2);
    CHECK_EQ(st.total[0], 1000);
    CHECK_EQ(st.forks, 4242);
    CHECK_EQ(st.procsRunning, 3);
    CHECK_EQ(st.procsBlocked, 1);
    VTCpuTicks later;
    memcpy(later, st.total, sizeof later);
    later[0] += 60;
    later[2] += 20;
    later[3] += 100;
    later[4] += 20;
    VTCpuSplit s;
    CHECK(vt_cpu_split(st.total, later, &s));
    CHECK(NEAR(s.busy, 40));
    CHECK(NEAR(s.usr, 30));
    CHECK(NEAR(s.iow, 10));
    CHECK(!vt_cpu_split(st.total, st.total, &s));
    later[0] = 0; // counters going backwards count as zero
    CHECK(vt_cpu_split(st.total, later, &s));
    CHECK(s.usr == 0);
    vt_parse_stat(S(statFixture), cores, 1, &st);
    CHECK_EQ(st.ncores, 1);
    int64_t bt;
    CHECK(vt_parse_btime(S(statFixture), &bt));
    CHECK_EQ(bt, 1700000000);
}

TEST(linux_parse_meminfo) {
    VTMemInfo m;
    vt_parse_meminfo(S("MemTotal:       65000000 kB\n"
                       "MemFree:         1000000 kB\n"
                       "MemAvailable:   30000000 kB\n"
                       "Buffers:          100000 kB\n"
                       "Cached:         20000000 kB\n"
                       "SReclaimable:     500000 kB\n"
                       "SwapTotal:       8000000 kB\n"
                       "SwapFree:        7000000 kB\n"
                       "SUnreclaim:       300000 kB\n"
                       "KernelStack:       20000 kB\n"
                       "PageTables:        60000 kB\n"
                       "Percpu:            10000 kB\n"),
                     &m);
    CHECK_EQ(vt_meminfo_wired(&m), 390000);
    CHECK_EQ(m.total, 65000000);
    CHECK_EQ(m.available, 30000000);
    CHECK_EQ(m.sreclaimable, 500000);
    CHECK_EQ(m.swapFree, 7000000);
    m.sunreclaim = UINT64_MAX;
    CHECK(vt_meminfo_wired(&m) == UINT64_MAX);
}

TEST(linux_parse_pressure_vmstat_arc_misc) {
    VTPressure p;
    vt_parse_pressure(S("some avg10=1.50 avg60=0.80 avg300=0.10 total=123456\n"
                        "full avg10=0.00 avg60=0.00 avg300=0.00 total=789\n"),
                      &p);
    CHECK(p.hasSome && p.someUs == 123456);
    CHECK(p.hasFull && p.fullUs == 789);
    CHECK(p.hasAvg10 && NEAR(p.someAvg10, 1.5));
    vt_parse_pressure(S("some avg10=0.00 total=5\n"), &p);
    CHECK(!p.hasFull);
    VTVmStat v;
    vt_parse_vmstat(S("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n"), &v);
    CHECK_EQ(v.pswpout, 20);
    CHECK_EQ(v.pgmajfault, 30);
    VTArc a;
    vt_parse_arcstats(S("13 1 0x01 123 33456 1234 5678\n"
                        "name                            type data\n"
                        "hits                            4    1000\n"
                        "misses                          4    10\n"
                        "size                            4    2147483648\n"),
                      &a);
    CHECK_EQ(a.size, 2147483648LL);
    CHECK_EQ(a.misses, 10);
    CHECK_EQ(a.hits, 1000);
    uint64_t mm[3];
    CHECK(vt_parse_mm_stat(S("4096 1024 2048 0 2048 0 0 0 0\n"), mm));
    CHECK_EQ(mm[2], 2048);
    CHECK(!vt_parse_mm_stat(S("4096 x"), mm));
    double l[3];
    CHECK(vt_parse_load(S("2.50 1.00 0.50 2/300 1234\n"), l));
    CHECK(NEAR(l[0], 2.5) && NEAR(l[2], 0.5));
    CHECK(!vt_parse_load(S("2.50 nope"), l));
    double mhz;
    CHECK(vt_parse_cpuinfo_mhz(S("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n"), &mhz));
    CHECK(NEAR(mhz, 3000));
    CHECK(!vt_parse_cpuinfo_mhz(S("processor\t: 0\n"), &mhz));
    uint32_t core;
    CHECK(vt_core_label(S("Core 7\n"), &core) && core == 7);
    CHECK(!vt_core_label(S("Package id 0\n"), &core));
}

TEST(linux_parse_diskstats_netdev) {
    const char disks[] = " 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0\n"
                         "   8       0 sda 1 2 3\n"
                         "   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0\n";
    VTLines it = vt_lines(S(disks));
    VTDiskLine d;
    CHECK(vt_diskstats_next(&it, &d));
    CHECK(text_is(d.name, "nvme0n1"));
    CHECK_EQ(d.rdSectors, 2048);
    CHECK_EQ(d.wrSectors, 4096);
    CHECK_EQ(d.ioMs, 700);
    CHECK(vt_diskstats_next(&it, &d));
    CHECK(text_is(d.name, "sdb"));
    CHECK(!vt_diskstats_next(&it, &d));
    const char net[] = "Inter-|   Receive                                                |  Transmit\n"
                       " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets\n"
                       "    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0\n"
                       "  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0\n";
    it = vt_lines(S(net));
    VTNetLine n;
    CHECK(vt_netdev_next(&it, &n));
    CHECK(text_is(n.name, "lo"));
    CHECK(vt_netdev_next(&it, &n));
    CHECK(text_is(n.name, "eth0"));
    CHECK_EQ(n.rx, 5000);
    CHECK_EQ(n.tx, 7000);
    CHECK(!vt_netdev_next(&it, &n));
}

TEST(linux_parse_cgroup_files) {
    VTCgCpuStat c;
    vt_parse_cpu_stat(S("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n"), &c);
    CHECK_EQ(c.usageUs, 1500);
    CHECK_EQ(c.systemUs, 500);
    uint64_t io[2];
    vt_parse_io_stat(S("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n"), io);
    CHECK_EQ(io[0], 101);
    CHECK_EQ(io[1], 202);
    vt_parse_io_stat(S("1:0 rbytes=18446744073709551615\n2:0 rbytes=5\n"), io);
    CHECK(io[0] == UINT64_MAX);
    VTText p;
    CHECK(vt_cgroup_v2_path(S("0::/user.slice/x.scope\n"), &p));
    CHECK(text_is(p, "/user.slice/x.scope"));
    CHECK(!vt_cgroup_v2_path(S("1:name=systemd:/x\n"), &p));
}

TEST(linux_parse_numbers_sig_gpu_metrics) {
    uint64_t u;
    int64_t i;
    CHECK(vt_parse_u64(S("18446744073709551615"), &u) && u == UINT64_MAX);
    CHECK(!vt_parse_u64(S("18446744073709551616"), &u));
    CHECK(!vt_parse_u64(S(""), &u));
    CHECK(!vt_parse_u64(S("-1"), &u));
    CHECK(!vt_parse_u64(S("12a"), &u));
    CHECK(vt_parse_i64(S(" -42\n"), &i) && i == -42);
    CHECK(vt_parse_i64(S("-9223372036854775808"), &i) && i == INT64_MIN);
    CHECK(!vt_parse_i64(S("9223372036854775808"), &i));
    CHECK(!vt_parse_i64(S("-+1"), &i));
    double f;
    CHECK(!vt_parse_f64("1\0002", 3, &f));
    CHECK(vt_sig(1234, 2) == 1200);
    CHECK(vt_sig(7.2, 2) == 7);
    CHECK(vt_sig(-1, 2) == 0);
    CHECK(vt_sig(NAN, 2) == 0);
    uint8_t b[80] = {0};
    b[2] = 2;
    b[40] = 15;
    vt_put_le32(b + 42, 6000 | (4000u << 16));
    b[46] = b[47] = 0xFF;
    VTApuSplit s;
    CHECK(vt_parse_gpu_metrics_v2(b, sizeof b, &s));
    CHECK(NEAR(s.cpu, 6) && NEAR(s.soc, 4) && !s.hasGfx && s.hasSocket && s.socket == 15);
    CHECK(!vt_parse_gpu_metrics_v2(b, 63, &s));
    b[42] = b[43] = 0xFF;
    CHECK(!vt_parse_gpu_metrics_v2(b, sizeof b, &s));
    vt_put_le32(b + 42, 60000 | (4000u << 16)); // implausible CPU power against the socket
    CHECK(!vt_parse_gpu_metrics_v2(b, sizeof b, &s));
}

TEST(linux_agent_kind_and_cpu_name) {
#define AK(s) vt_agent_kind(s, strlen(s))
    CHECK_EQ(AK("2.1.30"), 0);
    CHECK_EQ(AK("claude"), 0);
    CHECK_EQ(AK("codex"), 1);
    CHECK_EQ(AK("node-MainThread"), 2);
    CHECK_EQ(AK("bash"), -1);
    CHECK_EQ(AK("1.2"), -1);
    CHECK_EQ(AK(""), -1);
#undef AK
#define CN(s) VTCleanCpuName(s, strlen(s))
    CHECK([CN("AMD Ryzen 5 5600X 6-Core Processor") isEqualToString:@"Ryzen 5 5600X 6-Core"]);
    CHECK([CN("Intel(R) Core(TM) i9-14900K") isEqualToString:@"i9-14900K"]);
    CHECK([CN("AMD Ryzen AI 9 HX 370 w/ Radeon 890M") isEqualToString:@"Ryzen AI 9 HX"]);
    // 48 bytes at most, never cutting a UTF-8 character
    NSString *cut = CN("\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9"
                       "\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9x");
    CHECK(VTBytes(cut).length == 48 && [cut hasPrefix:@"é"]);
    // 256-byte work buffer ending inside 'é' (Zig main: the partial sequence
    // is dropped before splitting into words)
    {
        char raw[300];
        memset(raw, 'a', 255);
        raw[255] = '\xc3';
        raw[256] = '\xa9';
        NSString *c2 = VTCleanCpuName(raw, 257);
        CHECK(VTBytes(c2).length == 48 && [c2 hasPrefix:@"aaa"]);
    }
#undef CN
}

// Zig main: wrapDelta and utf8Prefix
TEST(linux_wrap_delta_and_utf8_prefix) {
    CHECK(vt_wrap_delta(15, 10, 100) == 5);
    CHECK(vt_wrap_delta(5, 90, 100) == 15);
    CHECK(vt_wrap_delta(5, 90, 0) == 0);
    CHECK(vt_wrap_delta(5, 500, 100) == 0); // previous above the stated maximum
    CHECK(vt_wrap_delta(UINT64_MAX, 1, UINT64_MAX) == UINT64_MAX - 1);
    CHECK(vt_utf8_prefix("ab", 2, 5) == 2);
    CHECK(vt_utf8_prefix("a\xc3\xa9", 3, 2) == 1);
    CHECK(vt_utf8_prefix("a\xc3\xa9" "b", 4, 3) == 3);
    CHECK(vt_utf8_prefix("\xe2\x82\xac", 3, 2) == 0);
    CHECK(vt_utf8_prefix("abc", 3, 0) == 0);
    char lng[300];
    memset(lng, 'u', sizeof lng);
    lng[254] = '\xe2';
    lng[255] = '\x82';
    lng[256] = '\xac';
    CHECK(vt_utf8_prefix(lng, sizeof lng, 255) == 254);
}

// Random and mutated input through every parser (run under ASan + UBSan).
TEST(linux_parse_fuzz) {
    static const char *seeds[] = {statFixture,
                                  "MemTotal: 1 kB\nSwapFree: 2 kB\n",
                                  "some avg10=1.5 total=9\nfull total=1\n",
                                  " 8 0 sda 1 2 3 4 5 6 7 8 9 10 11 12\n",
                                  "  eth0: 1 2 3 4 5 6 7 8 9 10\n",
                                  "size 4 5\nhits 4 1\n",
                                  "0::/a.scope\n",
                                  "8:0 rbytes=1 wbytes=2\n",
                                  "cpu MHz : 1.5\n",
                                  "Core 12\n"};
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
                static const char alpha[] = "0123456789 \t\n:=-+.cpuMHzsometotalCore\\";
                buf[i] = (it % 4 == 1) ? (char)(x & 0xff) : alpha[x % (sizeof alpha - 1)];
            }
        } else {
            const char *s = seeds[x % VT_ARRAY_LEN(seeds)];
            n = strlen(s) < sizeof buf ? strlen(s) : sizeof buf;
            memcpy(buf, s, n);
            if (n) buf[(x >> 8) % n] = (char)(x >> 16);
            n = n ? (x >> 24) % (n + 1) : 0;
        }
        // heap copy of exactly n bytes so ASan catches any over-read
        char *h = malloc(n ? n : 1);
        memcpy(h, buf, n);
        VTCpuTicks cores[2];
        VTProcStat st;
        vt_parse_stat(h, n, cores, 2, &st);
        CHECK(st.ncores <= 2);
        VTMemInfo m;
        vt_parse_meminfo(h, n, &m);
        VTVmStat v;
        vt_parse_vmstat(h, n, &v);
        VTPressure p;
        vt_parse_pressure(h, n, &p);
        VTLines li = vt_lines(h, n);
        VTDiskLine d;
        while (vt_diskstats_next(&li, &d)) CHECK(d.name.p >= h && d.name.p + d.name.n <= h + n);
        li = vt_lines(h, n);
        VTNetLine nl;
        while (vt_netdev_next(&li, &nl)) CHECK(nl.name.p >= h && nl.name.p + nl.name.n <= h + n);
        VTArc a;
        vt_parse_arcstats(h, n, &a);
        uint64_t mm[3], io[2];
        vt_parse_mm_stat(h, n, mm);
        double l[3], mhz;
        vt_parse_load(h, n, l);
        vt_parse_cpuinfo_mhz(h, n, &mhz);
        int64_t bt;
        vt_parse_btime(h, n, &bt);
        VTCgCpuStat cs;
        vt_parse_cpu_stat(h, n, &cs);
        vt_parse_io_stat(h, n, io);
        VTText cg;
        if (vt_cgroup_v2_path(h, n, &cg)) CHECK(cg.p + cg.n <= h + n);
        VTApuSplit sp;
        vt_parse_gpu_metrics_v2((const uint8_t *)h, n, &sp);
        uint32_t core;
        vt_core_label(h, n, &core);
        vt_agent_kind(h, n);
        CHECK(VTCleanCpuName(h, n).length <= 48); // characters (invalid UTF-8 decodes as Latin-1)
        uint64_t u;
        int64_t i64;
        double f;
        vt_parse_u64(h, n, &u);
        vt_parse_i64(h, n, &i64);
        vt_parse_f64(h, n, &f);
        free(h);
    }
}

// ------------------------------------------------------------ RAPL helper protocol

static NSString *fake_helper(NSString *dir, NSString *name, NSString *body) {
    NSString *p = [dir stringByAppendingPathComponent:name];
    put(dir, name, body);
    chmod(p.fileSystemRepresentation, 0755);
    return p;
}

TEST(linux_rapl_helper_protocol) {
    signal(SIGPIPE, SIG_IGN); // the daemon ignores it too
    NSString *dir = tmp_dir(@"rapl");
    CHECK(dir != nil);
    if (!dir) return;
    // extended helper: counters advance by 2 J per request
    NSString *ext = fake_helper(dir, @"ext",
                                @"#!/bin/sh\necho 100\ne=1000000; while read -r line; do\n"
                                @"  echo \"$e 500 1000000000 - \"; e=$((e + 2000000)); done\n");
    VTRapl *r = [[VTRapl alloc] initEmpty];
    CHECK([r tryHelper:ext]);
    CHECK(r.mode == VTRaplHelper);
    CHECK(!r.legacy);
    double w[2];
    BOOL has[2];
    [r watts:1000000000ULL out:w has:has];
    CHECK(!has[0] && !has[1]);
    CHECK_EQ(r.maxPkg, 1000000000);
    CHECK_EQ(r.maxCore, 0);
    [r watts:2000000000ULL out:w has:has];
    CHECK(has[0] && NEAR(w[0], 2));
    CHECK(has[1] && NEAR(w[1], 0));
    // wrap: a counter below the previous one uses max_energy_range
    [r setPrevious:0 value:999000000];
    [r watts:3000000000ULL out:w has:has];
    CHECK(has[0] && w[0] > 0 && w[0] < 10);
    // a previous value above the stated maximum gives no reading, not a panic
    [r setPrevious:0 value:UINT64_MAX];
    [r watts:4000000000ULL out:w has:has];
    CHECK(has[0] && w[0] == 0);
    [r close];
    CHECK(r.mode == VTRaplNone);
    // legacy helper answers with one number
    r = [[VTRapl alloc] initEmpty];
    CHECK([r tryHelper:fake_helper(dir, @"legacy", @"#!/bin/sh\necho 5\nwhile read -r line; do echo 7; done\n")]);
    CHECK(r.legacy);
    [r close];
    // a helper that prints garbage is refused
    r = [[VTRapl alloc] initEmpty];
    CHECK(![r tryHelper:fake_helper(dir, @"bad", @"#!/bin/sh\necho hello\nsleep 5\n")]);
    CHECK(r.mode == VTRaplNone);
    // a helper that dies mid-run turns RAPL off with a note
    r = [[VTRapl alloc] initEmpty];
    CHECK([r tryHelper:fake_helper(dir, @"dies", @"#!/bin/sh\necho 1\nread -r l; echo '1 2 3 4'\n")]);
    [r watts:1 out:w has:has];
    CHECK(r.mode == VTRaplNone);
    CHECK([r.problem isEqualToString:@"vitals-rapl helper stopped answering"]);
    [r close];
    rm_tree(dir);
}

// ------------------------------------------------------------ collector

TEST(linux_collector_smoke) {
    @autoreleasepool {
        VTRegistry *reg = [VTRegistry new];
        id<VTCollector> col = VTCollectorCreate(reg);
        CHECK([(id)col isKindOfClass:[VTLinuxCollector class]]);
        VTSample *s = [VTSample new];
        for (int i = 0; i < 2; i++) {
            [s resetCount:reg.count time:VTNowS()];
            CHECK_EQ([col sample:s], 0);
            if (i == 0) VTSleepMs(300);
        }
        NSInteger cpu = [reg find:@"cpu"], mt = [reg find:@"mem.total"];
        CHECK(cpu == 0 && mt >= 0);
        CHECK([s get:(uint32_t)cpu] != VT_MISSING);
        CHECK([s get:(uint32_t)mt] > 100);
        CHECK([reg find:@"c.0"] >= 0);
        NSMutableString *info = [NSMutableString string];
        [col appendInfo:info];
        CHECK([info hasPrefix:@"os=linux\n"]);
        CHECK([info rangeOfString:@"\ncores="].location != NSNotFound);
        CHECK([info rangeOfString:@"\nboot="].location != NSNotFound);
        CHECK(((VTLinuxCollector *)col).shared->dtS > 0.2);
    }
}

// ------------------------------------------------------------ job tracker

TEST(linux_jobs_tracker_fake_cgroups) {
    NSString *root = tmp_dir(@"tracker");
    CHECK(root != nil);
    if (!root) return;
    NSString *cg = [root stringByAppendingPathComponent:@"cg"];
    NSString *scope = [cg stringByAppendingPathComponent:@"app.slice/agent-coord-L9-123.scope"];
    NSString *svc = [cg stringByAppendingPathComponent:@"app.slice/vitals-job-x.service"];
    NSString *ac = [root stringByAppendingPathComponent:@"ac"], *data = [root stringByAppendingPathComponent:@"data"];
    VTMkdirP(scope);
    VTMkdirP(svc);
    VTMkdirP(ac);
    put(ac, @"state.json",
        @"{\"leases\": [{\"id\": \"L9\", \"agent\": \"bob\", \"label\": \"build \\\"x\\\"\", \"repo\": \"r\", "
        @"\"cores\": 4, \"mem\": 1073741824, \"granted\": 1000, \"locks\": [\"gpu\", \"nas\"]}, "
        @"{\"id\": \"L10\", \"run_unit\": \"vitals-job-x.service\", \"granted\": 1e300}, {\"id\": 5}, 7]}");
    put(scope, @"cpu.stat", @"usage_usec 1000000\nuser_usec 800000\nsystem_usec 200000\n");
    put(scope, @"memory.current", @"104857600\n");
    put(scope, @"memory.peak", @"209715200\n");
    put(scope, @"io.stat", @"8:0 rbytes=0 wbytes=0\n");
    put(scope, @"cpu.pressure", @"some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n");
    // The service's cpu.stat is a child's /proc/PID/stat: like a removed
    // cgroup's files, it stops being readable once the child is reaped.
    pid_t child;
    char *argv[] = {"sleep", "60", NULL};
    CHECK(posix_spawnp(&child, "sleep", NULL, NULL, argv, NULL) == 0);
    symlink([NSString stringWithFormat:@"/proc/%d/stat", (int)child].fileSystemRepresentation,
            [svc stringByAppendingPathComponent:@"cpu.stat"].fileSystemRepresentation);
    VTConfig *cfg = [VTConfig new];
    cfg.dataDir = data;
    cfg.agentCoordDir = ac;
    cfg.cgroupRoot = cg;
    cfg.jobsRetention = 86400 * 30;
    @autoreleasepool {
        VTRegistry *reg = [VTRegistry new];
        id<VTCollector> col = VTCollectorCreate(reg);
        VTJobTracker *t = [VTJobTracker trackerWithConfig:cfg collector:col];
        CHECK(t != nil);
        int64_t now = VTNowS();
        now -= now % 2;
        [t tick:now collector:col];
        VTSleepMs(1100);
        put(scope, @"cpu.stat", @"usage_usec 3000000\nuser_usec 2500000\nsystem_usec 500000\n");
        [t tick:now + 1 collector:col]; // odd second: only accumulates
        [t tick:now + 2 collector:col];
        NSMutableData *j = [NSMutableData data];
        [t appendJSON:j since:0];
        NSString *js = VTStringFromData(j);
        CHECK([js rangeOfString:@"\"lease\":\"L9\""].location != NSNotFound);
        CHECK([js rangeOfString:@"\"label\":\"build \\\"x\\\"\""].location != NSNotFound);
        CHECK([js rangeOfString:@"\"locks\":\"gpu,nas\""].location != NSNotFound);
        CHECK([js rangeOfString:@"\"start\":1000,"].location != NSNotFound);
        CHECK([js rangeOfString:@"\"mem_peak\":209715200"].location != NSNotFound);
        CHECK([js rangeOfString:@"\"cpu_user_s\":2.5"].location != NSNotFound);
        CHECK([js rangeOfString:@"\"now\":{\"cpu\":"].location != NSNotFound);
        CHECK([js rangeOfString:@"\"unit\":\"vitals-job-x.service\""].location != NSNotFound);
        CHECK([js rangeOfString:@"\"lease\":\"L10\""].location != NSNotFound);
        CHECK(VTJSONParse(j) != nil);
        VTResult *res = [t seriesForKey:VTBytes(@"L9")];
        VTSeriesResult *cpu = [res find:@"cpu"];
        BOOL any = NO;
        for (size_t b = 0; cpu && b < res.nb; b++) any = any || cpu.aggs[b].n > 0;
        CHECK(any);
        // the job ends: its cgroup disappears, and 10 s later the summary is written
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        rm_tree(svc);
        [t tick:now + 4 collector:col];
        [t tick:now + 16 collector:col];
        NSString *summaries = VTStringFromData(VTReadFile(
            [NSString stringWithFormat:@"%@/jobs/%@.jsonl", data, VTMonthName(now + 16)], 1 << 20, NULL) ?: [NSData data]);
        CHECK([summaries rangeOfString:@"\"lease\":\"L10\""].location != NSNotFound);
        CHECK([summaries rangeOfString:@"\"lease\":\"L9\""].location == NSNotFound);
        NSString *endKey = [NSString stringWithFormat:@"\"end\":%lld}\n", (long long)now + 16];
        CHECK([summaries rangeOfString:endKey].location != NSNotFound);
        t = nil; // dealloc persists the live jobs
    }
    NSString *ls = VTReadSmall([data stringByAppendingPathComponent:@"jobs/live.state"]);
    CHECK([ls hasPrefix:@"agent-coord-L9-123.scope 1000 "]);
    rm_tree(root);
}

TEST(linux_jobs_hostile_state) {
    // torn or hostile agent-coord state and live.state never crash the tracker
    NSString *root = tmp_dir(@"hostile");
    if (!root) return;
    NSString *cg = [root stringByAppendingPathComponent:@"cg"];
    NSString *scope = [cg stringByAppendingPathComponent:@"u.slice/agent-coord-Lx-1.scope"];
    NSString *ac = [root stringByAppendingPathComponent:@"ac"], *data = [root stringByAppendingPathComponent:@"data"];
    VTMkdirP(scope);
    VTMkdirP(ac);
    VTMkdirP([data stringByAppendingPathComponent:@"jobs"]);
    put(ac, @"state.json", @"{\"leases\": [{\"id\": \"Lx\", \"granted\": -1e300, \"locks\": [1, null, \"gpu\"]");
    put([data stringByAppendingPathComponent:@"jobs"], @"live.state",
        @"agent-coord-Lx-1.scope 99999999999999999999 nan inf -0 x 18446744073709551616 1e400\n\n \n");
    put(scope, @"cpu.stat", @"usage_usec 18446744073709551615\nuser_usec 1\n");
    put(scope, @"memory.current", @"999999999999999999999\n");
    put(scope, @"io.stat", @"8:0 rbytes=18446744073709551615 wbytes=x\n");
    VTConfig *cfg = [VTConfig new];
    cfg.dataDir = data;
    cfg.agentCoordDir = ac;
    cfg.cgroupRoot = cg;
    cfg.jobsRetention = 60;
    @autoreleasepool {
        VTRegistry *reg = [VTRegistry new];
        id<VTCollector> col = VTCollectorCreate(reg);
        VTJobTracker *t = [VTJobTracker trackerWithConfig:cfg collector:col];
        int64_t now = VTNowS();
        now -= now % 2;
        [t tick:now collector:col];
        put(scope, @"cpu.stat", @"usage_usec 0\n");
        VTSleepMs(50);
        [t tick:now + 2 collector:col];
        NSMutableData *j = [NSMutableData data];
        [t appendJSON:j since:1];
        CHECK(VTJSONParse(j) != nil);
        CHECK([VTStringFromData(j) rangeOfString:@"\"lease\":\"Lx\""].location != NSNotFound);
        CHECK([t seriesForKey:VTBytes(@"nope")] != nil);
    }
    // well-formed state with a label straddling 255 bytes, an absurd grant and
    // an extreme retention (Zig main: utf8Prefix cut, grantTime, now -| retention)
    NSMutableString *label = [NSMutableString string];
    for (int i = 0; i < 254; i++) [label appendString:@"a"];
    [label appendString:@"é"];
    put(ac, @"state.json", [NSString stringWithFormat:@"{\"leases\": [{\"id\": \"Lx\", \"label\": \"%@\", "
                                                     @"\"granted\": 1e300}]}", label]);
    put([data stringByAppendingPathComponent:@"jobs"], @"live.state", @"");
    put([data stringByAppendingPathComponent:@"jobs"], @"9223372036854775807.vjs", @"x");
    put(scope, @"cpu.stat", @"usage_usec 5\n");
    cfg.jobsRetention = INT64_MAX;
    @autoreleasepool {
        VTRegistry *reg = [VTRegistry new];
        id<VTCollector> col = VTCollectorCreate(reg);
        VTJobTracker *t = [VTJobTracker trackerWithConfig:cfg collector:col];
        int64_t now = VTNowS();
        now -= now % 2;
        [t tick:now collector:col];
        NSMutableData *j = [NSMutableData data];
        [t appendJSON:j since:1];
        CHECK(VTJSONParse(j) != nil);
        NSString *js = VTStringFromData(j);
        NSString *want = [NSString stringWithFormat:@"\"%@\"", [label substringToIndex:254]];
        CHECK([js rangeOfString:want].location != NSNotFound);
    }
    rm_tree(root);
}

#endif
