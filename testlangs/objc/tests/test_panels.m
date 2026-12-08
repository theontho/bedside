// Process and sensor collectors and their wire formats (procs.zig and
// sensors.zig tests).
#include <math.h>
#include <stdlib.h>
#include <unistd.h>

#import "VTProcs.h"
#import "VTSensors.h"
#import "VTSeries.h"
#import "test.h"

#define CHECK_CSTR(a, b) CHECK(strcmp((a), (b)) == 0)

static bool str_is(str_t s, const char *c) { return str_eqc(s, c); }

TEST(procs_parse_stat_hostile_comm) {
    const char *text = "4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 "
                       "15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n";
    stat_fields_t st;
    CHECK(procs_parse_stat(text, strlen(text), &st));
    CHECK(str_is(st.comm, "tmux: server (x) "));
    CHECK_EQ(st.state, 'S');
    CHECK_EQ(st.ppid, 1);
    CHECK_EQ(st.ticks, 165);
    CHECK_EQ(st.threads, 3);
    CHECK_EQ(st.start, 99887766);
    CHECK_EQ(st.rss_pages, 2468);
    CHECK(!procs_parse_stat("12 (x) S 1 2", 12, &st));
    CHECK(!procs_parse_stat("garbage", 7, &st));
}

TEST(procs_parse_io_uid_cmdline) {
    const char *io = "rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n";
    uint64_t v[2];
    CHECK(procs_parse_io(io, strlen(io), v));
    CHECK_EQ(v[0], 4096);
    CHECK_EQ(v[1], 8192);
    CHECK(!procs_parse_io("rchar: 1\n", 9, v));
    const char *st = "Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n";
    uint32_t uid = 0;
    CHECK(procs_parse_status_uid(st, strlen(st), &uid));
    CHECK_EQ(uid, 1000);
    char b[64];
    const char raw[] = "python3\0-c\0print(1)\t\0";
    size_t n = procs_cmdline(raw, sizeof raw - 1, b, sizeof b);
    b[n] = 0;
    CHECK_CSTR(b, "python3 -c print(1) ");
    CHECK_EQ(procs_cmdline("", 0, b, sizeof b), 0);
}

TEST(procs_args2_and_nettop) {
    uint8_t raw[64] = {2, 0, 0, 0};
    const char body[] = "/bin/zsh\0\0\0zsh\0-l\0HOME=/x\0";
    memcpy(raw + 4, body, sizeof body - 1);
    char b[64];
    size_t n = procs_args2(raw, 4 + sizeof body - 1, b, sizeof b);
    b[n] = 0;
    CHECK_CSTR(b, "zsh -l");
    int32_t pid;
    uint64_t rx, tx;
    const char *l = "com.apple.WebKi.8123,3141120,3747468,";
    CHECK(procs_parse_nettop_line(l, strlen(l), &pid, &rx, &tx));
    CHECK_EQ(pid, 8123);
    CHECK_EQ(rx, 3141120);
    CHECK_EQ(tx, 3747468);
    CHECK(!procs_parse_nettop_line(",bytes_in,bytes_out,", 20, &pid, &rx, &tx));
}

TEST(procs_top_n_each_key_unknown_last) {
    proc_t list[4];
    memset(list, 0, sizeof list);
    list[0] = (proc_t){.pid = 10, .has_cpu = true, .cpu = 5, .has_mem = true, .mem = 300, .has_rd = true, .rd = 10, .has_wr = true, .wr = 0, .has_watts = true, .watts = 0.5f};
    list[1] = (proc_t){.pid = 11, .has_cpu = true, .cpu = 50, .has_mem = true, .mem = 100};
    list[2] = (proc_t){.pid = 12, .has_mem = true, .mem = 900, .has_rd = true, .rd = 0, .has_wr = true, .wr = 1000, .has_rx = true, .rx = 5, .has_watts = true, .watts = 2};
    list[3] = (proc_t){.pid = 13, .has_cpu = true, .cpu = 50, .has_mem = true, .mem = 200};
    static const int32_t first[5][2] = {{11, 13}, {12, 10}, {12, 10}, {12, 10}, {12, 10}};
    for (int k = 0; k < 5; k++) {
        uint32_t *top;
        size_t n = procs_top_n(list, 4, k, 2, &top);
        CHECK_EQ(n, 2);
        CHECK_EQ(list[top[0]].pid, first[k][0]);
        CHECK_EQ(list[top[1]].pid, first[k][1]);
        free(top);
    }
    uint32_t *all;
    procs_top_n(list, 4, PK_CPU, 99, &all);
    CHECK_EQ(list[all[3]].pid, 12);
    free(all);
}

