// Per-job tracking for agent-coord leases (port of the tracker in jobs.zig).
//
// Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
// user manager (agent-coord-<lease>-<pid>.scope and the leases' run_unit/unit
// services), map them to lease id, label and requester from agent-coord's
// state.json (read-only), and sample cpu.stat, memory.current/peak, io.stat,
// pressure and NVML per-process VRAM/SM.
//
// macOS (no cgroups), every 2 s: read state.json when it changed, take one
// process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's process
// tree from its pid (jobs_tree.cpp), summing proc_pid_rusage: CPU time (own
// plus reaped children), phys_footprint, disk bytes and ri_energy_nj.
// Pressure and GPU fields are unavailable there (null in the JSON).
//
// Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
// jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files").
//
// As Zig main: unit names over 255 bytes are skipped and lease text is cut to
// 255 bytes on a UTF-8 boundary. Difference: Zig joins the lock list in a
// 96-byte buffer and drops the locks that do not fit; here the joined list is
// kept up to 255 bytes. Float -> int conversions saturate.
#include "jobs.hpp"

#if VITALS_WINDOWS

namespace vitals {

std::unique_ptr<Tracker> make_tracker(Config&, Collector&) { return nullptr; }

void tracker_bench(Config&, int) {
    eprint("vitals: job tracking is not supported on Windows\n");
}

}  // namespace vitals

#else

#include <fcntl.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include <algorithm>
#include <charconv>
#include <cstring>
#include <cmath>

#ifdef __linux__
#include "collect_linux.hpp"
#else
#include <libproc.h>
#include <mach/mach_time.h>
#include <sys/resource.h>
#include <sys/sysctl.h>

#include "nvml.hpp"
#endif
#include "json.hpp"
#include "parse.hpp"

namespace vitals {

namespace {

constexpr int64_t kInterval = kJobsInterval;
constexpr size_t kSlots = kJobsBlockSlots;
constexpr size_t kNS = kJobsNSeries;
[[maybe_unused]] constexpr int64_t kGpuEvery = 10;
constexpr size_t kMaxJobs = 64;
// Zig's Str holds NAME_MAX bytes: longer lease text is cut on a UTF-8 boundary
constexpr size_t kStrMax = 255;
constexpr size_t kSpark = 60;
enum S : size_t { kCpu, kCpuSys, kMem, kIoR, kIoW, kPsiCpu, kPsiMem, kPsiIo, kVram, kSm, kW };

// Per-phase thread CPU time for `vitals bench-jobs`.
std::array<uint64_t, 8> g_prof_ns{};
constexpr std::string_view kProfNames[8] = {"leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"};

uint64_t cpu_ns() {
    timespec ts{};
    ::clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
    return static_cast<uint64_t>(ts.tv_sec) * 1'000'000'000ULL + static_cast<uint64_t>(ts.tv_nsec);
}
void mark(size_t slot, uint64_t& t) {
    uint64_t n = cpu_ns();
    g_prof_ns[slot] += n - t;
    t = n;
}

uint64_t subs(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }
#ifndef __linux__
// (collect_linux.hpp has it on Linux)
constexpr int64_t u2i(uint64_t v) { return v > static_cast<uint64_t>(INT64_MAX) ? INT64_MAX : static_cast<int64_t>(v); }
#endif

struct Lease {
    std::string id, agent, label, repo, run_unit, unit, locks;
    double cores = 0, mem = 0, granted = 0;
    int64_t pid = 0;  // macOS: root of the job's process tree (0: none)
    bool gpu_lock = false;
};

struct Job {
    Lease lease;
    std::string unit;
    std::array<Fd, 8> fds;  // cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs
    int64_t start = 0, seen_start = 0, last_seen = 0;
    // previous counters
    std::optional<CpuStat> prev_cpu;
    std::optional<std::array<uint64_t, 2>> prev_io;
    std::array<std::optional<uint64_t>, 3> prev_psi;
    uint64_t prev_ns = 0;
    // last absolute readings (kept after the cgroup disappears)
    CpuStat cpu;
    std::array<uint64_t, 2> io{0, 0};
    std::array<uint64_t, 3> psi_us{0, 0, 0};
    std::array<std::optional<uint64_t>, 3> psi_base;
    std::optional<CpuStat> cpu_base;
    std::optional<std::array<uint64_t, 2>> io_base;
    uint64_t mem_peak = 0;
    double mem_sum = 0;
    uint64_t mem_n = 0;
    double cores_max = 0;
    std::array<uint32_t, 256> hist{};  // cores in 0.25 steps
    uint64_t vram_peak = 0;
    double sm_sum = 0;
    uint64_t sm_n = 0;
    double gpu_active_s = 0, e_cpu_j = 0, e_gpu_j = 0;
    // GPU readings of the current tick
    uint64_t vram_now = 0;
    double sm_now = 0;
    bool sm_seen = false;
    double cpu_delta_us = 0;
    // current block
    int64_t block_start = 0;
    JobBlock block{};
    bool block_used = false;
    // last values for the live view
    std::array<int64_t, kNS> last;
    std::array<float, kSpark> spark;  // cores, last 2 minutes
    size_t spark_head = 0;
    bool alive = true;
    // macOS: the lease's process tree
    std::unique_ptr<ProcTree> tree;
    int32_t tree_root = 0;
    uint64_t tree_start = 0;                   // the root's start time (µs), 0 until seen
    std::array<uint64_t, 2> life_base{0, 0};  // tree CPU (ns) from before the grant
    std::optional<uint64_t> prev_e;            // energy counter (nJ) at the previous tick (measured)

