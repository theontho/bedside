// Platform collector interface (collect_macos.cpp, collect_linux.cpp).
#pragma once

#include <memory>
#include <optional>
#include <string>

#include "series.hpp"

namespace vitals {

class Collector {
public:
    virtual ~Collector() = default;
    // Fill s (indexed by registry id) with one sample; may register series.
    virtual Result<> sample(Sample& s) = 0;
    // Append host description lines (cpu=, cores=, gpu.*, if.*, fs.*, ...),
    // each "key=value\n".
    virtual void info(std::string& out) = 0;
    // Sensor rows for the sensors panel (docs/PROTOCOL.md, `N`), after the
    // header the daemon writes.
    virtual void sensor_list(std::string& out, const Sample& s) = 0;
    // Development: per-phase timing collected over n samples.
    virtual void profile(bool enable, size_t n) {
        (void)enable;
        (void)n;
    }
};

// A sample value in real units, or nullopt.
inline std::optional<double> sval(const Registry& reg, const Sample& s, uint32_t id) {
    if (id >= reg.size()) return std::nullopt;
    const int64_t v = s.get(id);
    if (v == kMissing) return std::nullopt;
    return static_cast<double>(v) / static_cast<double>(reg[id].scale);
}

// The collector for this platform; registers the series it knows at start.
Result<std::unique_ptr<Collector>> make_collector(Registry& reg);

}  // namespace vitals
