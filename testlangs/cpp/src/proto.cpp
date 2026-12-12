// Daemon wire protocol (docs/PROTOCOL.md): frame building, the 'R' result
// encoding/decoding, and the blocking client connection.
#include "proto.hpp"

#if VITALS_WINDOWS
#include <winsock2.h>
#include <ws2tcpip.h>
#include "win_ipc.hpp"
#else
#include <fcntl.h>
#include <netdb.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#endif

namespace vitals {

FrameBuilder::FrameBuilder(std::string& b, char type) : b_(b), at_(b.size()) {
    put_u32(b_, 0);
    put_u8(b_, static_cast<uint8_t>(type));
}

void FrameBuilder::end() {
    if (done_) return;
    done_ = true;
    wr_le32(b_.data() + at_, static_cast<uint32_t>(b_.size() - at_ - 4));
}

static Bucket bucket_of(const Agg& a) {
    if (a.n == 0) return {0, kNone32, kNone32, kNone32};
    return {static_cast<int32_t>(std::min<int64_t>(a.n, INT32_MAX)), clamp32(a.min), clamp32(f2i(a.sum / static_cast<double>(a.n))),
            clamp32(a.max)};
}

void encode_result(std::string& b, const QueryResult& res) {
    FrameBuilder f(b, 'R');
    put_i64(b, res.start);
    put_u32(b, res.step);
    put_u32(b, static_cast<uint32_t>(res.nb));
    put_str16(b, res.tier);
    const size_t ns = std::min<size_t>(res.series.size(), 65535);
    put_u16(b, static_cast<uint16_t>(ns));
    for (size_t i = 0; i < ns; i++) {
        const SeriesResult& s = res.series[i];
        put_str16(b, s.name);
        put_u32(b, s.scale == 0 ? 1 : s.scale);
        b.reserve(b.size() + res.nb * 16);
        for (size_t k = 0; k < res.nb; k++) {
            const Bucket bk = bucket_of(s.aggs[k]);
            put_i32(b, bk.n);
            put_i32(b, bk.min);
            put_i32(b, bk.avg);
            put_i32(b, bk.max);
        }
    }
}

void encode_query(std::string& b, int64_t start, int64_t stop, uint32_t step, std::span<const std::string_view> names) {
    FrameBuilder f(b, 'q');
    put_i64(b, start);
    put_i64(b, stop);
    put_u32(b, step);
    const size_t n = std::min<size_t>(names.size(), 65535);
    put_u16(b, static_cast<uint16_t>(n));
    for (size_t i = 0; i < n; i++) put_str16(b, names[i]);
}

std::optional<RFrame> RFrame::decode(std::string_view payload) {
    Reader r(payload);
    RFrame f;
    auto start = r.i64();
    auto step = r.u32();
    auto nb = r.u32();
    auto tier = r.str16();
    auto ns = r.u16();
    if (!start || !step || !nb || !tier || !ns) return std::nullopt;
    f.start = *start;
    f.step = *step;
    f.nb = *nb;
    f.tier = std::string(*tier);
    f.series.reserve(*ns);
    for (size_t i = 0; i < *ns; i++) {
        auto name = r.str16();
        auto scale = name ? r.u32() : std::nullopt;
        if (!scale || uint64_t{f.nb} * 16 > r.rest()) return std::nullopt;
        RSeries& s = f.series.emplace_back();
        s.name = std::string(*name);
        s.scale = *scale;
        s.b.resize(f.nb);
        auto body = *r.take(size_t{f.nb} * 16);
        for (size_t k = 0; k < f.nb; k++) {
            const char* p = body.data() + k * 16;
            s.b[k] = {static_cast<int32_t>(le32(p)), static_cast<int32_t>(le32(p + 4)), static_cast<int32_t>(le32(p + 8)),
                      static_cast<int32_t>(le32(p + 12))};
        }
    }
    return f;
}

RFrame RFrame::from_result(const QueryResult& res) {
    RFrame f;
    f.start = res.start;
    f.step = res.step;
    f.nb = static_cast<uint32_t>(res.nb);
    f.tier = std::string(res.tier);
    f.series.reserve(res.series.size());
    for (const auto& sr : res.series) {
        RSeries& s = f.series.emplace_back();
        s.name = sr.name;
        s.scale = sr.scale == 0 ? 1 : sr.scale;
        s.b.reserve(res.nb);
        for (const Agg& a : sr.aggs) s.b.push_back(bucket_of(a));
    }
    return f;
}

const RSeries* RFrame::find(std::string_view name) const {
    for (const auto& s : series)
        if (s.name == name) return &s;
    return nullptr;
}

// ------------------------------------------------------------------ connections

namespace {

bool connect_timeout(RawSock fd, const sockaddr* addr, socklen_t len, int ms) {
#if VITALS_WINDOWS
    sock_set_nonblock(fd, true);
    bool ok = false;
    if (::connect(static_cast<SOCKET>(fd), addr, static_cast<int>(len)) == 0) {
        ok = true;
    } else if (::WSAGetLastError() == WSAEWOULDBLOCK) {
        WSAPOLLFD p{static_cast<SOCKET>(fd), POLLOUT, 0};
        if (::WSAPoll(&p, 1, ms) > 0 && (p.revents & POLLOUT)) {
            int err = 0;
            int el = sizeof err;
            ::getsockopt(static_cast<SOCKET>(fd), SOL_SOCKET, SO_ERROR, reinterpret_cast<char*>(&err), &el);
            ok = err == 0;
        }
    }
    sock_set_nonblock(fd, false);
    return ok;
#else
    const int fl = ::fcntl(fd, F_GETFL);
    ::fcntl(fd, F_SETFL, fl | O_NONBLOCK);
    bool ok = false;
    if (::connect(fd, addr, len) == 0) {
        ok = true;
    } else if (errno == EINPROGRESS) {
        pollfd p{fd, POLLOUT, 0};
        if (::poll(&p, 1, ms) > 0) {
            int err = 0;
            socklen_t el = sizeof err;
            ::getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &el);
            ok = err == 0;
        }
    }
    ::fcntl(fd, F_SETFL, fl);
    return ok;
#endif
}

#if !VITALS_WINDOWS
Result<SockFd> connect_unix(std::string_view path) {
    sockaddr_un sa{};
    sa.sun_family = AF_UNIX;
    if (path.size() >= sizeof sa.sun_path) return fail("NameTooLong");
    std::copy(path.begin(), path.end(), sa.sun_path);
    SockFd fd(::socket(AF_UNIX, SOCK_STREAM, 0));
    if (!fd) return fail_errno("socket");
    ::fcntl(fd.get(), F_SETFD, FD_CLOEXEC);
    if (::connect(fd.get(), reinterpret_cast<sockaddr*>(&sa), sizeof sa) != 0) return fail_errno(std::string(path));
    return fd;
}
#endif

}  // namespace

