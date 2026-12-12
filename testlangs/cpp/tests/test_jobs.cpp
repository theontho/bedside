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

#include <csignal>
#include <filesystem>
#include <map>

#include "util.hpp"
#if !VITALS_WINDOWS
#include <sys/wait.h>
#include <unistd.h>
#endif

#include "jobs.hpp"
#include "test.hpp"

TEST(jobs_process_tree_reaped_children_counted_once) {
    using vitals::ProcEntry;
    using vitals::ProcUsage;
    std::map<int32_t, ProcUsage> u;
    auto read = [&](int32_t pid) -> std::optional<ProcUsage> {
        auto it = u.find(pid);
        return it == u.end() ? std::nullopt : std::optional<ProcUsage>(it->second);
    };
    auto sorted = [](std::vector<ProcEntry> p) {
        vitals::sort_proc_entries(p);
        return p;
    };
    vitals::ProcTree tr;
    // root 10 -> child 11 -> grandchild 12; 99 is unrelated
    auto p1 = sorted({{99, 1, 1}, {10, 1, 5}, {11, 10, 6}, {12, 11, 7}});
    u[99] = {.u = 1000};
    u[10] = {.u = 100, .mem = 1};
    u[11] = {.u = 200, .s = 20, .rd = 5, .mem = 2};
    u[12] = {.u = 300, .e = 7, .mem = 4, .has_e = true};
    CHECK(tr.sample(p1, 10, 5, read));
    CHECK_EQ(tr.u, uint64_t{600});
    CHECK_EQ(tr.mem, uint64_t{7});
    CHECK(tr.has_e);
    // 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
    auto p2 = sorted({{99, 1, 1}, {10, 1, 5}, {11, 10, 6}});
    u[11] = {.u = 210, .s = 20, .cu = 350, .rd = 9, .mem = 2};
    CHECK(tr.sample(p2, 10, 5, read));
    CHECK_EQ(tr.u, uint64_t{660});
    CHECK_EQ(tr.rd, uint64_t{9});
    CHECK_EQ(tr.e, uint64_t{7});
    // 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
    // lived and was reaped in between (child time +40)
    auto p3 = sorted({{10, 1, 5}, {14, 1, 9}});
    u[10] = {.u = 100, .cu = 210 + 350 + 40, .mem = 1};
    CHECK(tr.sample(p3, 10, 5, read));
    CHECK_EQ(tr.u, uint64_t{700});
    CHECK_EQ(tr.s, uint64_t{20});
    // a pid reused by another process: the root is gone
    CHECK(!tr.sample(std::vector<ProcEntry>{{10, 1, 50}}, 10, 5, read));
    CHECK(!tr.sample(std::vector<ProcEntry>{}, 10, 5, read));
}

#if !VITALS_LINUX && !VITALS_WINDOWS
namespace {
class NullCollector2 : public vitals::Collector {
public:
    vitals::Result<> sample(vitals::Sample&) override { return {}; }
    void info(std::string&) override {}
    void sensor_list(std::string&, const vitals::Sample&) override {}
};
}  // namespace

// The tracker against a real process tree: this test's own child.
TEST(jobs_tracker_macos_process_tree) {
    using namespace vitals;
    std::string root = std::format("{}/vitals-cpp-test-macjobs-{}", getenv_or("TMPDIR", "/tmp"), ::getpid());
    std::filesystem::remove_all(root);
    Config cfg;
    cfg.data_dir = root + "/data";
    cfg.agent_coord_dir = root + "/ac";
    (void)mkdirp(cfg.agent_coord_dir);
    pid_t child = ::fork();
    if (child == 0) {
        volatile uint64_t x = 0;
        for (;;) x = x + 1;
    }
    (void)write_atomic(cfg.agent_coord_dir, "state.json",
                       std::format(R"({{"leases": [{{"id": "L7", "agent": "bob", "label": "t", "pid": {}, "cores": 1, "granted": {}}}]}})",
                                   child, now_s()));
    NullCollector2 col;
    auto t = make_tracker(cfg, col);
    CHECK(t != nullptr);
    int64_t now = now_s();
    now -= mod_floor(now, 2);
    t->tick(now, col);
    sleep_ms(1100);
    t->tick(now + 2, col);
    std::string js;
    t->json(js, 0);
    CHECK(js.find("\"lease\":\"L7\"") != std::string::npos);
    CHECK(js.find(std::format("\"unit\":\"pid-{}\"", child)) != std::string::npos);
    CHECK(js.find("\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null") != std::string::npos);
    CHECK(js.find("\"now\":{\"cpu\":") != std::string::npos);
    ::kill(child, SIGKILL);
    ::waitpid(child, nullptr, 0);
    t.reset();
    std::filesystem::remove_all(root);
}
#endif
