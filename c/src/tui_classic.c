/* Classic TUI view (tui.zig): one column on a narrow terminal, two on a
 * wide one, block graphs that grow with the space and a sticky layout. */
#include <math.h>
#include <stdlib.h>
#include <time.h>

#include "tui_app.h"

static const uint32_t blocks[] = {' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588};

static double clampd(double v, double lo, double hi) { return fmax(lo, fmin(v, hi)); }
static size_t minz(size_t a, size_t b) { return a < b ? a : b; }
static size_t maxz(size_t a, size_t b) { return a > b ? a : b; }
static size_t subz(size_t a, size_t b) { return a > b ? a - b : 0; }

/* ------------------------------------------------------------ panel writer */
typedef struct {
    screen_t *scr;
    size_t x, w, y;
    bool dry;
    size_t lines;
} P;

static size_t prow(P *p) { return p->y + p->lines; }
static void nl(P *p) { p->lines++; }
static size_t txt(P *p, size_t col, const char *s, style_t st) {
    if (p->dry || col >= p->w) return ulen(s);
    return scr_text(p->scr, p->x + col, prow(p), s, st, p->w - col);
}
static size_t txtn(P *p, size_t col, const char *s, size_t n, style_t st) {
    if (p->dry || col >= p->w) return ulenn(s, n);
    return scr_textn(p->scr, p->x + col, prow(p), s, n, st, p->w - col);
}
static void rep(P *p, size_t col, uint32_t ch, size_t n, style_t st) {
    if (p->dry) return;
    for (size_t i = 0; i < n && col + i < p->w; i++) scr_put(p->scr, p->x + col + i, prow(p), ch, st);
}
static void pput(P *p, size_t col, uint32_t ch, style_t st) {
    if (p->dry || col >= p->w) return;
    scr_put(p->scr, p->x + col, prow(p), ch, st);
}

static void section(P *p, const char *title) {
    size_t x = txt(p, 0, "─ ", st_dim());
    x += txt(p, x, title, st_bold());
    x += txt(p, x, " ", st_plain());
    if (x < p->w) rep(p, x, 0x2500, p->w - x, st_dim());
    nl(p);
}

static void bar(P *p, size_t col, double pct, size_t bw) {
    if (is_nil(pct)) {
        rep(p, col, 0x00B7, bw, st_dim());
        return;
    }
    size_t n = (size_t)round(clampd(pct, 0, 100) / 100 * (double)bw);
    rep(p, col, 0x2588, n, pct_color(pct));
    rep(p, col + n, 0x2591, bw - n, st_dim());
}

/* LABEL ████░░░ 42% right (the bar fills the width left over); label may be
 * cut to `lab_n` bytes. */
static void bar_line_n(P *p, const char *label, size_t lab_n, double pct, const char *right, size_t rw,
                       const char *value_in, size_t lw) {
    char vb[24];
    const char *value = value_in;
    if (!value) value = has(pct) ? fmtb(vb, sizeof vb, "%s%%", zdw(pct, 0, 3, '>')) : " n/a";
    size_t vw = maxz(4, ulen(value));
    size_t need = lw + 1 + 1 + vw + 1 + rw;
    size_t bw = p->w > need + 4 ? p->w - need : 4;
    txtn(p, 0, label, lab_n, st_bold());
    size_t x = lw + 1;
    bar(p, x, pct, bw);
    x += bw + 1;
    x += vw - ulen(value);
    x += txt(p, x, value, pct_color(pct));
    x += 1;
    size_t rl = ulen(right);
    if (rw > rl) x += rw - rl;
    txt(p, x, right, st_plain());
    nl(p);
}
static void bar_line(P *p, const char *label, double pct, const char *right, size_t rw, const char *value_in, size_t lw) {
    bar_line_n(p, label, strlen(label), pct, right, rw, value_in, lw);
}

/* RAM split as Activity Monitor shows it: app, wired, compressed, cached
 * files and free, as one stacked bar plus a legend line. */
static void ram_stacked(P *p, const dir_t *d, double mt, const char *right, size_t rw, bool linux_) {
    typedef struct {
        const char *name;
        double v;
        style_t st;
    } seg_t;
    double app_ = or_else(dir_get(d, "mem.app"), 0);
    double wired = or_else(dir_get(d, "mem.wired"), 0);
    double comp_v = dir_get(d, "mem.comp");
    if (is_nil(comp_v)) comp_v = dir_get(d, "zram.mem");
    double comp = or_else(comp_v, 0);
    double fr = or_else(dir_get(d, "mem.free"), 0);
    double rest = fmax(0, mt - app_ - wired - comp - fr);
    double cache = fmin(or_else(dir_get(d, "mem.cache"), rest), rest);
    seg_t all[4] = {{linux_ ? "used" : "app", app_, st_fgc(C_YELLOW)},
                    {linux_ ? "kernel" : "wired", wired, st_fgc(C_RED)},
                    {linux_ ? "zram" : "comp", comp, st_fgc(C_MAGENTA)},
                    {"cache", cache, st_fgc(C_CYAN)}};
    seg_t segs[4];
    size_t ns = 0;
    for (size_t i = 0; i < 4; i++) {
        if (i == 2 && is_nil(comp_v)) continue;
        segs[ns++] = all[i];
    }
    double used = app_ + wired + comp;
    double pct = 100 * used / mt;
    char vb[24];
    const char *value = fmtb(vb, sizeof vb, "%s%%", zdw(pct, 0, 3, '>'));
    size_t vw = maxz(4, ulen(value));
    size_t need = 4 + 1 + 1 + vw + 1 + rw;
    size_t bw = p->w > need + 4 ? p->w - need : 4;
    txt(p, 0, "RAM", st_bold());
    size_t x = 5;
    double acc = 0;
    size_t drawn = 0;
    for (size_t i = 0; i < ns; i++) {
        acc += segs[i].v;
        size_t upto = (size_t)round(clampd(acc / mt, 0, 1) * (double)bw);
        if (upto > drawn) {
            rep(p, x + drawn, 0x2588, upto - drawn, segs[i].st);
            drawn = upto;
        }
    }
    if (bw > drawn) rep(p, x + drawn, 0x2591, bw - drawn, st_dim());
    x += bw + 1;
    x += vw - ulen(value);
    x += txt(p, x, value, pct_color(pct));
    x += 1;
    size_t rl = ulen(right);
    if (rw > rl) x += rw - rl;
    txt(p, x, right, st_plain());
    nl(p);
    size_t lx = 4;
    bool broke = false;
    for (size_t i = 0; i < ns; i++) {
        char hb[16], tb[32];
        const char *t = fmtb(tb, sizeof tb, "%s %s", segs[i].name, human(hb, sizeof hb, segs[i].v * 1048576, ""));
        if (lx > 5) lx += 1;
        if (lx + 1 + ulen(t) > p->w) {
            broke = true;
            break;
        }
        lx += txt(p, lx, "■", segs[i].st);
        lx += txt(p, lx, t, st_dim());
        lx += 1;
    }
    if (!broke) {
        char hb[16], tb[32];
        const char *t = fmtb(tb, sizeof tb, "free %s", human(hb, sizeof hb, fr * 1048576, ""));
        if (lx > 5) lx += 1;
        if (lx + ulen(t) <= p->w) txt(p, lx, t, st_dim());
    }
    nl(p);
}

/* Multi-row block graph of the last w values, h rows tall. */
static void bgraph(P *p, const src_t *src, size_t h, double top, const style_t *tint) {
    size_t w = p->w;
    size_t r = h;
    while (r > 0) {
        r--;
        if (!p->dry) {
            for (size_t i = 0; i < w; i++) {
                float v = src_at(src, w, i);
                size_t lv = 0;
                if (!isnan(v)) {
                    double frac = top > 0 ? fmax(0, (double)v) / top : 0;
                    lv = (size_t)round(fmin(1.0, frac) * (double)(h * 8));
                    if (v > 0 && lv == 0) lv = 1;
                }
                size_t cell = lv > r * 8 ? minz(8, lv - r * 8) : 0;
                if (cell > 0) {
                    style_t st = tint ? *tint : (top == 100 ? pct_color(isnan(v) ? nil() : (double)v) : st_dim());
                    pput(p, i, blocks[cell], st);
                } else if (r == 0) {
                    pput(p, i, 0x2581, st_dim());
                }
            }
        }
        nl(p);
    }
}

/* max of the last n values of a slice (ZSrc.max) */
static float slice_max(const float *v, size_t len, size_t n) {
    float m = 0;
    size_t k = minz(n, len);
    for (size_t i = len - k; i < len; i++)
        if (!isnan(v[i]) && v[i] > m) m = v[i];
    return m;
}

/* Narrow layouts: per-core percentages as compact numbers that wrap. */
static void core_numbers(P *p, const double *cores, size_t nc, bool has_brk, size_t brk) {
    size_t x = 0;
    for (size_t i = 0; i < nc; i++) {
        double v = cores[i];
        char t[16];
        snprintf(t, sizeof t, "%u", (unsigned)round(clampd(v, 0, 100)));
        bool sep = has_brk && brk == i && i > 0;
        size_t need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + strlen(t);
        if (x > 0 && x + need > p->w) {
            nl(p);
            x = 0;
        }
        if (x > 0) x += 1;
        if (sep) {
            pput(p, x, 0x2502, st_dim());
            x += 2;
        }
        x += txt(p, x, t, pct_color(v));
    }
    nl(p);
}

static void core_strip(P *p, const double *cores, size_t n, size_t h, bool has_groups, size_t g0) {
    if (n == 0) return;
    size_t w = p->w;
    size_t gap = 2 * n - 1 <= w ? 1 : 0;
    size_t room = subz(w, has_groups ? 1 : 0);
    size_t cw = subz((room + gap) / n, gap);
    if (cw < 1) cw = 1;
    if (cw > 5) cw = 5;
    size_t per_line = maxz(1, (w + gap) / (cw + gap));
    bool has_brk = false;
    size_t brk = 0;
    if (has_groups && gap == 1 && n * (cw + gap) + 1 <= w) {
        has_brk = true;
        brk = g0;
    }
    for (size_t start = 0; start < n; start += per_line) {
        size_t end = minz(n, start + per_line);
        size_t r = h;
        while (r > 0) {
            r--;
            size_t x = 0;
            for (size_t i = start; i < end; i++) {
                double v = cores[i];
                if (has_brk && i == brk) {
                    pput(p, x, 0x2502, st_dim());
                    x += 1;
                }
                size_t lv = (size_t)round(clampd(v, 0, 100) / 100 * (double)(h * 8));
                if (v >= 1 && lv == 0) lv = 1;
                size_t cell = lv > r * 8 ? minz(8, lv - r * 8) : 0;
                if (cell > 0) rep(p, x, blocks[cell], cw, pct_color(v));
                else if (r == 0) rep(p, x, 0x2581, cw, st_dim());
                x += cw;
                if (gap == 1 && i < end - 1) x += 1;
            }
            nl(p);
        }
        if (cw >= 2) {
            size_t x = 0;
            for (size_t i = start; i < end; i++) {
                double v = cores[i];
                if (has_brk && i == brk) {
                    pput(p, x, 0x2502, st_dim());
                    x += 1;
                }
                unsigned pct = (unsigned)round(clampd(v, 0, 100));
                char nb[32];
                if (cw >= 4) snprintf(nb, sizeof nb, "%u%%", pct);
                else snprintf(nb, sizeof nb, "%u", pct < (cw >= 3 ? 100u : 99u) ? pct : (cw >= 3 ? 100u : 99u));
                size_t pad = subz(cw, strlen(nb));
                txt(p, x + pad, nb, pct_color(v));
                x += cw;
                if (gap == 1 && i < end - 1) x += 1;
            }
            nl(p);
        }
    }
}

static size_t right_width(size_t w) {
    size_t r = w / 3;
    return r < 6 ? 6 : r > 13 ? 13 : r;
}

static src_t pick_src(app_t *app, const hist_t *h, const float *z) {
    return app_zoomed(app) ? src_slice(z, app->z.n) : src_hist(h);
}

static void cpu_panel(app_t *app, P *p, size_t gh) {
    dir_t *d = &app->dir;
    section(p, app_cpu_model(app));
    size_t rw = right_width(p->w);
    char tb[24] = "";
    double t = dir_get(d, "t.cpu");
    if (has(t)) fmtb(tb, sizeof tb, "%s°C", zd(t, 0));
    double cpu = app_zoomed(app) ? last_z(app->z.cpu, app->z.n) : dir_get(d, "cpu");
    bar_line(p, "CPU", cpu, tb, rw, NULL, 4);
    if (gh > 0) {
        src_t s = pick_src(app, &app->h_cpu, app->z.cpu);
        bgraph(p, &s, gh, 100, NULL);
    }
    double cores[256];
    size_t nc = 0;
    for (; nc < 256; nc++) {
        char nb[32];
        snprintf(nb, sizeof nb, "c.%zu", nc);
        double v = dir_get(d, nb);
        if (is_nil(v)) {
            if (!dir_has(d, nb)) break;
            cores[nc] = 0;
            continue;
        }
        cores[nc] = v;
    }
    if (nc > 0) {
        size_t ch = gh == 0 ? 1 : gh <= 4 ? 2 : 3;
        bool has_groups = false;
        size_t ne = 0;
        double e = info_num(&app->info, "cores.e");
        if (has(e)) {
            /* Zig 4b59f09: @intFromFloat(e) and `nc - e` underflow when the
             * remote value exceeds the cores shown (panics) */
            has_groups = true;
            ne = e <= 0 ? 0 : e >= (double)nc ? nc : (size_t)e;
        }
        if (app->narrow) core_numbers(p, cores, nc, has_groups, ne);
        else core_strip(p, cores, nc, ch, has_groups, ne);
        size_t top = 0, hot = 0;
        for (size_t i = 0; i < nc; i++) {
            if (cores[i] > cores[top]) top = i;
            if (cores[i] >= 90) hot++;
        }
        char lb[160], eb[48] = "";
        double ce = dir_get(d, "cpu.e"), cp = dir_get(d, "cpu.p");
        if (has(ce) && has(cp)) fmtb(eb, sizeof eb, "E %s%%  P %s%%  ·  ", zd(ce, 0), zd(cp, 0));
        if (hot > 0)
            fmtb(lb, sizeof lb, "%smax c%zu %s%%  ·  %zu of %zu ≥90%%", eb, top, zd(cores[top], 0), hot, nc);
        else
            fmtb(lb, sizeof lb, "%smax c%zu %s%%  ·  %zu cores", eb, top, zd(cores[top], 0), nc);
        txt(p, 0, lb, st_dim());
        nl(p);
    }
    double mt = dir_get(d, "mem.total");
    if (has(mt)) {
        double mu = or_else(dir_get(d, "mem.used"), 0);
        char b1[16], b2[16], rb[40];
        const char *right =
            fmtb(rb, sizeof rb, "%s/%s", human(b1, sizeof b1, mu * 1048576, ""), human(b2, sizeof b2, mt * 1048576, ""));
        const char *os = info_get(&app->info, "os");
        if (has(dir_get(d, "mem.app")) && mt > 0) ram_stacked(p, d, mt, right, rw, os && !strcmp(os, "linux"));
        else bar_line(p, "RAM", mt > 0 ? 100 * mu / mt : nil(), right, rw, NULL, 4);
        if (gh > 0) {
            size_t rh = maxz(1, gh / 2);
            src_t s = pick_src(app, &app->h_ram, app->z.ram);
            bgraph(p, &s, rh, 100, NULL);
        }
    }
    double stot = dir_get(d, "swap.total");
    if (has(stot) && stot > 0) {
        double su = or_else(dir_get(d, "swap.used"), 0);
        char b1[16], b2[16], rb[40];
        const char *right =
            fmtb(rb, sizeof rb, "%s/%s", human(b1, sizeof b1, su * 1048576, ""), human(b2, sizeof b2, stot * 1048576, ""));
        bar_line(p, "SWAP", 100 * su / stot, right, rw, NULL, 4);
    }
    double pm = dir_get(d, "psi.mem");
    if (has(pm) && pm >= 1) {
        char lb[96];
        txt(p, 0, fmtb(lb, sizeof lb, "memory pressure %s%% stalled  io %s%%", zd(pm, 0), zd(or_else(dir_get(d, "psi.io"), 0), 0)),
            st_fgc(C_YELLOW));
        nl(p);
    }
}

static void gpu_panel(app_t *app, P *p, size_t gh, const gpudesc_t *g, size_t gi) {
    dir_t *d = &app->dir;
    const char *pre = g->prefix;
    section(p, g_privacy >= 2 ? "GPU" : g->name);
    size_t rw = right_width(p->w);
    char kb[32], tb[24] = "", ub[32];
    const char *tkey = g->kind == GK_AMD ? "t.agpu" : fmtb(kb, sizeof kb, "%s.t", pre);
    double t = dir_get(d, tkey);
    if (has(t)) fmtb(tb, sizeof tb, "%s°C", zd(t, 0));
    double util = app_zoomed(app) ? last_z(app->z.gpu[gi], app->z.n) : dir_get(d, fmtb(ub, sizeof ub, "%s.u", pre));
    bar_line(p, "GPU", util, tb, rw, NULL, 4);
    if (gh > 0) {
        src_t s = pick_src(app, &app->h_gpu[gi], app->z.gpu[gi]);
        bgraph(p, &s, gh, 100, NULL);
    }
    const char *mems[2][3];
    if (g->kind == GK_AMD) {
        const char *m[2][3] = {{"VRAM", "vram", "vramt"}, {"SHRD", "gtt", "gttt"}};
        memcpy(mems, m, sizeof mems);
    } else {
        const char *m[2][3] = {{g->kind == GK_NVIDIA ? "VRAM" : "GMEM", "mem", "memt"}, {"", "", ""}};
        memcpy(mems, m, sizeof mems);
    }
    for (size_t k = 0; k < 2; k++) {
        if (!mems[k][0][0]) continue;
        char k1[32], k2[32];
        double used = dir_get(d, fmtb(k1, sizeof k1, "%s.%s", pre, mems[k][1]));
        if (is_nil(used)) continue;
        double total = dir_get(d, fmtb(k2, sizeof k2, "%s.%s", pre, mems[k][2]));
        if (is_nil(total) || total <= 0) continue;
        char b1[16], b2[16], rb[40];
        const char *right =
            fmtb(rb, sizeof rb, "%s/%s", human(b1, sizeof b1, used * 1048576, ""), human(b2, sizeof b2, total * 1048576, ""));
        bar_line(p, mems[k][0], 100 * used / total, right, rw, NULL, 4);
    }
    if (g->kind == GK_NVIDIA) {
        char k1[32], k2[32], lb[96];
        double sm = dir_get(d, fmtb(k1, sizeof k1, "%s.sm", pre));
        double thr = dir_get(d, fmtb(k2, sizeof k2, "%s.thr", pre));
        if (has(sm)) {
            /* Zig 4b59f09: @intFromFloat(thr) panics on a negative value */
            uint32_t tt = is_nil(thr) || !(thr > 0) ? 0 : thr >= 4294967295.0 ? UINT32_MAX : (uint32_t)thr;
            const char *why = (tt & 0x20) || (tt & 0x40) ? "  thermal throttle" : (tt & 0x4) ? "  power cap" : "";
            txt(p, 0, fmtb(lb, sizeof lb, "%s MHz%s", zd(sm, 0), why), why[0] ? st_fgc(C_YELLOW) : st_dim());
            nl(p);
        }
    }
}

static void power_panel(app_t *app, P *p, size_t gh) {
    look_t l = look_dir(&app->dir);
    power_t pw = power_of(&app->info, &l);
    section(p, "Power");
    size_t x = txt(p, 0, "↯ ", st_fgc(C_YELLOW));
    char wb[16], lb[96];
    if (has(pw.total)) {
        x += txt(p, x, watts_str(wb, sizeof wb, pw.total), st_bold());
        x += txt(p, x, fmtb(lb, sizeof lb, " total · %s", pw.label), st_dim());
    } else x += txt(p, x, "total n/a", st_dim());
    char eb[96] = "";
    double b = dir_get(&app->dir, "batt");
    if (has(b)) {
        double ac = or_else(dir_get(&app->dir, "ac"), 0);
        fmtb(eb, sizeof eb, "batt %s%%%s", zd(b, 0), ac > 0 ? " AC" : "");
    }
    if (eb[0] && x + 2 + ulen(eb) <= p->w) txt(p, p->w - ulen(eb), eb, st_dim());
    nl(p);
    style_t yel = st_fgc(C_YELLOW);
    if (gh > 0) {
        if (app_zoomed(app)) {
            src_t z = src_slice(app->z.watts, app->z.n);
            bgraph(p, &z, maxz(1, gh / 2), fmax(slice_max(app->z.watts, app->z.n, p->w), 1), &yel);
        } else if (hist_max(&app->h_watts, p->w) > 0) {
            double limits = 0;
            for (size_t i = 0; i < pw.n; i++) limits += or_else(pw.parts[i].limit, 0);
            src_t s = src_hist(&app->h_watts);
            bgraph(p, &s, maxz(1, gh / 2), fmax(fmax((double)hist_max(&app->h_watts, p->w), limits), 1), &yel);
        }
    }
    double ref = or_else(pw.total, 1);
    size_t lw = 4;
    for (size_t i = 0; i < pw.n; i++) {
        ref = fmax(ref, or_else(pw.parts[i].w, 0));
        lw = maxz(lw, strlen(pw.parts[i].label));
    }
    size_t rw = right_width(p->w);
    for (size_t i = 0; i < pw.n; i++) {
        ppart_t *pt = &pw.parts[i];
        if (is_nil(pt->w)) {
            bar_line(p, pt->label, nil(), "", rw, "n/a", lw);
            continue;
        }
        char rb[32] = "", vb[16];
        if (has(pt->limit)) fmtb(rb, sizeof rb, "of %sW", zd(pt->limit, 0));
        else if (has(pw.total)) fmtb(rb, sizeof rb, "%s%% of total", zd(100 * pt->w / ref, 0));
        bar_line(p, pt->label, 100 * pt->w / or_else(pt->limit, ref), rb, rw, watts_str(vb, sizeof vb, pt->w), lw);
    }
    double price = info_num(&app->info, "price_per_kwh");
    if (has(price)) {
        const char *cur = info_get(&app->info, "currency");
        if (!cur) cur = "$";
        char cb[128];
        if (app_zoomed(app)) {
            fmtb(cb, sizeof cb, "%s window: %s kWh = %s%s (%s%s/kWh)", mode_name[app->mode], zd(app->z.kwh, 2), cur,
                 zd(app->z.kwh * price, 2), cur, zd(price, 2));
            txt(p, 0, cb, st_dim());
            nl(p);
        } else if (has(pw.total)) {
            double t = pw.total;
            bool wall_known = !strcmp(pw.label, "whole Mac");
            double base = or_else(info_num(&app->info, "baseline_watts"), 30);
            double eff = or_else(info_num(&app->info, "psu_efficiency"), 0.9);
            double plug = dir_get(&app->dir, "p.wall");
            double wall = has(plug) ? plug : wall_known ? t : (t + base) / eff;
            fmtb(cb, sizeof cb, "%s%s/h · %s%s/day at %s%sW%s", cur, zd(wall / 1000 * price, 3), cur,
                 zd(wall * 24 / 1000 * price, 2), has(plug) || wall_known ? "" : "≈", zd(wall, 0),
                 has(plug) ? " wall" : wall_known ? "" : " wall est.");
            txt(p, 0, cb, st_dim());
            nl(p);
        }
    }
    if (pw.note[0]) {
        txt(p, 0, pw.note, st_dim());
        nl(p);
    }
}

/* Disks: rates and busy % per physical disk, then space per filesystem.
 * False when the host reports neither. */
static bool disk_panel(app_t *app, P *p) {
    dir_t *d = &app->dir;
    bool any = false;
    for (size_t k = 0; k < d->n; k++)
        if (starts_with(d->names[k].p, "d.") || starts_with(d->names[k].p, "fs.")) {
            any = true;
            break;
        }
    if (!any) return false;
    section(p, "Disk");
    size_t rw = right_width(p->w);
    size_t lw = 4;
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k].p;
        if (starts_with(name, "d.") && ends_with(name, ".u")) lw = maxz(lw, minz(subz(ulen(name), 4), 10));
    }
    size_t disk_i = 0, vol_i = 0;
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k].p;
        if (!starts_with(name, "d.") || !ends_with(name, ".u") || strlen(name) < 4) continue;
        char dn[256];
        size_t dl = strlen(name) - 4;
        if (dl >= sizeof dn) continue;
        memcpy(dn, name + 2, dl);
        dn[dl] = 0;
        char kb[64];
        if (!*fmtb(kb, sizeof kb, "d.%s.r", dn)) continue;
        double r = or_else(dir_get(d, kb), 0);
        if (!*fmtb(kb, sizeof kb, "d.%s.w", dn)) continue;
        double w = or_else(dir_get(d, kb), 0);
        double u = dir_get(d, name);
        char b1[16], b2[16], rb[48];
        const char *right =
            fmtb(rb, sizeof rb, "▼%s ▲%s", human(b1, sizeof b1, r * 1024, ""), human(b2, sizeof b2, w * 1024, ""));
        char mb[16];
        const char *shown = masked(mb, sizeof mb, 2, "disk", ++disk_i, dn);
        bar_line_n(p, shown, ucut(shown, strlen(shown), lw), u, right, maxz(rw, ulen(right)), NULL, lw);
    }
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k].p;
        if (!starts_with(name, "fs.") || !ends_with(name, ".size") || strlen(name) < 8) continue;
        char lbl[256];
        size_t ll = strlen(name) - 8;
        if (ll >= sizeof lbl) continue;
        memcpy(lbl, name + 3, ll);
        lbl[ll] = 0;
        char kb[64];
        double size = dir_get(d, name);
        if (is_nil(size)) continue;
        if (!*fmtb(kb, sizeof kb, "fs.%s.used", lbl)) continue;
        double used = dir_get(d, kb);
        if (is_nil(used)) continue;
        char b1[16], b2[16], rb[40];
        const char *right =
            fmtb(rb, sizeof rb, "%s/%s", human(b1, sizeof b1, used * 1048576, ""), human(b2, sizeof b2, size * 1048576, ""));
        char vb[16];
        const char *vl = masked(vb, sizeof vb, 2, "vol", ++vol_i, lbl);
        bar_line_n(p, vl, ucut(vl, strlen(vl), lw), size > 0 ? 100 * used / size : nil(), right, maxz(rw, ulen(right)), NULL, lw);
    }
    return true;
}