    Job() {
        last.fill(kMissing);
        spark.fill(std::nanf(""));
    }
    void clear_block(int64_t st) {
        block_start = st;
        for (auto& col : block) col.fill(kNone32);
        block_used = false;
    }
    void close_fds() {
        for (auto& fd : fds) fd.reset();
    }
};

std::optional<int64_t> mtime_ns(const std::string& path) {
    struct stat st {};
    if (::stat(path.c_str(), &st) != 0) return std::nullopt;
#ifdef __APPLE__
    return static_cast<int64_t>(st.st_mtimespec.tv_sec) * 1'000'000'000LL + st.st_mtimespec.tv_nsec;
#else
    return static_cast<int64_t>(st.st_mtim.tv_sec) * 1'000'000'000LL + st.st_mtim.tv_nsec;
#endif
}

Result<> append_file(const std::string& path, std::string_view data) {
    Fd fd = open_fd(path, O_WRONLY | O_CREAT | O_APPEND, 0600);
    if (!fd) return fail_errno(path);
    auto r = write_all(fd.get(), data);
    fsync_full(fd.get());
    return r;
}

void kv_i(std::string& b, std::string_view key, int64_t v) { b += std::format(",\"{}\":{}", key, v); }
void kv_u(std::string& b, std::string_view key, uint64_t v) { b += std::format(",\"{}\":{}", key, v); }
void kv_f(std::string& b, std::string_view key, int prec, double v) {
    b += std::format(",\"{}\":", key);
    zfmt_to(b, v, prec);
}
void jstr(std::string& b, std::string_view s) {
    b.push_back('"');
    json_escape(b, s);
    b.push_back('"');
}

double cores_p95(const Job& j) {
    uint64_t n = 0;
    for (auto x : j.hist) n += x;
    if (n == 0) return 0;
    uint64_t target = (n * 95 + 99) / 100, acc = 0;
    for (size_t i = 0; i < j.hist.size(); i++) {
        acc += j.hist[i];
        if (acc >= target) return static_cast<double>(i) / 4;
    }
    return j.cores_max;
}

void common_json(std::string& b, const Job& j, int64_t now) {
    b += "{\"v\":1,\"lease\":";
    jstr(b, j.lease.id);
    b += ",\"unit\":";
    jstr(b, j.unit);
    b += ",\"label\":";
    jstr(b, j.lease.label);
    b += ",\"as\":";
    jstr(b, j.lease.agent);
    b += ",\"repo\":";
    jstr(b, j.lease.repo);
    b += ",\"locks\":";
    jstr(b, j.lease.locks);
    kv_i(b, "start", j.start);
    kv_i(b, "wall", sat_sub(now, j.start));
    kv_f(b, "res_cores", 2, j.lease.cores);
    kv_f(b, "res_mem", 0, j.lease.mem);
    const CpuStat& base = j.cpu_base ? *j.cpu_base : j.cpu;
    double user_s = static_cast<double>(subs(j.cpu.user_us, base.user_us)) / 1e6;
    double sys_s = static_cast<double>(subs(j.cpu.system_us, base.system_us)) / 1e6;
    // CPU time since the cgroup was created when we saw it from the start
    double total_user = static_cast<double>(j.cpu.user_us) / 1e6, total_sys = static_cast<double>(j.cpu.system_us) / 1e6;
    kv_f(b, "cpu_user_s", 1, total_user);
    kv_f(b, "cpu_sys_s", 1, total_sys);
    kv_f(b, "cpu_seen_s", 1, user_s + sys_s);
    double wall = static_cast<double>(std::max<int64_t>(sat_sub(now, j.start), 1));
    // without a grant time the cgroup may predate what we saw: use observed CPU only
    double seen = static_cast<double>(std::max<int64_t>(sat_sub(now, j.seen_start), 1));
    double avg = j.lease.granted > 0 ? (total_user + total_sys) / wall : (user_s + sys_s) / seen;
    kv_f(b, "cores_avg", 2, avg);
    kv_f(b, "cores_p95", 2, cores_p95(j));
    kv_f(b, "cores_max", 2, j.cores_max);
    kv_u(b, "mem_peak", j.mem_peak);
    kv_f(b, "mem_avg", 0, j.mem_n > 0 ? j.mem_sum / static_cast<double>(j.mem_n) : 0);
    kv_u(b, "io_r", j.io[0]);
    kv_u(b, "io_w", j.io[1]);
    if (j.tree) {
        // macOS process trees: no pressure, no per-process GPU
        b += ",\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null";
    } else {
        kv_f(b, "psi_cpu_s", 1, static_cast<double>(j.psi_us[0]) / 1e6);
        kv_f(b, "psi_mem_s", 1, static_cast<double>(j.psi_us[1]) / 1e6);
        kv_f(b, "psi_io_s", 1, static_cast<double>(j.psi_us[2]) / 1e6);
        kv_u(b, "vram_peak", j.vram_peak);
        kv_f(b, "sm_avg", 1, j.sm_n > 0 ? j.sm_sum / static_cast<double>(j.sm_n) : 0);
        kv_f(b, "gpu_active_s", 0, j.gpu_active_s);
    }
    kv_f(b, "e_cpu_wh", 3, j.e_cpu_j / 3600);
    kv_f(b, "e_gpu_wh", 3, j.e_gpu_j / 3600);
    kv_f(b, "e_wh", 3, (j.e_cpu_j + j.e_gpu_j) / 3600);
}

}  // namespace

// Zig formats an f32 with "{d:.2}" from its shortest f32 digits.
std::string jobs_f32_fmt(float x, int prec) {
    char s[64];
    auto r = std::to_chars(s, s + sizeof s - 1, x);
    *r.ptr = 0;
    return zfmt(std::strtod(s, nullptr), prec);
}

namespace {

void live_json(std::string& b, const Job& j, int64_t now) {
    common_json(b, j, now);
    b += ",\"now\":{";
    bool first = true;
    for (size_t s = 0; s < kNS; s++) {
        if (j.last[s] == kMissing) continue;
        if (!first) b.push_back(',');
        first = false;
        jstr(b, kJobsSeriesNames[s]);
        b.push_back(':');
        zfmt_to(b, static_cast<double>(j.last[s]) / static_cast<double>(kJobsSeriesScales[s]));
    }
    b += "},\"spark\":[";
    for (size_t i = 0; i < kSpark; i++) {
        if (i > 0) b.push_back(',');
        float x = j.spark[(j.spark_head + i) % kSpark];
        b += std::isnan(x) ? std::string("null") : jobs_f32_fmt(x, 2);
    }
    b += "]}";
}

class JobTracker final : public Tracker {
public:
    JobTracker(Config& cfg, std::string dir) : cfg_(cfg), jobs_dir_(std::move(dir)) {}
    ~JobTracker() override {
        persist();
        for (auto& j : jobs_) flush_block(*j);
    }
    JobTracker(const JobTracker&) = delete;
    JobTracker& operator=(const JobTracker&) = delete;

