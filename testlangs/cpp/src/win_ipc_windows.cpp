// Windows Winsock2 & Named Pipe IPC (modeled on src/win/pipe.rs).
#include "win_ipc.hpp"

#if VITALS_WINDOWS

#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>

#include <algorithm>
#include <atomic>
#include <cstring>
#include <memory>
#include <mutex>
#include <thread>
#include <vector>

namespace vitals {

namespace {

constexpr DWORD kPipeBuf = 64 * 1024;
constexpr size_t kCopyBuf = 32 * 1024;

std::wstring utf8_to_wide(std::string_view s) {
    if (s.empty()) return {};
    int n = ::MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), nullptr, 0);
    if (n <= 0) return {};
    std::wstring w(static_cast<size_t>(n), L'\0');
    ::MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), w.data(), n);
    return w;
}

struct SharedHandle {
    HANDLE h = INVALID_HANDLE_VALUE;
    explicit SharedHandle(HANDLE hh) : h(hh) {}
    ~SharedHandle() {
        if (h != INVALID_HANDLE_VALUE && h != nullptr) ::CloseHandle(h);
    }
    SharedHandle(const SharedHandle&) = delete;
    SharedHandle& operator=(const SharedHandle&) = delete;
};

struct SharedSock {
    SOCKET s = INVALID_SOCKET;
    explicit SharedSock(SOCKET ss) : s(ss) {}
    ~SharedSock() {
        if (s != INVALID_SOCKET) ::closesocket(s);
    }
    SharedSock(const SharedSock&) = delete;
    SharedSock& operator=(const SharedSock&) = delete;
};

bool pipe_io(HANDLE pipe, HANDLE ev, HANDLE stop, bool is_read, char* buf, size_t len, size_t& out_n) {
    out_n = 0;
    ::ResetEvent(ev);
    OVERLAPPED ov{};
    ov.hEvent = ev;
    const DWORD dlen = static_cast<DWORD>(std::min<size_t>(len, 0x7FFFFFFFu));
    BOOL ok = is_read ? ::ReadFile(pipe, buf, dlen, nullptr, &ov) : ::WriteFile(pipe, buf, dlen, nullptr, &ov);
    if (!ok) {
        const DWORD err = ::GetLastError();
        if (err != ERROR_IO_PENDING) return false;
        HANDLE hs[2] = {ev, stop};
        if (::WaitForMultipleObjects(2, hs, FALSE, INFINITE) != WAIT_OBJECT_0) {
            ::CancelIoEx(pipe, &ov);
        }
    }
    DWORD got = 0;
    if (!::GetOverlappedResult(pipe, &ov, &got, TRUE)) return false;
    out_n = static_cast<size_t>(got);
    return true;
}

void start_bridge(HANDLE raw_pipe, SOCKET raw_sock) {
    auto pipe = std::make_shared<SharedHandle>(raw_pipe);
    auto sock = std::make_shared<SharedSock>(raw_sock);
    HANDLE stop_h = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!stop_h) return;
    auto stop = std::make_shared<SharedHandle>(stop_h);

    DWORD rcv_ms = 5000;
    ::setsockopt(raw_sock, SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char*>(&rcv_ms), sizeof rcv_ms);

    // pipe -> socket
    std::thread([pipe, sock, stop]() {
        HANDLE ev = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (ev) {
            std::vector<char> buf(kCopyBuf);
            size_t n = 0;
            while (pipe_io(pipe->h, ev, stop->h, true, buf.data(), buf.size(), n)) {
                if (n == 0) break;
                size_t off = 0;
                bool ok = true;
                while (off < n) {
                    int k = ::send(sock->s, buf.data() + off, static_cast<int>(n - off), 0);
                    if (k <= 0) {
                        ok = false;
                        break;
                    }
                    off += static_cast<size_t>(k);
                }
                if (!ok) break;
            }
            ::CloseHandle(ev);
        }
        ::shutdown(sock->s, SD_SEND);
        ::SetEvent(stop->h);
    }).detach();

    // socket -> pipe
    std::thread([pipe, sock, stop]() {
        HANDLE ev = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (ev) {
            std::vector<char> buf(kCopyBuf);
            for (;;) {
                int r = ::recv(sock->s, buf.data(), static_cast<int>(buf.size()), 0);
                if (r == 0) break;
                if (r < 0) {
                    int e = ::WSAGetLastError();
                    if (e == WSAETIMEDOUT || e == WSAEWOULDBLOCK || e == WSAEINTR) {
                        if (::WaitForSingleObject(stop->h, 0) == WAIT_OBJECT_0) break;
                        continue;
                    }
                    break;
                }
                size_t off = 0;
                const size_t total = static_cast<size_t>(r);
                bool ok = true;
                while (off < total) {
                    size_t w = 0;
                    if (!pipe_io(pipe->h, ev, stop->h, false, buf.data() + off, total - off, w) || w == 0) {
                        ok = false;
                        break;
                    }
                    off += w;
                }
                if (!ok) break;
            }
            ::CloseHandle(ev);
        }
        ::SetEvent(stop->h);
        ::shutdown(sock->s, SD_BOTH);
    }).detach();
}

