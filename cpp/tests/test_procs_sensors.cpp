// procs.zig and sensors.zig tests, ported.
#include <unistd.h>

#include <cmath>
#include <filesystem>
#include <fstream>

#include "procs.hpp"
#include "sensors.hpp"
#include "test.hpp"

using namespace vitals;
using namespace vitals::procs;

TEST(procs_parse_stat_with_hostile_name) {
    const std::string_view text =
        "4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 "
        "18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n";
    auto st = parse_stat(text);
    CHECK(st.has_value());
    if (!st) return;
    CHECK_EQ(st->comm, std::string_view("tmux: server (x) "));
    CHECK_EQ(st->state, 'S');
    CHECK_EQ(st->ppid, 1);
    CHECK_EQ(st->ticks, uint64_t{165});
    CHECK_EQ(st->threads, uint32_t{3});
    CHECK_EQ(st->start, uint64_t{99887766});
    CHECK_EQ(st->rss_pages, uint64_t{2468});
    CHECK(!parse_stat("12 (x) S 1 2"));
    CHECK(!parse_stat("garbage"));
}

TEST(procs_io_status_cmdline) {
    auto io = parse_io("rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n");
    CHECK(io && (*io)[0] == 4096 && (*io)[1] == 8192);
    CHECK(!parse_io("rchar: 1\n"));
    CHECK(parse_status_uid("Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n") == std::optional<uint32_t>(1000));
    CHECK_EQ(cmdline(std::string_view("python3\0-c\0print(1)\t\0", 20)), std::string("python3 -c print(1) "));
    CHECK_EQ(cmdline(""), std::string(""));
}

TEST(procs_procargs2_and_nettop) {
    std::string raw(4, '\0');
    wr_le32(raw.data(), 2);
    raw += std::string_view("/bin/zsh\0\0\0zsh\0-l\0HOME=/x\0", 26);
    CHECK_EQ(proc_args2(raw), std::string("zsh -l"));
    auto e = parse_nettop_line("com.apple.WebKi.8123,3141120,3747468,");
    CHECK(e && e->pid == 8123 && e->rx == 3141120);
    CHECK(!parse_nettop_line(",bytes_in,bytes_out,"));
}

TEST(procs_top_n_by_each_key) {
    std::vector<Proc> list(4);
    list[0].pid = 10, list[0].cpu = 5.0f, list[0].mem = 300, list[0].rd = 10, list[0].wr = 0, list[0].watts = 0.5f;
    list[1].pid = 11, list[1].cpu = 50.0f, list[1].mem = 100;
    list[2].pid = 12, list[2].mem = 900, list[2].rd = 0, list[2].wr = 1000, list[2].rx = 5, list[2].watts = 2.0f;
    list[3].pid = 13, list[3].cpu = 50.0f, list[3].mem = 200;
    struct Exp {
        Key k;
        int32_t a, b;
    };
    for (auto e : {Exp{Key::Cpu, 11, 13}, Exp{Key::Mem, 12, 10}, Exp{Key::Disk, 12, 10}, Exp{Key::Net, 12, 10}, Exp{Key::Energy, 12, 10}}) {
        auto top = top_n(list, e.k, 2);
        CHECK_EQ(top.size(), size_t{2});
        CHECK_EQ(list[top[0]].pid, e.a);
        CHECK_EQ(list[top[1]].pid, e.b);
    }
    auto all = top_n(list, Key::Cpu, 99);
    CHECK_EQ(list[all[3]].pid, 12);
}