    void tick(int64_t now, Collector& col) override;
    void json(std::string& out, int64_t since) override;
    std::optional<QueryResult> series(std::string_view key) override;
    [[nodiscard]] size_t njobs() const { return jobs_.size(); }

private:
    void refresh_leases(bool force);
#ifdef __linux__
    const Lease* find_lease(std::string_view id) const;
    const Lease* find_lease_by_unit(std::string_view unit) const;
    Job* find_job(std::string_view unit);
    void discover(int64_t now);
    void add_job(const Lease& lease, const std::string& unit, const std::string& cdir, int64_t now);
    static void open_fds(Job& j, const std::string& cdir);
    void sample_job(Job& j, uint64_t now_ns);
    void sample_gpu(Nvml* nv, int64_t now);
    std::optional<size_t> job_of_pid(unsigned pid);
#else
    void tick_trees(int64_t now, uint64_t& pt);
    bool load_table();
    std::optional<ProcUsage> read_usage(int32_t pid);
    void sample_tree(Job& j, int64_t now, uint64_t now_ns);
    Job* job_of_lease(std::string_view id);
#endif
    void end_tick(int64_t now, uint64_t& pt);
    void record_cpu(Job& j, int64_t now, double dt, const CpuStat& cs);
    void record_mem(Job& j, int64_t now, uint64_t cur);
    void record_io(Job& j, int64_t now, double dt, const std::array<uint64_t, 2>& io);
    void record(Job& j, int64_t now, size_t s, int64_t v);
    void flush_block(Job& j);
    void finish(Job& j, int64_t now);
    void persist();
    void restore(Job& j);
    void retention(int64_t now);

