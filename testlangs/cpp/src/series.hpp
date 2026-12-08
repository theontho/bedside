// Series registry, samples and naming conventions (units, thresholds).
#pragma once

#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

#include "util.hpp"

namespace vitals {

struct SeriesDef {
    std::string name;  // may contain any byte when read from disk
    uint32_t scale = 1;
};

// Name -> dense id. Ids are stable for the process lifetime.
class Registry {
public:
    [[nodiscard]] std::optional<uint32_t> find(std::string_view name) const;
    // Existing id, or a new one (bumping generation()).
    uint32_t add(std::string_view name, uint32_t scale);
    template <class... A>
    uint32_t addf(uint32_t scale, std::format_string<A...> f, A&&... a) {
        return add(std::format(f, std::forward<A>(a)...), scale);
    }
    [[nodiscard]] size_t size() const { return list_.size(); }
    [[nodiscard]] const SeriesDef& operator[](size_t i) const { return list_[i]; }
    [[nodiscard]] const std::vector<SeriesDef>& list() const { return list_; }
    // Bumped whenever a series is added.
    [[nodiscard]] uint32_t generation() const { return generation_; }

private:
    std::vector<SeriesDef> list_;
    std::unordered_map<std::string, uint32_t> index_;
    uint32_t generation_ = 0;
};

// One value per registry id (kMissing when not measured).
struct Sample {
    int64_t t = 0;
    std::vector<int64_t> vals;

    void reset(size_t n, int64_t at);
    void set(uint32_t id, int64_t v);
    // stored = round(v * scale), clamped to +-2e9; non-finite values are skipped.
    void setf(uint32_t id, uint32_t scale, double v);
    [[nodiscard]] int64_t get(uint32_t id) const { return id < vals.size() ? vals[id] : kMissing; }
};

enum class Unit { Pct, MiB, KiBps, Watts, Celsius, Count, MHz, Load, Ratio, MBytes, Rpm, None };
Unit unit_of(std::string_view name);
std::string_view unit_suffix(Unit u);
// Default "% time above" threshold for summary.
std::optional<double> default_threshold(std::string_view name);

}  // namespace vitals
