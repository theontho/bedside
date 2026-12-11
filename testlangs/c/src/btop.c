/* btop-style view (btop.zig). */
#include "btop.h"

#include <math.h>
#include <stdlib.h>

#include "btheme.h"
#include "tui_app.h"

static size_t minz(size_t a, size_t b) { return a < b ? a : b; }
static size_t maxz(size_t a, size_t b) { return a > b ? a : b; }
static size_t subz(size_t a, size_t b) { return a > b ? a - b : 0; }

/* ------------------------------------------------------------ plan */

bool btop_fits(size_t w, size_t h) { return w >= 16 && h >= 2; }

/* One row of boxes, full height: cpu, mem, disks, net, power, procs,
 * sensors from the left. Boxes join in priority order while their minimum
 * widths fit; the spare width is shared by weight. */
static bplan_t strip_plan(size_t w, size_t avail, bool has_power, bplan_opts_t o) {
    static const size_t mins[7] = {30, 22, 22, 22, 24, 44, 28}; /* cpu mem disks net power procs sensors */
    static const size_t weights[7] = {60, 16, 12, 14, 14, 40, 18};
    static const size_t order[7] = {0, 1, 3, 4, 2, 5, 6};
    bool present[7] = {true, true, true, true, has_power, o.procs, o.sensors};
    bool on[7] = {0};
    size_t used = 0;
    for (size_t k = 0; k < 7; k++) {
        size_t i = order[k];
        if (!present[i] || (i != 0 && used + mins[i] > w)) continue;
        on[i] = true;
        used += minz(mins[i], w);
    }
    size_t wsum = 0;
    for (size_t i = 0; i < 7; i++)
        if (on[i]) wsum += weights[i];
    size_t spare = subz(w, used);
    size_t ws[7] = {0};
    size_t left = spare;
    for (size_t i = 0; i < 7; i++)
        if (on[i]) {
            size_t extra = spare * weights[i] / wsum;
            ws[i] = minz(mins[i], w) + extra;
            left -= extra;
        }
    ws[0] += left;
    rect_t rects[7];
    size_t x = 0;
    for (size_t i = 0; i < 7; i++) {
        rects[i] = (rect_t){x, 0, ws[i], on[i] ? avail : 0};
        x += ws[i];
    }
    bplan_t p;
    memset(&p, 0, sizeof p);
    p.kind = K_STRIP;
    p.cpu = rects[0];
    p.mem = rects[1];
    p.disks = rects[2];
    p.net = rects[3];
    p.power = rects[4];
    p.procs = rects[5];
    p.sensors = rects[6];
    p.footer_y = avail;
    return p;
}

/* Wide with the process and sensors boxes: cpu on top; on the left a row of
 * mem | disks | net and a row of power | sensors; processes take the right
 * 36% at full height. */
static bplan_t wide_panels(size_t w, size_t avail, bplan_opts_t o) {
    size_t ch = maxz(10, avail * 34 / 100);
    size_t rest = avail - ch;
    size_t pw = o.procs ? w * 36 / 100 : 0;
    size_t lw = w - pw;
    bool row2 = o.has_power || o.sensors;
    size_t mh = row2 ? rest * 48 / 100 : rest;
    size_t bh = rest - mh;
    bplan_t p;
    memset(&p, 0, sizeof p);
    p.kind = K_WIDE;
    p.cpu = (rect_t){0, 0, w, ch};
    p.footer_y = avail;
    size_t mw = lw * 32 / 100, dw = lw * 32 / 100;
    p.mem = (rect_t){0, ch, mw, mh};
    p.disks = (rect_t){mw, ch, dw, mh};
    p.net = (rect_t){mw + dw, ch, lw - mw - dw, mh};
    size_t by = ch + mh;
    if (o.has_power && o.sensors) {
        size_t ww = lw * 38 / 100;
        p.power = (rect_t){0, by, ww, bh};
        p.sensors = (rect_t){ww, by, lw - ww, bh};
    } else if (o.has_power) {
        p.power = (rect_t){0, by, lw, bh};
    } else if (o.sensors) {
        p.sensors = (rect_t){0, by, lw, bh};
    }
    if (o.procs) p.procs = (rect_t){lw, ch, pw, rest};
    return p;
}

bkind_t btop_kind_of(size_t w, size_t h) {
    if (h < 6) return K_TICKER;
    if (h < 24 && w >= 48) return K_STRIP;
    if (w >= 150) return K_WIDE;
    if (w >= 100) return K_MEDIUM;
    if (h < 12) return K_STRIP;
    return K_NARROW;
}

bplan_t btop_plan(size_t w, size_t h, bool has_gpu, bool has_power) {
    bplan_opts_t o = {has_gpu, has_power, false, false, false};
    return btop_plan_with(w, h, o);
}

bplan_t btop_plan_with(size_t w, size_t h, bplan_opts_t o) {
    bool has_gpu = o.has_gpu, has_power = o.has_power;
    bool panels = (o.procs || o.sensors) && !has_gpu;
    bplan_opts_t none = {0};
    bplan_opts_t strip_o = panels && !o.flip ? o : none;
    bplan_t p;
    memset(&p, 0, sizeof p);
    if (h < 6) {
        p.kind = K_TICKER;
        p.footer_y = h;
        return p;
    }
    size_t avail = h >= 12 ? h - 1 : h;
    if (h < 24 && w >= 48) return strip_plan(w, avail, has_power, strip_o);
    if (w >= 150 && panels && !o.flip) return wide_panels(w, avail, o);
    bool bottom = has_gpu || has_power;
    if (w >= 100) {
        bool wide = w >= 150;
        size_t ch;
        if (bottom) ch = maxz(10, avail * (wide ? 34 : 32) / 100);
        else {
            ch = avail * 45 / 100;
            if (ch < 10) ch = 10;
            if (ch > avail - 10) ch = avail - 10;
        }
        size_t rest = avail - ch;
        size_t mh = bottom ? rest * 52 / 100 : rest;
        size_t bh = rest - mh;
        p.kind = wide ? K_WIDE : K_MEDIUM;
        p.cpu = (rect_t){0, 0, w, ch};
        p.footer_y = avail;
        if (wide) {
            size_t mw = w * 27 / 100, dw = w * 30 / 100;
            p.mem = (rect_t){0, ch, mw, mh};
            p.disks = (rect_t){mw, ch, dw, mh};
            p.net = (rect_t){mw + dw, ch, w - mw - dw, mh};
        } else {
            size_t lw = w * 45 / 100, dh = mh / 2;
            p.mem = (rect_t){0, ch, lw, mh - dh};
            p.disks = (rect_t){0, ch + mh - dh, lw, dh};
            p.net = (rect_t){lw, ch, w - lw, mh};
        }
        size_t by = ch + mh;
        if (has_gpu && has_power) {
            size_t gw = w * 55 / 100;
            p.gpu = (rect_t){0, by, gw, bh};
            p.power = (rect_t){gw, by, w - gw, bh};
        } else if (has_gpu) p.gpu = (rect_t){0, by, w, bh};
        else if (has_power) p.power = (rect_t){0, by, w, bh};
        /* medium with `o`: processes in the net area, sensors in the disks one */
        if (!wide && panels && o.flip) {
            rect_t zero = {0, 0, 0, 0};
            if (o.procs) {
                p.procs = p.net;
                p.net = zero;
                if (o.sensors) {
                    p.sensors = p.disks;
                    p.disks = zero;
                }
            } else {
                p.sensors = p.net;
                p.net = zero;
            }
        }
        return p;
    }
    if (h < 12) return strip_plan(w, avail, has_power, strip_o);
    /* narrow: stacked; boxes join in priority order while their minimum
     * heights fit, then the rest is shared by weight */
    static const size_t order[8] = {0, 1, 3, 4, 5, 2, 6, 7}; /* cpu mem net gpu power disks procs sensors */
    static const size_t mins[8] = {8, 4, 4, 5, 5, 5, 6, 5};
    static const size_t weights[8] = {30, 14, 12, 14, 15, 15, 24, 14};
    bool on_p = panels && !o.flip;
    bool present[8] = {true, true, true, true, has_gpu, has_power, on_p && o.procs, on_p && o.sensors};
    bool on[8] = {0};
    size_t used = 0;
    for (size_t k = 0; k < 8; k++) {
        size_t i = order[k];
        if (!present[i] || used + mins[i] > avail) continue;
        on[i] = true;
        used += mins[i];
    }
    size_t wsum = 0;
    for (size_t i = 0; i < 8; i++)
        if (on[i]) wsum += weights[i];
    size_t hs[8] = {0};
    size_t left = avail - used;
    for (size_t i = 0; i < 8; i++)
        if (on[i]) {
            hs[i] = mins[i] + (avail - used) * weights[i] / wsum;
            left -= hs[i] - mins[i];
        }
    hs[0] += left;
    rect_t rects[8];
    size_t y = 0;
    for (size_t i = 0; i < 8; i++) {
        rects[i] = (rect_t){0, y, on[i] ? w : 0, hs[i]};
        y += hs[i];
    }
    p.kind = K_NARROW;
    p.cpu = rects[0];
    p.mem = rects[1];
    p.disks = rects[2];
    p.net = rects[3];
    p.gpu = rects[4];
    p.power = rects[5];
    p.procs = rects[6];
    p.sensors = rects[7];
    p.footer_y = avail;
    return p;
}

/* Heights a stacked box needs to be readable (cpu mem disks net gpu power
 * procs sensors). A narrow window that cannot give every present box this
 * much gets a page this tall that scrolls. */
static const size_t tall_h[8] = {14, 8, 7, 8, 9, 9, 14, 9};

bool btop_tall_plan(size_t w, size_t avail, bplan_opts_t o, bplan_t *out) {
    bool panels = (o.procs || o.sensors) && !o.has_gpu && !o.flip;
    bool present[8] = {true, true, true, true, o.has_gpu, o.has_power, panels && o.procs, panels && o.sensors};
    size_t total = 0;
    for (size_t i = 0; i < 8; i++) total += present[i] ? tall_h[i] : 0;
    if (total <= avail) return false;
    rect_t rects[8];
    size_t y = 0;
    for (size_t i = 0; i < 8; i++) {
        size_t hh = present[i] ? tall_h[i] : 0;
        rects[i] = (rect_t){0, y, present[i] ? w : 0, hh};
        y += hh;
    }
    memset(out, 0, sizeof *out);
    out->kind = K_NARROW;
    out->cpu = rects[0];
    out->mem = rects[1];
    out->disks = rects[2];
    out->net = rects[3];
    out->gpu = rects[4];
    out->power = rects[5];
    out->procs = rects[6];
    out->sensors = rects[7];
    out->footer_y = total;
    return true;
}

/* ------------------------------------------------------------ colours */

#define T (&btheme_cur)
static style_t st(ink_t k) { return st_ink(k); }
static const style_t plain = {0, 0, false, false};
static const style_t bold = {0, 0, true, false};
static style_t title_st(void) { return (style_t){T->title, 0, true, false}; }
static style_t hi_st(void) { return (style_t){T->hi_fg, 0, true, false}; }
static style_t gtext(void) { return st(T->graph_text); }
static style_t div_st(void) { return st(T->div_line); }
static style_t inactive(void) { return st(T->inactive_fg); }
static style_t warn_st(void) { return st(T->available.e); }
static style_t pct_style(double p) {
    if (is_nil(p)) return inactive();
    return st(grad_at(T->cpu, p / 100));
}
static style_t temp_style(double t) { return st(grad_at(T->temp, t / 100)); }
static ink_t avg_ink(ink_t a, ink_t b) {
    return ink_rgb((uint8_t)(((unsigned)ink_r(a) + ink_r(b)) / 2), (uint8_t)(((unsigned)ink_g(a) + ink_g(b)) / 2),
                   (uint8_t)(((unsigned)ink_b(a) + ink_b(b)) / 2));
}
static ink_t pwr_box_ink(void) { return avg_ink(T->mem_box, T->proc_box); }

static void paint_theme(screen_t *s) {
    ink_t fg = T->main_fg, bgk = T->main_bg;
    bool paint_bg = btheme_opts.background;
    for (size_t i = 0; i < s->w * s->h; i++) {
        cell_t *c = &s->back[i];
        if (ink_kind(c->st.fg) == INK_DEFAULT) c->st.fg = fg;
        if (paint_bg && ink_kind(c->st.bg) == INK_DEFAULT) c->st.bg = bgk;
    }
}

/* ------------------------------------------------------------ region writer */
typedef struct {
    screen_t *s;
    rect_t r;
} reg_t;

static void g_put(reg_t g, size_t x, size_t y, uint32_t ch, style_t sty) {
    if (x >= g.r.w || y >= g.r.h) {
        g.s->clipped++;
        return;
    }
    scr_put(g.s, g.r.x + x, g.r.y + y, ch, sty);
}
static size_t g_textn(reg_t g, size_t x, size_t y, const char *str, size_t n, style_t sty) {
    if (n == 0) return 0;
    if (x >= g.r.w || y >= g.r.h) {
        g.s->clipped++;
        return 0;
    }
    return scr_textn(g.s, g.r.x + x, g.r.y + y, str, n, sty, g.r.w - x);
}
static size_t g_text(reg_t g, size_t x, size_t y, const char *str, style_t sty) {
    return g_textn(g, x, y, str, strlen(str), sty);
}
static void g_text_r(reg_t g, size_t end, size_t y, const char *str, style_t sty) {
    size_t n = ulen(str);
    if (n > end) return;
    g_text(g, end - n, y, str, sty);
}
static reg_t g_sub(reg_t g, size_t x, size_t y, size_t w, size_t h) {
    size_t cx = minz(x, g.r.w), cy = minz(y, g.r.h);
    return (reg_t){g.s, {g.r.x + cx, g.r.y + cy, minz(w, g.r.w - cx), minz(h, g.r.h - cy)}};
}
static void g_graph(reg_t g, size_t x, size_t y, size_t w, size_t h, const src_t *src, const gopts_t *o) {
    if (w == 0 || h == 0) return;
    if (x + w > g.r.w || y + h > g.r.h) {
        g.s->clipped++;
        return;
    }
    graph_draw(g.s, g.r.x + x, g.r.y + y, w, h, src, o);
}
static void g_meter_g(reg_t g, size_t x, size_t y, size_t w, double pct, grad_t grad) {
    if (w == 0) return;
    if (x + w > g.r.w || y >= g.r.h) {
        g.s->clipped++;
        return;
    }
    mopts_t o = {grad, T->meter_bg, false};
    graph_meter(g.s, g.r.x + x, g.r.y + y, w, pct, &o);
}
static void g_meter(reg_t g, size_t x, size_t y, size_t w, double pct) { g_meter_g(g, x, y, w, pct, T->cpu); }