    Config& cfg_;
    std::string jobs_dir_;
    std::vector<std::unique_ptr<Job>> jobs_;
    std::vector<Lease> leases_;
    std::optional<int64_t> state_mtime_;
    uint64_t state_checked_ns_ = 0;
#ifdef __linux__
    // accumulated machine energy since the last job tick
    double acc_busy_us_ = 0, acc_pkg_j_ = 0;
    bool acc_pkg_known_ = false;
    std::array<double, kNvmlMaxDevs> acc_gpu_j_{};
    int64_t last_gpu_query_ = 0;
#endif
    int64_t last_persist_ = 0, last_retention_ = 0;
    Scratch scratch_;
#ifdef __linux__
    std::vector<NvmlProcessInfo> procs_buf_ = std::vector<NvmlProcessInfo>(256);
    std::vector<NvmlProcessUtil> putil_buf_ = std::vector<NvmlProcessUtil>(256);
#else
    // the process table snapshot (sorted by ppid) and the rusage reader
    std::vector<unsigned char> raw_;
    std::vector<ProcEntry> procs_;
    uint64_t tb_num_ = 1, tb_den_ = 1;
    bool v6_ok_ = false;

public:
    JobTracker(Config& cfg, std::string dir, bool) : JobTracker(cfg, std::move(dir)) {
        mach_timebase_info_data_t tb{};
        if (::mach_timebase_info(&tb) == 0 && tb.denom > 0) {
            tb_num_ = tb.numer;
            tb_den_ = tb.denom;
        }
    }
#endif
};

// ------------------------------------------------------------ agent-coord state

// Re-read the leases from state.json if it changed (rate-limited).
void JobTracker::refresh_leases(bool force) {
    uint64_t now = mono_ns();
    if (!force && now - state_checked_ns_ < 60ULL * 1'000'000'000ULL) return;
    state_checked_ns_ = now;
    const std::string path = cfg_.agent_coord_dir + "/state.json";
    auto mt = mtime_ns(path);
    if (!mt || (state_mtime_ && *mt == *state_mtime_)) return;
    auto data = read_file(path, size_t{64} << 20);
    if (!data) return;
    auto slice = jobs_leases_slice(*data);
    if (!slice) return;
    auto parsed = Json::parse(*slice);
    if (!parsed || parsed->type != Json::Type::Arr) return;
    leases_.clear();
    for (const auto& o : parsed->items) {
        if (o.type != Json::Type::Obj) continue;
        Lease l;
        auto str = [&](std::string_view k) {
            const Json* v = o.get(k);
            return std::string(utf8_prefix(v ? v->as_str() : std::string_view{}, kStrMax));
        };
        auto num = [&](std::string_view k) {
            const Json* v = o.get(k);
            return v ? v->as_num() : 0.0;
        };
        l.id = str("id");
        l.agent = str("agent");
        l.label = str("label");
        l.repo = str("repo");
        l.run_unit = str("run_unit");
        l.unit = str("unit");
        l.cores = num("cores");
        l.mem = num("mem");
        l.granted = num("granted");
        double pid = num("pid");
        l.pid = pid >= 1 && pid <= INT32_MAX ? static_cast<int64_t>(pid) : 0;
        if (const Json* lk = o.get("locks"); lk && lk->type == Json::Type::Arr) {
            for (const auto& item : lk->items) {
                if (item.type != Json::Type::Str) continue;
                if (item.str == "gpu") l.gpu_lock = true;
                if (!l.locks.empty()) l.locks.push_back(',');
                l.locks += item.str;
            }
            l.locks.resize(utf8_prefix(l.locks, kStrMax).size());
        }
        if (!l.id.empty()) leases_.push_back(std::move(l));
    }
    state_mtime_ = mt;
}

#ifdef __linux__
const Lease* JobTracker::find_lease(std::string_view id) const {
    for (const auto& l : leases_)
        if (l.id == id) return &l;
    return nullptr;
}

const Lease* JobTracker::find_lease_by_unit(std::string_view unit) const {
    for (const auto& l : leases_)
        if ((!l.run_unit.empty() && l.run_unit == unit) || (!l.unit.empty() && l.unit == unit)) return &l;
    return nullptr;
}

// ------------------------------------------------------------ discovery

Job* JobTracker::find_job(std::string_view unit) {
    for (auto& j : jobs_)
        if (j->unit == unit) return j.get();
    return nullptr;
}

void JobTracker::discover(int64_t now) {
    auto slices = list_dir(cfg_.cgroup_root);
    if (!slices) return;
    for (const auto& slice : *slices) {
        if (!slice.ends_with(".slice")) continue;
        const std::string sdir = cfg_.cgroup_root + "/" + slice;
        auto units = list_dir(sdir);
        if (!units) continue;
        for (const auto& unit : *units) {
            bool is_scope = unit.starts_with("agent-coord-L") && unit.ends_with(".scope");
            bool is_service = unit.ends_with(".service") && unit != "agent-coord.service";
            if (!is_scope && !is_service) continue;
            // as Zig: unit names live in NAME_MAX buffers; longer ones are skipped
            if (unit.size() > kStrMax) continue;
            if (Job* j = find_job(unit)) {
                j->last_seen = now;
                continue;
            }
            Lease lease;
            if (is_scope) {
                std::string_view rest = std::string_view(unit).substr(std::string_view("agent-coord-").size());
                std::string id(rest.substr(0, rest.find('-')));
                const Lease* l = find_lease(id);
                if (!l) {
                    refresh_leases(true);
                    l = find_lease(id);
                }
                if (l) lease = *l;
                else lease.id = id;
            } else {
                const Lease* l = find_lease_by_unit(unit);
                if (!l) continue;
                lease = *l;
            }
            if (jobs_.size() >= kMaxJobs) return;
            add_job(lease, unit, sdir + "/" + unit, now);
        }
    }
}

void JobTracker::open_fds(Job& j, const std::string& cdir) {
    static constexpr std::string_view files[8] = {"cpu.stat",     "memory.current",  "memory.peak", "io.stat",
                                                  "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"};
    for (size_t i = 0; i < 8; i++) j.fds[i] = open_fd(cdir + "/" + std::string(files[i]), O_RDONLY);
}

void JobTracker::add_job(const Lease& lease, const std::string& unit, const std::string& cdir, int64_t now) {
    // a restarted managed unit keeps its lease: reuse the finished entry
    for (auto& j : jobs_) {
        if (!lease.id.empty() && j->lease.id == lease.id) {
            j->close_fds();
            j->unit = unit;
            j->alive = true;
            j->prev_cpu.reset();
            j->prev_io.reset();
            j->prev_psi = {};
            j->cpu_base.reset();
            j->io_base.reset();
            j->psi_base = {};
            open_fds(*j, cdir);
            return;
        }
    }
    auto j = std::make_unique<Job>();
    j->lease = lease;
    // granted comes from another program's file: only a sane time is used
    double g = lease.granted;
    j->start = g > 0 && g < 4e18 && sane_time(static_cast<int64_t>(g)) ? static_cast<int64_t>(g) : now;
    j->seen_start = now;
    j->last_seen = now;
    j->unit = unit;
    j->clear_block(now - mod_floor(now, kInterval));
    open_fds(*j, cdir);
    jobs_.push_back(std::move(j));
    restore(*jobs_.back());
}

// ------------------------------------------------------------ sampling

#endif

#ifdef __linux__
void JobTracker::tick(int64_t now, Collector& col) {
    auto* lc = dynamic_cast<LinuxCollector*>(&col);
    if (lc) {
        const CollectorShared& sh = lc->shared();
        acc_busy_us_ += sh.busy_us;
        if (sh.pkg_w) {
            acc_pkg_j_ += *sh.pkg_w * sh.dt_s;
            acc_pkg_known_ = true;
        }
        for (size_t i = 0; i < kNvmlMaxDevs; i++)
            if (sh.gpu_w[i]) acc_gpu_j_[i] += *sh.gpu_w[i] * sh.dt_s;
    }
    if (mod_floor(now, kInterval) != 0) return;
    uint64_t pt = cpu_ns();
    refresh_leases(false);
    mark(0, pt);
    discover(now);
    mark(1, pt);
    uint64_t now_ns = mono_ns();
    // per-job cgroup counters
    double total_job_cpu = 0;
    for (auto& j : jobs_) {
        if (!j->alive) continue;
        sample_job(*j, now_ns);
        total_job_cpu += j->cpu_delta_us;
    }
    mark(2, pt);
    sample_gpu(lc ? lc->nvml() : nullptr, now);
    mark(3, pt);
    // energy apportioning
    double busy = std::max(acc_busy_us_, total_job_cpu);
    double sm_total = 0;
    size_t lock_holders = 0;
    for (const auto& j : jobs_) {
        if (!j->alive) continue;
        if (j->sm_seen) sm_total += j->sm_now;
        if (j->lease.gpu_lock) lock_holders++;
    }
    double gpu_j = 0;
    for (double x : acc_gpu_j_) gpu_j += x;
    for (auto& jp : jobs_) {
        Job& j = *jp;
        if (!j.alive) continue;
        double ej = 0, eg = 0;
        if (acc_pkg_known_ && busy > 0) ej = acc_pkg_j_ * (j.cpu_delta_us / busy);
        if (sm_total > 0) eg = gpu_j * (j.sm_now / sm_total);
        else if (lock_holders > 0 && j.lease.gpu_lock) eg = gpu_j / static_cast<double>(lock_holders);
        j.e_cpu_j += ej;
        j.e_gpu_j += eg;
        double w = (ej + eg) / static_cast<double>(kInterval);
        record(j, now, kW, f2i(w * 10));
        if (j.vram_now > 0 || j.sm_seen) {
            record(j, now, kVram, u2i(j.vram_now >> 20));
            record(j, now, kSm, f2i(j.sm_now));
        }
    }
    acc_busy_us_ = 0;
    acc_pkg_j_ = 0;
    acc_pkg_known_ = false;
    acc_gpu_j_.fill(0);
    end_tick(now, pt);
}
#endif

// Drop finished jobs (summary line), persist and apply retention.
void JobTracker::end_tick(int64_t now, uint64_t& pt) {
    // finished jobs: cgroup (or process tree) gone (swap-remove, as Zig, so the
    // order matches)
    size_t i = 0;
    while (i < jobs_.size()) {
        Job& j = *jobs_[i];
        if (!j.alive && now - j.last_seen > 10) {
            finish(j, now);
            if (i + 1 != jobs_.size()) jobs_[i] = std::move(jobs_.back());
            jobs_.pop_back();
        } else {
            i++;
        }
    }
    mark(5, pt);
    if (now - last_persist_ >= 60) {
        persist();
        last_persist_ = now;
    }
    if (now - last_retention_ >= 86400) {
        retention(now);
        last_retention_ = now;
    }
    mark(4, pt);
}

#ifdef __linux__
void JobTracker::sample_job(Job& j, uint64_t now_ns) {
    char buf[4096];
    auto read_fd = [&](const Fd& fd) -> std::optional<std::string_view> {
        if (!fd) return std::nullopt;
        size_t n = 0;
        while (n < sizeof buf) {
            ssize_t r = ::pread(fd.get(), buf + n, sizeof buf - n, static_cast<off_t>(n));
            if (r < 0) {
                if (errno == EINTR) continue;
                return std::nullopt;
            }
            if (r == 0) break;
            n += static_cast<size_t>(r);
        }
        return std::string_view(buf, n);
    };
    double dt = j.prev_ns > 0 ? static_cast<double>(now_ns - j.prev_ns) / 1e9 : 0;
    j.cpu_delta_us = 0;
    int64_t now = now_s();
    auto cpu_text = read_fd(j.fds[0]);
    if (!cpu_text) {
        j.alive = false;
        return;
    }
    j.last_seen = now;
    record_cpu(j, now, dt, parse_cpu_stat(*cpu_text));
    if (auto m = read_fd(j.fds[1]))
        if (auto cur = parse_u64(trim(*m, " \n"))) record_mem(j, now, *cur);
    if (auto m = read_fd(j.fds[2]))
        if (auto pk = parse_u64(trim(*m, " \n"))) j.mem_peak = std::max(j.mem_peak, *pk);
    if (auto m = read_fd(j.fds[3])) record_io(j, now, dt, parse_io_stat(*m));
    for (size_t k = 0; k < 3; k++) {
        auto text = read_fd(j.fds[4 + k]);
        if (!text) continue;
        auto v = parse_pressure(*text).some_us;
        if (!v) continue;
        if (!j.psi_base[k]) j.psi_base[k] = *v;
        if (j.prev_psi[k] && dt > 0)
            record(j, now, kPsiCpu + k, f2i(std::min(100.0, static_cast<double>(subs(*v, *j.prev_psi[k])) / (dt * 1e4))));
        j.prev_psi[k] = *v;
        j.psi_us[k] = *v;
    }
    j.prev_ns = now_ns;
}
#endif

// Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline.
void JobTracker::record_cpu(Job& j, int64_t now, double dt, const CpuStat& cs) {
    if (!j.cpu_base) j.cpu_base = cs;
    if (j.prev_cpu && dt > 0) {
        double d = static_cast<double>(subs(cs.usage_us, j.prev_cpu->usage_us));
        j.cpu_delta_us = d;
        double cores = d / 1e6 / dt;
        record(j, now, kCpu, f2i(cores * 100));
        record(j, now, kCpuSys, f2i(static_cast<double>(subs(cs.system_us, j.prev_cpu->system_us)) / 1e6 / dt * 100));
        j.cores_max = std::max(j.cores_max, cores);
        double bk = std::min(255.0, std::round(cores * 4));
        j.hist[bk > 0 ? static_cast<size_t>(bk) : 0]++;
        j.spark[j.spark_head] = static_cast<float>(cores);
        j.spark_head = (j.spark_head + 1) % kSpark;
    }
    j.prev_cpu = cs;
    j.cpu = cs;
}

// Memory in use now (bytes): the mem series, average and peak.
void JobTracker::record_mem(Job& j, int64_t now, uint64_t cur) {
    record(j, now, kMem, u2i(cur >> 20));
    j.mem_sum += static_cast<double>(cur);
    j.mem_n++;
    j.mem_peak = std::max(j.mem_peak, cur);
}

// Cumulative disk bytes read and written: the io.r and io.w series.
void JobTracker::record_io(Job& j, int64_t now, double dt, const std::array<uint64_t, 2>& io) {
    if (!j.io_base) j.io_base = io;
    if (j.prev_io && dt > 0) {
        record(j, now, kIoR, f2i(sig(static_cast<double>(subs(io[0], (*j.prev_io)[0])) / 1024 / dt, 2)));
        record(j, now, kIoW, f2i(sig(static_cast<double>(subs(io[1], (*j.prev_io)[1])) / 1024 / dt, 2)));
    }
    j.prev_io = io;
    j.io = io;
}

#ifdef __linux__
// Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup. NVML
// per-process queries cost ~1.5 ms each, so they run every 10 s and the
// values are held in between (also skipped when no job is running).
void JobTracker::sample_gpu(Nvml* nv, int64_t now) {
    if (!nv) return;
    bool any = false;
    for (const auto& j : jobs_) any = any || j->alive;
    if (any && now - last_gpu_query_ >= kGpuEvery) {
        last_gpu_query_ = now;
        for (auto& j : jobs_) {
            j->vram_now = 0;
            j->sm_now = 0;
            j->sm_seen = false;
        }
        for (size_t d = 0; d < nv->count(); d++) {
            uint64_t pt = cpu_ns();
            size_t np = nv->processes(d, procs_buf_);
            mark(6, pt);
            for (size_t k = 0; k < np; k++) {
                auto ji = job_of_pid(procs_buf_[k].pid);
                if (!ji) continue;
                if (procs_buf_[k].used_gpu_memory < (1ULL << 50)) jobs_[*ji]->vram_now += procs_buf_[k].used_gpu_memory;
            }
            mark(6, pt);
            size_t nu = nv->process_util(d, putil_buf_);
            mark(7, pt);
            // several samples per pid are possible: average them per pid
            const auto& ps = putil_buf_;
            for (size_t k = 0; k < nu; k++) {
                bool dup = false;
                for (size_t e = 0; e < k; e++) dup = dup || ps[e].pid == ps[k].pid;
                if (dup) continue;
                double sum = 0, cnt = 0;
                for (size_t e = k; e < nu; e++)
                    if (ps[e].pid == ps[k].pid) {
                        sum += ps[e].sm_util;
                        cnt += 1;
                    }
                auto ji = job_of_pid(ps[k].pid);
                if (!ji) continue;
                jobs_[*ji]->sm_now += sum / cnt;
                jobs_[*ji]->sm_seen = true;
            }
        }
        for (auto& j : jobs_) j->sm_now = std::min(j->sm_now, 100.0);
    }
    for (auto& j : jobs_) {
        if (!j->alive) continue;
        j->vram_peak = std::max(j->vram_peak, j->vram_now);
        if (j->sm_seen) {
            j->sm_sum += j->sm_now;
            j->sm_n++;
            if (j->sm_now > 0) j->gpu_active_s += kInterval;
        }
    }
}

std::optional<size_t> JobTracker::job_of_pid(unsigned pid) {
    auto text = read_small(std::format("/proc/{}/cgroup", pid), 4096);
    if (!text) return std::nullopt;
    auto cg = cgroup_v2_path(*text);
    if (!cg) return std::nullopt;
    for (size_t i = 0; i < jobs_.size(); i++)
        if (jobs_[i]->alive && cg->find(jobs_[i]->unit) != std::string_view::npos) return i;
    return std::nullopt;
}

#endif

#ifndef __linux__
// ------------------------------------------------------------ macOS trees

// The process table: one KERN_PROC_ALL snapshot, sorted by ppid. struct
// kinfo_proc (LP64, arm64 and x86_64) is 648 bytes; kp_proc.p_starttime
// (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560.
bool JobTracker::load_table() {
    constexpr size_t kKp = 648;
    procs_.clear();
    int mib[3] = {CTL_KERN, KERN_PROC, KERN_PROC_ALL};
    for (int tries = 0; tries < 4; tries++) {
        size_t need = 0;
        if (raw_.size() < 64 * kKp) {
            if (::sysctl(mib, 3, nullptr, &need, nullptr, 0) != 0) return false;
            raw_.resize(need + need / 4 + 16 * kKp);
        }
        size_t len = raw_.size();
        if (::sysctl(mib, 3, raw_.data(), &len, nullptr, 0) != 0) {
            // ENOMEM: the table grew past the buffer
            need = 0;
            if (::sysctl(mib, 3, nullptr, &need, nullptr, 0) != 0) return false;
            raw_.resize(std::max(need + need / 4, raw_.size() * 2));
            continue;
        }
        size_t n = len / kKp;
        procs_.reserve(n);
        for (size_t i = 0; i < n; i++) {
            const unsigned char* r = raw_.data() + i * kKp;
            int64_t sec = 0;
            int32_t usec = 0, pid = 0, ppid = 0;
            std::memcpy(&sec, r, 8);
            std::memcpy(&usec, r + 8, 4);
            std::memcpy(&pid, r + 40, 4);
            std::memcpy(&ppid, r + 560, 4);
            procs_.push_back({.pid = pid,
                              .ppid = ppid,
                              .start_us = static_cast<uint64_t>(std::max<int64_t>(sec, 0)) * 1'000'000u +
                                          static_cast<uint64_t>(std::max<int32_t>(usec, 0))});
        }
        sort_proc_entries(procs_);
        return true;
    }
    return false;
}

// proc_pid_rusage: v6 for energy, v4 before macOS 14. The buffer is sized
// past every SDK's v6.
std::optional<ProcUsage> JobTracker::read_usage(int32_t pid) {
    std::array<uint64_t, 2 + 80> ri{};
    bool v6 = true;
    if (::proc_pid_rusage(pid, 6, reinterpret_cast<rusage_info_t*>(ri.data())) != 0) {
        v6 = false;
        if (v6_ok_ || ::proc_pid_rusage(pid, 4, reinterpret_cast<rusage_info_t*>(ri.data())) != 0) return std::nullopt;
    }
    if (v6) v6_ok_ = true;
    const uint64_t* f = ri.data() + 2;  // after the 16-byte UUID
    auto ns = [&](uint64_t x) { return (x > UINT64_MAX / tb_num_ ? UINT64_MAX : x * tb_num_) / tb_den_; };
    return ProcUsage{.u = ns(f[0]), .s = ns(f[1]), .cu = ns(f[10]), .cs = ns(f[11]), .rd = f[16], .wr = f[17],
                     .e = v6 ? f[40] : 0, .mem = f[7], .has_e = v6};
}

Job* JobTracker::job_of_lease(std::string_view id) {
    for (auto& j : jobs_)
        if (j->lease.id == id) return j.get();
    return nullptr;
}

std::string tree_unit(const Lease& l) {
    if (!l.run_unit.empty()) return l.run_unit;
    if (!l.unit.empty()) return l.unit;
    return std::format("pid-{}", l.pid);
}

void JobTracker::sample_tree(Job& j, int64_t now, uint64_t now_ns) {
    ProcTree& tr = *j.tree;
    if (j.tree_start == 0) {
        for (const auto& p : procs_)
            if (p.pid == j.tree_root) j.tree_start = p.start_us;
        if (j.tree_start == 0) {
            j.alive = false;
            return;
        }
    }
    if (!tr.sample(procs_, j.tree_root, j.tree_start, [&](int32_t pid) { return read_usage(pid); })) {
        j.alive = false;
        return;
    }
    j.last_seen = now;
    double dt = j.prev_ns > 0 ? static_cast<double>(now_ns - j.prev_ns) / 1e9 : 0;
    j.cpu_delta_us = 0;
    // a root older than the grant (hold --pid of a shell): its earlier CPU time
    // is not the job's
    if (!j.cpu_base) {
        double root_s = static_cast<double>(j.tree_start) / 1e6;
        if (j.lease.granted > 0 && root_s < j.lease.granted - 2) j.life_base = {tr.u, tr.s};
    }
    CpuStat cs;
    cs.user_us = subs(tr.u, j.life_base[0]) / 1000;
    cs.system_us = subs(tr.s, j.life_base[1]) / 1000;
    cs.usage_us = cs.user_us + cs.system_us;
    record_cpu(j, now, dt, cs);
    record_mem(j, now, tr.mem);
    record_io(j, now, dt, {tr.rd, tr.wr});
    if (tr.has_e) {
        if (j.prev_e && dt > 0) {
            double ej = static_cast<double>(subs(tr.e, *j.prev_e)) / 1e9;
            j.e_cpu_j += ej;
            record(j, now, kW, f2i(ej / dt * 10));
        }
        j.prev_e = tr.e;
    }
    j.prev_ns = now_ns;
}

// Leases with a pid become jobs; each job's process tree is walked in one
// process table snapshot.
void JobTracker::tick_trees(int64_t now, uint64_t& pt) {
    refresh_leases(true);
    mark(0, pt);
    for (auto& j : jobs_) j->alive = false;
    bool want_new = false;
    for (const auto& l : leases_) {
        if (l.pid <= 0) continue;
        Job* j = job_of_lease(l.id);
        if (!j) {
            want_new = true;
            continue;
        }
        if (j->tree_root != l.pid) {
            // the lease's pid changed (a restarted unit or pidfile): follow the
            // new tree; the job's totals keep counting
            j->tree_root = static_cast<int32_t>(l.pid);
            j->tree_start = 0;
            j->tree->clear();
            j->unit = std::string(utf8_prefix(tree_unit(l), kStrMax));
        }
        j->alive = true;
    }
    bool any = want_new;
    for (const auto& j : jobs_) any = any || j->alive;
    if (!any || !load_table()) return;
    mark(1, pt);
    // a lease becomes a job once its process is seen (a lease whose process
    // has ended is not tracked again)
    if (want_new)
        for (const auto& l : leases_) {
            if (l.pid <= 0 || job_of_lease(l.id)) continue;
            if (jobs_.size() >= kMaxJobs) break;
            if (std::none_of(procs_.begin(), procs_.end(), [&](const ProcEntry& p) { return p.pid == l.pid; })) continue;
            auto j = std::make_unique<Job>();
            j->lease = l;
            double g = l.granted;
            j->start = g > 0 && g < 4e18 && sane_time(static_cast<int64_t>(g)) ? static_cast<int64_t>(g) : now;
            j->seen_start = now;
            j->last_seen = now;
            j->unit = tree_unit(l);
            j->tree = std::make_unique<ProcTree>();
            j->tree_root = static_cast<int32_t>(l.pid);
            j->clear_block(now - mod_floor(now, kInterval));
            jobs_.push_back(std::move(j));
            restore(*jobs_.back());
        }
    uint64_t now_ns = mono_ns();
    for (auto& j : jobs_)
        if (j->alive) sample_tree(*j, now, now_ns);
    mark(2, pt);
}

void JobTracker::tick(int64_t now, Collector&) {
    if (mod_floor(now, kInterval) != 0) return;
    uint64_t pt = cpu_ns();
    tick_trees(now, pt);
    end_tick(now, pt);
}
#endif

void JobTracker::record(Job& j, int64_t now, size_t s, int64_t v) {
    if (now >= j.block_start + static_cast<int64_t>(kSlots) * kInterval) {
        flush_block(j);
        j.clear_block(now - mod_floor(now, kInterval));
    }
    if (now < j.block_start) return;
    int64_t slot = (now - j.block_start) / kInterval;
    if (slot >= static_cast<int64_t>(kSlots)) return;
    j.block[s][static_cast<size_t>(slot)] = clamp32(v);
    j.block_used = true;
    j.last[s] = v;
}

// ------------------------------------------------------------ files

// Append the job's current block to jobs/<day>.vjs (framed, CRC-checked).
void JobTracker::flush_block(Job& j) {
    if (!j.block_used) return;
    std::string p;
    jobs_encode_block(p, scratch_, j.lease.id, j.unit, j.block_start, j.block);
    std::string frame;
    put_u32(frame, static_cast<uint32_t>(p.size()));
    put_u32(frame, crc32(p));
    frame += p;
    const std::string path = std::format("{}/{}.vjs", jobs_dir_, j.block_start - mod_floor(j.block_start, 86400));
    if (append_file(path, frame)) j.block_used = false;
}

void JobTracker::finish(Job& j, int64_t now) {
    flush_block(j);
    j.close_fds();
    std::string b;
    common_json(b, j, now);
    kv_i(b, "end", now);
    b += "}\n";
    (void)append_file(std::format("{}/{}.jsonl", jobs_dir_, month_name(now)), b);
}

// Persist live accumulators so a daemon restart keeps job energy and peaks.
void JobTracker::persist() {
    std::string b;
    for (const auto& j : jobs_) {
        if (!j->alive) continue;
        b += std::format("{} {} {} {} {} {} {} {} {} {}\n", j->unit, j->start, zfmt(j->e_cpu_j, 3), zfmt(j->e_gpu_j, 3),
                         zfmt(j->cores_max, 3), j->mem_peak, j->vram_peak, zfmt(j->sm_sum, 1), j->sm_n,
                         zfmt(j->gpu_active_s, 1));
    }
    (void)write_atomic(jobs_dir_, "live.state", b);
}

void JobTracker::restore(Job& j) {
    auto data = read_file(jobs_dir_ + "/live.state", size_t{1} << 20);
    if (!data) return;
    Lines it(*data);
    while (auto line = it.next()) {
        Fields f(*line);
        auto unit = f.next();
        if (!unit || *unit != j.unit) continue;
        auto tf = [&] { return parse_f64(f.next().value_or("0")).value_or(0); };
        auto tu = [&] { return parse_u64(f.next().value_or("0")).value_or(0); };
        if (auto st = parse_i64(f.next().value_or("0")); st && sane_time(*st)) j.start = *st;
        j.e_cpu_j = tf();
        j.e_gpu_j = tf();
        j.cores_max = tf();
        j.mem_peak = tu();
        j.vram_peak = tu();
        j.sm_sum = tf();
        j.sm_n = tu();
        j.gpu_active_s = tf();
        return;
    }
}

void JobTracker::retention(int64_t now) {
    auto names = list_dir(jobs_dir_);
    if (!names) return;
    int64_t cutoff = sat_sub(now, cfg_.jobs_retention);
    for (const auto& name : *names) {
        bool old = false;
        std::string_view nv = name;
        if (nv.ends_with(".vjs")) {
            auto s = parse_i64(nv.substr(0, nv.size() - 4));
            if (!s) continue;
            old = sat_add(*s, int64_t{86400}) < cutoff;
        } else if (nv.ends_with(".jsonl") && nv.size() == 13) {
            // YYYY-MM.jsonl: drop when the whole month is past the cutoff
            auto y = parse_i64(nv.substr(0, 4));
            auto m = parse_i64(nv.substr(5, 2));
            if (!y || !m) continue;
            old = jobs_month_start(*m == 12 ? *y + 1 : *y, *m == 12 ? 1 : *m + 1) < cutoff;
        }
        if (old && name.size() < 64) ::unlink((jobs_dir_ + "/" + name).c_str());
    }
}

// ------------------------------------------------------------ API

// JSON for the 'j' request: live jobs plus summaries ended since `since`.
void JobTracker::json(std::string& out, int64_t since) {
    int64_t now = now_s();
    out += "{\"live\":[";
    bool first = true;
    for (const auto& j : jobs_) {
        if (!j->alive) continue;
        if (!first) out.push_back(',');
        first = false;
        live_json(out, *j, now);
    }
    out += "],\"done\":[";
    if (since > 0) append_summaries(jobs_dir_, since, out);
    // agent-coord is optional: say whether its state file exists
    struct stat st{};
    bool found = ::stat((cfg_.agent_coord_dir + "/state.json").c_str(), &st) == 0;
    out += found ? "],\"agent_coord\":true}" : "],\"agent_coord\":false}";
}

// Series of one job (by lease id or unit); an empty result when unknown, as Zig.
std::optional<QueryResult> JobTracker::series(std::string_view key) {
    const Job* live = nullptr;
    for (const auto& j : jobs_)
        if (j->lease.id == key || j->unit == key) live = j.get();
    QueryResult res;
    jobs_read_series(jobs_dir_, key, live ? live->start : 0, res);
    if (live && live->block_used)
        for (size_t s = 0; s < kNS; s++)
            res.add_raw32(s, live->block_start, kInterval, live->block[s], kJobsSeriesScales[s]);
    return res;
}

}  // namespace

std::unique_ptr<Tracker> make_tracker(Config& cfg, Collector& col) {
    (void)col;
    std::string dir = cfg.data_dir + "/jobs";
    if (!mkdirp(dir)) return nullptr;
#ifdef __linux__
    return std::make_unique<JobTracker>(cfg, std::move(dir));
#else
    return std::make_unique<JobTracker>(cfg, std::move(dir), true);
#endif
}

// Development: CPU per job-tracker tick, by phase (uses --data for job files).
void tracker_bench(Config& cfg, int n) {
    if (n < 1) n = 1;
    Registry reg;
    auto col = make_collector(reg);
    if (!col) {
        eprint("vitals: {}\n", col.error().msg);
        return;
    }
    Sample s;
    auto t = make_tracker(cfg, **col);
    if (!t) {
        eprint("vitals: cannot create {}/jobs\n", cfg.data_dir);
        return;
    }
    int64_t now = now_s();
    now -= mod_floor(now, 2);
    for (int i = 0; i < 2; i++) {
        s.reset(reg.size(), now_s());
        (void)(*col)->sample(s);
        t->tick(now, **col);
        now += 2;
        sleep_ms(1000);
    }
    g_prof_ns.fill(0);
    for (int i = 0; i < n; i++) {
        sleep_ms(2000);
        s.reset(reg.size(), now_s());
        (void)(*col)->sample(s);
        t->tick(now, **col);
        now += 2;
    }
    uint64_t total = 0;
    auto un = static_cast<uint64_t>(n);
    for (size_t i = 0; i < 8; i++) {
        out("{}: {} us/tick\n", kProfNames[i], g_prof_ns[i] / un / 1000);
        total += g_prof_ns[i];
    }
    out("total: {} us/tick ({} jobs)\n", total / un / 1000, static_cast<JobTracker*>(t.get())->njobs());
    out_flush();
}

}  // namespace vitals

#endif