TEST(procs_payload_round_trip) {
    buf_t b = {0};
    buf_cstr(&b, "sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n");
    proc_t p;
    memset(&p, 0, sizeof p);
    p.pid = 77;
    p.has_cpu = true;
    p.cpu = 12.34f;
    p.has_mem = true;
    p.mem = 1ULL << 30;
    p.has_rd = true;
    p.rd = 512;
    p.has_watts = true;
    p.watts = 1.5f;
    memcpy(p.name, "my\tproc", 7);
    p.name_len = 7;
    const char *args = "my proc --flag\twith tab";
    procs_write_row(&b, &p, "alice", args, strlen(args));
    buf_cstr(&b, "88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n");
    phdr_t h;
    prow_t rows[4];
    size_t n = procs_parse((const char *)b.p, b.len, &h, rows, 4);
    CHECK_EQ(n, 2);
    CHECK_EQ(h.sort, PK_MEM);
    CHECK(h.keys[PK_DISK] && !h.keys[PK_NET]);
    CHECK(h.energy_est);
    CHECK_EQ(h.procs, 412);
    CHECK_EQ(h.unreadable, 3);
    CHECK(h.interval == 4);
    CHECK_EQ(rows[0].pid, 77);
    CHECK(str_is(rows[0].user, "alice"));
    CHECK(fabs(rows[0].cpu - 12.3) < 0.001);
    CHECK(rows[0].mem == (double)(1ULL << 30));
    CHECK(!rows[0].has_wr && !rows[0].has_rx);
    CHECK(str_is(rows[0].name, "my proc"));
    CHECK(str_is(rows[0].args, "my proc --flag with tab"));
    CHECK(str_is(rows[1].name, "sh"));
    CHECK(!rows[1].has_mem);
    CHECK_EQ(procs_parse("", 0, &h, rows, 4), 0);
    const char *bad = "sort=bogus\n\nnot-a-pid\tx\n";
    CHECK_EQ(procs_parse(bad, strlen(bad), &h, rows, 4), 0);
    CHECK_EQ(h.sort, PK_CPU);
    buf_free(&b);
}

TEST(procs_live_scan) {
    pscanner_t *s = pscanner_new();
    pscanner_scan(s, mono_ns(), true, 10);
    usleep(50000);
    pscanner_scan(s, mono_ns(), true, 10);
    CHECK(pscanner_count(s) > 0);
    bool found = false;
    for (size_t i = 0; i < pscanner_count(s); i++) {
        const proc_t *p = &pscanner_list(s)[i];
        if (p->pid != getpid()) continue;
        found = true;
        CHECK(p->has_mem && p->mem > 0);
        CHECK(p->has_cpu);
    }
    CHECK(found);
    buf_t b = {0};
    pscanner_write(s, &b, PK_MEM, 5, true);
    phdr_t h;
    prow_t rows[8];
    size_t n = procs_parse((const char *)b.p, b.len, &h, rows, 8);
    CHECK(n > 0 && n <= 5);
    CHECK(rows[0].name.n > 0);
    if (n > 1) CHECK(rows[0].mem >= rows[1].mem);
#if IS_LINUX
    size_t held = pscanner_open_fds(s);
    CHECK(held > 0);
    pscanner_reset(s);
    CHECK_EQ(pscanner_open_fds(s), 0);
#endif
    buf_free(&b);
    pscanner_free(s);
}

