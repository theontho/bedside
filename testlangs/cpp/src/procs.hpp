// Per-process statistics for the process panel (port of procs.zig; live
// only, never stored). The daemon scans only while a client asks (a `p`
// request in the last 10 s). Text format: docs/PROTOCOL.md (`p` / `P`).
#pragma once

#include <algorithm>
#include <array>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

#include "util.hpp"

namespace vitals::procs {

enum class Key : uint8_t { Cpu = 0, Mem = 1, Disk = 2, Net = 3, Energy = 4 };
inline constexpr std::array<std::string_view, 5> kKeyNames = {"cpu", "mem", "disk", "net", "energy"};
std::string_view key_name(Key k);
std::optional<Key> key_from_name(std::string_view s);

// One process in a scan; rates are empty when unknown.
struct Proc {
    int32_t pid = 0;
    std::optional<float> cpu;      // % of one core
    std::optional<uint64_t> mem;   // bytes (Linux RSS, macOS phys_footprint)
    std::optional<double> rd, wr;  // disk bytes/s
    std::optional<double> rx, tx;  // network bytes/s
    std::optional<float> watts;
    std::string name;  // at most 32 bytes, cut on a UTF-8 boundary
    void set_name(std::string_view s);
    // The value a sort key ranks by (higher first); -1 when unknown.
    [[nodiscard]] double rank(Key k) const;
};

// Indices of the n highest-ranked processes (ties: lower pid).
std::vector<uint32_t> top_n(std::span<const Proc> list, Key k, size_t n);

struct StatFields {
    std::string_view comm;
    char state = '?';
    int32_t ppid = 0;
    uint64_t ticks = 0;  // utime + stime
    uint32_t threads = 0;
    uint64_t start = 0;  // starttime
    uint64_t rss_pages = 0;
};
// /proc/<pid>/stat; the name may hold spaces and parentheses.
std::optional<StatFields> parse_stat(std::string_view text);
// read_bytes and write_bytes of /proc/<pid>/io.
std::optional<std::array<uint64_t, 2>> parse_io(std::string_view text);
// Real uid from /proc/<pid>/status.
std::optional<uint32_t> parse_status_uid(std::string_view text);
// /proc/<pid>/cmdline as one line (NULs and controls -> spaces), at most max bytes.
std::string cmdline(std::string_view raw, size_t max = 512);
// macOS KERN_PROCARGS2 buffer: the arguments joined by spaces.
std::string proc_args2(std::string_view raw, size_t max = 512);
struct NetEntry {
    int32_t pid;
    uint64_t rx, tx;
};
// One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`.
std::optional<NetEntry> parse_nettop_line(std::string_view line);

// ---------------------------------------------------------------- wire format

struct Opts {
    Key key = Key::Cpu;
    size_t n = 20;
    bool args = true;  // send command lines
};

struct Header {
    Key sort = Key::Cpu;
    std::array<bool, 5> keys{};
    bool energy_est = false;
    size_t procs = 0, unreadable = 0;
    double window = 0;
    double interval = 0;  // seconds between the daemon's scans (0: not sent, an older daemon)
};

struct Row {
    int32_t pid = 0;
    std::string_view user;
    std::optional<double> cpu, mem, rd, wr, rx, tx, watts;
    std::string_view name, args;
    [[nodiscard]] double rank(Key k) const;
};

// A `P` payload; views point into text. Unknown header keys and extra
// columns are ignored.
std::vector<Row> parse(std::string_view text, Header& hdr, size_t max_rows = 500);
void write_row(std::string& out, const Proc& p, std::string_view user, std::string_view args);

// uid -> user name, cached.
class Users {
public:
    std::string_view name(uint32_t uid);

private:
    std::unordered_map<uint32_t, std::string> map_;
};

// ---------------------------------------------------------------- scanner

// ---------------------------------------------------------------- scan period
// How often to scan while a client wants process data. A scan costs about
// the same per process (mostly the kernel generating /proc/<pid>/stat), so a
// host with many processes scans half as often: every 2 s up to about 1,000
// processes, every 4 s above. The choice is made from the last scan's count
// (processes seen, unreadable ones included) with hysteresis so it does not
// flap: 2 s -> 4 s above kLargeAbove, 4 s -> 2 s below kSmallBelow. Rates
// are always over the actual time between the two scans, so they stay
// right at either period.
inline constexpr uint64_t kPeriodSmallNs = 2'000'000'000ULL;
inline constexpr uint64_t kPeriodLargeNs = 4'000'000'000ULL;
inline constexpr size_t kLargeAbove = 1100;
inline constexpr size_t kSmallBelow = 900;

// The period after a scan that saw `procs` processes, from the current one.
constexpr uint64_t next_period(uint64_t cur, size_t procs) {
    if (cur == kPeriodLargeNs) return procs < kSmallBelow ? kPeriodSmallNs : kPeriodLargeNs;
    return procs > kLargeAbove ? kPeriodLargeNs : kPeriodSmallNs;
}

// The mean CPU package power over a scan window, for the Linux energy
// split: add each sample taken since the last scan, take the mean at the
// next one, so a 4 s window splits 4 s of power, not the last second's.
struct PowerMean {
    double sum = 0;
    uint32_t n = 0;
    void add(std::optional<double> w);
    // The mean since the last take (fallback when nothing was added); clears.
    std::optional<double> take(std::optional<double> fallback);
};

class Scanner {
public:
    Scanner();
    // A scanner reading processes under root (Linux; tests use a fake one).
    explicit Scanner(std::string root);
    ~Scanner();
    Scanner(const Scanner&) = delete;
    Scanner& operator=(const Scanner&) = delete;