static void net_panel(app_t *app, P *p, size_t gh) {
    section(p, "Network");
    look_t l = look_dir(&app->dir);
    derived_t d = app_derive(app, &l);
    char b1[24], b2[24];
    size_t half = p->w / 2;
    size_t x = txt(p, 0, "▼ ", st_fgc(C_CYAN));
    txt(p, x, human(b1, sizeof b1, or_else(d.rx, 0), "/s"), st_bold());
    x = half;
    x += txt(p, x, "▲ ", st_fgc(C_MAGENTA));
    txt(p, x, human(b2, sizeof b2, or_else(d.tx, 0), "/s"), st_bold());
    nl(p);
    size_t nh = gh > 0 ? maxz(1, gh / 2) : 1;
    double top;
    style_t cy = st_fgc(C_CYAN), mg = st_fgc(C_MAGENTA);
    if (app_zoomed(app)) {
        src_t zr = src_slice(app->z.rx, app->z.n), zt = src_slice(app->z.tx, app->z.n);
        top = fmax(1, fmax(slice_max(app->z.rx, app->z.n, p->w), slice_max(app->z.tx, app->z.n, p->w)));
        bgraph(p, &zr, nh, top, &cy);
        bgraph(p, &zt, nh, top, &mg);
    } else {
        top = fmax(1, fmax(hist_max(&app->h_rx, p->w), hist_max(&app->h_tx, p->w)));
        src_t sr = src_hist(&app->h_rx), stx = src_hist(&app->h_tx);
        bgraph(p, &sr, nh, top, &cy);
        bgraph(p, &stx, nh, top, &mg);
    }
    char lb[96], pb[24];
    char line[192];
    snprintf(line, sizeof line, "%s", fmtb(lb, sizeof lb, "peak %s", human(pb, sizeof pb, top, "/s")));
    double ts_rx = nil(), ts_tx = nil();
    for (size_t k = 0; k < app->dir.n; k++) {
        const char *name = app->dir.names[k].p;
        size_t n = strlen(name);
        if (!starts_with(name, "n.") || n < 6) continue;
        char ifn[256];
        if (n - 5 >= sizeof ifn) continue;
        memcpy(ifn, name + 2, n - 5);
        ifn[n - 5] = 0;
        if (strcmp(app_iface_kind(app, ifn), "tailscale") != 0) continue;
        if (ends_with(name, ".rx")) ts_rx = or_else(ts_rx, 0) + or_else(dir_get(&app->dir, name), 0) * 1024;
        if (ends_with(name, ".tx")) ts_tx = or_else(ts_tx, 0) + or_else(dir_get(&app->dir, name), 0) * 1024;
    }
    if (has(ts_rx) || has(ts_tx)) {
        char t1[24], t2[24], lb2[128];
        if (*fmtb(lb2, sizeof lb2, "%s  ·  %s ▼%s ▲%s", line, vpn_label(), human(t1, sizeof t1, or_else(ts_rx, 0), "/s"),
                  human(t2, sizeof t2, or_else(ts_tx, 0), "/s")))
            snprintf(line, sizeof line, "%s", lb2);
    }
    if (app_zoomed(app)) {
        char tb1[32], tb2[32], lb3[160], tier[9];
        fmt_local(tb1, sizeof tb1, app->z.start);
        fmt_local(tb2, sizeof tb2, app->z.end);
        memcpy(tier, app->z.tier, app->z.tier_len);
        tier[app->z.tier_len] = 0;
        if (*fmtb(lb3, sizeof lb3, "%s  ·  %s → %s (%s)", line, strlen(tb1) > 5 ? tb1 + 5 : "", strlen(tb2) > 5 ? tb2 + 5 : "",
                  tier))
            snprintf(line, sizeof line, "%s", lb3);
    }
    txt(p, 0, line, st_dim());
    nl(p);
}

