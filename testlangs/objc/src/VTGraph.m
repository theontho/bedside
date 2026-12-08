// Braille graphs and gradient meters (graph.zig).
#import "VTGraph.h"

static double clampd(double v, double lo, double hi) { return fmax(lo, fmin(v, hi)); }

static uint8_t mix(uint8_t a, uint8_t b, double k) {
    double v = (double)a + ((double)b - (double)a) * k;
    return (uint8_t)round(clampd(v, 0, 255));
}

// Colour at frac (0..1), quantized to 1/200 steps. fmin/fmax drop a NaN
// operand like Zig's @min/@max, so a NaN fraction counts as 1.
VTInk grad_at(VTGrad g, double frac_in) {
    double f = round(clampd(frac_in, 0, 1) * 200) / 200;
    VTInk a = f < 0.5 ? g.s : g.m;
    VTInk b = f < 0.5 ? g.m : g.e;
    double k = f < 0.5 ? f * 2 : (f - 0.5) * 2;
    return ink_rgb(mix(ink_r(a), ink_r(b), k), mix(ink_g(a), ink_g(b), k), mix(ink_b(a), ink_b(b), k));
}

const VTGrad vt_default_grad = {(3u << 24) | 0x77ca9b, (3u << 24) | 0xcbc06c, (3u << 24) | 0xdc4c4c};

static const uint8_t up_left[4] = {6, 2, 1, 0};
static const uint8_t up_right[4] = {7, 5, 4, 3};

uint32_t graph_cell(unsigned l, unsigned r, bool down) {
    unsigned bits = 0;
    for (unsigned k = 0; k < (l < 4 ? l : 4); k++) bits |= 1u << (down ? up_left[3 - k] : up_left[k]);
    for (unsigned k = 0; k < (r < 4 ? r : 4); k++) bits |= 1u << (down ? up_right[3 - k] : up_right[k]);
    return 0x2800 + bits;
}

size_t graph_level(float v, double top, size_t h) {
    if (isnan(v)) return 0;
    if (!(top > 0) || !(v > 0)) return 0;
    double dots = (double)(h * 4);
    size_t lv = (size_t)round(clampd((double)v / top, 0, 1) * dots);
    return lv < 1 ? 1 : lv;
}

double nice_top(double max) {
    if (!(max > 0)) return 1;
    double e = floor(log10(max));
    double p = pow(10, e);
    static const double ms[] = {1, 2, 5, 10};
    for (size_t i = 0; i < 4; i++)
        if (ms[i] * p >= max * (1 - 1e-12)) return ms[i] * p;
    return 10 * p;
}

// ------------------------------------------------------------ history

void hist_push(VTHist *h, double x) {
    h->v[h->head] = is_nil(x) ? NAN : (float)x;
    h->head = (h->head + 1) % HIST_N;
    h->len = h->len + 1 < HIST_N ? h->len + 1 : HIST_N;
}

void hist_clear(VTHist *h) {
    h->len = 0;
    h->head = 0;
}

float hist_at(const VTHist *h, size_t n, size_t i) {
    if (n > h->len) {
        size_t pad = n - h->len;
        if (i < pad) return NAN;
        n = h->len;
        i -= pad;
    }
    size_t idx = (h->head + HIST_N - n + i) % HIST_N;
    return h->v[idx];
}

float hist_max(const VTHist *h, size_t n) {
    float m = 0;
    size_t k = n < h->len ? n : h->len;
    for (size_t i = 0; i < k; i++) {
        float x = hist_at(h, k, i);
        if (!isnan(x) && x > m) m = x;
    }
    return m;
}

// ------------------------------------------------------------ sources

