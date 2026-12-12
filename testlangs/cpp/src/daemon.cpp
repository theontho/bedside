// vitals daemon: sample every interval, append to the store, serve the
// read-only API (docs/PROTOCOL.md) on a Unix socket and optional TCP
// listeners. Port of daemon.zig.
#include "daemon.hpp"

#include <csignal>
#include <fcntl.h>

#if VITALS_WINDOWS
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include "win_ipc.hpp"
#else
#include <netdb.h>
#include <poll.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>
#endif

#include "collect.hpp"
#include "db.hpp"
#include "jobs.hpp"
#include "plug.hpp"
#include "procs.hpp"
#include "proto.hpp"

namespace vitals {

// Every field comes from the socket or a TCP port: extreme times must not
// overflow, and the answer must fit in one frame rather than allocate
// without bound.
const char* check_query(int64_t start, int64_t stop, uint32_t step, std::span<const std::string_view> names) {
    if (!sane_time(start) || !sane_time(stop) || stop <= start) return "BadRange";
    const auto span = static_cast<uint64_t>(stop - start);
    const uint64_t st = std::max<uint32_t>(step, 1);
    if (span / st > 200000) return "BadRange";
    const uint64_t nb = span / st + (span % st != 0);
    // 'R' payload: type, start, step, nb, tier, count, then per series its
    // name, scale and 16 bytes per bucket
    uint64_t size = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for (auto nm : names) size += 2 + nm.size() + 4 + nb * 16;
    if (size > kMaxFrame) return "TooLarge";
    return nullptr;
}

// ------------------------------------------------------------------ clients

namespace daemon_detail {

bool add_client(std::vector<std::unique_ptr<Client>>& clients, SockFd fd, bool tcp, uint64_t now) {
    reap(clients);
    if (clients.size() >= kMaxClients) {
        // the longest-idle client without a subscription makes room
        size_t best = clients.size();
        for (size_t i = 0; i < clients.size(); i++) {
            if (clients[i]->subscribed) continue;
            if (best == clients.size() || clients[i]->active_ns < clients[best]->active_ns) best = i;
        }
        if (best == clients.size()) return false;  // fd closed by its destructor
        clients[best] = std::move(clients.back());
        clients.pop_back();
    }
#if !VITALS_WINDOWS
    ::fcntl(fd.get(), F_SETFD, FD_CLOEXEC);
#endif
    sock_set_nonblock(fd.get(), true);
    auto c = std::make_unique<Client>();
    c->fd = std::move(fd);
    c->tcp = tcp;
    c->active_ns = now;
    clients.push_back(std::move(c));
    return true;
}

void sweep_idle(std::vector<std::unique_ptr<Client>>& clients, uint64_t now) {
    for (auto& c : clients)
        if (!c->subscribed && now - std::min(now, c->active_ns) >= kIdleNs) c->dead = true;
}

void reap(std::vector<std::unique_ptr<Client>>& clients) {
    // swap-remove, as Zig: the order of clients is not meaningful
    for (size_t i = 0; i < clients.size();) {
        if (clients[i]->dead) {
            clients[i] = std::move(clients.back());
            clients.pop_back();
        } else {
            i++;
        }
    }
}

void flush_client(Client& c) {
    while (c.pending() > 0) {
#if VITALS_WINDOWS
        const size_t chunk = std::min<size_t>(c.pending(), 65536);
#else
        const size_t chunk = c.pending();
#endif
        const ssize_t n = sock_write(c.fd.get(), c.out.data() + c.out_pos, chunk);
        if (n < 0) {
            if (sock_would_block()) break;
            c.dead = true;
            return;
        }
        if (n > 0) c.active_ns = mono_ns();
        c.out_pos += static_cast<size_t>(n);
    }
    if (c.out_pos == c.out.size()) {
        c.out.clear();
        c.out_pos = 0;
    } else if (c.out_pos >= size_t{1} << 20) {
        c.out.erase(0, c.out_pos);
        c.out_pos = 0;
    }
    if (c.pending() > kMaxOutHard) c.dead = true;
}

void read_input(Client& c) {
    char buf[16384];
    while (c.pending() <= kMaxOut && c.in.size() < 4 + kMaxReq) {
        const size_t room = std::min(sizeof buf, 4 + kMaxReq - c.in.size());
        const ssize_t n = sock_read(c.fd.get(), buf, room);
        if (n == 0) {
            c.dead = true;
            return;
        }
        if (n < 0) {
            if (sock_would_block()) break;
            c.dead = true;
            return;
        }
        c.in.append(buf, static_cast<size_t>(n));
        // whole frames are taken out by next_frame between reads
        if (c.in.size() >= 4) {
            const uint32_t len = le32(c.in.data());
            if (len == 0 || len > kMaxReq) {
                c.dead = true;
                return;
            }
            if (c.in.size() >= 4 + size_t{len}) break;
        }
    }
}

std::optional<ReqFrame> next_frame(Client& c) {
    if (c.dead || c.pending() > kMaxOut || c.in.size() < 4) return std::nullopt;
    const uint32_t len = le32(c.in.data());
    if (len == 0 || len > kMaxReq) {
        c.dead = true;
        return std::nullopt;
    }
    if (c.in.size() < 4 + size_t{len}) return std::nullopt;
    return ReqFrame{c.in[4], std::string_view(c.in).substr(5, len - 1), 4 + size_t{len}};
}

void consume(Client& c, const ReqFrame& f) {
    c.in.erase(0, f.size);
    c.active_ns = mono_ns();
}

}  // namespace daemon_detail

namespace {

using namespace daemon_detail;

volatile std::sig_atomic_t g_stop = 0;

void on_signal(int) { g_stop = 1; }

#if VITALS_WINDOWS
BOOL WINAPI on_ctrl_event(DWORD) {
    g_stop = 1;
    return TRUE;
}
#endif

struct Listener {
    SockFd fd;
    bool tcp = false;
};

class Server {
public:
    Server() = default;
    Server(const Server&) = delete;
    Server& operator=(const Server&) = delete;
    ~Server() {
#if VITALS_WINDOWS
        pipe_srv_.stop();
#else
        if (!socket_path_.empty()) ::unlink(socket_path_.c_str());
#endif
    }