TEST(procs_p_payload_round_trip) {
    std::string b = "sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n";
    Proc p;
    p.pid = 77, p.cpu = 12.34f, p.mem = uint64_t{1} << 30, p.rd = 512, p.watts = 1.5f;
    p.set_name("my\tproc");
    write_row(b, p, "alice", "my proc --flag\twith tab");
    CHECK(b.find("77\talice\t12.3\t1073741824\t512\t-\t-\t-\t1.500\tmy proc\tmy proc --flag with tab\n") != std::string::npos);
    b += "88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n";
    Header hdr;
    auto rows = parse(b, hdr, 4);
    CHECK_EQ(rows.size(), size_t{2});
    CHECK(hdr.sort == Key::Mem);
    CHECK(hdr.keys[2] && !hdr.keys[3]);
    CHECK(hdr.energy_est);
    CHECK_EQ(hdr.procs, size_t{412});
    CHECK_EQ(hdr.unreadable, size_t{3});
    CHECK(hdr.interval == 4);
    if (rows.size() == 2) {
        CHECK_EQ(rows[0].pid, 77);
        CHECK_EQ(rows[0].user, std::string_view("alice"));
        CHECK(std::fabs(*rows[0].cpu - 12.3) < 0.001);
        CHECK(!rows[0].wr && !rows[0].rx);
        CHECK_EQ(rows[0].name, std::string_view("my proc"));
        CHECK_EQ(rows[1].name, std::string_view("sh"));
        CHECK(!rows[1].mem);
    }
    CHECK(parse("", hdr, 4).empty());
    CHECK(parse("sort=bogus\n\nnot-a-pid\tx\n", hdr, 4).empty());
    CHECK(hdr.sort == Key::Cpu);
}

TEST(procs_live_scan) {
    Scanner s;
    s.scan(mono_ns(), 10.0);
    sleep_ms(50);
    s.scan(mono_ns(), 10.0);
    CHECK(!s.list().empty());
    bool found = false;
    for (const auto& p : s.list()) {
        if (p.pid != ::getpid()) continue;
        found = true;
        CHECK(p.mem && *p.mem > 0);
        CHECK(p.cpu.has_value());
    }
    CHECK(found);
    std::string b;
    s.write(b, Opts{Key::Mem, 5, true});
    Header hdr;
    auto rows = parse(b, hdr, 8);
    CHECK(!rows.empty() && rows.size() <= 5);
    if (!rows.empty()) CHECK(!rows[0].name.empty());
    if (rows.size() > 1) CHECK(*rows[0].mem >= *rows[1].mem);
#if VITALS_LINUX
    // stat fds are kept between scans and dropped on reset
    CHECK(s.open_fds() > 0 && s.open_fds() <= s.fd_budget());
    s.reset();
    CHECK_EQ(s.open_fds(), size_t{0});
#endif
}

TEST(sensors_n_payload_round_trip) {
    std::string b = "t=1800000000\nfuture=1\n\n";
    sensors::write_row(b, "cpu", "k10temp Tctl", "C", 70.875, 95);
    sensors::write_row(b, "fans", "nct6798 fan2\twith tab", "rpm", 1203, std::nullopt);
    sensors::write_row(b, "voltage", "in0", "V", std::nullopt, std::nullopt);
    sensors::write_text(b, "battery", "State", "charging");
    b += "gpu\tg0\tW\t-\nbad line\n";
    CHECK(b.find("cpu\tk10temp Tctl\tC\t70.88\t95.00\n") != std::string::npos);
    auto rows = sensors::parse(b);
    CHECK_EQ(rows.size(), size_t{4});
    if (rows.size() == 4) {
        CHECK_EQ(rows[0].label, std::string_view("k10temp Tctl"));
        CHECK(std::fabs(*rows[0].value - 70.88) < 0.001);
        CHECK_EQ(*rows[0].max, 95.0);
        CHECK_EQ(rows[1].label, std::string_view("nct6798 fan2 with tab"));
        CHECK(!rows[1].max);
        CHECK_EQ(rows[2].text, std::string_view("charging"));
        CHECK(!rows[3].value);
    }
    CHECK(sensors::group_rank("cpu") < sensors::group_rank("fans") && sensors::group_rank("bogus") == sensors::kGroups.size());
}

