// btop theme and btop.conf reader (btheme.zig).
#include "btheme.hpp"

#include "util.hpp"

#include <fcntl.h>
#if !VITALS_WINDOWS
#include <unistd.h>
#endif

#include <array>
#include <cstdlib>

namespace vitals {

namespace {
constexpr Grad g3(uint32_t a, uint32_t b, uint32_t c) { return {ink_hex(a), ink_hex(b), ink_hex(c)}; }
}  // namespace

const Theme kDefaultTheme = {
    .main_bg = ink_hex(0x000000),
    .main_fg = ink_hex(0xcccccc),
    .title = ink_hex(0xeeeeee),
    .hi_fg = ink_hex(0xb54040),
    .inactive_fg = ink_hex(0x404040),
    .graph_text = ink_hex(0x606060),
    .meter_bg = ink_hex(0x404040),
    .div_line = ink_hex(0x303030),
    .cpu_box = ink_hex(0x556d59),
    .mem_box = ink_hex(0x6c6c4b),
    .net_box = ink_hex(0x5c588d),
    .proc_box = ink_hex(0x805252),
    .temp = g3(0x4897d4, 0x5474e8, 0xff40b6),
    .cpu = g3(0x77ca9b, 0xcbc06c, 0xdc4c4c),
    .free = g3(0x384f21, 0xb5e685, 0xdcff85),
    .cached = g3(0x163350, 0x74e6fc, 0x26c5ff),
    .available = g3(0x4e3f0e, 0xffd77a, 0xffb814),
    .used = g3(0x592b26, 0xd9626d, 0xff4769),
    .download = g3(0x291f75, 0x4f43a3, 0xb0a9de),
    .upload = g3(0x620665, 0x7d4180, 0xdcafde),
    .process = g3(0x80d0a3, 0xdcd179, 0xd45454),
};

namespace btheme {

Theme cur = kDefaultTheme;
BOpts opts;
std::string source = "Default";

namespace {

std::optional<uint32_t> parse_hex(std::string_view s) {
    if (s.empty()) return std::nullopt;
    uint32_t v = 0;
    for (char ch : s) {
        int c = static_cast<unsigned char>(ch), d = 0;
        if (c >= '0' && c <= '9') d = c - '0';
        else if (c >= 'a' && c <= 'f') d = c - 'a' + 10;
        else if (c >= 'A' && c <= 'F') d = c - 'A' + 10;
        else return std::nullopt;
        v = v * 16 + static_cast<uint32_t>(d);
    }
    return v;
}

uint8_t avg8(uint8_t a, uint8_t b) { return static_cast<uint8_t>((unsigned{a} + b + 1) / 2); }

bool ieq(std::string_view a, std::string_view b) {
    if (a.size() != b.size()) return false;
    for (size_t i = 0; i < a.size(); i++) {
        auto lc = [](char c) { return c >= 'A' && c <= 'Z' ? static_cast<char>(c + 32) : c; };
        if (lc(a[i]) != lc(b[i])) return false;
    }
    return true;
}

// Up to 64 KiB of a file; nullopt when it cannot be opened.
std::optional<std::string> read_small_file(const std::string& path) {
    Fd fd = open_fd(path, O_RDONLY);
    if (!fd) return std::nullopt;
    std::string buf(64 * 1024, '\0');
    size_t n = 0;
    while (n < buf.size()) {
        ssize_t r = ::read(fd.get(), buf.data() + n, buf.size() - n);
        if (r <= 0) break;
        n += static_cast<size_t>(r);
    }
    buf.resize(n);
    return buf;
}

}  // namespace

std::optional<Ink> parse_color(std::string_view v) {
    std::string_view t = trim(v, " \t");
    if (t.size() == 7 && t[0] == '#') {
        auto x = parse_hex(t.substr(1));
        if (!x) return std::nullopt;
        return ink_rgb(static_cast<uint8_t>(*x >> 16), static_cast<uint8_t>(*x >> 8), static_cast<uint8_t>(*x));
    }
    if (t.size() == 3 && t[0] == '#') {
        auto x = parse_hex(t.substr(1));
        if (!x) return std::nullopt;
        auto g = static_cast<uint8_t>(*x);
        return ink_rgb(g, g, g);
    }
    Fields it(t);
    std::array<uint8_t, 3> c{};
    for (auto& p : c) {
        auto tok = it.next();
        if (!tok) return std::nullopt;
        auto n = parse_u64(*tok);
        if (!n || *n > 255) return std::nullopt;
        p = static_cast<uint8_t>(*n);
    }
    if (it.next()) return std::nullopt;
    return ink_rgb(c[0], c[1], c[2]);
}

void parse_theme(Theme& t, std::string_view text) {
    static constexpr std::array<std::string_view, 9> grads = {"temp",      "cpu",  "free",     "cached", "available",
                                                              "used",      "download", "upload", "process"};
    Grad* gp[] = {&t.temp, &t.cpu, &t.free, &t.cached, &t.available, &t.used, &t.download, &t.upload, &t.process};
    static constexpr std::array<std::string_view, 12> cols = {"main_bg",    "main_fg",  "title",    "hi_fg",
                                                              "inactive_fg", "graph_text", "meter_bg", "div_line",
                                                              "cpu_box",    "mem_box",  "net_box",  "proc_box"};
    Ink* cp[] = {&t.main_bg,    &t.main_fg,  &t.title,   &t.hi_fg,   &t.inactive_fg, &t.graph_text,
                 &t.meter_bg,   &t.div_line, &t.cpu_box, &t.mem_box, &t.net_box,     &t.proc_box};
    std::array<std::array<std::optional<Ink>, 3>, 9> stops{};
    std::array<bool, 9> seen{};
    Split lines(text, '\n');
    while (auto raw = lines.next()) {
        std::string_view line = trim(*raw, " \t\r");
        if (!line.starts_with("theme[")) continue;
        size_t close = line.find(']');
        if (close == std::string_view::npos) continue;
        std::string_view key = line.substr(6, close - 6);
        size_t eq = line.find('=', close);
        if (eq == std::string_view::npos) continue;
        std::string_view val = trim(line.substr(eq + 1), " \t\"'");
        auto col = parse_color(val);
        for (size_t f = 0; f < cols.size(); f++)
            if (key == cols[f] && col) *cp[f] = *col;
        for (size_t gi = 0; gi < grads.size(); gi++) {
            std::string_view g = grads[gi];
            if (!key.starts_with(g) || key.size() <= g.size() || key[g.size()] != '_') continue;
            std::string_view part = key.substr(g.size() + 1);
            int k = part == "start" ? 0 : part == "mid" ? 1 : part == "end" ? 2 : -1;
            if (k < 0) continue;
            stops[gi][static_cast<size_t>(k)] = col;
            seen[gi] = true;
        }
    }
    for (size_t gi = 0; gi < grads.size(); gi++) {
        if (!seen[gi] || !stops[gi][0]) continue;
        Ink s0 = *stops[gi][0];
        Ink e = stops[gi][2].value_or(s0);
        Ink m = stops[gi][1].value_or(
            ink_rgb(avg8(ink_r(s0), ink_r(e)), avg8(ink_g(s0), ink_g(e)), avg8(ink_b(s0), ink_b(e))));
        *gp[gi] = Grad{s0, m, e};
    }
}

std::optional<std::string> parse_conf(BOpts& o, std::string_view text) {
    std::optional<std::string> theme;
    Split lines(text, '\n');
    while (auto raw = lines.next()) {
        std::string_view line = trim(*raw, " \t\r");
        if (line.empty() || line[0] == '#') continue;
        size_t eq = line.find('=');
        if (eq == std::string_view::npos) continue;
        std::string_view key = trim(line.substr(0, eq), " \t");
        std::string_view val = trim(line.substr(eq + 1), " \t\"");
        bool yes = val == "true" || val == "True";
        if (key == "color_theme") theme = std::string(val);
        else if (key == "theme_background") o.background = yes;
        else if (key == "rounded_corners") o.rounded = yes;
        else if (key == "cpu_single_graph") o.single_graph = yes;
        else if (key == "cpu_invert_lower") o.invert_lower = yes;
        else if (key == "show_coretemp") o.coretemp = yes;
        else if (key == "show_cpu_freq") o.cpu_freq = yes;
        else if (key == "show_battery") o.battery = yes;
        else if (key == "show_battery_watts") o.battery_watts = yes;
        else if (key == "net_sync") o.net_sync = yes;
        else if (key == "swap_disk") o.swap_disk = yes;
        else if (key == "show_io_stat") o.io_stat = yes;
        else if (key == "show_uptime") o.uptime = yes;
        else if (key == "update_ms") {
            auto v = parse_u64(val);
            if (v && *v <= UINT32_MAX) o.update_ms = static_cast<uint32_t>(*v);
        }
    }
    return theme;
}

void load(std::string_view override_name) {
    cur = kDefaultTheme;
    opts = BOpts{};
    source = "Default";
    std::string dir;
    const char* x = std::getenv("XDG_CONFIG_HOME");
    const char* home = std::getenv("HOME");
    if (x != nullptr && *x != 0) dir = std::string(x) + "/btop";
    else if (home != nullptr) dir = std::string(home) + "/.config/btop";
    if (dir.size() > 512) dir.clear();  // Zig: bufPrint into [512]u8 fails
    std::string name = "Default";
    if (!dir.empty()) {
        if (auto text = read_small_file(dir + "/btop.conf"))
            if (auto t = parse_conf(opts, *text)) name = t->substr(0, std::min<size_t>(t->size(), 512));
    }
    if (!override_name.empty()) name = std::string(override_name);
    if (name.empty() || ieq(name, "Default") || ieq(name, "TTY")) return;
    std::optional<std::string> text;
    if (name.find('/') != std::string::npos) {
        text = read_small_file(name);
        if (!text) return;
        source = name;
    } else {
        for (std::string_view d : {std::string_view(dir), std::string_view("/usr/share/btop"),
                                   std::string_view("/usr/local/share/btop"), std::string_view("/opt/homebrew/share/btop")}) {
            if (d.empty()) continue;
            std::string p = std::string(d) + "/themes/" + name + ".theme";
            if (p.size() > 600) continue;
            text = read_small_file(p);
            if (text) {
                source = p;
                break;
            }
        }
        if (!text) return;
    }
    parse_theme(cur, *text);
}

}  // namespace btheme
}  // namespace vitals
