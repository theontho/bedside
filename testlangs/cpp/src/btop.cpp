// btop-style view (btop.zig).
#include "btop.hpp"

#include <algorithm>
#include <cmath>

#include "btheme.hpp"
#include "tui_app.hpp"

namespace vitals {

namespace {

size_t minz(size_t a, size_t b) { return a < b ? a : b; }
size_t maxz(size_t a, size_t b) { return a > b ? a : b; }

// ------------------------------------------------------------ plan

// One row of boxes, full height: cpu, mem, disks, net, power, procs,
// sensors from the left. Boxes join in priority order while their minimum
// widths fit; the spare width is shared by weight.
BPlan strip_plan(size_t w, size_t avail, bool has_power, const BoxOpts& o) {
    static constexpr size_t mins[7] = {30, 22, 22, 22, 24, 44, 28};  // cpu mem disks net power procs sensors
    static constexpr size_t weights[7] = {60, 16, 12, 14, 14, 40, 18};
    static constexpr size_t order[7] = {0, 1, 3, 4, 2, 5, 6};
    bool present[7] = {true, true, true, true, has_power, o.procs, o.sensors};
    bool on[7] = {};
    size_t used = 0;
    for (size_t i : order) {
        if (!present[i] || (i != 0 && used + mins[i] > w)) continue;
        on[i] = true;
        used += minz(mins[i], w);
    }
    size_t wsum = 0;
    for (size_t i = 0; i < 7; i++)
        if (on[i]) wsum += weights[i];
    size_t spare = subz(w, used);
    size_t ws[7] = {};
    size_t left = spare;
    for (size_t i = 0; i < 7; i++)
        if (on[i]) {
            size_t extra = spare * weights[i] / wsum;
            ws[i] = minz(mins[i], w) + extra;
            left -= extra;
        }
    ws[0] += left;
    Rect rects[7];
    size_t x = 0;
    for (size_t i = 0; i < 7; i++) {
        rects[i] = Rect{x, 0, ws[i], on[i] ? avail : 0};
        x += ws[i];
    }
    BPlan p;
    p.kind = BKind::Strip;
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

// Wide with the process and sensors boxes: cpu on top; on the left a row of
// mem | disks | net and a row of power | sensors; processes take the right
// 36% at full height.
BPlan wide_panels(size_t w, size_t avail, const BoxOpts& o) {
    const size_t ch = maxz(10, avail * 34 / 100);
    const size_t rest = avail - ch;
    const size_t pw = o.procs ? w * 36 / 100 : 0;
    const size_t lw = w - pw;
    const bool row2 = o.has_power || o.sensors;
    const size_t mh = row2 ? rest * 48 / 100 : rest;
    const size_t bh = rest - mh;
    BPlan p;
    p.kind = BKind::Wide;
    p.cpu = Rect{0, 0, w, ch};
    p.footer_y = avail;
    const size_t mw = lw * 32 / 100, dw = lw * 32 / 100;
    p.mem = Rect{0, ch, mw, mh};
    p.disks = Rect{mw, ch, dw, mh};
    p.net = Rect{mw + dw, ch, lw - mw - dw, mh};
    const size_t by = ch + mh;
    if (o.has_power && o.sensors) {
        const size_t ww = lw * 38 / 100;
        p.power = Rect{0, by, ww, bh};
        p.sensors = Rect{ww, by, lw - ww, bh};
    } else if (o.has_power) {
        p.power = Rect{0, by, lw, bh};
    } else if (o.sensors) {
        p.sensors = Rect{0, by, lw, bh};
    }
    if (o.procs) p.procs = Rect{lw, ch, pw, rest};
    return p;
}

// Heights a stacked box needs to be readable (cpu mem disks net gpu power
// procs sensors): a narrow window that cannot give every present box this
// much gets a page this tall that scrolls.
constexpr size_t kTallH[8] = {14, 8, 7, 8, 9, 9, 14, 9};

BPlan from8(BKind kind, const Rect (&r)[8], size_t footer_y) {
    BPlan p;
    p.kind = kind;
    p.cpu = r[0];
    p.mem = r[1];
    p.disks = r[2];
    p.net = r[3];
    p.gpu = r[4];
    p.power = r[5];
    p.procs = r[6];
    p.sensors = r[7];
    p.footer_y = footer_y;
    return p;
}

}  // namespace

bool btop_fits(size_t w, size_t h) { return w >= 16 && h >= 2; }

BKind btop_kind_of(size_t w, size_t h) {
    if (h < 6) return BKind::Ticker;
    if (h < 24 && w >= 48) return BKind::Strip;
    if (w >= 150) return BKind::Wide;
    if (w >= 100) return BKind::Medium;
    if (h < 12) return BKind::Strip;
    return BKind::Narrow;
}

BPlan btop_plan(size_t w, size_t h, bool has_gpu, bool has_power) {
    BoxOpts o;
    o.has_gpu = has_gpu;
    o.has_power = has_power;
    return btop_plan_with(w, h, o);
}

BPlan btop_plan_with(size_t w, size_t h, const BoxOpts& o) {
    const bool has_gpu = o.has_gpu, has_power = o.has_power;
    const bool panels = (o.procs || o.sensors) && !has_gpu;
    BPlan p;
    if (h < 6) {
        p.kind = BKind::Ticker;
        p.footer_y = h;
        return p;
    }
    size_t avail = h >= 12 ? h - 1 : h;
    const BoxOpts none{};
    if (h < 24 && w >= 48) return strip_plan(w, avail, has_power, panels && !o.flip ? o : none);
    if (w >= 150 && panels && !o.flip) return wide_panels(w, avail, o);
    bool bottom = has_gpu || has_power;
    if (w >= 100) {
        bool wide = w >= 150;
        size_t ch = 0;
        if (bottom) {
            ch = maxz(10, avail * (wide ? 34 : 32) / 100);
        } else {
            ch = avail * 45 / 100;
            if (ch < 10) ch = 10;
            if (ch > avail - 10) ch = avail - 10;
        }
        size_t rest = avail - ch;
        size_t mh = bottom ? rest * 52 / 100 : rest;
        size_t bh = rest - mh;
        p.kind = wide ? BKind::Wide : BKind::Medium;
        p.cpu = Rect{0, 0, w, ch};
        p.footer_y = avail;
        if (wide) {
            size_t mw = w * 27 / 100, dw = w * 30 / 100;
            p.mem = Rect{0, ch, mw, mh};
            p.disks = Rect{mw, ch, dw, mh};
            p.net = Rect{mw + dw, ch, w - mw - dw, mh};
        } else {
            size_t lw = w * 45 / 100, dh = mh / 2;
            p.mem = Rect{0, ch, lw, mh - dh};
            p.disks = Rect{0, ch + mh - dh, lw, dh};
            p.net = Rect{lw, ch, w - lw, mh};
        }
        size_t by = ch + mh;
        if (has_gpu && has_power) {
            size_t gw = w * 55 / 100;
            p.gpu = Rect{0, by, gw, bh};
            p.power = Rect{gw, by, w - gw, bh};
        } else if (has_gpu) {
            p.gpu = Rect{0, by, w, bh};
        } else if (has_power) {
            p.power = Rect{0, by, w, bh};
        }
        // medium with `o`: processes in the net area, sensors in the disks one
        if (!wide && panels && o.flip) {
            if (o.procs) {
                p.procs = p.net;
                p.net = Rect{};
                if (o.sensors) {
                    p.sensors = p.disks;
                    p.disks = Rect{};
                }
            } else {
                p.sensors = p.net;
                p.net = Rect{};
            }
        }
        return p;
    }
    if (h < 12) return strip_plan(w, avail, has_power, panels && !o.flip ? o : none);
    // narrow: stacked; boxes join in priority order while their minimum
    // heights fit, then the rest is shared by weight
    static constexpr size_t order[8] = {0, 1, 3, 4, 5, 2, 6, 7};
    static constexpr size_t mins[8] = {8, 4, 4, 5, 5, 5, 6, 5};
    static constexpr size_t weights[8] = {30, 14, 12, 14, 15, 15, 24, 14};
    const bool on_p = panels && !o.flip;
    bool present[8] = {true, true, true, true, has_gpu, has_power, on_p && o.procs, on_p && o.sensors};
    bool on[8] = {};
    size_t used = 0;
    for (size_t i : order) {
        if (!present[i] || used + mins[i] > avail) continue;
        on[i] = true;
        used += mins[i];
    }
    size_t wsum = 0;
    for (size_t i = 0; i < 8; i++)
        if (on[i]) wsum += weights[i];
    size_t hs[8] = {};
    size_t left = avail - used;
    for (size_t i = 0; i < 8; i++)
        if (on[i]) {
            hs[i] = mins[i] + (avail - used) * weights[i] / wsum;
            left -= hs[i] - mins[i];
        }
    hs[0] += left;
    Rect rects[8];
    size_t y = 0;
    for (size_t i = 0; i < 8; i++) {
        rects[i] = Rect{0, y, on[i] ? w : 0, hs[i]};
        y += hs[i];
    }
    return from8(BKind::Narrow, rects, avail);
}

std::optional<BPlan> btop_tall_plan(size_t w, size_t avail, const BoxOpts& o) {
    const bool panels = (o.procs || o.sensors) && !o.has_gpu && !o.flip;
    const bool present[8] = {true, true, true, true, o.has_gpu, o.has_power, panels && o.procs, panels && o.sensors};
    size_t total = 0;
    for (size_t i = 0; i < 8; i++) total += present[i] ? kTallH[i] : 0;
    if (total <= avail) return std::nullopt;
    Rect rects[8];
    size_t y = 0;
    for (size_t i = 0; i < 8; i++) {
        const size_t hh = present[i] ? kTallH[i] : 0;
        rects[i] = Rect{0, y, present[i] ? w : 0, hh};
        y += hh;
    }
    return from8(BKind::Narrow, rects, total);
}

namespace {

// ------------------------------------------------------------ colours

const Theme& T() { return btheme::cur; }
Style st(Ink k) { return Style::ink(k); }
constexpr Style plain{};
constexpr Style bold{0, 0, true, false};
Style title_st() { return {T().title, 0, true, false}; }
Style hi_st() { return {T().hi_fg, 0, true, false}; }
Style gtext() { return st(T().graph_text); }
Style div_st() { return st(T().div_line); }
Style inactive() { return st(T().inactive_fg); }
Style warn_st() { return st(T().available.e); }
Style pct_style(OptD p) {
    if (!p) return inactive();
    return st(grad_at(T().cpu, *p / 100));
}
Style temp_style(double t) { return st(grad_at(T().temp, t / 100)); }
Ink avg_ink(Ink a, Ink b) {
    return ink_rgb(static_cast<uint8_t>((unsigned{ink_r(a)} + ink_r(b)) / 2),
                   static_cast<uint8_t>((unsigned{ink_g(a)} + ink_g(b)) / 2),
                   static_cast<uint8_t>((unsigned{ink_b(a)} + ink_b(b)) / 2));
}
Ink pwr_box_ink() { return avg_ink(T().mem_box, T().proc_box); }

void paint_theme(Screen& s) {
    Ink fg = T().main_fg, bgk = T().main_bg;
    bool paint_bg = btheme::opts.background;
    for (size_t i = 0; i < s.w * s.h; i++) {
        Cell& c = s.back[i];
        if (ink_kind(c.st.fg) == kInkDefault) c.st.fg = fg;
        if (paint_bg && ink_kind(c.st.bg) == kInkDefault) c.st.bg = bgk;
    }
}

// ------------------------------------------------------------ region writer

struct Reg {
    Screen* s;
    Rect r;