/* graph options */
static gopts_t go_main(double top, grad_t grad, bool down) {
    gopts_t o = gopts();
    o.top = top;
    o.grad = grad;
    o.down = down;
    return o;
}
static gopts_t go_mini(double top, grad_t grad) {
    gopts_t o = gopts();
    o.top = top;
    o.grad = grad;
    o.by_value = true;
    o.has_baseline = true;
    o.baseline = T->inactive_fg;
    return o;
}

/* Skinny terminals (under 40 columns): boxes keep only their top rule. */
static bool bare;

static void frame(screen_t *s, rect_t r, ink_t col) {
    reg_t g = {s, r};
    if (r.w < 2 || r.h < 2) return;
    style_t b = st(col);
    if (bare) {
        for (size_t x = 0; x < r.w; x++) g_put(g, x, 0, 0x2500, b);
        return;
    }
    bool rd = btheme_opts.rounded;
    g_put(g, 0, 0, rd ? 0x256D : 0x250C, b);
    g_put(g, r.w - 1, 0, rd ? 0x256E : 0x2510, b);
    g_put(g, 0, r.h - 1, rd ? 0x2570 : 0x2514, b);
    g_put(g, r.w - 1, r.h - 1, rd ? 0x256F : 0x2518, b);
    for (size_t x = 1; x < r.w - 1; x++) {
        g_put(g, x, 0, 0x2500, b);
        g_put(g, x, r.h - 1, 0x2500, b);
    }
    for (size_t y = 1; y < r.h - 1; y++) {
        g_put(g, 0, y, 0x2502, b);
        g_put(g, r.w - 1, y, 0x2502, b);
    }
}

typedef struct {
    const char *t;
    size_t n; /* bytes */
    style_t st;
} seg_t;
#define SEG(s, sty) ((seg_t){(s), strlen(s), (sty)})

static size_t tag_width(const seg_t *segs, size_t ns) {
    size_t n = 2;
    for (size_t i = 0; i < ns; i++) n += ulenn(segs[i].t, segs[i].n);
    return n;
}

/* "┐text┌" set into the top border (or "┘text└" into the bottom one). */
static size_t tag(screen_t *s, rect_t r, size_t x, size_t y, ink_t col, const seg_t *segs, size_t ns, bool bottom) {
    size_t w = tag_width(segs, ns);
    if (x < 1 || x + w + 1 > r.w || w == 2) return 0;
    reg_t g = {s, r};
    g_put(g, x, y, bottom ? 0x2518 : 0x2510, st(col));
    size_t cx = x + 1;
    for (size_t i = 0; i < ns; i++) cx += g_textn(g, cx, y, segs[i].t, segs[i].n, segs[i].st);
    g_put(g, cx, y, bottom ? 0x2514 : 0x250C, st(col));
    return w;
}

static size_t tag_r(screen_t *s, rect_t r, size_t end, size_t y, ink_t col, const seg_t *segs, size_t ns, bool bottom) {
    size_t w = tag_width(segs, ns);
    if (end < w + 1) return 0;
    return tag(s, r, end - w, y, col, segs, ns, bottom);
}

static void border_text(screen_t *s, rect_t r, size_t x, size_t y, const char *str, style_t sty) {
    size_t n = ulen(str);
    if (x < 1 || x + n + 1 > r.w) return;
    reg_t g = {s, r};
    g_text(g, x, y, str, sty);
}

static reg_t box(screen_t *s, rect_t r, ink_t col, const char *num, const char *title) {
    reg_t g = {s, r};
    if (r.w < 4 || r.h < 2) return g_sub(g, 0, 0, 0, 0);
    frame(s, r, col);
    seg_t segs[2] = {SEG(num, hi_st()), SEG(title, title_st())};
    tag(s, r, 2, 0, col, segs, 2, false);
    if (bare) return g_sub(g, 0, 1, r.w, r.h - 1);
    return g_sub(g, 1, 1, r.w - 2, r.h - 2);
}

/* ------------------------------------------------------------ sources */

static src_t pick(app_t *app, const hist_t *h, const float *z) {
    return app_zoomed(app) ? src_zoom(z, app->z.n) : src_hist(h);
}

static src_t track(app_t *app, const char *name) {
    int i = tracks_find(&app->tracks, name);
    if (i < 0) return src_none();
    if (app_zoomed(app)) return src_zoom(app->tracks.z[i], app->tracks.zn[i]);
    return src_hist(app->tracks.hist[i]);
}

/* ------------------------------------------------------------ formatting */

const char *rate_str(char *buf, size_t cap, double bps) {
    static const char *units[] = {"B/s", "KiB/s", "MiB/s", "GiB/s"};
    double v = bps;
    size_t i = 0;
    while (v >= 1024 && i < 3) {
        v /= 1024;
        i++;
    }
    if (i == 0) return fmtb(buf, cap, "%s %s", zd(v, 0), units[0]);
    if (v < 10) return fmtb(buf, cap, "%s %s", zd(v, 2), units[i]);
    if (v < 100) return fmtb(buf, cap, "%s %s", zd(v, 1), units[i]);
    return fmtb(buf, cap, "%s %s", zd(v, 0), units[i]);
}

double nice_rate(double max) {
    double unit = 1024;
    while (max >= unit * 512 && unit < (double)(1ull << 40)) unit *= 1024;
    return nice_top(fmax(max, 1024) / unit) * unit;
}

const char *mbps(char *buf, size_t cap, double bps) {
    double m = bps * 8 / 1e6;
    if (m < 10) return fmtb(buf, cap, "%s Mbps", zd(m, 2));
    if (m < 1000) return fmtb(buf, cap, "%s Mbps", zd(m, 1));
    return fmtb(buf, cap, "%s Gbps", zd(m / 1000, 2));
}

static const char *mib(char *buf, size_t cap, double v) { return human(buf, cap, v * 1048576, ""); }

const char *uptime_str(char *buf, size_t cap, long long secs) {
    if (secs < 0) return "";
    long long d = secs / 86400, h = secs % 86400 / 3600, m = secs % 3600 / 60;
    if (d > 0) return fmtb(buf, cap, "up %lldd %02lld:%02lld", d, h, m);
    return fmtb(buf, cap, "up %02lld:%02lld", h, m);
}

static const char *pctf(char *buf, size_t cap, double v) { return fmtb(buf, cap, "%s%%", zd(v, 0)); }

/* ------------------------------------------------------------ GPU rows */

typedef struct {
    char label[8];
    char pfx[9];
    double util, used, total, temp, watts;
    size_t gi;
    gkind_t kind;
} gpurow_t;

static size_t gpu_rows(app_t *app, gpurow_t *out) {
    gpudesc_t gd[MAX_GPUS];
    size_t ng = app_gpus(app, gd);
    dir_t *d = &app->dir;
    size_t n = 0;
    for (size_t gi = 0; gi < ng; gi++) {
        const char *pre = gd[gi].prefix;
        char k[32];
        gpurow_t row;
        memset(&row, 0, sizeof row);
        if (ng > 1) fmtb(row.label, sizeof row.label, "GPU%zu", gi);
        else snprintf(row.label, sizeof row.label, "GPU");
        row.gi = gi;
        row.util = dir_get(d, fmtb(k, sizeof k, "%s.u", pre));
        switch (gd[gi].kind) {
        case GK_NVIDIA:
            row.used = dir_get(d, fmtb(k, sizeof k, "%s.mem", pre));
            row.total = dir_get(d, fmtb(k, sizeof k, "%s.memt", pre));
            row.temp = dir_get(d, fmtb(k, sizeof k, "%s.t", pre));
            row.watts = dir_get(d, fmtb(k, sizeof k, "%s.pw", pre));
            break;
        case GK_AMD:
            row.used = dir_get(d, fmtb(k, sizeof k, "%s.vram", pre));
            row.total = dir_get(d, fmtb(k, sizeof k, "%s.vramt", pre));
            row.temp = dir_get(d, "t.agpu");
            if (is_nil(row.temp)) row.temp = dir_get(d, fmtb(k, sizeof k, "%s.t", pre));
            row.watts = dir_get(d, "p.apu.gfx");
            if (is_nil(row.watts)) row.watts = dir_get(d, fmtb(k, sizeof k, "%s.pw", pre));
            break;
        case GK_APPLE:
            row.used = dir_get(d, fmtb(k, sizeof k, "%s.mem", pre));
            row.total = dir_get(d, fmtb(k, sizeof k, "%s.memt", pre));
            row.temp = dir_get(d, fmtb(k, sizeof k, "%s.t", pre));
            row.watts = dir_get(d, "p.gpu");
            break;
        }
        row.kind = gd[gi].kind;
        memcpy(row.pfx, gd[gi].prefix, sizeof row.pfx); /* both char[9] */
        out[n++] = row;
    }
    return n;
}

/* "LBL ■■■■■■ 31% ⣀⣤⣶ right" */
static void meter_line(reg_t g, const char *label, double pct, src_t hist, double top, const char *right) {
    size_t w = g.r.w;
    g_text(g, 0, 0, label, bold);
    size_t lw = ulen(label) + 1;
    size_t rw = ulen(right);
    size_t room = subz(w, lw + 5 + 1 + rw);
    size_t spark = hist.kind != SRC_NONE && room >= 20 ? room / 3 : 0;
    size_t mw = subz(room, spark > 0 ? spark + 1 : 0);
    if (mw > 0) g_meter_g(g, lw, 0, mw, pct, T->used);
    char pb[16];
    g_text_r(g, lw + mw + 5, 0, has(pct) ? pctf(pb, sizeof pb, pct) : "n/a", pct_style(pct));
    if (spark > 0) {
        gopts_t o = go_mini(top, T->used);
        g_graph(g, lw + mw + 6, 0, spark, 1, &hist, &o);
    }
    g_text_r(g, w, 0, right, plain);
}

static double cpu_watts(app_t *app) {
    dir_t *d = &app->dir;
    double v = dir_get(d, "p.pkg");
    if (has(v)) return v;
    v = dir_get(d, "p.apu.cpu");
    if (has(v)) return v;
    if (has(dir_get(d, "p.sys")) || has(dir_get(d, "p.gpu"))) return dir_get(d, "p.cpu");
    return nil();
}

/* "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W" */
static void cpu_line(app_t *app, reg_t g) {
    dir_t *d = &app->dir;
    size_t w = g.r.w;
    double cpu = dir_get(d, "cpu"), temp = dir_get(d, "t.cpu");
    char tb[24] = "", wb[16] = "";
    if (has(temp)) fmtb(tb, sizeof tb, "%s°C", zd(temp, 0));
    double cw = cpu_watts(app);
    if (has(cw)) watts_str(wb, sizeof wb, cw);
    size_t right = 5;
    if (tb[0]) right += 1 + ulen(tb);
    if (wb[0]) right += 1 + ulen(wb);
    size_t spark = has(temp) && w >= 4 + right + 16 ? 5 : 0;
    size_t mw = subz(w, 4 + right + (spark > 0 ? spark + 1 : 0));
    g_text(g, 0, 0, "CPU", bold);
    if (mw > 0) g_meter(g, 4, 0, mw, cpu);
    size_t x = 4 + mw;
    char pb[16];
    g_text_r(g, x + 5, 0, has(cpu) ? pctf(pb, sizeof pb, cpu) : "", pct_style(cpu));
    x += 5;
    if (spark > 0) {
        src_t s = track(app, "t.cpu");
        gopts_t o = go_mini(100, T->temp);
        g_graph(g, x + 1, 0, spark, 1, &s, &o);
        x += spark + 1;
    }
    if (tb[0]) {
        x += 1;
        x += g_text(g, x, 0, tb, temp_style(temp));
    }
    if (wb[0] && x + 1 + ulen(wb) <= w) g_text(g, x + 1, 0, wb, plain);
}

/* "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W" */
static void gpu_line(app_t *app, reg_t g, const gpurow_t *row) {
    size_t w = g.r.w;
    char mb[40] = "", b1[16], b2[16], tb[24] = "", wb[16] = "";
    if (has(row->used) && has(row->total))
        fmtb(mb, sizeof mb, "%s/%s", mib(b1, sizeof b1, row->used), mib(b2, sizeof b2, row->total));
    if (has(row->temp)) fmtb(tb, sizeof tb, "%s°C", zd(row->temp, 0));
    if (has(row->watts)) watts_str(wb, sizeof wb, row->watts);
    size_t lw = maxz(4, ulen(row->label) + 1);
    size_t lens[5] = {6, ulen(mb), 6, ulen(tb), ulen(wb)};
    if (!mb[0]) lens[1] = 0;
    if (is_nil(row->temp)) lens[2] = 0;
    size_t right = 5;
    for (size_t i = 0; i < 5; i++)
        if (lens[i] > 0) right += 1 + lens[i];
    size_t k = 5;
    while (k > 0 && lw + 8 + right > w) {
        k--;
        if (lens[k] > 0) right -= 1 + lens[k];
        lens[k] = 0;
    }
    size_t mw = subz(w, lw + right);
    g_text(g, 0, 0, row->label, bold);
    if (mw > 0) g_meter(g, lw, 0, mw, row->util);
    size_t x = lw + mw;
    char pb[16];
    g_text_r(g, x + 5, 0, has(row->util) ? pctf(pb, sizeof pb, row->util) : "", pct_style(row->util));
    x += 5;
    if (lens[0] > 0) {
        src_t s = pick(app, &app->h_gpu[row->gi], app->z.gpu[row->gi]);
        gopts_t o = go_mini(100, T->cpu);
        g_graph(g, x + 1, 0, 5, 1, &s, &o);
        x += 6;
    }
    if (lens[1] > 0) {
        x += 1;
        x += g_text(g, x, 0, mb, plain);
    }
    if (lens[2] > 0) {
        char tn[32];
        src_t s = track(app, fmtb(tn, sizeof tn, "%s.t", row->pfx));
        gopts_t o = go_mini(100, T->temp);
        g_graph(g, x + 1, 0, 5, 1, &s, &o);
        x += 6;
    }
    if (lens[3] > 0) {
        x += 1;
        x += g_text(g, x, 0, tb, temp_style(row->temp));
    }
    if (lens[4] > 0) {
        x += 1;
        x += g_text(g, x, 0, wb, plain);
    }
}