    // Forget previous readings (a scan after a long pause would average over
    // it). The period is kept: it follows the host's process count.
    void reset();
    // Time from the last scan to the next one: the short period after a
    // scan without rates (the first after a pause), else the chosen period.
    [[nodiscard]] uint64_t period_now() const { return window_s_ == 0 ? kPeriodSmallNs : period_ns_; }
    // A scan is due at now (slack: how early a periodic caller may be).
    [[nodiscard]] bool due(uint64_t now_ns, uint64_t slack_ns) const {
        return last_ns_ == 0 || now_ns - std::min(now_ns, last_ns_) + slack_ns >= period_now();
    }
    // Sort keys this host can answer.
    [[nodiscard]] std::array<bool, 5> keys() const;
    [[nodiscard]] std::string keys_text() const;
    // Read every process; rates against the previous scan. cpu_w: CPU
    // package power for the Linux energy estimate.
    void scan(uint64_t now_ns, std::optional<double> cpu_w);
    // Keep network sampling on while a client sorts by network (macOS).
    void want_net(uint64_t now_ns);
    // Header, then the top o.n rows for o.key.
    void write(std::string& out, const Opts& o);

    [[nodiscard]] uint64_t last_ns() const { return last_ns_; }
    [[nodiscard]] uint64_t period_ns() const { return period_ns_; }
    [[nodiscard]] double window_s() const { return window_s_; }
    [[nodiscard]] const std::vector<Proc>& list() const { return list_; }
    [[nodiscard]] size_t open_fds() const { return open_fds_; }
    [[nodiscard]] size_t fd_budget() const { return fd_budget_; }

private:
    struct Prev {
        uint64_t start = 0;
        uint64_t cpu = 0;  // Linux clock ticks; macOS ns
        std::optional<uint64_t> rd, wr, energy;
        bool io_denied = false;
        Fd stat_fd;  // Linux: /proc/<pid>/stat kept open
        Fd io_fd;    // Linux: /proc/<pid>/io kept open (a process that used CPU)
    };
    using Map = std::unordered_map<int32_t, Prev>;
    void close_fds(Map& m);
    void drop_fd(Fd& fd);
    std::optional<std::string_view> read_io(Prev* old, std::string_view name, Fd& keep, char* buf, size_t cap);
    void scan_linux(double dt, std::optional<double> cpu_w);
    void scan_mac(double dt);
    void sample_net(uint64_t now_ns);

    std::vector<Proc> list_;
    Map prev_, next_;
    uint64_t last_ns_ = 0;
    double window_s_ = 0;
    size_t unreadable_ = 0;
    uint64_t period_ns_ = kPeriodSmallNs;  // next_period of the last scan's count
    std::string root_ = "/proc";           // a fake one in tests
    Users users_;
    bool energy_est_ = VITALS_LINUX;
    Fd proc_fd_;
    [[maybe_unused]] uint64_t page_ = 4096;  // Linux
    size_t open_fds_ = 0, fd_budget_ = 0;
    std::vector<int> pids_;
    [[maybe_unused]] uint64_t tb_num_ = 1;  // macOS
    [[maybe_unused]] uint64_t tb_den_ = 1;
    uint64_t net_until_ns_ = 0, net_last_ns_ = 0;
    std::unordered_map<int32_t, std::array<uint64_t, 2>> net_prev_;
    std::unordered_map<int32_t, std::array<double, 2>> net_rates_;
    bool net_ok_ = false;
    std::string args_buf_;
    [[maybe_unused]] bool v6_ok_ = false;  // macOS
};

}  // namespace vitals::procs
