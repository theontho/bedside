// TUI helpers: layout plans, formatting, braille cells, themes, sticky
// layout, privacy masking, and draw-inside-the-box checks (ports of the Zig
// tests in btop.zig, tui.zig, graph.zig, btheme.zig, term.zig, jobsview.zig,
// fleet.zig).
#include <fcntl.h>

#include <cmath>
#include <limits>

#include "btheme.hpp"
#include "btop.hpp"
#include "config.hpp"
#include "fleet.hpp"
#include "test.hpp"
#include "tui_app.hpp"

using namespace vitals;

namespace {

bool has_text(const Screen& s, std::string_view needle) {
    for (size_t y = 0; y < s.h; y++) {
        std::string line;
        for (size_t x = 0; x < s.w; x++) utf8_put(line, s.at(x, y).ch);
        if (line.find(needle) != std::string::npos) return true;
    }
    return false;
}

struct FakeApp {
    Config cfg;
    App app{cfg};

    explicit FakeApp(bool mac) {
        app.hosts.push_back({"local", "/nonexistent"});
        std::vector<std::string> names = {
            "cpu",          "load1",        "load5",          "load15",         "cpu.mhz",     "t.cpu",
            "mem.total",    "mem.used",     "mem.avail",      "mem.cache",      "mem.free",    "mem.app",
            "mem.wired",    "mem.comp",     "swap.total",     "swap.used",      "g0.u",        "g0.mem",
            "g0.memt",      "g0.t",         "g0.pw",          "p.pkg",          "d.nvme0n1.u", "d.nvme0n1.r",
            "d.nvme0n1.w",  "d.sda.u",      "d.sda.r",        "d.sda.w",        "fs.root.used", "fs.root.size",
            "fs.models.used", "fs.models.size", "n.eno1.rx",  "n.eno1.tx",      "n.eno1.rxtot", "n.eno1.txtot"};
        size_t ncores = mac ? 10 : 12;
        for (size_t i = 0; i < ncores; i++) names.push_back(std::format("c.{}", i));
        app.dir.reset(names.size());
        for (size_t i = 0; i < names.size(); i++) {
            app.dir.set(i, names[i], 1);
            app.dir.vals[i] = static_cast<int64_t>(10 + (i * 37) % 90);
        }
        app.dir.index();
        app.tracks.sync(app.dir);
        app.info.set(mac ? "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\n"
                           "gpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
                         : "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\n"
                           "gpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\n"
                           "fs.models.dev=sda\n");
        for (size_t i = 0; i < 700; i++) {
            app.h_cpu.push(static_cast<double>(i % 100));
            app.h_rx.push(static_cast<double>((i * 7919) % 5000000));
            app.h_tx.push(static_cast<double>((i * 104729) % 800000));
            app.tracks.push(Look::dir(app.dir));
        }
        app.style = StyleKind::Btop;
        app.have_data = true;
        app.last_t = 1700000000 + 86400;
    }
};

}  // namespace

TEST(tui_btop_plan_tiles_screen) {
    const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {40, 24}};
    const bool hps[][2] = {{true, true}, {false, true}, {false, false}};
    for (const auto& sz : sizes) {
        for (const auto& hp : hps) {
            BPlan p = btop_plan(sz[0], sz[1], hp[0], hp[1]);
            std::vector<uint8_t> cover(200 * 60, 0);
            for (const Rect& r : {p.cpu, p.mem, p.disks, p.net, p.gpu, p.power}) {
                if (r.h == 0) continue;
                CHECK(r.w >= 4 && r.h >= 3);
                CHECK(r.x + r.w <= sz[0] && r.y + r.h <= p.footer_y);
                for (size_t y = r.y; y < r.y + r.h; y++)
                    for (size_t x = r.x; x < r.x + r.w; x++) cover[y * 200 + x]++;
            }
            for (size_t y = 0; y < p.footer_y; y++)
                for (size_t x = 0; x < sz[0]; x++) CHECK_EQ(int{cover[y * 200 + x]}, 1);
            if (sz[0] >= 100) CHECK(p.disks.h > 0 && (p.gpu.h > 0) == hp[0] && (p.power.h > 0) == hp[1]);
        }
    }
    CHECK(btop_plan(200, 55, true, true).kind == BKind::Wide);
    CHECK(btop_plan(160, 50, true, true).kind == BKind::Wide);
    CHECK(btop_plan(120, 40, true, true).kind == BKind::Medium);
    CHECK(btop_plan(80, 30, true, true).kind == BKind::Narrow);
    BPlan n = btop_plan(60, 40, true, true);
    CHECK(n.gpu.h > 0 && n.power.h > 0 && n.disks.h > 0);
    // degenerate sizes never produce boxes larger than the screen
    for (size_t w = 0; w < 12; w++)
        for (size_t h = 0; h < 12; h++) {
            BPlan q = btop_plan(w, h, true, true);
            for (const Rect& r : {q.cpu, q.mem, q.disks, q.net, q.gpu, q.power})
                if (r.h > 0) CHECK(r.x + r.w <= w && r.y + r.h <= h);
        }
}