/* "Load avg: 9.32 9.42 9.36" */
static void load_line(app_t *app, reg_t g, bool right) {
    dir_t *d = &app->dir;
    double l1 = dir_get(d, "load1");
    if (is_nil(l1)) return;
    char lb[64];
    double l5 = dir_get(d, "load5");
    const char *t = has(l5) ? fmtb(lb, sizeof lb, "%s %s %s", zd(l1, 2), zd(l5, 2), zd(or_else(dir_get(d, "load15"), 0), 2))
                            : fmtb(lb, sizeof lb, "%s", zd(l1, 2));
    double nc = or_else(info_num(&app->info, "cores"), 1);
    size_t x0 = right ? subz(g.r.w, 10 + ulen(t)) : 0;
    size_t x = x0 + g_text(g, x0, 0, "Load avg: ", plain);
    g_text(g, x, 0, t, pct_style(100 * l1 / fmax(nc, 1)));
}

/* ------------------------------------------------------------ cpu box */

static size_t count_cores(app_t *app) {
    size_t n = 0;
    for (; n < 512; n++) {
        char nb[32];
        snprintf(nb, sizeof nb, "c.%zu", n);
        if (!dir_has(&app->dir, nb)) break;
    }
    return n;
}

/* cores.e clamped to the cores shown (Zig 4b59f09 casts it unchecked) */
static bool e_break(app_t *app, size_t nc, size_t *brk) {
    double e = info_num(&app->info, "cores.e");
    if (is_nil(e)) return false;
    *brk = e <= 0 ? 0 : e >= (double)nc ? nc : (size_t)e;
    return true;
}

/* "E 36% P 27% · max c2 57% · 3 of 12 ≥90%" */
static const char *core_summary(app_t *app, char *buf, size_t cap, size_t nc) {
    if (nc == 0) return "";
    dir_t *d = &app->dir;
    size_t top = 0, hot = 0;
    double topv = -1;
    for (size_t i = 0; i < nc; i++) {
        char nb[32];
        snprintf(nb, sizeof nb, "c.%zu", i);
        double v = or_else(dir_get(d, nb), 0);
        if (v > topv) {
            topv = v;
            top = i;
        }
        if (v >= 90) hot++;
    }
    char eb[40] = "", hb[32] = "";
    double e = dir_get(d, "cpu.e"), pp = dir_get(d, "cpu.p");
    if (has(e) && has(pp)) fmtb(eb, sizeof eb, "E %s%% P %s%% · ", zd(e, 0), zd(pp, 0));
    if (hot > 0) fmtb(hb, sizeof hb, " · %zu of %zu ≥90%%", hot, nc);
    return fmtb(buf, cap, "%smax c%zu %s%%%s", eb, top, zd(topv, 0), hb);
}

static size_t core_number_rows(app_t *app, size_t nc, size_t w) {
    size_t rows = 1, x = 0, brk = 0;
    bool hb = e_break(app, nc, &brk);
    for (size_t i = 0; i < nc; i++) {
        char nb[32];
        snprintf(nb, sizeof nb, "c.%zu", i);
        double v = or_else(dir_get(&app->dir, nb), 0);
        size_t len = v >= 99.5 ? 3 : v >= 9.5 ? 2 : 1;
        size_t need = (x > 0 ? 1 : 0) + (hb && brk == i && i > 0 ? 2 : 0) + len;
        if (x > 0 && x + need > w) {
            rows++;
            x = 0;
        }
        x += need;
    }
    return nc == 0 ? 0 : rows;
}

static size_t core_numbers(app_t *app, reg_t g, size_t nc) {
    if (nc == 0) return 0;
    size_t x = 0, y = 0, brk = 0;
    bool hb = e_break(app, nc, &brk);
    for (size_t i = 0; i < nc; i++) {
        char nb[32];
        snprintf(nb, sizeof nb, "c.%zu", i);
        double v = dir_get(&app->dir, nb);
        double c = fmax(0, fmin(or_else(v, 0), 100));
        const char *t = zd(c, 0);
        bool sep = hb && brk == i && i > 0;
        size_t need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + strlen(t);
        if (x > 0 && x + need > g.r.w) {
            y++;
            x = 0;
        }
        if (y >= g.r.h) return y;
        if (x > 0) x += 1;
        if (sep) {
            g_put(g, x, y, 0x2502, plain);
            x += 2;
        }
        x += g_text(g, x, y, t, pct_style(v));
    }
    return y + 1;
}

static bool has_detail(app_t *app, const gpurow_t *row) {
    dir_t *d = &app->dir;
    char k[32];
    const char *pre = row->pfx;
    switch (row->kind) {
    case GK_NVIDIA:
        return dir_has(d, fmtb(k, sizeof k, "%s.sm", pre)) || dir_has(d, fmtb(k, sizeof k, "%s.pl", pre));
    case GK_AMD:
        return dir_has(d, fmtb(k, sizeof k, "%s.gttt", pre)) || dir_has(d, fmtb(k, sizeof k, "%s.pl", pre));
    default: return dir_has(d, fmtb(k, sizeof k, "%s.pl", pre));
    }
}

static bool gpu_detail(app_t *app, reg_t g, const gpurow_t *row) {
    dir_t *d = &app->dir;
    const char *pre = row->pfx;
    char k[32];
    const char *parts[4];
    size_t np = 0;
    bool warn = false;
    char cb[48], pb[40], sb[40];
    if (row->kind == GK_NVIDIA) {
        double clk = dir_get(d, fmtb(k, sizeof k, "%s.sm", pre));
        if (has(clk)) {
            double v = dir_get(d, fmtb(k, sizeof k, "%s.thr", pre));
            /* Zig 4b59f09: @intFromFloat(@max(0, v)) panics above u32 */
            uint32_t thr = is_nil(v) || !(v > 0) ? 0 : v >= 4294967295.0 ? UINT32_MAX : (uint32_t)v;
            const char *why = (thr & 0x20) || (thr & 0x40) ? " · thermal throttle" : (thr & 0x4) ? " · power cap" : "";
            if (why[0]) warn = true;
            parts[np++] = fmtb(cb, sizeof cb, "%s MHz%s", zd(clk, 0), why);
        }
    }
    if (has(row->watts)) {
        double l = dir_get(d, fmtb(k, sizeof k, "%s.pl", pre));
        if (has(l) && l > 0) {
            char wb[16];
            parts[np++] =
                fmtb(pb, sizeof pb, "%s of %sW (%s%%)", watts_str(wb, sizeof wb, row->watts), zd(l, 0), zd(100 * row->watts / l, 0));
        }
    }
    if (row->kind == GK_AMD) {
        double u = dir_get(d, fmtb(k, sizeof k, "%s.gtt", pre));
        double t = dir_get(d, fmtb(k, sizeof k, "%s.gttt", pre));
        if (has(u) && has(t) && t > 0) {
            char b1[16], b2[16];
            parts[np++] = fmtb(sb, sizeof sb, "shared %s/%s", mib(b1, sizeof b1, u), mib(b2, sizeof b2, t));
        }
    }
    if (np == 0) return false;
    size_t x = 4;
    for (size_t i = 0; i < np; i++) {
        size_t sep = i > 0 ? 3 : 0;
        if (x + sep + ulen(parts[i]) > g.r.w) break;
        if (i > 0) x += g_text(g, x, 0, " · ", gtext());
        x += g_text(g, x, 0, parts[i], warn && i == 0 ? warn_st() : gtext());
    }
    return true;
}

static void uptime_label(app_t *app, reg_t g) {
    if (!btheme_opts.uptime) return;
    double boot = info_num(&app->info, "boot");
    if (is_nil(boot)) return;
    size_t w = g.r.w, h = g.r.h;
    int64_t now = app->last_t > 0 ? app->last_t : now_s();
    /* Zig: @intFromFloat(boot) and the subtraction overflow (panic) on
     * extreme remote values; saturated here */
    int64_t b = f2i(trunc(boot));
    int64_t up = sat_add(now, b == INT64_MIN ? INT64_MAX : -b);
    char ub[32], u[40];
    fmtb(u, sizeof u, " %s", uptime_str(ub, sizeof ub, up));
    if (h >= 3 && w > ulen(u) + 2) g_text(g, 0, h - 1, u, gtext());
}

/* btop's CPU graph: CPU upward; below, the GPU totals downward on GPU
 * hosts, or the CPU again (cpu_invert_lower), or nothing (single graph). */
static void cpu_graph(app_t *app, reg_t g, size_t ng) {
    size_t w = g.r.w, h = g.r.h;
    if (w == 0 || h == 0) return;
    src_t cpu_src = pick(app, &app->h_cpu, app->z.cpu);
    grad_t grad = T->cpu;
    if (btheme_opts.single_graph || h < 4) {
        gopts_t o = go_main(100, grad, false);
        g_graph(g, 0, 0, w, h, &cpu_src, &o);
        uptime_label(app, g);
        return;
    }
    gpudesc_t gd[MAX_GPUS];
    size_t ngd = app_gpus(app, gd);
    src_t subs[8];
    size_t ns = 0;
    for (size_t gi = 0; gi < minz(ng, ngd); gi++) {
        if (ns == 8) continue;
        subs[ns++] = pick(app, &app->h_gpu[gi], app->z.gpu[gi]);
    }
    if (ns > 0) {
        size_t up = (h - 1) / 2, dn = h - 1 - up;
        gopts_t o = go_main(100, grad, false);
        g_graph(g, 0, 0, w, up, &cpu_src, &o);
        for (size_t x = 0; x < w; x++) g_put(g, x, up, 0x2500, div_st());
        const char *lbl = "total ▲▼ gpu-totals";
        size_t lx = subz(w, ulen(lbl)) / 2;
        if (w > ulen(lbl) + 2) g_text(g, lx, up, lbl, gtext());
        src_t ms = {SRC_MAX, 0, 0, 0, subs, ns};
        gopts_t o2 = go_main(100, grad, btheme_opts.invert_lower);
        g_graph(g, 0, up + 1, w, dn, &ms, &o2);
        uptime_label(app, g);
        return;
    }
    size_t up = (h + 1) / 2;
    gopts_t o = go_main(100, grad, false);
    g_graph(g, 0, 0, w, up, &cpu_src, &o);
    gopts_t o2 = go_main(100, grad, btheme_opts.invert_lower);
    g_graph(g, 0, up, w, h - up, &cpu_src, &o2);
    uptime_label(app, g);
}

/* "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C" */
static void core_entry(app_t *app, reg_t g, size_t i, size_t lw, size_t gw, bool temp_on) {
    char nb[32], lb[32];
    g_text(g, 0, 0, fmtb(lb, sizeof lb, "C%zu", i), bold);
    size_t x = lw + 1;
    snprintf(nb, sizeof nb, "c.%zu", i);
    if (gw > 0) {
        src_t s = track(app, nb);
        gopts_t o = go_mini(100, T->cpu);
        g_graph(g, x, 0, gw, 1, &s, &o);
        x += gw;
    }
    double v = dir_get(&app->dir, nb);
    char pb[16];
    g_text_r(g, x + 5, 0, has(v) ? pctf(pb, sizeof pb, v) : "", pct_style(v));
    x += 5;
    if (temp_on) {
        char tn[32];
        snprintf(tn, sizeof tn, "t.c.%zu", i);
        if (x + 6 <= g.r.w) {
            src_t s = track(app, tn);
            gopts_t o = go_mini(100, T->temp);
            g_graph(g, x + 1, 0, 5, 1, &s, &o);
        }
        x += 6;
        double t = dir_get(&app->dir, tn);
        if (has(t)) {
            char tb[24];
            g_text_r(g, minz(g.r.w, x + 6), 0, fmtb(tb, sizeof tb, "%s°C", zd(t, 0)), temp_style(t));
        }
    }
}

