// TUI helpers: layout plans, formatting, braille cells, themes, sticky
// layout, privacy masking, and draw-inside-the-box checks (ports of the Zig
// tests in btop.zig, tui.zig, graph.zig, btheme.zig, term.zig, jobsview.zig,
// fleet.zig).
#include "util.hpp"
#if VITALS_WINDOWS
#include <fcntl.h>
#include <io.h>
#include <process.h>
#include <winsock2.h>
#include <ws2tcpip.h>
#include "win_ipc.hpp"
#else
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#endif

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

std::pair<SockFd, SockFd> pair_socks() {
#if VITALS_WINDOWS
    sock_init();
    SockFd lfd(::socket(AF_INET, SOCK_STREAM, 0));
    CHECK(lfd.valid());
    sockaddr_in sa{};
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    CHECK_EQ(::bind(lfd.get(), reinterpret_cast<sockaddr*>(&sa), sizeof sa), 0);
    CHECK_EQ(::listen(lfd.get(), 1), 0);
    int sl = sizeof sa;
    CHECK_EQ(::getsockname(lfd.get(), reinterpret_cast<sockaddr*>(&sa), &sl), 0);
    SockFd a(::socket(AF_INET, SOCK_STREAM, 0));
    CHECK(a.valid());
    CHECK_EQ(::connect(a.get(), reinterpret_cast<sockaddr*>(&sa), sizeof sa), 0);
    SockFd b(::accept(lfd.get(), nullptr, nullptr));
    CHECK(b.valid());
    return {std::move(a), std::move(b)};
#else
    int fds[2] = {-1, -1};
    CHECK_EQ(::socketpair(AF_UNIX, SOCK_STREAM, 0, fds), 0);
    return {SockFd(fds[0]), SockFd(fds[1])};
#endif
}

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

    // vpn: a tailnet interface beside eno1
    explicit FakeApp(bool mac, bool vpn = false) {
        app.hosts.push_back({"local", "/nonexistent"});
        std::vector<std::string> names = {
            "cpu",          "load1",        "load5",          "load15",         "cpu.mhz",     "t.cpu",
            "mem.total",    "mem.used",     "mem.avail",      "mem.cache",      "mem.free",    "mem.app",
            "mem.wired",    "mem.comp",     "swap.total",     "swap.used",      "g0.u",        "g0.mem",
            "g0.memt",      "g0.t",         "g0.pw",          "p.pkg",          "d.nvme0n1.u", "d.nvme0n1.r",
            "d.nvme0n1.w",  "d.sda.u",      "d.sda.r",        "d.sda.w",        "fs.root.used", "fs.root.size",
            "fs.models.used", "fs.models.size", "n.eno1.rx",  "n.eno1.tx",      "n.eno1.rxtot", "n.eno1.txtot"};
        if (vpn) {
            names.push_back("n.tailscale0.rx");
            names.push_back("n.tailscale0.tx");
        }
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
        if (vpn) app.info.set(std::string(app.info.text()) + "if.tailscale0=tailscale\n");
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
    Fd fd = open_fd(VITALS_WINDOWS ? "NUL" : "/dev/null", O_WRONLY);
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

TEST(tui_privacy_2_shows_the_tailnet_traffic_as_vpn) {
    FakeApp f(false, true);
    f.app.scr.resize(200, 55);
    for (StyleKind sty : {StyleKind::Btop, StyleKind::Classic}) {
        f.app.style = sty;
        for (int lvl : {0, 1, 2}) {
            g_privacy = lvl;
            f.app.scr.clear();
            f.app.draw();
            CHECK_EQ(has_text(f.app.scr, "tailscale"), lvl < 2);
            CHECK_EQ(has_text(f.app.scr, "vpn ▼"), lvl >= 2);
        }
    }
    g_privacy = 0;
}

TEST(tui_jobs_untracked_and_loading) {
    Screen s;
    s.resize(100, 6);
    JobsView v;
    v.have = true;
    s.clear();
    v.draw(s, "mac", true, 0);
    CHECK(has_text(s, "does not track agent-coord jobs (an older version)"));
    CHECK(!has_text(s, "no agent-coord jobs running"));
    v.off = true;
    s.clear();
    v.draw(s, "mac", true, 0);
    CHECK(has_text(s, "job tracking is off on this host"));
    v.off = false;
    s.clear();
    v.draw(s, "mac", true, -1);
    CHECK(has_text(s, "loading"));
    s.clear();
    v.draw(s, "gpu-box", true, 1);
    CHECK(has_text(s, "no agent-coord jobs running"));
    // no state.json: agent-coord is not installed (an answer without the key: found)
    v.on_jobs(R"({"live":[],"done":[],"agent_coord":false})");
    s.clear();
    v.draw(s, "gpu-box", true, 1);
    CHECK(has_text(s, "agent-coord not found on this host"));
    CHECK(!has_text(s, "no agent-coord jobs running"));
    v.on_jobs(R"({"live":[],"done":[]})");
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
            fl.draw(s, "", nullptr);
            CHECK_EQ(s.clipped, size_t{0});
        }
    }
    g_privacy = 1;
    s.resize(120, 40);
    s.clear();
    fl.draw(s, "", nullptr);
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

// ---- process and sensors boxes, mouse, touch and scrolling (Zig main:
// panels.zig, the zig-panels and zig-mouse merges)

namespace {

// The process and sensors boxes of a new daemon: its info keys and one
// answer of each (btop.zig fakePanels).
void fake_panels(App& app) {
    std::string info;
    for (const char* k : {"host", "os", "jobs", "cpu", "cores", "cores.e", "boot", "gpu.m0", "gpu.g0", "if.eno1",
                          "addr.eno1", "fs.root.dev", "fs.models.dev"})
        if (auto v = app.info.get(k)) info += std::format("{}={}\n", k, *v);
    info += "procs=cpu,mem,disk,energy\nsensors=1\n";
    app.info.set(info);
    std::string pb = "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n";
    for (size_t i = 0; i < 60; i++)
        pb += std::format("{}\tsecretuser\t{}.5\t{}\t{}\t{}\t-\t-\t{}.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n",
                          1000 + i, 99 - i, (60 - i) * 1048576, i * 4096, i * 512, i % 7);
    app.pv.on_procs(pb);
    app.pv.on_sensors(
        "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\n"
        "drives\tnvme0 Composite\tC\t41.85\t84.85\nboard\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\n"
        "voltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\nbattery\tCharge\t%\t80\t100\n"
        "battery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n");
}

std::string screen_row(const Screen& s, size_t y) {
    std::string line;
    for (size_t x = 0; x < s.w; x++) utf8_put(line, s.at(x, y).ch);
    return line;
}

bool click(App& app, size_t x, size_t y) {
    bool changed = app.on_keys(std::format("\x1b[<0;{};{}M", x + 1, y + 1));
    changed = app.on_keys(std::format("\x1b[<0;{};{}m", x + 1, y + 1)) || changed;
    app.draw();
    return changed;
}

std::optional<Hit> hit_of(const App& app, const Act& a) {
    for (const Hit& h : app.hits.items)
        if (h.act == a) return h;
    return std::nullopt;
}

}  // namespace

