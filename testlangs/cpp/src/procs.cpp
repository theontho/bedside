#include "procs.hpp"

#include <dirent.h>
#include <fcntl.h>
#if !VITALS_WINDOWS
#include <poll.h>
#include <pwd.h>
#include <signal.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>
#endif

#include <algorithm>
#include <memory>
#include <charconv>
#include <cmath>
#include <utility>
#include <numeric>

#include "parse.hpp"

#if VITALS_WINDOWS
#include <windows.h>
#include <winternl.h>
#endif

#if VITALS_MACOS
#include <libproc.h>
#include <spawn.h>
#include <sys/sysctl.h>
#include <mach/mach_time.h>
#include <sys/proc_info.h>
#endif

namespace vitals::procs {

std::string_view key_name(Key k) {
    const auto i = static_cast<size_t>(k);
    return i < kKeyNames.size() ? kKeyNames[i] : "cpu";
}

std::optional<Key> key_from_name(std::string_view s) {
    for (size_t i = 0; i < kKeyNames.size(); i++)
        if (kKeyNames[i] == s) return static_cast<Key>(i);
    return std::nullopt;
}

void Proc::set_name(std::string_view s) { name = std::string(utf8_prefix(s, 32)); }

double Proc::rank(Key k) const {
    switch (k) {
    case Key::Mem: return mem ? static_cast<double>(*mem) : -1;
    case Key::Disk: return !rd && !wr ? -1 : rd.value_or(0) + wr.value_or(0);
    case Key::Net: return !rx && !tx ? -1 : rx.value_or(0) + tx.value_or(0);
    case Key::Energy: return watts ? static_cast<double>(*watts) : -1;
    default: return cpu ? static_cast<double>(*cpu) : -1;
    }
}

std::vector<uint32_t> top_n(std::span<const Proc> list, Key k, size_t n) {
    std::vector<uint32_t> idx(list.size());
    std::iota(idx.begin(), idx.end(), 0u);
    std::stable_sort(idx.begin(), idx.end(), [&](uint32_t a, uint32_t b) {
        const double ra = list[a].rank(k), rb = list[b].rank(k);
        if (ra != rb) return ra > rb;
        return list[a].pid < list[b].pid;
    });
    idx.resize(std::min(n, idx.size()));
    return idx;
}

namespace {

template <class T>
std::optional<T> parse_int(std::string_view s) {
    T v{};
    if (!s.empty() && s[0] == '+') s.remove_prefix(1);
    auto [p, ec] = std::from_chars(s.data(), s.data() + s.size(), v);
    if (ec != std::errc{} || p != s.data() + s.size() || s.empty()) return std::nullopt;
    return v;
}

uint64_t pu(std::string_view s) { return parse_int<uint64_t>(s).value_or(0); }

bool is_ctl(char ch) { return static_cast<unsigned char>(ch) < 0x20 || ch == 0x7f; }

}  // namespace

std::optional<StatFields> parse_stat(std::string_view text) {
    const size_t open = text.find('('), close = text.rfind(')');
    if (open == std::string_view::npos || close == std::string_view::npos) return std::nullopt;
    if (close < open || close + 2 > text.size()) return std::nullopt;
    std::string_view rest = text.substr(close + 1);
    std::array<std::string_view, 22> f;
    size_t n = 0;
    size_t i = 0;
    while (n < f.size()) {
        while (i < rest.size() && (rest[i] == ' ' || rest[i] == '\n')) i++;
        if (i >= rest.size()) break;
        const size_t j0 = i;
        while (i < rest.size() && rest[i] != ' ' && rest[i] != '\n') i++;
        f[n++] = rest.substr(j0, i - j0);
    }
    if (n < 22) return std::nullopt;
    StatFields st;
    st.comm = text.substr(open + 1, close - open - 1);
    st.state = f[0].empty() ? '?' : f[0][0];
    st.ppid = parse_int<int32_t>(f[1]).value_or(0);
    const uint64_t a = pu(f[11]), b = pu(f[12]);
    st.ticks = a + b < a ? UINT64_MAX : a + b;
    st.threads = static_cast<uint32_t>(std::min<uint64_t>(pu(f[17]), UINT32_MAX));
    st.start = pu(f[19]);
    st.rss_pages = pu(f[21]);
    return st;
}

std::optional<std::array<uint64_t, 2>> parse_io(std::string_view text) {
    std::optional<uint64_t> out[2];
    Split it(text, '\n');
    constexpr std::string_view keys[] = {"read_bytes:", "write_bytes:"};
    while (auto line = it.next()) {
        for (size_t i = 0; i < 2; i++)
            if (line->starts_with(keys[i])) out[i] = parse_int<uint64_t>(trim(line->substr(keys[i].size()), " \t"));
    }
    if (out[0] && out[1]) return std::array<uint64_t, 2>{*out[0], *out[1]};
    return std::nullopt;
}

std::optional<uint32_t> parse_status_uid(std::string_view text) {
    Split it(text, '\n');
    while (auto line = it.next()) {
        if (!line->starts_with("Uid:")) continue;
        Fields f(line->substr(4));
        auto t = f.next();
        if (!t) return std::nullopt;
        return parse_int<uint32_t>(*t);
    }
    return std::nullopt;
}

std::string cmdline(std::string_view raw, size_t max) {
    while (!raw.empty() && raw.back() == '\0') raw.remove_suffix(1);
    std::string out(raw.substr(0, std::min(raw.size(), max)));
    for (auto& ch : out)
        if (is_ctl(ch)) ch = ' ';
    return out;
}

std::string proc_args2(std::string_view raw, size_t max) {
    if (raw.size() < 4) return "";
    const int32_t argc = static_cast<int32_t>(le32(reinterpret_cast<const uint8_t*>(raw.data())));
    size_t i = 4;
    while (i < raw.size() && raw[i] != 0) i++;   // exec path
    while (i < raw.size() && raw[i] == 0) i++;   // padding
    std::string out;
    for (int32_t k = 0; k < argc && i < raw.size() && out.size() < max; k++) {
        if (k > 0) out += ' ';
        for (; i < raw.size() && raw[i] != 0 && out.size() < max; i++) out += is_ctl(raw[i]) ? ' ' : raw[i];
        i++;
    }
    return out;
}

std::optional<NetEntry> parse_nettop_line(std::string_view line) {
    Split it(line, ',');
    auto who = it.next();
    if (!who) return std::nullopt;
    const size_t dot = who->rfind('.');
    if (dot == std::string_view::npos) return std::nullopt;
    auto pid = parse_int<int32_t>(who->substr(dot + 1));
    if (!pid) return std::nullopt;
    auto a = it.next();
    if (!a) return std::nullopt;
    auto rx = parse_int<uint64_t>(*a);
    auto b = it.next();
    if (!rx || !b) return std::nullopt;
    auto tx = parse_int<uint64_t>(*b);
    if (!tx) return std::nullopt;
    return NetEntry{*pid, *rx, *tx};
}

// ---------------------------------------------------------------- wire format

double Row::rank(Key k) const {
    switch (k) {
    case Key::Mem: return mem.value_or(-1);
    case Key::Disk: return !rd && !wr ? -1 : rd.value_or(0) + wr.value_or(0);
    case Key::Net: return !rx && !tx ? -1 : rx.value_or(0) + tx.value_or(0);
    case Key::Energy: return watts.value_or(-1);
    default: return cpu.value_or(-1);
    }
}

namespace {
std::optional<double> opt_num(std::string_view s) {
    if (s.empty() || s == "-") return std::nullopt;
    auto v = parse_f64(s);
    if (!v || !std::isfinite(*v)) return std::nullopt;
    return v;
}
}  // namespace

std::vector<Row> parse(std::string_view text, Header& hdr, size_t max_rows) {
    hdr = Header{};
    Split it(text, '\n');
    while (auto line = it.next()) {
        if (line->empty()) break;
        const size_t eq = line->find('=');
        if (eq == std::string_view::npos) continue;
        const std::string_view k = line->substr(0, eq), v = line->substr(eq + 1);
        if (k == "sort") hdr.sort = key_from_name(v).value_or(Key::Cpu);
        else if (k == "keys") {
            Split ki(v, ',');
            while (auto nm = ki.next())
                if (auto kk = key_from_name(*nm)) hdr.keys[static_cast<size_t>(*kk)] = true;
        } else if (k == "energy") hdr.energy_est = v == "est";
        else if (k == "procs") hdr.procs = parse_int<size_t>(v).value_or(0);
        else if (k == "unreadable") hdr.unreadable = parse_int<size_t>(v).value_or(0);
        else if (k == "window") hdr.window = opt_num(v).value_or(0);
        else if (k == "interval") hdr.interval = opt_num(v).value_or(0);
    }
    std::vector<Row> rows;
    while (auto line = it.next()) {
        if (rows.size() == max_rows) break;
        if (line->empty()) continue;
        Split f(*line, '\t');
        Row r;
        auto pid = f.next();
        if (!pid) continue;
        auto p = parse_int<int32_t>(*pid);
        if (!p) continue;
        r.pid = *p;
        auto nx = [&]() { return f.next().value_or(std::string_view{}); };
        r.user = nx();
        r.cpu = opt_num(nx());
        r.mem = opt_num(nx());
        r.rd = opt_num(nx());
        r.wr = opt_num(nx());
        r.rx = opt_num(nx());
        r.tx = opt_num(nx());
        r.watts = opt_num(nx());
        r.name = nx();
        r.args = nx();
        rows.push_back(r);
    }
    return rows;
}

namespace {
void field(std::string& out, std::string_view s) {
    for (char ch : s) out += (ch == '\t' || ch == '\n' || ch == '\r') ? ' ' : ch;
}
void num(std::string& out, std::optional<double> v, int prec) {
    if (!v || !std::isfinite(*v)) {
        out += '-';
        return;
    }
    zfmt_to(out, *v, prec);
}
std::optional<double> wide(std::optional<float> v) {
    if (!v) return std::nullopt;
    return static_cast<double>(*v);
}
}  // namespace

void write_row(std::string& out, const Proc& p, std::string_view user, std::string_view args) {
    out += std::format("{}\t", p.pid);
    field(out, user);
    out += '\t';
    num(out, wide(p.cpu), 1);
    out += '\t';
    num(out, p.mem ? std::optional<double>(static_cast<double>(*p.mem)) : std::nullopt, 0);
    out += '\t';
    num(out, p.rd, 0);
    out += '\t';
    num(out, p.wr, 0);
    out += '\t';
    num(out, p.rx, 0);
    out += '\t';
    num(out, p.tx, 0);
    out += '\t';
    num(out, wide(p.watts), 3);
    out += '\t';
    field(out, p.name);
    out += '\t';
    field(out, args);
    out += '\n';
}

std::string_view Users::name(uint32_t uid) {
    auto it = map_.find(uid);
    if (it != map_.end()) return it->second;
    std::string v;
#if !VITALS_WINDOWS
    if (const struct passwd* pw = ::getpwuid(uid); pw && pw->pw_name) v = std::string(utf8_prefix(pw->pw_name, 23));
    else v = std::format("{}", uid);
#else
    v = std::format("{}", uid);
#endif
    return map_.emplace(uid, std::move(v)).first->second;
}

// ---------------------------------------------------------------- scanner

namespace {

#if VITALS_LINUX
// One pread at offset 0, for files the kernel generates whole on each read
// (/proc/<pid>/{stat,io,status}): it returns everything that fits in buf, so
// the extra pread that pread_into makes to see end of file would only return
// 0. Zig's sys.preadOnce.
std::optional<std::string_view> pread_once(int fd, char* buf, size_t cap) {
    for (;;) {
        const ssize_t r = ::pread(fd, buf, cap, 0);
        if (r >= 0) return std::string_view(buf, static_cast<size_t>(r));
        if (errno != EINTR) return std::nullopt;
    }
}

std::optional<std::string_view> pread_into(int fd, char* buf, size_t cap) {
    size_t n = 0;
    while (n < cap) {
        const ssize_t r = ::pread(fd, buf + n, cap - n, static_cast<off_t>(n));
        if (r < 0) {
            if (errno == EINTR) continue;
            return std::nullopt;
        }
        if (r == 0) break;
        n += static_cast<size_t>(r);
    }
    return std::string_view(buf, n);
}

// A file under /proc: `once` for files generated whole on each read (see
// pread_once); cmdline is read from the process's memory and reads to EOF.
std::optional<std::string_view> read_at(int dirfd, const std::string& path, char* buf, size_t cap, bool once) {
    if (dirfd < 0 || path.empty()) return std::nullopt;
    Fd fd(::openat(dirfd, path.c_str(), O_RDONLY | O_CLOEXEC));
    if (!fd) return std::nullopt;
    return once ? pread_once(fd.get(), buf, cap) : pread_into(fd.get(), buf, cap);
}
#endif

#if VITALS_MACOS
// Run a program (no shell, empty environment) and collect its stdout,
// waiting at most ms.
bool run_capture(const std::vector<const char*>& argv, std::string& out, uint64_t ms) {
    int p[2];
    if (::pipe(p) != 0) return false;
    Fd rd(p[0]), wr(p[1]);
    ::fcntl(rd.get(), F_SETFD, FD_CLOEXEC);
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    ScopeExit fa_done([&] { posix_spawn_file_actions_destroy(&fa); });
    posix_spawn_file_actions_adddup2(&fa, wr.get(), 1);
    posix_spawn_file_actions_addopen(&fa, 0, "/dev/null", O_RDWR, 0);
    posix_spawn_file_actions_addopen(&fa, 2, "/dev/null", O_RDWR, 0);
    std::vector<char*> av;
    for (auto a : argv) av.push_back(const_cast<char*>(a));
    av.push_back(nullptr);
    char* envp[] = {nullptr};
    pid_t pid = -1;
    if (::posix_spawn(&pid, argv[0], &fa, nullptr, av.data(), envp) != 0) return false;
    wr.reset();
    const uint64_t deadline = mono_ns() + ms * 1'000'000ULL;
    char buf[8192];
    for (;;) {
        const uint64_t now = mono_ns();
        if (now >= deadline) break;
        struct pollfd pfd{rd.get(), POLLIN, 0};
        if (::poll(&pfd, 1, static_cast<int>((deadline - now) / 1'000'000ULL + 1)) <= 0) break;
        const ssize_t n = ::read(rd.get(), buf, sizeof buf);
        if (n <= 0) break;
        out.append(buf, static_cast<size_t>(n));
        if (out.size() > (size_t{4} << 20)) break;
    }
    int st = 0;
    if (::waitpid(pid, &st, WNOHANG) == 0) {
        ::kill(pid, SIGKILL);
        ::waitpid(pid, &st, 0);
    }
    return true;
}
#endif

}  // namespace

void PowerMean::add(std::optional<double> w) {
    if (!w || !std::isfinite(*w)) return;
    sum += *w;
    n++;
}

std::optional<double> PowerMean::take(std::optional<double> fallback) {
    const std::optional<double> r = n > 0 ? std::optional<double>(sum / n) : fallback;
    *this = {};
    return r;
}

Scanner::Scanner() : Scanner(std::string("/proc")) {}

Scanner::Scanner(std::string root) : root_(std::move(root)) {
#if VITALS_LINUX
    proc_fd_ = Fd(::open(root_.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
    if (const long ps = ::sysconf(_SC_PAGESIZE); ps > 0) page_ = static_cast<uint64_t>(ps);
    // room for a stat fd per process: raise the soft limit toward the hard
    // one, and leave 512 for clients and collectors
    struct rlimit rl{};
    if (::getrlimit(RLIMIT_NOFILE, &rl) == 0) {
        const rlim_t want = std::min<rlim_t>(rl.rlim_max, 16384);
        if (rl.rlim_cur < want) {
            rl.rlim_cur = want;
            ::setrlimit(RLIMIT_NOFILE, &rl);
            ::getrlimit(RLIMIT_NOFILE, &rl);
        }
        const uint64_t cur = std::min<uint64_t>(rl.rlim_cur, 16384);
        fd_budget_ = cur > 512 ? cur - 512 : 0;
    }
#endif
#if VITALS_MACOS
    mach_timebase_info_data_t tb{};
    if (::mach_timebase_info(&tb) == 0 && tb.denom > 0) {
        tb_num_ = tb.numer;
        tb_den_ = tb.denom;
    }
    net_ok_ = ::access("/usr/bin/nettop", X_OK) == 0;
#endif
}

Scanner::~Scanner() {
    close_fds(prev_);
    close_fds(next_);
}

void Scanner::drop_fd(Fd& fd) {
    if (!fd) return;
    fd.reset();
    if (open_fds_ > 0) open_fds_--;
}

void Scanner::close_fds(Map& m) {
    for (auto& [pid, v] : m) {
        drop_fd(v.stat_fd);
        drop_fd(v.io_fd);
    }
}

#if VITALS_LINUX
// /proc/<pid>/io through the fd kept for the same process (old), else a
// fresh open. The fd is kept in `keep` (within the fd budget) only for a
// process seen before that used CPU, so idle processes do not each pin an
// open file. A kept fd that fails is retried by a fresh open. As Zig's
// Scanner.readIo.
std::optional<std::string_view> Scanner::read_io(Prev* old, std::string_view name, Fd& keep, char* buf, size_t cap) {
    if (old && old->io_fd) {
        Fd fd = std::move(old->io_fd);
        if (auto t = pread_once(fd.get(), buf, cap)) {
            keep = std::move(fd);
            return t;
        }
        drop_fd(fd);
    }
    char pb[48];
    const auto r = std::format_to_n(pb, sizeof pb - 1, "{}/io", name);
    if (static_cast<size_t>(r.size) >= sizeof pb - 1) return std::nullopt;
    *r.out = 0;
    Fd fd(::openat(proc_fd_.get(), pb, O_RDONLY | O_CLOEXEC));
    if (!fd) return std::nullopt;
    auto t = pread_once(fd.get(), buf, cap);
    if (!t) return std::nullopt;
    if (old && open_fds_ < fd_budget_) {
        keep = std::move(fd);
        open_fds_++;
    }
    return t;
}
#endif

void Scanner::reset() {
    close_fds(prev_);
    prev_.clear();
    last_ns_ = 0;
    window_s_ = 0;
}

std::array<bool, 5> Scanner::keys() const {
    std::array<bool, 5> k;
    k.fill(true);
    k[static_cast<size_t>(Key::Net)] = VITALS_MACOS && net_ok_;
    return k;
}

std::string Scanner::keys_text() const {
    std::string out;
    const auto k = keys();
    for (size_t i = 0; i < k.size(); i++) {
        if (!k[i]) continue;
        if (!out.empty()) out += ',';
        out += kKeyNames[i];
    }
    return out;
}

void Scanner::scan(uint64_t now_ns, std::optional<double> cpu_w) {
    const double dt = last_ns_ > 0 && now_ns > last_ns_ ? static_cast<double>(now_ns - last_ns_) / 1e9 : 0;
    list_.clear();
    next_.clear();
    unreadable_ = 0;
    if (VITALS_LINUX) scan_linux(dt, cpu_w);
    else scan_mac(dt);
    close_fds(prev_);  // processes that are gone
    std::swap(prev_, next_);
    window_s_ = dt;
    last_ns_ = now_ns;
    period_ns_ = next_period(period_ns_, list_.size() + unreadable_);
    if (VITALS_MACOS && now_ns < net_until_ns_ && now_ns - std::min(now_ns, net_last_ns_) >= 4'900'000'000ULL) sample_net(now_ns);
    if (VITALS_MACOS && !net_rates_.empty() && now_ns < net_until_ns_) {
        for (auto& p : list_) {
            if (auto it = net_rates_.find(p.pid); it != net_rates_.end()) {
                p.rx = it->second[0];
                p.tx = it->second[1];
            }
        }
    }
}

void Scanner::scan_linux(double dt, std::optional<double> cpu_w) {
#if VITALS_LINUX
    if (!proc_fd_) return;
    std::unique_ptr<DIR, int (*)(DIR*)> dir(::opendir(root_.c_str()), ::closedir);
    if (!dir) return;
    uint64_t total_dticks = 0;
    char buf[1024];
    while (const dirent* de = ::readdir(dir.get())) {
        const std::string_view name = de->d_name;
        if (name.empty() || name[0] < '0' || name[0] > '9') continue;
        auto pid_o = parse_int<int32_t>(name);
        if (!pid_o) continue;
        const int32_t pid = *pid_o;
        // the stat fd kept from the last scan (a read fails once its
        // process is gone, even if the pid was reused), else open it
        Fd fd;
        std::optional<std::string_view> text;
        auto oit = prev_.find(pid);
        if (oit != prev_.end() && oit->second.stat_fd) {
            fd = std::move(oit->second.stat_fd);
            text = pread_once(fd.get(), buf, sizeof buf);
            if (!text) {
                fd.reset();
                if (open_fds_ > 0) open_fds_--;
            }
        }
        if (!text) {
            char pb[48];
            const auto r = std::format_to_n(pb, sizeof pb - 1, "{}/stat", name);
            if (static_cast<size_t>(r.size) >= sizeof pb - 1) continue;
            *r.out = 0;
            fd = Fd(::openat(proc_fd_.get(), pb, O_RDONLY | O_CLOEXEC));
            if (!fd) continue;
            text = pread_once(fd.get(), buf, sizeof buf);
            if (!text || open_fds_ >= fd_budget_) fd.reset();
            else open_fds_++;
        }
        if (!text) continue;
        auto st = parse_stat(*text);
        if (!st) {
            if (fd) {
                fd.reset();
                if (open_fds_ > 0) open_fds_--;
            }
            continue;
        }
        Proc p;
        p.pid = pid;
        p.mem = st->rss_pages * page_;
        p.set_name(st->comm);
        Prev* old = oit != prev_.end() ? &oit->second : nullptr;
        const bool same = old && old->start == st->start;
        Prev np;
        np.start = st->start;
        np.cpu = st->ticks;
        np.stat_fd = std::move(fd);
        if (same && dt > 0) {
            const uint64_t dtk = st->ticks > old->cpu ? st->ticks - old->cpu : 0;
            total_dticks += dtk;
            p.cpu = static_cast<float>(static_cast<double>(dtk) / 100.0 / dt * 100);
        }
        // storage I/O: readable for our own processes only; a denied process
        // is not retried; an idle process keeps its counters
        const bool idle = same && st->ticks == old->cpu && !old->io_denied;
        if (idle) {
            np.rd = old->rd;
            np.wr = old->wr;
            np.io_denied = old->io_denied;
            np.io_fd = std::move(old->io_fd);
            if (dt > 0 && np.rd) {
                p.rd = 0;
                p.wr = 0;
            }
        } else if (!(same && old->io_denied)) {
            char ib[512];
            if (auto io_text = read_io(same ? old : nullptr, name, np.io_fd, ib, sizeof ib)) {
                if (auto io = parse_io(*io_text)) {
                    np.rd = (*io)[0];
                    np.wr = (*io)[1];
                    if (same && dt > 0 && old->rd && old->wr) {
                        p.rd = static_cast<double>((*io)[0] > *old->rd ? (*io)[0] - *old->rd : 0) / dt;
                        p.wr = static_cast<double>((*io)[1] > *old->wr ? (*io)[1] - *old->wr : 0) / dt;
                    }
                }
            } else {
                np.io_denied = true;
            }
        } else {
            np.io_denied = true;
        }
        auto [ins, ok] = next_.insert_or_assign(pid, std::move(np));
        (void)ins;
        (void)ok;
        list_.push_back(std::move(p));
    }
    // energy estimate: package power split by each process's CPU time
    if (cpu_w && total_dticks > 0 && dt > 0) {
        for (auto& p : list_) {
            auto o = prev_.find(p.pid);
            auto c = next_.find(p.pid);
            if (o == prev_.end() || c == next_.end() || o->second.start != c->second.start) continue;
            const uint64_t d = c->second.cpu > o->second.cpu ? c->second.cpu - o->second.cpu : 0;
            const double share = static_cast<double>(d) / static_cast<double>(total_dticks);
            p.watts = static_cast<float>(share * *cpu_w);
        }
    }
#else
    (void)dt;
    (void)cpu_w;
#endif
}

#if VITALS_MACOS
namespace {
// struct rusage_info_v6: a 16-byte UUID, then u64 fields; sized past every
// SDK's v6 so a newer kernel's longer struct never overruns it.
struct RusageV6 {
    uint8_t uuid[16];
    uint64_t f[80];
};

const std::vector<int>& list_all_pids(std::vector<int>& buf) {
    for (;;) {
        const int need = ::proc_listallpids(nullptr, 0);
        const size_t want = static_cast<size_t>(std::max(need, 64) + 64);
        if (buf.size() < want) buf.resize(want + want / 4);
        const int n = ::proc_listallpids(buf.data(), static_cast<int>(buf.size() * sizeof(int)));
        if (n <= 0) {
            buf.clear();
            return buf;
        }
        const auto k = static_cast<size_t>(n);
        if (k < buf.size()) {
            buf.resize(k);
            return buf;
        }
        buf.resize(buf.size() * 2);
    }
}
}  // namespace
#endif

void Scanner::scan_mac(double dt) {
#if VITALS_MACOS
    std::vector<int> pids = std::move(pids_);
    list_all_pids(pids);
    RusageV6 ri{};
    for (int pid : pids) {
        if (pid <= 0) continue;
        bool energy_ok = true;
        if (::proc_pid_rusage(pid, 6, reinterpret_cast<rusage_info_t*>(&ri)) != 0) {
            energy_ok = false;
            // macOS before 14 has no v6; once v6 worked a failure means no access
            if (v6_ok_ || ::proc_pid_rusage(pid, 4, reinterpret_cast<rusage_info_t*>(&ri)) != 0) {
                unreadable_++;
                continue;
            }
        }
        if (energy_ok) v6_ok_ = true;
        const uint64_t t = ri.f[0] + ri.f[1] < ri.f[0] ? UINT64_MAX : ri.f[0] + ri.f[1];
        const uint64_t cpu_ns = static_cast<uint64_t>(static_cast<unsigned __int128>(t) * tb_num_ / tb_den_);
        std::optional<uint64_t> energy;
        if (energy_ok && ri.f[40] > 0) energy = ri.f[40];
        else if (ri.f[31] > 0) energy = ri.f[31];
        Proc p;
        p.pid = pid;
        p.mem = ri.f[7];
        Prev np;
        np.start = ri.f[8];
        np.cpu = cpu_ns;
        np.rd = ri.f[16];
        np.wr = ri.f[17];
        np.energy = energy;
        if (auto o = prev_.find(pid); o != prev_.end() && o->second.start == np.start && dt > 0) {
            const Prev& old = o->second;
            auto sub = [](uint64_t a, uint64_t b) { return a > b ? a - b : 0; };
            p.cpu = static_cast<float>(static_cast<double>(sub(cpu_ns, old.cpu)) / 1e9 / dt * 100);
            p.rd = static_cast<double>(sub(*np.rd, old.rd.value_or(0))) / dt;
            p.wr = static_cast<double>(sub(*np.wr, old.wr.value_or(0))) / dt;
            if (energy && old.energy) p.watts = static_cast<float>(static_cast<double>(sub(*energy, *old.energy)) / 1e9 / dt);
        }
        next_.insert_or_assign(pid, std::move(np));
        list_.push_back(std::move(p));
    }
    pids_ = std::move(pids);
#elif VITALS_WINDOWS
    using NtQuerySysInfoFn = NTSTATUS(NTAPI*)(ULONG, PVOID, ULONG, PULONG);
    static NtQuerySysInfoFn fn = []() -> NtQuerySysInfoFn {
        HMODULE h = GetModuleHandleW(L"ntdll.dll");
        return h ? reinterpret_cast<NtQuerySysInfoFn>(reinterpret_cast<void*>(GetProcAddress(h, "NtQuerySystemInformation")))
                 : nullptr;
    }();
    if (!fn) return;
    struct WinProcInfo {
        ULONG NextEntryOffset;
        ULONG NumberOfThreads;
        LARGE_INTEGER WorkingSetPrivateSize;
        ULONG HardFaultCount;
        ULONG NumberOfThreadsHighWatermark;
        ULONGLONG CycleTime;
        LARGE_INTEGER CreateTime;
        LARGE_INTEGER UserTime;
        LARGE_INTEGER KernelTime;
        UNICODE_STRING ImageName;
        LONG BasePriority;
        ULONG Pad0;
        PVOID UniqueProcessId;
        PVOID InheritedFromUniqueProcessId;
        ULONG HandleCount;
        ULONG SessionId;
        ULONG_PTR UniqueProcessKey;
        SIZE_T PeakVirtualSize;
        SIZE_T VirtualSize;
        ULONG PageFaultCount;
        ULONG Pad1;
        SIZE_T PeakWorkingSetSize;
        SIZE_T WorkingSetSize;
        SIZE_T QuotaPeakPagedPoolUsage;
        SIZE_T QuotaPagedPoolUsage;
        SIZE_T QuotaPeakNonPagedPoolUsage;
        SIZE_T QuotaNonPagedPoolUsage;
        SIZE_T PagefileUsage;
        SIZE_T PeakPagefileUsage;
        SIZE_T PrivatePageCount;
        LARGE_INTEGER ReadOperationCount;
        LARGE_INTEGER WriteOperationCount;
        LARGE_INTEGER OtherOperationCount;
        LARGE_INTEGER ReadTransferCount;
        LARGE_INTEGER WriteTransferCount;
        LARGE_INTEGER OtherTransferCount;
    };
    std::vector<uint64_t> buf(64 * 1024, 0);
    ULONG ret = 0;
    bool ok = false;
    for (int attempt = 0; attempt < 5; attempt++) {
        NTSTATUS st = fn(5, buf.data(), static_cast<ULONG>(buf.size() * 8), &ret);
        if (st == static_cast<NTSTATUS>(0xC0000004L)) {
            size_t want = std::max<size_t>(ret, buf.size() * 8) * 5 / 4;
            buf.resize((want + 7) / 8, 0);
            continue;
        }
        ok = (st == 0);
        break;
    }
    if (!ok) return;
    const auto* base = reinterpret_cast<const uint8_t*>(buf.data());
    const size_t total = buf.size() * 8;
    size_t off = 0;
    while (off + sizeof(WinProcInfo) <= total) {
        const auto* e = reinterpret_cast<const WinProcInfo*>(base + off);
        auto pid = static_cast<int32_t>(reinterpret_cast<uintptr_t>(e->UniqueProcessId));
        if (pid > 0) {
            Proc p;
            p.pid = pid;
            if (e->ImageName.Buffer && e->ImageName.Length > 0) {
                int wlen = e->ImageName.Length / 2;
                int n = WideCharToMultiByte(CP_UTF8, 0, e->ImageName.Buffer, wlen, nullptr, 0, nullptr, nullptr);
                if (n > 0) {
                    std::string nm(static_cast<size_t>(n), '\0');
                    WideCharToMultiByte(CP_UTF8, 0, e->ImageName.Buffer, wlen, nm.data(), n, nullptr, nullptr);
                    p.set_name(nm);
                }
            }
            if (p.name.empty()) p.set_name("System");
            uint64_t mem = e->WorkingSetPrivateSize.QuadPart > 0
                               ? static_cast<uint64_t>(e->WorkingSetPrivateSize.QuadPart)
                               : static_cast<uint64_t>(e->WorkingSetSize);
            p.mem = mem;
            uint64_t cpu_ns =
                (static_cast<uint64_t>(e->UserTime.QuadPart) + static_cast<uint64_t>(e->KernelTime.QuadPart)) * 100ull;
            Prev np;
            np.start = static_cast<uint64_t>(e->CreateTime.QuadPart);
            np.cpu = cpu_ns;
            np.rd = static_cast<uint64_t>(e->ReadTransferCount.QuadPart);
            np.wr = static_cast<uint64_t>(e->WriteTransferCount.QuadPart);
            if (auto o = prev_.find(pid); o != prev_.end() && o->second.start == np.start && dt > 0) {
                const Prev& old = o->second;
                auto sub = [](uint64_t a, uint64_t b) { return a > b ? a - b : 0; };
                p.cpu = static_cast<float>(static_cast<double>(sub(cpu_ns, old.cpu)) / 1e9 / dt * 100.0);
                p.rd = static_cast<double>(sub(*np.rd, old.rd.value_or(0))) / dt;
                p.wr = static_cast<double>(sub(*np.wr, old.wr.value_or(0))) / dt;
            }
            next_.insert_or_assign(pid, std::move(np));
            list_.push_back(std::move(p));
        }
        if (e->NextEntryOffset == 0) break;
        off += e->NextEntryOffset;
    }
#else
    (void)dt;
#endif
}

void Scanner::sample_net(uint64_t now_ns) {
#if VITALS_MACOS
    if (!net_ok_) return;
    const double dt = net_last_ns_ > 0 ? static_cast<double>(now_ns - net_last_ns_) / 1e9 : 0;
    net_last_ns_ = now_ns;
    std::string out;
    if (!run_capture({"/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"}, out, 1500)) return;
    std::unordered_map<int32_t, std::array<uint64_t, 2>> cur;
    net_rates_.clear();
    Split it(out, '\n');
    while (auto line = it.next()) {
        auto e = parse_nettop_line(*line);
        if (!e) continue;
        cur[e->pid] = {e->rx, e->tx};
        if (dt > 0) {
            if (auto p = net_prev_.find(e->pid); p != net_prev_.end()) {
                auto sub = [](uint64_t a, uint64_t b) { return a > b ? a - b : 0; };
                net_rates_[e->pid] = {static_cast<double>(sub(e->rx, p->second[0])) / dt, static_cast<double>(sub(e->tx, p->second[1])) / dt};
            }
        }
    }
    net_prev_ = std::move(cur);
#else
    (void)now_ns;
#endif
}

void Scanner::want_net(uint64_t now_ns) {
    if (!VITALS_MACOS || !net_ok_) return;
    const bool was = now_ns < net_until_ns_;
    net_until_ns_ = now_ns + 10'000'000'000ULL;
    if (!was) {
        net_last_ns_ = 0;
        sample_net(now_ns);
    }
}

void Scanner::write(std::string& out, const Opts& o) {
    out += std::format("sort={}\nkeys={}\nenergy={}\nprocs={}\nunreadable={}\nwindow=", key_name(o.key), keys_text(),
                       energy_est_ ? "est" : "measured", list_.size() + unreadable_, unreadable_);
    zfmt_to(out, window_s_, 2);
    out += std::format("\ninterval={}\n\n", period_ns_ / 1'000'000'000ULL);
    const auto top = top_n(list_, o.key, std::min<size_t>(o.n, 500));
    for (uint32_t i : top) {
        Proc& p = list_[i];
        std::string_view user;
        std::string args;
#if VITALS_LINUX
        char sb[2048];
        if (auto t = read_at(proc_fd_.get(), std::format("{}/status", p.pid), sb, sizeof sb, true))
            if (auto uid = parse_status_uid(*t)) user = users_.name(*uid);
        if (o.args) {
            char cb[512];
            if (auto t = read_at(proc_fd_.get(), std::format("{}/cmdline", p.pid), cb, sizeof cb, false)) args = cmdline(*t);
        }
#endif
#if VITALS_MACOS
        char nb[64];
        const int k = ::proc_name(p.pid, nb, sizeof nb);
        if (k > 0) p.set_name(std::string_view(nb, static_cast<size_t>(k)));
        struct proc_bsdshortinfo si{};
        if (::proc_pidinfo(p.pid, PROC_PIDT_SHORTBSDINFO, 0, &si, sizeof si) == static_cast<int>(sizeof si)) {
            user = users_.name(si.pbsi_uid);
            if (p.name.empty()) p.set_name(std::string_view(si.pbsi_comm, ::strnlen(si.pbsi_comm, sizeof si.pbsi_comm)));
        }
        if (o.args) {
            // the argument area includes the environment: it can be far
            // over a page, and a short buffer fails the call
            if (args_buf_.empty()) args_buf_.resize(256 * 1024);
            size_t len = args_buf_.size();
            int mib[3] = {CTL_KERN, KERN_PROCARGS2, p.pid};
            if (::sysctl(mib, 3, args_buf_.data(), &len, nullptr, 0) == 0) args = proc_args2(std::string_view(args_buf_.data(), len));
        }
#endif
        write_row(out, p, user, args);
    }
}

}  // namespace vitals::procs
