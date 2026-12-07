// STUB: replaced by the platform collector.
#include "collect.hpp"

namespace vitals {
Result<std::unique_ptr<Collector>> make_collector(Registry&) { return fail("collector not implemented yet"); }
}  // namespace vitals
