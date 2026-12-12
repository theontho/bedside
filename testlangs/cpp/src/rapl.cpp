#include "rapl.hpp"

#if VITALS_WINDOWS

namespace vitals {

uint64_t rapl_delta(uint64_t prev, uint64_t cur, uint64_t max) {
    if (cur >= prev) return cur - prev;
    if (max == 0 || prev > max) return 0;
    const uint64_t d = max - prev;
    return cur > UINT64_MAX - d ? UINT64_MAX : cur + d;
}

Rapl::~Rapl() = default;
void Rapl::init() {}
std::array<std::optional<double>, 2> Rapl::watts(uint64_t) { return {}; }
bool Rapl::try_helper(const std::string&) { return false; }

}  // namespace vitals

#else

#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <sys/wait.h>
#include <unistd.h>

namespace vitals {

namespace {

constexpr const char* kZoneE[2] = {"/sys/class/powercap/intel-rapl:0/energy_uj",
                                   "/sys/class/powercap/intel-rapl:0:0/energy_uj"};
constexpr const char* kZoneM[2] = {"/sys/class/powercap/intel-rapl:0/max_energy_range_uj",
                                   "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"};
constexpr size_t kLineMax = 128;  // as Zig's line buffer

std::optional<uint64_t> pread_num(int fd) {
    char b[32];
    ssize_t n;
    do n = ::pread(fd, b, sizeof b, 0);
    while (n < 0 && errno == EINTR);
    if (n < 0) return std::nullopt;
    return parse_u64(trim(std::string_view(b, static_cast<size_t>(n)), " \n"));
}

}  // namespace

uint64_t rapl_delta(uint64_t prev, uint64_t cur, uint64_t max) {
    // as Zig's parse.wrapDelta: a counter that went down wrapped once, unless
    // the range is unknown or prev lies above the stated maximum (unknown: 0)
    if (cur >= prev) return cur - prev;
    if (max == 0 || prev > max) return 0;
    const uint64_t d = max - prev;
    return cur > UINT64_MAX - d ? UINT64_MAX : cur + d;
}

Rapl::~Rapl() {
    if (mode_ == Mode::Helper) stop_helper();
}

void Rapl::init() {
    if (!path_exists(kZoneE[0])) {
        problem_ = "no RAPL powercap zone";
        return;
    }
    for (int i = 0; i < 2; i++)
        if (auto s = read_small(kZoneM[i], 32)) max_[i] = parse_u64(*s).value_or(0);
    Fd fd = open_fd(kZoneE[0], O_RDONLY);
    if (fd) {
        char tmp[32];
        if (::pread(fd.get(), tmp, sizeof tmp, 0) >= 0) {
            fds_[0] = std::move(fd);
            fds_[1] = open_fd(kZoneE[1], O_RDONLY);
            mode_ = Mode::Direct;
            return;
        }
    }
    spawn_helper();
}

void Rapl::spawn_helper() {
    std::string cand[2];
    int nc = 0;
#if VITALS_LINUX
    char self[4096];
    ssize_t n = ::readlink("/proc/self/exe", self, sizeof self - 1);
    if (n > 0) {
        std::string_view exe(self, static_cast<size_t>(n));
        if (auto slash = exe.rfind('/'); slash != std::string_view::npos)
            cand[nc++] = std::string(exe.substr(0, slash)) + "/vitals-rapl";
    }
#endif
    cand[nc++] = "/usr/local/bin/vitals-rapl";
    for (int i = 0; i < nc; i++) {
        if (::access(cand[i].c_str(), X_OK) != 0) continue;
        if (try_helper(cand[i])) return;
    }
    problem_ = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)";
}

