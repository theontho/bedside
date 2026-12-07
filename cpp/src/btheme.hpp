// Colours and options for the btop-style view, read from the user's btop
// setup (btheme.zig): btop.conf names a theme (color_theme), and theme files
// hold theme[key]="#rrggbb" lines. "Default" is btop's built-in palette.
#pragma once

#include <optional>
#include <string>
#include <string_view>

#include "graph.hpp"

namespace vitals {

struct Theme {
    Ink main_bg, main_fg, title, hi_fg, inactive_fg, graph_text, meter_bg, div_line;
    Ink cpu_box, mem_box, net_box, proc_box;
    Grad temp, cpu, free, cached, available, used, download, upload, process;
};

// btop.conf options this view follows.
struct BOpts {
    bool background = true, rounded = true, single_graph = false, invert_lower = true, coretemp = true,
         cpu_freq = true, battery = true, battery_watts = true, net_sync = true, swap_disk = true, io_stat = true,
         uptime = true;
    uint32_t update_ms = 2000;
};

extern const Theme kDefaultTheme;

namespace btheme {
extern Theme cur;
extern BOpts opts;
extern std::string source;  // where the theme came from ("Default" or a path)

// "#rrggbb", "#gg" (grey) or "r g b"; nullopt for anything else.
std::optional<Ink> parse_color(std::string_view v);
void parse_theme(Theme& t, std::string_view text);
// Fills o; returns color_theme when the file names one.
std::optional<std::string> parse_conf(BOpts& o, std::string_view text);
// Load btop.conf and its theme; override (config btop_theme) wins when set.
void load(std::string_view override_name);
}  // namespace btheme

}  // namespace vitals
