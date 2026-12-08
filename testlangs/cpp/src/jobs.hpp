// Per-job tracking (Linux, agent-coord cgroups) and the job files shared by
// every platform's reports (docs/FORMAT.md, "Job files").
#pragma once

#include <array>
#include <memory>
#include <string>
#include <string_view>

#include "collect.hpp"
#include "config.hpp"
#include "store.hpp"

namespace vitals {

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

// ------------------------------------------------------------ tracker (jobs_linux.cpp; jobs_none.cpp elsewhere)

class Tracker {
public:
    virtual ~Tracker() = default;
    virtual void tick(int64_t now, Collector& col) = 0;
    // {"live":[...],"done":[...]} for jobs ended at or after since (0 = live only).
    virtual void json(std::string& out, int64_t since) = 0;
    // The series of the job named by key (tier "job"); nullopt when unknown.
    virtual std::optional<QueryResult> series(std::string_view key) = 0;
};

// nullptr when job tracking is unsupported here (macOS) or fails to start.
std::unique_ptr<Tracker> make_tracker(Config& cfg, Collector& col);
// Development: per-phase timing of tracker ticks.
void tracker_bench(Config& cfg, int n);

}  // namespace vitals