HANDLE create_pipe_instance(const std::wstring& wname, bool first) {
    DWORD open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if (first) open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    DWORD pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    return ::CreateNamedPipeW(wname.c_str(), open_mode, pipe_mode, PIPE_UNLIMITED_INSTANCES, kPipeBuf, kPipeBuf, 0, nullptr);
}

}  // namespace

// ------------------------------------------------------------------ SockFd / Winsock2

void sock_init() {
    static std::once_flag once;
    std::call_once(once, [] {
        WSADATA wsa{};
        ::WSAStartup(MAKEWORD(2, 2), &wsa);
    });
}

void SockFd::reset(RawSock s) noexcept {
    if (s_ != kInvalidSock && s_ != s) ::closesocket(static_cast<SOCKET>(s_));
    s_ = s;
}

ssize_t sock_read(RawSock s, void* buf, size_t len) {
    const int chunk = static_cast<int>(std::min<size_t>(len, size_t{INT_MAX}));
    return static_cast<ssize_t>(::recv(static_cast<SOCKET>(s), static_cast<char*>(buf), chunk, 0));
}

ssize_t sock_write(RawSock s, const void* buf, size_t len) {
    const int chunk = static_cast<int>(std::min<size_t>(len, size_t{INT_MAX}));
    return static_cast<ssize_t>(::send(static_cast<SOCKET>(s), static_cast<const char*>(buf), chunk, 0));
}

bool sock_would_block() {
    const int e = ::WSAGetLastError();
    return e == WSAEWOULDBLOCK || e == WSAEINTR;
}

Result<> sock_write_all(RawSock s, std::string_view data) {
    while (!data.empty()) {
        const ssize_t r = sock_write(s, data.data(), data.size());
        if (r <= 0) {
            if (r < 0 && ::WSAGetLastError() == WSAEINTR) continue;
            return fail("send", ::WSAGetLastError());
        }
        data.remove_prefix(static_cast<size_t>(r));
    }
    return {};
}

ssize_t sock_read_append(RawSock s, std::string& out, size_t min_room) {
    const size_t old = out.size();
    const size_t room = std::max(out.capacity() - old, min_room);
    ssize_t r = 0;
    int werr = 0;
    out.resize_and_overwrite(old + room, [&](char* p, size_t) {
        r = sock_read(s, p + old, room);
        if (r < 0) werr = ::WSAGetLastError();
        return old + (r > 0 ? static_cast<size_t>(r) : 0);
    });
    if (r < 0) ::WSASetLastError(werr);
    return r;
}

void sock_set_nonblock(RawSock s, bool nb) {
    u_long mode = nb ? 1 : 0;
    ::ioctlsocket(static_cast<SOCKET>(s), FIONBIO, &mode);
}

