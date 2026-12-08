// ~/.config/vitals-cpp/config.toml: the same small TOML subset as vitals (Zig).
#pragma once

#include <string>
#include <vector>

#include "store.hpp"
#include "util.hpp"

namespace vitals {

struct HostCfg {
    std::string name, addr;
};

struct PlugCfg {
    std::string kind, url;
    uint32_t channel = 0, interval = 10;
};

struct Config {
    std::string data_dir, socket;
    uint32_t interval = kMacos ? 2 : 1;
    uint32_t fsync_seconds = 5;
    std::optional<double> price_per_kwh;
    std::string currency = "$";
    double baseline_watts = 30, psu_efficiency = 0.9;
    Tiers tiers = tiers_default();
    int64_t jobs_retention = 180LL * 86400;
    std::vector<std::string> listen;
    std::vector<HostCfg> hosts;
    PlugCfg plug;
    std::string agent_coord_dir, cgroup_root;
    bool jobs = true;
    // TUI: mouse reporting (clicks, wheel, swipes); off keeps the terminal's
    // own text selection without holding Shift
    bool mouse = true;
    // [api] proc_args: who gets process command lines: "local" (the Unix
    // socket only; TCP clients get names), "all" or "none"
    std::string proc_args = "local";
    std::string style = "btop", mem_graphs = "merged", btop_theme;
    int64_t cache_ttl = 900;

    // Load from path, or the default location (a missing default file means
    // defaults), then fill derived paths. Errors are already formatted.
    static Result<Config> load(const std::string* path);
    Result<> apply(std::string_view text);
    void finish();  // fill derived paths (data_dir, socket, ...)
};

std::string default_socket(const std::string& data_dir);

}  // namespace vitals