TEST(tui_formatting) {
    CHECK_EQ(rate_str(1.21 * 1048576), std::string("1.21 MiB/s"));
    CHECK_EQ(rate_str(512), std::string("512 B/s"));
    CHECK_EQ(mbps(1.25e6), std::string("10.0 Mbps"));
    CHECK_EQ(uptime_str(7 * 86400 + 15 * 3600 + 28 * 60 + 5), std::string("up 7d 15:28"));
    CHECK_EQ(uptime_str(300), std::string("up 00:05"));
    CHECK_EQ(rate_str(nice_rate(9.54 * 1048576)), std::string("10.0 MiB/s"));
    CHECK_EQ(rate_str(nice_rate(0)), std::string("1.00 KiB/s"));
    CHECK_EQ(rate_str(nice_rate(300 * 1024)), std::string("500 KiB/s"));
    CHECK_EQ(rate_str(nice_rate(650 * 1024)), std::string("1.00 MiB/s"));
    // hostile values: no UB, bounded output
    CHECK(uptime_str(std::numeric_limits<int64_t>::max()).size() < 40);
    CHECK(uptime_str(std::numeric_limits<int64_t>::min()).size() < 40);
    CHECK(rate_str(std::numeric_limits<double>::infinity()).size() < 40);
    CHECK(rate_str(NAN).size() < 40);
    CHECK(rate_str(-5).size() < 40);
    CHECK(human(1e300).size() < 40);
    CHECK(watts_str(1e300).size() < 40);
}

TEST(tui_zoom_source_resamples) {
    const float z[] = {1, 2, 3, 4, 5, 6, 7, 8};
    Src src = Src::zoom(z);
    CHECK_EQ(src.at(4, 0), 2.0f);
    CHECK_EQ(src.at(4, 3), 8.0f);
    CHECK_EQ(src.at(16, 0), 1.0f);
    CHECK_EQ(src.at(16, 15), 8.0f);
    CHECK(std::isnan(Src::zoom({}).at(4, 0)));
    // a slice shorter than the window pads with gaps on the left
    Src sl = Src::slice(std::span(z, 2));
    CHECK(std::isnan(sl.at(4, 0)));
    CHECK_EQ(sl.at(4, 3), 2.0f);
}

TEST(tui_braille_cells) {
    CHECK_EQ(graph_cell(0, 0, false), 0x2800u);
    CHECK_EQ(graph_cell(4, 4, false), 0x28FFu);
    CHECK_EQ(graph_cell(4, 4, true), 0x28FFu);
    CHECK_EQ(graph_cell(1, 0, false), 0x2840u);
    CHECK_EQ(graph_cell(0, 1, false), 0x2880u);
    CHECK_EQ(graph_cell(1, 1, false), 0x28C0u);
    CHECK_EQ(graph_cell(1, 1, true), 0x2809u);
    CHECK_EQ(graph_cell(4, 0, false), 0x2847u);
    CHECK_EQ(graph_cell(2, 3, false), 0x28F4u);
    CHECK_EQ(graph_cell(9, 9, false), 0x28FFu);  // clamped
}