TEST(sensors_payload_round_trip) {
    buf_t b = {0};
    buf_cstr(&b, "t=1800000000\nfuture=1\n\n");
    sensors_write_row(&b, "cpu", "k10temp Tctl", "C", true, 70.875, true, 95);
    sensors_write_row(&b, "fans", "nct6798 fan2\twith tab", "rpm", true, 1203, false, 0);
    sensors_write_row(&b, "voltage", "in0", "V", false, 0, false, 0);
    sensors_write_text(&b, "battery", "State", "charging");
    buf_cstr(&b, "gpu\tg0\tW\t-\nbad line\n");
    sentry_t rows[8];
    size_t n = sensors_parse((const char *)b.p, b.len, rows, 8);
    CHECK_EQ(n, 4);
    CHECK(str_is(rows[0].group, "cpu"));
    CHECK(str_is(rows[0].label, "k10temp Tctl"));
    CHECK(fabs(rows[0].value - 70.88) < 0.001);
    CHECK(rows[0].has_max && rows[0].max == 95);
    CHECK(str_is(rows[1].label, "nct6798 fan2 with tab"));
    CHECK(rows[1].value == 1203 && !rows[1].has_max);
    CHECK(str_is(rows[2].text, "charging") && !rows[2].has_value);
    CHECK(!rows[3].has_value);
    CHECK(sensor_group_rank("cpu", 3) < sensor_group_rank("fans", 4) && sensor_group_rank("bogus", 5) == SENSOR_GROUPS);
    buf_free(&b);
}

TEST(sensors_hwmon_names_groups) {
    skind_t k;
    uint32_t n;
    CHECK(sensors_hwmon_file("temp3_input", &k, &n) && k == SK_TEMP && n == 3);
    CHECK(sensors_hwmon_file("power1_average", &k, &n) && k == SK_POWER);
    CHECK(!sensors_hwmon_file("temp1_label", &k, &n));
    CHECK(!sensors_hwmon_file("fan1_average", &k, &n));
    CHECK(!sensors_hwmon_file("in_input", &k, &n));
    CHECK(!sensors_hwmon_file("uevent", &k, &n));
    CHECK_CSTR(sensors_chip_group("k10temp"), "cpu");
    CHECK_CSTR(sensors_chip_group("nct6798"), "board");
    CHECK_CSTR(sensors_chip_group("gigabyte_wmi"), "board");
    CHECK_CSTR(sensors_chip_group("nvme"), "drives");
    CHECK_CSTR(sensors_chip_group("amdgpu"), "gpu");
    CHECK_CSTR(sensors_chip_group("iwlwifi_1"), "other");
    CHECK(!sensors_plausible(SK_TEMP, 0) && sensors_plausible(SK_TEMP, 45) && !sensors_plausible(SK_TEMP, -273));
}

static void put(const char *root, const char *rel, const char *text) {
    char p[512];
    snprintf(p, sizeof p, "%s/%s", root, rel);
    char *slash = strrchr(p, '/');
    *slash = 0;
    VTMkdirP(@(p));
    *slash = '/';
    FILE *f = fopen(p, "w");
    fputs(text, f);
    fclose(f);
}

TEST(sensors_hwmon_tree) {
    NSString *rootS = VTTestTmpdir("hwmon");
    const char *root = rootS.fileSystemRepresentation;
    static const char *files[][2] = {
        {"hwmon0/name", "k10temp\n"},     {"hwmon0/temp1_input", "70875\n"},   {"hwmon0/temp1_label", "Tctl\n"},
        {"hwmon0/temp3_input", "75250\n"}, {"hwmon0/temp3_label", "Tccd1\n"},  {"hwmon2/name", "nct6798\n"},
        {"hwmon2/fan2_input", "1203\n"},   {"hwmon2/fan2_max", "2400\n"},      {"hwmon2/in0_input", "1218\n"},
        {"hwmon2/temp1_input", "41000\n"}, {"hwmon2/temp2_input", "-273000\n"}, {"hwmon2/temp7_input", "52000\n"},
        {"hwmon2/temp7_crit", "100000\n"}, {"hwmon10/name", "amdgpu\n"},        {"hwmon10/power1_input", "32000000\n"},
        {"hwmon10/power1_average", "31000000\n"}, {"hwmon10/in0_input", "949\n"}, {"hwmon10/in0_label", "vddnb\n"},
    };
    for (size_t i = 0; i < ARRAY_LEN(files); i++) put(root, files[i][0], files[i][1]);
    hwmon_t h;
    hwmon_init(&h);
    snprintf(h.root, sizeof h.root, "%s", root);
    hwmon_refresh_all(&h, mono_ns());
    buf_t b = {0};
    buf_cstr(&b, "\n");
    hwmon_write(&h, &b);
    sentry_t r[32];
    size_t n = sensors_parse((const char *)b.p, b.len, r, 32);
    CHECK_EQ(n, 8);
    if (n == 8) {
        CHECK(str_is(r[0].label, "k10temp Tctl") && str_is(r[0].group, "cpu"));
        CHECK(str_is(r[1].label, "k10temp Tccd1"));
        CHECK(str_is(r[2].label, "nct6798 temp1") && str_is(r[2].group, "board"));
        CHECK(str_is(r[3].label, "nct6798 temp7") && r[3].max == 100);
        CHECK(str_is(r[4].group, "fans") && r[4].max == 2400);
        CHECK(str_is(r[5].group, "voltage") && fabs(r[5].value - 1.218) < 1e-9);
        CHECK(str_is(r[6].label, "amdgpu vddnb") && str_is(r[6].group, "gpu"));
        CHECK(str_is(r[7].label, "amdgpu power1") && r[7].value == 32);
    }
    double bm = 0;
    CHECK(hwmon_board_max(&h, &bm) && bm == 52);
    hwmon_free(&h);
    buf_free(&b);
    VTTestRmtree(rootS);
}