    void put(size_t x, size_t y, uint32_t ch, Style sty) const {
        if (x >= r.w || y >= r.h) {
            s->clipped++;
            return;
        }
        s->put(r.x + x, r.y + y, ch, sty);
    }
    size_t text(size_t x, size_t y, std::string_view str, Style sty) const {
        if (str.empty()) return 0;
        if (x >= r.w || y >= r.h) {
            s->clipped++;
            return 0;
        }
        return s->text(r.x + x, r.y + y, str, sty, r.w - x);
    }
    void text_r(size_t end, size_t y, std::string_view str, Style sty) const {
        size_t n = ulen(str);
        if (n > end) return;
        text(end - n, y, str, sty);
    }
    [[nodiscard]] Reg sub(size_t x, size_t y, size_t w, size_t h) const {
        size_t cx = minz(x, r.w), cy = minz(y, r.h);
        return Reg{s, Rect{r.x + cx, r.y + cy, minz(w, r.w - cx), minz(h, r.h - cy)}};
    }
    void graph(size_t x, size_t y, size_t w, size_t h, const Src& src, const GOpts& o) const {
        if (w == 0 || h == 0) return;
        if (x + w > r.w || y + h > r.h) {
            s->clipped++;
            return;
        }
        graph_draw(*s, r.x + x, r.y + y, w, h, src, o);
    }
    void meter_g(size_t x, size_t y, size_t w, OptD pct, const Grad& grad) const {
        if (w == 0) return;
        if (x + w > r.w || y >= r.h) {
            s->clipped++;
            return;
        }
        graph_meter(*s, r.x + x, r.y + y, w, pct, MOpts{grad, T().meter_bg, false});
    }
    void meter(size_t x, size_t y, size_t w, OptD pct) const { meter_g(x, y, w, pct, T().cpu); }
};

GOpts go_main(double top, const Grad& grad, bool down) {
    GOpts o;
    o.top = top;
    o.grad = grad;
    o.down = down;
    return o;
}
GOpts go_mini(double top, const Grad& grad) {
    GOpts o;
    o.top = top;
    o.grad = grad;
    o.by_value = true;
    o.has_baseline = true;
    o.baseline = T().inactive_fg;
    return o;
}

// Skinny terminals (under 40 columns): boxes keep only their top rule.
bool bare = false;

void frame(Screen& s, Rect r, Ink col) {
    Reg g{&s, r};
    if (r.w < 2 || r.h < 2) return;
    Style b = st(col);
    if (bare) {
        for (size_t x = 0; x < r.w; x++) g.put(x, 0, 0x2500, b);
        return;
    }
    bool rd = btheme::opts.rounded;
    g.put(0, 0, rd ? 0x256D : 0x250C, b);
    g.put(r.w - 1, 0, rd ? 0x256E : 0x2510, b);
    g.put(0, r.h - 1, rd ? 0x2570 : 0x2514, b);
    g.put(r.w - 1, r.h - 1, rd ? 0x256F : 0x2518, b);
    for (size_t x = 1; x < r.w - 1; x++) {
        g.put(x, 0, 0x2500, b);
        g.put(x, r.h - 1, 0x2500, b);
    }
    for (size_t y = 1; y < r.h - 1; y++) {
        g.put(0, y, 0x2502, b);
        g.put(r.w - 1, y, 0x2502, b);
    }
}

struct Seg {
    std::string_view t;
    Style st;
};

size_t tag_width(std::initializer_list<Seg> segs) {
    size_t n = 2;
    for (const Seg& sg : segs) n += ulen(sg.t);
    return n;
}

// "┐text┌" set into the top border (or "┘text└" into the bottom one).
size_t tag(Screen& s, Rect r, size_t x, size_t y, Ink col, std::initializer_list<Seg> segs, bool bottom) {
    size_t w = tag_width(segs);
    if (x < 1 || x + w + 1 > r.w || w == 2) return 0;
    Reg g{&s, r};
    g.put(x, y, bottom ? 0x2518 : 0x2510, st(col));
    size_t cx = x + 1;
    for (const Seg& sg : segs) cx += g.text(cx, y, sg.t, sg.st);
    g.put(cx, y, bottom ? 0x2514 : 0x250C, st(col));
    return w;
}

size_t tag_r(Screen& s, Rect r, size_t end, size_t y, Ink col, std::initializer_list<Seg> segs, bool bottom) {
    size_t w = tag_width(segs);
    if (end < w + 1) return 0;
    return tag(s, r, end - w, y, col, segs, bottom);
}

void border_text(Screen& s, Rect r, size_t x, size_t y, std::string_view str, Style sty) {
    size_t n = ulen(str);
    if (x < 1 || x + n + 1 > r.w) return;
    Reg{&s, r}.text(x, y, str, sty);
}

Reg box(Screen& s, Rect r, Ink col, std::string_view num, std::string_view title) {
    Reg g{&s, r};
    if (r.w < 4 || r.h < 2) return g.sub(0, 0, 0, 0);
    frame(s, r, col);
    tag(s, r, 2, 0, col, {{num, hi_st()}, {title, title_st()}}, false);
    if (bare) return g.sub(0, 1, r.w, r.h - 1);
    return g.sub(1, 1, r.w - 2, r.h - 2);
}

// ------------------------------------------------------------ process and sensors boxes (panels.zig)

constexpr std::array<uint8_t, 5> kSortKeys = {'c', 'm', 'd', 'n', 'e'};

// A byte rate for a column headed "/s": "1.2M", "0".
std::string prate(OptD v) {
    if (!v) return "-";
    if (*v < 0.5) return "0";
    return human(*v, "");
}

enum class PCol : uint8_t { Pid, Name, User, Cpu, Mem, Disk, Net, Energy };

bool is_sort_col(PCol c, procs::Key k) {
    switch (k) {
    case procs::Key::Cpu: return c == PCol::Cpu;
    case procs::Key::Mem: return c == PCol::Mem;
    case procs::Key::Disk: return c == PCol::Disk;
    case procs::Key::Net: return c == PCol::Net;
    case procs::Key::Energy: return c == PCol::Energy;
    }
    return false;
}

// Program name, then (privacy off, room left) its command line dimmed.
// Privacy 1 hides command lines and users, 2 also program names.
void proc_name(const Reg& in, size_t x, size_t y, size_t w, const procs::Row& row, size_t i) {
    if (w < 2) return;
    std::string nb;
    std::string_view name;
    if (g_privacy >= 2) {
        nb = std::format("process {}", i + 1);
        name = nb;
    } else {
        name = row.name.empty() ? std::string_view("?") : row.name;
    }
    const size_t nw = minz(ulen(name), w - 1);
    in.text(x, y, ucut(name, nw), plain);
    if (g_privacy > 0 || row.args.empty()) return;
    const size_t room = subz(w, nw + 2);
    if (room < 6) return;
    const std::string_view tail = args_tail(row.name, row.args);
    if (!tail.empty()) in.text(x + nw + 1, y, ucut(tail, room), inactive());
}

// The process box: a header row and one row per process, sorted by the
// chosen key; the sort keys the host offers are tags in the top border, the
// scroll position in the bottom one.
void proc_box(App& app, Rect r) {
    Screen& s = app.scr;
    PanelState& pv = app.pv;
    pv.want_procs = true;
    // the wheel over the box scrolls the list
    app.procs_on_screen = app.hits.add(r.x, r.y, r.w, r.h, Act::procs());
    const Ink col = T().proc_box;
    const Reg in = box(s, r, col, "", "proc");
    // sort keys, right-aligned in the top border: "c cpu" with the hotkey
    // lit; narrower: "c▼ m d"; narrower still: only the active key. The
    // title ("proc", 8 columns with its corner) is never overwritten.
    {
        size_t full_w = 0, short_w = 0;
        for (size_t i = 0; i < kSortKeys.size(); i++) {
            const auto k = static_cast<procs::Key>(i);
            if (!has_key(app.info, k)) continue;
            const size_t act = pv.key == k ? 1 : 0;
            full_w += 2 + 2 + procs::kKeyNames[i].size() + act;
            short_w += 2 + 1 + act;
        }
        constexpr size_t title_w = 9;
        const int mode = full_w + title_w <= r.w ? 2 : short_w + title_w <= r.w ? 1 : 0;
        size_t end = subz(r.w, 1);
        for (size_t i = kSortKeys.size(); i > 0;) {
            i--;
            const auto k = static_cast<procs::Key>(i);
            if (!has_key(app.info, k)) continue;
            const bool active = pv.key == k;
            if (mode == 0 && !active) continue;
            const char kb[1] = {static_cast<char>(kSortKeys[i])};
            std::string nm;
            if (mode == 2)
                nm = std::format(" {}{}", procs::kKeyNames[i], active ? "▼" : "");
            else if (active)
                nm = "▼";
            const Style ns = active ? title_st() : inactive();
            const std::initializer_list<Seg> segs = {{std::string_view(kb, 1), hi_st()}, {nm, ns}};
            if (end < title_w + tag_width(segs)) break;
            const size_t w = tag_r(s, r, end, 0, col, segs, false);
            if (w == 0) break;
            // a click on the tag sorts as its key does
            app.hits.add(r.x + end - w, r.y, w, 1, Act::k(kSortKeys[i]));
            end -= w;
        }
    }
    if (in.r.w < 14 || in.r.h < 2) return;
    if (!pv.have_procs) {
        const std::string m = app.loading_msg().value_or("loading…");
        in.text(subz(in.r.w, ulen(m)) / 2, in.r.h / 2, ucut(m, in.r.w), plain);
        return;
    }
    const size_t W = in.r.w, H = in.r.h;
    pv.visible = H - 1;
    if (pv.scroll > pv.max_scroll()) pv.scroll = pv.max_scroll();
    const procs::Header& hdr = pv.hdr;
    auto has = [&](procs::Key k) { return hdr.keys[static_cast<size_t>(k)]; };
    // command lines come only over the Unix socket (proc_args = "local")
    bool any_args = false, net_data = false;
    for (const procs::Row& row : pv.rows) {
        if (!row.args.empty()) any_args = true;
        if (row.rx || row.tx) net_data = true;
    }
    struct Want {
        PCol c;
        size_t w;
        bool on;
    };
    // columns (right to left priority: what is dropped first when narrow)
    const std::array<Want, 7> want = {{
        {PCol::Pid, 8, true},  // Linux pids reach 7 digits
        {PCol::User, 9, g_privacy == 0 && W >= 66},
        {PCol::Cpu, 6, true},
        {PCol::Mem, 7, true},
        {PCol::Disk, 8, has(procs::Key::Disk)},
        {PCol::Net, 8, has(procs::Key::Net) && (net_data || pv.key == procs::Key::Net)},
        {PCol::Energy, 7, has(procs::Key::Energy)},
    }};
    std::array<bool, 7> on{};
    for (size_t i = 0; i < want.size(); i++) on[i] = want[i].on;
    constexpr size_t name_min = 14;
    constexpr std::array<PCol, 6> drop_order = {PCol::User, PCol::Net, PCol::Disk, PCol::Energy, PCol::Pid, PCol::Mem};
    while (true) {
        size_t used = 0;
        for (size_t i = 0; i < want.size(); i++)
            if (on[i]) used += want[i].w;
        if (used + name_min <= W) break;
        bool dropped = false;
        for (PCol dc : drop_order) {
            for (size_t i = 0; i < want.size(); i++)
                if (want[i].c == dc && on[i] && !is_sort_col(dc, pv.key)) {
                    on[i] = false;
                    dropped = true;
                    break;
                }
            if (dropped) break;
        }
        if (!dropped) break;
    }
    size_t fixed = 0;
    for (size_t i = 0; i < want.size(); i++)
        if (on[i]) fixed += want[i].w;
    const size_t name_w = subz(W, fixed);
    // header row, laid out as the rows are: without the pid column the
    // name comes first
    {
        size_t x = 0;
        const Style hs = title_st();
        const std::string_view prog = g_privacy == 0 && any_args && name_w >= 18 ? "Program  Command" : "Program";
        if (!on[0]) {
            in.text(0, 0, prog, hs);
            x = name_w;
        }
        for (size_t i = 0; i < want.size(); i++) {
            if (!on[i]) continue;
            const Want& c = want[i];
            if (c.c == PCol::Pid) {
                in.text_r(x + c.w - 1, 0, "Pid", hs);
                x += c.w;
                in.text(x, 0, prog, hs);
                x += name_w;
                continue;
            }
            std::string_view label;
            switch (c.c) {
            case PCol::User: label = "User"; break;
            case PCol::Cpu: label = "Cpu%"; break;
            case PCol::Mem: label = "Mem"; break;
            case PCol::Disk: label = "Disk/s"; break;
            case PCol::Net: label = "Net/s"; break;
            case PCol::Energy: label = hdr.energy_est ? "W est" : "Watts"; break;
            default: break;
            }
            if (c.c == PCol::User)
                in.text(x, 0, label, hs);
            else
                in.text_r(x + c.w, 0, label, is_sort_col(c.c, pv.key) ? hi_st() : hs);
            x += c.w;
        }
    }
    // rows
    for (size_t y = 1, ri = pv.scroll; y < H && ri < pv.rows.size(); y++, ri++) {
        const procs::Row& row = pv.rows[ri];
        size_t x = 0;
        if (!on[0]) {
            proc_name(in, 0, y, name_w, row, ri);
            x = name_w;
        }
        for (size_t i = 0; i < want.size(); i++) {
            if (!on[i]) continue;
            const Want& c = want[i];
            switch (c.c) {
            case PCol::Pid:
                in.text_r(x + c.w - 1, y, std::format("{}", row.pid), gtext());
                x += c.w;
                proc_name(in, x, y, name_w, row, ri);
                x += name_w;
                continue;
            case PCol::User: in.text(x, y, ucut(row.user, c.w - 1), inactive()); break;
            case PCol::Cpu: {
                std::string t = row.cpu ? zd(*row.cpu, *row.cpu >= 100 ? 0 : 1) : "-";
                in.text_r(x + c.w, y, t, pct_style(row.cpu ? OptD(std::min(*row.cpu, 100.0)) : std::nullopt));
                break;
            }
            case PCol::Mem: in.text_r(x + c.w, y, row.mem ? human(*row.mem, "") : "-", plain); break;
            case PCol::Disk:
                in.text_r(x + c.w, y, !row.rd && !row.wr ? "-" : prate(row.rd.value_or(0) + row.wr.value_or(0)), plain);
                break;
            case PCol::Net:
                in.text_r(x + c.w, y, !row.rx && !row.tx ? "-" : prate(row.rx.value_or(0) + row.tx.value_or(0)), plain);
                break;
            case PCol::Energy:
                in.text_r(x + c.w, y, row.watts ? zd(*row.watts, *row.watts >= 10 ? 1 : 2) : "-", plain);
                break;
            default: break;
            }
            x += c.w;
        }
    }
    if (pv.rows.empty()) in.text(0, 1, "no readable processes", inactive());
    // bottom border: position and what was not readable
    if (!bare && r.h >= 3) {
        const size_t nrows = pv.rows.size();
        const size_t total = std::max(subz(hdr.procs, hdr.unreadable), nrows);
        const size_t first = minz(pv.scroll + 1, nrows);
        const size_t last = minz(pv.scroll + H - 1, nrows);
        const bool scrollable = total > H - 1;
        const std::string pos =
            scrollable ? std::format("↑↓ {}-{}/{}", first, last, total) : std::format("{} processes", total);
        const size_t w1 = tag(s, r, 2, r.h - 1, col, {{pos, gtext()}}, true);
        if (hdr.unreadable > 0) {
            const std::string t = std::format("{} other users' not readable", hdr.unreadable);
            if (2 + w1 + ulen(t) + 6 <= r.w) tag_r(s, r, subz(r.w, 1), r.h - 1, col, {{t, inactive()}}, true);
        }
    }
}

std::string unit_text(const sensors::Entry& e) {
    if (!e.value) return e.text.empty() ? std::string("-") : std::string(e.text);
    const double v = *e.value;
    const std::string_view u = e.unit;
    if (u == "C") return zd(v, 0) + "°C";
    if (u == "rpm") return zd(v, 0) + "rpm";
    if (u == "V") return zd(v, 2) + "V";
    if (u == "A") return zd(v, 2) + "A";
    if (u == "W") return std::fabs(v) < 10 ? zd(v, 2) + "W" : zd(v, 1) + "W";
    if (u == "%") return zd(v, 0) + "%";
    if (u == "min") {
        const auto m = static_cast<uint64_t>(std::max(v, 0.0));
        return std::format("{}h{:02}m", m / 60, m % 60);
    }
    if (u == "mAh") return zd(v, 0) + "mAh";
    if (u == "Wh") return zd(v, 1) + "Wh";
    return zd(v, 0);
}

Style value_style(const sensors::Entry& e) {
    if (!e.value) return inactive();
    if (e.unit == "C") return temp_style(*e.value);
    if (e.max && *e.max > 0) return pct_style(100 * *e.value / *e.max);
    return plain;
}

struct GroupSpan {
    std::string_view name;
    size_t first = 0, n = 0, shown = 0;
    OptD max;
    bool temps = false;
};

// The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
// board, power, other, voltage, current) flowing down columns. When not
// every reading fits, each group shows its hottest (largest) readings and
// how many more it has.
void sensors_box(App& app, Rect r) {
    Screen& s = app.scr;
    PanelState& pv = app.pv;
    pv.want_sensors = true;
    const Ink col = T().cpu_box;
    const Reg in = box(s, r, col, "", "sensors");
    if (in.r.w < 12 || in.r.h < 1) return;
    if (!pv.have_sensors) {
        const std::string m = app.loading_msg().value_or("loading…");
        in.text(subz(in.r.w, ulen(m)) / 2, in.r.h / 2, ucut(m, in.r.w), plain);
        return;
    }
    if (pv.ents.empty()) {
        in.text(0, 0, "no sensors readable on this host", inactive());
        return;
    }
    const auto& ents = pv.ents;
    const size_t n = ents.size();
    std::vector<uint32_t> idx(n);
    // each entry's group rank, computed once per frame
    std::vector<uint8_t> rank(n);
    for (size_t i = 0; i < n; i++) {
        idx[i] = static_cast<uint32_t>(i);
        rank[i] = static_cast<uint8_t>(sensors::group_rank(ents[i].group));
    }
    std::stable_sort(idx.begin(), idx.end(), [&](uint32_t a, uint32_t b) {
        const size_t ga = rank[a], gb = rank[b];
        if (ga != gb) return ga < gb;
        if (ga == sensors::kGroups.size() && ents[a].group != ents[b].group) return ents[a].group < ents[b].group;
        return a < b;
    });
    std::vector<GroupSpan> spans;
    for (size_t i = 0; i < n; i++) {
        const sensors::Entry& e = ents[idx[i]];
        if (spans.empty() || spans.back().name != e.group) {
            if (spans.size() == 32) break;
            spans.push_back(GroupSpan{e.group, i, 0, 0, std::nullopt, false});
        }
        GroupSpan& sp = spans.back();
        sp.n++;
        if (e.value && e.unit == "C") {
            sp.temps = true;
            sp.max = sp.max ? std::max(*sp.max, *e.value) : *e.value;
        }
    }
    const size_t ns = spans.size();
    constexpr size_t cw_min = 24;
    const size_t ncols = maxz(1, minz(in.r.w / cw_min, 6));
    const size_t cw = in.r.w / ncols;
    const size_t budget = ncols * in.r.h;
    // too little room for a header and a reading per group: one summary line
    // per group (its hottest or largest reading)
    if (budget < 2 * ns) {
        for (size_t gi = 0; gi < ns; gi++) {
            const GroupSpan& sp = spans[gi];
            const size_t cx = gi / in.r.h;
            if (cx >= ncols) break;
            const Reg g = in.sub(cx * cw, 0, cw - 1, in.r.h);
            const size_t y = gi % in.r.h;
            std::optional<uint32_t> best;
            for (size_t k = sp.first; k < sp.first + sp.n; k++) {
                const uint32_t e = idx[k];
                if (!ents[e].value) continue;
                if (sp.temps && ents[e].unit != "C") continue;
                if (!best || *ents[e].value > *ents[*best].value) best = e;
            }
            g.text(0, y, sp.name, title_st());
            const std::string cnt = std::format(" {}", sp.n);
            if (ulen(sp.name) + ulen(cnt) + 10 <= g.r.w) g.text(ulen(sp.name), y, cnt, inactive());
            if (best) g.text_r(g.r.w, y, unit_text(ents[*best]), value_style(ents[*best]));
        }
        return;
    }
    // one header line per group, then entries round-robin across groups
    size_t left = subz(budget, ns);
    bool progress = true;
    while (left > 0 && progress) {
        progress = false;
        for (GroupSpan& sp : spans) {
            if (left == 0) break;
            if (sp.shown < sp.n) {
                sp.shown++;
                left--;
                progress = true;
            }
        }
    }
    // a group whose header alone would end a column moves to the next one
    size_t cx = 0, cy = 0;
    std::vector<uint32_t> pick;
    for (GroupSpan& sp : spans) {
        if (cx >= ncols) break;
        if (cy + 1 >= in.r.h && sp.shown > 0 && cy > 0) {
            cx++;
            cy = 0;
            if (cx >= ncols) break;
        }
        const Reg g = in.sub(cx * cw, 0, cw - 1, in.r.h);
        // header: name, and "+N" / max temperature when entries are hidden
        g.text(0, cy, sp.name, title_st());
        if (sp.shown < sp.n) {
            const std::string more = sp.temps && sp.max
                                         ? std::format("+{} max {}°C", sp.n - sp.shown, zd(*sp.max, 0))
                                         : std::format("+{}", sp.n - sp.shown);
            if (ulen(sp.name) + 1 + ulen(more) <= g.r.w) g.text_r(g.r.w, cy, more, inactive());
        }
        cy++;
        // the shown entries: all in order, or the largest values first
        pick.assign(idx.begin() + static_cast<long>(sp.first), idx.begin() + static_cast<long>(sp.first + sp.n));
        if (sp.shown < sp.n)
            std::stable_sort(pick.begin(), pick.end(), [&](uint32_t a, uint32_t b) {
                return ents[a].value.value_or(-1e9) > ents[b].value.value_or(-1e9);
            });
        size_t shown = 0;
        for (size_t k = 0; k < pick.size(); k++) {
            if (shown == sp.shown) break;
            if (cy >= in.r.h) {
                cx++;
                cy = 0;
                if (cx >= ncols) break;
            }
            const Reg gg = in.sub(cx * cw, 0, cw - 1, in.r.h);
            const sensors::Entry& ent = ents[pick[k]];
            const std::string val = unit_text(ent);
            std::string lb;
            std::string_view label = ent.label;
            if (g_privacy >= 2) {
                lb = fmt_cut(32, "{} {}", sp.name, k + 1);
                label = lb;
            }
            const size_t room = subz(gg.r.w, ulen(val) + 1);
            gg.text(0, cy, ucut(label, room), plain);
            gg.text_r(gg.r.w, cy, val, value_style(ent));
            cy++;
            shown++;
        }
    }
}

// ------------------------------------------------------------ sources

Src pick(const App& app, const Hist& h, const std::array<float, kZCap>& z) {
    return app.zoomed() ? Src::zoom(app.zs(z)) : Src::hist(h);
}

Src track(const App& app, std::string_view name) {
    int i = app.tracks.find(name);
    if (i < 0) return Src::none();
    const Track& t = app.tracks.v[static_cast<size_t>(i)];
    if (app.zoomed()) return Src::zoom(t.z);
    return Src::hist(t.hist);
}

std::string pctf(double v) { return zd(v, 0) + "%"; }

}  // namespace

// ------------------------------------------------------------ formatting

std::string rate_str(double bps) {
    static constexpr std::string_view units[] = {"B/s", "KiB/s", "MiB/s", "GiB/s"};
    double v = bps;
    size_t i = 0;
    while (v >= 1024 && i < 3) {
        v /= 1024;
        i++;
    }
    if (i == 0) return fmtc(24, "{} {}", zd(v, 0), units[0]);
    if (v < 10) return fmtc(24, "{} {}", zd(v, 2), units[i]);
    if (v < 100) return fmtc(24, "{} {}", zd(v, 1), units[i]);
    return fmtc(24, "{} {}", zd(v, 0), units[i]);
}

double nice_rate(double max) {
    double unit = 1024;
    while (max >= unit * 512 && unit < static_cast<double>(1ull << 40)) unit *= 1024;
    return nice_top(std::fmax(max, 1024) / unit) * unit;
}

std::string mbps(double bps) {
    double m = bps * 8 / 1e6;
    if (m < 10) return fmtc(24, "{} Mbps", zd(m, 2));
    if (m < 1000) return fmtc(24, "{} Mbps", zd(m, 1));
    return fmtc(24, "{} Gbps", zd(m / 1000, 2));
}

std::string uptime_str(int64_t secs) {
    if (secs < 0) return "";
    int64_t d = secs / 86400, h = secs % 86400 / 3600, m = secs % 3600 / 60;
    if (d > 0) return fmtc(32, "up {}d {:02}:{:02}", d, h, m);
    return fmtc(32, "up {:02}:{:02}", h, m);
}

namespace {

// ------------------------------------------------------------ GPU rows

struct GpuRow {
    std::string label;
    std::string pfx;
    OptD util, used, total, temp, watts;
    size_t gi = 0;
    GpuKind kind = GpuKind::Apple;
};

std::vector<GpuRow> gpu_rows(const App& app) {
    auto gd = app.gpus();
    const Dir& d = app.dir;
    std::vector<GpuRow> out;
    for (size_t gi = 0; gi < gd.size(); gi++) {
        const std::string& pre = gd[gi].prefix;
        auto k = [&](std::string_view suf) { return std::format("{}.{}", pre, suf); };
        GpuRow row;
        row.label = gd.size() > 1 ? std::format("GPU{}", gi) : "GPU";
        row.gi = gi;
        row.util = d.get(k("u"));
        switch (gd[gi].kind) {
        case GpuKind::Nvidia:
            row.used = d.get(k("mem"));
            row.total = d.get(k("memt"));
            row.temp = d.get(k("t"));
            row.watts = d.get(k("pw"));
            break;
        case GpuKind::Amd:
            row.used = d.get(k("vram"));
            row.total = d.get(k("vramt"));
            row.temp = d.get("t.agpu");
            if (!row.temp) row.temp = d.get(k("t"));
            row.watts = d.get("p.apu.gfx");
            if (!row.watts) row.watts = d.get(k("pw"));
            break;
        case GpuKind::Apple:
            row.used = d.get(k("mem"));
            row.total = d.get(k("memt"));
            row.temp = d.get(k("t"));
            row.watts = d.get("p.gpu");
            break;
        }
        row.kind = gd[gi].kind;
        row.pfx = pre;
        out.push_back(std::move(row));
    }
    return out;
}

// "LBL ■■■■■■ 31% ⣀⣤⣶ right"
void meter_line(const Reg& g, std::string_view label, OptD pct, const Src& hist, double top, std::string_view right) {
    size_t w = g.r.w;
    g.text(0, 0, label, bold);
    size_t lw = ulen(label) + 1;
    size_t rw = ulen(right);
    size_t room = subz(w, lw + 5 + 1 + rw);
    size_t spark = hist.kind != Src::Kind::None && room >= 20 ? room / 3 : 0;
    size_t mw = subz(room, spark > 0 ? spark + 1 : 0);
    if (mw > 0) g.meter_g(lw, 0, mw, pct, T().used);
    g.text_r(lw + mw + 5, 0, pct ? pctf(*pct) : "n/a", pct_style(pct));
    if (spark > 0) g.graph(lw + mw + 6, 0, spark, 1, hist, go_mini(top, T().used));
    g.text_r(w, 0, right, plain);
}

OptD cpu_watts(const App& app) {
    const Dir& d = app.dir;
    if (OptD v = d.get("p.pkg")) return v;
    if (OptD v = d.get("p.apu.cpu")) return v;
    if (d.get("p.sys") || d.get("p.gpu")) return d.get("p.cpu");
    return std::nullopt;
}

// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W"
void cpu_line(const App& app, const Reg& g) {
    const Dir& d = app.dir;
    size_t w = g.r.w;
    OptD cpu = d.get("cpu"), temp = d.get("t.cpu");
    std::string tb = temp ? fmtc(24, "{}°C", zd(*temp, 0)) : std::string();
    OptD cw = cpu_watts(app);
    std::string wb = cw ? watts_str(*cw) : std::string();
    size_t right = 5;
    if (!tb.empty()) right += 1 + ulen(tb);
    if (!wb.empty()) right += 1 + ulen(wb);
    size_t spark = temp && w >= 4 + right + 16 ? 5 : 0;
    size_t mw = subz(w, 4 + right + (spark > 0 ? spark + 1 : 0));
    g.text(0, 0, "CPU", bold);
    if (mw > 0) g.meter(4, 0, mw, cpu);
    size_t x = 4 + mw;
    g.text_r(x + 5, 0, cpu ? pctf(*cpu) : "", pct_style(cpu));
    x += 5;
    if (spark > 0) {
        g.graph(x + 1, 0, spark, 1, track(app, "t.cpu"), go_mini(100, T().temp));
        x += spark + 1;
    }
    if (!tb.empty()) {
        x += 1;
        x += g.text(x, 0, tb, temp_style(*temp));
    }
    if (!wb.empty() && x + 1 + ulen(wb) <= w) g.text(x + 1, 0, wb, plain);
}

// "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W"
void gpu_line(const App& app, const Reg& g, const GpuRow& row) {
    size_t w = g.r.w;
    std::string mb = row.used && row.total ? fmtc(40, "{}/{}", mib(*row.used), mib(*row.total)) : std::string();
    std::string tb = row.temp ? fmtc(24, "{}°C", zd(*row.temp, 0)) : std::string();
    std::string wb = row.watts ? watts_str(*row.watts) : std::string();
    size_t lw = maxz(4, ulen(row.label) + 1);
    size_t lens[5] = {6, ulen(mb), 6, ulen(tb), ulen(wb)};
    if (mb.empty()) lens[1] = 0;
    if (!row.temp) lens[2] = 0;
    size_t right = 5;
    for (size_t l : lens)
        if (l > 0) right += 1 + l;
    size_t k = 5;
    while (k > 0 && lw + 8 + right > w) {
        k--;
        if (lens[k] > 0) right -= 1 + lens[k];
        lens[k] = 0;
    }
    size_t mw = subz(w, lw + right);
    g.text(0, 0, row.label, bold);
    if (mw > 0) g.meter(lw, 0, mw, row.util);
    size_t x = lw + mw;
    g.text_r(x + 5, 0, row.util ? pctf(*row.util) : "", pct_style(row.util));
    x += 5;
    if (lens[0] > 0) {
        g.graph(x + 1, 0, 5, 1, pick(app, app.h_gpu[row.gi], app.z.gpu[row.gi]), go_mini(100, T().cpu));
        x += 6;
    }
    if (lens[1] > 0) {
        x += 1;
        x += g.text(x, 0, mb, plain);
    }
    if (lens[2] > 0) {
        g.graph(x + 1, 0, 5, 1, track(app, std::format("{}.t", row.pfx)), go_mini(100, T().temp));
        x += 6;
    }
    if (lens[3] > 0) {
        x += 1;
        x += g.text(x, 0, tb, temp_style(*row.temp));
    }
    if (lens[4] > 0) {
        x += 1;
        x += g.text(x, 0, wb, plain);
    }
}

// "Load avg: 9.32 9.42 9.36"
void load_line(const App& app, const Reg& g, bool right) {
    const Dir& d = app.dir;
    OptD l1 = d.get("load1");
    if (!l1) return;
    OptD l5 = d.get("load5");
    std::string t = l5 ? fmtc(64, "{} {} {}", zd(*l1, 2), zd(*l5, 2), zd(d.get("load15").value_or(0), 2))
                       : fmtc(64, "{}", zd(*l1, 2));
    double nc = app.info.num("cores").value_or(1);
    size_t x0 = right ? subz(g.r.w, 10 + ulen(t)) : 0;
    size_t x = x0 + g.text(x0, 0, "Load avg: ", plain);
    g.text(x, 0, t, pct_style(100 * *l1 / std::fmax(nc, 1)));
}

// ------------------------------------------------------------ cpu box

std::string core_name(size_t i) { return std::format("c.{}", i); }

size_t count_cores(const App& app) {
    size_t n = 0;
    for (; n < 512; n++)
        if (!app.dir.has(core_name(n))) break;
    return n;
}

// cores.e clamped to the cores shown (Zig 4b59f09 cast it unchecked)
std::optional<size_t> e_break(const App& app, size_t nc) {
    OptD e = app.info.num("cores.e");
    if (!e) return std::nullopt;
    return *e <= 0 ? 0 : *e >= static_cast<double>(nc) ? nc : static_cast<size_t>(*e);
}

// "E 36% P 27% · max c2 57% · 3 of 12 ≥90%"
std::string core_summary(const App& app, size_t nc) {
    if (nc == 0) return "";
    const Dir& d = app.dir;
    size_t top = 0, hot = 0;
    double topv = -1;
    for (size_t i = 0; i < nc; i++) {
        double v = d.get(core_name(i)).value_or(0);
        if (v > topv) {
            topv = v;
            top = i;
        }
        if (v >= 90) hot++;
    }
    std::string eb, hb;
    OptD e = d.get("cpu.e"), pp = d.get("cpu.p");
    if (e && pp) eb = fmtc(40, "E {}% P {}% · ", zd(*e, 0), zd(*pp, 0));
    if (hot > 0) hb = fmtc(32, " · {} of {} ≥90%", hot, nc);
    return fmtc(128, "{}max c{} {}%{}", eb, top, zd(topv, 0), hb);
}

size_t core_number_rows(const App& app, size_t nc, size_t w) {
    size_t rows = 1, x = 0;
    auto brk = e_break(app, nc);
    for (size_t i = 0; i < nc; i++) {
        double v = app.dir.get(core_name(i)).value_or(0);
        size_t len = v >= 99.5 ? 3 : v >= 9.5 ? 2 : 1;
        size_t need = (x > 0 ? 1 : 0) + (brk && *brk == i && i > 0 ? 2 : 0) + len;
        if (x > 0 && x + need > w) {
            rows++;
            x = 0;
        }
        x += need;
    }
    return nc == 0 ? 0 : rows;
}

size_t core_numbers(const App& app, const Reg& g, size_t nc) {
    if (nc == 0) return 0;
    size_t x = 0, y = 0;
    auto brk = e_break(app, nc);
    for (size_t i = 0; i < nc; i++) {
        OptD v = app.dir.get(core_name(i));
        double c = std::fmax(0, std::fmin(v.value_or(0), 100));
        std::string t = zd(c, 0);
        bool sep = brk && *brk == i && i > 0;
        size_t need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.size();
        if (x > 0 && x + need > g.r.w) {
            y++;
            x = 0;
        }
        if (y >= g.r.h) return y;
        if (x > 0) x += 1;
        if (sep) {
            g.put(x, y, 0x2502, plain);
            x += 2;
        }
        x += g.text(x, y, t, pct_style(v));
    }
    return y + 1;
}

bool has_detail(const App& app, const GpuRow& row) {
    const Dir& d = app.dir;
    auto k = [&](std::string_view suf) { return std::format("{}.{}", row.pfx, suf); };
    switch (row.kind) {
    case GpuKind::Nvidia: return d.has(k("sm")) || d.has(k("pl"));
    case GpuKind::Amd: return d.has(k("gttt")) || d.has(k("pl"));
    default: return d.has(k("pl"));
    }
}

bool gpu_detail(const App& app, const Reg& g, const GpuRow& row) {
    const Dir& d = app.dir;
    auto k = [&](std::string_view suf) { return std::format("{}.{}", row.pfx, suf); };
    std::vector<std::string> parts;
    bool warn = false;
    if (row.kind == GpuKind::Nvidia) {
        if (OptD clk = d.get(k("sm"))) {
            OptD v = d.get(k("thr"));
            // remote value: clamped (Zig 4b59f09 panicked on negative or huge values)
            uint32_t thr = !v || !(*v > 0) ? 0 : *v >= 4294967295.0 ? UINT32_MAX : static_cast<uint32_t>(*v);
            std::string_view why = (thr & 0x20) || (thr & 0x40) ? " · thermal throttle" : (thr & 0x4) ? " · power cap" : "";
            if (!why.empty()) warn = true;
            parts.push_back(fmtc(48, "{} MHz{}", zd(*clk, 0), why));
        }
    }
    if (row.watts) {
        OptD l = d.get(k("pl"));
        if (l && *l > 0)
            parts.push_back(fmtc(40, "{} of {}W ({}%)", watts_str(*row.watts), zd(*l, 0), zd(100 * *row.watts / *l, 0)));
    }
    if (row.kind == GpuKind::Amd) {
        OptD u = d.get(k("gtt")), t = d.get(k("gttt"));
        if (u && t && *t > 0) parts.push_back(fmtc(40, "shared {}/{}", mib(*u), mib(*t)));
    }
    if (parts.empty()) return false;
    size_t x = 4;
    for (size_t i = 0; i < parts.size(); i++) {
        size_t sep = i > 0 ? 3 : 0;
        if (x + sep + ulen(parts[i]) > g.r.w) break;
        if (i > 0) x += g.text(x, 0, " · ", gtext());
        x += g.text(x, 0, parts[i], warn && i == 0 ? warn_st() : gtext());
    }
    return true;
}

void uptime_label(const App& app, const Reg& g) {
    if (!btheme::opts.uptime) return;
    OptD boot = app.info.num("boot");
    if (!boot) return;
    size_t w = g.r.w, h = g.r.h;
    int64_t now = app.last_t > 0 ? app.last_t : now_s();
    // remote value: saturated (Zig 4b59f09 panicked on extreme values)
    int64_t b = f2i(std::trunc(*boot));
    int64_t up = sat_sub(now, b);
    std::string u = fmtc(40, " {}", uptime_str(up));
    if (h >= 3 && w > ulen(u) + 2) g.text(0, h - 1, u, gtext());
}

// btop's CPU graph: CPU upward; below, the GPU totals downward on GPU
// hosts, or the CPU again (cpu_invert_lower), or nothing (single graph).
void cpu_graph(const App& app, const Reg& g, size_t ng) {
    size_t w = g.r.w, h = g.r.h;
    if (w == 0 || h == 0) return;
    Src cpu_src = pick(app, app.h_cpu, app.z.cpu);
    const Grad& grad = T().cpu;
    if (btheme::opts.single_graph || h < 4) {
        g.graph(0, 0, w, h, cpu_src, go_main(100, grad, false));
        uptime_label(app, g);
        return;
    }
    size_t ngd = app.gpus().size();
    std::vector<Src> subs;
    for (size_t gi = 0; gi < minz(ng, ngd); gi++)
        if (subs.size() < 8) subs.push_back(pick(app, app.h_gpu[gi], app.z.gpu[gi]));
    if (!subs.empty()) {
        size_t up = (h - 1) / 2, dn = h - 1 - up;
        g.graph(0, 0, w, up, cpu_src, go_main(100, grad, false));
        for (size_t x = 0; x < w; x++) g.put(x, up, 0x2500, div_st());
        std::string_view lbl = "total ▲▼ gpu-totals";
        size_t lx = subz(w, ulen(lbl)) / 2;
        if (w > ulen(lbl) + 2) g.text(lx, up, lbl, gtext());
        g.graph(0, up + 1, w, dn, Src::max(subs), go_main(100, grad, btheme::opts.invert_lower));
        uptime_label(app, g);
        return;
    }
    size_t up = (h + 1) / 2;
    g.graph(0, 0, w, up, cpu_src, go_main(100, grad, false));
    g.graph(0, up, w, h - up, cpu_src, go_main(100, grad, btheme::opts.invert_lower));
    uptime_label(app, g);
}

// "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C"
void core_entry(const App& app, const Reg& g, size_t i, size_t lw, size_t gw, bool temp_on) {
    g.text(0, 0, std::format("C{}", i), bold);
    size_t x = lw + 1;
    std::string nb = core_name(i);
    if (gw > 0) {
        g.graph(x, 0, gw, 1, track(app, nb), go_mini(100, T().cpu));
        x += gw;
    }
    OptD v = app.dir.get(nb);
    g.text_r(x + 5, 0, v ? pctf(*v) : "", pct_style(v));
    x += 5;
    if (temp_on) {
        std::string tn = std::format("t.c.{}", i);
        if (x + 6 <= g.r.w) g.graph(x + 1, 0, 5, 1, track(app, tn), go_mini(100, T().temp));
        x += 6;
        if (OptD t = app.dir.get(tn)) g.text_r(minz(g.r.w, x + 6), 0, fmtc(24, "{}°C", zd(*t, 0)), temp_style(*t));
    }
}

void cpu_top_border(App& app, Rect r) {
    Screen& s = app.scr;
    const Dir& d = app.dir;
    Ink col = T().cpu_box;
    // top border: host (and cache age), clock, then from the right the
    // interval/zoom control, battery and total power
    const size_t hx = 9;
    std::string cl = app.cached_label();
    std::string host = app.host_name();
    size_t host_w = tag_width({{host, plain}, {cl, plain}});
    // the right-hand tags may squeeze the host name down to 6 columns
    size_t x = hx + minz(host_w, 6);
    // right to left by priority: interval, battery (its meter goes first
    // when short of room), power; the centred clock only takes what is left
    std::string zl = app.zoomed() ? fmtc(24, "zoom {}", kModeName[app.mode]) : fmtc(24, "{}s", app.interval_s);
    size_t end = r.w - 1;
    end = subz(end, tag_r(s, r, end, 0, col, {{zl, title_st()}}, false));
    if (btheme::opts.battery) {
        if (OptD b = d.get("batt")) {
            bool charging = d.get("ac").value_or(0) > 0;
            std::string_view sym = *b >= 99.5 && charging ? "■" : charging ? "▲" : "▼";
            std::string bt = fmtc(24, "BAT{} {}% ", sym, zd(*b, 0));
            const size_t mw = 10;
            std::string_view bshort = sub(bt, 0, bt.empty() ? 0 : bt.size() - 1);
            size_t full = tag_width({{bt, plain}}) + mw;
            size_t shortw = tag_width({{bshort, plain}});
            if (end > x + full + 1) {
                size_t bx = end - full;
                tag(s, r, bx, 0, col, {{bt, title_st()}}, false);
                // the meter sits inside the tag, before its closing corner
                Reg g{&s, r};
                size_t mx = bx + 1 + ulen(bt);
                g.put(mx + mw, 0, 0x250C, st(col));
                graph_meter(s, r.x + mx, r.y, mw, b, MOpts{T().cpu, T().meter_bg, true});
                end = bx;
            } else if (end > x + shortw + 1) {
                end = subz(end, tag_r(s, r, end, 0, col, {{bshort, title_st()}}, false));
            } else {
                // skinny: "■100%"
                std::string tiny = fmtc(16, "{}{}%", sym, zd(*b, 0));
                if (end > x + ulen(tiny) + 3) end = subz(end, tag_r(s, r, end, 0, col, {{tiny, title_st()}}, false));
            }
        }
    }
    if (OptD tw = power_of(app.info, Look::dir(app.dir)).total) {
        std::string t = fmtc(24, "↯{}", watts_str(*tw));
        // power does not squeeze the host name (only the battery may)
        if (end > hx + host_w + ulen(t) + 3) end = subz(end, tag_r(s, r, end, 0, col, {{t, warn_st()}}, false));
    }
    // host, truncated to the room the right-hand tags left
    {
        size_t room = subz(end, hx + 1);
        x = hx;
        if (host_w <= room) x += tag(s, r, hx, 0, col, {{host, title_st()}, {cl, gtext()}}, false);
        else if (room >= 5) x += tag(s, r, hx, 0, col, {{ucut(host, room - 2), title_st()}}, false);
    }
    std::string clock = local_hms(app.last_t > 0 ? app.last_t : now_s());
    size_t cw = ulen(clock) + 2;
    size_t cx = subz(r.w, cw) / 2;
    if (cx > x + 1 && cx + cw + 1 < end) tag(s, r, cx, 0, col, {{clock, title_st()}}, false);
}

void cpu_box(App& app, Rect r, bool narrow) {
    Screen& s = app.scr;
    const Dir& d = app.dir;
    Ink col = T().cpu_box;
    Reg in = box(s, r, col, "", "cpu");
    if (in.r.w == 0 || in.r.h == 0) return;
    cpu_top_border(app, r);
    if (app.zoomed()) {
        std::string tb1 = fmt_local(app.z.start), tb2 = fmt_local(app.z.end);
        std::string zl = fmtc(80, "{} → {} ({})", sub(tb1, 5), sub(tb2, 5), app.z.tier);
        if (!bare) tag(s, r, 2, r.h - 1, col, {{zl, warn_st()}}, true);
    }
    size_t nc = count_cores(app);
    auto gr = gpu_rows(app);
    size_t ng = gr.size();
    bool has_load = d.has("load1");

    if (narrow) {
        // graph on top, then the CPU line, compact per-core numbers, GPUs, load
        size_t w = in.r.w;
        size_t num_rows = core_number_rows(app, nc, w);
        size_t nd = 0;
        for (const GpuRow& g : gr)
            if (has_detail(app, g)) nd++;
        size_t ndet = nd > 0 && in.r.h >= 1 + num_rows + ng + nd + (has_load ? 1 : 0) + 4 ? 1 : 0;
        size_t lines = 1 + num_rows + ng + ndet * nd + (has_load ? 1 : 0);
        bool summary_on = nc > 0 && in.r.h >= lines + 4;
        if (summary_on) lines++;
        size_t gh = in.r.h > lines + 1 ? in.r.h - lines : 1;
        cpu_graph(app, in.sub(0, 0, w, gh), ng);
        size_t y = gh;
        if (y < in.r.h) {
            cpu_line(app, in.sub(0, y, w, 1));
            y++;
        }
        if (y < in.r.h) y += core_numbers(app, in.sub(0, y, w, in.r.h - y), nc);
        if (summary_on && y < in.r.h) {
            in.text(0, y, core_summary(app, nc), gtext());
            y++;
        }
        for (const GpuRow& g : gr) {
            if (y >= in.r.h) break;
            gpu_line(app, in.sub(0, y, w, 1), g);
            y++;
            if (ndet == 1 && y < in.r.h && gpu_detail(app, in.sub(0, y, w, 1), g)) y++;
        }
        if (has_load && y < in.r.h) load_line(app, in.sub(0, y, w, 1), false);
        return;
    }

    size_t lw = maxz(3, ulen(std::format("C{}", subz(nc, 1))));
    size_t base_rows = 1 + ng + (has_load ? 1 : 0);
    size_t ndet_rows = 0;
    for (const GpuRow& g : gr)
        if (has_detail(app, g)) ndet_rows++;
    size_t det = ndet_rows > 0 && in.r.h >= 2 + base_rows + ndet_rows + (nc + 1) / 2 ? 1 : 0;
    size_t fixed_rows = base_rows + det * ndet_rows;
    size_t avail_rows = subz(in.r.h, 2 + fixed_rows);
    size_t cols = nc >= 4 ? 2 : 1;
    while (avail_rows > 0 && cols * avail_rows < nc) cols++;
    size_t core_rows = nc == 0 ? 0 : minz(avail_rows, (nc + cols - 1) / cols);
    bool temp_on = btheme::opts.coretemp && d.has("t.c.0");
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
    cpu_graph(app, in.sub(0, 0, graph_w, in.r.h), ng);
    Rect pr{in.r.x + graph_w, in.r.y + (in.r.h - panel_h) / 2, panel_w, panel_h};
    frame(s, pr, T().div_line);
    Reg pin = Reg{&s, pr}.sub(1, 1, subz(pr.w, 2), subz(pr.h, 2));
    {
        std::string_view model = app.cpu_model();
        OptD m = d.get("cpu.mhz");
        std::string fb;
        if (btheme::opts.cpu_freq && m) fb = *m >= 1000 ? fmtc(24, "{} GHz", zd(*m / 1000, 1)) : fmtc(24, "{} MHz", zd(*m, 0));
        size_t fw = !fb.empty() ? ulen(fb) + 3 : 0;
        tag(s, pr, 2, 0, T().div_line, {{ucut(model, subz(pr.w, fw + 6)), title_st()}}, false);
        if (!fb.empty()) tag_r(s, pr, pr.w - 1, 0, T().div_line, {{fb, title_st()}}, false);
        std::string sum = core_summary(app, nc);
        if (!sum.empty() && pr.h > 2) tag(s, pr, 2, pr.h - 1, T().div_line, {{sum, gtext()}}, true);
    }
    if (pin.r.w == 0 || pin.r.h == 0) return;
    size_t y = 0;
    cpu_line(app, pin.sub(0, y, pin.r.w, 1));
    y++;
    if (core_rows > 0) {
        for (size_t i = 0; i < nc; i++) {
            size_t c = i / core_rows, row = i % core_rows;
            if (c >= cols || y + row >= pin.r.h) continue;
            size_t x0 = c * (ew + 1);
            if (c > 0) pin.put(x0 - 1, y + row, 0x2502, div_st());
            core_entry(app, pin.sub(x0, y + row, ew, 1), i, lw, gw, temp_on);
        }
        y += core_rows;
    }
    if (has_load && y < pin.r.h) {
        load_line(app, pin.sub(0, y, pin.r.w, 1), true);
        y++;
    }
    for (const GpuRow& g : gr) {
        if (y >= pin.r.h) break;
        gpu_line(app, pin.sub(0, y, pin.r.w, 1), g);
        y++;
        if (det == 1 && y < pin.r.h && gpu_detail(app, pin.sub(0, y, pin.r.w, 1), g)) y++;
    }
}

// ------------------------------------------------------------ power

void power_box(App& app, Rect r, const Power& pw) {
    Screen& s = app.scr;
    Reg in = box(s, r, pwr_box_ink(), "", "power");
    if (in.r.w < 12 || in.r.h < 1) return;
    const Dir& d = app.dir;
    size_t x = in.text(0, 0, "↯ ", warn_st());
    if (pw.total) {
        x += in.text(x, 0, watts_str(*pw.total), bold);
        x += in.text(x, 0, fmtc(96, " total · {}", pw.label), plain);
    } else {
        x += in.text(x, 0, "total n/a", plain);
    }
    if (OptD b = d.get("batt")) {
        std::string e = fmtc(32, "batt {}%{}", zd(*b, 0), d.get("ac").value_or(0) > 0 ? " AC" : "");
        if (x + 2 + ulen(e) <= in.r.w) in.text_r(in.r.w, 0, e, plain);
    }
    OptD price = app.info.num("price_per_kwh");
    bool has_cost = price && (app.zoomed() || pw.total);
    bool has_note = !pw.note.empty();
    size_t tail = (has_cost ? 1 : 0) + (has_note ? 1 : 0);
    size_t parts_rows = minz(pw.parts.size(), subz(in.r.h, 1 + tail));
    size_t gh = subz(in.r.h, 1 + parts_rows + tail);
    size_t y = 1;
    if (gh > 0) {
        Src src = pick(app, app.h_watts, app.z.watts);
        double limits = 0;
        for (const PPart& p : pw.parts) limits += p.limit.value_or(0);
        double top = nice_top(std::fmax(std::fmax(src.max_of(2 * in.r.w), limits), 1));
        in.graph(0, y, in.r.w, gh, src, go_main(top, T().cpu, false));
        if (in.r.w > 10) in.text(0, y, watts_str(top), plain);
        y += gh;
    }
    double ref = pw.total.value_or(1);
    size_t lw = 4;
    for (const PPart& p : pw.parts) {
        ref = std::fmax(ref, p.w.value_or(0));
        lw = maxz(lw, p.label.size());
    }
    for (size_t i = 0; i < parts_rows; i++) {
        const PPart& pt = pw.parts[i];
        Reg g = in.sub(0, y, in.r.w, 1);
        y++;
        g.text(0, 0, pt.label, bold);
        if (!pt.w) {
            g.text_r(g.r.w, 0, "n/a", plain);
            continue;
        }
        std::string share;
        if (pt.limit) share = fmtc(40, "{} of {}W", watts_str(*pt.w), zd(*pt.limit, 0));
        else if (pw.total) share = fmtc(40, "{} {}", watts_str(*pt.w), zdw(100 * *pt.w / ref, 0, 3, '>') + "%");
        else share = watts_str(*pt.w);
        size_t rw = ulen(share);
        if (g.r.w > lw + 1 + rw + 2) g.meter(lw + 1, 0, g.r.w - lw - 1 - rw - 1, 100 * *pt.w / pt.limit.value_or(ref));
        g.text_r(g.r.w, 0, share, plain);
    }
    if (has_cost && y < in.r.h) {
        std::string_view cur = app.info.get("currency").value_or("$");
        std::string cb;
        if (app.zoomed()) {
            cb = fmtc(128, "{} window: {} kWh = {}{} ({}{}/kWh)", kModeName[app.mode], zd(app.z.kwh, 2), cur,
                      zd(app.z.kwh * *price, 2), cur, zd(*price, 2));
        } else {
            double t = *pw.total;
            bool wall_known = pw.label == "whole Mac";
            double base = app.info.num("baseline_watts").value_or(30);
            double eff = app.info.num("psu_efficiency").value_or(0.9);
            OptD plug = d.get("p.wall");
            double wall = plug ? *plug : wall_known ? t : (t + base) / eff;
            cb = fmtc(128, "{}{}/h · {}{}/day at {}{}W{}", cur, zd(wall / 1000 * *price, 3), cur,
                      zd(wall * 24 / 1000 * *price, 2), plug || wall_known ? "" : "≈", zd(wall, 0),
                      plug ? " wall" : wall_known ? "" : " wall est.");
        }
        in.text(0, y, cb, plain);
        y++;
    }
    if (has_note && y < in.r.h) in.text(0, y, pw.note, plain);
}

// ------------------------------------------------------------ memory

std::array<Ink, 4> mem_inks() {
    Ink u = T().used.e, c = T().cached.e;
    return {u, T().available.e, avg_ink(u, c), T().cached.m};
}

// Braille stacked area chart: each sample stacks srcs from the bottom; a
// cell takes the colour of the segment covering most of its dots.
void stacked_graph(const Reg& g, std::span<const Src> srcs, std::span<const Ink> inks, double top) {
    size_t w = g.r.w, h = g.r.h;
    size_t ns = std::min<size_t>(srcs.size(), 4);
    if (w == 0 || h == 0 || !(top > 0)) return;
    size_t n = 2 * w, dots = h * 4;
    size_t cum[2][5];
    for (size_t cx = 0; cx < w; cx++) {
        for (size_t sb = 0; sb < 2; sb++) {
            double acc = 0;
            cum[sb][0] = 0;
            for (size_t k = 0; k < ns; k++) {
                float x = srcs[k].at(n, 2 * cx + sb);
                acc += std::isnan(x) ? 0 : double{x};
                cum[sb][k + 1] = static_cast<size_t>(std::round(std::fmax(0, std::fmin(acc / top, 1)) * static_cast<double>(dots)));
            }
        }
        for (size_t row = 0; row < h; row++) {
            size_t base = (h - 1 - row) * 4;
            auto fl = static_cast<unsigned>(minz(4, subz(cum[0][ns], base)));
            auto fr = static_cast<unsigned>(minz(4, subz(cum[1][ns], base)));
            Style cs = plain;
            if (fl == 0 && fr == 0) {
                g.put(cx, row, ' ', cs);
                continue;
            }
            size_t best = 0, best_n = 0;
            for (size_t k = 0; k < ns; k++) {
                size_t cnt = 0;
                for (size_t sb = 0; sb < 2; sb++) {
                    size_t lo = maxz(cum[sb][k], base), hi = minz(cum[sb][k + 1], base + 4);
                    cnt += subz(hi, lo);
                }
                if (cnt > best_n) {
                    best_n = cnt;
                    best = k;
                }
            }
            cs.fg = inks[best];
            g.put(cx, row, graph_cell(fl, fr, false), cs);
        }
    }
}

const Grad& mem_grad(std::string_view series) {
    if (series.ends_with(".avail")) return T().available;
    if (series.ends_with(".cache")) return T().cached;
    if (series.ends_with(".free")) return T().free;
    return T().used;
}

// mem_graphs = "split": one labelled history per kind.
void mem_split(const App& app, const Reg& in, double total) {
    const Dir& d = app.dir;
    bool mac = app.info.get("os") == std::optional<std::string_view>("macos");
    static constexpr std::array<std::array<std::string_view, 2>, 5> mac_items = {
        {{"App", "mem.app"}, {"Wired", "mem.wired"}, {"Compressed", "mem.comp"}, {"Cached", "mem.cache"}, {"Free", "mem.free"}}};
    static constexpr std::array<std::array<std::string_view, 2>, 6> lin_items = {{{"Used", "mem.app"},
                                                                                  {"Kernel", "mem.wired"},
                                                                                  {"Zram", "zram.mem"},
                                                                                  {"Cached", "mem.cache"},
                                                                                  {"Free", "mem.free"},
                                                                                  {"Available", "mem.avail"}}};
    std::span<const std::array<std::string_view, 2>> items =
        mac ? std::span<const std::array<std::string_view, 2>>(mac_items) : std::span<const std::array<std::string_view, 2>>(lin_items);
    size_t k = items.size();
    in.text(0, 0, "Total:", bold);
    in.text_r(in.r.w, 0, mib(total), bold);
    size_t rows = in.r.h - 1;
    size_t per = rows / k;
    for (size_t i = 0; i < k; i++) {
        std::string_view label = items[i][0], series = items[i][1];
        OptD v = d.get(series);
        OptD pct = v ? OptD(100 * *v / std::fmax(total, 1)) : std::nullopt;
        std::string val = v ? mib(*v) : "-";
        std::string ptxt = pct ? pctf(*pct) : "";
        Src src = track(app, series);
        if (per >= 2) {
            size_t y = 1 + i * per;
            size_t x = in.text(0, y, std::format("{}:", label), plain);
            in.text_r(maxz(x + 5, 16), y, ptxt, pct_style(pct));
            in.text_r(in.r.w, y, val, plain);
            in.graph(0, y + 1, in.r.w, per - 1, src, go_main(total, mem_grad(series), false));
        } else {
            size_t y = 1 + i;
            if (y >= in.r.h) break;
            size_t lw = in.r.w >= 30 ? 12 : 6;
            in.text(0, y, std::format("{}:", ucut(label, lw - 1)), plain);
            in.text_r(lw + 4, y, ptxt, pct_style(pct));
            size_t vw = ulen(val), gx = lw + 5;
            if (in.r.w > gx + vw + 2) {
                GOpts o = go_main(total, mem_grad(series), false);
                o.by_value = true;
                in.graph(gx, y, in.r.w - gx - vw - 1, 1, src, o);
            }
            in.text_r(in.r.w, y, val, plain);
        }
    }
}

void mem_box(App& app, Rect r) {
    Screen& s = app.scr;
    const Dir& d = app.dir;
    Reg in = box(s, r, T().mem_box, "", "mem");
    if (in.r.w < 8 || in.r.h == 0) return;
    if (OptD pm = d.get("psi.mem"); pm && *pm >= 1) {
        if (!bare)
            border_text(s, r, 2, r.h - 1,
                        fmtc(64, " memory pressure {}% stalled · io {}% ", zd(*pm, 0), zd(d.get("psi.io").value_or(0), 0)),
                        warn_st());
    }
    OptD total_o = d.get("mem.total");
    if (!total_o) {
        in.text(0, 0, "no memory data", plain);
        return;
    }
    double total = *total_o;
    if (app.mem_split) {
        mem_split(app, in, total);
        return;
    }
    auto inks = mem_inks();
    std::string_view comp_name = d.has("mem.comp") ? "mem.comp" : d.has("zram.mem") ? "zram.mem" : "";
    double v[4] = {d.get("mem.app").value_or(0), d.get("mem.wired").value_or(0),
                   !comp_name.empty() ? d.get(comp_name).value_or(0) : 0, 0};
    double fr = d.get("mem.free").value_or(0);
    double rest = std::fmax(0, total - v[0] - v[1] - v[2] - fr);
    v[3] = std::fmin(d.get("mem.cache").value_or(rest), rest);
    double used = v[0] + v[1] + v[2];
    double pct = 100 * used / std::fmax(total, 1);
    std::string full = fmtc(40, "{}/{}", mib(used), mib(total));
    std::string right = in.r.w >= 4 + 6 + 5 + ulen(full) + 1 ? full : mib(used);
    in.text(0, 0, "RAM", bold);
    size_t bw = subz(in.r.w, 4 + 5 + ulen(right) + 1);
    if (bw > 0) {
        double acc = 0;
        size_t drawn = 0;
        for (size_t k = 0; k < 4; k++) {
            if (k == 2 && comp_name.empty()) continue;
            acc += v[k];
            auto upto = static_cast<size_t>(std::round(std::fmax(0, std::fmin(acc / total, 1)) * static_cast<double>(bw)));
            for (; drawn < upto; drawn++) in.put(4 + drawn, 0, 0x25A0, st(inks[k]));
        }
        for (; drawn < bw; drawn++) in.put(4 + drawn, 0, 0x25A0, st(T().meter_bg));
    }
    in.text_r(4 + bw + 5, 0, pctf(pct), pct_style(pct));
    in.text_r(in.r.w, 0, right, plain);
    if (in.r.h < 2) return;
    size_t x = 0, ly = 1;
    bool linux_ = app.info.get("os") == std::optional<std::string_view>("linux");
    static constexpr std::string_view names_mac[4] = {"app", "wired", "comp", "cache"};
    static constexpr std::string_view names_linux[4] = {"used", "kernel", "zram", "cache"};
    const std::string_view* names = linux_ ? names_linux : names_mac;
    OptD avail = d.get("mem.avail");
    for (size_t k = 0; k < 6; k++) {
        if (k == 2 && comp_name.empty()) continue;
        if (k == 5 && (!linux_ || !avail)) continue;
        std::string t = k < 4    ? fmtc(32, "{} {}", names[k], mib(v[k]))
                        : k == 4 ? fmtc(32, "free {}", mib(fr))
                                 : fmtc(32, "avail {}", mib(*avail));
        Style tst = k < 4 ? plain : st(T().free.m);
        size_t need = ulen(t) + (k < 4 ? 1 : 0);
        if (x > 0 && x + need > in.r.w) {
            if (ly + 1 >= subz(in.r.h, 1)) break;
            ly++;
            x = 0;
        }
        if (k < 4) x += in.text(x, ly, "■", st(inks[k]));
        x += in.text(x, ly, t, tst) + 1;
    }
    if (in.r.h < ly + 2) return;
    std::array<Src, 4> srcs = {track(app, "mem.app"), track(app, "mem.wired"),
                               !comp_name.empty() ? track(app, comp_name) : Src::none(), track(app, "mem.cache")};
    stacked_graph(in.sub(0, ly + 1, in.r.w, in.r.h - ly - 1), srcs, inks, total);
}

// ------------------------------------------------------------ disks

enum class DKind { Fs, Swap, Bare };
struct DEnt {
    std::string label;
    DKind kind = DKind::Fs;
    double size = 0, used = 0;
    std::vector<Src> srcs;
    bool has_io = false;
    double rd = 0, wr = 0;
    OptD util;