TEST(panels_args_tail) {
    CHECK_EQ(args_tail("bun", "/opt/bin/bun --x 1"), std::string_view("--x 1"));
    CHECK_EQ(args_tail("corespotlightd", "/System/Library/corespotlightd"), std::string_view(""));
    CHECK_EQ(args_tail("2.1.337", "claude --flag"), std::string_view("claude --flag"));
    CHECK_EQ(args_tail("MainThread", "/usr/bin/node a.js"), std::string_view("node a.js"));
    CHECK_EQ(args_tail("identityservice", "/System/x/identityservicesd -l"), std::string_view("-l"));
    CHECK_EQ(args_tail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"),
             std::string_view("--type=gpu"));
}

TEST(panels_sort_keys_only_offered) {
    Info info;
    info.set("host=x\nprocs=cpu,mem,disk,energy\n");
    PanelState st;
    CHECK(st.on_key('m', info));
    CHECK(st.key == procs::Key::Mem);
    CHECK(!st.on_key('n', info));  // no per-process network here
    CHECK(st.key == procs::Key::Mem);
    CHECK(!st.on_key('x', info));
    info.set("host=x\n");  // an older daemon
    CHECK(!st.on_key('c', info));
    CHECK(!supports_procs(info) && !supports_sensors(info));
}

TEST(panels_requests_only_to_daemons_that_offer_them) {
    auto [s0, s1] = pair_socks();
    RawSock s1_raw = s1.get();
    Conn cn{std::move(s0)};
    Conn peer{std::move(s1)};
    PanelState st;
    st.want_procs = true;
    st.want_sensors = true;
    Info info;
    info.set("host=x\nproto=1\n");
    st.maybe_request(cn, info, 1);
    PollFd pfd{s1_raw, POLLIN, 0};
#if VITALS_WINDOWS
    CHECK_EQ(::WSAPoll(&pfd, 1, 50), 0);
#else
    CHECK_EQ(::poll(&pfd, 1, 50), 0);
#endif
    info.set("host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n");
    st.on_key('m', info);
    st.maybe_request(cn, info, 1);
    std::vector<std::pair<char, std::string>> got;
    for (int i = 0; i < 10 && got.size() < 2; i++) {
        peer.fill(500);
        while (auto f = peer.poll()) got.emplace_back(f->type, std::string(f->payload));
    }
    CHECK_EQ(got.size(), size_t{2});
    if (got.size() == 2) {
        CHECK_EQ(got[0].first, 'p');
        CHECK_EQ(static_cast<int>(got[0].second[0]), static_cast<int>(procs::Key::Mem));
        CHECK(static_cast<uint8_t>(got[0].second[1]) + 256 * static_cast<uint8_t>(got[0].second[2]) >= 40);
        CHECK_EQ(got[1].first, 'n');
    }
    std::string b;
    {
        FrameBuilder f(b, 'P');
        b += "sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n";
    }
    {
        FrameBuilder f(b, 'N');
        b += "t=1\n\nfans\tFan 1\trpm\t1200\t5000\n";
    }
    CHECK(peer.send(b).has_value());
    size_t n = 0;
    for (int i = 0; i < 10 && n < 2; i++) {
        cn.fill(500);
        while (auto f = cn.poll()) {
            if (f->type == 'P') st.on_procs(f->payload), n++;
            if (f->type == 'N') st.on_sensors(f->payload), n++;
        }
    }
    CHECK_EQ(st.rows.size(), size_t{1});
    if (!st.rows.empty()) {
        CHECK_EQ(st.rows[0].name, std::string_view("init"));
        CHECK(st.rows[0].mem == OptD(4096));
        CHECK(!st.rows[0].rd);
    }
    CHECK_EQ(st.ents.size(), size_t{1});
    if (!st.ents.empty()) CHECK(st.ents[0].max == OptD(5000));
    // within the interval nothing is asked again
    st.maybe_request(cn, info, 2);
#if VITALS_WINDOWS
    CHECK_EQ(::WSAPoll(&pfd, 1, 50), 0);
#else
    CHECK_EQ(::poll(&pfd, 1, 50), 0);
#endif
}

TEST(panels_plan_tiles_with_boxes_both_ways) {
    const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {100, 24},
                               {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8},  {60, 20}, {48, 6}};
    BoxOpts opts[3];
    opts[0].has_power = true, opts[0].procs = true, opts[0].sensors = true;
    opts[1].procs = true;
    opts[2].has_power = true, opts[2].sensors = true;
    for (const auto& sz : sizes)
        for (BoxOpts o : opts)
            for (bool flip : {false, true}) {
                o.flip = flip;
                const BPlan p = btop_plan_with(sz[0], sz[1], o);
                std::vector<uint8_t> cover(200 * 60, 0);
                for (const Rect& r : {p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors}) {
                    if (r.h == 0 || r.w == 0) continue;
                    CHECK(r.w >= 4 && r.h >= 3);
                    CHECK(r.x + r.w <= sz[0] && r.y + r.h <= p.footer_y);
                    for (size_t y = r.y; y < r.y + r.h; y++)
                        for (size_t x = r.x; x < r.x + r.w; x++) cover[y * 200 + x]++;
                }
                for (size_t y = 0; y < p.footer_y; y++)
                    for (size_t x = 0; x < sz[0]; x++) CHECK_EQ(static_cast<int>(cover[y * 200 + x]), 1);
                const bool on = p.procs.h > 0 || p.sensors.h > 0;
                if (p.kind == BKind::Wide) CHECK_EQ(!flip, on);
                else if (p.kind == BKind::Medium) CHECK_EQ(flip, on);
                else if (flip) CHECK(!on);
            }
    BoxOpts all;
    all.has_power = all.procs = all.sensors = true;
    CHECK(btop_plan_with(60, 40, all).procs.h >= 6);
    const BPlan sp = btop_plan_with(200, 14, all);
    CHECK(sp.procs.h > 0 && sp.sensors.h > 0);
}

