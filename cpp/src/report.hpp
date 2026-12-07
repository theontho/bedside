// vitals summary | jobs | export, and the data source they share: the daemon
// (local socket, or --host name/address), else the local chunk files (the
// open hour is then missing). Port of report.zig.
#pragma once

#include <optional>
#include <string>
#include <vector>

#include "config.hpp"
#include "energy.hpp"
#include "proto.hpp"

namespace vitals {

class Source {
public:
    // Connects (or falls back to local files without --host). Failures are
    // already reported on stderr.
    static Result<Source> open(Config& cfg, const std::optional<std::string>& host);

    [[nodiscard]] std::optional<std::string_view> get(std::string_view key) const;
    [[nodiscard]] std::optional<double> num(std::string_view key) const;
    [[nodiscard]] EnergyParams params() const;
    // Bucketed query; errors carry Zig's error name (already reported when
    // the daemon sent an 'E' frame).
    Result<RFrame> query(std::span<const std::string_view> names, int64_t start, int64_t end, uint32_t step);
    // {"live":[...],"done":[...]} of jobs ended at or after since.
    Result<std::string> jobs_json(int64_t since);

    [[nodiscard]] bool remote() const { return conn_.open(); }

    Config* cfg = nullptr;
    std::string info;                // key=value lines
    std::vector<std::string> names;  // series names
    uint32_t interval = 1;
    std::string label;

private:
    Conn conn_;
};

// Value of a series at bucket i of a frame (for energy_wall).
LookFn frame_look(const RFrame& f, size_t i);

uint32_t pick_step(uint32_t interval, int64_t span, size_t cap);

int cmd_summary(Config& cfg, const std::optional<std::string>& host, const std::optional<std::string>& since, bool json);
int cmd_jobs(Config& cfg, const std::optional<std::string>& host, const std::optional<std::string>& since,
             const std::optional<std::string>& by, bool json);
int cmd_export(Config& cfg, const std::optional<std::string>& host, const std::optional<std::string>& since,
               const std::optional<std::string>& until, const std::optional<std::string>& step,
               const std::optional<std::string>& metrics, bool wall);

}  // namespace vitals
