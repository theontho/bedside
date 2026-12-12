#include "plug.hpp"

#include <bit>
#include <cmath>
#if VITALS_WINDOWS
#include <winsock2.h>
#else
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>
#endif

#include "proto.hpp"

namespace vitals {

std::unique_ptr<Plug> Plug::make(const PlugCfg& cfg, Registry& reg) {
    std::string_view url = cfg.url;
    if (url.starts_with("http://")) url.remove_prefix(7);
    if (url.starts_with("https://")) {
        eprint("vitals: plug: HttpsUnsupported\n");
        return nullptr;
    }
    const size_t len = std::min(url.find('/'), url.size());
    if (len == 0 || len > 200) {
        eprint("vitals: plug: BadUrl\n");
        return nullptr;
    }
    const std::string_view hostport = url.substr(0, len);
    auto p = std::make_unique<Plug>(Key{});
    const size_t colon = hostport.rfind(':');
    const bool has_port = colon != std::string_view::npos && hostport[0] != '[';
    p->host_ = std::string(hostport) + (has_port ? "" : ":80");
    p->hostname_len_ = has_port ? colon : len;
    p->kind_ = static_cast<int>(cfg.kind == "tasmota" ? PlugKind::Tasmota : cfg.kind == "shelly1" ? PlugKind::Shelly1 : PlugKind::Shelly);
    p->channel_ = cfg.channel;
    p->interval_s_ = cfg.interval ? cfg.interval : 1;
    p->id_ = reg.add("p.wall", 10);
    return p;
}

Plug::~Plug() {
    stop_ = true;
    if (thread_.joinable()) thread_.join();
}

std::optional<double> plug_parse_power(PlugKind kind, std::string_view body) {
    const std::string_view key = kind == PlugKind::Shelly ? "\"apower\"" : kind == PlugKind::Shelly1 ? "\"power\"" : "\"Power\"";
    const size_t at = body.find(key);
    if (at == std::string_view::npos) return std::nullopt;
    size_t i = at + key.size();
    while (i < body.size() && (body[i] == ' ' || body[i] == ':')) i++;
    size_t j = i;
    while (j < body.size() && ((body[j] >= '0' && body[j] <= '9') || std::string_view(".-eE+").find(body[j]) != std::string_view::npos)) j++;
    if (j == i || j - i > 63) return std::nullopt;
    auto v = parse_f64(body.substr(i, j - i));
    if (!v || !std::isfinite(*v) || *v < 0 || *v > 100000) return std::nullopt;
    return v;
}

namespace {

// Minimal HTTP/1.0 GET with 3 s timeouts; the body, or nullopt.
std::optional<std::string> http_get(const std::string& host, size_t hostname_len, const std::string& path) {
    auto fd = proto_connect(host);
    if (!fd) return std::nullopt;
#if VITALS_WINDOWS
    DWORD ms = 3000;
    ::setsockopt(static_cast<SOCKET>(fd->get()), SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char*>(&ms), sizeof ms);
    ::setsockopt(static_cast<SOCKET>(fd->get()), SOL_SOCKET, SO_SNDTIMEO, reinterpret_cast<const char*>(&ms), sizeof ms);
#else
    timeval tv{3, 0};
    ::setsockopt(fd->get(), SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    ::setsockopt(fd->get(), SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
#endif
    const std::string req = std::format("GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n", path,
                                        std::string_view(host).substr(0, hostname_len));
    if (!sock_write_all(fd->get(), req)) return std::nullopt;
    std::string buf(16 * 1024, '\0');
    size_t n = 0;
    while (n < buf.size()) {
        const ssize_t k = sock_read(fd->get(), buf.data() + n, buf.size() - n);
        if (k <= 0) break;
        n += static_cast<size_t>(k);
    }
    buf.resize(n);
    if (n < 12 || !buf.starts_with("HTTP/1.") || buf[9] != '2') return std::nullopt;
    const size_t h = buf.find("\r\n\r\n");
    if (h == std::string::npos) return std::nullopt;
    return buf.substr(h + 4);
}

}  // namespace

void Plug::run() {
    uint32_t fails = 0;
    while (!stop_) {
        const uint64_t t0 = mono_ns();
        const auto kind = static_cast<PlugKind>(kind_.load());
        std::string path;
        if (kind == PlugKind::Shelly) path = std::format("/rpc/Switch.GetStatus?id={}", channel_);
        else if (kind == PlugKind::Shelly1) path = std::format("/meter/{}", channel_);
        else path = "/cm?cmnd=Status%208";
        auto body = http_get(host_, hostname_len_, path);
        if (auto w = body ? plug_parse_power(kind, *body) : std::nullopt) {
            watts_bits_ = std::bit_cast<uint64_t>(*w);
            stamp_ns_ = mono_ns();
            fails = 0;
        } else {
            fails++;
            // Shelly Gen1 has no RPC endpoint: switch after a few failures
            if (kind == PlugKind::Shelly && fails >= 3) kind_ = static_cast<int>(PlugKind::Shelly1);
        }
        const uint64_t period_ms = uint64_t{interval_s_} * 1000 * std::min<uint32_t>(fails + 1, 15);
        while (!stop_ && (mono_ns() - t0) / 1000000 < period_ms) sleep_ms(100);
    }
}

void Plug::sample(Sample& s) {
    if (!thread_.joinable()) thread_ = std::thread([this] { run(); });
    const uint64_t stamp = stamp_ns_;
    if (stamp == 0 || mono_ns() - stamp > 3ULL * interval_s_ * 1000000000ULL) return;
    s.setf(id_, 10, std::bit_cast<double>(watts_bits_.load()));
}

}  // namespace vitals