TEST(panels_btop_writes_stay_inside_every_page_position) {
    const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {100, 24},
                               {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8},  {60, 20}, {48, 6},
                               {24, 50},  {34, 40},  {16, 30},  {30, 12},  {120, 4},  {80, 3},  {20, 2}};
    for (bool mac : {false, true})
        for (int pmode : {0, 1, 2}) {
            FakeApp f(mac);
            App& app = f.app;
            if (pmode > 0) fake_panels(app);
            app.panels_flip = pmode == 2;
            for (const auto& sz : sizes) {
                app.scr.resize(sz[0], sz[1]);
                app.vscroll = 0;
                bool seen_procs = false, seen_sensors = false;
                while (true) {
                    app.scr.clear();
                    app.scr.clipped = 0;
                    app.draw();
                    CHECK_EQ(app.scr.clipped, size_t{0});
                    const bool bare = sz[0] < kBareBelow && sz[1] >= 6 && btop_plan(sz[0], sz[1], false, true).kind == BKind::Narrow;
                    if (sz[1] >= 6 && app.vscroll == 0) CHECK_EQ(app.scr.at(0, 0).ch, bare ? 0x2500u : 0x256Du);
                    if (sz[1] >= 6 && sz[0] >= kBareBelow) CHECK(app.scr.at(0, sz[1] - 1).ch != ' ');
                    seen_procs = seen_procs || has_text(app.scr, "sshd-session");
                    seen_sensors = seen_sensors || has_text(app.scr, "cpu");
                    if (app.vscroll >= app.vmax) break;
                    app.vscroll = std::min(app.vscroll + 3, app.vmax);
                }
                const BPlan p = btop_plan_with(sz[0], sz[1], app.box_opts(true));
                if (p.procs.h >= 4 && p.procs.w >= 30) CHECK(seen_procs);
                if (p.sensors.h >= 3 && p.sensors.w >= 24) CHECK(seen_sensors);
            }
        }
}

TEST(panels_process_box_keys_and_scrolling) {
    FakeApp f(false);
    App& app = f.app;
    fake_panels(app);
    app.scr.resize(200, 55);
    app.draw();
    CHECK(app.pv.want_procs && app.pv.want_sensors);
    CHECK(has_text(app.scr, "c cpu"));
    CHECK(has_text(app.scr, "e energy"));
    CHECK(!has_text(app.scr, "n net"));
    CHECK(has_text(app.scr, "W est"));
    CHECK(has_text(app.scr, "37 other users"));
    CHECK(has_text(app.scr, "↑↓ 1-"));
    CHECK(app.pv.on_key('m', app.info));
    CHECK(!app.pv.on_key('n', app.info));
    CHECK(app.pv.key == procs::Key::Mem);
    app.pv.scroll_by(5);
    CHECK_EQ(app.pv.scroll, size_t{5});
    app.pv.scroll_by(-100);
    CHECK_EQ(app.pv.scroll, size_t{0});
    app.pv.scroll_by(10000);
    CHECK(app.pv.scroll + app.pv.visible <= 412);
    app.scr.clear();
    app.scr.clipped = 0;
    app.draw();
    CHECK_EQ(app.scr.clipped, size_t{0});
}

TEST(panels_classic_does_not_ask) {
    FakeApp f(true);
    App& app = f.app;
    fake_panels(app);
    app.style = StyleKind::Classic;
    app.scr.resize(200, 55);
    app.pv.want_procs = app.pv.want_sensors = false;
    app.draw();
    CHECK(!app.pv.want_procs && !app.pv.want_sensors);
}

TEST(panels_privacy_hides_owners_commands_names) {
    FakeApp f(false);
    App& app = f.app;
    fake_panels(app);
    for (StyleKind sty : {StyleKind::Btop, StyleKind::Classic}) {
        app.style = sty;
        for (const auto& sz : {std::pair<size_t, size_t>{200, 55}, {120, 40}, {60, 40}, {160, 12}})
            for (int lvl : {0, 1, 2}) {
                g_privacy = lvl;
                app.scr.resize(sz.first, sz.second);
                app.draw();
                if (lvl == 0 && sty == StyleKind::Btop && sz.first == 200) {
                    CHECK(has_text(app.scr, "secretus"));
                    CHECK(has_text(app.scr, "--token"));
                }
                if (lvl >= 1) {
                    CHECK(!has_text(app.scr, "secretus"));
                    CHECK(!has_text(app.scr, "--token"));
                }
                if (lvl >= 2) CHECK(!has_text(app.scr, "sshd"));
            }
    }
    g_privacy = 0;
}

TEST(hints_clickable_and_pinned) {
    Screen s;
    s.resize(30, 1);
    s.clear();
    Hits hits;
    const std::array<Hint, 4> segs = {{{"q quits"}, {"b classic", Act::k('b')}, {"p privacy", Act::k('p')},
                                       {"▼ 5 more", Act::n(Nav::PageDown)}}};
    hint_line(s, 0, 30, segs, 3, &hits);
    const std::string line = screen_row(s, 0);
    CHECK(line.ends_with("▼ 5 more"));
    CHECK(line.starts_with("q quits · b classic   ▼"));
    CHECK(!hits.has(Act::k('p')));
    CHECK(hits.at(10, 0) == Act::k('b'));
    CHECK(hits.at(29, 0) == Act::n(Nav::PageDown));
    CHECK(!hits.at(0, 0));
    Hits h2;
    h2.dy = 10;
    h2.clip_h = 5;
    CHECK(h2.add(0, 8, 10, 4, Act::procs()));
    CHECK(!h2.add(0, 20, 10, 4, Act::k('c')));
    CHECK_EQ(h2.items.size(), size_t{1});
    CHECK(h2.at(3, 1) == Act::procs());
    CHECK(!h2.at(3, 2));
}

TEST(keys_escape_sequences_parsed_whole) {
    CHECK_EQ(parse_key("\x1bOQ").key.byte, uint8_t{'Q'});
    CHECK(parse_key("\x1bOQ").key.kind == Key::Kind::Ss3);
    CHECK_EQ(parse_key("\x1bOQq").len, size_t{3});
    const ParsedKey sr = parse_key("\x1b[1;2Cx");
    CHECK_EQ(sr.len, size_t{6});
    CHECK_EQ(sr.key.params, std::string_view("1;2"));
    CHECK_EQ(sr.key.byte, uint8_t{'C'});
    CHECK_EQ(parse_key("\x1b[15~").len, size_t{5});
    CHECK(parse_key("\x1b[1;").key.kind == Key::Kind::Incomplete);
    CHECK(parse_key("\x1bO").key.kind == Key::Kind::Incomplete);
    CHECK_EQ(parse_key("\x1bq").len, size_t{2});
    CHECK_EQ(parse_key("\x1b\x1b[C").len, size_t{1});
    CHECK_EQ(parse_key("q").key.byte, uint8_t{'q'});
}