static void cpu_box(app_t *app, rect_t r, bool narrow) {
    screen_t *s = &app->scr;
    dir_t *d = &app->dir;
    ink_t col = T->cpu_box;
    reg_t in = box(s, r, col, "", "cpu");
    if (in.r.w == 0 || in.r.h == 0) return;
    {
        /* host (and cache age), clock, then from the right the interval/zoom
         * control, battery and total power */
        const size_t hx = 9;
        char cb[48];
        const char *cl = app_cached_label(app, cb, sizeof cb);
        const char *host = app_host_name(app);
        seg_t hs[2] = {SEG(host, title_st()), SEG(cl, gtext())};
        size_t host_w = tag_width(hs, 2);
        /* the right-hand tags may squeeze the host name down to 6 columns */
        size_t x = hx + minz(host_w, 6);
        /* right to left by priority: interval, battery (its meter goes first
         * when short of room), power; the centred clock only takes what is
         * left, so narrow windows keep the battery */
        char zb[24];
        const char *zl = app_zoomed(app) ? fmtb(zb, sizeof zb, "zoom %s", mode_name[app->mode])
                                         : fmtb(zb, sizeof zb, "%us", app->interval_s);
        size_t end = r.w - 1;
        seg_t zs = SEG(zl, title_st());
        end = subz(end, tag_r(s, r, end, 0, col, &zs, 1, false));
        double b = dir_get(d, "batt");
        if (btheme_opts.battery && has(b)) {
            char bb[32];
            bool charging = or_else(dir_get(d, "ac"), 0) > 0;
            const char *sym = b >= 99.5 && charging ? "■" : charging ? "▲" : "▼";
            const char *bt = fmtb(bb, sizeof bb, "BAT%s %s%% ", sym, zd(b, 0));
            size_t mw = 10;
            seg_t bs = SEG(bt, title_st());
            seg_t bshort = {bt, strlen(bt) ? strlen(bt) - 1 : 0, title_st()};
            size_t full = tag_width(&bs, 1) + mw;
            size_t shortw = tag_width(&bshort, 1);
            if (end > x + full + 1) {
                size_t bx = end - full;
                tag(s, r, bx, 0, col, &bs, 1, false);
                reg_t g = {s, r};
                size_t mx = bx + 1 + ulen(bt);
                g_put(g, mx + mw, 0, 0x250C, st(col));
                mopts_t mo = {T->cpu, T->meter_bg, true};
                graph_meter(s, r.x + mx, r.y, mw, b, &mo);
                end = bx;
            } else if (end > x + shortw + 1) {
                end = subz(end, tag_r(s, r, end, 0, col, &bshort, 1, false));
            } else {
                /* skinny: "■100%" */
                char tb2[16];
                const char *tiny = fmtb(tb2, sizeof tb2, "%s%s%%", sym, zd(b, 0));
                seg_t ts = SEG(tiny, title_st());
                if (end > x + ulen(tiny) + 3) end = subz(end, tag_r(s, r, end, 0, col, &ts, 1, false));
            }
        }
        look_t l = look_dir(&app->dir);
        double tw = power_of(&app->info, &l).total;
        if (has(tw)) {
            char pb[24], wb[16];
            const char *t = fmtb(pb, sizeof pb, "↯%s", watts_str(wb, sizeof wb, tw));
            seg_t ps = SEG(t, warn_st());
            /* power does not squeeze the host name (only the battery may) */
            if (end > hx + host_w + ulen(t) + 3) end = subz(end, tag_r(s, r, end, 0, col, &ps, 1, false));
        }
        /* host, truncated to the room the right-hand tags left */
        {
            size_t room = subz(end, hx + 1);
            x = hx;
            if (host_w <= room) {
                x += tag(s, r, hx, 0, col, hs, 2, false);
            } else if (room >= 5) {
                seg_t cut = {host, ucut(host, strlen(host), room - 2), title_st()};
                x += tag(s, r, hx, 0, col, &cut, 1, false);
            }
        }
        char clock[16];
        local_hms(app->last_t > 0 ? app->last_t : now_s(), clock, sizeof clock);
        size_t cw = ulen(clock) + 2;
        size_t cx = subz(r.w, cw) / 2;
        seg_t cs = SEG(clock, title_st());
        if (cx > x + 1 && cx + cw + 1 < end) tag(s, r, cx, 0, col, &cs, 1, false);
    }
    if (app_zoomed(app)) {
        char tb1[32], tb2[32], zb[80], tier[9];
        fmt_local(tb1, sizeof tb1, app->z.start);
        fmt_local(tb2, sizeof tb2, app->z.end);
        memcpy(tier, app->z.tier, app->z.tier_len);
        tier[app->z.tier_len] = 0;
        const char *zl = fmtb(zb, sizeof zb, "%s → %s (%s)", strlen(tb1) > 5 ? tb1 + 5 : "", strlen(tb2) > 5 ? tb2 + 5 : "", tier);
        seg_t zs = SEG(zl, warn_st());
        if (!bare) tag(s, r, 2, r.h - 1, col, &zs, 1, true);
    }
    size_t nc = count_cores(app);
    gpurow_t gr[MAX_GPUS];
    size_t ng = gpu_rows(app, gr);
    bool has_load = dir_has(d, "load1");

    if (narrow) {
        size_t w = in.r.w;
        size_t num_rows = core_number_rows(app, nc, w);
        size_t nd = 0;
        for (size_t i = 0; i < ng; i++)
            if (has_detail(app, &gr[i])) nd++;
        size_t ndet = nd > 0 && in.r.h >= 1 + num_rows + ng + nd + (has_load ? 1 : 0) + 4 ? 1 : 0;
        size_t lines = 1 + num_rows + ng + ndet * nd + (has_load ? 1 : 0);
        bool summary_on = nc > 0 && in.r.h >= lines + 4;
        if (summary_on) lines++;
        size_t gh = in.r.h > lines + 1 ? in.r.h - lines : 1;
        cpu_graph(app, g_sub(in, 0, 0, w, gh), ng);
        size_t y = gh;
        if (y < in.r.h) {
            cpu_line(app, g_sub(in, 0, y, w, 1));
            y++;
        }
        if (y < in.r.h) y += core_numbers(app, g_sub(in, 0, y, w, in.r.h - y), nc);
        if (summary_on && y < in.r.h) {
            char sb[128];
            g_text(in, 0, y, core_summary(app, sb, sizeof sb, nc), gtext());
            y++;
        }
        for (size_t i = 0; i < ng; i++) {
            if (y >= in.r.h) break;
            gpu_line(app, g_sub(in, 0, y, w, 1), &gr[i]);
            y++;
            if (ndet == 1 && y < in.r.h && gpu_detail(app, g_sub(in, 0, y, w, 1), &gr[i])) y++;
        }
        if (has_load && y < in.r.h) load_line(app, g_sub(in, 0, y, w, 1), false);
        return;
    }

    char lwb[16];
    snprintf(lwb, sizeof lwb, "C%zu", subz(nc, 1));
    size_t lw = maxz(3, ulen(lwb));
    size_t base_rows = 1 + ng + (has_load ? 1 : 0);
    size_t ndet_rows = 0;
    for (size_t i = 0; i < ng; i++)
        if (has_detail(app, &gr[i])) ndet_rows++;
    size_t det = ndet_rows > 0 && in.r.h >= 2 + base_rows + ndet_rows + (nc + 1) / 2 ? 1 : 0;
    size_t fixed_rows = base_rows + det * ndet_rows;
    size_t avail_rows = subz(in.r.h, 2 + fixed_rows);
    size_t cols = nc >= 4 ? 2 : 1;
    while (avail_rows > 0 && cols * avail_rows < nc) cols++;
    size_t core_rows = nc == 0 ? 0 : minz(avail_rows, (nc + cols - 1) / cols);
    bool temp_on = btheme_opts.coretemp && dir_has(d, "t.c.0");
    size_t max_panel = in.r.w * 48 / 100;
    size_t temp_w = temp_on ? 1 + 5 + 6 : 0;
    size_t gw = temp_on ? 10 : 16;
    size_t ew = 0, panel_w = 0;
    for (;;) {
        ew = lw + 1 + gw + 5 + temp_w;
        panel_w = cols * ew + (cols - 1) + 2;
        if (panel_w <= max_panel || gw == 0) break;
        gw--;
    }
    panel_w = minz(max_panel, maxz(panel_w, 44));
    ew = subz(panel_w, 2 + (cols - 1)) / cols;
    gw = subz(ew, lw + 1 + 5 + temp_w);
    size_t panel_h = minz(in.r.h, 2 + core_rows + fixed_rows);
    size_t graph_w = subz(in.r.w, panel_w);
    cpu_graph(app, g_sub(in, 0, 0, graph_w, in.r.h), ng);
    rect_t pr = {in.r.x + graph_w, in.r.y + (in.r.h - panel_h) / 2, panel_w, panel_h};
    frame(s, pr, T->div_line);
    reg_t pin = g_sub((reg_t){s, pr}, 1, 1, subz(pr.w, 2), subz(pr.h, 2));
    {
        const char *model = app_cpu_model(app);
        char fb[24] = "";
        double m = dir_get(d, "cpu.mhz");
        if (btheme_opts.cpu_freq && has(m)) {
            if (m >= 1000) fmtb(fb, sizeof fb, "%s GHz", zd(m / 1000, 1));
            else fmtb(fb, sizeof fb, "%s MHz", zd(m, 0));
        }
        size_t fw = fb[0] ? ulen(fb) + 3 : 0;
        size_t mlen = ucut(model, strlen(model), subz(pr.w, fw + 6));
        seg_t ms = {model, mlen, title_st()};
        tag(s, pr, 2, 0, T->div_line, &ms, 1, false);
        seg_t fs = SEG(fb, title_st());
        if (fb[0]) tag_r(s, pr, pr.w - 1, 0, T->div_line, &fs, 1, false);
        char sb[128];
        const char *sum = core_summary(app, sb, sizeof sb, nc);
        seg_t ss = SEG(sum, gtext());
        if (sum[0] && pr.h > 2) tag(s, pr, 2, pr.h - 1, T->div_line, &ss, 1, true);
    }
    if (pin.r.w == 0 || pin.r.h == 0) return;
    size_t y = 0;
    cpu_line(app, g_sub(pin, 0, y, pin.r.w, 1));
    y++;
    if (core_rows > 0) {
        for (size_t i = 0; i < nc; i++) {
            size_t c = i / core_rows, row = i % core_rows;
            if (c >= cols || y + row >= pin.r.h) continue;
            size_t x0 = c * (ew + 1);
            if (c > 0) g_put(pin, x0 - 1, y + row, 0x2502, div_st());
            core_entry(app, g_sub(pin, x0, y + row, ew, 1), i, lw, gw, temp_on);
        }
        y += core_rows;
    }
    if (has_load && y < pin.r.h) {
        load_line(app, g_sub(pin, 0, y, pin.r.w, 1), true);
        y++;
    }
    for (size_t i = 0; i < ng; i++) {
        if (y >= pin.r.h) break;
        gpu_line(app, g_sub(pin, 0, y, pin.r.w, 1), &gr[i]);
        y++;
        if (det == 1 && y < pin.r.h && gpu_detail(app, g_sub(pin, 0, y, pin.r.w, 1), &gr[i])) y++;
    }
}

/* ------------------------------------------------------------ power */

static void power_box(app_t *app, rect_t r, const power_t *pw) {
    screen_t *s = &app->scr;
    reg_t in = box(s, r, pwr_box_ink(), "", "power");
    if (in.r.w < 12 || in.r.h < 1) return;
    dir_t *d = &app->dir;
    char wb[16], lb[96];
    size_t x = g_text(in, 0, 0, "↯ ", warn_st());
    if (has(pw->total)) {
        x += g_text(in, x, 0, watts_str(wb, sizeof wb, pw->total), bold);
        x += g_text(in, x, 0, fmtb(lb, sizeof lb, " total · %s", pw->label), plain);
    } else x += g_text(in, x, 0, "total n/a", plain);
    double b = dir_get(d, "batt");
    if (has(b)) {
        char eb[32];
        const char *e = fmtb(eb, sizeof eb, "batt %s%%%s", zd(b, 0), or_else(dir_get(d, "ac"), 0) > 0 ? " AC" : "");
        if (x + 2 + ulen(e) <= in.r.w) g_text_r(in, in.r.w, 0, e, plain);
    }
    double price = info_num(&app->info, "price_per_kwh");
    bool has_cost = has(price) && (app_zoomed(app) || has(pw->total));
    bool has_note = pw->note[0] != 0;
    size_t tail = (has_cost ? 1 : 0) + (has_note ? 1 : 0);
    size_t parts_rows = minz(pw->n, subz(in.r.h, 1 + tail));
    size_t gh = subz(in.r.h, 1 + parts_rows + tail);
    size_t y = 1;
    if (gh > 0) {
        src_t src = pick(app, &app->h_watts, app->z.watts);
        double limits = 0;
        for (size_t i = 0; i < pw->n; i++) limits += or_else(pw->parts[i].limit, 0);
        double top = nice_top(fmax(fmax(src_max(&src, 2 * in.r.w), limits), 1));
        gopts_t o = go_main(top, T->cpu, false);
        g_graph(in, 0, y, in.r.w, gh, &src, &o);
        char tb[16];
        if (in.r.w > 10) g_text(in, 0, y, watts_str(tb, sizeof tb, top), plain);
        y += gh;
    }
    double ref = or_else(pw->total, 1);
    size_t lw = 4;
    for (size_t i = 0; i < pw->n; i++) {
        ref = fmax(ref, or_else(pw->parts[i].w, 0));
        lw = maxz(lw, strlen(pw->parts[i].label));
    }
    for (size_t i = 0; i < parts_rows; i++) {
        const ppart_t *pt = &pw->parts[i];
        reg_t g = g_sub(in, 0, y, in.r.w, 1);
        y++;
        g_text(g, 0, 0, pt->label, bold);
        if (is_nil(pt->w)) {
            g_text_r(g, g.r.w, 0, "n/a", plain);
            continue;
        }
        char rb[40], vb[16];
        const char *share;
        if (has(pt->limit)) share = fmtb(rb, sizeof rb, "%s of %sW", watts_str(vb, sizeof vb, pt->w), zd(pt->limit, 0));
        else if (has(pw->total))
            share = fmtb(rb, sizeof rb, "%s %s%%", watts_str(vb, sizeof vb, pt->w), zdw(100 * pt->w / ref, 0, 3, '>'));
        else share = watts_str(vb, sizeof vb, pt->w);
        size_t rw = ulen(share);
        if (g.r.w > lw + 1 + rw + 2) g_meter(g, lw + 1, 0, g.r.w - lw - 1 - rw - 1, 100 * pt->w / or_else(pt->limit, ref));
        g_text_r(g, g.r.w, 0, share, plain);
    }
    if (has_cost && y < in.r.h) {
        const char *cur = info_get(&app->info, "currency");
        if (!cur) cur = "$";
        char cb[128];
        if (app_zoomed(app))
            fmtb(cb, sizeof cb, "%s window: %s kWh = %s%s (%s%s/kWh)", mode_name[app->mode], zd(app->z.kwh, 2), cur,
                 zd(app->z.kwh * price, 2), cur, zd(price, 2));
        else {
            double t = pw->total;
            bool wall_known = !strcmp(pw->label, "whole Mac");
            double base = or_else(info_num(&app->info, "baseline_watts"), 30);
            double eff = or_else(info_num(&app->info, "psu_efficiency"), 0.9);
            double plug = dir_get(d, "p.wall");
            double wall = has(plug) ? plug : wall_known ? t : (t + base) / eff;
            fmtb(cb, sizeof cb, "%s%s/h · %s%s/day at %s%sW%s", cur, zd(wall / 1000 * price, 3), cur,
                 zd(wall * 24 / 1000 * price, 2), has(plug) || wall_known ? "" : "≈", zd(wall, 0),
                 has(plug) ? " wall" : wall_known ? "" : " wall est.");
        }
        g_text(in, 0, y, cb, plain);
        y++;
    }
    if (has_note && y < in.r.h) g_text(in, 0, y, pw->note, plain);
}

/* ------------------------------------------------------------ memory */

static void mem_inks(ink_t out[4]) {
    ink_t u = T->used.e, c = T->cached.e;
    out[0] = u;
    out[1] = T->available.e;
    out[2] = avg_ink(u, c);
    out[3] = T->cached.m;
}

static void stacked_graph(reg_t g, const src_t *srcs, size_t ns, const ink_t *inks, double top);

/* Braille stacked area chart: each sample stacks srcs from the bottom; a
 * cell takes the colour of the segment covering most of its dots. */
