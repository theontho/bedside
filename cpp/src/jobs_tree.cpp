// Process trees of agent-coord leases (macOS job tracking; port of the Tree in
// jobs.zig). The walk is portable so the tests run everywhere.
#include <algorithm>

#include "jobs.hpp"

namespace vitals {

namespace {
uint64_t addu(uint64_t a, uint64_t b) { return a + b < a ? UINT64_MAX : a + b; }
uint64_t subs0(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }

template <class V>
auto by_pid(V& list, int32_t pid) -> decltype(&list[0]) {
    auto it = std::lower_bound(list.begin(), list.end(), pid, [](const auto& m, int32_t p) { return m.pid < p; });
    return it != list.end() && it->pid == pid ? &*it : nullptr;
}
template <class V>
auto find_in(V& list, int32_t pid, uint64_t start_us) -> decltype(&list[0]) {
    auto* m = by_pid(list, pid);
    return m && m->start_us == start_us ? m : nullptr;
}
}  // namespace

void sort_proc_entries(std::vector<ProcEntry>& procs) {
    std::sort(procs.begin(), procs.end(),
              [](const ProcEntry& a, const ProcEntry& b) { return a.ppid != b.ppid ? a.ppid < b.ppid : a.pid < b.pid; });
}

bool ProcTree::walk(const std::vector<ProcEntry>& procs, int32_t root, uint64_t root_start_us) {
    auto re = std::find_if(procs.begin(), procs.end(), [&](const ProcEntry& p) { return p.pid == root; });
    if (re == procs.end() || re->start_us != root_start_us) return false;
    next_.clear();
    next_.push_back({.pid = re->pid, .ppid = re->ppid, .start_us = re->start_us, .use = {}});
    // breadth of the walk: members are appended in visit order
    for (size_t k = 0; k < next_.size(); k++) {
        int32_t pid = next_[k].pid;
        // children: the run of entries whose ppid is pid
        auto it = std::lower_bound(procs.begin(), procs.end(), pid, [](const ProcEntry& p, int32_t v) { return p.ppid < v; });
        for (; it != procs.end() && it->ppid == pid; ++it) {
            if (it->pid == pid || it->pid <= 0) continue;
            if (next_.size() >= kTreeMaxMembers) break;
            next_.push_back({.pid = it->pid, .ppid = it->ppid, .start_us = it->start_us, .use = {}});
        }
    }
    std::sort(next_.begin(), next_.end(), [](const Member& a, const Member& b) { return a.pid < b.pid; });
    return true;
}

void ProcTree::account() {
    for (auto& m : next_) {
        if (m.read_ok) continue;
        // unreadable now: keep the last counters
        if (const Member* o = find_in(members_, m.pid, m.start_us)) {
            m.use = o->use;
            m.use.mem = 0;
        }
    }
    // members that vanished: their counted CPU goes to the parent's credit
    for (const auto& o : members_) {
        if (find_in(next_, o.pid, o.start_us)) continue;
        if (Member* p = by_pid(next_, o.ppid)) {
            p->cred_u = addu(p->cred_u, addu(addu(o.use.u, o.use.cu), o.cred_u));
            p->cred_s = addu(p->cred_s, addu(addu(o.use.s, o.use.cs), o.cred_s));
        }
    }
    uint64_t total_mem = 0;
    bool any_e = false;
    for (auto& m : next_) {
        const Member* op = find_in(members_, m.pid, m.start_us);
        Member o = op ? *op : Member{};
        uint64_t dcu = subs0(m.use.cu, o.use.cu), cred = addu(o.cred_u, m.cred_u), take = std::min(dcu, cred);
        dcu -= take;
        m.cred_u = cred - take;
        u = addu(u, addu(subs0(m.use.u, o.use.u), dcu));
        uint64_t dcs = subs0(m.use.cs, o.use.cs);
        cred = addu(o.cred_s, m.cred_s);
        take = std::min(dcs, cred);
        dcs -= take;
        m.cred_s = cred - take;
        s = addu(s, addu(subs0(m.use.s, o.use.s), dcs));
        rd = addu(rd, subs0(m.use.rd, o.use.rd));
        wr = addu(wr, subs0(m.use.wr, o.use.wr));
        e = addu(e, subs0(m.use.e, o.use.e));
        if (m.read_ok) total_mem = addu(total_mem, m.use.mem);
        any_e = any_e || m.use.has_e;
    }
    mem = total_mem;
    has_e = any_e;
    std::swap(members_, next_);
}

}  // namespace vitals