/* Draw panel k (cpu, gpus, power, network, disk); false when absent. */
static bool panel(app_t *app, size_t k, P p0, size_t gh, size_t *lines) {
    gpudesc_t gd[MAX_GPUS];
    size_t ng = app_gpus(app, gd);
    P p = p0;
    if (k == 0) cpu_panel(app, &p, gh);
    else if (k <= ng) gpu_panel(app, &p, gh, &gd[k - 1], k - 1);
    else if (k == ng + 1) power_panel(app, &p, gh);
    else if (k == ng + 2) net_panel(app, &p, gh);
    else if (k == ng + 3) {
        if (!disk_panel(app, &p)) return false;
    } else return false;
    *lines = p.lines;
    return true;
}

static size_t panels(app_t *app, P p0, size_t gh, size_t *heights) {
    size_t n = 0;
    for (size_t i = 0; i < 2 + MAX_GPUS + 3; i++) {
        size_t h;
        if (!panel(app, i, p0, gh, &h)) continue;
        heights[n++] = h;
    }
    return n;
}

static size_t sum_h(const size_t *h, size_t n) {
    size_t t = 0;
    for (size_t i = 0; i < n; i++) t += h[i];
    return t;
}

static size_t two_col_height(const size_t *h, size_t n) {
    size_t hl = 0, hr = 0;
    for (size_t i = 0; i < n; i++) {
        if (hl <= hr) hl += h[i];
        else hr += h[i];
    }
    return maxz(hl, hr);
}

