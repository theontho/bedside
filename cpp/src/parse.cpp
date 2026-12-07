#include "parse.hpp"

namespace vitals {

namespace {

uint64_t u64_or0(std::string_view s) { return parse_u64(s).value_or(0); }

uint64_t sat_addu(uint64_t a, uint64_t b) { return a + b < a ? std::numeric_limits<uint64_t>::max() : a + b; }

}  // namespace

// ---------------------------------------------------------------- /proc/stat

ProcStat parse_stat(std::string_view text, std::vector<CpuTicks>& cores) {
    ProcStat st;
    cores.clear();
    Lines it(text);
    while (auto line = it.next()) {
        if (line->starts_with("cpu")) {
            Fields f(*line);
            auto name = f.next();
            if (!name) continue;
            CpuTicks ticks{};
            for (auto& t : ticks) t = u64_or0(f.next().value_or("0"));
            if (name->size() == 3) {
                st.total = ticks;
            } else {
                cores.push_back(ticks);
            }
        } else if (line->starts_with("procs_running ")) {
            st.procs_running = u64_or0(line->substr(14));
        } else if (line->starts_with("procs_blocked ")) {
            st.procs_blocked = u64_or0(line->substr(14));
        } else if (line->starts_with("processes ")) {
            st.forks = u64_or0(line->substr(10));
        }
    }
    st.ncores = cores.size();
    return st;
}

std::optional<CpuSplit> cpu_split(const CpuTicks& prev, const CpuTicks& cur) {
    std::array<double, 8> d{};
    double total = 0;
    for (size_t i = 0; i < 8; i++) {
        d[i] = cur[i] >= prev[i] ? static_cast<double>(cur[i] - prev[i]) : 0;
        total += d[i];
    }
    if (total <= 0) return std::nullopt;
    double k = 100 / total;
    return CpuSplit{
        .busy = (total - d[3] - d[4]) * k,
        .usr = d[0] * k,
        .sys = (d[2] + d[5] + d[6]) * k,
        .iow = d[4] * k,
        .nice = d[1] * k,
        .steal = d[7] * k,
    };
}

// ---------------------------------------------------------------- meminfo / vmstat / pressure

uint64_t MemInfo::wired() const { return sat_addu(sat_addu(sunreclaim, kernel_stack), sat_addu(page_tables, percpu)); }

MemInfo parse_meminfo(std::string_view text) {
    MemInfo m;
    Lines it(text);
    while (auto line = it.next()) {
        auto colon = line->find(':');
        if (colon == std::string_view::npos) continue;
        auto key = line->substr(0, colon);
        Fields f(line->substr(colon + 1));
        auto tok = f.next();
        if (!tok) continue;
        auto v = parse_u64(*tok);
        if (!v) continue;
        if (key == "MemTotal") m.total = *v;
        else if (key == "MemFree") m.free = *v;
        else if (key == "MemAvailable") m.available = *v;
        else if (key == "Buffers") m.buffers = *v;
        else if (key == "Cached") m.cached = *v;
        else if (key == "SReclaimable") m.sreclaimable = *v;
        else if (key == "SwapTotal") m.swap_total = *v;
        else if (key == "SwapFree") m.swap_free = *v;
        else if (key == "SUnreclaim") m.sunreclaim = *v;
        else if (key == "KernelStack") m.kernel_stack = *v;
        else if (key == "PageTables") m.page_tables = *v;
        else if (key == "Percpu") m.percpu = *v;
    }
    return m;
}

VmStat parse_vmstat(std::string_view text) {
    VmStat v;
    Lines it(text);
    while (auto line = it.next()) {
        Fields f(*line);
        auto k = f.next();
        if (!k) continue;
        auto tok = f.next();
        if (!tok) continue;
        auto n = parse_u64(*tok);
        if (!n) continue;
        if (*k == "pswpin") v.pswpin = *n;
        else if (*k == "pswpout") v.pswpout = *n;
        else if (*k == "pgmajfault") v.pgmajfault = *n;
    }
    return v;
}

Pressure parse_pressure(std::string_view text) {
    Pressure p;
    Lines it(text);
    while (auto line = it.next()) {
        Fields f(*line);
        auto kind = f.next();
        if (!kind) continue;
        std::optional<uint64_t> total;
        std::optional<double> avg10;
        while (auto kv = f.next()) {
            if (kv->starts_with("total=")) total = parse_u64(kv->substr(6));
            if (kv->starts_with("avg10=")) avg10 = parse_f64(kv->substr(6));
        }
        if (*kind == "some") {
            p.some_us = total;
            p.some_avg10 = avg10;
        } else if (*kind == "full") {
            p.full_us = total;
        }
    }
    return p;
}

// ---------------------------------------------------------------- diskstats / net/dev

std::optional<DiskLine> next_disk(Lines& it) {
    while (auto line = it.next()) {
        Fields f(*line);
        std::array<std::string_view, 14> cols;
        size_t n = 0;
        while (n < cols.size()) {
            auto t = f.next();
            if (!t) break;
            cols[n++] = *t;
        }
        if (n < cols.size()) continue;
        return DiskLine{cols[2], u64_or0(cols[5]), u64_or0(cols[9]), u64_or0(cols[12])};
    }
    return std::nullopt;
}

std::optional<NetLine> next_net(Lines& it) {
    while (auto line = it.next()) {
        auto colon = line->find(':');
        if (colon == std::string_view::npos) continue;
        auto name = trim(line->substr(0, colon), " ");
        Fields f(line->substr(colon + 1));
        std::array<uint64_t, 9> cols{};
        size_t n = 0;
        while (n < cols.size()) {
            auto t = f.next();
            if (!t) break;
            cols[n++] = u64_or0(*t);
        }
        if (n < cols.size()) continue;
        return NetLine{name, cols[0], cols[8]};
    }
    return std::nullopt;
}

// ---------------------------------------------------------------- zfs / zram / misc

Arc parse_arcstats(std::string_view text) {
    Arc a;
    Lines it(text);
    while (auto line = it.next()) {
        Fields f(*line);
        auto k = f.next();
        if (!k || !f.next()) continue;
        auto tok = f.next();
        if (!tok) continue;
        auto v = parse_u64(*tok);
        if (!v) continue;
        if (*k == "size") a.size = *v;
        else if (*k == "hits") a.hits = *v;
        else if (*k == "misses") a.misses = *v;
    }
    return a;
}

std::optional<std::array<uint64_t, 3>> parse_mm_stat(std::string_view text) {
    Fields f(text);
    std::array<uint64_t, 3> out{};
    for (auto& o : out) {
        auto t = f.next();
        if (!t) return std::nullopt;
        auto v = parse_u64(*t);
        if (!v) return std::nullopt;
        o = *v;
    }
    return out;
}

std::optional<std::array<double, 3>> parse_load(std::string_view text) {
    Fields f(text);
    std::array<double, 3> out{};
    for (auto& o : out) {
        auto t = f.next();
        if (!t) return std::nullopt;
        auto v = parse_f64(*t);
        if (!v) return std::nullopt;
        o = *v;
    }
    return out;
}

std::optional<int64_t> parse_btime(std::string_view text) {
    Lines it(text);
    while (auto line = it.next())
        if (line->starts_with("btime ")) return parse_i64(line->substr(6));
    return std::nullopt;
}

std::optional<double> parse_cpuinfo_mhz(std::string_view text) {
    Lines it(text);
    double sum = 0;
    size_t n = 0;
    while (auto line = it.next()) {
        if (!line->starts_with("cpu MHz")) continue;
        auto colon = line->find(':');
        if (colon == std::string_view::npos) continue;
        auto v = parse_f64(trim(line->substr(colon + 1), " \t"));
        if (!v) continue;
        sum += *v;
        n++;
    }
    if (n == 0) return std::nullopt;
    return sum / static_cast<double>(n);
}

std::optional<uint32_t> core_label(std::string_view label) {
    auto l = trim(label, " \n");
    if (!l.starts_with("Core ")) return std::nullopt;
    auto v = parse_u64(l.substr(5));
    if (!v || *v > std::numeric_limits<uint32_t>::max()) return std::nullopt;
    return static_cast<uint32_t>(*v);
}

std::optional<ApuSplit> parse_gpu_metrics_v2(std::string_view b) {
    if (b.size() < 64 || b[2] != 2) return std::nullopt;
    uint16_t sock = le16(b.data() + 40), cpu = le16(b.data() + 42), soc = le16(b.data() + 44), gfx = le16(b.data() + 46);
    if (cpu == 0xFFFF || soc == 0xFFFF) return std::nullopt;
    ApuSplit s;
    if (sock > 0 && sock < 1000) s.socket = static_cast<double>(sock);
    s.cpu = static_cast<double>(cpu) / 1000;
    s.soc = static_cast<double>(soc) / 1000;
    if (s.socket && s.cpu > *s.socket * 1.5 + 5) return std::nullopt;
    if (gfx != 0xFFFF) s.gfx = static_cast<double>(gfx) / 1000;
    return s;
}

// ---------------------------------------------------------------- cgroup files

CpuStat parse_cpu_stat(std::string_view text) {
    CpuStat c;
    Lines it(text);
    while (auto line = it.next()) {
        Fields f(*line);
        auto k = f.next();
        if (!k) continue;
        auto tok = f.next();
        if (!tok) continue;
        auto v = parse_u64(*tok);
        if (!v) continue;
        if (*k == "usage_usec") c.usage_us = *v;
        else if (*k == "user_usec") c.user_us = *v;
        else if (*k == "system_usec") c.system_us = *v;
    }
    return c;
}

std::array<uint64_t, 2> parse_io_stat(std::string_view text) {
    std::array<uint64_t, 2> out{0, 0};
    Lines it(text);
    while (auto line = it.next()) {
        Fields f(*line);
        if (!f.next()) continue;
        while (auto kv = f.next()) {
            // Zig's `+=` panics on overflow in a safe build; saturate instead.
            if (kv->starts_with("rbytes=")) out[0] = sat_addu(out[0], u64_or0(kv->substr(7)));
            if (kv->starts_with("wbytes=")) out[1] = sat_addu(out[1], u64_or0(kv->substr(7)));
        }
    }
    return out;
}

std::optional<std::string_view> cgroup_v2_path(std::string_view text) {
    Lines it(text);
    while (auto line = it.next())
        if (line->starts_with("0::")) return line->substr(3);
    return std::nullopt;
}

// ---------------------------------------------------------------- collector helpers

std::optional<int> agent_kind(std::string_view comm) {
    if (comm == "claude") return 0;
    // Claude Code's native binary is named after its version (e.g. 2.1.3)
    size_t dots = 0;
    bool ok = !comm.empty();
    for (char ch : comm) {
        if (ch == '.') dots++;
        else if (ch < '0' || ch > '9') ok = false;
    }
    if (ok && dots == 2) return 0;
    if (comm == "codex") return 1;
    if (comm == "node" || comm.starts_with("node-")) return 2;
    return std::nullopt;
}

std::string_view utf8_prefix(std::string_view s, size_t max) {
    if (s.size() <= max) return s;
    size_t n = max;
    // back up over continuation bytes to the start of the cut sequence
    while (n > 0 && (static_cast<uint8_t>(s[n]) & 0xC0) == 0x80) n--;
    return s.substr(0, n);
}

std::string clean_cpu_name(std::string_view raw) {
    static constexpr std::string_view junk[] = {"AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU",
                                                " with Radeon Graphics"};
    std::string tmp;
    size_t i = 0;
    while (i < raw.size()) {
        bool hit = false;
        for (auto j : junk) {
            if (raw.substr(i).starts_with(j)) {
                i += j.size();
                hit = true;
                break;
            }
        }
        if (hit) continue;
        if (tmp.size() < 256) tmp.push_back(raw[i]);
        i++;
    }
    // keep the first four words
    std::string out;
    size_t words = 0;
    Split it(tmp, ' ');
    while (auto w = it.next()) {
        if (w->empty()) continue;
        if (words == 4) break;
        if (!out.empty()) out.push_back(' ');
        out.append(*w);
        words++;
    }
    return std::string(utf8_prefix(out, 48));
}

}  // namespace vitals
