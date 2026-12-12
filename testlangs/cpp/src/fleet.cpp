// Fleet view (fleet.zig).
#include "fleet.hpp"

#if VITALS_WINDOWS
#include "win_ipc.hpp"
#include <thread>
#else
#include <fcntl.h>
#include <netdb.h>
#include <pthread.h>
#include <sys/socket.h>
#include <unistd.h>
#endif

#include <algorithm>
#include <cerrno>
#include <cmath>
#include <cstring>

#include "btheme.hpp"
#include "parse.hpp"
#include "procs.hpp"

namespace vitals {

namespace {

size_t minz(size_t a, size_t b) { return a < b ? a : b; }
size_t maxz(size_t a, size_t b) { return a > b ? a : b; }

constexpr int64_t kPrefillSamples = 300;
constexpr std::string_view kPrefillNames[] = {"cpu",    "mem.used",  "mem.total", "p.sys",     "p.cpu",
                                              "p.gpu",  "p.ane",     "p.dram",    "p.display", "p.apu",
                                              "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"};

// ------------------------------------------------------------ connections

void schedule(FHost& h) {
    h.backoff_ms = h.backoff_ms == 0 ? 1000 : std::min<uint64_t>(h.backoff_ms * 2, 10000);
    h.reconnect_at_ns = mono_ns() + h.backoff_ms * 1000000ull;
    h.state = FState::Down;
}

void failed(FHost& h) {
    h.pend.reset();
    h.res.reset();  // a lookup in flight is abandoned (its thread frees it)
    schedule(h);
}

#if !VITALS_WINDOWS
void* resolve_thread(void* arg) {
    // the thread's own reference: the lookup outlives an abandoning fleet
    std::unique_ptr<std::shared_ptr<Resolve>> r(static_cast<std::shared_ptr<Resolve>*>(arg));
    (*r)->lookup();
    (*r)->done.store(true, std::memory_order_release);
    return nullptr;
}
#endif

}  // namespace

std::shared_ptr<Resolve> Resolve::start(std::string host_, std::string port_) {
    auto r = std::make_shared<Resolve>();
    r->host = std::move(host_);
    r->port = std::move(port_);
#if VITALS_WINDOWS
    std::thread([r]() {
        r->lookup();
        r->done.store(true, std::memory_order_release);
    }).detach();
    return r;
#else
    auto* ref = new std::shared_ptr<Resolve>(r);
    pthread_t th{};
    if (pthread_create(&th, nullptr, resolve_thread, ref) != 0) {
        delete ref;
        // no thread: resolve here (blocking, as before)
        r->lookup();
        r->done.store(true, std::memory_order_release);
        return r;
    }
    pthread_detach(th);
    return r;
#endif
}

void Resolve::lookup() {
    sock_init();
    struct addrinfo hints{};
    hints.ai_socktype = SOCK_STREAM;
    struct addrinfo* res = nullptr;
    if (getaddrinfo(host.c_str(), port.c_str(), &hints, &res) != 0 || res == nullptr) return;
    ScopeExit free_res([&] { freeaddrinfo(res); });
    for (struct addrinfo* ai = res; ai != nullptr; ai = ai->ai_next) {
        if (n == kMaxAddrs) break;
        if (ai->ai_addr == nullptr || ai->ai_addrlen > sizeof(sockaddr_storage)) continue;
        addrs[n] = sockaddr_storage{};
        std::memcpy(&addrs[n], ai->ai_addr, ai->ai_addrlen);
        lens[n] = static_cast<socklen_t>(ai->ai_addrlen);
        fams[n] = ai->ai_family;
        n++;
    }
}

void Fleet::lost(FHost& h) {
    h.conn.reset();
    schedule(h);
}

void Fleet::established(FHost& h, SockFd fd) {
    h.conn.emplace(std::move(fd));
    std::string b;
    { FrameBuilder f(b, 'i'); }
    { FrameBuilder f(b, 's'); }
    if (!h.conn->send(b)) {
        lost(h);
        return;
    }
    h.state = FState::Live;
    h.live_seen = false;
    h.prefilled = false;
    h.filled = false;
    h.backoff_ms = 0;
    h.reconnect_at_ns = 0;
    h.last_frame_ns = mono_ns();
}

// A finished lookup: connect to its first address.
void Fleet::take_resolve(FHost& h) {
    if (!h.res || !h.res->done.load(std::memory_order_acquire)) return;
    const Resolve& r = *h.res;
    h.n_addrs = r.n;
    h.addrs = r.addrs;
    h.lens = r.lens;
    h.fams = r.fams;
    h.res.reset();
    h.addr_i = 0;
    connect_next(h);
}

// Non-blocking connect to the next address of the lookup; every address
// failed: down (retried with backoff).
void Fleet::connect_next(FHost& h) {
    sock_init();
    for (; h.addr_i < h.n_addrs; h.addr_i++) {
        const size_t i = h.addr_i;
        SockFd fd(::socket(h.fams[i], SOCK_STREAM, 0));
        if (!fd) continue;
#if VITALS_WINDOWS
        sock_set_nonblock(fd.get(), true);
        const int cr = ::connect(static_cast<SOCKET>(fd.get()), reinterpret_cast<const sockaddr*>(&h.addrs[i]), static_cast<int>(h.lens[i]));
        if (cr == 0) {
            sock_set_nonblock(fd.get(), false);
            established(h, std::move(fd));
            return;
        }
        if (::WSAGetLastError() != WSAEWOULDBLOCK) continue;
#else
        fcntl(fd.get(), F_SETFD, FD_CLOEXEC);
        const int fl = fcntl(fd.get(), F_GETFL);
        fcntl(fd.get(), F_SETFL, fl | O_NONBLOCK);
        const int cr = ::connect(fd.get(), reinterpret_cast<const sockaddr*>(&h.addrs[i]), h.lens[i]);
        const int err = errno;
        if (cr == 0) {
            fcntl(fd.get(), F_SETFL, fl);
            established(h, std::move(fd));
            return;
        }
        if (err != EINPROGRESS) continue;
#endif
        h.pend = std::move(fd);
        h.pend_until_ns = mono_ns() + 3000000000ull;
        return;
    }
    failed(h);
}

// The pending connect failed or timed out: the next address, if any.
void Fleet::pend_failed(FHost& h) {
    h.pend.reset();
    h.addr_i++;
    connect_next(h);
}

namespace {

void start_connect(Fleet& f, FHost& h) {
    h.state = FState::Connecting;
    std::string_view addr = h.addr;
#if VITALS_WINDOWS
    if (win_is_local_addr(addr)) {
        auto fd = proto_connect(addr);
        if (!fd) failed(h);
        else f.established(h, std::move(*fd));
        return;
    }
#else
    std::string_view path = addr.starts_with("unix:") ? addr.substr(5) : addr;
    if (!path.empty() && (path[0] == '/' || path[0] == '.')) {
        auto fd = proto_connect(addr);
        if (!fd) failed(h);
        else f.established(h, std::move(*fd));
        return;
    }
#endif
    size_t colon = addr.rfind(':');
    std::string host(colon == std::string_view::npos ? addr : addr.substr(0, colon));
    std::string port = colon == std::string_view::npos ? "7777" : std::string(addr.substr(colon + 1));
    if (host.size() >= 256 || port.size() >= 16) {
        failed(h);
        return;
    }
    std::string_view hp = host;
    while (!hp.empty() && (hp.front() == '[' || hp.front() == ']')) hp.remove_prefix(1);
    while (!hp.empty() && (hp.back() == ']' || hp.back() == '[')) hp.remove_suffix(1);
    // resolved again on every attempt (addresses change); the answer is
    // picked up by tick()
    h.res = Resolve::start(std::string(hp), port);
    h.pend_until_ns = mono_ns() + 10000000000ull;
}

OptD ram_pct(const Look& l) {
    OptD u = l.get("mem.used"), t = l.get("mem.total");
    if (!u || !t) return std::nullopt;
    return *t > 0 ? OptD(100 * *u / *t) : std::nullopt;
}

void prefill(FHost& h) {
    h.prefilled = true;
    if (!h.conn) return;
    std::vector<std::string> extra;
    for (const GpuDesc& g : gpus_of(h.info)) {
        if (std::size(kPrefillNames) + extra.size() + 2 > 24) break;
        extra.push_back(fmtc(16, "{}.u", g.prefix));
        extra.push_back(fmtc(16, "{}.pw", g.prefix));
    }
    std::vector<std::string_view> names(std::begin(kPrefillNames), std::end(kPrefillNames));
    for (const std::string& e : extra) names.push_back(e);
    uint32_t step = h.interval_s;
    int64_t end = now_s();
    std::string b;
    encode_query(b, end - kPrefillSamples * step, end, step, names);
    (void)h.conn->send(b);
}

void on_result(FHost& h, std::string_view payload) {
    auto r = RFrame::decode(payload);
    if (!r) return;
    FrameIndex fx(*r);
    auto gd = gpus_of(h.info);
    h.h_cpu.clear();
    h.h_ram.clear();
    h.h_watts.clear();
    for (Hist& g : h.h_gpu) g.clear();
    size_t first = r->nb > Hist::N ? r->nb - Hist::N : 0;  // the rings keep Hist::N
    for (size_t i = first; i < r->nb; i++) {
        Look lk{nullptr, &fx, i};
        h.h_cpu.push(lk.get("cpu"));
        for (size_t gi = 0; gi < FHost::kGpuRows; gi++)
            h.h_gpu[gi].push(gi < gd.size() ? lk.get(fmtc(16, "{}.u", gd[gi].prefix)) : std::nullopt);
        h.h_ram.push(ram_pct(lk));
        h.h_watts.push(power_of(h.info, lk).total);
    }
    if (h.have) Fleet::push_hist(h);
    h.filled = true;
}

void on_directory(FHost& h, std::string_view p) {
    Reader r(p);
    if (!r.u32()) return;
    auto n = r.u16();
    if (!n) return;
    h.dir.reset(*n);
    for (size_t i = 0; i < *n; i++) {
        auto name = r.str16();
        auto scale = name ? r.u32() : std::nullopt;
        if (!name || !scale) {
            h.dir.truncate(i);
            break;
        }
        h.dir.set(i, *name, *scale);
    }
    h.dir.index();
}

}  // namespace

namespace {

// The busiest process, from a `p` answer of one row.
void on_top(FHost& h, std::string_view payload) {
    procs::Header hdr;
    auto rows = procs::parse(payload, hdr, 1);
    if (rows.empty()) {
        h.top_name.clear();
        return;
    }
    // Zig copies ucut(name, 32) into a 32-byte buffer: also cut to 32 bytes
    h.top_name = std::string(utf8_prefix(ucut(rows[0].name, 32), 32));
    h.top_cpu = rows[0].cpu;
}

}  // namespace

void Fleet::on_live(FHost& h, std::string_view p) {
    Reader r(p);
    auto t = r.i64();
    auto n = t ? r.u16() : std::nullopt;
    if (!n) return;
    for (size_t i = 0; i < *n; i++) {
        auto v = r.i32();
        if (!v) return;
        if (i < h.dir.size()) h.dir.vals[i] = *v == kNone32 ? kMissing : *v;
    }
    h.last_t = *t;
    h.have = true;
    h.live_seen = true;
    Fleet::push_hist(h);
}

std::string FHost::label() const { return masked(1, "host ", idx + 1, info.get("host").value_or(name)); }

Fleet::Fleet(std::span<const HostCfg> hs) {
    size_t n = minz(hs.size(), kMaxHosts);
    hosts.resize(n);
    for (size_t i = 0; i < n; i++) {
        hosts[i].name = hs[i].name;
        hosts[i].addr = hs[i].addr;
        hosts[i].idx = i;
    }
    extra = hs.size() - n;
}

void Fleet::open() {
    is_open = true;
    for (FHost& h : hosts) {
        h.backoff_ms = 0;
        h.reconnect_at_ns = 0;
        if (!h.conn && !h.pend && !h.res && !h.dup) start_connect(*this, h);
    }
}

void Fleet::close() {
    is_open = false;
    for (FHost& h : hosts) {
        h.conn.reset();
        h.pend.reset();
        h.res.reset();  // abandoned: its thread frees it
        h.reconnect_at_ns = 0;
        h.state = FState::Idle;
    }
}

size_t Fleet::fds(std::span<PollFd> out) {
    fd_n_ = 0;
    if (!is_open) return 0;
    for (size_t i = 0; i < hosts.size(); i++) {
        if (fd_n_ == out.size() || fd_n_ == kMaxHosts) break;
        FHost& h = hosts[i];
#if VITALS_WINDOWS
        if (h.conn) out[fd_n_] = PollFd{static_cast<SOCKET>(h.conn->fd()), POLLIN, 0};
        else if (h.pend) out[fd_n_] = PollFd{static_cast<SOCKET>(h.pend.get()), POLLOUT, 0};
#else
        if (h.conn) out[fd_n_] = PollFd{h.conn->fd(), POLLIN, 0};
        else if (h.pend) out[fd_n_] = PollFd{h.pend.get(), POLLOUT, 0};
#endif
        else continue;
        fd_host_[fd_n_] = i;
        fd_n_++;
    }
    return fd_n_;
}

void Fleet::push_hist(FHost& h) {
    Look l = Look::dir(h.dir);
    h.h_cpu.push(h.dir.get("cpu"));
    auto gd = gpus_of(h.info);
    for (size_t i = 0; i < FHost::kGpuRows; i++)
        h.h_gpu[i].push(i < gd.size() ? h.dir.get(fmtc(32, "{}.u", gd[i].prefix)) : std::nullopt);
    h.h_ram.push(ram_pct(l));
    h.h_watts.push(power_of(h.info, l).total);
}

// Hide every host that reports the same name as an earlier, visible one.
// Run over all hosts after each info frame, so the earlier entry wins
// whichever host answers first (Zig markDups).
void Fleet::mark_dups() {
    for (size_t i = 0; i < hosts.size(); i++) {
        FHost& h = hosts[i];
        if (h.dup) continue;
        auto name = h.info.get("host");
        if (!name) continue;
        for (size_t j = 0; j < i; j++) {
            const FHost& o = hosts[j];
            if (o.dup) continue;
            auto on = o.info.get("host");
            if (!on || *on != *name) continue;
            // hidden for good: drop its connection, and a reconnect in
            // progress (its info is kept from the last connection)
            h.dup = true;
            h.conn.reset();
            h.pend.reset();
            h.res.reset();  // a lookup in flight is abandoned (its thread frees it)
            h.reconnect_at_ns = 0;
            h.state = FState::Idle;
            break;
        }
    }
}

void Fleet::drain(FHost& h) {
    while (h.conn) {
        auto fr = h.conn->poll();
        if (!fr) break;
        switch (fr->type) {
        case 'D':
            on_directory(h, fr->payload);
            if (!h.prefilled) prefill(h);
            break;
        case 'L': on_live(h, fr->payload); break;
        case 'R': on_result(h, fr->payload); break;
        case 'P': on_top(h, fr->payload); break;
        case 'I': {
            h.info.set(fr->payload);
            // remote value: clamped (Zig 4b59f09 panicked on huge values)
            if (OptD iv = h.info.num("interval")) h.interval_s = *iv >= 3600 ? 3600 : *iv < 1 ? 1 : static_cast<uint32_t>(*iv);
            mark_dups();
            // a duplicate's connection is closed
            if (!h.conn) return;
            break;
        }
        default: break;
        }
    }
}

bool Fleet::handle(std::span<const PollFd> pfds) {
    bool changed = false;
    for (size_t k = 0; k < pfds.size() && k < fd_n_; k++) {
        if (pfds[k].revents == 0) continue;
        FHost& h = hosts[fd_host_[k]];
        changed = true;
#if VITALS_WINDOWS
        if (h.pend && pfds[k].fd == static_cast<SOCKET>(h.pend.get())) {
            int err = 0;
            int elen = sizeof err;
            getsockopt(static_cast<SOCKET>(h.pend.get()), SOL_SOCKET, SO_ERROR, reinterpret_cast<char*>(&err), &elen);
            if (err != 0 || (pfds[k].revents & (POLLERR | POLLHUP | POLLNVAL))) {
                pend_failed(h);
                continue;
            }
            SockFd fd = std::move(h.pend);
            sock_set_nonblock(fd.get(), false);
            established(h, std::move(fd));
            continue;
        }
#else
        if (h.pend && pfds[k].fd == h.pend.get()) {
            int err = 0;
            socklen_t elen = sizeof err;
            getsockopt(h.pend.get(), SOL_SOCKET, SO_ERROR, &err, &elen);
            if (err != 0 || (pfds[k].revents & (POLLERR | POLLHUP | POLLNVAL))) {
                pend_failed(h);
                continue;
            }
            SockFd fd = std::move(h.pend);
            fcntl(fd.get(), F_SETFL, fcntl(fd.get(), F_GETFL) & ~O_NONBLOCK);
            established(h, std::move(fd));
            continue;
        }
#endif
        if (h.conn) {
            Fill r = h.conn->fill(0);
            if (r == Fill::Eof || (r == Fill::Error && (pfds[k].revents & (POLLHUP | POLLERR)))) {
                lost(h);
                continue;
            }
            if (r == Fill::Data) {
                h.last_frame_ns = mono_ns();
                drain(h);
                if (h.conn && h.conn->corrupt()) lost(h);
            }
        }
    }
    return changed;
}

bool Fleet::tick() {
    if (!is_open) return false;
    uint64_t now = mono_ns();
    bool changed = false;
    for (FHost& h : hosts) {
        if (h.dup) continue;
        if (h.res) {
            take_resolve(h);
            if (!h.res) {
                changed = true;
            } else if (now >= h.pend_until_ns) {
                failed(h);  // a lookup that does not finish
                changed = true;
            }
        }
        if (h.pend && now >= h.pend_until_ns) {
            pend_failed(h);
            changed = true;
        }
        if (h.conn && h.have && !h.info.get("procs").value_or("").empty() && subz(now, h.top_req_ns) >= 5000000000ull) {
            h.top_req_ns = now;
            static constexpr char req[8] = {4, 0, 0, 0, 'p', 0, 1, 0};  // cpu, n = 1
            (void)h.conn->send(std::string_view(req, sizeof req));
        }
        if (h.conn) {
            uint64_t quiet = std::max<uint64_t>(3ull * h.interval_s * 1000000000ull, 10000000000ull);
            if (now > h.last_frame_ns && now - h.last_frame_ns > quiet) {
                lost(h);
                changed = true;
            }
        }
        if (!h.conn && !h.pend && !h.res && h.reconnect_at_ns != 0 && now >= h.reconnect_at_ns) {
            h.reconnect_at_ns = 0;
            start_connect(*this, h);
            changed = true;
        }
    }
    return changed;
}

int Fleet::timeout_ms() const {
    if (!is_open) return 1000;
    uint64_t now = mono_ns();
    uint64_t t = 1000ull * 1000000ull;
    for (const FHost& h : hosts) {
        if (h.reconnect_at_ns != 0) t = std::min(t, h.reconnect_at_ns > now ? h.reconnect_at_ns - now : 0);
        if (h.pend) t = std::min(t, h.pend_until_ns > now ? h.pend_until_ns - now : 0);
        // a lookup is checked for its answer every 50 ms
        if (h.res) t = std::min<uint64_t>(t, 50000000ull);
    }
    return static_cast<int>(t / 1000000ull + 1);
}

void Fleet::gather(uint64_t ms) {
    uint64_t until = mono_ns() + ms * 1000000ull;
    std::array<PollFd, kMaxHosts> pfds{};
    while (mono_ns() < until) {
        bool done = true, resolving = false;
        for (FHost& h : hosts) {
            if (!h.dup && !(h.live_seen && h.filled) && h.state != FState::Down) done = false;
            if (h.res) {
                take_resolve(h);
                resolving = resolving || h.res != nullptr;
            }
        }
        if (done) break;
        size_t n = fds(pfds);
        if (n == 0 && !resolving) break;
#if VITALS_WINDOWS
        if (n == 0) {
            sleep_ms(resolving ? 20 : 100);
        } else {
            ::WSAPoll(pfds.data(), static_cast<ULONG>(n), resolving ? 20 : 100);
            handle(std::span(pfds).first(n));
        }
#else
        ::poll(pfds.data(), static_cast<nfds_t>(n), resolving ? 20 : 100);
        handle(std::span(pfds).first(n));
#endif
        // only pending-connect timeouts here: no reconnects in a dump
        uint64_t now = mono_ns();
        for (FHost& h : hosts)
            if (h.pend && now >= h.pend_until_ns) pend_failed(h);
    }
}

// ------------------------------------------------------------ drawing

namespace {

const Theme& T() { return btheme::cur; }
Style st(Ink k) { return Style::ink(k); }
Style title_st() { return {T().title, 0, true, false}; }
Style hi_st() { return {T().hi_fg, 0, true, false}; }
Style gtext() { return st(T().graph_text); }
Style warn_st() { return st(T().available.e); }
Style pct_style(OptD p) {
    if (!p) return st(T().inactive_fg);
    return st(grad_at(T().cpu, *p / 100));
}
constexpr Style boldst{0, 0, true, false};
constexpr Style plain{};

struct FRect {
    size_t x = 0, y = 0, w = 0, h = 0;
};

struct FReg {
    Screen* s;
    FRect r;