void btop_stacked_graph(screen_t *s, rect_t r, const src_t *srcs, size_t ns, const ink_t *inks, double top) {
    stacked_graph((reg_t){s, r}, srcs, ns, inks, top);
}
static void stacked_graph(reg_t g, const src_t *srcs, size_t ns, const ink_t *inks, double top) {
    size_t w = g.r.w, h = g.r.h;
    if (w == 0 || h == 0 || !(top > 0)) return;
    size_t n = 2 * w, dots = h * 4;
    size_t cum[2][5];
    for (size_t cx = 0; cx < w; cx++) {
        for (size_t sub = 0; sub < 2; sub++) {
            double acc = 0;
            cum[sub][0] = 0;
            for (size_t k = 0; k < ns; k++) {
                float x = src_at(&srcs[k], n, 2 * cx + sub);
                acc += isnan(x) ? 0 : (double)x;
                cum[sub][k + 1] = (size_t)round(fmax(0, fmin(acc / top, 1)) * (double)dots);
            }
        }
        for (size_t row = 0; row < h; row++) {
            size_t base = (h - 1 - row) * 4;
            unsigned fl = (unsigned)minz(4, subz(cum[0][ns], base));
            unsigned fr = (unsigned)minz(4, subz(cum[1][ns], base));
            style_t cs = plain;
            if (fl == 0 && fr == 0) {
                g_put(g, cx, row, ' ', cs);
                continue;
            }
            size_t best = 0, best_n = 0;
            for (size_t k = 0; k < ns; k++) {
                size_t cnt = 0;
                for (size_t sub = 0; sub < 2; sub++) {
                    size_t lo = maxz(cum[sub][k], base), hi = minz(cum[sub][k + 1], base + 4);
                    cnt += subz(hi, lo);
                }
                if (cnt > best_n) {
                    best_n = cnt;
                    best = k;
                }
            }
            cs.fg = inks[best];
            g_put(g, cx, row, graph_cell(fl, fr, false), cs);
        }
    }
}

static grad_t mem_grad(const char *series) {
    if (ends_with(series, ".avail")) return T->available;
    if (ends_with(series, ".cache")) return T->cached;
    if (ends_with(series, ".free")) return T->free;
    return T->used;
}

/* mem_graphs = "split": one labelled history per kind. */
static void mem_split(app_t *app, reg_t in, double total) {
    dir_t *d = &app->dir;
    const char *os = info_get(&app->info, "os");
    bool mac = os && !strcmp(os, "macos");
    static const char *mac_items[][2] = {
        {"App", "mem.app"}, {"Wired", "mem.wired"}, {"Compressed", "mem.comp"}, {"Cached", "mem.cache"}, {"Free", "mem.free"}};
    static const char *lin_items[][2] = {{"Used", "mem.app"},     {"Kernel", "mem.wired"}, {"Zram", "zram.mem"},
                                         {"Cached", "mem.cache"}, {"Free", "mem.free"},    {"Available", "mem.avail"}};
    const char *(*items)[2] = mac ? mac_items : lin_items;
    size_t k = mac ? 5 : 6;
    char b[16];
    g_text(in, 0, 0, "Total:", bold);
    g_text_r(in, in.r.w, 0, mib(b, sizeof b, total), bold);
    size_t rows = in.r.h - 1;
    size_t per = rows / k;
    for (size_t i = 0; i < k; i++) {
        const char *label = items[i][0], *series = items[i][1];
        double v = dir_get(d, series);
        double pct = has(v) ? 100 * v / fmax(total, 1) : nil();
        char vb[16], pb[16];
        const char *val = has(v) ? mib(vb, sizeof vb, v) : "-";
        const char *ptxt = has(pct) ? pctf(pb, sizeof pb, pct) : "";
        src_t src = track(app, series);
        if (per >= 2) {
            size_t y = 1 + i * per;
            char lb[16];
            size_t x = g_text(in, 0, y, fmtb(lb, sizeof lb, "%s:", label), plain);
            g_text_r(in, maxz(x + 5, 16), y, ptxt, pct_style(pct));
            g_text_r(in, in.r.w, y, val, plain);
            gopts_t o = go_main(total, mem_grad(series), false);
            g_graph(in, 0, y + 1, in.r.w, per - 1, &src, &o);
        } else {
            size_t y = 1 + i;
            if (y >= in.r.h) break;
            size_t lw = in.r.w >= 30 ? 12 : 6;
            char lb[16];
            fmtb(lb, sizeof lb, "%.*s:", (int)ucut(label, strlen(label), lw - 1), label);
            g_text(in, 0, y, lb, plain);
            g_text_r(in, lw + 4, y, ptxt, pct_style(pct));
            size_t vw = ulen(val), gx = lw + 5;
            if (in.r.w > gx + vw + 2) {
                gopts_t o = go_main(total, mem_grad(series), false);
                o.by_value = true;
                g_graph(in, gx, y, in.r.w - gx - vw - 1, 1, &src, &o);
            }
            g_text_r(in, in.r.w, y, val, plain);
        }
    }
}

static void mem_box(app_t *app, rect_t r) {
    screen_t *s = &app->scr;
    dir_t *d = &app->dir;
    reg_t in = box(s, r, T->mem_box, "", "mem");
    if (in.r.w < 8 || in.r.h == 0) return;
    double pm = dir_get(d, "psi.mem");
    if (has(pm) && pm >= 1) {
        char pb[96];
        if (!bare)
            border_text(s, r, 2, r.h - 1,
                        fmtb(pb, 64, " memory pressure %s%% stalled · io %s%% ", zd(pm, 0), zd(or_else(dir_get(d, "psi.io"), 0), 0)),
                        warn_st());
    }
    double total = dir_get(d, "mem.total");
    if (is_nil(total)) {
        g_text(in, 0, 0, "no memory data", plain);
        return;
    }
    if (app->mem_split) {
        mem_split(app, in, total);
        return;
    }
    ink_t inks[4];
    mem_inks(inks);
    const char *comp_name = dir_has(d, "mem.comp") ? "mem.comp" : dir_has(d, "zram.mem") ? "zram.mem" : NULL;
    double v[4] = {or_else(dir_get(d, "mem.app"), 0), or_else(dir_get(d, "mem.wired"), 0),
                   comp_name ? or_else(dir_get(d, comp_name), 0) : 0, 0};
    double fr = or_else(dir_get(d, "mem.free"), 0);
    double rest = fmax(0, total - v[0] - v[1] - v[2] - fr);
    v[3] = fmin(or_else(dir_get(d, "mem.cache"), rest), rest);
    double used = v[0] + v[1] + v[2];
    double pct = 100 * used / fmax(total, 1);
    char b1[16], b2[16], tb[40];
    const char *full = fmtb(tb, sizeof tb, "%s/%s", mib(b1, sizeof b1, used), mib(b2, sizeof b2, total));
    const char *right = in.r.w >= 4 + 6 + 5 + ulen(full) + 1 ? full : mib(b2, sizeof b2, used);
    g_text(in, 0, 0, "RAM", bold);
    size_t bw = subz(in.r.w, 4 + 5 + ulen(right) + 1);
    if (bw > 0) {
        double acc = 0;
        size_t drawn = 0;
        for (size_t k = 0; k < 4; k++) {
            if (k == 2 && !comp_name) continue;
            acc += v[k];
            size_t upto = (size_t)round(fmax(0, fmin(acc / total, 1)) * (double)bw);
            for (; drawn < upto; drawn++) g_put(in, 4 + drawn, 0, 0x25A0, st(inks[k]));
        }
        for (; drawn < bw; drawn++) g_put(in, 4 + drawn, 0, 0x25A0, st(T->meter_bg));
    }
    char pb[16];
    g_text_r(in, 4 + bw + 5, 0, pctf(pb, sizeof pb, pct), pct_style(pct));
    g_text_r(in, in.r.w, 0, right, plain);
    if (in.r.h < 2) return;
    size_t x = 0, ly = 1;
    const char *os = info_get(&app->info, "os");
    bool linux_ = os && !strcmp(os, "linux");
    static const char *names_mac[4] = {"app", "wired", "comp", "cache"};
    static const char *names_linux[4] = {"used", "kernel", "zram", "cache"};
    const char *const *names = linux_ ? names_linux : names_mac;
    double avail = dir_get(d, "mem.avail");
    for (size_t k = 0; k < 6; k++) {
        if (k == 2 && !comp_name) continue;
        if (k == 5 && (!linux_ || is_nil(avail))) continue;
        char hb[16], lb[32];
        const char *t = k < 4    ? fmtb(lb, sizeof lb, "%s %s", names[k], mib(hb, sizeof hb, v[k]))
                        : k == 4 ? fmtb(lb, sizeof lb, "free %s", mib(hb, sizeof hb, fr))
                                 : fmtb(lb, sizeof lb, "avail %s", mib(hb, sizeof hb, avail));
        style_t tst = k < 4 ? plain : st(T->free.m);
        size_t need = ulen(t) + (k < 4 ? 1 : 0);
        if (x > 0 && x + need > in.r.w) {
            if (ly + 1 >= subz(in.r.h, 1)) break;
            ly++;
            x = 0;
        }
        if (k < 4) x += g_text(in, x, ly, "■", st(inks[k]));
        x += g_text(in, x, ly, t, tst) + 1;
    }
    if (in.r.h < ly + 2) return;
    src_t srcs[4] = {track(app, "mem.app"), track(app, "mem.wired"), comp_name ? track(app, comp_name) : src_none(),
                     track(app, "mem.cache")};
    stacked_graph(g_sub(in, 0, ly + 1, in.r.w, in.r.h - ly - 1), srcs, 4, inks, total);
}

/* ------------------------------------------------------------ disks */

typedef enum { DE_FS, DE_SWAP, DE_BARE } dkind_t;
typedef struct {
    const char *label;
    size_t label_n;
    dkind_t kind;
    double size, used;
    src_t srcs[8];
    size_t nsrc;
    bool has_io;
    double rd, wr, util;
} dent_t;

static size_t dent_rows(const dent_t *e, size_t m) {
    switch (e->kind) {
    case DE_FS: return m;
    case DE_SWAP: return m == 4 ? 3 : m >= 2 ? 2 : 1;
    default: return m >= 2 ? 2 : 1;
    }
}

static src_t dent_src(const dent_t *e) { return (src_t){SRC_MAX, 0, 0, 0, e->srcs, e->nsrc}; }

/* " IO% ⣀⣀⣤⣶" (and with rates: "▼1M ▲2M 12%" at the end) */
static void io_line(reg_t g, size_t x0, const dent_t *e, bool rates) {
    size_t w = g.r.w;
    char tail[64] = "";
    if (rates) {
        char r1[16], r2[16], pb[16] = "";
        if (has(e->util)) fmtb(pb, sizeof pb, "%s%%", zdw(e->util, 0, 3, '>'));
        fmtb(tail, 48, "▼%s ▲%s %s", human(r1, sizeof r1, e->rd * 1024, ""), human(r2, sizeof r2, e->wr * 1024, ""), pb);
    }
    size_t tx = subz(w, ulen(tail));
    if (tail[0] && tx > x0 + 1) g_text_r(g, w, 0, tail, plain);
    g_text(g, x0 + 1, 0, "IO%", plain);
    size_t gx = x0 + 5;
    size_t gend = tail[0] ? subz(tx, 1) : subz(w, 1);
    if (gend > gx + 2) {
        src_t s = dent_src(e);
        gopts_t o = go_mini(100, T->cpu);
        g_graph(g, gx, 0, gend - gx, 1, &s, &o);
    }
}

static void disk_entry(reg_t g, const dent_t *e, size_t mode) {
    size_t w = g.r.w;
    size_t lw = minz(maxz(ulenn(e->label, e->label_n), 4), 12);
    double pct = e->size > 0 ? 100 * e->used / e->size : nil();
    char sb[16], ub[16], pb[16];
    size_t ln = minz(e->label_n, lw);
    size_t cut = ucut(e->label, e->label_n, lw);
    if (mode == 1) {
        g_textn(g, 0, 0, e->label, cut, title_st());
        if (e->kind == DE_BARE) {
            io_line(g, lw + 1, e, true);
            return;
        }
        char tb[40];
        const char *tail = fmtb(tb, sizeof tb, "%s/%s", mib(ub, sizeof ub, e->used), mib(sb, sizeof sb, e->size));
        size_t mx = lw + 1;
        size_t room = subz(w, mx + 5 + ulen(tail) + 1);
        if (room > 0) g_meter_g(g, mx, 0, room, pct, T->used);
        g_text_r(g, mx + room + 5, 0, has(pct) ? pctf(pb, sizeof pb, pct) : "", pct_style(pct));
        g_text_r(g, w, 0, tail, plain);
        return;
    }
    g_textn(g, 0, 0, e->label, cut, title_st());
    const char *size_s = e->kind == DE_BARE ? "" : mib(sb, sizeof sb, e->size);
    size_t x = ln;
    size_t end = subz(w, ulen(size_s) + 1);
    char rb[48] = "", r1[16], r2[16];
    if (e->has_io && btheme_opts.io_stat)
        fmtb(rb, sizeof rb, " ▼%s ▲%s ", human(r1, sizeof r1, e->rd * 1024, ""), human(r2, sizeof r2, e->wr * 1024, ""));
    size_t rx = subz(end, ulen(rb));
    for (; x < subz(w, ulen(size_s)); x++) g_put(g, x, 0, 0x2500, div_st());
    if (rb[0] && rx > lw + 2) g_text(g, rx, 0, rb, plain);
    if (size_s[0]) g_text_r(g, w, 0, size_s, plain);
    size_t y = 1;
    if ((mode >= 3 || e->kind == DE_BARE) && e->has_io && y < g.r.h) {
        io_line(g_sub(g, 0, y, w, 1), 0, e, false);
        y++;
    }
    if (e->kind == DE_BARE) return;
    size_t rows_left = subz(g.r.h, y);
    struct {
        const char *l;
        double v;
        grad_t grad;
    } fields[2] = {{"Used:", e->used, T->used}, {"Free:", fmax(0, e->size - e->used), T->free}};
    for (size_t i = 0; i < minz(rows_left, 2); i++) {
        double fp = e->size > 0 ? 100 * fields[i].v / e->size : nil();
        const char *vs = mib(ub, sizeof ub, fields[i].v);
        g_text(g, 1, y, fields[i].l, plain);
        g_text_r(g, 11, y, has(fp) ? pctf(pb, sizeof pb, fp) : "", pct_style(fp));
        size_t mx = 12;
        if (w > mx + ulen(vs) + 2) g_meter_g(g, mx, y, w - mx - ulen(vs) - 1, fp, fields[i].grad);
        g_text_r(g, w, y, vs, plain);
        y++;
    }
}

