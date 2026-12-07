// RAPL package/core power (port of the Rapl part of collect_linux.zig): the
// powercap energy counters read directly when readable, otherwise through
// the setcap helper vitals-rapl (protocol in rapl_helper.zig and
// docs/PROTOCOL.md: a first line "<pkg_uj>", then "z\n" -> "<pkg> <core>
// <pkg_max> <core_max>", or one number from a legacy helper).
#pragma once

#include <array>
#include <optional>
#include <string>
#include <string_view>

#include "util.hpp"

namespace vitals {

class Rapl {
public:
    enum class Mode { None, Direct, Helper };

    Rapl() = default;
    ~Rapl();
    Rapl(const Rapl&) = delete;
    Rapl& operator=(const Rapl&) = delete;

    // Probe the powercap zone, else spawn the helper (next to this
    // executable, then /usr/local/bin/vitals-rapl).
    void init();
    // Watts for (pkg, core) since the previous call; nothing on the first.
    std::array<std::optional<double>, 2> watts(uint64_t now_ns);

    [[nodiscard]] Mode mode() const { return mode_; }
    [[nodiscard]] bool legacy() const { return legacy_; }
    // Why RAPL is unavailable ("" when it works).
    [[nodiscard]] std::string_view problem() const { return problem_; }

    // Test hook: talk to a helper at path.
    bool try_helper(const std::string& path);

private:
    std::array<std::optional<uint64_t>, 2> read();
    std::optional<std::string> read_line();
    std::optional<std::string> request();
    void stop_helper();
    void spawn_helper();

    Mode mode_ = Mode::None;
    std::array<Fd, 2> fds_;
    std::array<uint64_t, 2> max_{0, 0};
    pid_t pid_ = -1;
    Fd to_, from_;
    std::string pending_;  // bytes read past the last line
    bool legacy_ = false;
    std::array<std::optional<uint64_t>, 2> prev_;
    uint64_t prev_ns_ = 0;
    std::string_view problem_;
};

// The RAPL counter delta, handling one wrap at max (0 when the wrap is not
// explainable, e.g. the previous value above the stated maximum).
uint64_t rapl_delta(uint64_t prev, uint64_t cur, uint64_t max);

}  // namespace vitals
