#include "series.hpp"

#include <cmath>

namespace vitals {

std::optional<uint32_t> Registry::find(std::string_view name) const {
    auto it = index_.find(std::string(name));
    if (it == index_.end()) return std::nullopt;
    return it->second;
}

uint32_t Registry::add(std::string_view name, uint32_t scale) {
    if (auto id = find(name)) return *id;
    auto id = static_cast<uint32_t>(list_.size());
    list_.push_back({std::string(name), scale});
    index_.emplace(std::string(name), id);
    generation_++;
    return id;
}

void Sample::reset(size_t n, int64_t at) {
    vals.assign(n, kMissing);
    t = at;
}

void Sample::set(uint32_t id, int64_t v) {
    if (id >= vals.size()) vals.resize(size_t{id} + 1, kMissing);
    vals[id] = v;
}

void Sample::setf(uint32_t id, uint32_t scale, double v) {
    if (!std::isfinite(v)) return;
    double x = v * static_cast<double>(scale);
    if (x < -2e9) x = -2e9;
    if (x > 2e9) x = 2e9;
    set(id, static_cast<int64_t>(std::round(x)));
}

Unit unit_of(std::string_view n) {
    auto sw = [&](std::string_view p) { return n.starts_with(p); };
    auto ew = [&](std::string_view p) { return n.ends_with(p); };
    if (sw("p.") || n == "batt.w") return Unit::Watts;
    if (sw("fan.")) return Unit::Rpm;
    if (sw("t.") || ew(".temp")) return Unit::Celsius;
    if (sw("n.") && (ew(".rxtot") || ew(".txtot"))) return Unit::MiB;
    if (n == "cpu.mhz") return Unit::MHz;
    if (sw("n.") || (sw("d.") && (ew(".r") || ew(".w")))) return Unit::KiBps;
    if (sw("d.") && ew(".u")) return Unit::Pct;
    if (sw("mem.") || sw("swap.used") || sw("swap.total") || sw("zram.") || n == "arc.size") return Unit::MiB;
    if (sw("g") && (ew(".mem") || ew(".memt"))) return Unit::MiB;
    if (sw("g") && (ew(".pw") || ew(".pl"))) return Unit::Watts;
    if (sw("g") && ew(".t")) return Unit::Celsius;
    if (sw("g") && (ew(".sm") || ew(".mclk"))) return Unit::MHz;
    if (n == "load1" || n == "load5" || n == "load15") return Unit::Load;
    if (sw("cpu") || sw("c.") || sw("psi.") || n == "arc.hit" || ew(".u") || ew(".mu") || n == "batt") return Unit::Pct;
    return Unit::Count;
}

std::string_view unit_suffix(Unit u) {
    switch (u) {
    case Unit::Pct: return "%";
    case Unit::MiB: return "MiB";
    case Unit::KiBps: return "KiB/s";
    case Unit::Watts: return "W";
    case Unit::Celsius: return "C";
    case Unit::MHz: return "MHz";
    case Unit::MBytes: return "MB";
    case Unit::Rpm: return "rpm";
    default: return "";
    }
}

std::optional<double> default_threshold(std::string_view n) {
    auto sw = [&](std::string_view p) { return n.starts_with(p); };
    auto ew = [&](std::string_view p) { return n.ends_with(p); };
    if (n == "cpu") return 90;
    if (n == "t.cpu") return 85;
    if (sw("g") && ew(".t")) return 80;
    if (sw("g") && ew(".u")) return 90;
    if (sw("psi.mem")) return 10;
    if (sw("psi.io")) return 20;
    if (sw("d.") && ew(".u")) return 90;
    return std::nullopt;
}

}  // namespace vitals
