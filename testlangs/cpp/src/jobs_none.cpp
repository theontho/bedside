// Job tracking is Linux-only (cgroups); elsewhere there is no tracker.
#include "jobs.hpp"

namespace vitals {

std::unique_ptr<Tracker> make_tracker(Config&, Collector&) { return nullptr; }

void tracker_bench(Config&, int) { eprint("vitals: job tracking needs Linux\n"); }

}  // namespace vitals
