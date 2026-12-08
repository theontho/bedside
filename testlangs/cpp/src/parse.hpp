// Allocation-free parsers for /proc and /sys text (port of parse.zig) plus
// the small pure helpers of the Linux collector, so they are unit-tested on
// every platform. Generic text helpers (parse_u64, Lines, Fields, sig) live
// in util.hpp. Every parser tolerates malformed input: missing or garbled
// fields read as absent (or 0 where Zig does the same), never UB.
#pragma once

#include <array>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include "util.hpp"

namespace vitals {

// ---------------------------------------------------------------- /proc/stat

using CpuTicks = std::array<uint64_t, 8>;  // user nice system idle iowait irq softirq steal

struct ProcStat {
    CpuTicks total{};
    size_t ncores = 0;
    uint64_t procs_running = 0, procs_blocked = 0, forks = 0;
};

// Per-core ticks go into cores (resized to the number of "cpuN" lines; no
// fixed cap, unlike Zig's 256).
ProcStat parse_stat(std::string_view text, std::vector<CpuTicks>& cores);

struct CpuSplit {
    double busy, usr, sys, iow, nice, steal;
};
// Percentages of the interval; nullopt when no tick elapsed.
std::optional<CpuSplit> cpu_split(const CpuTicks& prev, const CpuTicks& cur);

// ---------------------------------------------------------------- meminfo / vmstat / pressure

struct MemInfo {  // kB
    uint64_t total = 0, free = 0, available = 0, buffers = 0, cached = 0, sreclaimable = 0, swap_total = 0,
             swap_free = 0, sunreclaim = 0, kernel_stack = 0, page_tables = 0, percpu = 0;
    // Kernel memory that cannot be reclaimed (kB): the Linux "wired".
    [[nodiscard]] uint64_t wired() const;
};
MemInfo parse_meminfo(std::string_view text);

struct VmStat {
    uint64_t pswpin = 0, pswpout = 0, pgmajfault = 0;
};
VmStat parse_vmstat(std::string_view text);

// /proc/pressure/* or a cgroup's *.pressure.
struct Pressure {
    std::optional<uint64_t> some_us, full_us;
    std::optional<double> some_avg10;
};
Pressure parse_pressure(std::string_view text);

// ---------------------------------------------------------------- diskstats / net/dev

struct DiskLine {
    std::string_view name;
    uint64_t rd_sectors, wr_sectors, io_ms;
};
// Next line with at least 14 columns; nullopt at the end.
std::optional<DiskLine> next_disk(Lines& it);

struct NetLine {
    std::string_view name;
    uint64_t rx, tx;
};
std::optional<NetLine> next_net(Lines& it);

// ---------------------------------------------------------------- zfs / zram / misc

struct Arc {
    uint64_t size = 0, hits = 0, misses = 0;
};
Arc parse_arcstats(std::string_view text);
// zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes.
std::optional<std::array<uint64_t, 3>> parse_mm_stat(std::string_view text);
// 1, 5 and 15-minute load averages from /proc/loadavg.
std::optional<std::array<double, 3>> parse_load(std::string_view text);
// "btime N" from /proc/stat: boot time in Unix seconds.
std::optional<int64_t> parse_btime(std::string_view text);
// Average "cpu MHz" over the processors listed in /proc/cpuinfo.
std::optional<double> parse_cpuinfo_mhz(std::string_view text);
// coretemp label "Core 7" -> 7.
std::optional<uint32_t> core_label(std::string_view label);

// APU power split from an amdgpu gpu_metrics v2.x table (watts).
struct ApuSplit {
    std::optional<double> socket;
    double cpu = 0, soc = 0;
    std::optional<double> gfx;
};
std::optional<ApuSplit> parse_gpu_metrics_v2(std::string_view b);

// ---------------------------------------------------------------- cgroup files

struct CpuStat {
    uint64_t usage_us = 0, user_us = 0, system_us = 0;
};
CpuStat parse_cpu_stat(std::string_view text);
// io.stat summed over devices (saturating): rbytes, wbytes.
std::array<uint64_t, 2> parse_io_stat(std::string_view text);
// The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path").
std::optional<std::string_view> cgroup_v2_path(std::string_view text);

// ---------------------------------------------------------------- collector helpers

// Agent process classification from comm: 0 claude, 1 codex, 2 node.
std::optional<int> agent_kind(std::string_view comm);
// "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core" (first four
// words, at most 48 bytes as Zig, never cutting a UTF-8 sequence).
std::string clean_cpu_name(std::string_view raw);
// Longest prefix of s of at most max bytes that does not end inside a UTF-8 sequence.
std::string_view utf8_prefix(std::string_view s, size_t max);

}  // namespace vitals