std::optional<std::pair<SockFd, SockFd>> sock_pair() {
    sock_init();
    SockFd srv(::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP));
    if (!srv) return std::nullopt;
    sockaddr_in sa{};
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = ::htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    if (::bind(static_cast<SOCKET>(srv.get()), reinterpret_cast<sockaddr*>(&sa), sizeof sa) != 0) return std::nullopt;
    if (::listen(static_cast<SOCKET>(srv.get()), 1) != 0) return std::nullopt;
    int slen = sizeof sa;
    if (::getsockname(static_cast<SOCKET>(srv.get()), reinterpret_cast<sockaddr*>(&sa), &slen) != 0) return std::nullopt;
    SockFd a(::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP));
    if (!a) return std::nullopt;
    int one = 1;
    ::setsockopt(static_cast<SOCKET>(a.get()), IPPROTO_TCP, TCP_NODELAY, reinterpret_cast<const char*>(&one), sizeof one);
    if (::connect(static_cast<SOCKET>(a.get()), reinterpret_cast<sockaddr*>(&sa), sizeof sa) != 0) return std::nullopt;
    SockFd b(::accept(static_cast<SOCKET>(srv.get()), nullptr, nullptr));
    if (!b) return std::nullopt;
    ::setsockopt(static_cast<SOCKET>(b.get()), IPPROTO_TCP, TCP_NODELAY, reinterpret_cast<const char*>(&one), sizeof one);
    return std::make_pair(std::move(a), std::move(b));
}

// ------------------------------------------------------------------ Named pipes

std::string win_pipe_name(std::string_view addr) {
    if (addr.starts_with("unix:")) addr.remove_prefix(5);
    constexpr std::string_view kPrefix = "\\\\.\\pipe\\";
    if (addr.size() >= kPrefix.size()) {
        bool match = true;
        for (size_t i = 0; i < kPrefix.size(); i++) {
            char a = addr[i], b = kPrefix[i];
            if (a >= 'A' && a <= 'Z') a = static_cast<char>(a - 'A' + 'a');
            if (a != b) {
                match = false;
                break;
            }
        }
        if (match) return std::string(addr);
    }
    std::string out(kPrefix);
    out += "vitals-cpp-";
    size_t n = 0;
    for (char c : addr) {
        if (n++ >= 200) break;
        out.push_back((c == '\\' || c == '/' || c == ':') ? '-' : c);
    }
    return out;
}

bool win_is_local_addr(std::string_view addr) {
    if (addr.starts_with("unix:")) return true;
    if (addr.starts_with("\\\\.\\pipe\\") || addr.starts_with("\\\\.\\PIPE\\")) return true;
    if (!addr.empty() && (addr[0] == '/' || addr[0] == '.' || addr[0] == '\\')) return true;
    if (addr.size() >= 3 && ((addr[0] >= 'A' && addr[0] <= 'Z') || (addr[0] >= 'a' && addr[0] <= 'z')) && addr[1] == ':' &&
        (addr[2] == '\\' || addr[2] == '/'))
        return true;
    return false;
}

Result<SockFd> win_pipe_connect(std::string_view addr) {
    sock_init();
    const std::string name = win_pipe_name(addr);
    const std::wstring wname = utf8_to_wide(name);
    HANDLE h = INVALID_HANDLE_VALUE;
    for (int tries = 0; tries < 6; tries++) {
        h = ::CreateFileW(wname.c_str(), GENERIC_READ | GENERIC_WRITE, 0, nullptr, OPEN_EXISTING,
                          FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, nullptr);
        if (h != INVALID_HANDLE_VALUE) break;
        if (::GetLastError() == ERROR_PIPE_BUSY && tries < 5) {
            ::WaitNamedPipeW(wname.c_str(), 1000);
            continue;
        }
        return fail(name, static_cast<int>(::GetLastError()));
    }
    if (h == INVALID_HANDLE_VALUE) return fail(name, static_cast<int>(::GetLastError()));
    auto pair = sock_pair();
    if (!pair) {
        ::CloseHandle(h);
        return fail("sock_pair");
    }
    start_bridge(h, static_cast<SOCKET>(pair->second.release()));
    return std::move(pair->first);
}

struct WinPipeServer::Impl {
    HANDLE stop_ev = nullptr;
    std::thread th;
};

WinPipeServer::WinPipeServer() = default;
WinPipeServer::~WinPipeServer() { stop(); }

