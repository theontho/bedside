// Fleet view (fleet.zig): every host in the hosts table at once, one
// btop-style box each, over its own connections with reconnect backoff.
#pragma once

#include "tui_app.hpp"

#if VITALS_WINDOWS
#include <winsock2.h>
#include <ws2tcpip.h>
#else
#include <poll.h>
#include <sys/socket.h>
#endif

#include <atomic>
#include <memory>

#include <span>
#include <vector>

namespace vitals {

#if VITALS_WINDOWS
using PollFd = WSAPOLLFD;
#else
using PollFd = pollfd;
#endif

enum class FState { Idle, Connecting, Live, Down };

// A name lookup on its own thread, so slow DNS never freezes the UI. The
// fleet and the thread share it: the fleet drops its reference to abandon a
// lookup it no longer wants, and whichever side lets go last frees it.
struct Resolve {
    static constexpr size_t kMaxAddrs = 8;
    std::string host, port;
    std::atomic<bool> done{false};
    size_t n = 0;
    std::array<sockaddr_storage, kMaxAddrs> addrs{};
    std::array<socklen_t, kMaxAddrs> lens{};
    std::array<int, kMaxAddrs> fams{};

    // Start a lookup (resolved here, blocking, when no thread can be made).
    static std::shared_ptr<Resolve> start(std::string host, std::string port);
    void lookup();
};

struct FHost {
    static constexpr size_t kGpuRows = 2;
    std::string name, addr;
    size_t idx = 0;  // App host index (the key that opens this host in the main view)
    std::optional<Conn> conn;
    // name lookup in progress (TCP hosts)
    std::shared_ptr<Resolve> res;
    // its addresses, tried in order until one connects
    std::array<sockaddr_storage, Resolve::kMaxAddrs> addrs{};
    std::array<socklen_t, Resolve::kMaxAddrs> lens{};
    std::array<int, Resolve::kMaxAddrs> fams{};
    size_t n_addrs = 0, addr_i = 0;
    SockFd pend;  // non-blocking connect in progress
    uint64_t pend_until_ns = 0;
    FState state = FState::Idle;
    Dir dir;
    Info info;
    bool have = false;
    // a live frame arrived on the current connection (until then a
    // reconnected host is not "live", whatever it showed before)
    bool live_seen = false;
    int64_t last_t = 0;
    uint64_t last_frame_ns = 0, reconnect_at_ns = 0, backoff_ms = 0;
    uint32_t interval_s = 1;
    bool dup = false, prefilled = false, filled = false;
    Hist h_cpu, h_ram, h_watts;
    std::array<Hist, kGpuRows> h_gpu;
    // busiest process (daemons with `procs=` in their info), every 5 s
    std::string top_name;
    OptD top_cpu;
    uint64_t top_req_ns = 0;

    [[nodiscard]] std::string label() const;  // masked at privacy >= 1
};

// Smallest card that shows CPU, RAM and the info line (border included):
// below it the view scrolls instead of squeezing the cards.
inline constexpr size_t kCardMin = 5;

// Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
// screen from row `first`; `avail` rows for the cards (the rest is the
// footer). Scrolls when every row does not fit at kCardMin.
struct Grid {
    size_t cols = 1, rows = 0, vis = 0, first = 0, avail = 0;
    bool footer = false;
    [[nodiscard]] bool scrolls() const { return vis < rows; }
    [[nodiscard]] size_t max_first() const { return rows - vis; }
    // Height of visible row ri (rows share the space, the first ones get
    // the remainder).
    [[nodiscard]] size_t row_h(size_t ri) const { return vis == 0 ? 0 : avail / vis + (ri < avail % vis ? 1 : 0); }
    // Hosts above and below the visible rows.
    [[nodiscard]] size_t above() const { return first * cols; }
    [[nodiscard]] size_t below(size_t n) const {
        const size_t shown_end = (first + vis) * cols;
        return n > shown_end ? n - shown_end : 0;
    }
};
Grid grid_for(size_t w, size_t h, size_t n, size_t scroll);

class Fleet {
public:
    // Hosts the fleet view connects to and shows (more are counted in the
    // footer); the view scrolls when they do not fit.
    static constexpr size_t kMaxHosts = 256;

    explicit Fleet(std::span<const HostCfg> hosts);
    void open();
    void close();
    // Poll descriptors for the open connections (fd_host maps them back).
    size_t fds(std::span<PollFd> out);
    bool handle(std::span<const PollFd> pfds);
    bool tick();
    int timeout_ms() const;
    // One live frame and the history from every host, at most ms.
    void gather(uint64_t ms);
    // Clickable things (cards, the footer's keys and "more" counts) go to hits.
    void draw(Screen& s, std::string_view status, Hits* hits);
    void mark_dups();
    static void push_hist(FHost& h);

    // (exposed for the unit tests)
    void connect_next(FHost& h);
    void established(FHost& h, SockFd fd);
    void lost(FHost& h);
    static void on_live(FHost& h, std::string_view p);
    // Handle the frames buffered on h's connection.
    void drain(FHost& h);

    std::vector<FHost> hosts;
    bool is_open = false;
    // hosts in the table beyond kMaxHosts (named in the footer)
    size_t extra = 0;
    // first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
    size_t scroll = 0;
    // the grid of the last frame (scroll limits, drag step)
    Grid grid;

private:
    void take_resolve(FHost& h);
    void pend_failed(FHost& h);
    std::array<size_t, kMaxHosts> fd_host_{};
    size_t fd_n_ = 0;
};

}  // namespace vitals
