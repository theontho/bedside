// Command-line helpers (main.zig splitArgs, tui.zig parseDumpSize).
#include "cli.hpp"

#include <array>
#include <cstdint>

namespace vitals {

std::optional<std::vector<std::string_view>> split_args(std::span<const std::string_view> l, std::string_view& bad) {
    // "--listen", "--out", "--seed" and "--from" are vitals-cpp's own
    // (a second daemon's port, the fuzzers)
    static constexpr std::array<std::string_view, 23> kWithValue = {
        "--by",      "--config", "--data",     "--dump",   "--dump-ansi", "--host",  "--interval", "--keys",
        "--metrics", "--since",  "--sleep-ms", "--socket", "--step",      "--style", "--privacy",  "--scroll",
        "--until",   "--zoom",   "-n",         "--listen", "--out",       "--seed",  "--from"};
    static constexpr std::array<std::string_view, 6> kFlags = {"--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse"};
    std::vector<std::string_view> pos;
    for (size_t i = 0; i < l.size(); i++) {
        const std::string_view x = l[i];
        if (x.size() < 2 || x[0] != '-') {
            if (pos.size() < 8) pos.push_back(x);
            continue;
        }
        const std::string_view name = x.substr(0, x.find('='));
        bool known = false;
        for (auto o : kWithValue)
            if (o == name) {
                known = true;
                if (name.size() == x.size()) i++;  // skip its value
            }
        for (auto o : kFlags) known = known || o == x;
        if (!known) {
            bad = x;
            return std::nullopt;
        }
    }
    return pos;
}

std::expected<uint64_t, std::string_view> parse_dump_usize(std::string_view s) {
    bool neg = false;
    if (!s.empty() && (s[0] == '+' || s[0] == '-')) {
        neg = s[0] == '-';
        s.remove_prefix(1);
    }
    if (s.empty() || s.front() == '_' || s.back() == '_') return std::unexpected("InvalidCharacter");
    uint64_t x = 0;
    for (char c : s) {
        if (c == '_') continue;
        if (c < '0' || c > '9') return std::unexpected("InvalidCharacter");
        auto dg = static_cast<uint64_t>(c - '0');
        if (neg) {
            if (dg != 0 || x != 0) return std::unexpected("Overflow");
            continue;
        }
        if (x > (UINT64_MAX - dg) / 10) return std::unexpected("Overflow");
        x = x * 10 + dg;
    }
    return x;
}

std::optional<std::pair<size_t, size_t>> parse_dump_size(std::string_view spec) {
    const size_t x = spec.find('x');
    if (x == std::string_view::npos) return std::nullopt;
    auto w = parse_dump_usize(spec.substr(0, x));
    auto h = parse_dump_usize(spec.substr(x + 1));
    if (!w || !h || *w > 900 || *h > 1000) return std::nullopt;
    return std::pair<size_t, size_t>{*w, *h};
}

}  // namespace vitals