TEST(tui_levels_and_scaling) {
    CHECK_EQ(graph_level(NAN, 100, 2), size_t{0});
    CHECK_EQ(graph_level(0, 100, 2), size_t{0});
    CHECK_EQ(graph_level(0.1f, 100, 2), size_t{1});
    CHECK_EQ(graph_level(50, 100, 2), size_t{4});
    CHECK_EQ(graph_level(250, 100, 2), size_t{8});
    CHECK_EQ(graph_level(std::numeric_limits<float>::infinity(), 100, 2), size_t{8});
    CHECK_EQ(graph_level(5, NAN, 2), size_t{0});
    CHECK_EQ(nice_top(0), 1.0);
    CHECK_EQ(nice_top(1), 1.0);
    CHECK_EQ(nice_top(1001), 2000.0);
    CHECK_EQ(nice_top(3.3e6), 5e6);
    CHECK_EQ(nice_top(0.31), 0.5);
    CHECK_EQ(nice_top(NAN), 1.0);
}

TEST(tui_gradient) {
    CHECK_EQ(grad_at(kDefaultGrad, 0), ink_rgb(0x77, 0xca, 0x9b));
    CHECK_EQ(grad_at(kDefaultGrad, 0.5), ink_rgb(0xcb, 0xc0, 0x6c));
    CHECK_EQ(grad_at(kDefaultGrad, 0.5001), grad_at(kDefaultGrad, 0.5));
    CHECK_EQ(grad_at(kDefaultGrad, -3), grad_at(kDefaultGrad, 0));
    CHECK_EQ(grad_at(kDefaultGrad, 7), grad_at(kDefaultGrad, 1));
    CHECK_EQ(grad_at(kDefaultGrad, NAN), grad_at(kDefaultGrad, 1));  // Zig: @min(nan, 1) = 1
}

TEST(tui_graph_draws_inside_box) {
    Screen s;
    s.resize(10, 6);
    s.clear();
    const float vals[] = {0, 25, 50, 100, NAN, 75};
    graph_draw(s, 2, 1, 3, 2, Src::slice(vals), GOpts{});
    GOpts down;
    down.down = true;
    down.by_value = true;
    graph_draw(s, 2, 3, 3, 2, Src::slice(vals), down);
    CHECK_EQ(s.clipped, size_t{0});
    CHECK_EQ(s.at(2, 2).ch, graph_cell(0, 2, false));
    CHECK_EQ(s.at(2, 1).ch, uint32_t{' '});
    CHECK_EQ(s.at(3, 2).ch, graph_cell(4, 4, false));
    CHECK_EQ(s.at(3, 1).ch, graph_cell(0, 4, false));
    CHECK_EQ(s.at(2, 3).ch, graph_cell(0, 2, true));
    CHECK_EQ(s.at(0, 0).ch, uint32_t{' '});
    CHECK_EQ(s.at(5, 1).ch, uint32_t{' '});
    graph_meter(s, 0, 5, 10, 40, MOpts{});
    CHECK_EQ(s.clipped, size_t{0});
    CHECK(ink_kind(s.at(3, 5).st.fg) == kInkRgb);
    graph_meter(s, 0, 5, 10, std::numeric_limits<double>::infinity(), MOpts{});
    graph_meter(s, 0, 5, 10, NAN, MOpts{});
    CHECK_EQ(s.clipped, size_t{0});
}

TEST(tui_theme_colours) {
    CHECK(btheme::parse_color("#2d353b") == ink_rgb(0x2d, 0x35, 0x3b));
    CHECK(btheme::parse_color("#60") == ink_rgb(0x60, 0x60, 0x60));
    CHECK(btheme::parse_color("10 20 30") == ink_rgb(10, 20, 30));
    CHECK(!btheme::parse_color(""));
    CHECK(!btheme::parse_color("#zzzzzz"));
    CHECK(!btheme::parse_color("300 0 0"));
}

TEST(tui_theme_file) {
    Theme t = kDefaultTheme;
    btheme::parse_theme(t,
                        "# comment\n"
                        "theme[main_bg]=\"#2d353b\"\n"
                        "theme[cpu_box]=\"#d699b6\"\n"
                        "theme[cpu_start]=\"#83c092\"\n"
                        "theme[cpu_mid]=\"#7fbbb3\"\n"
                        "theme[cpu_end]=\"#d699b6\"\n"
                        "theme[temp_start]=\"#000000\"\n"
                        "theme[temp_mid]=\"\"\n"
                        "theme[temp_end]=\"#ffffff\"\n"
                        "theme[used_start]=\"#a7c080\"\n"
                        "theme[used_mid]=\"\"\n"
                        "theme[used_end]=\"\"\n");
    CHECK_EQ(t.main_bg, ink_rgb(0x2d, 0x35, 0x3b));
    CHECK_EQ(t.cpu_box, ink_rgb(0xd6, 0x99, 0xb6));
    CHECK_EQ(t.cpu.m, ink_rgb(0x7f, 0xbb, 0xb3));
    CHECK_EQ(t.temp.m, ink_rgb(0x80, 0x80, 0x80));
    CHECK_EQ(t.used.s, t.used.e);
    CHECK_EQ(t.net_box, kDefaultTheme.net_box);
}

