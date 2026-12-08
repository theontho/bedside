// Braille graphs and gradient meters for the TUI (graph.zig). A braille cell
// holds 2x4 dots, so a graph of w x h cells shows 2w samples at 4h levels.
#pragma once

#include <array>
#include <cmath>
#include <span>

#include "term.hpp"

namespace vitals {

// A three-stop colour gradient (start -> mid -> end), as in btop themes.
struct Grad {
    Ink s = 0, m = 0, e = 0;
};

Ink grad_at(const Grad& g, double frac);
inline constexpr Grad kDefaultGrad{ink_hex(0x77ca9b), ink_hex(0xcbc06c), ink_hex(0xdc4c4c)};
inline constexpr Ink kGraphBg = ink_hex(0x24262b);
inline constexpr Ink kGraphMeterBg = ink_hex(0x404040);

uint32_t graph_cell(unsigned l, unsigned r, bool down);
// Dots (0 .. 4h) for v (NaN = missing) on a scale of top.
size_t graph_level(float v, double top, size_t h);
double nice_top(double max);

inline float opt_f(const OptD& x) { return x ? static_cast<float>(*x) : NAN; }

// ------------------------------------------------------------ history ring

class Hist {
public:
    static constexpr size_t N = 600;
    void push(OptD x);
    void clear() { head_ = len_ = 0; }
    [[nodiscard]] size_t len() const { return len_; }
    // Sample i of the last n (NaN = missing); left-padded when short.
    [[nodiscard]] float at(size_t n, size_t i) const;
    [[nodiscard]] float max(size_t n) const;

private:
    std::array<float, N> v_{};
    size_t head_ = 0, len_ = 0;
};

// ------------------------------------------------------------ graph sources
//
// Hist: the last n of a ring. Slice: the last n of an array (right-aligned,
// padded with missing). Zoom: an array resampled to n (max per bin). Max:
// the max over several sources.
struct Src {
    enum class Kind { None, Hist, Slice, Zoom, Max };
    Kind kind = Kind::None;
    const vitals::Hist* h = nullptr;
    std::span<const float> z;
    std::span<const Src> subs;

    static Src none() { return {}; }
    static Src hist(const vitals::Hist& x) { return {Kind::Hist, &x, {}, {}}; }
    static Src slice(std::span<const float> v) { return {Kind::Slice, nullptr, v, {}}; }
    static Src zoom(std::span<const float> v) { return {Kind::Zoom, nullptr, v, {}}; }
    static Src max(std::span<const Src> v) { return {Kind::Max, nullptr, {}, v}; }

    [[nodiscard]] float at(size_t n, size_t i) const;  // NaN = missing
    [[nodiscard]] double max_of(size_t n) const;
};

struct GOpts {
    double top = 100;
    bool down = false;
    bool by_value = false;  // colour each column at its value (mini graphs)
    Grad grad = kDefaultGrad;
    bool background = false;
    bool has_baseline = false;  // draw empty columns of a one-row graph as ⣀
    Ink baseline = 0;
};

void graph_draw(Screen& s, size_t x, size_t y, size_t w, size_t h, const Src& src, const GOpts& o);

struct MOpts {
    Grad grad = kDefaultGrad;
    Ink empty = kGraphMeterBg;
    bool reverse = false;
};
// A one-row gradient meter of w cells for pct (0..100); absent = empty.
void graph_meter(Screen& s, size_t x, size_t y, size_t w, OptD pct, const MOpts& o);

}  // namespace vitals