TEST(keys_function_and_modified_keys_do_nothing) {
    FakeApp f(false);
    App& app = f.app;
    app.hosts.push_back({"two", "/nonexistent-2"});
    app.hosts.push_back({"five", "/nonexistent-5"});
    const int priv0 = g_privacy;
    for (std::string_view seq : {"\x1bOP", "\x1bOQ", "\x1bOS", "\x1b[1;2C", "\x1b[1;5C", "\x1b[15~", "\x1b[2~", "\x1b[1;2D"}) {
        app.on_keys(seq);
        CHECK_EQ(g_privacy, priv0);
        CHECK(!tui_test::quit_requested());
        CHECK_EQ(app.host_i, size_t{0});
        CHECK(app.mode == kLive);
        CHECK(!app.net_sync);
    }
    app.on_keys("\x1b[1;");
    app.on_keys("2Q");
    CHECK(!tui_test::quit_requested());
    CHECK_EQ(g_privacy, priv0);
    app.on_keys("\x1b[D");
    CHECK(app.mode == kH1);
    app.mode = kLive;
    app.on_keys("\x1bOD");
    CHECK(app.mode == kH1);
    app.on_keys("q");
    CHECK(tui_test::quit_requested());
    tui_test::reset_quit();
}

TEST(keys_reconnect_status_until_data) {
    FakeApp f(false);
    App& app = f.app;
#if VITALS_WINDOWS
    sock_init();
    const std::string path = std::format(R"(\\.\pipe\vitals-cpp-test-stall-{})", ::_getpid());
    WinPipeServer srv;
    auto lfd = srv.start(path);
    CHECK(lfd.has_value());
    app.hosts[0].addr = path;
#else
    const std::string path = std::format("/tmp/vitals-cpp-test-stall-{}.sock", ::getpid());
    ::unlink(path.c_str());
    Fd lfd(::socket(AF_UNIX, SOCK_STREAM, 0));
    sockaddr_un sa{};
    sa.sun_family = AF_UNIX;
    std::memcpy(sa.sun_path, path.data(), path.size());
    CHECK_EQ(::bind(lfd.get(), reinterpret_cast<sockaddr*>(&sa), sizeof sa), 0);
    CHECK_EQ(::listen(lfd.get(), 4), 0);
    app.hosts[0].addr = path;
#endif
    app.loaded = 0;
    app.have_data = true;
    tui_test::conn_lost(app, "went silent");
    tui_test::connect_host(app);
    CHECK(app.conn.has_value());
    CHECK(app.status_msg.find("waiting for data") != std::string::npos);
    std::string lb(10, '\0');
    wr_le64(lb.data(), 1800000000);
    tui_test::on_live(app, lb);
    CHECK(app.status_msg.empty());
    app.set_status("x");
    app.loaded = 1;
    tui_test::connect_host(app);
    CHECK(app.status_msg.empty());
    app.conn.reset();
#if !VITALS_WINDOWS
    ::unlink(path.c_str());
#endif
}

TEST(keys_scroll_back_stops_at_retention) {
    FakeApp f(false);
    App& app = f.app;
    app.mode = kMo1;
    for (int i = 0; i < 1000; i++) tui_test::scroll(app, 1);
    CHECK_EQ(app.offset, f.cfg.tiers.m15.retention);
    tui_test::scroll(app, -1);
    CHECK(app.offset < f.cfg.tiers.m15.retention);
    for (int i = 0; i < 1000; i++) tui_test::scroll(app, -1);
    CHECK_EQ(app.offset, int64_t{0});
}

TEST(mouse_reports_sgr_legacy_split) {
    const ParsedKey p = parse_key("\x1b[<0;12;5Mq");
    CHECK_EQ(p.len, size_t{10});
    CHECK(p.key.mouse == (Mouse{Mouse::Ev::Press, 0, 11, 4}));
    CHECK(parse_key("\x1b[<0;12;5m").key.mouse == (Mouse{Mouse::Ev::Release, 0, 11, 4}));
    CHECK(parse_key("\x1b[<64;1;1M").key.mouse.ev == Mouse::Ev::WheelUp);
    CHECK(parse_key("\x1b[<65;1;1M").key.mouse.ev == Mouse::Ev::WheelDown);
    CHECK(parse_key("\x1b[<69;1;1M").key.mouse.ev == Mouse::Ev::WheelDown);
    CHECK(parse_key("\x1b[<32;3;8M").key.mouse == (Mouse{Mouse::Ev::Drag, 0, 2, 7}));
    CHECK(parse_key("\x1b[<2;3;8m").key.mouse.ev == Mouse::Ev::Release);
    CHECK(parse_key("\x1b[<0;300;250M").key.mouse == (Mouse{Mouse::Ev::Press, 0, 299, 249}));
    for (std::string_view b : {"\x1b[<0;1M", "\x1b[<0;1;2;3M", "\x1b[<;1;1M", "\x1b[<99999999999;1;1M"}) {
        const ParsedKey r = parse_key(b);
        CHECK(r.key.kind == Key::Kind::Ignored);
        CHECK_EQ(r.len, b.size());
    }
    CHECK(parse_key("\x1b[<0;12").key.kind == Key::Kind::Incomplete);
    const std::string leg = std::string("\x1b[M") + char(32) + char(32 + 10) + char(32 + 5) + "z";
    const ParsedKey x = parse_key(leg);
    CHECK_EQ(x.len, size_t{6});
    CHECK(x.key.mouse == (Mouse{Mouse::Ev::Press, 0, 9, 4}));
    CHECK(parse_key(std::string("\x1b[M") + char(35) + char(33) + char(33)).key.mouse.ev == Mouse::Ev::Release);
    CHECK(parse_key(std::string("\x1b[M") + char(97) + char(33) + char(33)).key.mouse.ev == Mouse::Ev::WheelDown);
    CHECK(parse_key(std::string("\x1b[M") + char(32)).key.kind == Key::Kind::Incomplete);
    CHECK(parse_key("\x1b[M").key.kind == Key::Kind::Incomplete);
}

TEST(mouse_reports_never_act_as_keys) {
    FakeApp f(false);
    App& app = f.app;
    app.hosts.push_back({"two", "/nonexistent-2"});
    const int priv0 = g_privacy;
    app.scr.resize(120, 40);
    app.draw();
    const std::string_view rep = "\x1b[<65;21;13M";
    for (size_t cut = 1; cut < rep.size(); cut++) {
        app.on_keys(rep.substr(0, cut));
        app.on_keys(rep.substr(cut));
        CHECK(app.key_pend.empty());
    }
    const std::string leg = "\x1b[Mq2p";
    for (size_t cut = 1; cut < leg.size(); cut++) {
        app.on_keys(std::string_view(leg).substr(0, cut));
        app.on_keys(std::string_view(leg).substr(cut));
    }
    std::string burst;
    while (burst.size() + rep.size() <= kReadMax) burst += rep;
    burst.resize(kReadMax, 'x');
    burst.back() = '\x1b';
    app.on_keys(burst);
    CHECK_EQ(app.key_pend.size(), size_t{1});
    app.on_keys(rep.substr(1));
    CHECK(app.key_pend.empty());
    CHECK(!tui_test::quit_requested());
    CHECK_EQ(g_privacy, priv0);
    CHECK_EQ(app.host_i, size_t{0});
    app.on_keys("\x1b");
    CHECK_EQ(app.key_pend.size(), size_t{1});
    app.key_pend_ns -= std::min(app.key_pend_ns, 2 * kEscJoinNs);
    app.on_keys("p");
    CHECK_EQ(g_privacy, (priv0 + 1) % 3);
    g_privacy = priv0;
}

