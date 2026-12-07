// Whole-machine ("wall") power from recorded series; shared by the TUI cost
// line, summary and export. Rules, in order: p.wall (plug), p.sys (battery
// controller), else (measured parts + baseline) / psu_efficiency.
#pragma once

#include <functional>
#include <string>
#include <string_view>
#include <vector>

#include "util.hpp"

namespace vitals {

enum class Method { Plug, System, Estimate };

struct EnergyParams {
    double baseline_watts = 30;
    double psu_efficiency = 0.9;
};

// Value of a series, nullopt when it has none.
using LookFn = std::function<std::optional<double>(std::string_view name)>;

struct Wall {
    double watts = 0;
    Method method = Method::Estimate;
};

std::optional<Wall> energy_wall(const LookFn& look, std::span<const std::string> names, EnergyParams p);
bool is_gpu_power(std::string_view name);
// The series energy_wall may read, out of `names`.
std::vector<std::string> energy_inputs(std::span<const std::string> names);
std::string_view method_text(Method m);
std::string_view method_tag(Method m);

}  // namespace vitals
