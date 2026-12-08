// Terminal UI: btop-style (default) and classic views, fleet and jobs views.
#pragma once

#include <optional>
#include <string>

#include "config.hpp"

namespace vitals {

struct TuiOpts {
    std::optional<std::string> dump;   // "WxH": render one frame to stdout and exit
    bool dump_ansi = false;            // keep colors in the dump
    int zoom = 0;                      // dump: zoom level (0 live .. 4 1mo)
    bool jobs = false;                 // dump/start in the jobs view
    std::optional<std::string> style;  // "btop" | "classic" override
    bool fleet = false;                // start in the fleet view
    int privacy = 0;                   // 0, 1 (hide host names/IPs), 2 (also CPU/GPU, disk, NIC names)
    std::optional<std::string> keys;   // dump: keys (and mouse reports) applied before the screenshot
    size_t scroll = 0;                 // dump: card rows (fleet) or page rows (host view) scrolled
    bool no_mouse = false;             // no mouse reporting (config: mouse = false)
};

int tui_main(Config& cfg, const std::optional<std::string>& host, const TuiOpts& opts);

}  // namespace vitals
