// /proc and /sys parsers (fixtures from parse.zig), collector helpers, the
// RAPL wrap and the fs label logic of fs.zig at 783f5bc.
#include <cmath>

#include "fs.hpp"
#include "parse.hpp"
#include "rapl.hpp"
#include "test.hpp"

using namespace vitals;

namespace {

bool near(double a, double b) { return std::fabs(a - b) < 1e-9; }

constexpr std::string_view kStatFixture =
    "cpu  1000 50 300 8000 100 10 20 0 0 0\n"
    "cpu0 500 25 150 4000 50 5 10 0 0 0\n"
    "cpu1 500 25 150 4000 50 5 10 0 0 0\n"
    "intr 12345 1 2 3\n"
    "ctxt 999\n"
    "btime 1700000000\n"
    "processes 4242\n"
    "procs_running 3\n"
    "procs_blocked 1\n";

}  // namespace

TEST(parse_stat_and_cpu_split) {
    std::vector<CpuTicks> cores;
    ProcStat st = parse_stat(kStatFixture, cores);
    CHECK_EQ(st.ncores, size_t{2});
    CHECK_EQ(cores.size(), size_t{2});
    CHECK_EQ(st.total[0], uint64_t{1000});
    CHECK_EQ(st.forks, uint64_t{4242});
    CHECK_EQ(st.procs_running, uint64_t{3});
    CHECK_EQ(st.procs_blocked, uint64_t{1});
    CpuTicks later = st.total;
    later[0] += 60;
    later[2] += 20;
    later[3] += 100;
    later[4] += 20;
    auto s = cpu_split(st.total, later);
    CHECK(s.has_value());
    CHECK(near(s->busy, 40));
    CHECK(near(s->usr, 30));
    CHECK(near(s->iow, 10));
    CHECK(!cpu_split(st.total, st.total));
    // counters going backwards count as 0, never wrap
    CHECK(!cpu_split(later, st.total));
    // many cores: no fixed cap
    std::string big = "cpu 1 1 1 1 1 1 1 1\n";
    for (int i = 0; i < 600; i++) big += std::format("cpu{} 1 2 3 4 5 6 7 8\n", i);
    big += "btime 42\n";
    CHECK_EQ(parse_stat(big, cores).ncores, size_t{600});
    CHECK_EQ(*parse_btime(big), int64_t{42});
    // short and garbage lines
    ProcStat g = parse_stat("cpu\ncpu0 x y\nprocs_running -1\nprocesses 99999999999999999999999\n", cores);
    CHECK_EQ(g.ncores, size_t{1});
    CHECK_EQ(g.procs_running, uint64_t{0});
    CHECK_EQ(g.forks, uint64_t{0});
}

TEST(parse_meminfo) {
    MemInfo m = parse_meminfo(
        "MemTotal:       65000000 kB\n"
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
        "Percpu:            10000 kB\n");
    CHECK_EQ(m.wired(), uint64_t{390000});
    CHECK_EQ(m.total, uint64_t{65000000});
    CHECK_EQ(m.available, uint64_t{30000000});
    CHECK_EQ(m.sreclaimable, uint64_t{500000});
    CHECK_EQ(m.swap_free, uint64_t{7000000});
    MemInfo huge = parse_meminfo("SUnreclaim: 18446744073709551615 kB\nPercpu: 5 kB\n");
    CHECK_EQ(huge.wired(), UINT64_MAX);
}

TEST(parse_pressure_vmstat_arc_misc) {
    Pressure p = parse_pressure(
        "some avg10=1.50 avg60=0.80 avg300=0.10 total=123456\n"
        "full avg10=0.00 avg60=0.00 avg300=0.00 total=789\n");
    CHECK_EQ(*p.some_us, uint64_t{123456});
    CHECK_EQ(*p.full_us, uint64_t{789});
    CHECK(near(*p.some_avg10, 1.5));
    Pressure cpu_only = parse_pressure("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n");
    CHECK(!cpu_only.full_us);
    CHECK(!parse_pressure("some total=x\n").some_us);
    VmStat v = parse_vmstat("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n");
    CHECK_EQ(v.pswpout, uint64_t{20});
    CHECK_EQ(v.pgmajfault, uint64_t{30});
    Arc a = parse_arcstats(
        "13 1 0x01 123 33456 1234 5678\n"
        "name                            type data\n"
        "hits                            4    1000\n"
        "misses                          4    10\n"
        "size                            4    2147483648\n");
    CHECK_EQ(a.size, uint64_t{2147483648});
    CHECK_EQ(a.misses, uint64_t{10});
    CHECK_EQ(a.hits, uint64_t{1000});
    CHECK_EQ((*parse_mm_stat("4096 1024 2048 0 2048 0 0 0 0\n"))[0], uint64_t{4096});
    CHECK(!parse_mm_stat("1 2\n"));
    auto l = parse_load("2.50 1.00 0.50 2/300 1234\n");
    CHECK(near((*l)[0], 2.5));
    CHECK(near((*l)[2], 0.5));
    CHECK(!parse_load("2.5 x 1\n"));
    CHECK_EQ(*parse_btime("cpu 1 2 3\nbtime 1700000000\nprocesses 5\n"), int64_t{1700000000});
    CHECK(!parse_btime("cpu 1\n"));
    CHECK(near(*parse_cpuinfo_mhz("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n"), 3000));
    CHECK(!parse_cpuinfo_mhz("processor : 0\n"));
    CHECK_EQ(*core_label("Core 7\n"), uint32_t{7});
    CHECK(!core_label("Package id 0\n"));
    CHECK(!core_label("Core 99999999999"));
}

