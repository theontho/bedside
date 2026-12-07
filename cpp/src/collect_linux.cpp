// Linux sampler (port of collect_linux.zig): /proc and /sys through file
// descriptors kept open and re-read with pread, NVML through dlopen, RAPL
// directly or through the vitals-rapl helper. No process is spawned per sample.
//
// Matches Zig main (3ceb4d8): files are read whole, disk/network/sensor names
// over 255 bytes are skipped, per-core temperatures read core_id and
// physical_package_id separately, the busy-CPU figure for job energy is reset
// every sample, sums saturate and u64 -> i64 conversions clamp.
#include "collect_linux.hpp"

#include <arpa/inet.h>
#include <fcntl.h>

#include <cmath>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <unistd.h>

#include "fs.hpp"
#include "parse.hpp"
#include "rapl.hpp"
#include "sensors.hpp"

namespace vitals {

namespace {

constexpr uint64_t kNsPerS = 1'000'000'000;
constexpr uint64_t kRescanNs = 60 * kNsPerS;
constexpr uint64_t kSlowNs = 30 * kNsPerS;
// CPU frequency and per-core temperatures change slowly and some of their
// reads cost an IPI per CPU, so they are read every 5 s and held.
constexpr uint64_t kMediumNs = 5 * kNsPerS;
constexpr uint64_t kSlowDevNs = 10 * kNsPerS;
constexpr size_t kMaxItems = 32;
constexpr size_t kMaxCoreTemps = 128;
constexpr double kUserHz = 100;

enum Prof { kPTemps, kPRapl, kPNvml, kPAmd, kPProcs, kPStat, kPPsi, kPMem, kPDiskNet, kPCount };
constexpr std::string_view kProfNames[kPCount] = {"temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"};

uint64_t subs(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }
uint64_t addu(uint64_t a, uint64_t b) { return a + b < a ? std::numeric_limits<uint64_t>::max() : a + b; }
// kB -> MiB rounded, as Zig's (kb + 512) / 1024 without its overflow.
// Zig keeps names in NAME_MAX (255-byte) buffers and skips longer ones
bool name_fits(std::string_view s) { return s.size() <= 255; }

int64_t kib_to_mib(uint64_t kb) { return u2i(kb / 1024 + (kb % 1024 >= 512 ? 1 : 0)); }

std::optional<std::string> ipv4_of(const std::string& name) {
    ifaddrs* head = nullptr;
    if (::getifaddrs(&head) != 0) return std::nullopt;
    ScopeExit free_head([&] { ::freeifaddrs(head); });
    for (ifaddrs* it = head; it; it = it->ifa_next) {
        if (!it->ifa_name || name != it->ifa_name || !it->ifa_addr || it->ifa_addr->sa_family != AF_INET) continue;
        sockaddr_in sin{};
        std::memcpy(&sin, it->ifa_addr, sizeof sin);
        const auto* a = reinterpret_cast<const uint8_t*>(&sin.sin_addr);
        return std::format("{}.{}.{}.{}", a[0], a[1], a[2], a[3]);
    }
    return std::nullopt;
}

std::optional<std::string> readlink_str(const std::string& path) {
    char b[4096];
    ssize_t n = ::readlink(path.c_str(), b, sizeof b);
    if (n <= 0) return std::nullopt;
    return std::string(b, static_cast<size_t>(n));
}

std::string_view basename_of(std::string_view p) {
    auto slash = p.rfind('/');
    return slash == std::string_view::npos ? p : p.substr(slash + 1);
}

}  // namespace

// ------------------------------------------------------------ fd helpers

std::optional<std::string_view> pread_all(int fd, std::string& buf, size_t max) {
    if (fd < 0) return std::nullopt;
    if (buf.size() < 65536) buf.resize(65536);
    size_t n = 0;
    for (;;) {
        if (buf.size() - n < 4096) {
            if (buf.size() >= max) break;
            buf.resize(std::min(buf.size() * 2, max));
        }
        ssize_t r = ::pread(fd, buf.data() + n, buf.size() - n, static_cast<off_t>(n));
        if (r < 0) {
            if (errno == EINTR) continue;
            return std::nullopt;
        }
        if (r == 0) break;
        n += static_cast<size_t>(r);
    }
    return std::string_view(buf.data(), n);
}

static std::optional<std::string_view> pread_small(int fd, char* b, size_t cap) {
    if (fd < 0) return std::nullopt;
    size_t n = 0;
    while (n < cap) {
        ssize_t r = ::pread(fd, b + n, cap - n, static_cast<off_t>(n));
        if (r < 0) {
            if (errno == EINTR) continue;
            return std::nullopt;
        }
        if (r == 0) break;
        n += static_cast<size_t>(r);
    }
    return std::string_view(b, n);
}

std::optional<uint64_t> read_num_fd(int fd) {
    char b[64];
    auto s = pread_small(fd, b, sizeof b);
    if (!s) return std::nullopt;
    return parse_u64(trim(*s, " \n"));
}

std::optional<int64_t> read_signed_fd(int fd) {
    char b[64];
    auto s = pread_small(fd, b, sizeof b);
    if (!s) return std::nullopt;
    return parse_i64(*s);
}

// ------------------------------------------------------------ collector

struct LinuxCollector::Impl {
    struct Disk {
        std::string name;
        uint32_t r = 0, w = 0, u = 0;
        std::optional<std::array<uint64_t, 3>> prev;
        bool seen = false;
    };
    struct Net {
        std::string name;
        std::string_view kind;
        uint32_t rx = 0, tx = 0, rxt = 0, txt = 0;
        std::optional<std::array<uint64_t, 2>> prev;
        bool seen = false;
    };
    struct Temp {
        std::string name;
        Fd fd;
        uint32_t id = 0;
        std::optional<int64_t> last;
    };
    struct Ids {
        uint32_t cpu, usr, sys, iow, nice, load1, load5, load15, mhz, run, blk, forks;
        std::array<uint32_t, 6> psi;
        uint32_t mtotal, mavail, mused, mcache, mfree, mwired, mapp, swused, swtotal, swin, swout, majflt, zorig, zmem,
            arc, archit, pkg, core, procs;
        std::array<uint32_t, 3> ag;
    };

