#include <cmath>
#include <map>

#include "config.hpp"
#include "energy.hpp"
#include "jobs.hpp"
#include "json.hpp"
#include "report.hpp"
#include "test.hpp"

using namespace vitals;

TEST(config_parse) {
    Config c;
    auto rc = c.apply(
        "# vitals config\n"
        "price_per_kwh = 0.55   # USD\n"
        "baseline_watts = 25\n"
        "style = \"btop\"\n"
        "mem_graphs = \"split\"\n"
        "[retention]\n"
        "raw = \"14d\"\n"
        "1m = 365\n"
        "[cache]\n"
        "ttl = \"10m\"\n"
        "[api]\n"
        "listen = [\"100.64.0.1:7777\", \"127.0.0.1:7778\"]\n"
        "[hosts]\n"
        "gpu-box = \"100.64.0.1:7777\"\n"
        "nas = \"nas.example:7777\"\n"
        "[plug]\n"
        "type = \"shelly\"\n"
        "url = \"http://192.0.2.10\"\n");
    CHECK(rc.has_value());
    CHECK(c.price_per_kwh == 0.55);
    CHECK_EQ(c.baseline_watts, 25.0);
    CHECK_EQ(c.mem_graphs, std::string("split"));
    CHECK_EQ(c.cache_ttl, 600);
    CHECK_EQ(c.tiers.raw.retention, 14 * 86400);
    CHECK_EQ(c.tiers.m1.retention, 365 * 86400);
    CHECK_EQ(c.listen.size(), 2u);
    CHECK_EQ(c.listen[1], std::string("127.0.0.1:7778"));
    CHECK_EQ(c.hosts.size(), 2u);
    CHECK_EQ(c.hosts[1].name, std::string("nas"));
    CHECK_EQ(c.plug.kind, std::string("shelly"));
}

TEST(config_rejects_and_clamps) {
    Config c;
    CHECK(!c.apply("no equals sign"));
    Config d;
    CHECK(!d.apply("interval = abc"));
    // Zig main "config numbers out of range saturate"
    Config e;
    CHECK(e.apply("interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n"
                  "[plug]\nchannel = -3\ninterval = inf\n")
              .has_value());
    CHECK_EQ(e.interval, 3600u);
    CHECK_EQ(e.fsync_seconds, 1u);
    CHECK_EQ(e.plug.channel, 0u);
    CHECK_EQ(e.plug.interval, UINT32_MAX);
    CHECK_EQ(e.tiers.m1.retention, int64_t{0});
    CHECK_EQ(e.tiers.raw.retention, int64_t{999999999} * 365 * 86400);
    CHECK(!e.apply("[retention]\nraw = 999999999999999999"));
    Config f;
    CHECK(f.apply("interval = 2.5\nfsync_seconds = 1e10").has_value());
    CHECK_EQ(f.interval, 2u);
    CHECK_EQ(f.fsync_seconds, UINT32_MAX);
}

TEST(report_pick_step) {
    CHECK_EQ(pick_step(1, 3600, 50000), 1u);
    CHECK_EQ(pick_step(1, 7 * 86400, 50000), 13u);
    CHECK_EQ(pick_step(1, 60 * 86400, 50000), 120u);
    CHECK_EQ(pick_step(2, 3 * 86400, 100000), 4u);
    CHECK_EQ(pick_step(0, INT64_MAX, 1), 365u * 86400);  // at most a year, no overflow
    CHECK_EQ(pick_step(1, INT64_MAX, 50000), 365u * 86400);
}

TEST(jobs_files_helpers) {
    CHECK_EQ(month_name(1796594400), std::string("2026-12"));
    CHECK_EQ(month_name(-5), std::string("1970-01"));
    CHECK_EQ(month_name(INT64_MIN), std::string("1970-01"));
    CHECK_EQ(month_name(INT64_MAX), std::string("9999-12"));
    CHECK_EQ(jobs_month_start(2026, 12), 1796083200);
    auto sl = jobs_leases_slice(R"({"x":1,"leases" : [{"id":"a]"},[1]],"y":[]})");
    CHECK(sl && *sl == R"([{"id":"a]"},[1]])");
    CHECK(!jobs_leases_slice(R"({"leases": 5})"));
    CHECK(!jobs_leases_slice(R"({"leases": [1, 2)"));
}

// Regression (flags config-missing and friends): the names Zig prints,
// "vitals: config: NotFound" / "Sys", not IsDir or a strerror text.
TEST(config_read_errors_use_zig_names) {
    const std::string missing = "/nonexistent/vitals/config.toml";
    auto a = Config::load(&missing);
    CHECK(!a);
    if (!a) CHECK(a.error().msg == "NotFound");
    const std::string dir = "/";
    auto b = Config::load(&dir);
    CHECK(!b);
    if (!b) CHECK(b.error().msg == "Sys");
}