TEST(parse_diskstats_netdev) {
    Lines d(" 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0\n"
            "   8       0 sda 1 2 3\n"
            "   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0\n");
    auto a = next_disk(d);
    CHECK(a && a->name == "nvme0n1");
    CHECK_EQ(a->rd_sectors, uint64_t{2048});
    CHECK_EQ(a->wr_sectors, uint64_t{4096});
    CHECK_EQ(a->io_ms, uint64_t{700});
    auto b = next_disk(d);
    CHECK(b && b->name == "sdb");
    CHECK(!next_disk(d));
    Lines n("Inter-|   Receive                                                |  Transmit\n"
            " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n"
            "    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0\n"
            "  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0\n");
    auto lo = next_net(n);
    CHECK(lo && lo->name == "lo");
    auto e = next_net(n);
    CHECK(e && e->name == "eth0");
    CHECK_EQ(e->rx, uint64_t{5000});
    CHECK_EQ(e->tx, uint64_t{7000});
    CHECK(!next_net(n));
}

TEST(parse_cgroup_files) {
    CpuStat c = parse_cpu_stat("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n");
    CHECK_EQ(c.usage_us, uint64_t{1500});
    CHECK_EQ(c.system_us, uint64_t{500});
    auto io = parse_io_stat("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n");
    CHECK_EQ(io[0], uint64_t{101});
    CHECK_EQ(io[1], uint64_t{202});
    // Zig's `+=` panics here; saturate instead
    auto big = parse_io_stat("1:0 rbytes=18446744073709551615\n2:0 rbytes=5\n");
    CHECK_EQ(big[0], UINT64_MAX);
    CHECK(*cgroup_v2_path("0::/user.slice/x.scope\n") == "/user.slice/x.scope");
    CHECK(!cgroup_v2_path("1:name=systemd:/x\n"));
}

TEST(parse_sig_and_gpu_metrics) {
    CHECK_EQ(sig(1234, 2), 1200.0);
    CHECK_EQ(sig(7.2, 2), 7.0);
    CHECK_EQ(sig(-1, 2), 0.0);
    std::string b(80, '\0');
    b[2] = 2;
    wr_le32(b.data() + 40, 15 | (6000u << 16));
    wr_le32(b.data() + 44, 4000 | (0xFFFFu << 16));
    auto s = parse_gpu_metrics_v2(b);
    CHECK(s.has_value());
    CHECK(near(s->cpu, 6));
    CHECK(near(s->soc, 4));
    CHECK(!s->gfx);
    CHECK_EQ(*s->socket, 15.0);
    CHECK(!parse_gpu_metrics_v2(b.substr(0, 63)));
    b[2] = 1;
    CHECK(!parse_gpu_metrics_v2(b));
    // a CPU figure far above the socket power is rejected
    b[2] = 2;
    wr_le32(b.data() + 40, 5 | (60000u << 16));
    CHECK(!parse_gpu_metrics_v2(b));
}

TEST(parse_agent_kind_and_cpu_name) {
    CHECK_EQ(*agent_kind("2.1.30"), 0);
    CHECK_EQ(*agent_kind("claude"), 0);
    CHECK_EQ(*agent_kind("codex"), 1);
    CHECK_EQ(*agent_kind("node-MainThread"), 2);
    CHECK(!agent_kind("bash"));
    CHECK(!agent_kind("1.2"));
    CHECK(!agent_kind(""));
    CHECK_EQ(clean_cpu_name("AMD Ryzen 5 5600X 6-Core Processor"), std::string("Ryzen 5 5600X 6-Core"));
    CHECK_EQ(clean_cpu_name("Intel(R) Core(TM) i9-14900K"), std::string("i9-14900K"));
    CHECK_EQ(clean_cpu_name("AMD Ryzen 7 PRO 8700GE w/ Radeon 780M Graphics"), std::string("Ryzen 7 PRO 8700GE"));
    // 48-byte cap never splits a UTF-8 sequence
    std::string longname(47, 'x');
    longname += "\xc3\xa9";
    auto cn = clean_cpu_name(longname);
    CHECK_EQ(cn.size(), size_t{47});
    CHECK_EQ(utf8_prefix("ab\xc3\xa9", 3), std::string_view("ab"));
    CHECK_EQ(utf8_prefix("abc", 3), std::string_view("abc"));
}