    // Error "AlreadyRunning" when another daemon answers there.
    Result<> listen_unix(const std::string& path) {
#if VITALS_WINDOWS
        auto srv = pipe_srv_.start(path);
        if (!srv) return std::unexpected(srv.error());
        add(std::move(*srv), false);
        return {};
#else
        if (proto_connect(path)) return fail("AlreadyRunning");
        ::unlink(path.c_str());
        if (auto slash = path.rfind('/'); slash != std::string::npos && slash > 0) (void)mkdirp(path.substr(0, slash));
        sockaddr_un sa{};
        sa.sun_family = AF_UNIX;
        if (path.size() >= sizeof sa.sun_path) return fail("NameTooLong");
        std::ranges::copy(path, sa.sun_path);
        SockFd fd(::socket(AF_UNIX, SOCK_STREAM, 0));
        if (!fd) return fail_errno("socket");
        if (::bind(fd.get(), reinterpret_cast<sockaddr*>(&sa), sizeof sa) != 0) return fail_errno("bind");
        ::chmod(path.c_str(), 0600);
        if (::listen(fd.get(), 16) != 0) return fail_errno("listen");
        add(std::move(fd), false);
        socket_path_ = path;
        return {};
#endif
    }

    Result<> listen_tcp(std::string_view addr) {
        sock_init();
        std::string_view host = addr, port = "7777";
        if (auto colon = addr.rfind(':'); colon != std::string_view::npos) {
            host = addr.substr(0, colon);
            port = addr.substr(colon + 1);
        }
        host = trim(host, "[]");
        addrinfo hints{};
        hints.ai_socktype = SOCK_STREAM;
        hints.ai_flags = AI_PASSIVE | AI_NUMERICHOST;
        addrinfo* res = nullptr;
        const std::string h(host), p(port);
        if (::getaddrinfo(h.c_str(), p.c_str(), &hints, &res) != 0 || !res) return fail("Resolve");
        ScopeExit free_res([&] { ::freeaddrinfo(res); });
        SockFd fd(::socket(res->ai_family, SOCK_STREAM, 0));
        if (!fd) return fail_errno("socket");
        int one = 1;
#if VITALS_WINDOWS
        ::setsockopt(static_cast<SOCKET>(fd.get()), SOL_SOCKET, SO_REUSEADDR, reinterpret_cast<const char*>(&one), sizeof one);
        if (::bind(static_cast<SOCKET>(fd.get()), res->ai_addr, static_cast<int>(res->ai_addrlen)) != 0) return fail("bind", ::WSAGetLastError());
        if (::listen(static_cast<SOCKET>(fd.get()), 16) != 0) return fail("listen", ::WSAGetLastError());
#else
        ::setsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
        if (::bind(fd.get(), res->ai_addr, res->ai_addrlen) != 0) return fail_errno("bind");
        if (::listen(fd.get(), 16) != 0) return fail_errno("listen");
#endif
        add(std::move(fd), true);
        return {};
    }