TEST(mouse_clicks_sort_tags_footer_keys_only) {
    FakeApp f(true);
    App& app = f.app;
    fake_panels(app);
    const int priv0 = g_privacy;
    app.scr.resize(200, 55);
    app.draw();
    auto m = hit_of(app, Act::k('m'));
    CHECK(m.has_value());
    if (!m) return;
    CHECK(m->y < app.scr.h - 1);
    CHECK(click(app, m->x + 1, m->y));
    CHECK(app.pv.key == procs::Key::Mem);
    auto ph = hit_of(app, Act::k('p'));
    CHECK(ph.has_value());
    if (!ph) return;
    CHECK_EQ(ph->y, app.scr.h - 1);
    CHECK(click(app, ph->x, ph->y));
    CHECK_EQ(g_privacy, (priv0 + 1) % 3);
    auto bh = hit_of(app, Act::k('b'));
    CHECK(bh.has_value());
    if (!bh) return;
    app.on_keys("\x1b[<0;1;1M");
    app.on_keys(std::format("\x1b[<0;{};{}M\x1b[<32;{};{}M\x1b[<0;{};{}m", bh->x + 1, bh->y + 1, bh->x + 1, bh->y,
                            bh->x + 1, bh->y + 1));
    CHECK(app.style == StyleKind::Btop);
    app.on_keys(std::format("\x1b[<0;{};{}M\x1b[<0;{};{}m", bh->x + 1, bh->y + 1, ph->x + 1, ph->y + 1));
    CHECK(app.style == StyleKind::Btop);
    CHECK(click(app, bh->x, bh->y));
    CHECK(app.style == StyleKind::Classic);
    CHECK(!click(app, 0, app.scr.h - 1));
    CHECK(!tui_test::quit_requested());
    CHECK(!click(app, app.scr.w / 2, app.scr.h / 2));
    auto bh2 = hit_of(app, Act::k('b'));
    CHECK(bh2.has_value());
    if (bh2) app.on_keys(std::format("\x1b[<2;{};{}M\x1b[<2;{};{}m", bh2->x + 1, bh2->y + 1, bh2->x + 1, bh2->y + 1));
    CHECK(app.style == StyleKind::Classic);
    g_privacy = priv0;
}

TEST(mouse_fleet_click_wheel_keys) {
    FakeApp f(false);
    App& app = f.app;
    for (size_t i = 1; i < 30; i++) app.hosts.push_back({std::format("h{}", i), "/nonexistent-h"});
    app.fleet = std::make_unique<Fleet>(app.hosts);
    Fleet& fl = *app.fleet;
    app.show_fleet = true;
    app.scr.resize(80, 24);
    app.draw();
    CHECK(fl.grid.scrolls());
    CHECK_EQ(fl.scroll, size_t{0});
    app.on_keys("\x1b[<65;10;10M");
    CHECK_EQ(fl.scroll, size_t{1});
    app.on_keys("\x1b[B");
    CHECK_EQ(fl.scroll, size_t{2});
    app.on_keys("\x1b[6~");
    CHECK_EQ(fl.scroll, 2 + fl.grid.vis - 1);
    app.on_keys("\x1b[F");
    CHECK_EQ(fl.scroll, fl.grid.max_first());
    CHECK(!app.on_keys("\x1b[<65;10;10M"));
    app.on_keys("\x1b[H");
    CHECK_EQ(fl.scroll, size_t{0});
    const size_t rh = fl.grid.row_h(0);
    app.on_keys(std::format("\x1b[<0;5;{}M\x1b[<32;5;{}M\x1b[<0;5;{}m", rh + 2, 2, 2));
    CHECK_EQ(fl.scroll, size_t{1});
    CHECK(app.show_fleet);
    app.draw();
    auto more = hit_of(app, Act::n(Nav::PageDown));
    CHECK(more.has_value());
    if (!more) return;
    CHECK(click(app, more->x, more->y));
    CHECK_EQ(fl.scroll, 1 + fl.grid.vis - 1);
    app.on_keys("\x1b[F");
    app.draw();
    const size_t last = app.hosts.size() - 1;
    auto card = hit_of(app, Act::h(last));
    CHECK(card.has_value());
    if (!card) return;
    CHECK(click(app, card->x + 2, card->y + 1));
    CHECK(!app.show_fleet);
    CHECK_EQ(app.host_i, last);
    app.conn.reset();
}

TEST(mouse_narrow_page_scrolls) {
    FakeApp f(true);
    App& app = f.app;
    fake_panels(app);
    for (const auto& sz : {std::pair<size_t, size_t>{40, 80}, {50, 100}, {200, 55}, {120, 40}, {100, 30}}) {
        app.scr.resize(sz.first, sz.second);
        app.draw();
        CHECK_EQ(app.vmax, size_t{0});
        CHECK(!app.on_keys("\x1b[H"));
        CHECK(!app.on_keys("\x1b[1;2B"));
    }
    app.scr.resize(60, 40);
    app.vscroll = 0;
    app.draw();
    CHECK(app.vmax > 0);
    CHECK_EQ(app.vpage, size_t{39});
    std::string foot = screen_row(app.scr, 39);
    CHECK(foot.find("▼") != std::string::npos && foot.find("▲") == std::string::npos);
    CHECK(app.on_keys("\x1b[<65;5;3M"));
    CHECK_EQ(app.vscroll, size_t{3});
    CHECK(app.on_keys("\x1b[<64;5;3M"));
    CHECK_EQ(app.vscroll, size_t{0});
    CHECK(!app.on_keys("\x1b[<64;5;3M"));
    app.on_keys("\x1b[F");
    CHECK_EQ(app.vscroll, app.vmax);
    app.draw();
    foot = screen_row(app.scr, 39);
    CHECK(foot.find("▲") != std::string::npos && foot.find("▼") == std::string::npos);
    app.on_keys("\x1b[H");
    CHECK_EQ(app.vscroll, size_t{0});
    app.on_keys("\x1b[1;2B");
    CHECK_EQ(app.vscroll, size_t{1});
    app.on_keys("\x1b[6;2~");
    CHECK_EQ(app.vscroll, std::min<size_t>(1 + 38, app.vmax));
    app.on_keys("\x1b[H");
    app.draw();
    CHECK(!app.procs_on_screen);
    app.on_keys("\x1b[B");
    CHECK_EQ(app.vscroll, size_t{1});
    CHECK_EQ(app.pv.scroll, size_t{0});
    app.on_keys("\x1b[F");
    app.draw();
    CHECK(app.procs_on_screen);
    auto pr = hit_of(app, Act::procs());
    CHECK(pr.has_value());
    if (!pr) return;
    CHECK(app.on_keys(std::format("\x1b[<65;{};{}M", pr->x + 3, pr->y + 2)));
    CHECK_EQ(app.pv.scroll, size_t{3});
    CHECK_EQ(app.vscroll, app.vmax);
    app.on_keys("\x1b[B");
    CHECK_EQ(app.pv.scroll, size_t{4});
    app.on_keys("\x1b[A\x1b[A\x1b[A\x1b[A");
    CHECK_EQ(app.pv.scroll, size_t{0});
    CHECK_EQ(app.vscroll, app.vmax);
    app.on_keys("\x1b[A");
    CHECK_EQ(app.vscroll, app.vmax - 1);
    app.on_keys("\x1b[H");
    app.draw();
    CHECK(!hit_of(app, Act::k('m')));
}