static size_t layout_body(const layout_t *l, const size_t *h, size_t n, size_t ncol) {
    size_t t[2] = {0, 0};
    for (size_t i = 0; i < n; i++) t[ncol == 1 ? 0 : l->side[i]] += h[i];
    return maxz(t[0], t[1]);
}

static bool key_eq(const layout_key_t *a, const layout_key_t *b) {
    return a->w == b->w && a->h == b->h && a->host == b->host && a->np == b->np && a->ng == b->ng && a->style == b->style;
}

struct measure_ctx {
    app_t *app;
    P p0;
};
static size_t measure_panels(void *ctx, size_t gh, size_t *out) {
    struct measure_ctx *m = ctx;
    return panels(m->app, m->p0, gh, out);
}

/* Sticky panel layout: graph height and each panel's column are chosen once
 * per key; when the cached layout no longer fits, gh shrinks first. */
size_t layout_plan(layout_t *l, layout_key_t key, size_t rows, size_t ncol, layout_measure_fn measure, void *ctx, size_t *heights) {
    if (l->valid && key_eq(&l->key, &key)) {
        size_t gh = l->gh;
        for (;;) {
            size_t np = measure(ctx, gh, heights);
            if (np != key.np) break;
            if (layout_body(l, heights, np, ncol) + 2 <= rows) {
                l->gh = gh;
                return np;
            }
            if (gh == 0) break;
            gh--;
        }
    }
    size_t gh = rows / 3;
    if (gh < 8) gh = 8;
    if (gh > 30) gh = 30;
    size_t np = 0;
    for (;;) {
        np = measure(ctx, gh, heights);
        size_t b = ncol == 1 ? sum_h(heights, np) : two_col_height(heights, np);
        if (b + 2 <= rows || gh == 0) break;
        gh--;
    }
    size_t hl = 0, hr = 0;
    for (size_t i = 0; i < np; i++) {
        if (ncol == 1 || hl <= hr) {
            l->side[i] = 0;
            hl += heights[i];
        } else {
            l->side[i] = 1;
            hr += heights[i];
        }
    }
    l->gh = gh;
    l->key = key;
    l->valid = true;
    return np;
}

