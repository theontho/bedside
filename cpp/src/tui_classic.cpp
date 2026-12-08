// Classic TUI view (tui.zig): one column on a narrow terminal, two on a
// wide one, block graphs that grow with the space and a sticky layout.
#include <algorithm>
#include <cmath>

#include "tui_app.hpp"

namespace vitals {

namespace {

constexpr uint32_t kBlocks[] = {' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588};

double clampd(double v, double lo, double hi) { return std::fmax(lo, std::fmin(v, hi)); }
size_t minz(size_t a, size_t b) { return a < b ? a : b; }
size_t maxz(size_t a, size_t b) { return a > b ? a : b; }

// ------------------------------------------------------------ panel writer
//
// Writes lines into a column of the screen; dry runs only count them (the
// layout measures every panel before drawing).
struct P {
    Screen* scr;
    size_t x = 0, w = 0, y = 0;
    bool dry = true;
    size_t lines = 0;

    [[nodiscard]] size_t row() const { return y + lines; }
    void nl() { lines++; }
    size_t txt(size_t col, std::string_view s, Style st) {
        if (dry || col >= w) return ulen(s);
        return scr->text(x + col, row(), s, st, w - col);
    }
    void rep(size_t col, uint32_t ch, size_t n, Style st) {
        if (dry) return;
        for (size_t i = 0; i < n && col + i < w; i++) scr->put(x + col + i, row(), ch, st);
    }
    void put(size_t col, uint32_t ch, Style st) {
        if (dry || col >= w) return;
        scr->put(x + col, row(), ch, st);
    }
};

void section(P& p, std::string_view title) {
    size_t x = p.txt(0, "─ ", Style::dimmed());
    x += p.txt(x, title, Style::strong());
    x += p.txt(x, " ", Style::plain());
    if (x < p.w) p.rep(x, 0x2500, p.w - x, Style::dimmed());
    p.nl();
}

void bar(P& p, size_t col, OptD pct, size_t bw) {
    if (!pct) {
        p.rep(col, 0x00B7, bw, Style::dimmed());
        return;
    }
    auto n = static_cast<size_t>(std::round(clampd(*pct, 0, 100) / 100 * static_cast<double>(bw)));
    p.rep(col, 0x2588, n, pct_color(pct));
    p.rep(col + n, 0x2591, bw - n, Style::dimmed());
}

// LABEL ████░░░ 42% right (the bar fills the width left over).
void bar_line(P& p, std::string_view label, OptD pct, std::string_view right, size_t rw,
              std::optional<std::string_view> value_in, size_t lw) {
    std::string vb;
    std::string_view value;
    if (value_in) {
        value = *value_in;
    } else {
        vb = pct ? fmtc(24, "{}%", zdw(*pct, 0, 3, '>')) : std::string(" n/a");
        value = vb;
    }
    size_t vw = maxz(4, ulen(value));
    size_t need = lw + 1 + 1 + vw + 1 + rw;
    size_t bw = p.w > need + 4 ? p.w - need : 4;
    p.txt(0, label, Style::strong());
    size_t x = lw + 1;
    bar(p, x, pct, bw);
    x += bw + 1;
    x += vw - ulen(value);
    x += p.txt(x, value, pct_color(pct));
    x += 1;
    size_t rl = ulen(right);
    if (rw > rl) x += rw - rl;
    p.txt(x, right, Style::plain());
    p.nl();
}

// RAM split as Activity Monitor shows it: app, wired, compressed, cached
// files and free, as one stacked bar plus a legend line.
void ram_stacked(P& p, const Dir& d, double mt, std::string_view right, size_t rw, bool linux_) {
    struct Seg {
        std::string_view name;
        double v;
        Style st;
    };
    double app_ = d.get("mem.app").value_or(0);
    double wired = d.get("mem.wired").value_or(0);
    OptD comp_v = d.get("mem.comp");
    if (!comp_v) comp_v = d.get("zram.mem");
    double comp = comp_v.value_or(0);
    double fr = d.get("mem.free").value_or(0);
    double rest = std::fmax(0, mt - app_ - wired - comp - fr);
    double cache = std::fmin(d.get("mem.cache").value_or(rest), rest);
    const Seg all[4] = {{linux_ ? "used" : "app", app_, Style::fgc(kYellow)},
                        {linux_ ? "kernel" : "wired", wired, Style::fgc(kRed)},
                        {linux_ ? "zram" : "comp", comp, Style::fgc(kMagenta)},
                        {"cache", cache, Style::fgc(kCyan)}};
    std::vector<Seg> segs;
    for (size_t i = 0; i < 4; i++) {
        if (i == 2 && !comp_v) continue;
        segs.push_back(all[i]);
    }
    double used = app_ + wired + comp;
    double pct = 100 * used / mt;
    std::string value = fmtc(24, "{}%", zdw(pct, 0, 3, '>'));
    size_t vw = maxz(4, ulen(value));
    size_t need = 4 + 1 + 1 + vw + 1 + rw;
    size_t bw = p.w > need + 4 ? p.w - need : 4;
    p.txt(0, "RAM", Style::strong());
    size_t x = 5;
    double acc = 0;
    size_t drawn = 0;
    for (const Seg& sg : segs) {
        acc += sg.v;
        auto upto = static_cast<size_t>(std::round(clampd(acc / mt, 0, 1) * static_cast<double>(bw)));
        if (upto > drawn) {
            p.rep(x + drawn, 0x2588, upto - drawn, sg.st);
            drawn = upto;
        }
    }
    if (bw > drawn) p.rep(x + drawn, 0x2591, bw - drawn, Style::dimmed());
    x += bw + 1;
    x += vw - ulen(value);
    x += p.txt(x, value, pct_color(pct));
    x += 1;
    size_t rl = ulen(right);
    if (rw > rl) x += rw - rl;
    p.txt(x, right, Style::plain());
    p.nl();
    size_t lx = 4;
    bool broke = false;
    for (const Seg& sg : segs) {
        std::string t = fmtc(32, "{} {}", sg.name, human(sg.v * 1048576));
        if (lx > 5) lx += 1;
        if (lx + 1 + ulen(t) > p.w) {
            broke = true;
            break;
        }
        lx += p.txt(lx, "■", sg.st);
        lx += p.txt(lx, t, Style::dimmed());
        lx += 1;
    }
    if (!broke) {
        std::string t = fmtc(32, "free {}", human(fr * 1048576));
        if (lx > 5) lx += 1;
        if (lx + ulen(t) <= p.w) p.txt(lx, t, Style::dimmed());
    }
    p.nl();
}

// Multi-row block graph of the last w values, h rows tall.
void bgraph(P& p, const Src& src, size_t h, double top, std::optional<Style> tint) {
    size_t w = p.w;
    for (size_t r = h; r > 0;) {
        r--;
        if (!p.dry) {
            for (size_t i = 0; i < w; i++) {
                float v = src.at(w, i);
                size_t lv = 0;
                if (!std::isnan(v)) {
                    double frac = top > 0 ? std::fmax(0, double{v}) / top : 0;
                    lv = static_cast<size_t>(std::round(std::fmin(1.0, frac) * static_cast<double>(h * 8)));
                    if (v > 0 && lv == 0) lv = 1;
                }
                size_t cell = lv > r * 8 ? minz(8, lv - r * 8) : 0;
                if (cell > 0) {
                    Style st = tint ? *tint : (top == 100 ? pct_color(std::isnan(v) ? OptD() : OptD(v)) : Style::dimmed());
                    p.put(i, kBlocks[cell], st);
                } else if (r == 0) {
                    p.put(i, 0x2581, Style::dimmed());
                }
            }
        }
        p.nl();
    }
}

// max of the last n values of a slice (ZSrc.max)
float slice_max(std::span<const float> v, size_t n) {
    float m = 0;
    size_t k = minz(n, v.size());
    for (size_t i = v.size() - k; i < v.size(); i++)
        if (!std::isnan(v[i]) && v[i] > m) m = v[i];
    return m;
}

// Narrow layouts: per-core percentages as compact numbers that wrap.
void core_numbers(P& p, std::span<const double> cores, std::optional<size_t> brk) {
    size_t x = 0;
    for (size_t i = 0; i < cores.size(); i++) {
        double v = cores[i];
        std::string t = std::format("{}", static_cast<unsigned>(std::round(clampd(v, 0, 100))));
        bool sep = brk && *brk == i && i > 0;
        size_t need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.size();
        if (x > 0 && x + need > p.w) {
            p.nl();
            x = 0;
        }
        if (x > 0) x += 1;
        if (sep) {
            p.put(x, 0x2502, Style::dimmed());
            x += 2;
        }
        x += p.txt(x, t, pct_color(v));
    }
    p.nl();
}

void core_strip(P& p, std::span<const double> cores, size_t h, std::optional<size_t> groups) {
    size_t n = cores.size();
    if (n == 0) return;
    size_t w = p.w;
    size_t gap = 2 * n - 1 <= w ? 1 : 0;
    size_t room = subz(w, groups ? 1 : 0);
    size_t cw = std::clamp<size_t>(subz((room + gap) / n, gap), 1, 5);
    size_t per_line = maxz(1, (w + gap) / (cw + gap));
    std::optional<size_t> brk;
    if (groups && gap == 1 && n * (cw + gap) + 1 <= w) brk = *groups;
    for (size_t start = 0; start < n; start += per_line) {
        size_t end = minz(n, start + per_line);
        for (size_t r = h; r > 0;) {
            r--;
            size_t x = 0;
            for (size_t i = start; i < end; i++) {
                double v = cores[i];
                if (brk && i == *brk) {
                    p.put(x, 0x2502, Style::dimmed());
                    x += 1;
                }
                auto lv = static_cast<size_t>(std::round(clampd(v, 0, 100) / 100 * static_cast<double>(h * 8)));
                if (v >= 1 && lv == 0) lv = 1;
                size_t cell = lv > r * 8 ? minz(8, lv - r * 8) : 0;
                if (cell > 0) p.rep(x, kBlocks[cell], cw, pct_color(v));
                else if (r == 0) p.rep(x, 0x2581, cw, Style::dimmed());
                x += cw;
                if (gap == 1 && i < end - 1) x += 1;
            }
            p.nl();
        }
        if (cw >= 2) {
            size_t x = 0;
            for (size_t i = start; i < end; i++) {
                double v = cores[i];
                if (brk && i == *brk) {
                    p.put(x, 0x2502, Style::dimmed());
                    x += 1;
                }
                auto pct = static_cast<unsigned>(std::round(clampd(v, 0, 100)));
                unsigned cap = cw >= 3 ? 100u : 99u;
                std::string nb = cw >= 4 ? std::format("{}%", pct) : std::format("{}", std::min(pct, cap));
                size_t pad = subz(cw, nb.size());
                p.txt(x + pad, nb, pct_color(v));
                x += cw;
                if (gap == 1 && i < end - 1) x += 1;
            }
            p.nl();
        }
    }
}

size_t right_width(size_t w) { return std::clamp<size_t>(w / 3, 6, 13); }

Src pick_src(const App& app, const Hist& h, const std::array<float, kZCap>& z) {
    return app.zoomed() ? Src::slice(app.zs(z)) : Src::hist(h);
}

void cpu_panel(App& app, P& p, size_t gh) {
    const Dir& d = app.dir;
    section(p, app.cpu_model());
    size_t rw = right_width(p.w);
    OptD t = d.get("t.cpu");
    std::string tb = t ? fmtc(16, "{}°C", zd(*t, 0)) : std::string();
    OptD cpu = app.zoomed() ? last_z(app.zs(app.z.cpu)) : d.get("cpu");
    bar_line(p, "CPU", cpu, tb, rw, std::nullopt, 4);
    if (gh > 0) bgraph(p, pick_src(app, app.h_cpu, app.z.cpu), gh, 100, std::nullopt);
    std::vector<double> cores;
    for (size_t nc = 0; nc < 256; nc++) {
        std::string nb = std::format("c.{}", nc);
        OptD v = d.get(nb);
        if (!v) {
            if (!d.has(nb)) break;
            cores.push_back(0);
            continue;
        }
        cores.push_back(*v);
    }
    size_t nc = cores.size();
    if (nc > 0) {
        size_t ch = gh == 0 ? 1 : gh <= 4 ? 2 : 3;
        // cores.e comes from the daemon: never more than the cores shown
        std::optional<size_t> ne;
        if (OptD e = app.info.num("cores.e")) ne = *e <= 0 ? 0 : *e >= static_cast<double>(nc) ? nc : static_cast<size_t>(*e);
        if (app.narrow) core_numbers(p, cores, ne);
        else core_strip(p, cores, ch, ne);
        size_t top = 0, hot = 0;
        for (size_t i = 0; i < nc; i++) {
            if (cores[i] > cores[top]) top = i;
            if (cores[i] >= 90) hot++;
        }
        std::string eb;
        OptD ce = d.get("cpu.e"), cp = d.get("cpu.p");
        if (ce && cp) eb = fmtc(48, "E {}%  P {}%  ·  ", zd(*ce, 0), zd(*cp, 0));
        std::string lb = hot > 0 ? fmtc(160, "{}max c{} {}%  ·  {} of {} ≥90%", eb, top, zd(cores[top], 0), hot, nc)
                                 : fmtc(160, "{}max c{} {}%  ·  {} cores", eb, top, zd(cores[top], 0), nc);
        p.txt(0, lb, Style::dimmed());
        p.nl();
    }
    if (OptD mt = d.get("mem.total")) {
        double mu = d.get("mem.used").value_or(0);
        std::string right = fmtc(40, "{}/{}", human(mu * 1048576), human(*mt * 1048576));
        bool linux_ = app.info.get("os") == std::optional<std::string_view>("linux");
        if (d.get("mem.app") && *mt > 0) ram_stacked(p, d, *mt, right, rw, linux_);
        else bar_line(p, "RAM", *mt > 0 ? OptD(100 * mu / *mt) : std::nullopt, right, rw, std::nullopt, 4);
        if (gh > 0) bgraph(p, pick_src(app, app.h_ram, app.z.ram), maxz(1, gh / 2), 100, std::nullopt);
    }
    if (OptD stot = d.get("swap.total"); stot && *stot > 0) {
        double su = d.get("swap.used").value_or(0);
        std::string right = fmtc(40, "{}/{}", human(su * 1048576), human(*stot * 1048576));
        bar_line(p, "SWAP", 100 * su / *stot, right, rw, std::nullopt, 4);
    }
    if (OptD pm = d.get("psi.mem"); pm && *pm >= 1) {
        p.txt(0, fmtc(96, "memory pressure {}% stalled  io {}%", zd(*pm, 0), zd(d.get("psi.io").value_or(0), 0)),
              Style::fgc(kYellow));
        p.nl();
    }
}

void gpu_panel(App& app, P& p, size_t gh, const GpuDesc& g, size_t gi) {
    const Dir& d = app.dir;
    const std::string& pre = g.prefix;
    section(p, g_privacy >= 2 ? std::string_view("GPU") : std::string_view(g.name));
    size_t rw = right_width(p.w);
    OptD t = d.get(g.kind == GpuKind::Amd ? std::string("t.agpu") : std::format("{}.t", pre));
    std::string tb = t ? fmtc(16, "{}°C", zd(*t, 0)) : std::string();
    OptD util = app.zoomed() ? last_z(app.zs(app.z.gpu[gi])) : d.get(std::format("{}.u", pre));
    bar_line(p, "GPU", util, tb, rw, std::nullopt, 4);
    if (gh > 0) bgraph(p, pick_src(app, app.h_gpu[gi], app.z.gpu[gi]), gh, 100, std::nullopt);
    struct M {
        std::string_view label, used, total;
    };
    std::vector<M> mems;
    if (g.kind == GpuKind::Amd) mems = {{"VRAM", "vram", "vramt"}, {"SHRD", "gtt", "gttt"}};
    else mems = {{g.kind == GpuKind::Nvidia ? "VRAM" : "GMEM", "mem", "memt"}};
    for (const M& m : mems) {
        OptD used = d.get(std::format("{}.{}", pre, m.used));
        if (!used) continue;
        OptD total = d.get(std::format("{}.{}", pre, m.total));
        if (!total || *total <= 0) continue;
        std::string right = fmtc(40, "{}/{}", human(*used * 1048576), human(*total * 1048576));
        bar_line(p, m.label, 100 * *used / *total, right, rw, std::nullopt, 4);
    }
    if (g.kind == GpuKind::Nvidia) {
        OptD sm = d.get(std::format("{}.sm", pre));
        OptD thr = d.get(std::format("{}.thr", pre));
        if (sm) {
            // remote value: clamped (Zig 4b59f09 panicked on a negative value)
            uint32_t tt = !thr || !(*thr > 0) ? 0 : *thr >= 4294967295.0 ? UINT32_MAX : static_cast<uint32_t>(*thr);
            std::string_view why = (tt & 0x20) || (tt & 0x40) ? "  thermal throttle" : (tt & 0x4) ? "  power cap" : "";
            p.txt(0, fmtc(96, "{} MHz{}", zd(*sm, 0), why), !why.empty() ? Style::fgc(kYellow) : Style::dimmed());
            p.nl();
        }
    }
}

void power_panel(App& app, P& p, size_t gh) {
    Power pw = power_of(app.info, Look::dir(app.dir));
    section(p, "Power");
    size_t x = p.txt(0, "↯ ", Style::fgc(kYellow));
    if (pw.total) {
        x += p.txt(x, watts_str(*pw.total), Style::strong());
        x += p.txt(x, fmtc(96, " total · {}", pw.label), Style::dimmed());
    } else {
        x += p.txt(x, "total n/a", Style::dimmed());
    }
    std::string eb;
    if (OptD b = app.dir.get("batt")) {
        double ac = app.dir.get("ac").value_or(0);
        eb = fmtc(96, "batt {}%{}", zd(*b, 0), ac > 0 ? " AC" : "");
    }
    if (!eb.empty() && x + 2 + ulen(eb) <= p.w) p.txt(p.w - ulen(eb), eb, Style::dimmed());
    p.nl();
    Style yel = Style::fgc(kYellow);
    if (gh > 0) {
        if (app.zoomed()) {
            auto z = app.zs(app.z.watts);
            bgraph(p, Src::slice(z), maxz(1, gh / 2), std::fmax(slice_max(z, p.w), 1), yel);
        } else if (app.h_watts.max(p.w) > 0) {
            double limits = 0;
            for (const PPart& pt : pw.parts) limits += pt.limit.value_or(0);
            bgraph(p, Src::hist(app.h_watts), maxz(1, gh / 2),
                   std::fmax(std::fmax(double{app.h_watts.max(p.w)}, limits), 1), yel);
        }
    }
    double ref = pw.total.value_or(1);
    size_t lw = 4;
    for (const PPart& pt : pw.parts) {
        ref = std::fmax(ref, pt.w.value_or(0));
        lw = maxz(lw, pt.label.size());
    }
    size_t rw = right_width(p.w);
    for (const PPart& pt : pw.parts) {
        if (!pt.w) {
            bar_line(p, pt.label, std::nullopt, "", rw, "n/a", lw);
            continue;
        }
        std::string rb;
        if (pt.limit) rb = fmtc(32, "of {}W", zd(*pt.limit, 0));
        else if (pw.total) rb = fmtc(32, "{}% of total", zd(100 * *pt.w / ref, 0));
        std::string vb = watts_str(*pt.w);
        bar_line(p, pt.label, 100 * *pt.w / pt.limit.value_or(ref), rb, rw, vb, lw);
    }
    if (OptD price = app.info.num("price_per_kwh")) {
        std::string_view cur = app.info.get("currency").value_or("$");
        if (app.zoomed()) {
            p.txt(0,
                  fmtc(128, "{} window: {} kWh = {}{} ({}{}/kWh)", kModeName[app.mode], zd(app.z.kwh, 2), cur,
                       zd(app.z.kwh * *price, 2), cur, zd(*price, 2)),
                  Style::dimmed());
            p.nl();
        } else if (pw.total) {
            double t = *pw.total;
            bool wall_known = pw.label == "whole Mac";
            double base = app.info.num("baseline_watts").value_or(30);
            double eff = app.info.num("psu_efficiency").value_or(0.9);
            OptD plug = app.dir.get("p.wall");
            double wall = plug ? *plug : wall_known ? t : (t + base) / eff;
            p.txt(0,
                  fmtc(128, "{}{}/h · {}{}/day at {}{}W{}", cur, zd(wall / 1000 * *price, 3), cur,
                       zd(wall * 24 / 1000 * *price, 2), plug || wall_known ? "" : "≈", zd(wall, 0),
                       plug ? " wall" : wall_known ? "" : " wall est."),
                  Style::dimmed());
            p.nl();
        }
    }
    if (!pw.note.empty()) {
        p.txt(0, pw.note, Style::dimmed());
        p.nl();
    }
}

// Disks: rates and busy % per physical disk, then space per filesystem.
// False when the host reports neither.
bool disk_panel(App& app, P& p) {
    const Dir& d = app.dir;
    bool any = std::ranges::any_of(d.names, [](const std::string& n) { return n.starts_with("d.") || n.starts_with("fs."); });
    if (!any) return false;
    section(p, "Disk");
    size_t rw = right_width(p.w);
    size_t lw = 4;
    for (const std::string& name : d.names)
        // columns, saturating (Zig 627a5cd; it underflowed on "d.u" before)
        if (name.starts_with("d.") && name.ends_with(".u")) lw = maxz(lw, minz(subz(ulen(name), 4), 10));
    size_t disk_i = 0;
    for (const std::string& name : d.names) {
        if (!name.starts_with("d.") || !name.ends_with(".u") || name.size() < 4) continue;
        std::string_view dn = std::string_view(name).substr(2, name.size() - 4);
        std::string kr = fmtc(64, "d.{}.r", dn);
        if (kr.empty()) continue;
        std::string kw = fmtc(64, "d.{}.w", dn);
        if (kw.empty()) continue;
        double r = d.get(kr).value_or(0), w = d.get(kw).value_or(0);
        OptD u = d.get(name);
        std::string right = fmtc(48, "▼{} ▲{}", human(r * 1024), human(w * 1024));
        disk_i++;
        std::string shown = masked(2, "disk", disk_i, dn);
        bar_line(p, ucut(shown, lw), u, right, maxz(rw, ulen(right)), std::nullopt, lw);
    }
    size_t vol_i = 0;
    for (const std::string& name : d.names) {
        if (!name.starts_with("fs.") || !name.ends_with(".size") || name.size() < 8) continue;
        std::string_view lbl = std::string_view(name).substr(3, name.size() - 8);
        OptD size = d.get(name);
        if (!size) continue;
        std::string ku = fmtc(64, "fs.{}.used", lbl);
        if (ku.empty()) continue;
        OptD used = d.get(ku);
        if (!used) continue;
        std::string right = fmtc(40, "{}/{}", human(*used * 1048576), human(*size * 1048576));
        vol_i++;
        std::string vl = masked(2, "vol", vol_i, lbl);
        bar_line(p, ucut(vl, lw), *size > 0 ? OptD(100 * *used / *size) : std::nullopt, right, maxz(rw, ulen(right)),
                 std::nullopt, lw);
    }
    return true;
}

void net_panel(App& app, P& p, size_t gh) {
    section(p, "Network");
    Derived d = app.derive(Look::dir(app.dir));
    size_t half = p.w / 2;
    size_t x = p.txt(0, "▼ ", Style::fgc(kCyan));
    p.txt(x, human(d.rx.value_or(0), "/s"), Style::strong());
    x = half;
    x += p.txt(x, "▲ ", Style::fgc(kMagenta));
    p.txt(x, human(d.tx.value_or(0), "/s"), Style::strong());
    p.nl();
    size_t nh = gh > 0 ? maxz(1, gh / 2) : 1;
    double top = 0;
    Style cy = Style::fgc(kCyan), mg = Style::fgc(kMagenta);
    if (app.zoomed()) {
        auto zr = app.zs(app.z.rx), zt = app.zs(app.z.tx);
        top = std::fmax(1, std::fmax(slice_max(zr, p.w), slice_max(zt, p.w)));
        bgraph(p, Src::slice(zr), nh, top, cy);
        bgraph(p, Src::slice(zt), nh, top, mg);
    } else {
        top = std::fmax(1, std::fmax(app.h_rx.max(p.w), app.h_tx.max(p.w)));
        bgraph(p, Src::hist(app.h_rx), nh, top, cy);
        bgraph(p, Src::hist(app.h_tx), nh, top, mg);
    }
    std::string line = fmtc(96, "peak {}", human(top, "/s"));
    OptD ts_rx, ts_tx;
    for (const std::string& name : app.dir.names) {
        size_t n = name.size();
        if (!name.starts_with("n.") || n < 6) continue;
        if (n - 5 >= 256) continue;
        std::string_view ifn = std::string_view(name).substr(2, n - 5);
        if (app.iface_kind(ifn) != "tailscale") continue;
        if (name.ends_with(".rx")) ts_rx = ts_rx.value_or(0) + app.dir.get(name).value_or(0) * 1024;
        if (name.ends_with(".tx")) ts_tx = ts_tx.value_or(0) + app.dir.get(name).value_or(0) * 1024;
    }
    if (ts_rx || ts_tx) {
        std::string l2 = fmtc(128, "{}  ·  {} ▼{} ▲{}", line, vpn_label(), human(ts_rx.value_or(0), "/s"), human(ts_tx.value_or(0), "/s"));
        if (!l2.empty()) line = l2;
    }
    if (app.zoomed()) {
        std::string tb1 = fmt_local(app.z.start), tb2 = fmt_local(app.z.end);
        std::string l3 = fmtc(160, "{}  ·  {} → {} ({})", line, sub(tb1, 5), sub(tb2, 5), app.z.tier);
        if (!l3.empty()) line = l3;
    }
    p.txt(0, line, Style::dimmed());
    p.nl();
}

// Draw panel k (cpu, gpus, power, network, disk); its height, or nullopt when absent.
std::optional<size_t> panel(App& app, size_t k, P p, size_t gh) {
    auto gd = app.gpus();
    size_t ng = gd.size();
    if (k == 0) cpu_panel(app, p, gh);
    else if (k <= ng) gpu_panel(app, p, gh, gd[k - 1], k - 1);
    else if (k == ng + 1) power_panel(app, p, gh);
    else if (k == ng + 2) net_panel(app, p, gh);
    else if (k == ng + 3) {
        if (!disk_panel(app, p)) return std::nullopt;
    } else {
        return std::nullopt;
    }
    return p.lines;
}

size_t panels(App& app, const P& p0, size_t gh, size_t* heights) {
    size_t n = 0;
    for (size_t i = 0; i < 2 + kMaxGpus + 3; i++)
        if (auto h = panel(app, i, p0, gh)) heights[n++] = *h;
    return n;
}

size_t two_col_height(const size_t* h, size_t n) {
    size_t hl = 0, hr = 0;
    for (size_t i = 0; i < n; i++) (hl <= hr ? hl : hr) += h[i];
    return maxz(hl, hr);
}

size_t layout_body(const Layout& l, const size_t* h, size_t n, size_t ncol) {
    size_t t[2] = {0, 0};
    for (size_t i = 0; i < n; i++) t[ncol == 1 ? 0 : l.side[i]] += h[i];
    return maxz(t[0], t[1]);
}

void header(App& app, const Derived& d, size_t w) {
    Screen& s = app.scr;
    std::string host = app.host_name();
    std::string clock = local_hms(app.last_t > 0 ? app.last_t : now_s());
    std::string pw = d.watts ? fmtc(32, "↯{}", watts_str(*d.watts)) : std::string();
    size_t used = ulen(host) + clock.size() + ulen(pw);
    size_t gap = w > used ? w - used : 1;
    size_t x = s.text(0, 0, host, Style::strong(), w);
    std::string cl = app.cached_label();
    if (!cl.empty() && x + ulen(cl) + 2 < gap / 2 + x) x += s.text(x, 0, cl, Style::dimmed(), w - x);
    x += gap / 2;
    x += s.text(x, 0, pw, Style::fgc(kYellow), w - minz(x, w));
    x += gap - gap / 2;
    s.text(x, 0, clock, Style::dimmed(), w - minz(x, w));
}

}  // namespace

// Sticky panel layout: graph height and each panel's column are chosen once
// per key; when the cached layout no longer fits, gh shrinks first.
size_t layout_plan(Layout& l, const LayoutKey& key, size_t rows, size_t ncol, const LayoutMeasure& measure,
                   size_t* heights) {
    if (l.valid && l.key == key) {
        size_t gh = l.gh;
        for (;;) {
            size_t np = measure(gh, heights);
            if (np != key.np) break;
            if (layout_body(l, heights, np, ncol) + 2 <= rows) {
                l.gh = gh;
                return np;
            }
            if (gh == 0) break;
            gh--;
        }
    }
    size_t gh = std::clamp<size_t>(rows / 3, 8, 30);
    size_t np = 0;
    for (;;) {
        np = measure(gh, heights);
        size_t b = 0;
        if (ncol == 1)
            for (size_t i = 0; i < np; i++) b += heights[i];
        else
            b = two_col_height(heights, np);
        if (b + 2 <= rows || gh == 0) break;
        gh--;
    }
    size_t hl = 0, hr = 0;
    for (size_t i = 0; i < np; i++) {
        if (ncol == 1 || hl <= hr) {
            l.side[i] = 0;
            hl += heights[i];
        } else {
            l.side[i] = 1;
            hr += heights[i];
        }
    }
    l.gh = gh;
    l.key = key;
    l.valid = true;
    return np;
}

void classic_draw(App& app) {
    Screen& s = app.scr;
    if (auto lm = app.loading_msg()) {
        s.text(0, 0, app.host_name(), Style::strong(), s.w);
        s.text(subz(s.w, ulen(*lm)) / 2, s.h / 2, *lm, Style::dimmed(), s.w);
        app.footer(s.h - 1, s.w);
        return;
    }
    size_t cols = s.w, rows = s.h;
    size_t ncol = cols < 84 ? 1 : 2;
    size_t colw = ncol == 1 ? minz(cols, 72) : (cols - 3) / 2;
    app.narrow = ncol == 1;
    std::array<size_t, 16> heights{};
    P p0{&s, 0, colw, 0, true, 0};
    LayoutKey key{cols, rows, app.host_i, panels(app, p0, 0, heights.data()), app.gpus().size(), 0};
    size_t np = layout_plan(app.layout, key, rows, ncol,
                            [&](size_t gh, size_t* out) { return panels(app, p0, gh, out); }, heights.data());
    size_t gh = app.layout.gh;
    Derived d = app.derive(Look::dir(app.dir));
    header(app, d, ncol == 1 ? colw : cols);
    if (ncol == 1) {
        size_t y = 1;
        for (size_t pi = 0; pi < np; pi++) {
            panel(app, pi, P{&s, 0, colw, y, false, 0}, gh);
            y += heights[pi];
        }
        app.footer(y, colw);
    } else {
        size_t yl = 1, yr = 1;
        for (size_t pi = 0; pi < np; pi++) {
            if (app.layout.side[pi] == 0) {
                panel(app, pi, P{&s, 0, colw, yl, false, 0}, gh);
                yl += heights[pi];
            } else {
                panel(app, pi, P{&s, colw + 3, colw, yr, false, 0}, gh);
                yr += heights[pi];
            }
        }
        size_t bottom = maxz(yl, yr);
        for (size_t y = 1; y < minz(bottom, rows); y++) s.put(colw + 1, y, 0x2502, Style::dimmed());
        app.footer(bottom, cols);
    }
}

}  // namespace vitals