TEST(rapl_wrap) {
    CHECK_EQ(rapl_delta(100, 150, 1000), uint64_t{50});
    CHECK_EQ(rapl_delta(900, 100, 1000), uint64_t{200});
    // Zig main's wrapDelta tests
    CHECK_EQ(rapl_delta(10, 15, 100), uint64_t{5});
    CHECK_EQ(rapl_delta(90, 5, 100), uint64_t{15});
    CHECK_EQ(rapl_delta(90, 5, 0), uint64_t{0});
    CHECK_EQ(rapl_delta(500, 5, 100), uint64_t{0});
    // previous value equal to the maximum: wrapped once
    CHECK_EQ(rapl_delta(100, 5, 100), uint64_t{5});
    CHECK_EQ(rapl_delta(2000, 100, 0), uint64_t{0});
    CHECK_EQ(rapl_delta(1, UINT64_MAX - 1, UINT64_MAX), UINT64_MAX - 2);
}

TEST(fs_labels) {
    using namespace fs_detail;
    CHECK_EQ(label_for("/", 1), std::string("root"));
    CHECK_EQ(label_for("/mnt/models", 1), std::string("models"));
    CHECK_EQ(label_for("/Volumes/My Disk", 1), std::string("My_Disk"));
    CHECK_EQ(label_for("/mnt/a/data", 2), std::string("a-data"));
    CHECK_EQ(label_for("/mnt/a/data", 5), std::string("mnt-a-data"));
    CHECK_EQ(label_for("/mnt/a/data/", 1), std::string("data"));
    CHECK_EQ(label_for("//", 1), std::string("fs"));
    CHECK_EQ(label_for("/a//b", 3), std::string("a--b"));
    CHECK_EQ(label_for("/x/" + std::string(200, 'a'), 1), std::string(80, 'a'));
    CHECK_EQ(unescape_mount("/mnt/a\\040b"), std::string("/mnt/a b"));
    CHECK_EQ(unescape_mount("/mnt/a\\777b"), std::string("/mnt/a\\777b"));
    CHECK_EQ(unescape_mount("/x\\04"), std::string("/x\\04"));
    CHECK_EQ(sanitize(""), std::string("fs"));
    CHECK_EQ(sanitize("p\xc3\xa9"), std::string("p__"));
}

TEST(fs_same_last_component_gets_distinct_labels) {
    using namespace fs_detail;
    auto m = [](std::string key, std::string mount) {
        return Mnt{std::move(key), std::move(mount), false, 2ULL << 30, 1ULL << 30, 1ULL << 30};
    };
    std::vector<Mnt> mnts = {m("/dev/sda1", "/mnt/a/data"), m("/dev/sdb1", "/mnt/b/data"), m("/dev/sdc1", "/srv/models"),
                             m("/dev/sdd1", "/x/data"), m("/dev/sde1", "/y/data")};
    auto picks = pick_all(mnts);
    CHECK_EQ(picks.size(), size_t{5});
    CHECK_EQ(picks[0].label, std::string("a-data"));
    CHECK_EQ(picks[1].label, std::string("b-data"));
    CHECK_EQ(picks[2].label, std::string("models"));
    CHECK_EQ(picks[3].label, std::string("x-data"));
    CHECK_EQ(picks[4].label, std::string("y-data"));
    // identical paths on two devices: "-2" suffix after the depth rounds
    auto same = pick_all({m("/dev/sda1", "/a/data"), m("/dev/sdb1", "/a/data")});
    CHECK_EQ(same.size(), size_t{2});
    CHECK_EQ(same[0].label, std::string("a-data"));
    CHECK_EQ(same[1].label, std::string("a-data-2"));
    // one device mounted twice: listed once, under its shortest mount; small ones skipped
    auto dup = pick_all({m("/dev/sda1", "/srv/long/path"), m("/dev/sda1", "/srv"), Mnt{"/dev/sdz", "/tiny", false, 1 << 20, 0, 0}});
    CHECK_EQ(dup.size(), size_t{1});
    CHECK_EQ(dup[0].mount, std::string("/srv"));
    // ZFS: one pick per pool, size = min avail + sum of used, labelled by pool
    std::vector<Mnt> z = {Mnt{"tank", "/tank/a", true, 0, 5ULL << 30, 1ULL << 30},
                          Mnt{"tank", "/tank", true, 0, 4ULL << 30, 2ULL << 30}};
    auto zp = pick_all(z);
    CHECK_EQ(zp.size(), size_t{1});
    CHECK_EQ(zp[0].label, std::string("tank"));
    CHECK_EQ(zp[0].mount, std::string("/tank"));
    CHECK_EQ(zp[0].size, 7ULL << 30);
    CHECK_EQ(zp[0].avail, 4ULL << 30);
    // more than 32 filesystems: capped like Zig
    std::vector<Mnt> many;
    for (int i = 0; i < 40; i++) many.push_back(m(std::format("/dev/x{}", i), std::format("/m/d{}", i)));
    CHECK_EQ(pick_all(many).size(), size_t{32});
}
