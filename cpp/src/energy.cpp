// Whole-machine power from recorded series (port of energy.zig).
#include "energy.hpp"

#include <algorithm>
#include <array>

namespace vitals {

bool is_gpu_power(std::string_view n) {
    if (n.size() < 5 || !(n[0] == 'g' || n[0] == 'a') || !(n[1] >= '0' && n[1] <= '9')) return false;
    return n.ends_with(".pw");
}

std::optional<Wall> energy_wall(const LookFn& look, std::span<const std::string> names, EnergyParams p) {
    if (auto v = look("p.wall")) return Wall{*v, Method::Plug};
    if (auto v = look("p.sys")) return Wall{*v, Method::System};
    bool have = false;
    double parts = 0;
    if (auto apu = look("p.apu")) {
        parts = *apu;
        have = true;
    } else if (auto cpu = look("p.cpu")) {
        parts = *cpu;
        have = true;
        for (std::string_view n : {"p.gpu", "p.ane", "p.dram"})
            if (auto x = look(n)) parts += *x;
    } else {
        if (auto pkg = look("p.pkg")) {
            parts = *pkg;
            have = true;
        }
        for (const auto& n : names) {
            if (!is_gpu_power(n)) continue;
            if (auto v = look(n)) {
                parts += *v;
                have = true;
            }
        }
    }
    if (!have) return std::nullopt;
    const double eff = p.psu_efficiency > 0.1 ? p.psu_efficiency : 0.1;
    return Wall{(parts + p.baseline_watts) / eff, Method::Estimate};
}

std::vector<std::string> energy_inputs(std::span<const std::string> names) {
    static constexpr std::array<std::string_view, 8> kFixed = {"p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg"};
    std::vector<std::string> out;
    for (const auto& n : names)
        if (is_gpu_power(n) || std::ranges::find(kFixed, std::string_view(n)) != kFixed.end()) out.push_back(n);
    return out;
}

std::string_view method_text(Method m) {
    switch (m) {
    case Method::Plug: return "measured at the wall (smart plug)";
    case Method::System: return "whole machine (battery controller)";
    default: return "estimated: (measured parts + baseline) / PSU efficiency";
    }
}

std::string_view method_tag(Method m) {
    switch (m) {
    case Method::Plug: return "plug";
    case Method::System: return "system";
    default: return "estimate";
    }
}

}  // namespace vitals