TEST(sensors_hwmon_names_and_groups) {
    using sensors::Kind;
    CHECK(sensors::hwmon_file("temp3_input")->kind == Kind::Temp);
    CHECK_EQ(sensors::hwmon_file("temp3_input")->n, uint32_t{3});
    CHECK(sensors::hwmon_file("power1_average")->kind == Kind::Power);
    CHECK(!sensors::hwmon_file("temp1_label"));
    CHECK(!sensors::hwmon_file("fan1_average"));
    CHECK(!sensors::hwmon_file("in_input"));
    CHECK(!sensors::hwmon_file("uevent"));
    CHECK_EQ(sensors::chip_group("k10temp"), std::string_view("cpu"));
    CHECK_EQ(sensors::chip_group("nct6798"), std::string_view("board"));
    CHECK_EQ(sensors::chip_group("gigabyte_wmi"), std::string_view("board"));
    CHECK_EQ(sensors::chip_group("nvme"), std::string_view("drives"));
    CHECK_EQ(sensors::chip_group("amdgpu"), std::string_view("gpu"));
    CHECK_EQ(sensors::chip_group("acpitz"), std::string_view("other"));
    CHECK(!sensors::plausible(Kind::Temp, 0) && sensors::plausible(Kind::Temp, 45) && !sensors::plausible(Kind::Temp, -273));
}

TEST(sensors_hwmon_tree) {
    const std::string root = std::format("{}/vitals-cpp-hwmon-{}", getenv_or("TMPDIR", "/tmp"), ::getpid());
    const std::pair<const char*, const char*> files[] = {
        {"hwmon0/name", "k10temp\n"},       {"hwmon0/temp1_input", "70875\n"},   {"hwmon0/temp1_label", "Tctl\n"},
        {"hwmon0/temp3_input", "75250\n"},  {"hwmon0/temp3_label", "Tccd1\n"},  {"hwmon2/name", "nct6798\n"},
        {"hwmon2/fan2_input", "1203\n"},    {"hwmon2/fan2_max", "2400\n"},      {"hwmon2/in0_input", "1218\n"},
        {"hwmon2/temp1_input", "41000\n"},  {"hwmon2/temp2_input", "-273000\n"}, {"hwmon2/temp7_input", "52000\n"},
        {"hwmon2/temp7_crit", "100000\n"},  {"hwmon10/name", "amdgpu\n"},        {"hwmon10/power1_input", "32000000\n"},
        {"hwmon10/power1_average", "31000000\n"}, {"hwmon10/in0_input", "949\n"}, {"hwmon10/in0_label", "vddnb\n"},
    };
    for (auto [rel, body] : files) {
        const std::string path = root + "/" + rel;
        const std::string dir = path.substr(0, path.rfind('/'));
        CHECK(mkdirp(dir).has_value());
        CHECK(write_atomic(dir, path.substr(dir.size() + 1), body).has_value());
    }
    {
        sensors::Hwmon h;
        h.root = root;
        h.refresh_all(mono_ns());
        std::string b = "\n";
        h.write(b);
        auto rows = sensors::parse(b);
        CHECK_EQ(rows.size(), size_t{8});
        if (rows.size() == 8) {
            CHECK_EQ(rows[0].label, std::string_view("k10temp Tctl"));
            CHECK_EQ(rows[0].group, std::string_view("cpu"));
            CHECK_EQ(rows[1].label, std::string_view("k10temp Tccd1"));
            CHECK_EQ(rows[2].label, std::string_view("nct6798 temp1"));
            CHECK_EQ(rows[2].group, std::string_view("board"));
            CHECK_EQ(rows[3].label, std::string_view("nct6798 temp7"));
            CHECK_EQ(*rows[3].max, 100.0);
            CHECK_EQ(rows[4].group, std::string_view("fans"));
            CHECK_EQ(*rows[4].max, 2400.0);
            CHECK_EQ(rows[5].group, std::string_view("voltage"));
            CHECK(std::fabs(*rows[5].value - 1.218) < 1e-9);
            CHECK_EQ(rows[6].label, std::string_view("amdgpu vddnb"));
            CHECK_EQ(rows[6].group, std::string_view("gpu"));
            CHECK_EQ(rows[7].label, std::string_view("amdgpu power1"));
            CHECK_EQ(*rows[7].value, 32.0);
        }
        CHECK(h.board_max() == std::optional<double>(52));
    }
    for (const char* d : {"hwmon0", "hwmon2", "hwmon10"}) {
        const std::string dir = root + "/" + d;
        for (const auto& n : list_dir(dir).value_or(std::vector<std::string>{})) ::unlink((dir + "/" + n).c_str());
        ::rmdir(dir.c_str());
    }
    ::rmdir(root.c_str());
}