TEST(sensors_battery_uevent) {
    const char *t = "POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\n"
                    "POWER_SUPPLY_CYCLE_COUNT=412\nPOWER_SUPPLY_VOLTAGE_NOW=11800000\nPOWER_SUPPLY_POWER_NOW=9500000\n"
                    "POWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\nPOWER_SUPPLY_ENERGY_FULL=48450000\n"
                    "POWER_SUPPLY_ENERGY_NOW=19000000\nPOWER_SUPPLY_CAPACITY=39\nPOWER_SUPPLY_TEMP=312\n";
    battery_t b;
    sensors_parse_uevent(t, strlen(t), &b);
    CHECK_CSTR(b.state, "discharging");
    CHECK(b.pct == 39 && b.cycles == 412);
    CHECK(fabs(b.health - 85) < 1e-9);
    CHECK(fabs(b.watts + 9.5) < 1e-9);
    CHECK(fabs(b.minutes - 120) < 1e-6);
    CHECK(fabs(b.temp - 31.2) < 1e-9);
    const char *t2 = "POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\n"
                     "POWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\n"
                     "POWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n";
    sensors_parse_uevent(t2, strlen(t2), &b);
    CHECK(fabs(b.watts - 18) < 1e-9);
    CHECK(fabs(b.health - 80) < 1e-9);
    CHECK(fabs(b.minutes - 60) < 1e-6);
    const char *t3 = "POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n";
    sensors_parse_uevent(t3, strlen(t3), &b);
    CHECK(!b.has_pct);
}

TEST(sensors_smc_groups) {
    const char *g, *w;
    CHECK(sensors_smc_group("Tp01", 4, &g, &w) && !strcmp(g, "cpu"));
    CHECK(sensors_smc_group("Te05", 4, &g, &w) && !strcmp(w, "E-core"));
    CHECK(sensors_smc_group("Tg0D", 4, &g, &w) && !strcmp(g, "gpu"));
    CHECK(sensors_smc_group("Ts0P", 4, &g, &w) && !strcmp(w, "Palm rest"));
    CHECK(sensors_smc_group("PSTR", 4, &g, &w) && !strcmp(w, "System total"));
    CHECK(sensors_smc_group("VD0R", 4, &g, &w) && !strcmp(g, "voltage"));
    CHECK(!sensors_smc_group("F0Ac", 4, &g, &w) && !sensors_smc_group("Tp0", 3, &g, &w));
}

TEST(series_units_rpm_batt) {
    CHECK_EQ(VTUnitOf(@"batt.w"), VTUnitWatts);
    CHECK_EQ(VTUnitOf(@"fan.0"), VTUnitRPM);
    CHECK_EQ(VTUnitOf(@"t.board"), VTUnitCelsius);
    CHECK_STR(VTUnitSuffix(VTUnitRPM), @"rpm");
}
