// Windows Winsock2 & Named Pipe IPC helpers (compiled on Windows only).
#pragma once

#include <memory>
#include <string>
#include <string_view>

#include "util.hpp"

#if VITALS_WINDOWS

namespace vitals {

// Normalize a local address to a Windows named pipe path (\\.\pipe\...).
std::string win_pipe_name(std::string_view addr);

// True if addr looks like a local pipe/path rather than host:port.
bool win_is_local_addr(std::string_view addr);

// Connect to a Windows named pipe and bridge it to a Winsock2 SockFd.
Result<SockFd> win_pipe_connect(std::string_view addr);

// Owns a Windows named-pipe acceptor thread that bridges incoming clients to a
// loopback TCP listener SockFd (so daemon WSAPoll accepts them uniformly).
class WinPipeServer {
public:
    WinPipeServer();
    ~WinPipeServer();
    WinPipeServer(const WinPipeServer&) = delete;
    WinPipeServer& operator=(const WinPipeServer&) = delete;

    // Bind pipe `addr` (fails with "AlreadyRunning" if held); returns the
    // loopback TCP listener SockFd for Server::listeners.
    Result<SockFd> start(std::string_view addr);
    void stop();

private:
    struct Impl;
    std::unique_ptr<Impl> impl_;
};

}  // namespace vitals

#endif