void WinPipeServer::stop() {
    if (!impl_) return;
    if (impl_->stop_ev) ::SetEvent(impl_->stop_ev);
    if (impl_->th.joinable()) impl_->th.join();
    if (impl_->stop_ev) ::CloseHandle(impl_->stop_ev);
    impl_.reset();
}

Result<SockFd> WinPipeServer::start(std::string_view addr) {
    sock_init();
    stop();
    const std::string name = win_pipe_name(addr);
    const std::wstring wname = utf8_to_wide(name);
    HANDLE first = create_pipe_instance(wname, true);
    if (first == INVALID_HANDLE_VALUE) {
        const DWORD err = ::GetLastError();
        if (err == ERROR_ACCESS_DENIED) return fail("AlreadyRunning");
        return fail(name, static_cast<int>(err));
    }

    SockFd srv(::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP));
    if (!srv) {
        ::CloseHandle(first);
        return fail("socket");
    }
    sockaddr_in sa{};
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = ::htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    if (::bind(static_cast<SOCKET>(srv.get()), reinterpret_cast<sockaddr*>(&sa), sizeof sa) != 0 ||
        ::listen(static_cast<SOCKET>(srv.get()), 16) != 0) {
        ::CloseHandle(first);
        return fail("listen");
    }
    int slen = sizeof sa;
    if (::getsockname(static_cast<SOCKET>(srv.get()), reinterpret_cast<sockaddr*>(&sa), &slen) != 0) {
        ::CloseHandle(first);
        return fail("getsockname");
    }

    auto impl = std::make_unique<Impl>();
    impl->stop_ev = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!impl->stop_ev) {
        ::CloseHandle(first);
        return fail("CreateEvent");
    }
    HANDLE stop_ev = impl->stop_ev;
    impl->th = std::thread([wname, first, sa, stop_ev]() mutable {
        HANDLE ev = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
        HANDLE pipe = first;
        while (pipe != INVALID_HANDLE_VALUE && ev != nullptr) {
            ::ResetEvent(ev);
            OVERLAPPED ov{};
            ov.hEvent = ev;
            BOOL ok = ::ConnectNamedPipe(pipe, &ov);
            bool connected = false;
            if (ok) {
                connected = true;
            } else {
                DWORD err = ::GetLastError();
                if (err == ERROR_PIPE_CONNECTED) {
                    connected = true;
                } else if (err == ERROR_IO_PENDING) {
                    HANDLE hs[2] = {ev, stop_ev};
                    DWORD w = ::WaitForMultipleObjects(2, hs, FALSE, INFINITE);
                    if (w == WAIT_OBJECT_0) {
                        DWORD dummy = 0;
                        connected = ::GetOverlappedResult(pipe, &ov, &dummy, FALSE) != 0;
                    } else {
                        ::CancelIoEx(pipe, &ov);
                        ::CloseHandle(pipe);
                        pipe = INVALID_HANDLE_VALUE;
                        break;
                    }
                }
            }
            if (!connected) {
                ::CloseHandle(pipe);
                if (::WaitForSingleObject(stop_ev, 0) == WAIT_OBJECT_0) break;
                pipe = create_pipe_instance(wname, false);
                continue;
            }
            // Immediately prepare the next pipe instance for subsequent clients
            HANDLE next = create_pipe_instance(wname, false);
            SOCKET cs = ::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
            if (cs != INVALID_SOCKET) {
                int one = 1;
                ::setsockopt(cs, IPPROTO_TCP, TCP_NODELAY, reinterpret_cast<const char*>(&one), sizeof one);
                if (::connect(cs, reinterpret_cast<const sockaddr*>(&sa), sizeof sa) == 0) {
                    start_bridge(pipe, cs);
                    pipe = next;
                    continue;
                }
                ::closesocket(cs);
            }
            ::CloseHandle(pipe);
            pipe = next;
        }
        if (pipe != INVALID_HANDLE_VALUE) ::CloseHandle(pipe);
        if (ev) ::CloseHandle(ev);
    });
    impl_ = std::move(impl);
    return srv;
}

}  // namespace vitals

#endif