    Registry& reg;
    std::string buf;
    std::vector<CpuTicks> cores_prev, cores_cur;
    size_t ncores = 0;
    std::optional<CpuTicks> total_prev;
    std::optional<uint64_t> forks_prev;
    uint64_t prev_ns = 0;
    Fd fd_stat, fd_load, fd_mem, fd_vm, fd_disk, fd_net, fd_arc, fd_cpuinfo;
    std::array<Fd, 3> fd_psi;
    std::array<std::array<std::optional<uint64_t>, 2>, 3> psi_prev;
    std::optional<VmStat> vm_prev;
    std::optional<Arc> arc_prev;
    std::vector<Fd> zram;
    std::vector<Disk> disks;
    std::vector<Net> nets;
    std::vector<Temp> temps;
    Amd amd;
    std::unique_ptr<Nvml> nv;
    std::array<std::array<uint32_t, 12>, kNvmlMaxDevs> nv_ids{};
    // slow NVML fields held between refreshes: limit, fan, pstate
    std::array<std::optional<double>, kNvmlMaxDevs> nv_limit;
    std::array<std::optional<uint32_t>, kNvmlMaxDevs> nv_fan;
    std::array<std::optional<int32_t>, kNvmlMaxDevs> nv_pstate;
    uint64_t last_slow_dev = 0;
    size_t nv_paged = 0;
    Rapl rapl;
    uint64_t last_scan = 0, last_slow = 0;
    Fs fs;
    std::string cpu_name;
    std::optional<int64_t> boot_time;
    // CPU frequency: scaling_cur_freq per CPU (kHz), else /proc/cpuinfo
    std::vector<Fd> freq_fds;
    std::optional<double> mhz_last;
    uint64_t last_medium = 0;
    // Intel coretemp "Core K" sensors mapped to logical CPUs (t.c.N)
    std::vector<Fd> ct_fds;
    std::vector<std::optional<int64_t>> ct_last;
    std::vector<int> ct_of_cpu;  // slot per logical CPU, -1 = none
    std::vector<uint32_t> ct_ids;
    bool ct_scanned = false;
    CollectorShared shared;
    // every hwmon reading: the sensors panel (on demand), t.board and fan.N
    sensors::Hwmon hwmon;
    std::optional<uint32_t> board_id, batt_id;
    std::vector<uint32_t> fan_ids;
    std::vector<size_t> fan_items;
    Ids id{};
    std::vector<uint32_t> core_ids;
    bool profiling = false;
    std::array<uint64_t, kPCount> prof_ns{};

    explicit Impl(Registry& r) : reg(r) {}