/* does the comma list contain dev? */
static bool list_has(const char *list, const char *dev, size_t dn) {
    const char *p = list;
    while (p) {
        const char *c = strchr(p, ',');
        size_t n = c ? (size_t)(c - p) : strlen(p);
        if (n == dn && !memcmp(p, dev, n)) return true;
        p = c ? c + 1 : NULL;
    }
    return false;
}

static void disk_box(app_t *app, rect_t r) {
    screen_t *s = &app->scr;
    dir_t *d = &app->dir;
    reg_t in = box(s, r, T->mem_box, "", "disks");
    if (in.r.w < 12 || in.r.h == 0) return;
    dent_t ents[24];
    size_t n = 0;
    const char *only_disk = NULL;
    size_t only_n = 0, ndisk = 0;
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k].p;
        size_t nl = strlen(name);
        if (starts_with(name, "d.") && ends_with(name, ".u") && nl >= 4) {
            ndisk++;
            only_disk = name + 2;
            only_n = nl - 4;
        }
    }
    if (ndisk != 1) only_disk = NULL;
    for (size_t k = 0; k < d->n; k++) {
        if (n + 2 >= 24) break;
        const char *name = d->names[k].p;
        size_t nl = strlen(name);
        if (!starts_with(name, "fs.") || !ends_with(name, ".size") || nl < 8) continue;
        dent_t e;
        memset(&e, 0, sizeof e);
        e.label = name + 3;
        e.label_n = nl - 8;
        e.kind = DE_FS;
        e.util = nil();
        char kb[96];
        e.size = or_else(dir_get(d, name), 0);
        e.used = or_else(dir_get(d, fmtb(kb, sizeof kb, "fs.%.*s.used", (int)e.label_n, e.label)), 0);
        const char *devs = info_get(&app->info, fmtb(kb, sizeof kb, "fs.%.*s.dev", (int)e.label_n, e.label));
        char only[256] = "";
        if (!devs) {
            if (only_disk && only_n < sizeof only) {
                memcpy(only, only_disk, only_n);
                only[only_n] = 0;
            }
            devs = only;
        }
        const char *p = devs;
        while (p) {
            const char *c = strchr(p, ',');
            size_t dn = c ? (size_t)(c - p) : strlen(p);
            if (dn > 0) {
                char nb[96];
                src_t src = track(app, fmtb(nb, sizeof nb, "d.%.*s.u", (int)dn, p));
                if (src.kind != SRC_NONE) {
                    if (e.nsrc < 8) e.srcs[e.nsrc++] = src;
                    e.has_io = true;
                    e.rd += or_else(dir_get(d, fmtb(nb, sizeof nb, "d.%.*s.r", (int)dn, p)), 0);
                    e.wr += or_else(dir_get(d, fmtb(nb, sizeof nb, "d.%.*s.w", (int)dn, p)), 0);
                }
            }
            p = c ? c + 1 : NULL;
        }
        ents[n++] = e;
    }
    double swap_total = or_else(dir_get(d, "swap.total"), 0);
    if (btheme_opts.swap_disk && swap_total > 0) {
        dent_t e;
        memset(&e, 0, sizeof e);
        e.label = "swap";
        e.label_n = 4;
        e.kind = DE_SWAP;
        e.size = swap_total;
        e.used = or_else(dir_get(d, "swap.used"), 0);
        e.util = nil();
        ents[n++] = e;
    }
    if (!only_disk)
        for (size_t k = 0; k < d->n; k++) {
            if (n == 24) break;
            const char *name = d->names[k].p;
            size_t nl = strlen(name);
            if (!starts_with(name, "d.") || !ends_with(name, ".u") || nl < 4) continue;
            const char *dev = name + 2;
            size_t dn = nl - 4;
            bool claimed = false;
            for (size_t i = 0; i < n; i++) {
                if (ents[i].kind != DE_FS) continue;
                char kb[96];
                const char *devs = info_get(&app->info, fmtb(kb, sizeof kb, "fs.%.*s.dev", (int)ents[i].label_n, ents[i].label));
                if (list_has(devs ? devs : "", dev, dn)) claimed = true;
            }
            if (claimed) continue;
            dent_t e;
            memset(&e, 0, sizeof e);
            e.label = dev;
            e.label_n = dn;
            e.kind = DE_BARE;
            e.has_io = true;
            e.srcs[0] = track(app, name);
            e.nsrc = 1;
            char nb[96];
            e.rd = or_else(dir_get(d, fmtb(nb, sizeof nb, "d.%.*s.r", (int)dn, dev)), 0);
            e.wr = or_else(dir_get(d, fmtb(nb, sizeof nb, "d.%.*s.w", (int)dn, dev)), 0);
            e.util = dir_get(d, name);
            ents[n++] = e;
        }
    if (n == 0) {
        g_text(in, 0, 0, "no filesystems", plain);
        return;
    }
    size_t mode = 4;
    for (; mode > 1; mode--) {
        size_t need = 0;
        for (size_t i = 0; i < n; i++) need += dent_rows(&ents[i], mode);
        if (need <= in.r.h) break;
    }
    size_t y = 0;
    for (size_t i = 0; i < n; i++) {
        if (y >= in.r.h) break;
        reg_t g = g_sub(in, 0, y, in.r.w, dent_rows(&ents[i], mode));
        y += dent_rows(&ents[i], mode);
        dent_t ec = ents[i];
        char mb[16];
        if (ec.kind != DE_SWAP) {
            ec.label = masked(mb, sizeof mb, 2, "disk", i + 1, ec.label);
            if (ec.label == mb) ec.label_n = strlen(mb);
        }
        disk_entry(g, &ec, mode);
    }
}

/* ------------------------------------------------------------ network */

static void net_info(reg_t g, size_t y, size_t rows, const char *arrow, ink_t col, double now, double top, double total,
                     bool zoomed) {
    if (rows == 0 || y >= g.r.h) return;
    char a[24], b[24], lb[64];
    g_text(g, 0, y, arrow, st(col));
    g_text(g, 2, y, fmtb(lb, sizeof lb, "%s (%s)", rate_str(a, sizeof a, now), mbps(b, sizeof b, now)), plain);
    if (rows > 1 && y + 1 < g.r.h) {
        char c1[24];
        g_text(g, 0, y + 1, arrow, st(col));
        g_text(g, 2, y + 1, zoomed ? "Peak:" : "Top:", plain);
        g_text_r(g, g.r.w, y + 1, rate_str(c1, sizeof c1, top), plain);
    }
    if (rows > 2 && y + 2 < g.r.h && has(total)) {
        char c2[24];
        g_text(g, 0, y + 2, arrow, st(col));
        g_text(g, 2, y + 2, "Total:", plain);
        g_text_r(g, g.r.w, y + 2, mib(c2, sizeof c2, total), plain);
    }
}

static bool phys_kind(const char *k) { return !strcmp(k, "ether") || !strcmp(k, "wifi"); }

static void net_box(app_t *app, rect_t r) {
    screen_t *s = &app->scr;
    dir_t *d = &app->dir;
    ink_t col = T->net_box;
    reg_t in = box(s, r, col, "", "net");
    if (in.r.w < 10 || in.r.h < 2) return;
    char best[256] = "";
    double best_tot = -1, rx_tot = nil(), tx_tot = nil();
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k].p;
        size_t nl = strlen(name);
        if (!starts_with(name, "n.") || !ends_with(name, ".rxtot") || nl < 8 || nl - 8 >= sizeof best) continue;
        char ifn[256];
        memcpy(ifn, name + 2, nl - 8);
        ifn[nl - 8] = 0;
        if (!phys_kind(app_iface_kind(app, ifn))) continue;
        char kb[96];
        double rt = or_else(dir_get(d, name), 0);
        double tt = or_else(dir_get(d, fmtb(kb, sizeof kb, "n.%s.txtot", ifn)), 0);
        rx_tot = or_else(rx_tot, 0) + rt;
        tx_tot = or_else(tx_tot, 0) + tt;
        if (rt + tt > best_tot) {
            best_tot = rt + tt;
            snprintf(best, sizeof best, "%s", ifn);
        }
    }
    if (!best[0])
        for (size_t k = 0; k < d->n; k++) {
            const char *name = d->names[k].p;
            size_t nl = strlen(name);
            if (!starts_with(name, "n.") || !ends_with(name, ".rx") || nl < 5 || nl - 5 >= sizeof best) continue;
            char ifn[256];
            memcpy(ifn, name + 2, nl - 5);
            ifn[nl - 5] = 0;
            if (phys_kind(app_iface_kind(app, ifn))) {
                snprintf(best, sizeof best, "%s", ifn);
                break;
            }
        }
    {
        seg_t ns = SEG("net", plain);
        size_t x = 2 + tag_width(&ns, 1);
        char kb[64];
        const char *ip = "";
        if (best[0] && g_privacy == 0) {
            const char *a = info_get(&app->info, fmtb(kb, sizeof kb, "addr.%s", best));
            if (a) ip = a;
        }
        seg_t is = SEG(ip, title_st());
        x += tag(s, r, x, 0, col, &is, 1, false);
        size_t end = r.w - 1;
        seg_t bs = SEG(best, title_st());
        if (g_privacy < 2) end = subz(end, tag_r(s, r, end, 0, col, &bs, 1, false));
        style_t sync_st = app->net_sync ? title_st() : inactive();
        seg_t ss[2] = {SEG("s", hi_st()), SEG("ync", sync_st)};
        if (end > x + 8) tag_r(s, r, end, 0, col, ss, 2, false);
    }
    {
        double ts_rx = nil(), ts_tx = nil();
        for (size_t k = 0; k < d->n; k++) {
            const char *name = d->names[k].p;
            size_t nl = strlen(name);
            if (!starts_with(name, "n.") || nl < 6) continue;
            bool is_rx = ends_with(name, ".rx");
            if (!is_rx && !ends_with(name, ".tx")) continue;
            char ifn[256];
            if (nl - 5 >= sizeof ifn) continue;
            memcpy(ifn, name + 2, nl - 5);
            ifn[nl - 5] = 0;
            if (strcmp(app_iface_kind(app, ifn), "tailscale") != 0) continue;
            double v = or_else(dir_get(d, name), 0) * 1024;
            if (is_rx) ts_rx = or_else(ts_rx, 0) + v;
            else ts_tx = or_else(ts_tx, 0) + v;
        }
        if (has(ts_rx) || has(ts_tx)) {
            char a1[24], a2[24], tl[80];
            const char *t = fmtb(tl, sizeof tl, "%s ▼%s ▲%s", vpn_label(), rate_str(a1, sizeof a1, or_else(ts_rx, 0)),
                                 rate_str(a2, sizeof a2, or_else(ts_tx, 0)));
            seg_t tsg = SEG(t, gtext());
            if (!bare) tag_r(s, r, r.w - 1, r.h - 1, col, &tsg, 1, true);
        }
    }
    look_t l = look_dir(&app->dir);
    derived_t der = app_derive(app, &l);
    bool zoomed = app_zoomed(app);
    src_t rx_src = pick(app, &app->h_rx, app->z.rx), tx_src = pick(app, &app->h_tx, app->z.tx);
    size_t ib_w = 27;
    bool side = in.r.w >= ib_w + 20 && in.r.h >= 6;
    size_t info_rows = side ? 0 : minz(2, subz(in.r.h, 2));
    size_t gw = side ? in.r.w - ib_w : in.r.w;
    size_t gh_total = in.r.h - info_rows;
    size_t up_h = (gh_total + 1) / 2, dn_h = gh_total - up_h;
    size_t n = 2 * gw;
    double rx_max = src_max(&rx_src, n), tx_max = src_max(&tx_src, n);
    double rtop = nice_rate(rx_max), ttop = nice_rate(tx_max);
    if (app->net_sync) {
        rtop = fmax(rtop, ttop);
        ttop = rtop;
    }
    gopts_t o1 = go_main(rtop, T->download, false), o2 = go_main(ttop, T->upload, true);
    g_graph(in, 0, 0, gw, up_h, &rx_src, &o1);
    g_graph(in, 0, up_h, gw, dn_h, &tx_src, &o2);
    char lb1[24], lb2[24];
    if (gw > 8) {
        g_text(in, 0, 0, human(lb1, sizeof lb1, rtop, ""), gtext());
        if (dn_h > 0) g_text(in, 0, gh_total - 1, human(lb2, sizeof lb2, ttop, ""), gtext());
    }
    double rx = or_else(der.rx, 0), tx = or_else(der.tx, 0);
    if (side) {
        size_t per = in.r.h >= 10 ? 3 : in.r.h >= 8 ? 2 : 1;
        size_t gap = in.r.h >= 2 * per + 3 ? 1 : 0;
        size_t bh = 2 * per + gap + 2;
        rect_t br = {in.r.x + gw, in.r.y + subz(in.r.h, bh) / 2, ib_w, minz(bh, in.r.h)};
        frame(s, br, T->div_line);
        seg_t dl = SEG("download", title_st()), ul = SEG("upload", title_st());
        tag(s, br, 2, 0, T->div_line, &dl, 1, false);
        tag(s, br, 2, br.h - 1, T->div_line, &ul, 1, true);
        reg_t g = g_sub((reg_t){s, br}, 1, 1, br.w - 2, subz(br.h, 2));
        net_info(g, 0, per, "▼", T->download.e, rx, rx_max, rx_tot, zoomed);
        net_info(g, per + gap, per, "▲", T->upload.e, tx, tx_max, tx_tot, zoomed);
    } else if (info_rows > 0) {
        char a[24], b[24], line[96];
        size_t y0 = gh_total;
        g_text(in, 0, y0, fmtb(line, sizeof line, "▼ %s  ▲ %s", rate_str(a, sizeof a, rx), rate_str(b, sizeof b, tx)), plain);
        if (info_rows > 1) {
            char c1[24], c2[24], line2[96];
            if (has(rx_tot))
                fmtb(line2, sizeof line2, "Total ▼ %s ▲ %s", mib(c1, sizeof c1, rx_tot), mib(c2, sizeof c2, or_else(tx_tot, 0)));
            else
                fmtb(line2, sizeof line2, "Top ▼ %s ▲ %s", rate_str(c1, sizeof c1, rx_max), rate_str(c2, sizeof c2, tx_max));
            g_text(in, 0, y0 + 1, line2, plain);
        }
    }
}