Result<SockFd> proto_connect(std::string_view addr) {
    sock_init();
#if VITALS_WINDOWS
    if (win_is_local_addr(addr)) return win_pipe_connect(addr);
#else
    std::string_view path = addr;
    if (path.starts_with("unix:")) path.remove_prefix(5);
    if (!path.empty() && (path[0] == '/' || path[0] == '.')) return connect_unix(path);
#endif
    std::string_view host = addr, port = "7777";
    if (auto colon = addr.rfind(':'); colon != std::string_view::npos) {
        host = addr.substr(0, colon);
        port = addr.substr(colon + 1);
    }
    host = trim(host, "[]");
    if (host.size() >= 256 || port.size() >= 16) return fail("NameTooLong");
    addrinfo hints{};
    hints.ai_socktype = SOCK_STREAM;
    addrinfo* res = nullptr;
    const std::string h(host), p(port);
    if (::getaddrinfo(h.c_str(), p.c_str(), &hints, &res) != 0 || !res) return fail("Resolve");
    ScopeExit free_res([&] { ::freeaddrinfo(res); });
    for (addrinfo* ai = res; ai; ai = ai->ai_next) {
        SockFd fd(::socket(ai->ai_family, SOCK_STREAM, 0));
        if (!fd) continue;
        if (connect_timeout(fd.get(), ai->ai_addr, static_cast<socklen_t>(ai->ai_addrlen), 3000)) {
#if !VITALS_WINDOWS
            ::fcntl(fd.get(), F_SETFD, FD_CLOEXEC);
#endif
            return fd;
        }
    }
    return fail("Connect");
}

void Conn::close() {
    fd_.reset();
    in_.clear();
    start_ = 0;
}

Result<> Conn::send(std::string_view bytes) {
    auto rc = sock_write_all(fd_.get(), bytes);
    if (!rc) broken_ = true;
    return rc;
}

std::optional<Frame> Conn::poll() {
    const size_t avail = in_.size() - start_;
    if (avail < 4) return std::nullopt;
    const char* p = in_.data() + start_;
    const uint32_t n = le32(p);
    if (n == 0 || n > kMaxFrame) {
        corrupt_ = true;
        return std::nullopt;
    }
    if (avail < 4 + size_t{n}) return std::nullopt;
    start_ += 4 + size_t{n};
    return Frame{p[4], std::string_view(p + 5, n - 1)};
}

Fill Conn::fill(int timeout_ms) {
    if (start_ > 0) {
        in_.erase(0, start_);
        start_ = 0;
    }
#if VITALS_WINDOWS
    WSAPOLLFD p{static_cast<SOCKET>(fd_.get()), POLLIN, 0};
    const int pr = ::WSAPoll(&p, 1, timeout_ms);
    if (pr == 0) return Fill::Timeout;
    if (pr < 0) return ::WSAGetLastError() == WSAEINTR ? Fill::Data : Fill::Error;
    const ssize_t k = sock_read_append(fd_.get(), in_);
    if (k < 0 && sock_would_block()) return Fill::Data;
    if (k < 0) return Fill::Error;
    if (k == 0) return Fill::Eof;
    return Fill::Data;
#else
    pollfd p{fd_.get(), POLLIN, 0};
    const int pr = ::poll(&p, 1, timeout_ms);
    if (pr == 0) return Fill::Timeout;
    if (pr < 0) return errno == EINTR ? Fill::Data : Fill::Error;
    const ssize_t k = read_append(fd_.get(), in_);
    if (k < 0 && (errno == EINTR || errno == EAGAIN)) return Fill::Data;
    if (k < 0) return Fill::Error;
    if (k == 0) return Fill::Eof;
    return Fill::Data;
#endif
}

Result<std::string> Conn::await(char want, int timeout_ms) {
    for (;;) {
        while (auto f = poll()) {
            if (f->type == want) return std::string(f->payload);
            if (f->type == 'E') return fail(std::string(f->payload));
        }
        if (corrupt_) return fail("Corrupt");
        switch (fill(timeout_ms)) {
        case Fill::Data: break;
        case Fill::Eof: return fail("EndOfStream");
        case Fill::Timeout: return fail("Timeout");
        case Fill::Error: return fail_errno("read");
        }
    }
}

}  // namespace vitals