TEST(sensors_battery_uevent) {
    const std::string_view text =
        "POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CYCLE_COUNT=412\n"
        "POWER_SUPPLY_VOLTAGE_NOW=11800000\nPOWER_SUPPLY_POWER_NOW=9500000\nPOWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\n"
        "POWER_SUPPLY_ENERGY_FULL=48450000\nPOWER_SUPPLY_ENERGY_NOW=19000000\nPOWER_SUPPLY_CAPACITY=39\nPOWER_SUPPLY_TEMP=312\n";
    auto b = sensors::parse_uevent(text);
    CHECK_EQ(b.state, std::string_view("discharging"));
    CHECK_EQ(*b.pct, 39.0);
    CHECK_EQ(*b.cycles, 412.0);
    CHECK(std::fabs(*b.health - 85) < 1e-9);
    CHECK(std::fabs(*b.watts + 9.5) < 1e-9);
    CHECK(std::fabs(*b.minutes - 120) < 1e-6);
    CHECK(std::fabs(*b.temp - 31.2) < 1e-9);
    auto c2 = sensors::parse_uevent(
        "POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\nPOWER_SUPPLY_CHARGE_FULL=4000000\n"
        "POWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n");
    CHECK(std::fabs(*c2.watts - 18) < 1e-9);
    CHECK(std::fabs(*c2.health - 80) < 1e-9);
    CHECK(std::fabs(*c2.minutes - 60) < 1e-6);
    CHECK(!sensors::parse_uevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").pct);
}

TEST(sensors_smc_key_groups) {
    CHECK_EQ(sensors::smc_group("Tp01")->group, std::string_view("cpu"));
    CHECK_EQ(sensors::smc_group("Te05")->what, std::string_view("E-core"));
    CHECK_EQ(sensors::smc_group("Tg0D")->group, std::string_view("gpu"));
    CHECK_EQ(sensors::smc_group("Ts0P")->what, std::string_view("Palm rest"));
    CHECK_EQ(sensors::smc_group("PSTR")->what, std::string_view("System total"));
    CHECK_EQ(sensors::smc_group("VD0R")->group, std::string_view("voltage"));
    CHECK(!sensors::smc_group("F0Ac") && !sensors::smc_group("Tp0"));
    CHECK(!sensors::smc_plausible('P', 100) && sensors::smc_plausible('P', 12.5) && !sensors::smc_plausible('T', 5));
}

// procs.zig "scan period: 2 s up to about 1,000 processes, 4 s above, with
// hysteresis"
TEST(procs_scan_period_and_power_mean) {
    constexpr uint64_t S = kPeriodSmallNs, L = kPeriodLargeNs;
    CHECK(next_period(S, 0) == S);
    CHECK(next_period(S, 1100) == S);
    CHECK(next_period(S, 1101) == L);
    CHECK(next_period(L, 1101) == L);
    CHECK(next_period(L, 1000) == L);  // between: no flapping
    CHECK(next_period(L, 900) == L);
    CHECK(next_period(L, 899) == S);
    CHECK(next_period(S, 1000) == S);
    PowerMean m;
    CHECK(m.take(7.0) == 7.0);
    CHECK(!m.take(std::nullopt));
    m.add(10.0);
    m.add(std::nullopt);
    m.add(std::nan(""));
    m.add(20.0);
    CHECK(m.take(99.0) == 15.0);
    CHECK(m.take(99.0) == 99.0);  // cleared
}

#if VITALS_LINUX
namespace {
// written in place (same inode): the scanner keeps stat files open
void fake_write(const std::string& dir, const char* name, const std::string& text) {
    std::filesystem::create_directories(dir);
    std::ofstream(dir + "/" + name, std::ios::trunc) << text;
}
void fake_proc(const std::string& root, int pid, uint64_t ticks, uint64_t start, uint64_t rd) {
    const std::string dir = std::format("{}/{}", root, pid);
    fake_write(dir, "stat", std::format("{} (x y) S 1 1 1 0 -1 0 0 0 0 0 {} 0 0 0 20 0 1 0 {} 100 25 0\n", pid, ticks, start));
    fake_write(dir, "io", std::format("rchar: 1\nread_bytes: {}\nwrite_bytes: 0\n", rd));
}
void fake_stat_only(const std::string& root, int pid) {
    fake_write(std::format("{}/{}", root, pid), "stat", std::format("{} (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 {} 100 25 0\n", pid, pid));
}
const Proc* find_proc(const Scanner& s, int pid) {
    for (const Proc& p : s.list())
        if (p.pid == pid) return &p;
    return nullptr;
}
}  // namespace

// procs.zig "Linux fake proc root: the period follows the process count;
// rates over the elapsed time"
TEST(procs_linux_fake_proc_period_follows_count_rates_over_elapsed_time) {
    const std::string root = std::format("{}/vitals-cpp-fakeproc-period-{}", getenv_or("TMPDIR", "/tmp"), ::getpid());
    std::filesystem::remove_all(root);
    fake_proc(root, 100, 1000, 77, 0);
    fake_proc(root, 200, 500, 88, 0);
    // 1,148 idle processes: 1,150 in all
    for (int i = 0; i < 1148; i++) fake_stat_only(root, 1000 + i);
    {
        Scanner s(root);
        constexpr uint64_t ms = 1'000'000ULL;
        CHECK(s.period_ns() == kPeriodSmallNs);
        s.scan(1000 * ms, 10.0);
        CHECK_EQ(s.list().size(), size_t{1150});
        // above 1,100: 4 s, but the scan after a first reading comes at 2 s
        CHECK(s.period_ns() == kPeriodLargeNs);
        CHECK(s.period_now() == kPeriodSmallNs);
        CHECK(!s.due(2900 * ms, 0) && s.due(3000 * ms, 0));
        s.scan(3000 * ms, 10.0);
        CHECK(s.period_now() == kPeriodLargeNs);
        CHECK(!s.due(6900 * ms, 0) && s.due(6900 * ms, 100 * ms) && s.due(7000 * ms, 0));
        {
            std::string b;
            Opts o;
            o.n = 1;
            o.args = false;
            s.write(b, o);
            Header hdr;
            (void)parse(b, hdr, 1);
            CHECK(hdr.interval == 4);
            CHECK_EQ(hdr.procs, size_t{1150});
        }
        // 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
        // too; package power over the window is 12 W: rates are per second
        // of the 4 s, not of 2 s
        fake_proc(root, 100, 1200, 77, 8192);
        fake_proc(root, 200, 700, 88, 0);
        s.scan(7000 * ms, 12.0);
        const Proc* p = find_proc(s, 100);
        CHECK(std::fabs(s.window_s() - 4) < 1e-9);
        CHECK(p && p->cpu && std::fabs(*p->cpu - 50) < 0.001);
        CHECK(p && p->rd && *p->rd == 2048);
        CHECK(p && p->watts && std::fabs(*p->watts - 6) < 0.001);  // half the ticks
        p = find_proc(s, 200);
        CHECK(p && p->watts && std::fabs(*p->watts - 6) < 0.001);
        p = find_proc(s, 1000);
        CHECK(p && p->cpu && *p->cpu == 0);
        // down to 950 (between the thresholds): stays at 4 s
        for (int i = 948; i < 1148; i++) std::filesystem::remove_all(std::format("{}/{}", root, 1000 + i));
        s.scan(11000 * ms, 10.0);
        CHECK_EQ(s.list().size(), size_t{950});
        CHECK(s.period_ns() == kPeriodLargeNs);
        // below 900: back to 2 s
        for (int i = 848; i < 948; i++) std::filesystem::remove_all(std::format("{}/{}", root, 1000 + i));
        s.scan(15000 * ms, 10.0);
        CHECK_EQ(s.list().size(), size_t{850});
        CHECK(s.period_ns() == kPeriodSmallNs);
        // up to 1,050 (between): stays at 2 s
        for (int i = 848; i < 1048; i++) fake_stat_only(root, 1000 + i);
        s.scan(17000 * ms, 10.0);
        CHECK_EQ(s.list().size(), size_t{1050});
        CHECK(s.period_ns() == kPeriodSmallNs);
        // a pause keeps the period (it follows the host) but needs a new window
        s.reset();
        CHECK(s.due(17001 * ms, 0));
        CHECK(s.period_now() == kPeriodSmallNs);
    }
    std::filesystem::remove_all(root);
}
#endif