/* ------------------------------------------------------------ process box */
/* (panels.zig procBox / sensorsBox) */

static void g_cut(reg_t g, size_t x, size_t y, str_t s, size_t n, style_t sty) {
    g_textn(g, x, y, s.p, ucut(s.p, s.n, n), sty);
}

/* A byte rate for a column headed "/s": "1.2M", "0". */
static const char *prate(char *buf, size_t cap, double x) {
    if (x < 0.5) return "0";
    return human(buf, cap, x, "");
}

enum { COL_PID, COL_NAME, COL_USER, COL_CPU, COL_MEM, COL_DISK, COL_NET, COL_ENERGY };

static bool is_sort_col(int c, int k) {
    switch (k) {
    case PK_CPU: return c == COL_CPU;
    case PK_MEM: return c == COL_MEM;
    case PK_DISK: return c == COL_DISK;
    case PK_NET: return c == COL_NET;
    case PK_ENERGY: return c == COL_ENERGY;
    default: return false;
    }
}

/* Program name, then (privacy off, room left) its command line dimmed.
 * Privacy 1 hides command lines and users, 2 also program names. */
static void proc_name(reg_t in, size_t x, size_t y, size_t w, const prow_t *row, size_t i) {
    if (w < 2) return;
    char nb[32];
    str_t name;
    if (g_privacy >= 2) name = str_c(fmtb(nb, sizeof nb, "process %zu", i + 1));
    else if (row->name.n > 0) name = row->name;
    else name = str_c("?");
    size_t nw = minz(ulenn(name.p, name.n), w - 1);
    g_cut(in, x, y, name, nw, plain);
    if (g_privacy > 0 || row->args.n == 0) return;
    size_t room = subz(w, nw + 2);
    if (room < 6) return;
    str_t tail = pv_args_tail(row->name, row->args);
    if (tail.n > 0) g_cut(in, x + nw + 1, y, tail, room, inactive());
}

/* The process box: a header row and one row per process, sorted by the
 * chosen key; the sort keys the host offers are tags in the top border, the
 * scroll position in the bottom one. */
void btop_proc_box(app_t *app, rect_t r) {
    screen_t *s = &app->scr;
    pview_t *pv = &app->pv;
    pv->want_procs = true;
    /* the wheel over the box scrolls the list */
    app->procs_on_screen = hits_add(&app->hits, r.x, r.y, r.w, r.h, act_procs());
    ink_t col = T->proc_box;
    reg_t in = box(s, r, col, "", "proc");
    /* sort keys, right-aligned in the top border: "c cpu" with the hotkey
     * lit; narrower: "c▼ m d"; narrower still: only the active key. The
     * title ("proc", 8 columns with its corner) is never overwritten. */
    {
        size_t full_w = 0, short_w = 0;
        for (int i = 0; i < PK_COUNT; i++) {
            if (!pv_has_key(&app->info, i)) continue;
            full_w += 2 + 2 + strlen(pkey_names[i]) + (pv->key == i ? 1 : 0);
            short_w += 2 + 1 + (pv->key == i ? 1 : 0);
        }
        const size_t title_w = 9;
        int mode = full_w + title_w <= r.w ? 2 : short_w + title_w <= r.w ? 1 : 0;
        size_t end = subz(r.w, 1);
        for (int i = PK_COUNT; i > 0;) {
            i--;
            if (!pv_has_key(&app->info, i)) continue;
            bool active = pv->key == i;
            if (mode == 0 && !active) continue;
            char kb[2] = {(char)pv_sort_keys[i], 0};
            char name_b[16];
            const char *t2 = mode == 2 ? fmtb(name_b, sizeof name_b, " %s%s", pkey_names[i], active ? "▼" : "") : active ? "▼" : "";
            seg_t segs[2] = {SEG(kb, hi_st()), SEG(t2, active ? title_st() : inactive())};
            if (end < title_w + tag_width(segs, 2)) break;
            size_t w = tag_r(s, r, end, 0, col, segs, 2, false);
            if (w == 0) break;
            /* a click on the tag sorts as its key does */
            hits_add(&app->hits, r.x + end - w, r.y, w, 1, act_key(pv_sort_keys[i]));
            end -= w;
        }
    }
    if (in.r.w < 14 || in.r.h < 2) return;
    char lb[96];
    if (!pv->have_procs) {
        const char *m = app_loading_msg(app, lb, sizeof lb);
        if (!m) m = "loading…";
        g_cut(in, subz(in.r.w, ulen(m)) / 2, in.r.h / 2, str_c(m), in.r.w, plain);
        return;
    }
    size_t W = in.r.w, H = in.r.h;
    pv->visible = H - 1;
    if (pv->scroll > pv_max_scroll(pv)) pv->scroll = pv_max_scroll(pv);
    const phdr_t *hdr = &pv->hdr;
    /* command lines come only over the Unix socket (proc_args = "local") */
    bool any_args = false, net_data = false;
    for (size_t i = 0; i < pv->nrows; i++) {
        if (pv->rows[i].args.n > 0) any_args = true;
        if (pv->rows[i].has_rx || pv->rows[i].has_tx) net_data = true;
    }
    /* columns (right to left priority: what is dropped first when narrow) */
    struct {
        int c;
        size_t w;
        bool on;
    } want[7] = {
        {COL_PID, 8, true}, /* Linux pids reach 7 digits */
        {COL_USER, 9, g_privacy == 0 && W >= 66},
        {COL_CPU, 6, true},
        {COL_MEM, 7, true},
        {COL_DISK, 8, hdr->keys[PK_DISK]},
        {COL_NET, 8, hdr->keys[PK_NET] && (net_data || pv->key == PK_NET)},
        {COL_ENERGY, 7, hdr->keys[PK_ENERGY]},
    };
    const size_t name_min = 14;
    static const int drop_order[6] = {COL_USER, COL_NET, COL_DISK, COL_ENERGY, COL_PID, COL_MEM};
    for (;;) {
        size_t used = 0;
        for (size_t i = 0; i < 7; i++)
            if (want[i].on) used += want[i].w;
        if (used + name_min <= W) break;
        bool dropped = false;
        for (size_t d = 0; d < 6 && !dropped; d++)
            for (size_t i = 0; i < 7; i++)
                if (want[i].c == drop_order[d] && want[i].on && !is_sort_col(drop_order[d], pv->key)) {
                    want[i].on = false;
                    dropped = true;
                    break;
                }
        if (!dropped) break;
    }
    size_t fixed = 0;
    for (size_t i = 0; i < 7; i++)
        if (want[i].on) fixed += want[i].w;
    size_t name_w = subz(W, fixed);
    /* header row, laid out as the rows are: without the pid column the
     * name comes first */
    {
        size_t x = 0;
        style_t hs = title_st();
        const char *prog = g_privacy == 0 && any_args && name_w >= 18 ? "Program  Command" : "Program";
        if (!want[0].on) {
            g_text(in, 0, 0, prog, hs);
            x = name_w;
        }
        for (size_t i = 0; i < 7; i++) {
            if (!want[i].on) continue;
            int c = want[i].c;
            if (c == COL_PID) {
                g_text_r(in, x + want[i].w - 1, 0, "Pid", hs);
                x += want[i].w;
                g_text(in, x, 0, prog, hs);
                x += name_w;
                continue;
            }
            const char *label = c == COL_USER     ? "User"
                                : c == COL_CPU    ? "Cpu%"
                                : c == COL_MEM    ? "Mem"
                                : c == COL_DISK   ? "Disk/s"
                                : c == COL_NET    ? "Net/s"
                                : c == COL_ENERGY ? (hdr->energy_est ? "W est" : "Watts")
                                                  : "";
            if (c == COL_USER) g_text(in, x, 0, label, hs);
            else g_text_r(in, x + want[i].w, 0, label, is_sort_col(c, pv->key) ? hi_st() : hs);
            x += want[i].w;
        }
    }
    /* rows */
    for (size_t y = 1, ri = pv->scroll; y < H && ri < pv->nrows; y++, ri++) {
        const prow_t *row = &pv->rows[ri];
        size_t x = 0;
        if (!want[0].on) {
            proc_name(in, 0, y, name_w, row, ri);
            x = name_w;
        }
        for (size_t i = 0; i < 7; i++) {
            if (!want[i].on) continue;
            char b[24];
            size_t cw = want[i].w;
            switch (want[i].c) {
            case COL_PID:
                g_text_r(in, x + cw - 1, y, fmtb(b, sizeof b, "%d", (int)row->pid), gtext());
                x += cw;
                proc_name(in, x, y, name_w, row, ri);
                x += name_w;
                continue;
            case COL_USER: g_cut(in, x, y, row->user, cw - 1, inactive()); break;
            case COL_CPU: {
                const char *t = !row->has_cpu ? "-" : zd(row->cpu, row->cpu >= 100 ? 0 : 1);
                g_text_r(in, x + cw, y, t, row->has_cpu ? pct_style(row->cpu < 100 ? row->cpu : 100) : inactive());
                break;
            }
            case COL_MEM: g_text_r(in, x + cw, y, row->has_mem ? human(b, sizeof b, row->mem, "") : "-", plain); break;
            case COL_DISK:
                g_text_r(in, x + cw, y,
                         !row->has_rd && !row->has_wr ? "-"
                                                      : prate(b, sizeof b, (row->has_rd ? row->rd : 0) + (row->has_wr ? row->wr : 0)),
                         plain);
                break;
            case COL_NET:
                g_text_r(in, x + cw, y,
                         !row->has_rx && !row->has_tx ? "-"
                                                      : prate(b, sizeof b, (row->has_rx ? row->rx : 0) + (row->has_tx ? row->tx : 0)),
                         plain);
                break;
            case COL_ENERGY:
                g_text_r(in, x + cw, y, row->has_watts ? zd(row->watts, row->watts >= 10 ? 1 : 2) : "-", plain);
                break;
            default: break;
            }
            x += cw;
        }
    }
    if (pv->nrows == 0) g_text(in, 0, 1, "no readable processes", inactive());
    /* bottom border: position and what was not readable */
    if (!bare && r.h >= 3) {
        char pb[48];
        size_t readable = subz(hdr->procs, hdr->unreadable);
        size_t total = maxz(readable, pv->nrows);
        size_t first = minz(pv->scroll + 1, pv->nrows), last = minz(pv->scroll + H - 1, pv->nrows);
        bool scrollable = total > H - 1;
        const char *pos = scrollable ? fmtb(pb, sizeof pb, "↑↓ %zu-%zu/%zu", first, last, total)
                                     : fmtb(pb, sizeof pb, "%zu processes", total);
        seg_t sp = SEG(pos, gtext());
        size_t w1 = tag(s, r, 2, r.h - 1, col, &sp, 1, true);
        if (hdr->unreadable > 0) {
            char ub[48];
            const char *t = fmtb(ub, sizeof ub, "%zu other users' not readable", hdr->unreadable);
            seg_t su = SEG(t, inactive());
            if (2 + w1 + ulen(t) + 6 <= r.w) tag_r(s, r, subz(r.w, 1), r.h - 1, col, &su, 1, true);
        }
    }
}

/* ------------------------------------------------------------ sensors box */

static const char *unit_text(char *buf, size_t cap, const sentry_t *e) {
    if (!e->has_value) {
        if (e->text.n > 0) {
            size_t n = e->text.n < cap - 1 ? e->text.n : cap - 1;
            memcpy(buf, e->text.p, n);
            buf[n] = 0;
            return buf;
        }
        return "-";
    }
    double v = e->value;
    str_t u = e->unit;
    if (str_eqc(u, "C")) return fmtb(buf, cap, "%s°C", zd(v, 0));
    if (str_eqc(u, "rpm")) return fmtb(buf, cap, "%srpm", zd(v, 0));
    if (str_eqc(u, "V")) return fmtb(buf, cap, "%sV", zd(v, 2));
    if (str_eqc(u, "A")) return fmtb(buf, cap, "%sA", zd(v, 2));
    if (str_eqc(u, "W")) return fmtb(buf, cap, "%sW", zd(v, fabs(v) < 10 ? 2 : 1));
    if (str_eqc(u, "%")) return fmtb(buf, cap, "%s%%", zd(v, 0));
    if (str_eqc(u, "min")) {
        uint64_t m = v > 0 ? (v >= 1.8e19 ? UINT64_MAX : (uint64_t)v) : 0;
        return fmtb(buf, cap, "%lluh%02llum", (unsigned long long)(m / 60), (unsigned long long)(m % 60));
    }
    if (str_eqc(u, "mAh")) return fmtb(buf, cap, "%smAh", zd(v, 0));
    if (str_eqc(u, "Wh")) return fmtb(buf, cap, "%sWh", zd(v, 1));
    return zd(v, 0);
}

static style_t value_style(const sentry_t *e) {
    if (!e->has_value) return inactive();
    if (str_eqc(e->unit, "C")) return temp_style(e->value);
    if (e->has_max && e->max > 0) return pct_style(100 * e->value / e->max);
    return plain;
}

typedef struct {
    str_t name;
    size_t first, n, shown;
    bool has_max, temps;
    double max;
} gspan_t;

static const pview_t *sort_pv;
static const uint8_t *sort_rank; /* sensor_group_rank of each entry, computed once per frame */
static int group_cmp(const void *a, const void *b) {
    uint32_t x = *(const uint32_t *)a, y = *(const uint32_t *)b;
    const sentry_t *ea = &sort_pv->ents[x], *eb = &sort_pv->ents[y];
    size_t ga = sort_rank[x], gb = sort_rank[y];
    if (ga != gb) return ga < gb ? -1 : 1;
    if (ga == SENSOR_GROUPS) {
        size_t n = ea->group.n < eb->group.n ? ea->group.n : eb->group.n;
        int c = memcmp(ea->group.p, eb->group.p, n);
        if (c != 0) return c < 0 ? -1 : 1;
        if (ea->group.n != eb->group.n) return ea->group.n < eb->group.n ? -1 : 1;
    }
    return x < y ? -1 : x > y;
}

/* Zig's std.mem.sort (stable) by value, largest first; unknown last. */
static void sort_by_value(const pview_t *pv, uint32_t *pick, size_t n) {
    for (size_t i = 1; i < n; i++) {
        uint32_t v = pick[i];
        double kv = pv->ents[v].has_value ? pv->ents[v].value : -1e9;
        size_t j = i;
        while (j > 0) {
            uint32_t u = pick[j - 1];
            double ku = pv->ents[u].has_value ? pv->ents[u].value : -1e9;
            if (!(kv > ku)) break;
            pick[j] = u;
            j--;
        }
        pick[j] = v;
    }
}