TEST(term_mouse_only_on_a_tty_and_always_off) {
    int fds[2];
#if VITALS_WINDOWS
    CHECK_EQ(::_pipe(fds, 4096, _O_BINARY), 0);
#else
    CHECK_EQ(::pipe(fds), 0);
#endif
    Fd r(fds[0]), w(fds[1]);
    auto rd = [&] {
        char buf[256];
#if VITALS_WINDOWS
        const int n = ::_read(r.get(), buf, sizeof buf);
#else
        const ssize_t n = ::read(r.get(), buf, sizeof buf);
#endif
        return std::string(buf, n > 0 ? static_cast<size_t>(n) : 0);
    };
    const std::string on = std::string(kScreenOn) + std::string(kMouseOn);
    const std::string off = std::string(kMouseOff) + std::string(kScreenOff);
    {
        RawTerm tm(-1, w.get(), true);
        tm.enter_tty(true);
        CHECK_EQ(rd(), on);
        tm.leave();
        const std::string got = rd();
        CHECK_EQ(got, off);
        CHECK(got.find("\x1b[?1000l") != std::string::npos);
        CHECK(got.find("\x1b[?1002l") != std::string::npos);
        CHECK(got.find("\x1b[?1006l") != std::string::npos);
        tm.leave();  // a second leave writes nothing
        tm.enter_tty(true);
        CHECK_EQ(rd(), on);
        tm.leave();
        CHECK_EQ(rd(), off);
        tm.enter_tty(false);
        tm.leave();
        CHECK_EQ(rd(), std::string(kScreenOn) + std::string(kScreenOff));
    }
    {
        RawTerm tm(-1, w.get(), false);
        tm.enter_tty(true);
        CHECK(!tm.mouse_active());
        tm.leave();
        CHECK_EQ(rd(), std::string(kScreenOn) + std::string(kScreenOff));
    }
}

// ---- fleet: scrolling, lookups, every address, top process

namespace {

void fake_fleet_host(Fleet& f, size_t i, char kind) {
    FHost& h = f.hosts[i];
    h.info.set(kind == 'g' ? "host=gpu-box\ncpu=Ryzen 5 5600X\ngpu.g0=RTX 3090\nif.eno1=ether\n"
               : kind == 'n' ? "host=mac\ncpu=Apple M1 Pro\ngpu.m0=Apple M1 Pro GPU\nif.en0=wifi\n"
                             : "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n");
    const char* names[] = {"cpu", "mem.total", "mem.used", "g0.u", "m0.u", "t.cpu", "load1", "n.eno1.rx", "n.eno1.tx"};
    h.dir.reset(std::size(names));
    for (size_t k = 0; k < std::size(names); k++) {
        h.dir.set(k, names[k], 1);
        h.dir.vals[k] = static_cast<int64_t>(10 + k * 7);
    }
    h.dir.index();
    h.have = true;
    h.live_seen = true;
    h.state = FState::Live;
    h.last_frame_ns = mono_ns();
    for (size_t k = 0; k < 300; k++) Fleet::push_hist(h);
}

}  // namespace

TEST(fleet_reconnected_host_not_live_before_data) {
    std::vector<HostCfg> hosts = {{"gpu-box", "127.0.0.1:1"}};
    Fleet f(hosts);
    fake_fleet_host(f, 0, 'g');
    FHost& h = f.hosts[0];
    Screen s;
    s.resize(80, 10);
    s.clear();
    f.draw(s, "", nullptr);
    CHECK(has_text(s, "live"));
    auto [s0, s1] = pair_socks();
    SockFd peer(std::move(s1));
    f.lost(h);
    f.established(h, std::move(s0));
    s.clear();
    f.draw(s, "", nullptr);
    CHECK(has_text(s, "reconnected · waiting…"));
    std::string live(10, '\0');
    wr_le64(live.data(), 1);
    Fleet::on_live(h, live);
    s.clear();
    f.draw(s, "", nullptr);
    CHECK(has_text(s, "live"));
    CHECK(!has_text(s, "reconnected"));
}

TEST(fleet_tries_every_address) {
#if VITALS_WINDOWS
    sock_init();
#endif
    SockFd lfd(::socket(AF_INET, SOCK_STREAM, 0));
    sockaddr_in sa{};
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(0x7f000001);
    CHECK_EQ(::bind(lfd.get(), reinterpret_cast<sockaddr*>(&sa), sizeof sa), 0);
    CHECK_EQ(::listen(lfd.get(), 4), 0);
    socklen_t sl = sizeof sa;
    ::getsockname(lfd.get(), reinterpret_cast<sockaddr*>(&sa), &sl);
    sockaddr_in6 sa6{};
    sa6.sin6_family = AF_INET6;
    sa6.sin6_port = sa.sin_port;
    sa6.sin6_addr.s6_addr[15] = 1;
    std::vector<HostCfg> hosts = {{"x", "localhost:1"}};
    Fleet f(hosts);
    f.is_open = true;
    FHost& h = f.hosts[0];
    h.n_addrs = 2;
    std::memcpy(&h.addrs[0], &sa6, sizeof sa6);
    h.lens[0] = sizeof sa6;
    h.fams[0] = AF_INET6;
    std::memcpy(&h.addrs[1], &sa, sizeof sa);
    h.lens[1] = sizeof sa;
    h.fams[1] = AF_INET;
    h.addr_i = 0;
    h.state = FState::Connecting;
    f.connect_next(h);
    const uint64_t until = mono_ns() + 3000000000ull;
    std::array<PollFd, Fleet::kMaxHosts> pfds{};
    while (!h.conn && h.state != FState::Down && mono_ns() < until) {
        const size_t n = f.fds(pfds);
        if (n == 0) break;
#if VITALS_WINDOWS
        ::WSAPoll(pfds.data(), static_cast<ULONG>(n), 100);
#else
        ::poll(pfds.data(), static_cast<nfds_t>(n), 100);
#endif
        f.handle(std::span(pfds).first(n));
    }
    CHECK(h.conn.has_value());
    CHECK(h.state == FState::Live);
    CHECK_EQ(h.addr_i, size_t{1});
}