    [[nodiscard]] size_t rows(size_t m) const {
        switch (kind) {
        case DKind::Fs: return m;
        case DKind::Swap: return m == 4 ? 3 : m >= 2 ? 2 : 1;
        default: return m >= 2 ? 2 : 1;
        }
    }
    [[nodiscard]] Src src() const { return Src::max(srcs); }
};

// " IO% ⣀⣀⣤⣶" (and with rates: "▼1M ▲2M 12%" at the end)
void io_line(const Reg& g, size_t x0, const DEnt& e, bool rates) {
    size_t w = g.r.w;
    std::string tail;
    if (rates) {
        std::string pb = e.util ? zdw(*e.util, 0, 3, '>') + "%" : std::string();
        tail = fmtc(48, "▼{} ▲{} {}", human(e.rd * 1024), human(e.wr * 1024), pb);
    }
    size_t tx = subz(w, ulen(tail));
    if (!tail.empty() && tx > x0 + 1) g.text_r(w, 0, tail, plain);
    g.text(x0 + 1, 0, "IO%", plain);
    size_t gx = x0 + 5;
    size_t gend = !tail.empty() ? subz(tx, 1) : subz(w, 1);
    if (gend > gx + 2) g.graph(gx, 0, gend - gx, 1, e.src(), go_mini(100, T().cpu));
}

void disk_entry(const Reg& g, const DEnt& e, size_t mode) {
    size_t w = g.r.w;
    size_t lw = minz(maxz(ulen(e.label), 4), 12);
    OptD pct = e.size > 0 ? OptD(100 * e.used / e.size) : std::nullopt;
    std::string_view lbl = ucut(e.label, lw);
    if (mode == 1) {
        g.text(0, 0, lbl, title_st());
        if (e.kind == DKind::Bare) {
            io_line(g, lw + 1, e, true);
            return;
        }
        std::string tail = fmtc(40, "{}/{}", mib(e.used), mib(e.size));
        size_t mx = lw + 1;
        size_t room = subz(w, mx + 5 + ulen(tail) + 1);
        if (room > 0) g.meter_g(mx, 0, room, pct, T().used);
        g.text_r(mx + room + 5, 0, pct ? pctf(*pct) : "", pct_style(pct));
        g.text_r(w, 0, tail, plain);
        return;
    }
    g.text(0, 0, lbl, title_st());
    std::string size_s = e.kind == DKind::Bare ? std::string() : mib(e.size);
    size_t x = minz(e.label.size(), lw);  // bytes, as Zig
    size_t end = subz(w, ulen(size_s) + 1);
    std::string rb;
    if (e.has_io && btheme::opts.io_stat) rb = fmtc(48, " ▼{} ▲{} ", human(e.rd * 1024), human(e.wr * 1024));
    size_t rx = subz(end, ulen(rb));
    for (; x < subz(w, ulen(size_s)); x++) g.put(x, 0, 0x2500, div_st());
    if (!rb.empty() && rx > lw + 2) g.text(rx, 0, rb, plain);
    if (!size_s.empty()) g.text_r(w, 0, size_s, plain);
    size_t y = 1;
    if ((mode >= 3 || e.kind == DKind::Bare) && e.has_io && y < g.r.h) {
        io_line(g.sub(0, y, w, 1), 0, e, false);
        y++;
    }
    if (e.kind == DKind::Bare) return;
    size_t rows_left = subz(g.r.h, y);
    struct Field {
        std::string_view l;
        double v;
        const Grad& grad;
    };
    const Field fields[2] = {{"Used:", e.used, T().used}, {"Free:", std::fmax(0, e.size - e.used), T().free}};
    for (size_t i = 0; i < minz(rows_left, 2); i++) {
        OptD fp = e.size > 0 ? OptD(100 * fields[i].v / e.size) : std::nullopt;
        std::string vs = mib(fields[i].v);
        g.text(1, y, fields[i].l, plain);
        g.text_r(11, y, fp ? pctf(*fp) : "", pct_style(fp));
        size_t mx = 12;
        if (w > mx + ulen(vs) + 2) g.meter_g(mx, y, w - mx - ulen(vs) - 1, fp, fields[i].grad);
        g.text_r(w, y, vs, plain);
        y++;
    }
}

// does the comma list contain dev?
bool list_has(std::string_view list, std::string_view dev) {
    Split it(list, ',');
    while (auto p = it.next())
        if (*p == dev) return true;
    return false;
}

void disk_box(App& app, Rect r) {
    Screen& s = app.scr;
    const Dir& d = app.dir;
    Reg in = box(s, r, T().mem_box, "", "disks");
    if (in.r.w < 12 || in.r.h == 0) return;
    constexpr size_t kMaxEnts = 24;
    std::vector<DEnt> ents;
    std::optional<std::string_view> only_disk;
    size_t ndisk = 0;
    for (const std::string& name : d.names)
        if (name.starts_with("d.") && name.ends_with(".u") && name.size() >= 4) {
            ndisk++;
            only_disk = std::string_view(name).substr(2, name.size() - 4);
        }
    if (ndisk != 1) only_disk.reset();
    for (const std::string& name : d.names) {
        if (ents.size() + 2 >= kMaxEnts) break;
        if (!name.starts_with("fs.") || !name.ends_with(".size") || name.size() < 8) continue;
        DEnt e;
        e.label = name.substr(3, name.size() - 8);
        e.kind = DKind::Fs;
        e.size = d.get(name).value_or(0);
        e.used = d.get(fmtc(96, "fs.{}.used", e.label)).value_or(0);
        auto devs_o = app.info.get(fmtc(96, "fs.{}.dev", e.label));
        std::string only;
        if (!devs_o && only_disk && only_disk->size() < 256) only = std::string(*only_disk);
        std::string_view devs = devs_o ? *devs_o : std::string_view(only);
        Split it(devs, ',');
        while (auto p = it.next()) {
            if (p->empty()) continue;
            Src src = track(app, fmtc(96, "d.{}.u", *p));
            if (src.kind == Src::Kind::None) continue;
            if (e.srcs.size() < 8) e.srcs.push_back(src);
            e.has_io = true;
            e.rd += d.get(fmtc(96, "d.{}.r", *p)).value_or(0);
            e.wr += d.get(fmtc(96, "d.{}.w", *p)).value_or(0);
        }
        ents.push_back(std::move(e));
    }
    double swap_total = d.get("swap.total").value_or(0);
    if (btheme::opts.swap_disk && swap_total > 0) {
        DEnt e;
        e.label = "swap";
        e.kind = DKind::Swap;
        e.size = swap_total;
        e.used = d.get("swap.used").value_or(0);
        ents.push_back(std::move(e));
    }
    if (!only_disk)
        for (const std::string& name : d.names) {
            if (ents.size() == kMaxEnts) break;
            if (!name.starts_with("d.") || !name.ends_with(".u") || name.size() < 4) continue;
            std::string_view dev = std::string_view(name).substr(2, name.size() - 4);
            bool claimed = false;
            for (const DEnt& o : ents) {
                if (o.kind != DKind::Fs) continue;
                auto devs = app.info.get(fmtc(96, "fs.{}.dev", o.label));
                if (list_has(devs.value_or(""), dev)) claimed = true;
            }
            if (claimed) continue;
            DEnt e;
            e.label = std::string(dev);
            e.kind = DKind::Bare;
            e.has_io = true;
            e.srcs.push_back(track(app, name));
            e.rd = d.get(fmtc(96, "d.{}.r", dev)).value_or(0);
            e.wr = d.get(fmtc(96, "d.{}.w", dev)).value_or(0);
            e.util = d.get(name);
            ents.push_back(std::move(e));
        }
    if (ents.empty()) {
        in.text(0, 0, "no filesystems", plain);
        return;
    }
    size_t mode = 4;
    for (; mode > 1; mode--) {
        size_t need = 0;
        for (const DEnt& e : ents) need += e.rows(mode);
        if (need <= in.r.h) break;
    }
    size_t y = 0;
    for (size_t ei = 0; ei < ents.size(); ei++) {
        DEnt& e = ents[ei];
        if (y >= in.r.h) break;
        Reg g = in.sub(0, y, in.r.w, e.rows(mode));
        y += e.rows(mode);
        if (e.kind != DKind::Swap) e.label = masked(2, "disk", ei + 1, e.label);
        disk_entry(g, e, mode);
    }
}

// ------------------------------------------------------------ network

void net_info(const Reg& g, size_t y, size_t rows, std::string_view arrow, Ink col, double now, double top, OptD total,
              bool zoomed) {
    if (rows == 0 || y >= g.r.h) return;
    g.text(0, y, arrow, st(col));
    g.text(2, y, fmtc(64, "{} ({})", rate_str(now), mbps(now)), plain);
    if (rows > 1 && y + 1 < g.r.h) {
        g.text(0, y + 1, arrow, st(col));
        g.text(2, y + 1, zoomed ? "Peak:" : "Top:", plain);
        g.text_r(g.r.w, y + 1, rate_str(top), plain);
    }
    if (rows > 2 && y + 2 < g.r.h && total) {
        g.text(0, y + 2, arrow, st(col));
        g.text(2, y + 2, "Total:", plain);
        g.text_r(g.r.w, y + 2, mib(*total), plain);
    }
}

bool phys_kind(std::string_view k) { return k == "ether" || k == "wifi"; }

void net_box(App& app, Rect r) {
    Screen& s = app.scr;
    const Dir& d = app.dir;
    Ink col = T().net_box;
    Reg in = box(s, r, col, "", "net");
    if (in.r.w < 10 || in.r.h < 2) return;
    std::string best;
    double best_tot = -1;
    OptD rx_tot, tx_tot;
    for (const std::string& name : d.names) {
        size_t nl = name.size();
        if (!name.starts_with("n.") || !name.ends_with(".rxtot") || nl < 8 || nl - 8 >= 256) continue;
        std::string ifn = name.substr(2, nl - 8);
        if (!phys_kind(app.iface_kind(ifn))) continue;
        double rt = d.get(name).value_or(0);
        double tt = d.get(fmtc(96, "n.{}.txtot", ifn)).value_or(0);
        rx_tot = rx_tot.value_or(0) + rt;
        tx_tot = tx_tot.value_or(0) + tt;
        if (rt + tt > best_tot) {
            best_tot = rt + tt;
            best = ifn;
        }
    }
    if (best.empty())
        for (const std::string& name : d.names) {
            size_t nl = name.size();
            if (!name.starts_with("n.") || !name.ends_with(".rx") || nl < 5 || nl - 5 >= 256) continue;
            std::string ifn = name.substr(2, nl - 5);
            if (phys_kind(app.iface_kind(ifn))) {
                best = ifn;
                break;
            }
        }
    {
        size_t x = 2 + tag_width({{"net", plain}});
        std::string_view ip;
        std::string kb;
        if (!best.empty() && g_privacy == 0) {
            kb = fmtc(64, "addr.{}", best);
            ip = app.info.get(kb).value_or("");
        }
        x += tag(s, r, x, 0, col, {{ip, title_st()}}, false);
        size_t end = r.w - 1;
        if (g_privacy < 2) end = subz(end, tag_r(s, r, end, 0, col, {{best, title_st()}}, false));
        Style sync_st = app.net_sync ? title_st() : inactive();
        if (end > x + 8) tag_r(s, r, end, 0, col, {{"s", hi_st()}, {"ync", sync_st}}, false);
    }
    {
        OptD ts_rx, ts_tx;
        for (const std::string& name : d.names) {
            size_t nl = name.size();
            if (!name.starts_with("n.") || nl < 6) continue;
            bool is_rx = name.ends_with(".rx");
            if (!is_rx && !name.ends_with(".tx")) continue;
            if (nl - 5 >= 256) continue;
            std::string ifn = name.substr(2, nl - 5);
            if (app.iface_kind(ifn) != "tailscale") continue;
            double v = d.get(name).value_or(0) * 1024;
            if (is_rx) ts_rx = ts_rx.value_or(0) + v;
            else ts_tx = ts_tx.value_or(0) + v;
        }
        if (ts_rx || ts_tx) {
            std::string t = fmtc(80, "{} ▼{} ▲{}", vpn_label(), rate_str(ts_rx.value_or(0)), rate_str(ts_tx.value_or(0)));
            if (!bare) tag_r(s, r, r.w - 1, r.h - 1, col, {{t, gtext()}}, true);
        }
    }
    Derived der = app.derive(Look::dir(app.dir));
    bool zoomed = app.zoomed();
    Src rx_src = pick(app, app.h_rx, app.z.rx), tx_src = pick(app, app.h_tx, app.z.tx);
    const size_t ib_w = 27;
    bool side = in.r.w >= ib_w + 20 && in.r.h >= 6;
    size_t info_rows = side ? 0 : minz(2, subz(in.r.h, 2));
    size_t gw = side ? in.r.w - ib_w : in.r.w;
    size_t gh_total = in.r.h - info_rows;
    size_t up_h = (gh_total + 1) / 2, dn_h = gh_total - up_h;
    size_t n = 2 * gw;
    double rx_max = rx_src.max_of(n), tx_max = tx_src.max_of(n);
    double rtop = nice_rate(rx_max), ttop = nice_rate(tx_max);
    if (app.net_sync) {
        rtop = std::fmax(rtop, ttop);
        ttop = rtop;
    }
    in.graph(0, 0, gw, up_h, rx_src, go_main(rtop, T().download, false));
    in.graph(0, up_h, gw, dn_h, tx_src, go_main(ttop, T().upload, true));
    if (gw > 8) {
        in.text(0, 0, human(rtop), gtext());
        if (dn_h > 0) in.text(0, gh_total - 1, human(ttop), gtext());
    }
    double rx = der.rx.value_or(0), tx = der.tx.value_or(0);
    if (side) {
        size_t per = in.r.h >= 10 ? 3 : in.r.h >= 8 ? 2 : 1;
        size_t gap = in.r.h >= 2 * per + 3 ? 1 : 0;
        size_t bh = 2 * per + gap + 2;
        Rect br{in.r.x + gw, in.r.y + subz(in.r.h, bh) / 2, ib_w, minz(bh, in.r.h)};
        frame(s, br, T().div_line);
        tag(s, br, 2, 0, T().div_line, {{"download", title_st()}}, false);
        tag(s, br, 2, br.h - 1, T().div_line, {{"upload", title_st()}}, true);
        Reg g = Reg{&s, br}.sub(1, 1, br.w - 2, subz(br.h, 2));
        net_info(g, 0, per, "▼", T().download.e, rx, rx_max, rx_tot, zoomed);
        net_info(g, per + gap, per, "▲", T().upload.e, tx, tx_max, tx_tot, zoomed);
    } else if (info_rows > 0) {
        size_t y0 = gh_total;
        in.text(0, y0, fmtc(96, "▼ {}  ▲ {}", rate_str(rx), rate_str(tx)), plain);
        if (info_rows > 1) {
            std::string line2 = rx_tot ? fmtc(96, "Total ▼ {} ▲ {}", mib(*rx_tot), mib(tx_tot.value_or(0)))
                                       : fmtc(96, "Top ▼ {} ▲ {}", rate_str(rx_max), rate_str(tx_max));
            in.text(0, y0 + 1, line2, plain);
        }
    }
}

// ------------------------------------------------------------ frame

// Under 6 rows: no boxes, one line each for CPU, RAM and GPUs.
void draw_ticker(App& app) {
    Screen& s = app.scr;
    Reg g{&s, Rect{0, 0, s.w, s.h}};
    size_t y = 0;
    Look l = Look::dir(app.dir);
    Derived dv = app.derive(l);
    {
        std::string cl = app.cached_label();
        size_t x = g.text(0, 0, app.host_name(), title_st());
        if (!cl.empty()) x += g.text(x, 0, cl, gtext());
        Power pw = power_of(app.info, l);
        std::string pw_s = pw.total ? fmtc(48, "↯{} ", watts_str(*pw.total)) : std::string();
        std::string right = fmtc(64, "{}▼{} ▲{}", pw_s, dv.rx ? mbps(*dv.rx) : std::string("-"),
                                 dv.tx ? mbps(*dv.tx) : std::string("-"));
        if (x + 2 + ulen(right) <= s.w) g.text_r(s.w, 0, right, plain);
        y = 1;
    }
    if (y < s.h) {
        cpu_line(app, g.sub(0, y, s.w, 1));
        y++;
    }
    auto gr = gpu_rows(app);
    if (y < s.h && dv.ram) {
        double tot = app.dir.get("mem.total").value_or(0);
        std::string right = fmtc(40, "{}/{}", mib(tot * *dv.ram / 100), mib(tot));
        meter_line(g.sub(0, y, s.w, 1), "RAM", dv.ram, Src::none(), 100, right);
        y++;
    }
    for (const GpuRow& row : gr) {
        if (y >= s.h) break;
        gpu_line(app, g.sub(0, y, s.w, 1), row);
        y++;
    }
    if (y < s.h && !app.status_msg.empty()) g.text(0, y, app.status_msg, warn_st());
    paint_theme(s);
}

// Box frames with the message in each body until the host's data arrives.
void draw_loading(App& app, std::string_view msg) {
    Screen& s = app.scr;
    BPlan p = btop_plan(s.w, s.h, false, false);
    bare = s.w < kBareBelow && p.kind == BKind::Narrow;
    if (p.kind == BKind::Ticker) {
        s.text(0, 0, app.host_name(), title_st(), s.w);
        if (s.h > 1) s.text(0, 1, msg, plain, s.w);
        paint_theme(s);
        return;
    }
    struct B {
        Rect r;
        Ink col;
        std::string_view t;
    };
    const B boxes[4] = {{p.cpu, T().cpu_box, "cpu"}, {p.mem, T().mem_box, "mem"}, {p.disks, T().mem_box, "disks"},
                        {p.net, T().net_box, "net"}};
    for (const B& b : boxes) {
        if (b.r.h == 0) continue;
        Reg in = box(s, b.r, b.col, "", b.t);
        if (in.r.w == 0 || in.r.h == 0) continue;
        std::string_view m = ucut(msg, in.r.w);
        in.text(subz(in.r.w, ulen(m)) / 2, in.r.h / 2, m, plain);
    }
    tag(s, p.cpu, 8, 0, T().cpu_box, {{app.host_name(), title_st()}}, false);
    app.footer(p.footer_y, s.w);
    paint_theme(s);
}

}  // namespace

void btop_stacked_graph(Screen& s, Rect r, std::span<const Src> srcs, std::span<const Ink> inks, double top) {
    stacked_graph(Reg{&s, r}, srcs, inks, top);
}

namespace {

void draw_boxes(App& app, const BPlan& p, const Power& pw) {
    cpu_box(app, p.cpu, p.kind == BKind::Narrow || (p.kind == BKind::Strip && p.cpu.w < 90));
    if (p.mem.h > 0) mem_box(app, p.mem);
    if (p.disks.h > 0) disk_box(app, p.disks);
    if (p.net.h > 0) net_box(app, p.net);
    if (p.power.h > 0) power_box(app, p.power, pw);
    if (p.procs.h > 0) proc_box(app, p.procs);
    if (p.sensors.h > 0) sensors_box(app, p.sensors);
}

// Draw the tall page off screen, then show its rows from app.vscroll.
bool draw_paged(App& app, const BPlan& tp, size_t avail, const Power& pw) {
    const size_t w = app.scr.w;
    const size_t total = tp.footer_y;
    app.vscr.resize_grid(w, total);
    app.vmax = total - avail;
    app.vpage = avail;
    app.vscroll = minz(app.vscroll, app.vmax);
    app.vscr.clear();
    app.vscr.clipped = 0;
    std::swap(app.scr, app.vscr);
    app.hits.dy = app.vscroll;
    app.hits.clip_h = avail;
    draw_boxes(app, tp, pw);
    paint_theme(app.scr);
    std::swap(app.scr, app.vscr);
    app.hits.dy = 0;
    app.hits.clip_h = SIZE_MAX;
    Screen& s = app.scr;
    s.clipped += app.vscr.clipped;
    std::copy_n(app.vscr.back.begin() + static_cast<long>(app.vscroll * w), avail * w, s.back.begin());
    app.footer(avail, w);
    paint_theme(s);
    return true;
}

}  // namespace

void btop_draw(App& app) {
    Screen& s = app.scr;
    // a page taller than the window only where draw_paged says so
    app.vmax = 0;
    app.vpage = 0;
    if (auto lm = app.loading_msg()) {
        draw_loading(app, *lm);
        return;
    }
    Power pw = power_of(app.info, Look::dir(app.dir));
    bool has_power = false;
    for (const std::string& name : app.dir.names) {
        size_t nl = name.size();
        if (name.starts_with("p.") || (nl > 3 && name[1] >= '0' && name[1] <= '9' && name.ends_with(".pw"))) has_power = true;
    }
    const BoxOpts o = app.box_opts(has_power);
    BPlan p = btop_plan_with(s.w, s.h, o);
    app.pv.want_procs = false;
    app.pv.want_sensors = false;
    bare = s.w < kBareBelow && p.kind == BKind::Narrow;
    if (p.kind == BKind::Ticker) {
        draw_ticker(app);
        return;
    }
    if (p.kind == BKind::Narrow)
        if (auto tp = btop_tall_plan(s.w, p.footer_y, o))
            if (draw_paged(app, *tp, p.footer_y, pw)) return;
    app.vscroll = 0;
    draw_boxes(app, p, pw);
    app.footer(p.footer_y, s.w);
    paint_theme(s);
}

void btop_proc_box(App& app, Rect r) { proc_box(app, r); }

}  // namespace vitals