/* The sensors box: groups flowing down columns. When not every reading
 * fits, each group shows its hottest (largest) readings and how many more. */
static void sensors_box(app_t *app, rect_t r) {
    screen_t *s = &app->scr;
    pview_t *pv = &app->pv;
    pv->want_sensors = true;
    ink_t col = T->cpu_box;
    reg_t in = box(s, r, col, "", "sensors");
    if (in.r.w < 12 || in.r.h < 1) return;
    char lb[96];
    if (!pv->have_sensors) {
        const char *m = app_loading_msg(app, lb, sizeof lb);
        if (!m) m = "loading…";
        g_cut(in, subz(in.r.w, ulen(m)) / 2, in.r.h / 2, str_c(m), in.r.w, plain);
        return;
    }
    if (pv->nents == 0) {
        g_text(in, 0, 0, "no sensors readable on this host", inactive());
        return;
    }
    size_t n = pv->nents;
    uint32_t *idx = xmalloc(n * sizeof *idx);
    uint32_t *pick = xmalloc(n * sizeof *pick);
    uint8_t *rank = xmalloc(n);
    for (size_t i = 0; i < n; i++) {
        idx[i] = (uint32_t)i;
        rank[i] = (uint8_t)sensor_group_rank(pv->ents[i].group.p, pv->ents[i].group.n);
    }
    sort_pv = pv;
    sort_rank = rank;
    qsort(idx, n, sizeof *idx, group_cmp);
    free(rank);
    gspan_t spans[32];
    size_t ns = 0;
    for (size_t i = 0; i < n; i++) {
        const sentry_t *e = &pv->ents[idx[i]];
        if (ns == 0 || !str_eq(spans[ns - 1].name, e->group)) {
            if (ns == 32) break;
            memset(&spans[ns], 0, sizeof spans[ns]);
            spans[ns].name = e->group;
            spans[ns].first = i;
            ns++;
        }
        gspan_t *sp = &spans[ns - 1];
        sp->n++;
        if (e->has_value && str_eqc(e->unit, "C")) {
            sp->temps = true;
            sp->max = sp->has_max ? fmax(sp->max, e->value) : e->value;
            sp->has_max = true;
        }
    }
    const size_t cw_min = 24;
    size_t ncols = maxz(1, minz(in.r.w / cw_min, 6));
    size_t cw = in.r.w / ncols;
    size_t budget = ncols * in.r.h;
    if (budget < 2 * ns) {
        /* one summary line per group (its hottest or largest reading) */
        for (size_t gi = 0; gi < ns; gi++) {
            gspan_t *sp = &spans[gi];
            size_t cx = gi / in.r.h;
            if (cx >= ncols) break;
            reg_t g = g_sub(in, cx * cw, 0, cw - 1, in.r.h);
            size_t y = gi % in.r.h;
            long best = -1;
            for (size_t k = sp->first; k < sp->first + sp->n; k++) {
                const sentry_t *e = &pv->ents[idx[k]];
                if (!e->has_value) continue;
                if (sp->temps && !str_eqc(e->unit, "C")) continue;
                if (best < 0 || e->value > pv->ents[best].value) best = idx[k];
            }
            g_textn(g, 0, y, sp->name.p, sp->name.n, title_st());
            char cb[16];
            const char *cnt = fmtb(cb, sizeof cb, " %zu", sp->n);
            size_t nl = ulenn(sp->name.p, sp->name.n);
            if (nl + ulen(cnt) + 10 <= g.r.w) g_text(g, nl, y, cnt, inactive());
            if (best >= 0) {
                char vb[24];
                g_text_r(g, g.r.w, y, unit_text(vb, sizeof vb, &pv->ents[best]), value_style(&pv->ents[best]));
            }
        }
        free(idx);
        free(pick);
        return;
    }
    /* one header line per group, then entries round-robin across groups */
    size_t left = subz(budget, ns);
    bool progress = true;
    while (left > 0 && progress) {
        progress = false;
        for (size_t i = 0; i < ns; i++) {
            if (left == 0) break;
            if (spans[i].shown < spans[i].n) {
                spans[i].shown++;
                left--;
                progress = true;
            }
        }
    }
    size_t cx = 0, cy = 0;
    for (size_t si = 0; si < ns; si++) {
        gspan_t *sp = &spans[si];
        if (cx >= ncols) break;
        /* a group whose header alone would end a column moves to the next one */
        if (cy + 1 >= in.r.h && sp->shown > 0 && cy > 0) {
            cx++;
            cy = 0;
            if (cx >= ncols) break;
        }
        reg_t g = g_sub(in, cx * cw, 0, cw - 1, in.r.h);
        g_textn(g, 0, cy, sp->name.p, sp->name.n, title_st());
        if (sp->shown < sp->n) {
            char hb[32];
            const char *more = sp->temps && sp->has_max ? fmtb(hb, sizeof hb, "+%zu max %s°C", sp->n - sp->shown, zd(sp->max, 0))
                                                        : fmtb(hb, sizeof hb, "+%zu", sp->n - sp->shown);
            if (ulenn(sp->name.p, sp->name.n) + 1 + ulen(more) <= g.r.w) g_text_r(g, g.r.w, cy, more, inactive());
        }
        cy++;
        memcpy(pick, idx + sp->first, sp->n * sizeof *pick);
        if (sp->shown < sp->n) sort_by_value(pv, pick, sp->n);
        size_t shown = 0;
        for (size_t k = 0; k < sp->n; k++) {
            if (shown == sp->shown) break;
            if (cy >= in.r.h) {
                cx++;
                cy = 0;
                if (cx >= ncols) break;
            }
            reg_t gg = g_sub(in, cx * cw, 0, cw - 1, in.r.h);
            const sentry_t *ent = &pv->ents[pick[k]];
            char vb[24], nb[33];
            const char *val = unit_text(vb, sizeof vb, ent);
            str_t label = ent->label;
            if (g_privacy >= 2) {
                /* "NAME N" (the name may hold any byte): its first 33
                 * bytes are enough to cut it to 32 */
                char tb[64], num[24];
                size_t numl = (size_t)snprintf(num, sizeof num, " %zu", k + 1);
                size_t hl = minz(sp->name.n, 33);
                memcpy(tb, sp->name.p, hl);
                memcpy(tb + hl, num, minz(numl, sizeof tb - hl));
                size_t nl = cut_text(nb, sizeof nb - 1, tb, sp->name.n + numl);
                label = (str_t){nb, nl};
            }
            size_t room = subz(gg.r.w, ulen(val) + 1);
            g_cut(gg, 0, cy, label, room, plain);
            g_text_r(gg, gg.r.w, cy, val, value_style(ent));
            cy++;
            shown++;
        }
    }
    free(idx);
    free(pick);
}

/* ------------------------------------------------------------ frame */

/* Under 6 rows: no boxes, one line each for CPU, RAM and GPUs. */
static void draw_ticker(app_t *app) {
    screen_t *s = &app->scr;
    reg_t g = {s, {0, 0, s->w, s->h}};
    size_t y = 0;
    char hb[64], cb[48];
    look_t l = look_dir(&app->dir);
    derived_t dv = app_derive(app, &l);
    {
        const char *cl = app_cached_label(app, cb, sizeof cb);
        size_t x = g_text(g, 0, 0, app_host_name(app), title_st());
        if (cl[0]) x += g_text(g, x, 0, cl, gtext());
        char rb[24], tb[24], wb[16], pw_s[48] = "";
        power_t pw = power_of(&app->info, &l);
        if (has(pw.total)) fmtb(pw_s, sizeof pw_s, "↯%s ", watts_str(wb, sizeof wb, pw.total));
        const char *right = fmtb(hb, sizeof hb, "%s▼%s ▲%s", pw_s, has(dv.rx) ? mbps(rb, sizeof rb, dv.rx) : "-",
                                 has(dv.tx) ? mbps(tb, sizeof tb, dv.tx) : "-");
        if (x + 2 + ulen(right) <= s->w) g_text_r(g, s->w, 0, right, plain);
        y = 1;
    }
    if (y < s->h) {
        cpu_line(app, g_sub(g, 0, y, s->w, 1));
        y++;
    }
    gpurow_t gr[MAX_GPUS];
    size_t ng = gpu_rows(app, gr);
    if (y < s->h && has(dv.ram)) {
        char b1[16], b2[16], rt[40];
        double tot = or_else(dir_get(&app->dir, "mem.total"), 0);
        const char *right = fmtb(rt, sizeof rt, "%s/%s", mib(b1, sizeof b1, tot * dv.ram / 100), mib(b2, sizeof b2, tot));
        meter_line(g_sub(g, 0, y, s->w, 1), "RAM", dv.ram, src_none(), 100, right);
        y++;
    }
    for (size_t i = 0; i < ng; i++) {
        if (y >= s->h) break;
        gpu_line(app, g_sub(g, 0, y, s->w, 1), &gr[i]);
        y++;
    }
    if (y < s->h && app->status_len > 0) g_textn(g, 0, y, app->status_msg, app->status_len, warn_st());
    paint_theme(s);
}

/* Box frames with the message in each body until the host's data arrives. */
static void draw_loading(app_t *app, const char *msg) {
    screen_t *s = &app->scr;
    bplan_t p = btop_plan(s->w, s->h, false, false);
    bare = s->w < BARE_BELOW && p.kind == K_NARROW;
    if (p.kind == K_TICKER) {
        scr_text(s, 0, 0, app_host_name(app), title_st(), s->w);
        if (s->h > 1) scr_text(s, 0, 1, msg, plain, s->w);
        paint_theme(s);
        return;
    }
    struct {
        rect_t r;
        ink_t col;
        const char *t;
    } boxes[4] = {{p.cpu, T->cpu_box, "cpu"}, {p.mem, T->mem_box, "mem"}, {p.disks, T->mem_box, "disks"}, {p.net, T->net_box, "net"}};
    for (size_t i = 0; i < 4; i++) {
        if (boxes[i].r.h == 0) continue;
        reg_t in = box(s, boxes[i].r, boxes[i].col, "", boxes[i].t);
        if (in.r.w == 0 || in.r.h == 0) continue;
        size_t mn = ucut(msg, strlen(msg), in.r.w);
        g_textn(in, subz(in.r.w, ulenn(msg, mn)) / 2, in.r.h / 2, msg, mn, plain);
    }
    seg_t hs = SEG(app_host_name(app), title_st());
    tag(s, p.cpu, 8, 0, T->cpu_box, &hs, 1, false);
    app_footer(app, p.footer_y, s->w);
    paint_theme(s);
}

/* Which boxes the btop layout has for this host. */
static bplan_opts_t app_box_opts(app_t *app, bool has_power) {
    bplan_opts_t o = {false, has_power, pv_supports_procs(&app->info), pv_supports_sensors(&app->info), app->panels_flip};
    return o;
}

static void draw_boxes(app_t *app, bplan_t p, const power_t *pw) {
    cpu_box(app, p.cpu, p.kind == K_NARROW || (p.kind == K_STRIP && p.cpu.w < 90));
    if (p.mem.h > 0) mem_box(app, p.mem);
    if (p.disks.h > 0) disk_box(app, p.disks);
    if (p.net.h > 0) net_box(app, p.net);
    if (p.power.h > 0) power_box(app, p.power, pw);
    if (p.procs.h > 0) btop_proc_box(app, p.procs);
    if (p.sensors.h > 0) sensors_box(app, p.sensors);
}

/* Draw the tall page off screen, then show its rows from app->vscroll. */
static void draw_paged(app_t *app, bplan_t tp, size_t avail, const power_t *pw) {
    size_t w = app->scr.w, total = tp.footer_y;
    scr_resize_grid(&app->vscr, w, total);
    app->vmax = total - avail;
    app->vpage = avail;
    if (app->vscroll > app->vmax) app->vscroll = app->vmax;
    scr_clear(&app->vscr);
    app->vscr.clipped = 0;
    screen_t tmp = app->scr;
    app->scr = app->vscr;
    app->vscr = tmp;
    app->hits.dy = app->vscroll;
    app->hits.clip_h = avail;
    draw_boxes(app, tp, pw);
    paint_theme(&app->scr);
    tmp = app->scr;
    app->scr = app->vscr;
    app->vscr = tmp;
    app->hits.dy = 0;
    app->hits.clip_h = SIZE_MAX;
    screen_t *s = &app->scr;
    s->clipped += app->vscr.clipped;
    memcpy(s->back, app->vscr.back + app->vscroll * w, avail * w * sizeof(cell_t));
    app_footer(app, avail, w);
    paint_theme(s);
}

void btop_draw(app_t *app) {
    screen_t *s = &app->scr;
    /* a page taller than the window only where draw_paged says so */
    app->vmax = 0;
    app->vpage = 0;
    char lb[96];
    const char *lm = app_loading_msg(app, lb, sizeof lb);
    if (lm) {
        draw_loading(app, lm);
        return;
    }
    look_t l = look_dir(&app->dir);
    power_t pw = power_of(&app->info, &l);
    bool has_power = false;
    for (size_t k = 0; k < app->dir.n; k++) {
        const char *name = app->dir.names[k].p;
        size_t nl = strlen(name);
        if (starts_with(name, "p.") || (nl > 3 && name[1] >= '0' && name[1] <= '9' && ends_with(name, ".pw"))) has_power = true;
    }
    bplan_opts_t o = app_box_opts(app, has_power);
    bplan_t p = btop_plan_with(s->w, s->h, o);
    app->pv.want_procs = false;
    app->pv.want_sensors = false;
    bare = s->w < BARE_BELOW && p.kind == K_NARROW;
    if (p.kind == K_TICKER) {
        draw_ticker(app);
        return;
    }
    if (p.kind == K_NARROW) {
        bplan_t tp;
        if (btop_tall_plan(s->w, p.footer_y, o, &tp)) {
            draw_paged(app, tp, p.footer_y, &pw);
            return;
        }
    }
    app->vscroll = 0;
    draw_boxes(app, p, &pw);
    app_footer(app, p.footer_y, s->w);
    paint_theme(s);
}

bool app_panels_avail(app_t *app) {
    if (!pv_supports_procs(&app->info) && !pv_supports_sensors(&app->info)) return false;
    return btop_kind_of(app->scr.w, app->scr.h) != K_TICKER;
}