    void accept(size_t li) {
        for (;;) {
#if VITALS_WINDOWS
            SockFd fd(::accept(static_cast<SOCKET>(listeners[li].fd.get()), nullptr, nullptr));
#else
            SockFd fd(::accept(listeners[li].fd.get(), nullptr, nullptr));
#endif
            if (!fd) return;
            (void)add_client(clients, std::move(fd), listeners[li].tcp, mono_ns());
        }
    }

    void reap() { daemon_detail::reap(clients); }

    std::vector<Listener> listeners;
    std::vector<std::unique_ptr<Client>> clients;

private:
    void add(SockFd fd, bool tcp) {
#if !VITALS_WINDOWS
        ::fcntl(fd.get(), F_SETFD, FD_CLOEXEC);
#endif
        sock_set_nonblock(fd.get(), true);
        listeners.push_back({std::move(fd), tcp});
    }
#if VITALS_WINDOWS
    WinPipeServer pipe_srv_;
#else
    std::string socket_path_;
#endif
};

class Daemon {
public:
    Daemon(Config& cfg, Fd lock) : cfg_(cfg), db_(cfg.data_dir, cfg.tiers, reg_), lock_(std::move(lock)), host_(hostname_short()) {
        db_.sync_every_ns = uint64_t{cfg.fsync_seconds} * 1000000000ULL;
    }
    Registry& reg() { return reg_; }
    void attach(std::unique_ptr<Collector> col, std::unique_ptr<Plug> plug, std::unique_ptr<Tracker> jobs) {
        col_ = std::move(col);
        plug_ = std::move(plug);
        jobs_ = std::move(jobs);
    }
    const std::string& host() const { return host_; }
    Result<> run();
    void finish() {
        db_.sync();
        eprint("vitals: stopping after {} samples (avg {} us/sample)\n", ticks_, ticks_ ? sample_ns_total_ / ticks_ / 1000 : 0);
    }

private:
    void build_info();
    void write_directory(std::string& b);
    void write_live(std::string& b);
    std::optional<std::string> handle(Client& c, char ty, std::string_view payload);
    void read_client(Client& c);
    void answer(Client& c);
    void retry_listeners();
    void tick(int64_t t);
    std::optional<double> cpu_watts() const;
    void answer_procs(Client& c, std::string_view payload);

