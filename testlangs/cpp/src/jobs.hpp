// Per-job tracking (agent-coord leases: Linux cgroups, macOS process trees)
// and the job files shared by every platform's reports (docs/FORMAT.md, "Job
// files").
#pragma once

#include <array>
#include <memory>
#include <string>
#include <string_view>
#include <vector>

#include "collect.hpp"
#include "config.hpp"
#include "store.hpp"

namespace vitals {

// job tracking is off in the daemon's config
inline constexpr const char* kJobsMsgOff = "job tracking is off on this host (jobs = false in its vitals config)";
// the daemon predates job tracking on this OS (no `jobs` info key)
inline constexpr const char* kJobsMsgOld = "this host's vitals daemon does not track agent-coord jobs (an older version)";
// no agent-coord state on the host: agent-coord is optional
inline constexpr const char* kJobsMsgNoAgentCoord = "agent-coord not found on this host (no state.json): no jobs to track";

inline constexpr uint32_t kJobsInterval = 2;
inline constexpr size_t kJobsBlockSlots = 150;
inline constexpr size_t kJobsNSeries = 11;
extern const std::array<std::string_view, kJobsNSeries> kJobsSeriesNames;
extern const std::array<uint32_t, kJobsNSeries> kJobsSeriesScales;

// ------------------------------------------------------------ job files (jobs_files.cpp, jobs_common.cpp)

std::string month_name(int64_t ts);  // "YYYY-MM" (UTC)
int64_t jobs_month_start(int64_t y, int64_t m);  // UTC epoch seconds of y-m-01
// Append summary objects (comma-separated) of jobs ended at or after `since`.
void append_summaries(const std::string& dir, int64_t since, std::string& out);
// The text of the top-level "leases": [...] array of agent-coord's state.json.
std::optional<std::string_view> jobs_leases_slice(std::string_view state_json);
using JobBlock = std::array<std::array<int32_t, kJobsBlockSlots>, kJobsNSeries>;
// One .vjs block payload (the caller frames it with u32 len, u32 crc32).
void jobs_encode_block(std::string& out, Scratch& s, std::string_view lease, std::string_view unit, int64_t start,
                       const JobBlock& block);
// Every block of job `key` (lease id or unit) in dir into res (tier "job").
void jobs_read_series(const std::string& dir, std::string_view key, int64_t start_hint, QueryResult& res);

// ------------------------------------------------------------ process trees (jobs_tree.cpp)

// One process of the system process table (macOS KERN_PROC_ALL).
struct ProcEntry {
    int32_t pid = 0, ppid = 0;
    uint64_t start_us = 0;
};

// Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and of
// its reaped children), disk bytes, energy nJ, and its footprint now.
struct ProcUsage {
    uint64_t u = 0, s = 0, cu = 0, cs = 0, rd = 0, wr = 0, e = 0, mem = 0;
    bool has_e = false;
};

inline constexpr size_t kTreeMaxMembers = 4096;

// A lease's process tree: its members at the last tick and monotonic totals.
// CPU is exact for processes reaped inside the tree: a vanished member's last
// counted time becomes a credit of its parent that offsets the jump of the
// parent's child time when it reaps it. Disk bytes and energy are own counters
// only: a child's activity after its last sample (and all of a child that
// lived less than one 2 s tick) is not counted. Processes that leave the tree
// (reparented to launchd) stop counting.
class ProcTree {
public:
    // Walk the tree of root in procs (sorted by ppid, then pid) and add what its
    // members used since the last call; read(pid) gives a process's counters or
    // nullopt. False: the root is gone (or its pid now names another process).
    template <class Read>
    bool sample(const std::vector<ProcEntry>& procs, int32_t root, uint64_t root_start_us, Read&& read) {
        if (!walk(procs, root, root_start_us)) return false;
        for (auto& m : next_) {
            if (auto got = read(m.pid)) {
                m.use = *got;
                m.read_ok = true;
            }
        }
        account();
        return true;
    }
    void clear() { members_.clear(); }

    uint64_t u = 0, s = 0, rd = 0, wr = 0, e = 0, mem = 0;
    bool has_e = false;

private:
    struct Member {
        int32_t pid = 0, ppid = 0;
        uint64_t start_us = 0;
        ProcUsage use;
        // CPU already counted for vanished children that the parent's reaped
        // child time has not absorbed yet
        uint64_t cred_u = 0, cred_s = 0;
        bool read_ok = false;
    };
    bool walk(const std::vector<ProcEntry>& procs, int32_t root, uint64_t root_start_us);
    void account();
    std::vector<Member> members_, next_;
};

void sort_proc_entries(std::vector<ProcEntry>& procs);  // by ppid, then pid

// ------------------------------------------------------------ tracker (jobs_tracker.cpp: Linux, macOS)

class Tracker {
public:
    virtual ~Tracker() = default;
    virtual void tick(int64_t now, Collector& col) = 0;
    // {"live":[...],"done":[...]} for jobs ended at or after since (0 = live only).
    virtual void json(std::string& out, int64_t since) = 0;
    // The series of the job named by key (tier "job"); nullopt when unknown.
    virtual std::optional<QueryResult> series(std::string_view key) = 0;
};

// nullptr when job tracking fails to start.
std::unique_ptr<Tracker> make_tracker(Config& cfg, Collector& col);
// Development: per-phase timing of tracker ticks.
void tracker_bench(Config& cfg, int n);

}  // namespace vitals
