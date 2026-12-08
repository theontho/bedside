// TUI jobs view: live agent-coord jobs plus jobs that ended in the last
// 24 h, from the daemon's 'j' request every 2 s (jobsview.zig).
#pragma once

#include <array>
#include <string>
#include <string_view>
#include <vector>

#include "proto.hpp"
#include "term.hpp"

namespace vitals {

struct JRow {
    std::string lease, label, as, locks;
    double wall = 0, res_cores = 0, res_mem = 0, cores_avg = 0, cores_p95 = 0, mem_peak = 0, vram_peak = 0, sm_avg = 0,
           e_wh = 0, end = 0;
    OptD cores_now, mem_now, vram, sm, watts;
    std::array<float, 60> spark{};  // NaN = missing
};

class JobsView {
public:
    static constexpr size_t kMaxRows = 48;

    uint64_t last_req_ns = 0;
    std::vector<JRow> live, done;
    bool have = false;
    std::string raw;        // last answer as received (the host cache keeps a copy)
    int64_t cached_at = 0;  // when a restored answer was saved; 0 when fresh
    OptD price;
    std::string currency = "$";
    bool macos = false;  // jobs are process trees: measured energy, no pressure or per-process GPU
    bool off = false;    // the daemon's config turns job tracking off (info jobs=0)
    // the answer says agent-coord's state.json is missing (agent_coord false;
    // an older daemon does not say, and counts as found)
    bool no_agent_coord = false;

    void maybe_request(Conn& cn);
    void on_jobs(std::string_view payload);
    void restore(std::string_view payload, int64_t saved);
    void reset();
    // tracked: -1 unknown (info not here yet), 0 untracked host, 1 tracked
    void draw(Screen& s, std::string_view host, bool connected, int tracked) const;

private:
    void parse(std::string_view payload);
};

}  // namespace vitals