TEST(tui_btop_conf) {
    BOpts o;
    auto name = btheme::parse_conf(o,
                                   "color_theme = \"current\"\n"
                                   "theme_background = false\n"
                                   "rounded_corners = true\n"
                                   "cpu_single_graph = false\n"
                                   "show_coretemp = false\n"
                                   "net_sync = true\n"
                                   "update_ms = 1500\n");
    CHECK(name == std::optional<std::string>("current"));
    CHECK(!o.background && o.rounded && !o.coretemp && o.net_sync);
    CHECK_EQ(o.update_ms, 1500u);
}

TEST(tui_256_and_sgr) {
    CHECK_EQ(int{to256(0, 0, 0)}, 16);
    CHECK_EQ(int{to256(255, 255, 255)}, 231);
    CHECK_EQ(int{to256(255, 0, 0)}, 196);
    CHECK_EQ(int{to256(0, 255, 0)}, 46);
    CHECK_EQ(int{to256(128, 128, 128)}, 244);
    ColorMode saved = color_mode;
    color_mode = ColorMode::Truecolor;
    std::string b;
    Screen::sgr(b, Style{ink_rgb(1, 2, 3), ink_idx(236), true, false});
    CHECK_EQ(b, std::string("\x1b[0;1;38;2;1;2;3;48;5;236m"));
    color_mode = ColorMode::X256;
    b.clear();
    Screen::sgr(b, Style{ink_rgb(255, 0, 0), 0, false, false});
    CHECK_EQ(b, std::string("\x1b[0;38;5;196m"));
    b.clear();
    Screen::sgr(b, Style::fgc(kRed));
    CHECK_EQ(b, std::string("\x1b[0;31m"));
    color_mode = saved;
}

TEST(tui_screen_diff_only_writes_changes) {
    Fd fd = open_fd("/dev/null", O_WRONLY);
    CHECK(static_cast<bool>(fd));
    Screen s;
    s.resize(10, 2);
    s.clear();
    s.text(0, 0, "hello", Style::strong(), 10);
    CHECK(s.flush(fd.get()) > 20);
    s.clear();
    s.text(0, 0, "hello", Style::strong(), 10);
    CHECK_EQ(s.flush(fd.get()), size_t{0});
    s.put(9, 1, 0x2588, Style::fgc(kRed));
    size_t third = s.flush(fd.get());
    CHECK(third > 0 && third < 30);
    // writes outside the screen are counted, not performed
    s.put(10, 0, 'x', Style::plain());
    s.put(0, 2, 'x', Style::plain());
    CHECK_EQ(s.clipped, size_t{2});
}

TEST(tui_utf8_helpers) {
    CHECK_EQ(ulen("a·b"), size_t{3});
    CHECK_EQ(ulen("\xff\xfe"), size_t{2});  // invalid bytes count one cell each
    std::string o;
    utf8_put(o, 0xD800);
    CHECK_EQ(o, std::string("?"));
    o.clear();
    utf8_put(o, 0x110000);
    CHECK_EQ(o, std::string("?"));
    Screen s;
    s.resize(4, 1);
    s.clear();
    CHECK(s.text(0, 0, "\xe2\x96", Style::plain(), 4) <= 2);  // truncated sequence: no overread
    s.clipped = 0;
    s.text(2, 0, "abcdef", Style::plain(), 100);  // past the edge: counted as clipped
    CHECK_EQ(s.clipped, size_t{4});
}