static void header(app_t *app, const derived_t *d, size_t w) {
    screen_t *s = &app->scr;
    const char *host = app_host_name(app);
    char clock[16];
    local_hms(app->last_t > 0 ? app->last_t : now_s(), clock, sizeof clock);
    char pw[32] = "", wb[16];
    if (has(d->watts)) fmtb(pw, sizeof pw, "↯%s", watts_str(wb, sizeof wb, d->watts));
    size_t used = ulen(host) + strlen(clock) + ulen(pw);
    size_t gap = w > used ? w - used : 1;
    size_t x = scr_text(s, 0, 0, host, st_bold(), w);
    char cb[48];
    const char *cl = app_cached_label(app, cb, sizeof cb);
    if (cl[0] && x + ulen(cl) + 2 < gap / 2 + x) x += scr_text(s, x, 0, cl, st_dim(), w - x);
    x += gap / 2;
    x += scr_text(s, x, 0, pw, st_fgc(C_YELLOW), w - minz(x, w));
    x += gap - gap / 2;
    scr_text(s, x, 0, clock, st_dim(), w - minz(x, w));
}

void classic_draw(app_t *app) {
    screen_t *s = &app->scr;
    char lb[96];
    const char *lm = app_loading_msg(app, lb, sizeof lb);
    if (lm) {
        scr_text(s, 0, 0, app_host_name(app), st_bold(), s->w);
        scr_text(s, subz(s->w, ulen(lm)) / 2, s->h / 2, lm, st_dim(), s->w);
        app_footer(app, s->h - 1, s->w);
        return;
    }
    size_t cols = s->w, rows = s->h;
    size_t ncol = cols < 84 ? 1 : 2;
    size_t colw = ncol == 1 ? minz(cols, 72) : (cols - 3) / 2;
    app->narrow = ncol == 1;
    size_t heights[16];
    P p0 = {s, 0, colw, 0, true, 0};
    gpudesc_t gd[MAX_GPUS];
    layout_key_t key = {cols, rows, app->host_i, panels(app, p0, 0, heights), app_gpus(app, gd), 0};
    struct measure_ctx mc = {app, p0};
    size_t np = layout_plan(&app->layout, key, rows, ncol, measure_panels, &mc, heights);
    size_t gh = app->layout.gh;
    look_t l = look_dir(&app->dir);
    derived_t d = app_derive(app, &l);
    header(app, &d, ncol == 1 ? colw : cols);
    if (ncol == 1) {
        size_t y = 1;
        for (size_t pi = 0; pi < np; pi++) {
            size_t h;
            panel(app, pi, (P){s, 0, colw, y, false, 0}, gh, &h);
            y += heights[pi];
        }
        app_footer(app, y, colw);
    } else {
        size_t yl = 1, yr = 1;
        for (size_t pi = 0; pi < np; pi++) {
            size_t h;
            if (app->layout.side[pi] == 0) {
                panel(app, pi, (P){s, 0, colw, yl, false, 0}, gh, &h);
                yl += heights[pi];
            } else {
                panel(app, pi, (P){s, colw + 3, colw, yr, false, 0}, gh, &h);
                yr += heights[pi];
            }
        }
        size_t bottom = maxz(yl, yr);
        for (size_t y = 1; y < minz(bottom, rows); y++) scr_put(s, colw + 1, y, 0x2502, st_dim());
        app_footer(app, bottom, cols);
    }
}
