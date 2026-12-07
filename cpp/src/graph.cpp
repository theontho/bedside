// Braille graphs and gradient meters (graph.zig).
#include "graph.hpp"

#include <algorithm>
#include <cmath>

namespace vitals {

namespace {

double clampd(double v, double lo, double hi) { return std::fmax(lo, std::fmin(v, hi)); }

uint8_t mix(uint8_t a, uint8_t b, double k) {
    double v = static_cast<double>(a) + (static_cast<double>(b) - static_cast<double>(a)) * k;
    return static_cast<uint8_t>(std::round(clampd(v, 0, 255)));
}

constexpr uint8_t kUpLeft[4] = {6, 2, 1, 0};
constexpr uint8_t kUpRight[4] = {7, 5, 4, 3};

}  // namespace

// Colour at frac (0..1), quantized to 1/200 steps.
Ink grad_at(const Grad& g, double frac_in) {
    double f = std::round(clampd(frac_in, 0, 1) * 200) / 200;
    Ink a = f < 0.5 ? g.s : g.m;
    Ink b = f < 0.5 ? g.m : g.e;
    double k = f < 0.5 ? f * 2 : (f - 0.5) * 2;
    return ink_rgb(mix(ink_r(a), ink_r(b), k), mix(ink_g(a), ink_g(b), k), mix(ink_b(a), ink_b(b), k));
}

uint32_t graph_cell(unsigned l, unsigned r, bool down) {
    unsigned bits = 0;
    for (unsigned k = 0; k < std::min(l, 4u); k++) bits |= 1u << (down ? kUpLeft[3 - k] : kUpLeft[k]);
    for (unsigned k = 0; k < std::min(r, 4u); k++) bits |= 1u << (down ? kUpRight[3 - k] : kUpRight[k]);
    return 0x2800 + bits;
}

size_t graph_level(float v, double top, size_t h) {
    if (std::isnan(v)) return 0;
    if (!(top > 0) || !(v > 0)) return 0;
    auto dots = static_cast<double>(h * 4);
    auto lv = static_cast<size_t>(std::round(clampd(double{v} / top, 0, 1) * dots));
    return lv < 1 ? 1 : lv;
}

double nice_top(double max) {
    if (!(max > 0)) return 1;
    double e = std::floor(std::log10(max));
    double p = std::pow(10, e);
    for (double m : {1.0, 2.0, 5.0, 10.0})
        if (m * p >= max * (1 - 1e-12)) return m * p;
    return 10 * p;
}

// ------------------------------------------------------------ history

void Hist::push(OptD x) {
    v_[head_] = opt_f(x);
    head_ = (head_ + 1) % N;
    len_ = std::min(len_ + 1, N);
}

float Hist::at(size_t n, size_t i) const {
    if (n > len_) {
        size_t pad = n - len_;
        if (i < pad) return NAN;
        n = len_;
        i -= pad;
    }
    return v_[(head_ + N - n + i) % N];
}

float Hist::max(size_t n) const {
    float m = 0;
    size_t k = std::min(n, len_);
    for (size_t i = 0; i < k; i++) {
        float x = at(k, i);
        if (!std::isnan(x) && x > m) m = x;
    }
    return m;
}

// ------------------------------------------------------------ sources

float Src::at(size_t n, size_t i) const {
    switch (kind) {
    case Kind::Hist: return h->at(n, i);
    case Kind::Slice: {
        size_t len = z.size();
        if (n > len) {
            if (i < n - len) return NAN;
            i -= n - len;
            n = len;
        }
        return z[len - n + i];
    }
    case Kind::Zoom: {
        size_t zn = z.size();
        if (zn == 0 || n == 0) return NAN;
        size_t lo = i * zn / n;
        size_t hi = (i + 1) * zn / n;
        hi = std::min(std::max(hi, lo + 1), zn);
        float m = NAN;
        for (size_t k = lo; k < hi; k++) {
            float x = z[k];
            if (std::isnan(x)) continue;
            if (std::isnan(m) || x > m) m = x;
        }
        return m;
    }
    case Kind::Max: {
        float out = NAN;
        for (const Src& s : subs) {
            float x = s.at(n, i);
            if (std::isnan(x)) continue;
            if (std::isnan(out) || x > out) out = x;
        }
        return out;
    }
    case Kind::None: break;
    }
    return NAN;
}

double Src::max_of(size_t n) const {
    double m = 0;
    for (size_t i = 0; i < n; i++) {
        float x = at(n, i);
        if (!std::isnan(x)) m = std::fmax(m, double{x});
    }
    return m;
}

// ------------------------------------------------------------ drawing

// Draw the last 2w samples of src (i = 0 oldest) into w x h cells at (x, y).
void graph_draw(Screen& s, size_t x, size_t y, size_t w, size_t h, const Src& src, const GOpts& o) {
    if (w == 0 || h == 0) return;
    size_t n = 2 * w;
    for (size_t cx = 0; cx < w; cx++) {
        float vl = src.at(n, 2 * cx);
        float vr = src.at(n, 2 * cx + 1);
        size_t ll = graph_level(vl, o.top, h);
        size_t lr = graph_level(vr, o.top, h);
        double a = std::isnan(vl) ? 0 : double{vl}, b = std::isnan(vr) ? 0 : double{vr};
        double vmax = std::fmax(a, b);
        for (size_t r = 0; r < h; r++) {
            size_t base = !o.down ? (h - 1 - r) * 4 : r * 4;
            auto fl = static_cast<unsigned>(ll > base ? std::min<size_t>(ll - base, 4) : 0);
            auto fr = static_cast<unsigned>(lr > base ? std::min<size_t>(lr - base, 4) : 0);
            Style st{0, o.background ? kGraphBg : 0, false, false};
            if (fl == 0 && fr == 0) {
                bool base_row = !o.down ? r == h - 1 : r == 0;
                if (o.has_baseline && base_row) {
                    s.put(x + cx, y + r, graph_cell(1, 1, o.down), Style::ink(o.baseline));
                    continue;
                }
                s.put(x + cx, y + r, ' ', st);
                continue;
            }
            double frac = !o.by_value ? static_cast<double>(!o.down ? h - r : r + 1) / static_cast<double>(h)
                                      : (o.top > 0 ? vmax / o.top : 0);
            st.fg = grad_at(o.grad, frac);
            s.put(x + cx, y + r, graph_cell(fl, fr, o.down), st);
        }
    }
}

void graph_meter(Screen& s, size_t x, size_t y, size_t w, OptD pct, const MOpts& o) {
    if (!pct) {
        s.repeat(x, y, 0x25A0, w, Style::ink(o.empty));
        return;
    }
    auto fw = static_cast<double>(w);
    auto n = static_cast<size_t>(std::round(clampd(*pct, 0, 100) / 100 * fw));
    for (size_t i = 0; i < w; i++) {
        double pos = (static_cast<double>(i) + 1) / fw;
        if (i < n)
            s.put(x + i, y, 0x25A0, Style::ink(grad_at(o.grad, o.reverse ? 1 - pos + 1 / fw : pos)));
        else
            s.put(x + i, y, 0x25A0, Style::ink(o.empty));
    }
}

}  // namespace vitals
