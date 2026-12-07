// Job tracker (jobs_linux.cpp) against a fake cgroup tree and agent-coord
// state.json: discovery, sampling, live JSON, the finished-job summary and
// the job series read back from the .vjs blocks.
#include "util.hpp"

#if VITALS_LINUX
#include <fcntl.h>
#include <unistd.h>

#include <filesystem>

#include "jobs.hpp"
#include "test.hpp"

using namespace vitals;

namespace vitals {
std::string jobs_f32_fmt(float x, int prec);
}

namespace {

class NullCollector : public Collector {
public:
    Result<> sample(Sample&) override { return {}; }
    void info(std::string&) override {}
    void sensor_list(std::string&, const Sample&) override {}
};

// Rewrite in place (cgroup files keep their inode; the tracker holds them open).
void put(const std::string& path, std::string_view text) {
    (void)mkdirp(path.substr(0, path.rfind('/')));
    Fd fd = open_fd(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    CHECK(fd.valid());
    (void)write_all(fd.get(), text);
}

}  // namespace

TEST(jobs_f32_format) {
    CHECK_EQ(jobs_f32_fmt(0.1f, 2), std::string("0.10"));
    CHECK_EQ(jobs_f32_fmt(1.005f, 2), std::string("1.01"));  // f32 shortest digits "1.005", half up
    CHECK_EQ(jobs_f32_fmt(3.0f, 2), std::string("3.00"));
}

TEST(jobs_tracker_fake_cgroups) {
    std::string root = std::format("{}/vitals-cpp-test-jobs-{}", getenv_or("TMPDIR", "/tmp"), ::getpid());
    std::filesystem::remove_all(root);
    Config cfg;
    cfg.data_dir = root + "/data";
    cfg.agent_coord_dir = root + "/ac";
    cfg.cgroup_root = root + "/cg";
    put(cfg.agent_coord_dir + "/state.json",
        R"({"leases": [{"id": "L7", "agent": "w1", "label": "build \"x\"", "repo": "r", "cores": 2, "mem": 1073741824,)"
        R"( "granted": 1, "locks": ["gpu", "nas"]}], "queue": []})");
    const std::string cg = cfg.cgroup_root + "/app.slice/agent-coord-L7-42.scope";
    put(cg + "/cpu.stat", "usage_usec 1000000\nuser_usec 800000\nsystem_usec 200000\n");
    put(cg + "/memory.current", "104857600\n");
    put(cg + "/memory.peak", "209715200\n");
    put(cg + "/io.stat", "8:0 rbytes=1024 wbytes=2048\n");
    put(cg + "/cpu.pressure", "some avg10=0.00 avg60=0.00 avg300=0.00 total=1000\nfull total=0\n");
    // a second job whose cgroup cannot be read (cpu.stat is a directory): not alive
    const std::string cg2 = cfg.cgroup_root + "/app.slice/agent-coord-L8-43.scope";
    (void)mkdirp(cg2 + "/cpu.stat");
    NullCollector col;
    auto t = make_tracker(cfg, col);
    CHECK(t != nullptr);
    int64_t now = now_s();
    now -= mod_floor(now, 2);
    t->tick(now, col);
    std::string js;
    t->json(js, 0);
    CHECK(js.find("\"lease\":\"L7\"") != std::string::npos);
    CHECK(js.find("\"label\":\"build \\\"x\\\"\"") != std::string::npos);
    CHECK(js.find("\"locks\":\"gpu,nas\"") != std::string::npos);
    CHECK(js.find("\"mem_peak\":209715200") != std::string::npos);
    // CPU grows by 2 s of usage over the next tick (2 s later): about 1 core
    put(cg + "/cpu.stat", "usage_usec 3000000\nuser_usec 2500000\nsystem_usec 500000\n");
    sleep_ms(1100);
    t->tick(now + 2, col);
    js.clear();
    t->json(js, 0);
    CHECK(js.find("\"now\":{\"cpu\":") != std::string::npos);
    // the unreadable job's cgroup goes away: it ends 10 s after it was last seen
    std::filesystem::remove_all(cg2);
    t->tick(now + 4, col);
    t->tick(now + 16, col);
    js.clear();
    t->json(js, 1);
    CHECK(js.find("\"live\":[{\"v\":1,\"lease\":\"L7\"") != std::string::npos);
    CHECK(js.find("\"done\":[{\"v\":1,\"lease\":\"L8\",\"unit\":\"agent-coord-L8-43.scope\"") != std::string::npos);
    CHECK(js.find("\"end\":") != std::string::npos);
    auto res = t->series("L7");
    CHECK(res.has_value());
    auto* cpu = res->find("cpu");
    CHECK(cpu != nullptr);
    int64_t n = 0;
    if (cpu)
        for (const auto& a : cpu->aggs) n += a.n;
    CHECK(n >= 1);
    auto* mem = res->find("mem");
    int64_t mx = 0;
    if (mem)
        for (const auto& a : mem->aggs)
            if (a.n) mx = std::max(mx, a.max);
    CHECK_EQ(mx, int64_t{100});
    t.reset();
    std::filesystem::remove_all(root);
}
#endif
