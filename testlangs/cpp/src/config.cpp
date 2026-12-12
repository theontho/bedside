// ~/.config/vitals-cpp/config.toml (port of config.zig).
#include "config.hpp"

#include <cmath>
#if VITALS_WINDOWS
#include "win_ipc.hpp"
#else
#include <unistd.h>
#endif

namespace vitals {

namespace {

std::string expand(std::string_view p) {
    if (p.starts_with("~/")) return home_path(p.substr(2));
    return std::string(p);
}

std::string_view unquote(std::string_view v) {
    if (v.size() >= 2 && (v[0] == '"' || v[0] == '\'') && v.back() == v[0]) return v.substr(1, v.size() - 2);
    return v;
}

std::string_view strip_comment(std::string_view line) {
    char in_str = 0;
    for (size_t i = 0; i < line.size(); i++) {
        const char ch = line[i];
        if (in_str) {
            if (ch == in_str) in_str = 0;
        } else if (ch == '"' || ch == '\'') {
            in_str = ch;
        } else if (ch == '#') {
            return line.substr(0, i);
        }
    }
    return line;
}

std::vector<std::string> parse_array(std::string_view v) {
    std::vector<std::string> out;
    Split it(trim(v, " []"), ',');
    while (auto item = it.next()) {
        auto t = unquote(trim(*item, " "));
        if (!t.empty()) out.emplace_back(t);
    }
    return out;
}

// A config number as u32 in [lo, hi]: NaN is lo, and huge values saturate
// instead of panicking the float-to-int cast (Zig toU32).
uint32_t to_u32(double v, uint32_t lo, uint32_t hi) {
    if (!(v >= static_cast<double>(lo))) return lo;
    if (v >= static_cast<double>(hi)) return hi;
    return static_cast<uint32_t>(v);
}

// A bare number in the retention section means days; an overflowing one is
// BadConfig, and the result is clamped so `now - retention` cannot overflow.
std::optional<int64_t> duration(std::string_view v) {
    std::optional<int64_t> d;
    if (auto n = parse_i64(v)) {
        int64_t r = 0;
        if (__builtin_mul_overflow(*n, int64_t{86400}, &r)) return std::nullopt;
        d = r;
    } else {
        d = parse_duration(v);
    }
    if (!d) return std::nullopt;
    return clamp_i64(*d, 0, int64_t{1} << 62);
}

}  // namespace

std::string default_socket(const std::string& data_dir) {
#if VITALS_WINDOWS
    return win_pipe_name(data_dir + "/sock");
#else
    if (const char* x = std::getenv("XDG_RUNTIME_DIR")) return std::format("{}/vitals-cpp.sock", x);
    return data_dir + "/sock";
#endif
}

Result<> Config::apply(std::string_view text) {
    std::string_view section;
    std::vector<HostCfg> new_hosts;
    Split it(text, '\n');
    size_t lineno = 0;
    auto bad = [] { return fail("BadConfig"); };
    while (auto raw = it.next()) {
        lineno++;
        const std::string_view line = trim(strip_comment(*raw), " \t\r");
        if (line.empty()) continue;
        if (line[0] == '[') {
            section = trim(line, " []");
            continue;
        }
        const size_t eq = line.find('=');
        if (eq == std::string_view::npos) {
            eprint("vitals: config line {}: expected key = value\n", lineno);
            return bad();
        }
        const std::string_view key = unquote(trim(line.substr(0, eq), " \t"));
        const std::string_view val_raw = trim(line.substr(eq + 1), " \t");
        const std::string_view val = unquote(val_raw);
        auto num = [&]() { return parse_f64(val); };
        if (section.empty() || section == "power") {
            if (key == "data_dir" || key == "dir") {
                data_dir = expand(val);
            } else if (key == "interval") {
                auto d = num();
                if (!d) return bad();
                interval = to_u32(*d, 1, 3600);
            } else if (key == "fsync_seconds") {
                auto d = num();
                if (!d) return bad();
                fsync_seconds = to_u32(*d, 1, UINT32_MAX);
            } else if (key == "price_per_kwh") {
                auto d = num();
                if (!d) return bad();
                price_per_kwh = *d;
            } else if (key == "currency") {
                currency = val;
            } else if (key == "baseline_watts") {
                auto d = num();
                if (!d) return bad();
                baseline_watts = *d;
            } else if (key == "psu_efficiency") {
                auto d = num();
                if (!d) return bad();
                psu_efficiency = *d;
            } else if (key == "agent_coord_dir") {
                agent_coord_dir = expand(val);
            } else if (key == "cgroup_root") {
                cgroup_root = val;
            } else if (key == "jobs") {
                jobs = val != "false";
            } else if (key == "style") {
                style = val;
            } else if (key == "mouse") {
                mouse = val != "false";
            } else if (key == "mem_graphs") {
                mem_graphs = val;
            } else if (key == "btop_theme") {
                btop_theme = expand(val);
            }
        } else if (section == "retention") {
            auto d = duration(val);
            if (!d) return bad();
            if (key == "raw") tiers.raw.retention = *d;
            else if (key == "1m") tiers.m1.retention = *d;
            else if (key == "15m") tiers.m15.retention = *d;
            else if (key == "jobs") jobs_retention = *d;
        } else if (section == "cache") {
            if (key == "ttl") {
                auto d = parse_duration(val);
                if (!d) return bad();
                cache_ttl = *d;
            }
        } else if (section == "api") {
            if (key == "socket") socket = expand(val);
            else if (key == "listen") listen = parse_array(val_raw);
            else if (key == "proc_args") proc_args = val;
        } else if (section == "hosts") {
            new_hosts.push_back({std::string(key), std::string(val)});
        } else if (section == "plug" || section == "power.plug") {
            if (key == "type") {
                plug.kind = val;
            } else if (key == "url") {
                plug.url = val;
            } else if (key == "channel") {
                auto d = num();
                if (!d) return bad();
                plug.channel = to_u32(*d, 0, UINT32_MAX);
            } else if (key == "interval") {
                auto d = num();
                if (!d) return bad();
                plug.interval = to_u32(*d, 1, UINT32_MAX);
            }
        }
    }
    if (!new_hosts.empty()) hosts = std::move(new_hosts);
    return {};
}

void Config::finish() {
    if (data_dir.empty()) {
        if (const char* x = std::getenv("XDG_STATE_HOME")) data_dir = std::format("{}/vitals-cpp", x);
        else data_dir = home_path(".local/state/vitals-cpp");
    }
    if (socket.empty()) socket = default_socket(data_dir);
    if (agent_coord_dir.empty()) agent_coord_dir = home_path(".local/state/agent-coord");
    if (cgroup_root.empty()) {
#if !VITALS_WINDOWS
        const unsigned uid = ::getuid();
        cgroup_root = std::format("/sys/fs/cgroup/user.slice/user-{}.slice/user@{}.service", uid, uid);
#endif
    }
    tiers.raw.interval = interval;
}

Result<Config> Config::load(const std::string* path) {
    Config c;
    std::string p;
    if (path) p = *path;
    else if (const char* x = std::getenv("XDG_CONFIG_HOME")) p = std::format("{}/vitals-cpp/config.toml", x);
    else p = home_path(".config/vitals-cpp/config.toml");
    auto text = read_file(p, size_t{1} << 20);
    if (!text) {
        const int code = text.error().code;
        if (code == ENOENT && !path) {
            c.finish();
            return c;
        }
        // Zig reports the name of its sys.Error (testlangs/zig/src/sys.zig readFileAlloc)
        if (code == ENOENT) return fail("NotFound", code);
        if (code == EACCES || code == EPERM) return fail("Access", code);
        return fail("Sys", code);
    }
    if (auto rc = c.apply(*text); !rc) return std::unexpected(rc.error());
    c.finish();
    return c;
}

}  // namespace vitals