bool Rapl::try_helper(const std::string& path) {
    int p_in[2], p_out[2];
    if (::pipe(p_in) != 0) return false;
    Fd in_r(p_in[0]), in_w(p_in[1]);
    if (::pipe(p_out) != 0) return false;
    Fd out_r(p_out[0]), out_w(p_out[1]);
    // every pipe end is close-on-exec; dup2 gives the child plain copies on 0 and 1
    for (int fd : {p_in[0], p_in[1], p_out[0], p_out[1]}) ::fcntl(fd, F_SETFD, FD_CLOEXEC);
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    ScopeExit destroy_fa([&] { posix_spawn_file_actions_destroy(&fa); });
    posix_spawn_file_actions_adddup2(&fa, in_r.get(), 0);
    posix_spawn_file_actions_adddup2(&fa, out_w.get(), 1);
    posix_spawn_file_actions_addopen(&fa, 2, "/dev/null", O_WRONLY, 0);
    std::string argv0 = path;
    char* argv[] = {argv0.data(), nullptr};
    char* envp[] = {nullptr};
    pid_t pid = -1;
    if (::posix_spawn(&pid, path.c_str(), &fa, nullptr, argv, envp) != 0) return false;
    pid_ = pid;
    to_ = std::move(in_w);
    from_ = std::move(out_r);
    pending_.clear();
    auto first = read_line();
    if (!first || !parse_u64(*first)) {
        stop_helper();
        return false;
    }
    // probe the extended request; a legacy helper answers with one number
    auto resp = request();
    if (!resp) {
        stop_helper();
        return false;
    }
    Fields f(*resp);
    size_t count = 0;
    while (f.next()) count++;
    legacy_ = count < 4;
    mode_ = Mode::Helper;
    return true;
}

// One line from the helper, waiting at most 500 ms per read, trimmed of " \r".
std::optional<std::string> Rapl::read_line() {
    for (;;) {
        if (auto nl = pending_.find('\n'); nl != std::string::npos) {
            std::string line(trim(std::string_view(pending_).substr(0, nl), " \r"));
            pending_.erase(0, nl + 1);
            return line;
        }
        if (pending_.size() >= kLineMax) return std::nullopt;
        pollfd p{from_.get(), POLLIN, 0};
        int pr = ::poll(&p, 1, 500);
        if (pr < 0 && errno == EINTR) continue;
        if (pr <= 0) return std::nullopt;
        char buf[kLineMax];
        ssize_t k = ::read(from_.get(), buf, kLineMax - pending_.size());
        if (k < 0 && errno == EINTR) continue;
        if (k <= 0) return std::nullopt;
        pending_.append(buf, static_cast<size_t>(k));
    }
}

std::optional<std::string> Rapl::request() {
    if (!write_all(to_.get(), "z\n")) return std::nullopt;
    return read_line();
}

void Rapl::stop_helper() {
    to_.reset();
    from_.reset();
    if (pid_ > 0) {
        ::kill(pid_, SIGTERM);
        int st = 0;
        while (::waitpid(pid_, &st, 0) < 0 && errno == EINTR) {
        }
    }
    pid_ = -1;
    mode_ = Mode::None;
}

std::array<std::optional<uint64_t>, 2> Rapl::read() {
    std::array<std::optional<uint64_t>, 2> out;
    switch (mode_) {
    case Mode::None:
        break;
    case Mode::Direct:
        for (int i = 0; i < 2; i++)
            if (fds_[i]) out[i] = pread_num(fds_[i].get());
        break;
    case Mode::Helper: {
        auto resp = request();
        if (!resp) {
            stop_helper();
            problem_ = "vitals-rapl helper stopped answering";
            return out;
        }
        Fields f(*resp);
        auto tok = [&] { return parse_u64(f.next().value_or("-")); };
        out[0] = tok();
        if (!legacy_) {
            out[1] = tok();
            auto m0 = tok();
            if (max_[0] == 0) max_[0] = m0.value_or(0);
            auto m1 = tok();
            if (max_[1] == 0) max_[1] = m1.value_or(0);
        }
        break;
    }
    }
    return out;
}

std::array<std::optional<double>, 2> Rapl::watts(uint64_t now_ns) {
    auto e = read();
    std::array<std::optional<double>, 2> out;
    double dt = static_cast<double>(now_ns - prev_ns_) / 1e9;
    for (int i = 0; i < 2; i++) {
        if (e[i] && prev_[i] && dt > 0.05)
            out[i] = static_cast<double>(rapl_delta(*prev_[i], *e[i], max_[i])) / 1e6 / dt;
        prev_[i] = e[i];
    }
    prev_ns_ = now_ns;
    return out;
}

}  // namespace vitals

#endif