float src_at(const VTSrc *s, size_t n, size_t i) {
    switch (s->kind) {
    case SRC_HIST: return hist_at(s->h, n, i);
    case SRC_SLICE: {
        size_t len = s->zn;
        if (n > len) {
            if (i < n - len) return NAN;
            i -= n - len;
            n = len;
        }
        return s->z[len - n + i];
    }
    case SRC_ZOOM: {
        if (s->zn == 0 || n == 0) return NAN;
        size_t lo = i * s->zn / n;
        size_t hi = (i + 1) * s->zn / n;
        if (hi < lo + 1) hi = lo + 1;
        if (hi > s->zn) hi = s->zn;
        float m = NAN;
        for (size_t k = lo; k < hi; k++) {
            float x = s->z[k];
            if (isnan(x)) continue;
            if (isnan(m) || x > m) m = x;
        }
        return m;
    }
    case SRC_MAX: {
        float out = NAN;
        for (size_t k = 0; k < s->nsubs; k++) {
            float x = src_at(&s->subs[k], n, i);
            if (isnan(x)) continue;
            if (isnan(out) || x > out) out = x;
        }
        return out;
    }
    default: return NAN;
    }
}

double src_max(const VTSrc *s, size_t n) {
    double m = 0;
    for (size_t i = 0; i < n; i++) {
        float x = src_at(s, n, i);
        if (!isnan(x)) m = fmax(m, (double)x);
    }
    return m;
}

// ------------------------------------------------------------ drawing

VTGOpts gopts(void) {
    VTGOpts o;
    memset(&o, 0, sizeof o);
    o.top = 100;
    o.grad = vt_default_grad;
    return o;
}

VTMOpts mopts(void) { return (VTMOpts){vt_default_grad, GRAPH_METER_BG, false}; }

// Draw the last 2w samples of src (i = 0 oldest) into w x h cells at (x, y).
void graph_draw(VTScreen *s, size_t x, size_t y, size_t w, size_t h, const VTSrc *src, const VTGOpts *o) {
    if (w == 0 || h == 0) return;
    size_t n = 2 * w;
    for (size_t cx = 0; cx < w; cx++) {
        float vl = src_at(src, n, 2 * cx);
        float vr = src_at(src, n, 2 * cx + 1);
        size_t ll = graph_level(vl, o->top, h);
        size_t lr = graph_level(vr, o->top, h);
        double a = isnan(vl) ? 0 : (double)vl, b = isnan(vr) ? 0 : (double)vr;
        double vmax = fmax(a, b);
        for (size_t r = 0; r < h; r++) {
            size_t base = !o->down ? (h - 1 - r) * 4 : r * 4;
            unsigned fl = (unsigned)(ll > base ? (ll - base < 4 ? ll - base : 4) : 0);
            unsigned fr = (unsigned)(lr > base ? (lr - base < 4 ? lr - base : 4) : 0);
            VTStyle st = {0, o->background ? GRAPH_BG : 0, false, false};
            if (fl == 0 && fr == 0) {
                bool base_row = !o->down ? r == h - 1 : r == 0;
                if (o->has_baseline && base_row) {
                    scr_put(s, x + cx, y + r, graph_cell(1, 1, o->down), st_ink(o->baseline));
                    continue;
                }
                scr_put(s, x + cx, y + r, ' ', st);
                continue;
            }
            double frac = !o->by_value ? (double)(!o->down ? h - r : r + 1) / (double)h : (o->top > 0 ? vmax / o->top : 0);
            st.fg = grad_at(o->grad, frac);
            scr_put(s, x + cx, y + r, graph_cell(fl, fr, o->down), st);
        }
    }
}

// A one-row gradient meter of w cells for pct (0..100).
void graph_meter(VTScreen *s, size_t x, size_t y, size_t w, double pct, const VTMOpts *o) {
    if (is_nil(pct)) {
        scr_repeat(s, x, y, 0x25A0, w, st_ink(o->empty));
        return;
    }
    double fw = (double)w;
    size_t n = (size_t)round(clampd(pct, 0, 100) / 100 * fw);
    for (size_t i = 0; i < w; i++) {
        double pos = ((double)i + 1) / fw;
        if (i < n)
            scr_put(s, x + i, y, 0x25A0, st_ink(grad_at(o->grad, o->reverse ? 1 - pos + 1 / fw : pos)));
        else
            scr_put(s, x + i, y, 0x25A0, st_ink(o->empty));
    }
}
