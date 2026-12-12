#pragma once

#include <memory>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include "config.hpp"
#include "util.hpp"

namespace vitals {

int daemon_main(Config& cfg);
void install_signals();
bool daemon_stopping();
// Validate a client's 'q' before any arithmetic on it (Zig checkQuery):
// nullptr when fine, else the error name ("BadRange" or "TooLarge"). The
// CLI applies the same rule when it reads the data files itself.
const char* check_query(int64_t start, int64_t stop, uint32_t step, std::span<const std::string_view> names);

// Client bookkeeping of the daemon's server (exposed for the unit tests).
namespace daemon_detail {

inline constexpr size_t kMaxClients = 64;
// Requests are not answered while more than this much output is unread;
// one answer (at most kMaxFrame) may go beyond it.
inline constexpr size_t kMaxOut = size_t{8} << 20;
// A client whose unread output passes this is dropped (cannot happen to a
// client that sends requests, see kMaxOut; a stalled subscriber is dropped
// at kMaxOut).
inline constexpr size_t kMaxOutHard = kMaxOut + (size_t{16} << 20) + (size_t{1} << 20);
// Largest request frame (type + payload), as in docs/PROTOCOL.md.
inline constexpr size_t kMaxReq = size_t{1} << 20;
// A client that has not subscribed and has neither sent a request nor taken
// output for this long is closed.
inline constexpr uint64_t kIdleNs = 30ULL * 1'000'000'000;

struct Client {
    SockFd fd;
    std::string in, out;
    size_t out_pos = 0;  // bytes of `out` already written to the socket
    bool subscribed = false, tcp = false, dead = false;
    uint32_t dir_gen = UINT32_MAX;
    uint64_t active_ns = 0;  // last accept, complete request or successful write

    [[nodiscard]] size_t pending() const { return out.size() - out_pos; }
};

struct ReqFrame {
    char type = 0;
    std::string_view payload;
    size_t size = 0;
};

// Serve a new connection. When all slots are taken, the client idle longest
// (not subscribed) makes room; if every client is subscribed the new one is
// closed and false returned.
bool add_client(std::vector<std::unique_ptr<Client>>& clients, SockFd fd, bool tcp, uint64_t now);
// Close clients that have not subscribed and were idle for kIdleNs.
void sweep_idle(std::vector<std::unique_ptr<Client>>& clients, uint64_t now);
void reap(std::vector<std::unique_ptr<Client>>& clients);
// Write what the socket takes; drop a client past kMaxOutHard.
void flush_client(Client& c);
// Read what the socket has, at most one full request frame beyond what has
// been answered; nothing while unread output is over kMaxOut.
void read_input(Client& c);
// The next complete request, if the client may be answered now.
std::optional<ReqFrame> next_frame(Client& c);
void consume(Client& c, const ReqFrame& f);

}  // namespace daemon_detail

}  // namespace vitals