TEST(tui_sticky_layout) {
    size_t frame = 0;
    auto measure = [&](size_t gh, size_t* out) -> size_t {
        const size_t a[] = {10, 10, 5, 5}, b[] = {10, 9, 5, 5};
        const size_t* src = frame % 2 == 0 ? a : b;
        for (size_t i = 0; i < 4; i++) out[i] = src[i] + gh;
        return 4;
    };
    Layout l;
    size_t h[16];
    LayoutKey key{160, 50, 0, 4, 0};
    layout_plan(l, key, 50, 2, measure, h);
    auto side0 = l.side;
    size_t gh0 = l.gh;
    frame = 1;
    Layout fresh;
    layout_plan(fresh, key, 50, 2, measure, h);
    CHECK(!std::equal(side0.begin(), side0.begin() + 4, fresh.side.begin()));
    for (size_t i = 0; i < 20; i++) {
        frame = i;
        layout_plan(l, key, 50, 2, measure, h);
        CHECK(std::equal(side0.begin(), side0.begin() + 4, l.side.begin()));
        CHECK_EQ(l.gh, gh0);
    }
    layout_plan(l, key, 2 + 15 + 2 * gh0 - 2, 2, measure, h);
    CHECK(std::equal(side0.begin(), side0.begin() + 4, l.side.begin()));
    CHECK(l.gh < gh0);
    layout_plan(l, LayoutKey{100, 50, 0, 4, 0}, 50, 2, measure, h);
    CHECK_EQ(l.key.w, size_t{100});
}

TEST(tui_privacy_masking) {
    int saved = g_privacy;
    g_privacy = 0;
    CHECK_EQ(masked(1, "host ", 2, "gpu-box"), std::string("gpu-box"));
    g_privacy = 1;
    CHECK_EQ(masked(1, "host ", 2, "gpu-box"), std::string("host 2"));
    CHECK_EQ(masked(2, "disk", 1, "nvme0n1"), std::string("nvme0n1"));
    g_privacy = 2;
    CHECK_EQ(masked(2, "disk", 1, "nvme0n1"), std::string("disk1"));
    g_privacy = saved;
}

TEST(tui_info_and_dir_hostile_values) {
    Info in;
    in.set("interval=1e300\nboot=-inf\ncores.e=nan\nx=3\nhost=a=b\n");
    CHECK(in.num("interval") == std::optional<double>(1e300));
    CHECK(!in.num("boot"));
    CHECK(!in.num("cores.e"));
    CHECK(in.num("x") == std::optional<double>(3));
    CHECK(in.get("host") == std::optional<std::string_view>("a=b"));
    CHECK(!in.get("missing"));
    std::string big(20000, 'a');
    in.set(big);  // capped, no crash
    CHECK(in.text().size() <= kInfoCap);
    // a directory with duplicate names: the first occurrence wins
    Dir d;
    d.reset(3);
    d.set(0, "cpu", 10);
    d.set(1, "cpu", 1);
    d.set(2, "z", 0);
    d.index();
    d.vals = {500, 7, 3};
    CHECK(d.get("cpu") == std::optional<double>(50));
    CHECK(d.find("nope") < 0);
    d.truncate(1);
    CHECK_EQ(d.size(), size_t{1});
    CHECK(!d.has("z"));
    // string helpers never slice past the end
    CHECK(!mid("n.rx", 2, 3));
    CHECK_EQ(sub("abc", 5, 9), std::string_view(""));
    CHECK_EQ(subz(3, 5), size_t{0});
}

TEST(tui_tracks_wanted) {
    CHECK(Tracks::wanted("c.0"));
    CHECK(Tracks::wanted("mem.used"));
    CHECK(!Tracks::wanted("n.eth0.rxtot"));
}

TEST(tui_jobs_untracked_and_loading) {
    Screen s;
    s.resize(100, 6);
    JobsView v;
    v.have = true;
    s.clear();
    v.draw(s, "mac", true, 0);
    CHECK(has_text(s, "does not track agent-coord jobs"));
    CHECK(!has_text(s, "no agent-coord jobs running"));
    s.clear();
    v.draw(s, "mac", true, -1);
    CHECK(has_text(s, "loading"));
    s.clear();
    v.draw(s, "gpu-box", true, 1);
    CHECK(has_text(s, "no agent-coord jobs running"));
}

