// btop-style view of the TUI (btop.zig): rounded boxes with titles in the
// border, a braille CPU graph (GPU totals mirrored below) beside per-core
// rows, memory, disks, network and power. The layout depends on the
// terminal size only, so boxes never move between frames.
#pragma once

#include <optional>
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
    // process and sensors boxes (h = 0 when absent or toggled off)
    Rect procs, sensors;
    size_t footer_y = 0;
};

// Which boxes exist. `flip` is the `o` key: it turns the process and
// sensors boxes off where they are on by default (wide, narrow, strip) and
// on where they are off (medium, where they take the net and disks areas).
struct BoxOpts {
    bool has_gpu = false, has_power = false;
    bool procs = false, sensors = false;
    bool flip = false;
};

// Skinny terminals (under 40 columns): boxes keep only their top rule.
inline constexpr size_t kBareBelow = 40;

BPlan btop_plan(size_t w, size_t h, bool has_gpu, bool has_power);
BPlan btop_plan_with(size_t w, size_t h, const BoxOpts& o);
// The kind of layout a size gets (the `o` key's meaning depends on it).
BKind btop_kind_of(size_t w, size_t h);
// The narrow plan as a page taller than `avail` rows, or nullopt when the
// boxes fit.
std::optional<BPlan> btop_tall_plan(size_t w, size_t avail, const BoxOpts& o);
std::string rate_str(double bps);
double nice_rate(double max);
std::string uptime_str(int64_t secs);
std::string mbps(double bps);
// braille stacked area chart of srcs (bottom first) inside r
void btop_stacked_graph(Screen& s, Rect r, std::span<const Src> srcs, std::span<const Ink> inks, double top);

}  // namespace vitals
