// Platform collector interface (collect_macos.cpp, collect_linux.cpp).
#pragma once

#include <memory>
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
    // Development: per-phase timing collected over n samples.
    virtual void profile(bool enable, size_t n) {
        (void)enable;
        (void)n;
    }
};

// The collector for this platform; registers the series it knows at start.
Result<std::unique_ptr<Collector>> make_collector(Registry& reg);

}  // namespace vitals