TEST(fleet_lookups_off_the_ui_thread) {
    std::vector<HostCfg> hosts = {{"a", "127.0.0.1:1"}, {"b", "127.0.0.1:2"}};
    Fleet f(hosts);
    f.open();
    const uint64_t until = mono_ns() + 5000000000ull;
    std::array<PollFd, Fleet::kMaxHosts> pfds{};
    while ((f.hosts[0].state != FState::Down || f.hosts[1].state != FState::Down) && mono_ns() < until) {
        const size_t n = f.fds(pfds);
#if VITALS_WINDOWS
        if (n > 0) ::WSAPoll(pfds.data(), static_cast<ULONG>(n), 20);
        else sleep_ms(20);
#else
        ::poll(pfds.data(), static_cast<nfds_t>(n), 20);
#endif
        f.handle(std::span(pfds).first(n));
        f.tick();
    }
    CHECK(f.hosts[0].state == FState::Down);
    CHECK(!f.hosts[0].res);
    f.hosts[1].reconnect_at_ns = 1;
    f.tick();
    f.close();
    CHECK(!f.hosts[1].res);
}

TEST(fleet_scroll_math) {
    const size_t sizes[][2] = {{40, 80}, {80, 24}, {120, 40}, {200, 60}, {50, 100}, {60, 40}, {100, 10}, {30, 5}};
    for (size_t n : {size_t{1}, size_t{16}, size_t{40}, size_t{100}})
        for (const auto& sz : sizes) {
            const Grid g0 = grid_for(sz[0], sz[1], n, 0);
            CHECK(g0.vis >= 1 && g0.vis <= g0.rows);
            CHECK(g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n);
            size_t sum = 0;
            for (size_t r = 0; r < g0.vis; r++) sum += g0.row_h(r);
            CHECK_EQ(g0.avail, sum);
            if (g0.scrolls()) {
                if (g0.avail >= kCardMin) CHECK(g0.row_h(g0.vis - 1) >= kCardMin);
                CHECK(g0.footer);
                CHECK_EQ(g0.above(), size_t{0});
                CHECK(g0.below(n) > 0);
                const Grid ge = grid_for(sz[0], sz[1], n, size_t{1} << 20);
                CHECK_EQ(ge.rows - ge.vis, ge.first);
                CHECK_EQ(ge.below(n), size_t{0});
                CHECK(ge.above() > 0);
                for (size_t sc = 0; sc <= ge.first; sc++) {
                    const Grid g = grid_for(sz[0], sz[1], n, sc);
                    const size_t shown = std::min(n, (g.first + g.vis) * g.cols) - g.first * g.cols;
                    CHECK_EQ(n, g.above() + shown + g.below(n));
                }
            } else {
                CHECK_EQ(g0.below(n), size_t{0});
                if (g0.avail >= kCardMin * g0.rows) CHECK(g0.row_h(g0.vis - 1) >= kCardMin);
            }
        }
    CHECK(!grid_for(80, 24, 1, 0).scrolls());
    CHECK(!grid_for(200, 60, 16, 0).scrolls());
    const Grid g = grid_for(80, 24, 100, 0);
    CHECK_EQ(g.cols, size_t{1});
    CHECK_EQ(g.vis, size_t{4});
    CHECK_EQ(grid_for(80, 24, 100, 99).first, size_t{96});
    CHECK_EQ(grid_for(200, 60, 100, 0).cols, size_t{2});
}

TEST(fleet_scrolls_past_16_counts_only_when_more) {
    std::vector<HostCfg> all;
    for (size_t i = 0; i < 100; i++) all.push_back({std::format("h{}", i), "/nonexistent"});
    for (size_t n : {size_t{1}, size_t{16}, size_t{40}, size_t{100}}) {
        Fleet f(std::span<const HostCfg>(all).first(n));
        CHECK_EQ(f.extra, size_t{0});
        for (size_t i = 0; i < n; i++) fake_fleet_host(f, i, i % 3 == 0 ? 'g' : i % 3 == 1 ? 'n' : 'x');
        Screen s;
        for (const auto& sz : {std::pair<size_t, size_t>{40, 80}, {80, 24}, {120, 40}, {200, 60}}) {
            s.resize(sz.first, sz.second);
            for (size_t sc = 0;; sc++) {
                f.scroll = sc;
                s.clear();
                s.clipped = 0;
                Hits hits;
                f.draw(s, "", &hits);
                CHECK_EQ(s.clipped, size_t{0});
                const Grid g = f.grid;
                const std::string foot = screen_row(s, s.h - 1);
                CHECK_EQ(g.above() > 0, foot.find("▲") != std::string::npos);
                CHECK_EQ(g.below(n) > 0, foot.find("▼") != std::string::npos);
                CHECK(foot.find("not shown") == std::string::npos);
                CHECK(hits.at(1, 1) == Act::h(g.first * g.cols));
                if (g.below(n) > 0) CHECK(hits.has(Act::n(Nav::PageDown)));
                if (g.above() > 0) CHECK(hits.has(Act::n(Nav::PageUp)));
                CHECK_EQ(foot.find("f host view") != std::string::npos, hits.has(Act::k('f')));
                if ((sc >= g.first && sc > 0) || !g.scrolls()) break;
            }
            if (n == 100) CHECK(f.grid.scrolls());
        }
    }
}

TEST(fleet_footer_counts_hosts_past_the_cap) {
    std::vector<HostCfg> hosts(Fleet::kMaxHosts + 4, HostCfg{"h", "/nonexistent"});
    Fleet f(hosts);
    CHECK_EQ(f.extra, size_t{4});
    Screen s;
    s.resize(200, 60);
    s.clear();
    f.draw(s, "", nullptr);
    CHECK(screen_row(s, s.h - 1).find("+4 not shown") != std::string::npos);
}

// ---- zig-fixes2: long text cut with "…", process requests, header, fleet

TEST(tui_cut_text_keeps_what_fits_and_ends_a_cut_with_an_ellipsis) {
    // Zig sys "fmtCut keeps what fits and ends a cut text with an ellipsis"
    CHECK_EQ(fmt_cut(10, "{} {}", "abc", 12), std::string("abc 12"));
    CHECK_EQ(cut_text("0123456789", 10), std::string("0123456789"));  // exactly full
    CHECK_EQ(cut_text("0123456789a", 10), std::string("0123456…"));
    // never inside a character: "é" (2 bytes) would straddle byte 7
    CHECK_EQ(cut_text("abcdefééé", 10), std::string("abcdef…"));
    CHECK_EQ(cut_text("€€€€", 10), std::string("€€…"));
    CHECK_EQ(cut_text("abc", 2), std::string("a"));
}

