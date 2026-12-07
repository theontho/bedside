// STUB: replaced by the agent-coord job tracker.
#include "jobs.hpp"

namespace vitals {
std::unique_ptr<Tracker> make_tracker(Config&, Collector&) { return nullptr; }
void tracker_bench(Config&, int) {}
}  // namespace vitals
