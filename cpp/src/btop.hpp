// btop-style view of the TUI (btop.zig): rounded boxes with titles in the
// border, a braille CPU graph (GPU totals mirrored below) beside per-core
// rows, memory, disks, network and power. The layout depends on the
// terminal size only, so boxes never move between frames.
#pragma once

#include <span>
#include <string>

#include "graph.hpp"

namespace vitals {

struct Rect {
    size_t x = 0, y = 0, w = 0, h = 0;
};

enum class BKind { Wide, Medium, Narrow, Strip, Ticker };

struct BPlan {
    BKind kind = BKind::Ticker;
    Rect cpu, mem, disks, net, gpu, power;
    size_t footer_y = 0;
};

// Skinny terminals (under 40 columns): boxes keep only their top rule.
inline constexpr size_t kBareBelow = 40;

BPlan btop_plan(size_t w, size_t h, bool has_gpu, bool has_power);
std::string rate_str(double bps);
double nice_rate(double max);
std::string uptime_str(int64_t secs);
std::string mbps(double bps);
// braille stacked area chart of srcs (bottom first) inside r
void btop_stacked_graph(Screen& s, Rect r, std::span<const Src> srcs, std::span<const Ink> inks, double top);

}  // namespace vitals
