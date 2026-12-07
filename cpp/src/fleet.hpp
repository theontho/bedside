// Fleet view (fleet.zig): every host in the hosts table at once, one
// btop-style box each, over its own connections with reconnect backoff.
#pragma once

#include <poll.h>

#include <span>
#include <vector>

#include "tui_app.hpp"

namespace vitals {

enum class FState { Idle, Connecting, Live, Down };

struct FHost {
    static constexpr size_t kGpuRows = 2;
    std::string name, addr;
    size_t idx = 0;  // App host index (the key that opens this host in the main view)
    std::optional<Conn> conn;
    Fd pend;  // non-blocking connect in progress
    uint64_t pend_until_ns = 0;
    FState state = FState::Idle;
    Dir dir;
    Info info;
    bool have = false;
    int64_t last_t = 0;
    uint64_t last_frame_ns = 0, reconnect_at_ns = 0, backoff_ms = 0;
    uint32_t interval_s = 1;
    bool dup = false, prefilled = false, filled = false;
    Hist h_cpu, h_ram, h_watts;
    std::array<Hist, kGpuRows> h_gpu;

    [[nodiscard]] std::string label() const;  // masked at privacy >= 1
};

class Fleet {
public:
    static constexpr size_t kMaxHosts = 16;

    explicit Fleet(std::span<const HostCfg> hosts);
    void open();
    void close();
    // Poll descriptors for the open connections (fd_host maps them back).
    size_t fds(std::span<pollfd> out);
    bool handle(std::span<const pollfd> pfds);
    bool tick();
    int timeout_ms() const;
    // One live frame and the history from every host, at most ms.
    void gather(uint64_t ms);
    void draw(Screen& s, std::string_view status) const;
    void mark_dup(FHost& h);
    static void push_hist(FHost& h);

    std::vector<FHost> hosts;
    bool is_open = false;

private:
    void drain(FHost& h);
    std::array<size_t, kMaxHosts> fd_host_{};
    size_t fd_n_ = 0;
};

}  // namespace vitals