TEST(tui_btop_writes_stay_inside_boxes) {
    const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {100, 24},
                               {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8},  {60, 20}, {48, 6},
                               {24, 50},  {34, 40},  {16, 30},  {30, 12},  {120, 4},  {80, 3},  {20, 2},
                               {1, 1},    {2, 1},    {1, 40},   {300, 1},  {39, 6},   {40, 5}};
    for (bool mac : {false, true}) {
        FakeApp f(mac);
        for (int priv : {0, 1, 2}) {
            g_privacy = priv;
            for (StyleKind sty : {StyleKind::Btop, StyleKind::Classic}) {
                f.app.style = sty;
                for (const auto& sz : sizes) {
                    f.app.scr.resize(sz[0], sz[1]);
                    f.app.scr.clear();
                    f.app.scr.clipped = 0;
                    f.app.draw();
                    if (sty == StyleKind::Btop) CHECK_EQ(f.app.scr.clipped, size_t{0});
                    if (sty == StyleKind::Btop && sz[1] >= 6 && sz[0] >= 2) {  // 1 column: Zig shows the ticker
                        bool bare = sz[0] < kBareBelow && btop_plan(sz[0], sz[1], false, true).kind == BKind::Narrow;
                        CHECK_EQ(f.app.scr.at(0, 0).ch, bare ? 0x2500u : 0x256Du);
                    }
                }
            }
        }
        g_privacy = 0;
    }
}

TEST(tui_btop_boxes_do_not_move) {
    FakeApp f(false);
    f.app.scr.resize(160, 50);
    std::vector<bool> first(160 * 50);
    for (size_t fr = 0; fr < 12; fr++) {
        for (size_t i = 0; i < f.app.dir.vals.size(); i++)
            f.app.dir.vals[i] = (i + fr) % 5 == 0 ? kMissing : static_cast<int64_t>(5 + (i * 13 + fr * 29) % 95);
        f.app.scr.clear();
        f.app.scr.clipped = 0;
        f.app.draw();
        CHECK_EQ(f.app.scr.clipped, size_t{0});
        for (size_t i = 0; i < f.app.scr.back.size(); i++) {
            bool corner = f.app.scr.back[i].ch == 0x256D || f.app.scr.back[i].ch == 0x256F;
            if (fr == 0) first[i] = corner;
            else CHECK_EQ(first[i], corner);
        }
    }
}

TEST(tui_loading_never_claims_empty) {
    FakeApp f(false);
    f.app.scr.resize(120, 40);
    f.app.have_data = false;
    for (StyleKind sty : {StyleKind::Btop, StyleKind::Classic})
        for (bool jobs : {false, true}) {
            f.app.style = sty;
            f.app.show_jobs = jobs;
            f.app.connecting = true;
            f.app.jobs.have = false;
            f.app.connect_ns = mono_ns();
            f.app.scr.clear();
            f.app.scr.clipped = 0;
            f.app.draw();
            CHECK_EQ(f.app.scr.clipped, size_t{0});
            CHECK(has_text(f.app.scr, "connecting to local"));
            CHECK(!has_text(f.app.scr, "no agent-coord jobs running"));
            CHECK(!has_text(f.app.scr, "n/a"));
        }
}

TEST(tui_hostile_directory_values) {
    // extreme stored values and odd names: drawing must stay in bounds
    FakeApp f(true);
    f.app.info.set(
        "host=\xff\xfe\nos=macos\ncpu=\xe2\x96\ncores.e=1e300\ninterval=1e300\nboot=-1e300\n"
        "gpu.m0=\nif.eno1=tailscale\n");
    const int64_t extremes[] = {std::numeric_limits<int32_t>::max(), std::numeric_limits<int32_t>::min() + 1, 0, -1};
    for (int64_t ev : extremes) {
        for (auto& v : f.app.dir.vals) v = ev;
        for (size_t i = 0; i < 50; i++) f.app.tracks.push(Look::dir(f.app.dir));
        for (StyleKind sty : {StyleKind::Btop, StyleKind::Classic})
            for (const auto& sz : {std::pair<size_t, size_t>{120, 40}, {39, 20}, {80, 24}, {1, 1}}) {
                f.app.style = sty;
                f.app.scr.resize(sz.first, sz.second);
                f.app.scr.clear();
                f.app.draw();
            }
    }
    CHECK(true);
}