    void init();
    void register_fixed();
    void open_freq();
    std::optional<double> read_mhz();
    void scan_core_temps(const std::string& hw);
    void read_cpu_name();
    void rescan();
    void scan_disks();
    void scan_nets();
    void add_temp(const std::string& name, const std::string& path);
    void scan_temps();
    void scan_zram();
    void scan_sensors();
    void sensor_list(std::string& out, const Sample& s);
    Disk* find_disk(std::string_view name);
    Net* find_net(std::string_view name);
    void sample(Sample& s);
    void sample_cpu(Sample& s, double dt);
    void sample_psi(Sample& s, double dt);
    void sample_mem(Sample& s, double dt);
    void sample_disk_net(Sample& s, double dt);
    void sample_nvidia(Sample& s, bool slow_tick);
    void scan_procs(Sample& s);
    void info(std::string& out);
    void mark(Prof slot, uint64_t& t0) {
        if (!profiling) return;
        uint64_t t = mono_ns();
        prof_ns[slot] += t - t0;
        t0 = t;
    }
};

void LinuxCollector::Impl::init() {
    fd_stat = open_fd("/proc/stat", O_RDONLY);
    fd_load = open_fd("/proc/loadavg", O_RDONLY);
    fd_mem = open_fd("/proc/meminfo", O_RDONLY);
    fd_vm = open_fd("/proc/vmstat", O_RDONLY);
    fd_disk = open_fd("/proc/diskstats", O_RDONLY);
    fd_net = open_fd("/proc/net/dev", O_RDONLY);
    fd_psi[0] = open_fd("/proc/pressure/cpu", O_RDONLY);
    fd_psi[1] = open_fd("/proc/pressure/memory", O_RDONLY);
    fd_psi[2] = open_fd("/proc/pressure/io", O_RDONLY);
    fd_arc = open_fd("/proc/spl/kstat/zfs/arcstats", O_RDONLY);
    register_fixed();
    read_cpu_name();
    open_freq();
    nv = Nvml::load();
    if (nv) {
        (void)nv->read(0, true);
        nv_paged = Nvml::page_out_init_memory();
        static constexpr std::string_view names[12] = {"u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps"};
        static constexpr uint32_t scales[12] = {1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1};
        for (size_t i = 0; i < nv->count(); i++)
            for (size_t k = 0; k < 12; k++) nv_ids[i][k] = reg.addf(scales[k], "g{}.{}", i, names[k]);
    }
    rapl.init();
    if (rapl.mode() != Rapl::Mode::None) {
        id.pkg = reg.add("p.pkg", 10);
        id.core = reg.add("p.core", 10);
    }
    rescan();
    last_scan = mono_ns();
}

void LinuxCollector::Impl::register_fixed() {
    id.cpu = reg.add("cpu", 10);
    id.usr = reg.add("cpu.usr", 1);
    id.sys = reg.add("cpu.sys", 1);
    id.iow = reg.add("cpu.iow", 1);
    id.nice = reg.add("cpu.nice", 1);
    id.load1 = reg.add("load1", 100);
    id.load5 = reg.add("load5", 100);
    id.load15 = reg.add("load15", 100);
    id.run = reg.add("procs.run", 1);
    id.blk = reg.add("procs.blk", 1);
    id.forks = reg.add("forks", 1);
    static constexpr std::string_view pn[6] = {"psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"};
    for (size_t i = 0; i < 6; i++) id.psi[i] = reg.add(pn[i], 1);
    id.mtotal = reg.add("mem.total", 1);
    id.mavail = reg.add("mem.avail", 1);
    id.mused = reg.add("mem.used", 1);
    id.mcache = reg.add("mem.cache", 1);
    id.mfree = reg.add("mem.free", 1);
    id.mwired = reg.add("mem.wired", 1);
    id.mapp = reg.add("mem.app", 1);
    id.swused = reg.add("swap.used", 1);
    id.swtotal = reg.add("swap.total", 1);
    id.swin = reg.add("swap.in", 1);
    id.swout = reg.add("swap.out", 1);
    id.majflt = reg.add("majflt", 1);
    id.procs = reg.add("procs", 1);
    id.ag[0] = reg.add("ag.claude", 1);
    id.ag[1] = reg.add("ag.codex", 1);
    id.ag[2] = reg.add("ag.node", 1);
    if (fd_arc) {
        id.arc = reg.add("arc.size", 1);
        id.archit = reg.add("arc.hit", 1);
    }
}

void LinuxCollector::Impl::open_freq() {
    for (size_t i = 0;; i++) {
        Fd fd = open_fd(std::format("/sys/devices/system/cpu/cpu{}/cpufreq/scaling_cur_freq", i), O_RDONLY);
        if (!fd) break;
        freq_fds.push_back(std::move(fd));
    }
    if (freq_fds.empty()) {
        fd_cpuinfo = open_fd("/proc/cpuinfo", O_RDONLY);
        if (!fd_cpuinfo) return;
    }
    id.mhz = reg.add("cpu.mhz", 1);
}

std::optional<double> LinuxCollector::Impl::read_mhz() {
    if (!freq_fds.empty()) {
        double sum = 0;
        size_t n = 0;
        for (const auto& fd : freq_fds) {
            auto v = read_num_fd(fd.get());
            if (!v) continue;
            sum += static_cast<double>(*v);
            n++;
        }
        if (n == 0) return std::nullopt;
        return sum / static_cast<double>(n) / 1000;
    }
    auto text = pread_all(fd_cpuinfo.get(), buf);
    if (!text) return std::nullopt;
    return parse_cpuinfo_mhz(*text);
}

// Map coretemp "Core K" inputs of package P to the logical CPUs whose
// topology says (package P, core K). AMD k10temp has no per-core value.
void LinuxCollector::Impl::scan_core_temps(const std::string& hw) {
    // package index from the device name "coretemp.P"
    uint64_t pkg = 0;
    if (auto target = readlink_str("/sys/class/hwmon/" + hw + "/device")) {
        auto base = basename_of(*target);
        if (auto dot = base.rfind('.'); dot != std::string_view::npos) pkg = parse_u64(base.substr(dot + 1)).value_or(0);
    }
    for (size_t k = 1; k < 256; k++) {
        auto label = read_small(std::format("/sys/class/hwmon/{}/temp{}_label", hw, k), 32);
        if (!label) {
            if (k > 2) break;
            continue;
        }
        auto core = core_label(*label);
        if (!core) continue;
        if (ct_fds.size() == kMaxCoreTemps) return;
        Fd fd = open_fd(std::format("/sys/class/hwmon/{}/temp{}_input", hw, k), O_RDONLY);
        if (!fd) continue;
        size_t slot = ct_fds.size();
        ct_fds.push_back(std::move(fd));
        ct_last.emplace_back();
        for (size_t cpu = 0;; cpu++) {
            auto cid_s = read_small(std::format("/sys/devices/system/cpu/cpu{}/topology/core_id", cpu), 16);
            if (!cid_s) break;
            auto pid_s = read_small(std::format("/sys/devices/system/cpu/cpu{}/topology/physical_package_id", cpu), 16);
            uint64_t cid = parse_u64(*cid_s).value_or(999999);
            uint64_t ppid = pid_s ? parse_u64(*pid_s).value_or(0) : 0;
            if (cid != *core || ppid != pkg) continue;
            if (ct_of_cpu.size() <= cpu) {
                ct_of_cpu.resize(cpu + 1, -1);
                ct_ids.resize(cpu + 1, 0);
            }
            ct_of_cpu[cpu] = static_cast<int>(slot);
            ct_ids[cpu] = reg.addf(1, "t.c.{}", cpu);
        }
    }
}

void LinuxCollector::Impl::read_cpu_name() {
    if (auto text = read_file("/proc/stat")) boot_time = parse_btime(*text);
    cpu_name = "CPU";
    auto text = read_file("/proc/cpuinfo");
    if (!text) return;
    Lines it(*text);
    while (auto line = it.next()) {
        if (!line->starts_with("model name")) continue;
        auto colon = line->find(':');
        if (colon == std::string_view::npos) continue;
        cpu_name = clean_cpu_name(trim(line->substr(colon + 1), " "));
        return;
    }
}

// ------------------------------------------------------------ discovery

void LinuxCollector::Impl::rescan() {
    scan_disks();
    scan_nets();
    scan_temps();
    ct_scanned = true;  // coretemp inputs are fixed; map them once
    scan_zram();
    amd.scan(reg);
    scan_sensors();
}

// Board temperatures and chassis fans become series (t.board, fan.N); a
// battery gives batt.w. The rest of hwmon is read only for the panel.
void LinuxCollector::Impl::scan_sensors() {
    hwmon.scan();
    hwmon.scan_ns = mono_ns();
    fan_ids.clear();
    fan_items.clear();
    for (size_t i = 0; i < hwmon.items.size(); i++) {
        const auto& it = hwmon.items[i];
        if (it.board && !board_id) board_id = reg.add("t.board", 1);
        if (it.kind == sensors::Kind::Fan && it.group == "fans" && fan_ids.size() < 16) {
            fan_ids.push_back(reg.addf(1, "fan.{}", fan_ids.size()));
            fan_items.push_back(i);
        }
    }
    if (!batt_id && sensors::linux_battery()) batt_id = reg.add("batt.w", 10);
}

// Sensor list for the sensors panel (docs/PROTOCOL.md, `N`).
void LinuxCollector::Impl::sensor_list(std::string& out, const Sample& s) {
    hwmon.refresh_all(mono_ns());
    hwmon.write(out);
    if (rapl.mode() != Rapl::Mode::None) {
        sensors::write_row(out, "cpu", "CPU package", "W", sval(reg, s, id.pkg), std::nullopt);
        sensors::write_row(out, "cpu", "CPU cores", "W", sval(reg, s, id.core), std::nullopt);
    }
    if (nv) {
        for (size_t i = 0; i < nv->count(); i++) {
            const auto& ids = nv_ids[i];
            const std::string& name = nv->name(i);
            // Zig formats into a 96-byte buffer and falls back to a generic label
            auto lab = [&](std::string_view what, std::string_view dflt) {
                std::string l = std::format("{} {}", name, what);
                return l.size() > 96 ? std::string(dflt) : l;
            };
            sensors::write_row(out, "gpu", lab("temperature", "GPU temperature"), "C", sval(reg, s, ids[6]), std::nullopt);
            sensors::write_row(out, "gpu", lab("fan", "GPU fan"), "%", sval(reg, s, ids[10]), 100);
            sensors::write_row(out, "gpu", lab("power", "GPU power"), "W", sval(reg, s, ids[4]), sval(reg, s, ids[5]));
        }
    }
    amd.sensor_list(out, reg, s);
    if (auto b = sensors::linux_battery()) b->write(out);
}

LinuxCollector::Impl::Disk* LinuxCollector::Impl::find_disk(std::string_view name) {
    for (auto& d : disks)
        if (d.name == name) return &d;
    return nullptr;
}

LinuxCollector::Impl::Net* LinuxCollector::Impl::find_net(std::string_view name) {
    for (auto& n : nets)
        if (n.name == name) return &n;
    return nullptr;
}

void LinuxCollector::Impl::scan_disks() {
    auto names = list_dir("/sys/block");
    if (!names) return;
    for (auto& d : disks) d.seen = false;
    static constexpr std::string_view skip[] = {"loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"};
    for (const auto& name : *names) {
        bool bad = false;
        for (auto p : skip)
            if (name.starts_with(p)) bad = true;
        if (bad || !name_fits(name)) continue;
        if (!path_exists("/sys/block/" + name + "/device")) continue;
        Disk* d = find_disk(name);
        if (!d) {
            if (disks.size() == kMaxItems) continue;
            Disk nd;
            nd.name = name;
            nd.r = reg.addf(1, "d.{}.r", name);
            nd.w = reg.addf(1, "d.{}.w", name);
            nd.u = reg.addf(1, "d.{}.u", name);
            disks.push_back(std::move(nd));
            d = &disks.back();
        }
        d->seen = true;
    }
}

void LinuxCollector::Impl::scan_nets() {
    auto names = list_dir("/sys/class/net");
    if (!names) return;
    for (auto& n : nets) n.seen = false;
    for (const auto& name : *names) {
        if (!name_fits(name)) continue;
        std::string_view kind;
        const std::string base = "/sys/class/net/" + name;
        if (name.starts_with("tailscale")) {
            kind = "tailscale";
        } else if (name.starts_with("wg")) {
            kind = "vpn";
        } else if (path_exists(base + "/device")) {
            bool wireless = path_exists(base + "/wireless") || path_exists(base + "/phy80211");
            kind = wireless ? "wifi" : "ether";
        } else {
            continue;
        }
        Net* n = find_net(name);
        if (!n) {
            if (nets.size() == kMaxItems) continue;
            Net nn;
            nn.name = name;
            nn.kind = kind;
            nn.rx = reg.addf(1, "n.{}.rx", name);
            nn.tx = reg.addf(1, "n.{}.tx", name);
            nn.rxt = reg.addf(1, "n.{}.rxtot", name);
            nn.txt = reg.addf(1, "n.{}.txtot", name);
            nets.push_back(std::move(nn));
            n = &nets.back();
        }
        n->seen = true;
    }
}

void LinuxCollector::Impl::add_temp(const std::string& name, const std::string& path) {
    if (!name_fits(name)) return;
    for (const auto& t : temps)
        if (t.name == name) return;
    if (temps.size() == kMaxItems) return;
    Fd fd = open_fd(path, O_RDONLY);
    if (!fd) return;
    Temp t;
    t.fd = std::move(fd);
    t.name = name;
    t.id = reg.addf(1, "t.{}", name);
    temps.push_back(std::move(t));
}

void LinuxCollector::Impl::scan_temps() {
    auto hws = list_dir("/sys/class/hwmon");
    if (!hws) return;
    size_t nvme_n = 0;
    for (const auto& hw : *hws) {
        const std::string dir = "/sys/class/hwmon/" + hw;
        auto name = read_small(dir + "/name", 64);
        if (!name) continue;
        const std::string input = dir + "/temp1_input";
        if (*name == "k10temp" || *name == "zenpower") {
            add_temp("cpu", input);
        } else if (*name == "coretemp") {
            add_temp("cpu", input);
            if (!ct_scanned) scan_core_temps(hw);
        } else if (*name == "nvme") {
            std::string dev_name;
            if (auto target = readlink_str(dir + "/device")) dev_name = basename_of(*target);
            std::string key = dev_name.starts_with("nvme") ? dev_name : std::format("nvme{}", nvme_n);
            nvme_n++;
            add_temp(key, input);
        } else if (*name == "drivetemp") {
            auto bl = list_dir(dir + "/device/block");
            if (!bl || bl->empty()) continue;
            add_temp(bl->front(), input);
        }
    }
}

void LinuxCollector::Impl::scan_zram() {
    if (!zram.empty()) return;
    auto names = list_dir("/sys/block");
    if (!names) return;
    for (const auto& name : *names) {
        if (!name.starts_with("zram") || zram.size() == 8) continue;
        Fd fd = open_fd("/sys/block/" + name + "/mm_stat", O_RDONLY);
        if (!fd) continue;
        zram.push_back(std::move(fd));
    }
    if (!zram.empty()) {
        id.zorig = reg.add("zram.orig", 1);
        id.zmem = reg.add("zram.mem", 1);
    }
}

// ------------------------------------------------------------ sampling

void LinuxCollector::Impl::scan_procs(Sample& s) {
    auto names = list_dir("/proc");
    if (!names) return;
    int64_t total = 0;
    std::array<int64_t, 3> ag{0, 0, 0};
    for (const auto& name : *names) {
        if (name.empty() || name[0] < '0' || name[0] > '9') continue;
        total++;
        auto comm = read_small("/proc/" + name + "/comm", 32);
        if (!comm) continue;
        if (auto k = agent_kind(*comm)) ag[static_cast<size_t>(*k)]++;
    }
    s.set(id.procs, total);
    for (size_t k = 0; k < 3; k++) s.set(id.ag[k], ag[k]);
}

void LinuxCollector::Impl::sample_cpu(Sample& s, double dt) {
    if (auto text = pread_all(fd_stat.get(), buf)) {
        ProcStat st = parse_stat(*text, cores_cur);
        for (size_t i = core_ids.size(); i < st.ncores; i++) core_ids.push_back(reg.addf(1, "c.{}", i));
        if (total_prev) {
            if (auto sp = cpu_split(*total_prev, st.total)) {
                s.setf(id.cpu, 10, sp->busy);
                s.setf(id.usr, 1, sp->usr);
                s.setf(id.sys, 1, sp->sys);
                s.setf(id.iow, 1, sp->iow);
                s.setf(id.nice, 1, sp->nice);
                double busy_ticks = 0;
                for (size_t k = 0; k < 8; k++)
                    if (k != 3 && k != 4) busy_ticks += static_cast<double>(subs(st.total[k], (*total_prev)[k]));
                shared.busy_us = busy_ticks * (1e6 / kUserHz);
            }
        }
        if (st.ncores == ncores)
            for (size_t i = 0; i < st.ncores; i++)
                if (auto sp = cpu_split(cores_prev[i], cores_cur[i])) s.setf(core_ids[i], 1, sp->busy);
        total_prev = st.total;
        ncores = st.ncores;
        std::swap(cores_prev, cores_cur);
        s.set(id.run, u2i(st.procs_running));
        s.set(id.blk, u2i(st.procs_blocked));
        if (forks_prev && dt > 0) s.setf(id.forks, 1, sig(static_cast<double>(subs(st.forks, *forks_prev)) / dt, 2));
        forks_prev = st.forks;
    }
    if (auto text = pread_all(fd_load.get(), buf)) {
        if (auto v = parse_load(*text)) {
            s.setf(id.load1, 100, (*v)[0]);
            s.setf(id.load5, 100, (*v)[1]);
            s.setf(id.load15, 100, (*v)[2]);
        }
    }
}

void LinuxCollector::Impl::sample_psi(Sample& s, double dt) {
    // % of the interval stalled (exact, from the total= counters)
    for (size_t k = 0; k < 3; k++) {
        auto text = pread_all(fd_psi[k].get(), buf);
        if (!text) continue;
        Pressure p = parse_pressure(*text);
        std::array<std::optional<uint64_t>, 2> cur{p.some_us, p.full_us};
        for (size_t j = 0; j < 2; j++) {
            if (cur[j] && psi_prev[k][j] && dt > 0)
                s.setf(id.psi[k * 2 + j], 1, std::min(100.0, static_cast<double>(subs(*cur[j], *psi_prev[k][j])) / (dt * 1e4)));
            psi_prev[k][j] = cur[j];
        }
    }
}

void LinuxCollector::Impl::sample_mem(Sample& s, double dt) {
    std::optional<MemInfo> meminfo;
    if (auto text = pread_all(fd_mem.get(), buf)) {
        MemInfo m = parse_meminfo(*text);
        meminfo = m;
        s.set(id.mtotal, kib_to_mib(m.total));
        s.set(id.mavail, kib_to_mib(m.available));
        s.set(id.mused, kib_to_mib(subs(m.total, m.available)));
        s.set(id.mcache, kib_to_mib(addu(addu(m.buffers, m.cached), m.sreclaimable)));
        s.set(id.swtotal, kib_to_mib(m.swap_total));
        s.set(id.swused, kib_to_mib(subs(m.swap_total, m.swap_free)));
        s.set(id.mfree, kib_to_mib(m.free));
        s.set(id.mwired, kib_to_mib(m.wired()));
    }
    if (auto text = pread_all(fd_vm.get(), buf)) {
        VmStat v = parse_vmstat(*text);
        if (vm_prev && dt > 0) {
            s.setf(id.swin, 1, sig(static_cast<double>(subs(v.pswpin, vm_prev->pswpin)) / dt, 2));
            s.setf(id.swout, 1, sig(static_cast<double>(subs(v.pswpout, vm_prev->pswpout)) / dt, 2));
            s.setf(id.majflt, 1, sig(static_cast<double>(subs(v.pgmajfault, vm_prev->pgmajfault)) / dt, 2));
        }
        vm_prev = v;
    }
    uint64_t zram_kb = 0;
    if (!zram.empty()) {
        uint64_t orig = 0, used = 0;
        for (const auto& fd : zram) {
            char b[256];
            auto text = pread_small(fd.get(), b, sizeof b);
            if (!text) continue;
            auto mm = parse_mm_stat(*text);
            if (!mm) continue;
            orig = addu(orig, (*mm)[0]);
            used = addu(used, (*mm)[2]);
        }
        s.set(id.zorig, u2i(orig >> 20));
        s.set(id.zmem, u2i(used >> 20));
        zram_kb = used >> 10;
    }
    // app = used - wired - compressed (zram), as macOS splits it
    if (meminfo) s.set(id.mapp, kib_to_mib(subs(subs(subs(meminfo->total, meminfo->available), meminfo->wired()), zram_kb)));
    if (fd_arc) {
        if (auto text = pread_all(fd_arc.get(), buf)) {
            Arc a = parse_arcstats(*text);
            s.set(id.arc, u2i(a.size >> 20));
            if (arc_prev) {
                uint64_t h = subs(a.hits, arc_prev->hits), mi = subs(a.misses, arc_prev->misses);
                if (h != 0 || mi != 0) s.setf(id.archit, 1, 100 * static_cast<double>(h) / (static_cast<double>(h) + static_cast<double>(mi)));
            }
            arc_prev = a;
        }
    }
}

void LinuxCollector::Impl::sample_disk_net(Sample& s, double dt) {
    if (auto text = pread_all(fd_disk.get(), buf)) {
        Lines it(*text);
        while (auto d = next_disk(it)) {
            Disk* ds = find_disk(d->name);
            if (!ds || !ds->seen) continue;
            std::array<uint64_t, 3> cur{d->rd_sectors, d->wr_sectors, d->io_ms};
            if (ds->prev && dt > 0) {
                const auto& p = *ds->prev;
                s.setf(ds->r, 1, sig(static_cast<double>(subs(cur[0], p[0])) * 0.5 / dt, 2));
                s.setf(ds->w, 1, sig(static_cast<double>(subs(cur[1], p[1])) * 0.5 / dt, 2));
                s.setf(ds->u, 1, std::min(100.0, static_cast<double>(subs(cur[2], p[2])) / 10 / dt));
            }
            ds->prev = cur;
        }
    }
    if (auto text = pread_all(fd_net.get(), buf)) {
        Lines it(*text);
        while (auto n = next_net(it)) {
            Net* ns = find_net(n->name);
            if (!ns || !ns->seen) continue;
            if (ns->prev && dt > 0 && n->rx >= (*ns->prev)[0] && n->tx >= (*ns->prev)[1]) {
                s.setf(ns->rx, 1, sig(static_cast<double>(n->rx - (*ns->prev)[0]) / 1024 / dt, 2));
                s.setf(ns->tx, 1, sig(static_cast<double>(n->tx - (*ns->prev)[1]) / 1024 / dt, 2));
            }
            ns->prev = std::array<uint64_t, 2>{n->rx, n->tx};
            s.set(ns->rxt, u2i(n->rx >> 20));
            s.set(ns->txt, u2i(n->tx >> 20));
        }
    }
}

void LinuxCollector::Impl::sample_nvidia(Sample& s, bool slow_tick) {
    if (!nv) return;
    for (size_t i = 0; i < nv->count(); i++) {
        NvmlStats g = nv->read(i, slow_tick);
        const auto& ids = nv_ids[i];
        // hold the slow fields between refreshes
        if (slow_tick) {
            nv_limit[i] = g.limit_w;
            nv_fan[i] = g.fan;
            nv_pstate[i] = g.pstate;
        } else {
            g.limit_w = nv_limit[i];
            if (nv_fan[i]) g.fan = nv_fan[i];
            if (nv_pstate[i]) g.pstate = nv_pstate[i];
        }
        if (g.util) s.set(ids[0], *g.util);
        if (g.mem_util) s.set(ids[1], *g.mem_util);
        if (g.mem_used) s.set(ids[2], u2i(*g.mem_used >> 20));
        if (g.mem_total) s.set(ids[3], u2i(*g.mem_total >> 20));
        if (g.power_w) s.setf(ids[4], 10, *g.power_w);
        shared.gpu_w[i] = g.power_w;
        if (g.limit_w) s.setf(ids[5], 1, *g.limit_w);
        if (g.temp) s.set(ids[6], *g.temp);
        if (g.sm_mhz) s.set(ids[7], *g.sm_mhz);
        if (g.mem_mhz) s.set(ids[8], *g.mem_mhz);
        if (g.reasons) s.set(ids[9], static_cast<int64_t>(*g.reasons & 0x7fffffff));
        if (g.fan) s.set(ids[10], *g.fan);
        if (g.pstate) s.set(ids[11], *g.pstate);
    }
}

void LinuxCollector::Impl::sample(Sample& s) {
    uint64_t now_ns = mono_ns(), pt = now_ns;
    if (now_ns - last_scan >= kRescanNs) {
        rescan();
        last_scan = now_ns;
    }
    double dt = prev_ns != 0 ? static_cast<double>(now_ns - prev_ns) / 1e9 : 0;
    shared.dt_s = dt;
    shared.busy_us = 0;  // a failed /proc/stat read must not count the last figure again

    sample_cpu(s, dt);
    mark(kPStat, pt);
    sample_psi(s, dt);
    mark(kPPsi, pt);
    sample_mem(s, dt);
    mark(kPMem, pt);
    sample_disk_net(s, dt);
    mark(kPDiskNet, pt);

    // temperatures (millidegrees). Only the CPU sensor every sample: NVMe and
    // drive sensors issue device commands (milliseconds of blocking), so they
    // refresh every 10 s.
    bool slow_tick = now_ns - last_slow_dev >= kSlowDevNs;
    for (auto& t : temps) {
        if (slow_tick || !t.last || t.name == "cpu")
            if (auto v = read_signed_fd(t.fd.get())) t.last = milli_to_unit(*v);
        if (t.last) s.set(t.id, *t.last);
    }
    if (now_ns - last_medium >= kMediumNs) {
        last_medium = now_ns;
        for (size_t k = 0; k < ct_fds.size(); k++) {
            auto v = read_signed_fd(ct_fds[k].get());
            ct_last[k] = v ? std::optional<int64_t>(milli_to_unit(*v)) : std::nullopt;
        }
        if (!freq_fds.empty() || fd_cpuinfo) mhz_last = read_mhz();
    }
    if (!ct_fds.empty()) {
        size_t lim = std::min(ncores, ct_of_cpu.size());
        for (size_t cpu = 0; cpu < lim; cpu++) {
            int slot = ct_of_cpu[cpu];
            if (slot < 0) continue;
            if (auto v = ct_last[static_cast<size_t>(slot)]) s.set(ct_ids[cpu], *v);
        }
    }
    if (mhz_last) s.setf(id.mhz, 1, *mhz_last);
    if (slow_tick) hwmon.refresh_stored();
    if (board_id)
        if (auto v = hwmon.board_max()) s.set(*board_id, static_cast<int64_t>(std::round(*v)));
    for (size_t k = 0; k < fan_ids.size(); k++)
        if (auto v = hwmon.value_at(fan_items[k])) s.set(fan_ids[k], static_cast<int64_t>(std::round(*v)));
    if (batt_id)
        if (auto b = sensors::linux_battery(); b && b->watts) s.setf(*batt_id, 10, *b->watts);
    mark(kPTemps, pt);

    if (rapl.mode() != Rapl::Mode::None) {
        auto w = rapl.watts(now_ns);
        if (w[0]) s.setf(id.pkg, 10, *w[0]);
        if (w[1]) s.setf(id.core, 10, *w[1]);
        shared.pkg_w = w[0];
    }
    mark(kPRapl, pt);
    sample_nvidia(s, slow_tick);
    mark(kPNvml, pt);
    amd.sample(s);
    mark(kPAmd, pt);

    if (slow_tick) last_slow_dev = now_ns;
    fs.sample(reg, s, now_ns);
    // sparse: process and agent counts
    if (now_ns - last_slow >= kSlowNs) {
        last_slow = now_ns;
        scan_procs(s);
    }
    mark(kPProcs, pt);
    prev_ns = now_ns;
}

// Host description for clients (key=value lines; see docs/PROTOCOL.md).
void LinuxCollector::Impl::info(std::string& out) {
    out += "os=linux\n";
    fs.info(out);
    out += std::format("cpu={}\ncores={}\n", cpu_name, ncores);
    if (boot_time) out += std::format("boot={}\n", *boot_time);
    if (nv)
        for (size_t i = 0; i < nv->count(); i++) out += std::format("gpu.g{}={}\n", i, nv->name(i));
    amd.info(out);
    for (const auto& n : nets) {
        out += std::format("if.{}={}\n", n.name, n.kind);
        if (auto a = ipv4_of(n.name)) out += std::format("addr.{}={}\n", n.name, *a);
    }
    if (!rapl.problem().empty() && rapl.mode() == Rapl::Mode::None) out += std::format("note.rapl={}\n", rapl.problem());
    if (rapl.mode() == Rapl::Mode::Helper) out += rapl.legacy() ? "rapl=helper-legacy\n" : "rapl=helper\n";
    if (rapl.mode() == Rapl::Mode::Direct) out += "rapl=direct\n";
    for (size_t k = 0; k < fan_ids.size(); k++) {
        const auto& it = hwmon.items[fan_items[k]];
        out += std::format("fan.{}={}\n", k, it.label);
        if (it.max) out += std::format("fan.{}.max={}\n", k, zfmt(*it.max, 0));
    }
    out += "sensors=1\n";
    if (nv_paged > 0) out += std::format("nvml_paged_kib={}\n", nv_paged / 1024);
}

LinuxCollector::LinuxCollector(Registry& reg) : impl_(std::make_unique<Impl>(reg)) { impl_->init(); }
LinuxCollector::~LinuxCollector() = default;

Result<> LinuxCollector::sample(Sample& s) {
    impl_->sample(s);
    return {};
}

void LinuxCollector::info(std::string& out) { impl_->info(out); }
void LinuxCollector::sensor_list(std::string& out, const Sample& s) { impl_->sensor_list(out, s); }

void LinuxCollector::profile(bool enable, size_t n) {
    if (enable) {
        impl_->profiling = true;
        impl_->prof_ns.fill(0);
        return;
    }
    impl_->profiling = false;
    if (n == 0) return;
    for (size_t i = 0; i < kPCount; i++) {
        std::string name(kProfNames[i]);
        if (name.size() < 9) name.resize(9, ' ');
        out("  {} {} us\n", name, impl_->prof_ns[i] / n / 1000);
    }
}

const CollectorShared& LinuxCollector::shared() const { return impl_->shared; }
Nvml* LinuxCollector::nvml() { return impl_->nv.get(); }

Result<std::unique_ptr<Collector>> make_collector(Registry& reg) {
    return std::unique_ptr<Collector>(std::make_unique<LinuxCollector>(reg));
}

}  // namespace vitals