    void put(size_t x, size_t y, uint32_t ch, Style sty) const {
        if (x >= r.w || y >= r.h) {
            s->clipped++;
            return;
        }
        s->put(r.x + x, r.y + y, ch, sty);
    }
    size_t text(size_t x, size_t y, std::string_view str, Style sty) const {
        if (str.empty()) return 0;
        if (x >= r.w || y >= r.h) {
            s->clipped++;
            return 0;
        }
        return s->text(r.x + x, r.y + y, str, sty, r.w - x);
    }
    void text_r(size_t end, size_t y, std::string_view str, Style sty) const {
        size_t n = ulen(str);
        if (n == 0 || n > end) return;
        text(end - n, y, str, sty);
    }
    [[nodiscard]] FReg sub(size_t x, size_t y, size_t w, size_t h) const {
        size_t cx = minz(x, r.w), cy = minz(y, r.h);
        return FReg{s, FRect{r.x + cx, r.y + cy, minz(w, r.w - cx), minz(h, r.h - cy)}};
    }
    void graph(size_t x, size_t y, size_t w, size_t h, const Src& src, const GOpts& o) const {
        if (w == 0 || h == 0) return;
        if (x + w > r.w || y + h > r.h) {
            s->clipped++;
            return;
        }
        graph_draw(*s, r.x + x, r.y + y, w, h, src, o);
    }
    void meter(size_t x, size_t w, OptD pct, const Grad& grad) const {
        if (w == 0) return;
        if (x + w > r.w || r.h == 0) {
            s->clipped++;
            return;
        }
        graph_meter(*s, r.x + x, r.y, w, pct, MOpts{grad, T().meter_bg, false});
    }
};

void frame(Screen& s, FRect r, Ink col) {
    FReg g{&s, r};
    if (r.w < 2 || r.h < 2) return;
    Style b = st(col);
    bool rd = btheme::opts.rounded;
    g.put(0, 0, rd ? 0x256D : 0x250C, b);
    g.put(r.w - 1, 0, rd ? 0x256E : 0x2510, b);
    g.put(0, r.h - 1, rd ? 0x2570 : 0x2514, b);
    g.put(r.w - 1, r.h - 1, rd ? 0x256F : 0x2518, b);
    for (size_t x = 1; x < r.w - 1; x++) {
        g.put(x, 0, 0x2500, b);
        g.put(x, r.h - 1, 0x2500, b);
    }
    for (size_t y = 1; y < r.h - 1; y++) {
        g.put(0, y, 0x2502, b);
        g.put(r.w - 1, y, 0x2502, b);
    }
}

struct Seg {
    std::string_view t;
    Style st;
};

size_t tag_width(std::initializer_list<Seg> segs) {
    size_t n = 2;
    for (const Seg& sg : segs) n += ulen(sg.t);
    return n;
}

size_t tag(Screen& s, FRect r, size_t x, size_t y, Ink col, std::initializer_list<Seg> segs) {
    size_t w = tag_width(segs);
    if (x < 1 || x + w + 1 > r.w || w == 2) return 0;
    FReg g{&s, r};
    bool bottom = y > 0;
    g.put(x, y, bottom ? 0x2518 : 0x2510, st(col));
    size_t cx = x + 1;
    for (const Seg& sg : segs) cx += g.text(cx, y, sg.t, sg.st);
    g.put(cx, y, bottom ? 0x2514 : 0x250C, st(col));
    return w;
}

size_t tag_r(Screen& s, FRect r, size_t end, size_t y, Ink col, std::initializer_list<Seg> segs) {
    size_t w = tag_width(segs);
    if (end < w + 1) return 0;
    return tag(s, r, end - w, y, col, segs);
}

void paint_theme(Screen& s) {
    Ink fg = T().main_fg, bgk = T().main_bg;
    for (size_t i = 0; i < s.w * s.h; i++) {
        Cell& c = s.back[i];
        if (ink_kind(c.st.fg) == kInkDefault) c.st.fg = fg;
        if (btheme::opts.background && ink_kind(c.st.bg) == kInkDefault) c.st.bg = bgk;
    }
}

Ink box_ink(size_t i) {
    switch (i % 4) {
    case 0: return T().cpu_box;
    case 1: return T().mem_box;
    case 2: return T().net_box;
    default: return T().proc_box;
    }
}

constexpr std::string_view kSuperscript[] = {"¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"};

std::string state_label(const FHost& h, bool& warn) {
    uint64_t now = mono_ns();
    warn = false;
    switch (h.state) {
    case FState::Live:
        if (h.have && h.live_seen) {
            uint64_t age = subz(now, h.last_frame_ns) / 1000000000ull;
            if (age > 2ull * h.interval_s) {
                warn = true;
                return std::format("{}s ago", age);
            }
            return "live";
        }
        if (h.have) {
            warn = true;
            return "reconnected · waiting…";
        }
        return "loading…";
    case FState::Connecting: return "connecting…";
    case FState::Idle: return h.have ? "paused" : "";
    case FState::Down: break;
    }
    uint64_t secs = std::max<uint64_t>((subz(h.reconnect_at_ns, now) + 1000000000ull - 1) / 1000000000ull, 1);
    warn = true;
    return h.have ? std::format("lost · retrying in {}s", secs) : std::format("unreachable, retrying in {}s", secs);
}

// "LBL ■■■■■■ 42% ⣀⣤⣶ right"
void meter_row(const FReg& g, std::string_view label, OptD pct, const Hist& hist, std::string_view right_in,
               const Grad& grad) {
    size_t w = g.r.w;
    size_t lw = maxz(ulen(label), 3) + 1;
    auto pcts = [&] { return pct ? fmtc(16, "{}%", zd(*pct, 0)) : std::string("n/a"); };
    if (w < lw + 5) {
        g.text(0, 0, label, boldst);
        g.text_r(w, 0, pcts(), pct_style(pct));
        return;
    }
    std::string_view right = right_in;
    if (w < lw + 5 + 4 + ulen(right) + 1) right = "";
    size_t rw = !right.empty() ? ulen(right) + 1 : 0;
    size_t room = w - lw - 5 - rw;
    size_t spark = room >= 24 ? room / 3 : 0;
    size_t mw = subz(room, spark > 0 ? spark + 1 : 0);
    g.text(0, 0, label, boldst);
    if (mw > 0) g.meter(lw, mw, pct, grad);
    g.text_r(lw + mw + 5, 0, pcts(), pct_style(pct));
    if (spark > 0) {
        GOpts o;
        o.top = 100;
        o.by_value = true;
        o.grad = grad;
        o.has_baseline = true;
        o.baseline = T().inactive_fg;
        g.graph(lw + mw + 6, 0, spark, 1, Src::hist(hist), o);
    }
    if (!right.empty()) g.text_r(w, 0, right, plain);
}

void ram_row(const FReg& g, const Dir& d) {
    OptD total_o = d.get("mem.total");
    if (!total_o) return;
    double total = *total_o;
    std::string_view comp_name = d.has("mem.comp") ? "mem.comp" : d.has("zram.mem") ? "zram.mem" : "";
    double v[4] = {d.get("mem.app").value_or(0), d.get("mem.wired").value_or(0),
                   !comp_name.empty() ? d.get(comp_name).value_or(0) : 0, 0};
    if (v[0] == 0 && v[1] == 0) v[0] = d.get("mem.used").value_or(0);
    double fr = d.get("mem.free").value_or(0);
    double rest = std::fmax(0, total - v[0] - v[1] - v[2] - fr);
    v[3] = std::fmin(d.get("mem.cache").value_or(rest), rest);
    double used = v[0] + v[1] + v[2];
    double pct = 100 * used / std::fmax(total, 1);
    size_t w = g.r.w;
    std::string right = fmtc(40, "{}/{}", human(used * 1048576), human(total * 1048576));
    if (w < 4 + 5 + 4 + ulen(right) + 1) right.clear();
    size_t rw = !right.empty() ? ulen(right) + 1 : 0;
    g.text(0, 0, "RAM", boldst);
    size_t bw = subz(w, 4 + 5 + rw);
    Ink u = T().used.e, c = T().cached.e;
    Ink inks[4] = {u, T().available.e,
                   ink_rgb(static_cast<uint8_t>((unsigned{ink_r(u)} + ink_r(c)) / 2),
                           static_cast<uint8_t>((unsigned{ink_g(u)} + ink_g(c)) / 2),
                           static_cast<uint8_t>((unsigned{ink_b(u)} + ink_b(c)) / 2)),
                   T().cached.m};
    if (bw > 0) {
        double acc = 0;
        size_t drawn = 0;
        for (size_t k = 0; k < 4; k++) {
            acc += v[k];
            auto upto = static_cast<size_t>(std::round(std::fmax(0, std::fmin(acc / total, 1)) * static_cast<double>(bw)));
            for (; drawn < upto; drawn++) g.put(4 + drawn, 0, 0x25A0, st(inks[k]));
        }
        for (; drawn < bw; drawn++) g.put(4 + drawn, 0, 0x25A0, st(T().meter_bg));
    }
    if (w >= 4 + bw + 5) g.text_r(4 + bw + 5, 0, fmtc(16, "{}%", zd(pct, 0)), pct_style(pct));
    if (!right.empty()) g.text_r(w, 0, right, plain);
}

void info_row(const FReg& g, const FHost& h) {
    const Dir& d = h.dir;
    std::vector<std::string> parts;
    double rx = 0, tx = 0;
    OptD disk, tmax;
    bool any_net = false;
    for (const std::string& name : d.names) {
        size_t nl = name.size();
        if (name.starts_with("n.")) {
            bool is_rx = name.ends_with(".rx");
            if (!is_rx && !name.ends_with(".tx")) continue;
            if (nl < 5) continue;  // Zig slices name[2 .. len-3] unchecked
            std::string kb = fmtc(64, "if.{}", std::string_view(name).substr(2, nl - 5));
            if (kb.empty()) continue;
            std::string_view kind = h.info.get(kb).value_or("");
            if (kind != "ether" && kind != "wifi") continue;
            OptD v = d.get(name);
            if (!v) continue;
            any_net = true;
            (is_rx ? rx : tx) += *v * 1024;
        } else if (name.starts_with("d.") && name.ends_with(".u")) {
            if (OptD u = d.get(name)) disk = std::fmax(disk.value_or(0), *u);
        } else if (name.starts_with("t.") || (nl > 3 && name[1] >= '0' && name[1] <= '9' && name.ends_with(".t"))) {
            OptD t = d.get(name);
            if (t && *t > 0 && *t < 150) tmax = std::fmax(tmax.value_or(0), *t);
        }
    }
    if (any_net) parts.push_back(fmtc(48, "▼{} ▲{}", human(rx, "/s"), human(tx, "/s")));
    if (disk) parts.push_back(fmtc(48, "disk {}%", zd(*disk, 0)));
    if (tmax) parts.push_back(fmtc(48, "max {}°C", zd(*tmax, 0)));
    if (OptD l = d.get("load1")) parts.push_back(fmtc(48, "load {}", zd(*l, 1)));
    // the busiest process (its name hidden at privacy 2)
    if (!h.top_name.empty() && h.top_cpu)
        parts.push_back(g_privacy >= 2 ? fmtc(48, "top {}%", zd(*h.top_cpu, 0))
                                       : fmtc(48, "top {} {}%", h.top_name, zd(*h.top_cpu, 0)));
    size_t x = 0;
    for (size_t i = 0; i < parts.size(); i++) {
        size_t sep = i > 0 ? 3 : 0;
        if (x + sep + ulen(parts[i]) > g.r.w) continue;
        if (i > 0 && x > 0) x += g.text(x, 0, " · ", gtext());
        x += g.text(x, 0, parts[i], plain);
    }
}

void body(const FReg& in, const FHost& h) {
    const Dir& d = h.dir;
    auto gd = gpus_of(h.info);
    size_t ng_all = gd.size();
    size_t H = in.r.h;
    bool has_ram = d.has("mem.total");
    size_t want_gpu = minz(ng_all, FHost::kGpuRows);
    size_t left = subz(H, 1);
    bool ram_on = has_ram && left > 0;
    if (ram_on) left--;
    bool info_on = left > 0;
    if (info_on) left--;
    want_gpu = minz(want_gpu, left);
    left -= want_gpu;
    size_t y = 0;
    if (left >= 2) {
        size_t gh = left, w = in.r.w;
        bool mirror = want_gpu > 0 && gh >= 4;
        size_t up_h = mirror ? gh - gh / 2 : gh;
        GOpts o;
        o.grad = T().cpu;
        in.graph(0, 0, w, up_h, Src::hist(h.h_cpu), o);
        if (mirror) {
            GOpts o2 = o;
            o2.down = true;
            in.graph(0, up_h, w, gh - up_h, Src::hist(h.h_gpu[0]), o2);
        }
        in.text(0, 0, "cpu", gtext());
        if (mirror) in.text(0, gh - 1, "gpu", gtext());
        y = gh;
    }
    {
        OptD t = d.get("t.cpu");
        std::string tb = t ? fmtc(24, "{}°C", zd(*t, 0)) : std::string();
        meter_row(in.sub(0, y, in.r.w, 1), "CPU", d.get("cpu"), h.h_cpu, tb, T().cpu);
        y++;
    }
    for (size_t gi = 0; gi < want_gpu; gi++) {
        const std::string& pre = gd[gi].prefix;
        bool amd = gd[gi].kind == GpuKind::Amd;
        OptD used = d.get(fmtc(32, "{}.{}", pre, amd ? "vram" : "mem"));
        OptD total = d.get(fmtc(32, "{}.{}", pre, amd ? "vramt" : "memt"));
        std::string rb;
        if (used && total && *total > 0) rb = fmtc(40, "{}/{}", human(*used * 1048576), human(*total * 1048576));
        std::string label = ng_all > 1 ? fmtc(8, "GPU{}", gi) : std::string("GPU");
        meter_row(in.sub(0, y, in.r.w, 1), label, d.get(fmtc(32, "{}.u", pre)), h.h_gpu[gi], rb, T().cpu);
        y++;
    }
    if (ram_on) {
        ram_row(in.sub(0, y, in.r.w, 1), d);
        y++;
    }
    if (info_on) info_row(in.sub(0, y, in.r.w, 1), h);
}

void host_box(Screen& s, FRect r, const FHost& h, size_t i) {
    if (r.w < 4 || r.h < 2) return;
    Ink col = box_ink(i);
    frame(s, r, col);
    std::string_view num = h.idx < 9 ? kSuperscript[h.idx] : "";
    std::string name = h.label();
    size_t x = 2;
    x += tag(s, r, x, 0, col, {{num, hi_st()}, {ucut(name, subz(r.w, 6)), title_st()}});
    bool warn = false;
    std::string sl = state_label(h, warn);
    OptD pw;
    if (h.have) pw = power_of(h.info, Look::dir(h.dir)).total;
    size_t end = r.w - 1;
    if (pw) {
        std::string t = fmtc(24, "↯{}", watts_str(*pw));
        if (end > x + ulen(t) + 4) end = subz(end, tag_r(s, r, end, 0, col, {{t, st(T().available.e)}}));
    }
    OptD bp = h.have ? h.dir.get("batt") : std::nullopt;
    if (bp) {
        bool charging = h.dir.get("ac").value_or(0) > 0;
        std::string_view sym = *bp >= 99.5 && charging ? "■" : charging ? "▲" : "▼";
        std::string bt = fmtc(24, "BAT{} {}%", sym, zd(*bp, 0));
        Style bst = *bp < 20 && !charging ? warn_st() : title_st();
        const size_t mw = 8;
        if (end > x + ulen(bt) + mw + 3 + 12) {
            size_t w = ulen(bt) + 1 + mw + 2;
            size_t bx = end - w;
            tag(s, r, bx, 0, col, {{bt, bst}});
            size_t mx = bx + 1 + ulen(bt);
            s.put(r.x + mx, r.y, ' ', plain);
            graph_meter(s, r.x + mx + 1, r.y, mw, bp, MOpts{T().cpu, T().meter_bg, true});
            s.put(r.x + mx + 1 + mw, r.y, 0x250C, st(col));
            end = bx;
        } else if (end > x + ulen(bt) + 4 + 12) {
            end = subz(end, tag_r(s, r, end, 0, col, {{bt, bst}}));
        }
    }
    if (!sl.empty() && end > x + ulen(sl) + 3) tag_r(s, r, end, 0, col, {{sl, warn ? warn_st() : gtext()}});
    if (auto model = h.info.get("cpu"); model && r.h > 2 && g_privacy < 2) {
        std::string_view mc = ucut(*model, subz(r.w, 8));
        if (ulen(mc) > 4) tag(s, r, 2, r.h - 1, col, {{mc, gtext()}});
    }
    FReg in = FReg{&s, r}.sub(1, 1, r.w - 2, r.h - 2);
    if (in.r.w == 0 || in.r.h == 0) return;
    if (!h.have) {
        std::string_view msg = !sl.empty() ? std::string_view(sl) : std::string_view("waiting…");
        std::string_view m = ucut(msg, in.r.w);
        in.text(subz(in.r.w, ulen(m)) / 2, in.r.h / 2, m, warn ? warn_st() : gtext());
        return;
    }
    body(in, h);
}

}  // namespace

Grid grid_for(size_t w, size_t h, size_t n, size_t scroll) {
    // columns: in a short pane (under 24 rows) the hosts sit side by side, as
    // many as get 32 columns each, like the host view's strip; otherwise two
    // on wide screens, or when one column would leave boxes shorter than
    // their content
    Grid g;
    g.footer = h >= 12;
    g.avail = g.footer ? h - 1 : h;
    if (n == 0) g.cols = 1;
    else if (h < 24) g.cols = std::clamp<size_t>(w / 32, 1, n);
    else g.cols = n >= 2 && (w >= 160 || (w >= 100 && g.avail / n < 6)) ? 2 : 1;
    g.rows = (n + g.cols - 1) / g.cols;
    g.vis = g.rows;
    if (g.rows > 0 && g.avail / g.rows < kCardMin) {
        // a short pane that scrolls gets a footer row for the "more" counts
        if (!g.footer && h >= 4) {
            g.footer = true;
            g.avail = h - 1;
        }
        g.vis = std::clamp<size_t>(g.avail / kCardMin, 1, g.rows);
    }
    g.first = minz(scroll, g.rows - g.vis);
    return g;
}

void Fleet::draw(Screen& s, std::string_view status, Hits* hits) {
    std::vector<const FHost*> vis;
    for (const FHost& h : hosts)
        if (!h.dup) vis.push_back(&h);
    const size_t nv = vis.size();
    const Grid g = grid_for(s.w, s.h, nv, scroll);
    grid = g;
    scroll = g.first;
    size_t y = 0;
    for (size_t vi = 0; vi < g.vis; vi++) {
        const size_t ri = g.first + vi;
        const size_t bh = g.row_h(vi);
        const size_t first = ri * g.cols;
        const size_t in_row = minz(g.cols, nv - first);
        size_t x = 0;
        for (size_t ci = 0; ci < in_row; ci++) {
            const size_t bw = s.w / in_row + (ci < s.w % in_row ? 1 : 0);
            const FHost& h = *vis[first + ci];
            host_box(s, FRect{x, y, bw, bh}, h, first + ci);
            if (hits != nullptr) hits->add(x, y, bw, bh, Act::h(h.idx));
            x += bw;
        }
        y += bh;
    }
    if (g.footer) {
        const size_t fy = s.h - 1;
        const size_t up = g.above(), down = g.below(nv);
        // only while there is something to scroll to; kept in view (the
        // other hints, or a status message, give way to them)
        const std::string ut = up > 0 ? fmtc(24, "▲ {} more", up) : std::string();
        const std::string dt = down > 0 ? fmtc(24, "▼ {} more", down) : std::string();
        const Hint more_up{ut, Act::n(Nav::PageUp)};
        const Hint more_down{dt, Act::n(Nav::PageDown)};
        if (!status.empty()) {
            const std::array<Hint, 3> segs = {{{status, std::nullopt, false, st(T().available.e)}, more_up, more_down}};
            hint_line(s, fy, s.w, segs, 1, hits);
        } else {
            const size_t nh = minz(hosts.size(), 9);
            const std::string nb = fmtc(24, "1-{} open a host", nh < 1 ? 1 : nh);
            const std::string hb = fmtc(24, "{} hosts", nv);
            // past kMaxHosts: counted, never shown
            const std::string mb = extra > 0 ? fmtc(32, "+{} not shown", extra) : std::string();
            const std::array<Hint, 7> segs = {{
                {"q quits"},
                {"f host view", Act::k('f')},
                {nb},
                {hb},
                {mb},
                more_up,
                more_down,
            }};
            hint_line(s, fy, s.w, segs, segs.size() - 2, hits);
        }
    }
    paint_theme(s);
}

}  // namespace vitals