TEST(tui_fleet_writes_stay_inside) {
    std::vector<HostCfg> hosts = {
        {"local", "/nonexistent"}, {"gpu-box", "127.0.0.1:1"}, {"nas", "127.0.0.1:2"}, {"away", "127.0.0.1:3"}};
    Fleet fl(hosts);
    for (size_t i = 0; i < 3; i++) {
        FHost& h = fl.hosts[i];
        h.info.set(i == 1 ? "host=gpu-box2\ngpu.g0=RTX 3090\ncpu=Ryzen\n" : "host=h\ncpu=Apple M1 Pro\ngpu.m0=GPU\n");
        const char* names[] = {"cpu", "mem.total", "mem.used", "g0.u", "m0.u", "t.cpu", "batt", "ac", "n.en0.rx", "d.x.u"};
        h.dir.reset(std::size(names));
        for (size_t k = 0; k < std::size(names); k++) {
            h.dir.set(k, names[k], 1);
            h.dir.vals[k] = static_cast<int64_t>(10 + k * 7);
        }
        h.dir.index();
        h.have = true;
        h.state = FState::Live;
        for (size_t k = 0; k < 300; k++) Fleet::push_hist(h);
    }
    fl.hosts[2].dup = false;
    Screen s;
    const size_t sizes[][2] = {{200, 55}, {120, 40}, {80, 24}, {40, 60}, {60, 40}, {30, 20},
                               {20, 5},   {160, 12}, {100, 10}, {1, 1},  {4, 2},   {300, 3}};
    for (int priv : {0, 1, 2}) {
        g_privacy = priv;
        for (const auto& sz : sizes) {
            s.resize(sz[0], sz[1]);
            s.clear();
            s.clipped = 0;
            fl.draw(s, "");
            CHECK_EQ(s.clipped, size_t{0});
        }
    }
    g_privacy = 1;
    s.resize(120, 40);
    s.clear();
    fl.draw(s, "");
    CHECK(has_text(s, "host 2"));
    CHECK(!has_text(s, "gpu-box2"));
    g_privacy = 0;
}

// ---- Zig 627a5cd (main) behaviour

TEST(tui_ucut_codepoint_boundaries) {
    CHECK_EQ(ucut("abc", 2), std::string_view("ab"));
    CHECK_EQ(ucut("€€€", 2), std::string_view("€€"));
    CHECK_EQ(ucut("€", 9), std::string_view("€"));
    CHECK_EQ(ucut("a\xe2\x82", 3), std::string_view("a"));
    CHECK_EQ(ucut("\xff\xfe", 1), std::string_view("\xff"));
}

TEST(tui_text_invalid_utf8_is_fffd) {
    Screen s;
    s.resize(8, 1);
    s.clear();
    CHECK_EQ(s.text(0, 0, "a\xe2\x82", Style::plain(), 8), size_t{3});
    CHECK_EQ(s.text(3, 0, "\x80\xc3\xa9", Style::plain(), 8), size_t{2});
    CHECK_EQ(s.at(0, 0).ch, uint32_t{'a'});
    for (size_t i = 1; i < 4; i++) CHECK_EQ(s.at(i, 0).ch, 0xFFFDu);
    CHECK_EQ(s.at(4, 0).ch, 0xE9u);
    // overlong, surrogate and out-of-range forms are rejected byte by byte
    s.clear();
    CHECK_EQ(s.text(0, 0, "\xc0\x80", Style::plain(), 8), size_t{2});
    CHECK_EQ(s.text(0, 0, "\xed\xa0\x80", Style::plain(), 8), size_t{3});
    CHECK_EQ(s.text(0, 0, "\xf5\x80\x80\x80", Style::plain(), 8), size_t{4});
    CHECK_EQ(ulen("\xed\xa0\x80"), size_t{3});
    CHECK_EQ(ulen("h\xc3\xb6st"), size_t{4});
}

TEST(tui_jobs_title_by_columns) {
    Screen s;
    s.resize(100, 6);
    JobsView v;
    v.have = true;
    s.clear();
    v.draw(s, "h\xc3\xb6st", true, 1);
    CHECK_EQ(s.at(4, 0).ch, uint32_t{' '});
    CHECK_EQ(s.at(5, 0).ch, 0xB7u);
}

TEST(tui_hostile_gpu_key_skipped) {
    Info in;
    in.set("gpu.=x\ngpu.g0=RTX\n");
    auto g = gpus_of(in);
    CHECK_EQ(g.size(), size_t{1});
    CHECK_EQ(g[0].prefix, std::string("g0"));
}
