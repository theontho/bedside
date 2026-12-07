// Optional smart plug (Shelly Gen2+/Gen1, Tasmota): wall power as p.wall,
// polled by a background thread (port of plug.zig).
#pragma once

#include <atomic>
#include <memory>
#include <thread>

#include "config.hpp"
#include "series.hpp"

namespace vitals {

enum class PlugKind : int { Shelly, Shelly1, Tasmota };

class Plug {
    struct Key {};  // only make() can construct

public:
    explicit Plug(Key) {}
    // nullptr (reported) on an unusable URL.
    static std::unique_ptr<Plug> make(const PlugCfg& cfg, Registry& reg);
    ~Plug();
    Plug(const Plug&) = delete;
    Plug& operator=(const Plug&) = delete;
    // Starts the poller on first use; writes p.wall when a fresh reading exists.
    void sample(Sample& s);

private:
    void run();
    std::string host_;  // host:port
    size_t hostname_len_ = 0;
    std::atomic<int> kind_{0};
    uint32_t channel_ = 0, interval_s_ = 10, id_ = 0;
    std::atomic<uint64_t> watts_bits_{0}, stamp_ns_{0};
    std::atomic<bool> stop_{false};
    std::thread thread_;
};

// Power in watts from the plug's JSON; nullopt when absent or implausible.
std::optional<double> plug_parse_power(PlugKind kind, std::string_view body);

}  // namespace vitals