    Config& cfg_;
    Registry reg_;
    Db db_;
    Fd lock_;
    std::string host_;
    std::unique_ptr<Collector> col_;
    std::unique_ptr<Plug> plug_;
    std::unique_ptr<Tracker> jobs_;
    Sample sample_;
    Server server_;
    std::string info_;
    // process panel: scanned every tick while a client asked within 10 s
    procs::Scanner procs_;
    uint64_t procs_until_ns_ = 0;
    procs::PowerMean procs_w_;  // CPU package power over the current scan window (energy split)
    std::vector<std::string> pending_listen_;
    uint64_t last_info_ns_ = 0, ticks_ = 0, sample_ns_total_ = 0, last_listen_try_ns_ = 0;
};

void Daemon::build_info() {
    info_ = std::format("host={}\nversion={}\nproto={}\ninterval={}\nsource=daemon\n", host_, kVersion, kProtoVersion, cfg_.interval);
    col_->info(info_);
    if (cfg_.price_per_kwh) info_ += std::format("price_per_kwh={}\ncurrency={}\n", zfmt(*cfg_.price_per_kwh), cfg_.currency);
    info_ += std::format("baseline_watts={}\npsu_efficiency={}\n", zfmt(cfg_.baseline_watts), zfmt(cfg_.psu_efficiency));
    info_ += jobs_ ? "jobs=1\n" : "jobs=0\n";
    info_ += std::format("procs={}\n", procs_.keys_text());
}

// CPU package power for the Linux per-process energy estimate.
std::optional<double> Daemon::cpu_watts() const {
    for (std::string_view name : {"p.pkg", "p.apu.cpu"}) {
        auto id = reg_.find(name);
        if (!id) continue;
        if (auto v = sval(reg_, sample_, *id)) return v;
    }
    return std::nullopt;
}

// A cold start (nobody asked in the last 10 s) scans once and answers
// without rates (window=0); clients ask again a second later.
void Daemon::answer_procs(Client& c, std::string_view payload) {
    Reader r(payload);
    const uint8_t kraw = r.u8().value_or(0);
    const uint16_t n = r.u16().value_or(20);
    auto key = static_cast<procs::Key>(kraw);
    if (kraw >= procs::kKeyNames.size() || !procs_.keys()[kraw]) key = procs::Key::Cpu;
    const uint64_t now = mono_ns();
    if (key == procs::Key::Net) procs_.want_net(now);
    if (now >= procs_until_ns_ || procs_.last_ns() == 0) {
        procs_.reset();
        procs_w_ = {};
        procs_.scan(now, cpu_watts());
    } else if (procs_.due(now, 0)) {
        procs_.scan(now, procs_w_.take(cpu_watts()));  // a request before the next tick: fresh rates
    }
    procs_until_ns_ = mono_ns() + 10'000'000'000ULL;
    const bool args = cfg_.proc_args == "all" ? true : cfg_.proc_args == "none" ? false : !c.tcp;
    FrameBuilder f(c.out, 'P');
    procs_.write(c.out, procs::Opts{key, std::max<size_t>(n, 1), args});
}

void Daemon::write_directory(std::string& b) {
    FrameBuilder f(b, 'D');
    put_u32(b, reg_.generation());
    // u16 count: a registry inflated by a corrupt WAL is cut, not wrapped
    const size_t n = std::min<size_t>(reg_.size(), 65535);
    put_u16(b, static_cast<uint16_t>(n));
    for (size_t i = 0; i < n; i++) {
        put_str16(b, reg_[i].name);
        put_u32(b, reg_[i].scale);
    }
}

void Daemon::write_live(std::string& b) {
    FrameBuilder f(b, 'L');
    put_i64(b, sample_.t);
    const size_t n = std::min<size_t>(sample_.vals.size(), 65535);
    put_u16(b, static_cast<uint16_t>(n));
    for (size_t i = 0; i < n; i++) {
        const int64_t v = sample_.vals[i];
        put_i32(b, v == kMissing ? kNone32 : clamp32(v));
    }
}

// nullopt on success, else the error name sent back as an 'E' frame.
std::optional<std::string> Daemon::handle(Client& c, char ty, std::string_view payload) {
    Reader r(payload);
    switch (ty) {
    case 'i': {
        FrameBuilder f(c.out, 'I');
        c.out += info_;
        return std::nullopt;
    }
    case 's':
        c.subscribed = true;
        write_directory(c.out);
        c.dir_gen = reg_.generation();
        if (sample_.t != 0) write_live(c.out);
        return std::nullopt;
    case 'q': {
        auto start = r.i64();
        auto stop = r.i64();
        auto step32 = r.u32();
        auto n = r.u16();
        if (!start || !stop || !step32 || !n) return "Corrupt";
        const uint32_t step = std::max<uint32_t>(*step32, 1);
        std::vector<std::string_view> names;
        for (uint16_t i = 0; i < *n; i++) {
            auto nm = r.str16();
            if (!nm) return "Corrupt";
            names.push_back(*nm);
        }
        if (auto e = check_query(*start, *stop, step, names)) return e;
        encode_result(c.out, db_.query(names, *start, *stop, step));
        return std::nullopt;
    }
    case 'j': {
        const int64_t since = r.i64().value_or(0);
        FrameBuilder f(c.out, 'J');
        if (jobs_) jobs_->json(c.out, since);
        else c.out += R"({"live":[],"done":[]})";
        return std::nullopt;
    }
    case 'k': {
        auto key = r.str16();
        if (!key) return "Corrupt";
        if (!jobs_) return "NoJobs";
        auto res = jobs_->series(*key);
        if (!res) return "NotFound";
        encode_result(c.out, *res);
        return std::nullopt;
    }
    case 'p':
        answer_procs(c, payload);
        return std::nullopt;
    case 'n': {
        FrameBuilder f(c.out, 'N');
        c.out += std::format("t={}\n\n", sample_.t);
        col_->sensor_list(c.out, sample_);
        return std::nullopt;
    }
    default:
        return "UnknownRequest";
    }
}

void Daemon::read_client(Client& c) {
    while (!c.dead) {
        const size_t before = c.in.size();
        read_input(c);
        answer(c);
        // stop when the socket had nothing new or output is over the cap
        if (c.in.size() == before || c.pending() > kMaxOut) break;
    }
}

// Answer buffered requests while the client's unread output allows.
void Daemon::answer(Client& c) {
    while (auto f = next_frame(c)) {
        if (auto err = handle(c, f->type, f->payload)) {
            FrameBuilder fb(c.out, 'E');
            c.out += *err;
        }
        consume(c, *f);
    }
    flush_client(c);
}

void Daemon::retry_listeners() {
    for (size_t i = 0; i < pending_listen_.size();) {
        if (server_.listen_tcp(pending_listen_[i])) {
            eprint("vitals: now listening on {}\n", pending_listen_[i]);
            pending_listen_.erase(pending_listen_.begin() + static_cast<ptrdiff_t>(i));
        } else {
            i++;
        }
    }
}

void Daemon::tick(int64_t t) {
    const uint64_t t0 = mono_ns();
    sample_.reset(reg_.size(), t);
    if (auto rc = col_->sample(sample_); !rc) eprint("vitals: tick failed: {}\n", rc.error().msg);
    if (plug_) plug_->sample(sample_);
    if (jobs_) jobs_->tick(t, *col_);
    // processes: while asked, every 2 s, or 4 s on hosts with many
    // processes (procs::next_period; a scan reads a file or two per process)
    if (mono_ns() < procs_until_ns_) {
        procs_w_.add(cpu_watts());
        if (procs_.due(mono_ns(), 100'000'000ULL)) procs_.scan(mono_ns(), procs_w_.take(cpu_watts()));
    }
    // nobody is asking any more: drop the kept /proc fds and old readings
    if (mono_ns() >= procs_until_ns_ && procs_.last_ns() != 0) {
        procs_.reset();
        procs_w_ = {};
    }
    if (auto rc = db_.append(t, sample_.vals); !rc) eprint("vitals: tick failed: {}\n", rc.error().msg);
    sample_ns_total_ += mono_ns() - t0;
    ticks_++;
    if (!pending_listen_.empty() && mono_ns() - last_listen_try_ns_ >= 30'000'000'000ULL) {
        last_listen_try_ns_ = mono_ns();
        retry_listeners();
    }
    if (mono_ns() - last_info_ns_ > 60'000'000'000ULL) {
        build_info();
        last_info_ns_ = mono_ns();
    }
    for (auto& c : server_.clients) {
        if (!c->subscribed || c->dead) continue;
        // a subscriber that stopped reading
        if (c->pending() > kMaxOut) {
            c->dead = true;
            continue;
        }
        if (c->dir_gen != reg_.generation()) {
            write_directory(c->out);
            c->dir_gen = reg_.generation();
        }
        write_live(c->out);
        flush_client(*c);
    }
    server_.reap();
}

Result<> Daemon::run() {
    const int64_t now = now_s();
    if (auto rc = db_.recover(now); !rc) {
        eprint("vitals: WAL recovery failed: {}\n", rc.error().msg);
        return rc;
    }
    if (auto rc = server_.listen_unix(cfg_.socket); !rc) {
        eprint("vitals: cannot listen on {}: {}\n", cfg_.socket, rc.error().msg);
        if (rc.error().msg == "AlreadyRunning") return rc;
    }
    for (const auto& addr : cfg_.listen) {
        if (auto rc = server_.listen_tcp(addr); !rc) {
            eprint("vitals: cannot listen on {}: {}; retrying every 30 s\n", addr, rc.error().msg);
            pending_listen_.push_back(addr);
        }
    }
    last_listen_try_ns_ = mono_ns();
    // prime rate counters
    sample_.reset(reg_.size(), now);
    (void)col_->sample(sample_);
    build_info();
    last_info_ns_ = mono_ns();
    const int64_t iv = int64_t{cfg_.interval} * 1000000000LL;
    int64_t next_ns = div_floor(now_ns(), iv) * iv + iv;
#if VITALS_WINDOWS
    std::vector<WSAPOLLFD> pfds;
#else
    std::vector<pollfd> pfds;
#endif
    while (!daemon_stopping()) {
        const int64_t wait_ns = next_ns - now_ns();
        if (wait_ns <= 0) {
            tick(div_floor(next_ns, 1000000000LL));
            next_ns += iv;
            const int64_t behind = now_ns() - next_ns;
            if (behind > 0) next_ns += div_floor(behind, iv) * iv + iv;
            continue;
        }
        pfds.clear();
#if VITALS_WINDOWS
        for (const auto& l : server_.listeners) pfds.push_back({static_cast<SOCKET>(l.fd.get()), POLLIN, 0});
        for (const auto& c : server_.clients) {
            short ev = c->pending() > kMaxOut ? 0 : POLLIN;
            if (c->pending() > 0) ev |= POLLOUT;
            pfds.push_back({static_cast<SOCKET>(c->fd.get()), ev, 0});
        }
        const int ms = static_cast<int>(std::min<int64_t>(wait_ns / 1000000 + 1, 1000));
        int n = 0;
        if (pfds.empty()) {
            sleep_ms(static_cast<uint64_t>(std::max(ms, 1)));
        } else {
            n = ::WSAPoll(pfds.data(), static_cast<ULONG>(pfds.size()), ms);
        }
#else
        for (const auto& l : server_.listeners) pfds.push_back({l.fd.get(), POLLIN, 0});
        for (const auto& c : server_.clients) {
            // over the output cap: only write until the client catches up
            short ev = c->pending() > kMaxOut ? 0 : POLLIN;
            if (c->pending() > 0) ev |= POLLOUT;
            pfds.push_back({c->fd.get(), ev, 0});
        }
        const int ms = static_cast<int>(std::min<int64_t>(wait_ns / 1000000 + 1, 1000));
        const int n = ::poll(pfds.data(), static_cast<nfds_t>(pfds.size()), ms);
#endif
        sweep_idle(server_.clients, mono_ns());
        if (n <= 0) {
            server_.reap();
            continue;
        }
        const size_t nl = server_.listeners.size();
        const size_t ncl = pfds.size() - nl;
        // clients first: accepting may evict one and reorder the list
        for (size_t i = 0; i < ncl; i++) {
            Client& c = *server_.clients[i];
            const short rev = pfds[nl + i].revents;
            if (rev & (POLLIN | POLLHUP | POLLERR)) read_client(c);
            if (rev & POLLOUT) {
                flush_client(c);
                // requests held back by the output cap
                answer(c);
            }
            // the peer is gone while output is held back: nothing to read
            if ((rev & (POLLHUP | POLLERR)) && c.pending() > kMaxOut) c.dead = true;
        }
        server_.reap();
        for (size_t i = 0; i < nl; i++)
            if (pfds[i].revents & POLLIN) server_.accept(i);
    }
    db_.sync();
    return {};
}

}  // namespace

void install_signals() {
#if VITALS_WINDOWS
    ::SetConsoleCtrlHandler(on_ctrl_event, TRUE);
    std::signal(SIGTERM, on_signal);
    std::signal(SIGINT, on_signal);
#else
    struct sigaction act{};
    act.sa_handler = on_signal;
    ::sigaction(SIGTERM, &act, nullptr);
    ::sigaction(SIGINT, &act, nullptr);
    ::signal(SIGPIPE, SIG_IGN);
#endif
}

bool daemon_stopping() { return g_stop != 0; }

int daemon_main(Config& cfg) {
    install_signals();
    if (auto rc = mkdirp(cfg.data_dir); !rc) {
        eprint("vitals: {}\n", rc.error().msg);
        return 1;
    }
    Fd lock = open_fd(cfg.data_dir + "/lock", O_RDWR | O_CREAT, 0600);
    if (!lock || !lock_file_nb(lock.get())) {
        eprint("vitals: another daemon already uses {}\n", cfg.data_dir);
        return 1;
    }
    Daemon d(cfg, std::move(lock));
    auto col = make_collector(d.reg());
    if (!col) {
        eprint("vitals: collector: {}\n", col.error().msg);
        return 1;
    }
    Collector& colr = **col;
    std::unique_ptr<Plug> plug;
    if (!cfg.plug.url.empty()) plug = Plug::make(cfg.plug, d.reg());
    std::unique_ptr<Tracker> jobs;
    if (cfg.jobs) jobs = make_tracker(cfg, colr);
    d.attach(std::move(*col), std::move(plug), std::move(jobs));
    eprint("vitals: daemon on {}: {} series, data in {}, socket {}\n", d.host(), d.reg().size(), cfg.data_dir, cfg.socket);
    auto rc = d.run();
    if (rc) d.finish();
    return rc ? 0 : 1;
}

}  // namespace vitals