TEST(tui_long_status_is_cut_with_an_ellipsis_not_dropped) {
    // regression (Z6/RC2): a status of 128+ bytes was emptied, so "cannot
    // connect to …" never showed for a long address
    FakeApp f(false);
    App& app = f.app;
    const std::string addr = "/private/var/folders/xy/" + std::string(120, 'd') + "/T/vitals-parity/host-unknown/vitals.sock";
    app.set_status(std::format("cannot connect to {} ({}); retrying in {}s (r now)", "nope", addr, 1));
    CHECK(app.status_msg.starts_with("cannot connect to nope (/private"));
    CHECK(app.status_msg.ends_with("retrying in 1s (r now)"));
    std::string long_;
    for (size_t i = 0; i < 300; i++) long_ += "€";
    app.set_status(std::format("cannot connect to {}", long_));
    const std::string& m2 = app.status_msg;
    CHECK(m2.size() <= kStatusMax && m2.size() > kStatusMax - 6);
    CHECK(m2.ends_with("€…"));
}

TEST(panels_leaving_btop_stops_process_and_sensor_requests) {
    // regression: want_procs was reset only when the btop view drew, so after
    // `b` (classic) or `j` (jobs) the TUI kept asking every interval
    FakeApp f(false);
    App& app = f.app;
    fake_panels(app);
    app.scr.resize(200, 55);
    app.draw();
    CHECK(app.pv.want_procs && app.pv.want_sensors);
    app.style = StyleKind::Classic;
    app.draw();
    CHECK(!app.pv.want_procs && !app.pv.want_sensors);
    // the sort keys do nothing in the classic view
    const procs::Key before = app.pv.key;
    app.on_keys("m");
    CHECK(app.pv.key == before);
    app.style = StyleKind::Btop;
    app.draw();
    CHECK(app.pv.want_procs);
    app.show_jobs = true;
    app.draw();
    CHECK(!app.pv.want_procs && !app.pv.want_sensors);
    app.show_jobs = false;
    // `o` hides the boxes
    app.panels_flip = true;
    app.draw();
    CHECK(!app.pv.want_procs && !app.pv.want_sensors);
    app.panels_flip = false;
    app.draw();
    CHECK(app.pv.want_procs);
    // too small to draw anything
    app.scr.resize(10, 1);
    app.draw();
    CHECK(!app.pv.want_procs && !app.pv.want_sensors);
}

TEST(panels_header_below_35_columns_lines_up_with_rows) {
    // regression: without the pid column the header drew its titles from
    // x = 0 and then wrote "Program" over them
    FakeApp f(false);
    App& app = f.app;
    fake_panels(app);
    for (size_t w : {22, 28, 30, 34, 36, 40, 60}) {
        app.scr.resize(w, 12);
        app.scr.clear();
        btop_proc_box(app, Rect{0, 0, w, 12});
        const std::string head = screen_row(app.scr, 1), row = screen_row(app.scr, 2);
        // fake_panels' first row: cpu 99.5, name sshd-session
        const size_t hc = head.find("Cpu%"), rc = row.find("99.5");
        CHECK(hc != std::string::npos && rc != std::string::npos);
        CHECK_EQ(ulen(std::string_view(head).substr(0, hc)), ulen(std::string_view(row).substr(0, rc)));
        const size_t hp = head.find("Program"), rp = row.find("sshd-session");
        CHECK(hp != std::string::npos && rp != std::string::npos);
        CHECK_EQ(ulen(std::string_view(head).substr(0, hp)), ulen(std::string_view(row).substr(0, rp)));
    }
}

namespace {

// Connect h to a socket pair and hand it frames (Zig feedHost).
struct Feed {
    SockFd peer;
    void open(Fleet& f, FHost& h) {
        auto [s0, s1] = pair_socks();
        peer = std::move(s1);
        f.established(h, std::move(s0));
    }
    void send(Fleet& f, FHost& h, char type, std::string_view p) {
        std::string b(4, '\0');
        wr_le32(b.data(), static_cast<uint32_t>(p.size() + 1));
        b += type;
        b += p;
        CHECK_EQ(sock_write(peer.get(), b.data(), b.size()), static_cast<ssize_t>(b.size()));
        if (!h.conn) return;
        CHECK(h.conn->fill(1000) == Fill::Data);
        f.drain(h);
    }
};

}  // namespace

TEST(fleet_top_process_name_cut_to_32_bytes_on_a_character_boundary) {
    // regression (Zig RC1): 32 characters could be more than 32 bytes
    std::vector<HostCfg> hosts = {{"local", "/x"}};
    Fleet f(hosts);
    FHost& h = f.hosts[0];
    Feed fd;
    fd.open(f, h);
    auto rep = [](std::string_view s, size_t n) {
        std::string o;
        for (size_t i = 0; i < n; i++) o += s;
        return o;
    };
    const std::pair<std::string, std::string> cases[] = {
        {rep("Ä", 20), rep("Ä", 16)},      // 2-byte: 32 bytes exactly
        {rep("€", 20), rep("€", 10)},      // 3-byte: 30, not 33
        {rep("\U0001f600", 9), rep("\U0001f600", 8)},  // 4-byte: 32
        {rep("a", 40), rep("a", 32)},
        {rep("x", 31) + "Ä", rep("x", 31)},  // a character straddling byte 32
        {"short Ä", "short Ä"},
    };
    for (const auto& [name, want] : cases) {
        fd.send(f, h, 'P', std::format("sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t{}\t\n", name));
        CHECK_EQ(h.top_name, want);
    }
}

TEST(fleet_duplicate_hosts_do_not_depend_on_which_info_frame_arrives_first) {
    // regression (Zig RC3): the later entry's info arriving first left both shown
    std::vector<HostCfg> hosts = {{"local", "/x"}, {"mac", "/y"}, {"other", "/z"}};
    const std::array<std::array<size_t, 3>, 4> orders = {{{0, 1, 2}, {1, 0, 2}, {2, 1, 0}, {1, 2, 0}}};
    const char* names[] = {"host=mac\n", "host=mac\n", "host=gpu-box\n"};
    for (const auto& order : orders) {
        Fleet f(hosts);
        std::array<Feed, 3> feeds;
        for (size_t i = 0; i < 3; i++) feeds[i].open(f, f.hosts[i]);
        for (size_t i : order) feeds[i].send(f, f.hosts[i], 'I', names[i]);
        CHECK(!f.hosts[0].dup && f.hosts[1].dup && !f.hosts[2].dup);
        CHECK(!f.hosts[1].conn.has_value());
    }
}
