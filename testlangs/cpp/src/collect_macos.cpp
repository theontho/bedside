// macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses; a port
// of collect_macos.zig and darwin.zig at 783f5bc.
//
// - CPU: host_processor_info ticks per core; E/P cluster averages.
// - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//   compressed), vm.swapusage, swap in/out and page-in rates.
// - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
// - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
// - Power and GPU: IOReport "Energy Model" and "GPU Stats" residency (as
//   macmon does), SMC PSTR/PDBR, battery PowerTelemetryData fallback; GPU
//   unified memory from AGXAccelerator PerformanceStatistics.
// - Temperatures: IOHIDEventSystem sensors every 10 s.
// - Thermal pressure via notify(3); battery percent and AC state.
//
// Ownership: every CoreFoundation/IOKit/dlopen/notify/Mach resource lives in
// an RAII handle from darwin_cf.hpp (Zig releases the same objects by hand in
// deinit and with defer/errdefer-style flags since fa40716).
// Members are declared so that the dlopen'd libraries outlive the CF objects
// their functions created (members are destroyed in reverse order).
#include <arpa/inet.h>
#include <ifaddrs.h>
#include <libproc.h>
#include <net/if.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <sys/sysctl.h>
#include <time.h>

#include <algorithm>
#include <array>
#include <cmath>
#include <memory>
#include <string>
#include <vector>

#include "collect.hpp"
#include "darwin_cf.hpp"
#include "darwin_mac.hpp"
#include "fs.hpp"
#include "parse.hpp"  // agent_kind, shared with the Linux collector
#include "sensors.hpp"

namespace vitals {

// ------------------------------------------------------------ pure helpers

namespace mac {

std::optional<TempKind> classify_temp(std::string_view name) {
    if (name.starts_with("PMU tdie") || name.find("ACC MTR Temp") != std::string_view::npos) return TempKind::Cpu;
    if (name.starts_with("GPU MTR Temp")) return TempKind::Gpu;
    if (name.starts_with("PMU TP") && name.size() > 6 && name.back() == 'g') return TempKind::Gpu;
    if (name.starts_with("NAND")) return TempKind::Ssd;
    if (name == "gas gauge battery") return TempKind::Batt;
    return std::nullopt;
}

bool want_channel(std::string_view name) {
    if (name.find("DTL") != std::string_view::npos) return false;
    return name == "CPU Energy" || name == "GPU Energy" || name == "GPUPH" || name.starts_with("ANE") ||
           name.starts_with("DRAM") || name == "GPU0";
}

double energy_j(double v, std::string_view unit) {
    if (unit == "mJ") return v / 1e3;
    if (unit == "uJ") return v / 1e6;
    if (unit == "nJ") return v / 1e9;
    return v / 1e3;
}

std::optional<RtIter::Entry> RtIter::next() {
    while (pos_ + 4 <= buf_.size()) {
        const uint8_t* msg = buf_.data() + pos_;
        size_t mlen = le16(msg);
        if (mlen < 4 || mlen > buf_.size() - pos_) return std::nullopt;
        pos_ += mlen;
        if (msg[3] != 0x12 || mlen < 32 + 80) continue;  // RTM_IFINFO2
        return Entry{.index = le16(msg + 12),
                     .flags = le32(msg + 8),
                     .ibytes = le64(msg + 32 + 64),
                     .obytes = le64(msg + 32 + 72)};
    }
    return std::nullopt;
}

}  // namespace mac

namespace {

using namespace darwin;
using mac::TempKind;

constexpr size_t kMaxCores = 64;
constexpr size_t kMaxNets = 8;
constexpr size_t kMaxDisks = 4;
constexpr size_t kMaxTemps = 16;
constexpr uint64_t kIorEveryNs = 3900ULL * 1000000ULL;
constexpr uint64_t kSec = 1000000000ULL;

constexpr std::array<std::string_view, 10> kProfNames = {"scan",     "cpu",     "mem",   "net",     "disk",
                                                         "ioreport", "battery", "temps", "thermal", "procs"};

// ------------------------------------------------------------ private APIs (dlsym)

struct IOReportApi {
    DlLib lib;
    CFDictionaryRef (*copyChannelsInGroup)(CFStringRef, CFStringRef, uint64_t, uint64_t, uint64_t) = nullptr;
    void (*mergeChannels)(CFDictionaryRef, CFDictionaryRef, CFTypeRef) = nullptr;
    void* (*createSubscription)(void*, CFMutableDictionaryRef, CFMutableDictionaryRef*, uint64_t, CFTypeRef) = nullptr;
    CFDictionaryRef (*createSamples)(void*, CFMutableDictionaryRef, CFTypeRef) = nullptr;
    CFDictionaryRef (*createSamplesDelta)(CFDictionaryRef, CFDictionaryRef, CFTypeRef) = nullptr;
    CFStringRef (*channelGetGroup)(CFDictionaryRef) = nullptr;
    CFStringRef (*channelGetChannelName)(CFDictionaryRef) = nullptr;
    CFStringRef (*channelGetUnitLabel)(CFDictionaryRef) = nullptr;
    int64_t (*simpleGetIntegerValue)(CFDictionaryRef, int32_t) = nullptr;
    int32_t (*stateGetCount)(CFDictionaryRef) = nullptr;
    CFStringRef (*stateGetNameForIndex)(CFDictionaryRef, int32_t) = nullptr;
    int64_t (*stateGetResidency)(CFDictionaryRef, int32_t) = nullptr;

    bool load() {
        lib = DlLib("/usr/lib/libIOReport.dylib");
        return lib.sym("IOReportCopyChannelsInGroup", copyChannelsInGroup) &&
               lib.sym("IOReportMergeChannels", mergeChannels) &&
               lib.sym("IOReportCreateSubscription", createSubscription) &&
               lib.sym("IOReportCreateSamples", createSamples) &&
               lib.sym("IOReportCreateSamplesDelta", createSamplesDelta) &&
               lib.sym("IOReportChannelGetGroup", channelGetGroup) &&
               lib.sym("IOReportChannelGetChannelName", channelGetChannelName) &&
               lib.sym("IOReportChannelGetUnitLabel", channelGetUnitLabel) &&
               lib.sym("IOReportSimpleGetIntegerValue", simpleGetIntegerValue) &&
               lib.sym("IOReportStateGetCount", stateGetCount) &&
               lib.sym("IOReportStateGetNameForIndex", stateGetNameForIndex) &&
               lib.sym("IOReportStateGetResidency", stateGetResidency);
    }
};

struct HidApi {
    DlLib lib;
    void* (*clientCreate)(CFAllocatorRef) = nullptr;
    int (*setMatching)(void*, CFDictionaryRef) = nullptr;
    CFArrayRef (*copyServices)(void*) = nullptr;
    CFTypeRef (*serviceCopyProperty)(const void*, CFStringRef) = nullptr;
    CFTypeRef (*serviceCopyEvent)(const void*, int64_t, int32_t, int64_t) = nullptr;
    double (*eventGetFloatValue)(CFTypeRef, int32_t) = nullptr;

    bool load() {
        lib = DlLib("/System/Library/Frameworks/IOKit.framework/IOKit");
        return lib.sym("IOHIDEventSystemClientCreate", clientCreate) &&
               lib.sym("IOHIDEventSystemClientSetMatching", setMatching) &&
               lib.sym("IOHIDEventSystemClientCopyServices", copyServices) &&
               lib.sym("IOHIDServiceClientCopyProperty", serviceCopyProperty) &&
               lib.sym("IOHIDServiceClientCopyEvent", serviceCopyEvent) &&
               lib.sym("IOHIDEventGetFloatValue", eventGetFloatValue);
    }
};

struct ScApi {
    DlLib lib;
    CFArrayRef (*copyAll)() = nullptr;
    CFStringRef (*getBSDName)(const void*) = nullptr;
    CFStringRef (*getType)(const void*) = nullptr;

    bool load() {
        lib = DlLib("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration");
        return lib.sym("SCNetworkInterfaceCopyAll", copyAll) && lib.sym("SCNetworkInterfaceGetBSDName", getBSDName) &&
               lib.sym("SCNetworkInterfaceGetInterfaceType", getType);
    }
};

// ------------------------------------------------------------ SMC
// AppleSMC user client (no root needed), as used by macmon: open the
// "AppleSMCKeysEndpoint" service and call selector 2 with SMCKeyData_t.

struct SmcKeyData {
    uint32_t key = 0;
    uint8_t vers[8] = {};
    uint8_t plimit[16] = {};
    uint32_t info_size = 0, info_type = 0;
    uint8_t info_attr = 0, pad0[3] = {};
    uint8_t result = 0, status = 0, data8 = 0, pad1 = 0;
    uint32_t data32 = 0;
    uint8_t bytes[32] = {};
};
static_assert(sizeof(SmcKeyData) == 80, "SMCKeyData_t must be 80 bytes");

constexpr uint32_t fourcc(const char (&k)[5]) {
    return uint32_t(uint8_t(k[0])) << 24 | uint32_t(uint8_t(k[1])) << 16 | uint32_t(uint8_t(k[2])) << 8 | uint8_t(k[3]);
}

using SmcInfo = std::array<uint32_t, 2>;  // size, type

class Smc {
public:
    static std::optional<Smc> open() {
        io_iterator_t raw = 0;
        if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("AppleSMC"), &raw) != KERN_SUCCESS)
            return std::nullopt;
        IOObj it(raw);
        while (io_object_t o = IOIteratorNext(it.get())) {
            IOObj svc(o);
            io_name_t nb{};
            if (IORegistryEntryGetName(svc.get(), nb) != KERN_SUCCESS || std::string_view(nb) != "AppleSMCKeysEndpoint")
                continue;
            io_connect_t c = 0;
            if (IOServiceOpen(svc.get(), mach_task_self(), 0, &c) != KERN_SUCCESS) return std::nullopt;
            return Smc(IOConn(c));
        }
        return std::nullopt;
    }

    // Key info (size, type), or nullopt if the key does not exist.
    std::optional<SmcInfo> key_info(uint32_t key) const {
        SmcKeyData in;
        in.key = key;
        in.data8 = 9;
        auto out = call(in);
        if (!out) return std::nullopt;
        return SmcInfo{out->info_size, out->info_type};
    }

    // Read a 'flt ' key (little-endian f32); `info` comes from key_info.
    std::optional<float> read_float(uint32_t key, SmcInfo info) const {
        if (info[0] != 4 || info[1] != fourcc("flt ")) return std::nullopt;
        SmcKeyData in;
        in.key = key;
        in.info_size = info[0];
        in.info_type = info[1];
        in.data8 = 5;
        auto out = call(in);
        if (!out) return std::nullopt;
        float v;
        std::memcpy(&v, out->bytes, 4);  // little-endian on arm64 and x86-64
        if (!std::isfinite(v)) return std::nullopt;
        return v;
    }

    // The key at `index` (0 .. key_count), for enumeration.
    std::optional<uint32_t> key_at(uint32_t index) const {
        SmcKeyData in;
        in.data8 = 8;
        in.data32 = index;
        auto out = call(in);
        if (!out) return std::nullopt;
        return out->key;
    }

    // Number of keys ('#KEY', big-endian ui32).
    uint32_t key_count() const {
        auto inf = key_info(fourcc("#KEY"));
        if (!inf) return 0;
        SmcKeyData in;
        in.key = fourcc("#KEY");
        in.info_size = (*inf)[0];
        in.info_type = (*inf)[1];
        in.data8 = 5;
        auto out = call(in);
        if (!out) return 0;
        return uint32_t(out->bytes[0]) << 24 | uint32_t(out->bytes[1]) << 16 | uint32_t(out->bytes[2]) << 8 | out->bytes[3];
    }

    static bool numeric_type(SmcInfo info) {
        switch (info[1]) {
        case fourcc("flt "): return info[0] == 4;
        case fourcc("sp78"):
        case fourcc("fpe2"):
        case fourcc("ui16"): return info[0] == 2;
        case fourcc("ui8 "): return info[0] == 1;
        case fourcc("ui32"): return info[0] == 4;
        default: return false;
        }
    }

    // Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
    // (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
    std::optional<double> read_value(uint32_t key, SmcInfo info) const {
        if (!numeric_type(info)) return std::nullopt;
        if (info[1] == fourcc("flt ")) {
            auto f = read_float(key, info);
            if (!f) return std::nullopt;
            return double(*f);
        }
        SmcKeyData in;
        in.key = key;
        in.info_size = info[0];
        in.info_type = info[1];
        in.data8 = 5;
        auto out = call(in);
        if (!out) return std::nullopt;
        const uint8_t* b = out->bytes;
        switch (info[1]) {
        case fourcc("sp78"): return double(int16_t(uint16_t(b[0] << 8 | b[1]))) / 256;
        case fourcc("fpe2"): return double(uint16_t(b[0] << 8 | b[1])) / 4;
        case fourcc("ui8 "): return double(b[0]);
        case fourcc("ui16"): return double(uint16_t(b[0] << 8 | b[1]));
        case fourcc("ui32"): return double(uint32_t(b[0]) << 24 | uint32_t(b[1]) << 16 | uint32_t(b[2]) << 8 | b[3]);
        default: return std::nullopt;
        }
    }

private:
    explicit Smc(IOConn c) : conn_(std::move(c)) {}
    std::optional<SmcKeyData> call(const SmcKeyData& in) const {
        SmcKeyData out;
        size_t sz = sizeof out;
        if (IOConnectCallStructMethod(conn_.get(), 2, &in, sizeof in, &out, &sz) != KERN_SUCCESS) return std::nullopt;
        if (out.result != 0) return std::nullopt;
        return out;
    }
    IOConn conn_;
};

// ------------------------------------------------------------ small helpers

uint64_t cpu_ns() {
    timespec ts{};
    clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
    return uint64_t(ts.tv_sec) * kSec + uint64_t(ts.tv_nsec);
}

template <class T>
std::optional<T> sysctl_int(const char* name) {
    T v = 0;
    size_t len = sizeof v;
    if (sysctlbyname(name, &v, &len, nullptr, 0) != 0) return std::nullopt;
    return v;
}

std::optional<std::string> sysctl_str(const char* name) {
    std::array<char, 128> buf{};
    size_t len = buf.size();
    if (sysctlbyname(name, buf.data(), &len, nullptr, 0) != 0 || len == 0) return std::nullopt;
    std::string_view sv(buf.data(), len);
    return std::string(sv.substr(0, sv.find('\0')));
}

constexpr uint64_t sat_subu(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }
constexpr uint64_t sat_addu(uint64_t a, uint64_t b) { return a > UINT64_MAX - b ? UINT64_MAX : a + b; }

using IfAddrs = std::unique_ptr<ifaddrs, decltype(&freeifaddrs)>;
IfAddrs get_ifaddrs() {
    ifaddrs* head = nullptr;
    if (getifaddrs(&head) != 0) head = nullptr;
    return {head, &freeifaddrs};
}

std::optional<std::string> ipv4_of(std::string_view name) {
    auto ifs = get_ifaddrs();
    for (ifaddrs* it = ifs.get(); it; it = it->ifa_next) {
        if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET || name != it->ifa_name) continue;
        sockaddr_in sin;
        std::memcpy(&sin, it->ifa_addr, sizeof sin);
        std::array<char, INET_ADDRSTRLEN> b{};
        if (inet_ntop(AF_INET, &sin.sin_addr, b.data(), b.size())) return std::string(b.data());
        return std::nullopt;
    }
    return std::nullopt;
}

// ------------------------------------------------------------ the collector

struct Net {
    std::string name;
    std::string_view kind;  // a literal
    uint32_t index = 0, rx = 0, tx = 0, rxt = 0, txt = 0;
    std::optional<std::array<uint64_t, 2>> prev;
    bool seen = false;
};

struct Disk {
    IOObj obj;
    std::string name;
    uint32_t r = 0, w = 0, u = 0;
    std::optional<std::array<uint64_t, 3>> prev;
};

struct Temp {
    const void* svc;  // borrowed from hid_services_
    TempKind kind;
};

using Ticks = std::array<uint32_t, 4>;  // user, system, idle, nice

class MacCollector final : public Collector {
public:
    explicit MacCollector(Registry& reg);
    Result<> sample(Sample& s) override;
    void info(std::string& out) override;
    void sensor_list(std::string& out, const Sample& s) override;
    void profile(bool enable, size_t n) override;

private:
    struct Keys {
        CF<CFStringRef> stats = cfstr("Statistics"), bytes_r = cfstr("Bytes (Read)"), bytes_w = cfstr("Bytes (Write)"),
                        time_r = cfstr("Total Time (Read)"), time_w = cfstr("Total Time (Write)"),
                        bsd = cfstr("BSD Name"), telemetry = cfstr("PowerTelemetryData"),
                        sys_load = cfstr("SystemLoad"), cur_cap = cfstr("CurrentCapacity"),
                        max_cap = cfstr("MaxCapacity"), ext = cfstr("ExternalConnected"),
                        channels = cfstr("IOReportChannels"), product = cfstr("Product"),
                        proto_chars = cfstr("Protocol Characteristics"), phys_ic = cfstr("Physical Interconnect"),
                        perf = cfstr("PerformanceStatistics"), gin = cfstr("In use system memory"),
                        galloc = cfstr("Alloc system memory");
        // battery details for the sensors panel
        CF<CFStringRef> voltage = cfstr("Voltage"), amperage = cfstr("Amperage"), cycles = cfstr("CycleCount"),
                        design_cycles = cfstr("DesignCycleCount9C"), to_empty = cfstr("AvgTimeToEmpty"),
                        to_full = cfstr("AvgTimeToFull"), charging = cfstr("IsCharging"), full = cfstr("FullyCharged"),
                        data = cfstr("BatteryData"), design_cap = cfstr("DesignCapacity"),
                        raw_max = cfstr("AppleRawMaxCapacity"), nominal = cfstr("NominalChargeCapacity"),
                        adapter = cfstr("AdapterDetails"), watts = cfstr("Watts"), temp = cfstr("Temperature");
    };

    struct Ids {
        uint32_t cpu, usr, sys, nice, cpu_e, cpu_p, load1, load5, load15, mtotal, mavail, mused, mcache, mapp, mwired,
            mcomp, mfree, swtotal, swused, swin, swout, majflt, procs;
        std::array<uint32_t, 3> ag;
        uint32_t p_cpu, p_gpu, p_ane, p_dram, p_sys, p_disp, gmem, gmemt, gpu_u;
        std::array<uint32_t, 4> t;
        uint32_t batt, ac, thermal;
    };

    void init_ioreport();
    void init_temps();
    void init_smc();
    void scan();
    void scan_nets();
    void scan_disks();
    std::span<const uint8_t> rt_fetch();
    bool is_virtual(io_object_t obj) const;
    std::optional<std::array<uint64_t, 3>> disk_stats(io_object_t obj) const;

    void sample_cpu(Sample& s);
    void sample_mem(Sample& s, double dt);
    void sample_net(Sample& s, double dt);
    void sample_disk(Sample& s, double dt);
    void sample_power(uint64_t now_ns);
    void sample_smc(Sample& s);
    void sample_battery(Sample& s);
    void sample_gpu_mem(Sample& s);
    std::optional<int64_t> batt_prop(CFStringRef key) const;
    void read_temps();
    void scan_procs(Sample& s);
    void init_fans();
    void read_fans();
    std::optional<double> battery_watts() const;
    std::optional<sensors::Battery> battery(const Sample& s) const;
    void enumerate_smc();

    void mark(size_t slot, uint64_t& t) {
        uint64_t n = cpu_ns();
        prof_ns_[slot] += n - t;
        t = n;
    }

    Registry& reg_;
    MachPort host_{mach_host_self()};
    // dlopen'd libraries first: destroyed after the CF objects they made
    IOReportApi ior_;
    bool have_ior_ = false;
    HidApi hid_;
    bool have_hid_ = false;
    ScApi sc_;
    bool have_sc_ = false;
    Keys k_;
    Fs fs_;

    uint64_t page_ = 16384, mem_total_ = 0;
    size_t ncores_ = 1, n_e_ = 0;
    std::string cpu_name_;
    Ids id_{};
    std::vector<uint32_t> core_ids_;

    std::optional<Smc> smc_;
    std::optional<SmcInfo> smc_sys_, smc_disp_;
    uint32_t smc_disp_key_ = 0;
    bool sys_from_smc_ = false;
    IOObj agx_, batt_;

    std::vector<Ticks> prev_;
    bool have_prev_ = false;
    std::optional<vm_statistics64_data_t> prev_vm_;
    uint64_t prev_ns_ = 0;
    std::vector<Net> nets_;
    std::vector<Disk> disks_;
    std::vector<uint8_t> rtbuf_ = std::vector<uint8_t>(64 * 1024);
    uint64_t last_scan_ = 0, last_slow_ = 0, last_procs_ = 0;
    std::vector<pid_t> pids_;

    // IOReport
    CF<CFMutableDictionaryRef> ior_chans_, ior_subbed_;
    CF<void*> ior_sub_;
    CF<CFDictionaryRef> ior_prev_;
    uint64_t ior_prev_ns_ = 0;
    std::array<std::optional<double>, 5> power_last_{};  // cpu gpu ane dram W, gpu util %
    std::array<uint32_t, 5> power_ids_{};

    // temperatures
    CF<void*> hid_client_;
    CF<CFArrayRef> hid_services_;
    std::vector<Temp> temps_;
    std::array<std::optional<double>, 4> temp_last_{};

    // fans (SMC F<n>Ac) and battery power, every 10 s
    static constexpr size_t kMaxFans = 4;
    struct Fan {
        SmcInfo info;
        uint32_t id;
        std::optional<double> max, min, last;
    };
    std::vector<Fan> fans_;
    std::optional<uint32_t> batt_w_id_;
    std::optional<double> batt_w_last_;
    // sensors panel: every SMC temperature, power, voltage and current key
    struct SmcKey {
        uint32_t key;
        SmcInfo info;
        std::string_view group, what;
        std::optional<double> value;
        bool rail;  // P/V/I (8 per refresh) or a temperature (40 per refresh)
    };
    std::vector<SmcKey> smc_list_;
    bool smc_enumerated_ = false;
    uint64_t smc_temps_ns_ = 0;
    size_t smc_tcur_ = 0, smc_rcur_ = 0;

    NotifyToken thermal_{"com.apple.system.thermalpressurelevel"};
    std::array<uint64_t, kProfNames.size()> prof_ns_{};
};

MacCollector::MacCollector(Registry& reg) : reg_(reg) {
    page_ = sysctl_int<uint64_t>("hw.pagesize").value_or(16384);
    mem_total_ = sysctl_int<uint64_t>("hw.memsize").value_or(0);
    ncores_ = std::clamp<size_t>(sysctl_int<uint32_t>("hw.ncpu").value_or(1), 1, kMaxCores);
    // on Apple Silicon the efficiency cores come first
    if (sysctl_int<uint32_t>("hw.nperflevels").value_or(1) > 1)
        n_e_ = std::min<size_t>(sysctl_int<uint32_t>("hw.perflevel1.logicalcpu").value_or(0), ncores_);
    // as Zig: at most 32 bytes, never cut inside a UTF-8 character (long
    // Intel brand strings lose their tail in cpu= and gpu.m0=)
    cpu_name_ = utf8_prefix(sysctl_str("machdep.cpu.brand_string").value_or("Mac"), 32);
    Registry& r = reg;
    id_ = Ids{
        .cpu = r.add("cpu", 10),
        .usr = r.add("cpu.usr", 1),
        .sys = r.add("cpu.sys", 1),
        .nice = r.add("cpu.nice", 1),
        .cpu_e = r.add("cpu.e", 1),
        .cpu_p = r.add("cpu.p", 1),
        .load1 = r.add("load1", 100),
        .load5 = r.add("load5", 100),
        .load15 = r.add("load15", 100),
        .mtotal = r.add("mem.total", 1),
        .mavail = r.add("mem.avail", 1),
        .mused = r.add("mem.used", 1),
        .mcache = r.add("mem.cache", 1),
        .mapp = r.add("mem.app", 1),
        .mwired = r.add("mem.wired", 1),
        .mcomp = r.add("mem.comp", 1),
        .mfree = r.add("mem.free", 1),
        .swtotal = r.add("swap.total", 1),
        .swused = r.add("swap.used", 1),
        .swin = r.add("swap.in", 1),
        .swout = r.add("swap.out", 1),
        .majflt = r.add("majflt", 1),
        .procs = r.add("procs", 1),
        .ag = {r.add("ag.claude", 1), r.add("ag.codex", 1), r.add("ag.node", 1)},
        .p_cpu = r.add("p.cpu", 10),
        .p_gpu = r.add("p.gpu", 10),
        .p_ane = r.add("p.ane", 10),
        .p_dram = r.add("p.dram", 10),
        .p_sys = r.add("p.sys", 10),
        .p_disp = r.add("p.display", 10),
        .gmem = r.add("m0.mem", 1),
        .gmemt = r.add("m0.memt", 1),
        .gpu_u = r.add("m0.u", 1),
        .t = {r.add("t.cpu", 1), r.add("m0.t", 1), r.add("t.ssd", 1), r.add("t.batt", 1)},
        .batt = r.add("batt", 1),
        .ac = r.add("ac", 1),
        .thermal = r.add("thermal", 1),
    };
    core_ids_.reserve(ncores_);
    for (size_t i = 0; i < ncores_; i++) core_ids_.push_back(r.addf(1, "c.{}", i));
    prev_.resize(ncores_);
    power_ids_ = {id_.p_cpu, id_.p_gpu, id_.p_ane, id_.p_dram, id_.gpu_u};
    init_ioreport();
    init_temps();
    batt_.reset(IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AppleSmartBattery")));
    init_smc();
    if (batt_) batt_w_id_ = reg.add("batt.w", 10);
    init_fans();
    agx_.reset(IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AGXAccelerator")));
    have_sc_ = sc_.load();
    scan();
    // init just scanned: the first sample need not scan again
    last_scan_ = mono_ns();
}

// ------------------------------------------------------------ setup

void MacCollector::init_ioreport() {
    if (!ior_.load()) return;
    const IOReportApi& r = ior_;
    struct Group {
        const char* group;
        const char* sub;
    };
    static constexpr Group groups[] = {{"Energy Model", nullptr}, {"GPU Stats", "GPU Performance States"}};
    CF<CFMutableDictionaryRef> all;
    for (const auto& g : groups) {
        auto g0 = cfstr(g.group);
        CF<CFStringRef> g1;
        if (g.sub) g1 = cfstr(g.sub);
        auto ch = adopt(r.copyChannelsInGroup(g0.get(), g1.get(), 0, 0, 0));
        if (!ch) continue;
        if (!all) all = adopt(CFDictionaryCreateMutableCopy(nullptr, CFDictionaryGetCount(ch.get()), ch.get()));
        else r.mergeChannels(all.get(), ch.get(), nullptr);
    }
    if (!all) return;
    // Subscribe only to the channels we read: sampling cost scales with the
    // channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
    auto ch = adopt(CFDictionaryCreateMutableCopy(nullptr, 0, all.get()));
    if (!ch) return;
    CFTypeRef arr = CFDictionaryGetValue(all.get(), k_.channels.get());
    if (is_array(arr)) {
        auto keep = adopt(CFArrayCreateMutable(nullptr, 0, &kCFTypeArrayCallBacks));
        if (!keep) return;
        auto a = static_cast<CFArrayRef>(arr);
        for (CFIndex i = 0, n = CFArrayGetCount(a); i < n; i++) {
            auto it = static_cast<CFDictionaryRef>(CFArrayGetValueAtIndex(a, i));
            if (!it) continue;
            std::array<char, 64> nb;
            if (mac::want_channel(cf_str(r.channelGetChannelName(it), nb))) CFArrayAppendValue(keep.get(), it);
        }
        CFDictionarySetValue(ch.get(), k_.channels.get(), keep.get());
    }
    CFMutableDictionaryRef subbed = nullptr;
    auto sub = adopt(r.createSubscription(nullptr, ch.get(), &subbed, 0, nullptr));
    ior_subbed_ = adopt(subbed);
    if (!sub) return;
    ior_sub_ = std::move(sub);
    ior_chans_ = std::move(ch);
    have_ior_ = true;
}

void MacCollector::init_temps() {
    if (!hid_.load()) return;
    auto cl = adopt(hid_.clientCreate(kCFAllocatorDefault));
    if (!cl) return;
    auto match = adopt(
        CFDictionaryCreateMutable(nullptr, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks));
    if (!match) return;
    int32_t page = 0xff00, usage = 5;
    auto np = adopt(CFNumberCreate(nullptr, kCFNumberSInt32Type, &page));
    auto nu = adopt(CFNumberCreate(nullptr, kCFNumberSInt32Type, &usage));
    if (!np || !nu) return;
    CFDictionarySetValue(match.get(), cfstr("PrimaryUsagePage").get(), np.get());
    CFDictionarySetValue(match.get(), cfstr("PrimaryUsage").get(), nu.get());
    hid_.setMatching(cl.get(), match.get());
    auto svcs = adopt(hid_.copyServices(cl.get()));
    if (!svcs) return;
    // keep a handful of sensors per kind: reading each one is an IPC
    std::array<size_t, 4> per{};
    for (CFIndex i = 0, n = CFArrayGetCount(svcs.get()); i < n; i++) {
        const void* s = CFArrayGetValueAtIndex(svcs.get(), i);
        if (!s) continue;
        auto p = adopt(hid_.serviceCopyProperty(s, k_.product.get()));
        if (!p) continue;
        std::array<char, 96> nb;
        auto kind = mac::classify_temp(cf_str(p.get(), nb));
        if (!kind) continue;
        size_t ki = size_t(*kind);
        size_t cap = *kind == TempKind::Cpu ? 6 : *kind == TempKind::Gpu ? 4 : 1;
        if (per[ki] >= cap || temps_.size() == kMaxTemps) continue;
        per[ki]++;
        temps_.push_back({s, *kind});
    }
    hid_client_ = std::move(cl);
    hid_services_ = std::move(svcs);
    have_hid_ = true;
}

// SMC power keys (as macmon reads them): PSTR = whole-system power, PDBR
// (M1-M4) or PBwo (M5) = built-in display backlight. Both are instantaneous
// watts, read every sample.
void MacCollector::init_smc() {
    auto sm = Smc::open();
    if (!sm) return;
    smc_sys_ = sm->key_info(fourcc("PSTR"));
    for (uint32_t key : {fourcc("PDBR"), fourcc("PBwo")}) {
        if (auto inf = sm->key_info(key)) {
            smc_disp_key_ = key;
            smc_disp_ = inf;
            break;
        }
    }
    // kept open even without power keys: fans and the sensors panel use it
    smc_ = std::move(sm);
}

// Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits).
void MacCollector::init_fans() {
    if (!smc_) return;
    size_t n = 0;
    if (auto inf = smc_->key_info(fourcc("FNum"))) {
        auto v = smc_->read_value(fourcc("FNum"), *inf).value_or(0);
        n = v <= 0 ? 0 : v >= double(kMaxFans) ? kMaxFans : size_t(v);
    }
    auto key4 = [](std::string_view k) {
        return uint32_t(uint8_t(k[0])) << 24 | uint32_t(uint8_t(k[1])) << 16 | uint32_t(uint8_t(k[2])) << 8 | uint8_t(k[3]);
    };
    for (size_t i = 0; i < std::min(n, kMaxFans); i++) {
        const uint32_t key = key4(std::format("F{}Ac", i));
        auto inf = smc_->key_info(key);
        if (!inf || !Smc::numeric_type(*inf)) continue;
        Fan f{*inf, reg_.addf(1, "fan.{}", fans_.size()), {}, {}, {}};
        for (char ch : {'x', 'n'}) {
            const uint32_t lk = key4(std::format("F{}M{}", i, ch));
            auto li = smc_->key_info(lk);
            if (!li) continue;
            auto v = smc_->read_value(lk, *li);
            (ch == 'x' ? f.max : f.min) = v;
        }
        fans_.push_back(f);
    }
}

void MacCollector::read_fans() {
    if (!smc_) return;
    for (size_t k = 0; k < fans_.size(); k++) {
        // as Zig: the k-th kept fan reads F<k>Ac
        const std::string kb = std::format("F{}Ac", k);
        const uint32_t key = uint32_t(uint8_t(kb[0])) << 24 | uint32_t(uint8_t(kb[1])) << 16 | uint32_t(uint8_t(kb[2])) << 8 | uint8_t(kb[3]);
        auto v = smc_->read_value(key, fans_[k].info);
        fans_[k].last = v && *v >= 0 && *v < 30000 ? v : std::nullopt;
    }
}

// Battery power: + charging, - discharging (Voltage mV x Amperage mA).
std::optional<double> MacCollector::battery_watts() const {
    if (!batt_) return std::nullopt;
    auto v = batt_prop(k_.voltage.get());
    if (!v) return std::nullopt;
    auto a = batt_prop(k_.amperage.get());
    if (!a) return std::nullopt;
    return double(*v) * double(*a) / 1e6;
}

std::optional<sensors::Battery> MacCollector::battery(const Sample& s) const {
    if (!batt_) return std::nullopt;
    sensors::Battery b;
    auto cur = batt_prop(k_.cur_cap.get());
    auto max = batt_prop(k_.max_cap.get());
    if (cur && max && *max > 0) b.pct = 100 * double(*cur) / double(*max);
    auto f = [](std::optional<int64_t> v) -> std::optional<double> {
        if (!v) return std::nullopt;
        return double(*v);
    };
    b.cycles = f(batt_prop(k_.cycles.get()));
    b.design_cycles = f(batt_prop(k_.design_cycles.get()));
    if (auto v = batt_prop(k_.voltage.get())) b.volts = double(*v) / 1000;
    if (auto a = batt_prop(k_.amperage.get())) b.amps = double(*a) / 1000;
    if (b.volts && b.amps) b.watts = *b.volts * *b.amps;
    const bool ext = batt_prop(k_.ext.get()).value_or(0) != 0;
    const bool charging = batt_prop(k_.charging.get()).value_or(0) != 0;
    const bool full = batt_prop(k_.full.get()).value_or(0) != 0;
    b.state = charging ? "charging" : full ? "full" : ext ? "on AC, not charging" : "discharging";
    std::optional<int64_t> mins;
    if (charging) mins = batt_prop(k_.to_full.get());
    else if (!ext) mins = batt_prop(k_.to_empty.get());
    if (mins && *mins > 0 && *mins < 65535) b.minutes = double(*mins);
    if (auto dd = adopt(IORegistryEntryCreateCFProperty(batt_.get(), k_.data.get(), nullptr, 0)); is_dict(dd.get())) {
        auto d = static_cast<CFDictionaryRef>(dd.get());
        auto design = dict_i64(d, k_.design_cap.get());
        auto raw = dict_i64(d, k_.raw_max.get());
        if (!raw) raw = dict_i64(d, k_.nominal.get());
        b.design_mah = f(design);
        b.full_mah = f(raw);
        if (design && raw && *design > 0) b.health = 100 * double(*raw) / double(*design);
    }
    if (auto ad = adopt(IORegistryEntryCreateCFProperty(batt_.get(), k_.adapter.get(), nullptr, 0)); ext && is_dict(ad.get()))
        b.adapter_w = f(dict_i64(static_cast<CFDictionaryRef>(ad.get()), k_.watts.get()));
    // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
    if (auto t = batt_prop(k_.temp.get())) b.temp = double(*t) / 100;
    else if (s.get(id_.t[3]) != kMissing) b.temp = double(s.get(id_.t[3]));
    return b;
}

// Every SMC temperature, power, voltage and current key, once (about 0.4 s
// on an M1 Pro: 2000+ keys, one call each).
void MacCollector::enumerate_smc() {
    smc_enumerated_ = true;
    if (!smc_) return;
    const uint32_t n = smc_->key_count();
    for (uint32_t i = 0; i < n && i < 8192; i++) {
        auto key = smc_->key_at(i);
        if (!key) continue;
        const char kb[4] = {char(*key >> 24), char(*key >> 16), char(*key >> 8), char(*key)};
        auto grp = sensors::smc_group(std::string_view(kb, 4));
        if (!grp) continue;
        auto inf = smc_->key_info(*key);
        if (!inf || !Smc::numeric_type(*inf)) continue;
        auto v = smc_->read_value(*key, *inf);
        if (!v) continue;
        if (!sensors::smc_plausible(kb[0], *v)) continue;
        smc_list_.push_back({*key, *inf, grp->group, grp->what, v, kb[0] != 'T'});
    }
    smc_temps_ns_ = mono_ns();
}

// Sensor list for the sensors panel. SMC reads cost about 90 us each and
// there are hundreds of keys, so each refresh (at most every 4 s) re-reads
// a slice of them in turn: 40 temperatures and 8 rails.
void MacCollector::sensor_list(std::string& out, const Sample& s) {
    if (!smc_enumerated_) enumerate_smc();
    const uint64_t now = mono_ns();
    if (now - std::min(now, smc_temps_ns_) >= 4 * kSec) {
        smc_temps_ns_ = now;
        if (smc_) {
            const size_t n = smc_list_.size();
            size_t temps = 0, rails = 0;
            for (size_t i = 0; i < n && temps < 40; i++) {
                smc_tcur_ = (smc_tcur_ + 1) % n;
                auto& k = smc_list_[smc_tcur_];
                if (k.rail) continue;
                k.value = smc_->read_value(k.key, k.info);
                temps++;
            }
            for (size_t i = 0; i < n && rails < 8; i++) {
                smc_rcur_ = (smc_rcur_ + 1) % n;
                auto& k = smc_list_[smc_rcur_];
                if (!k.rail) continue;
                k.value = smc_->read_value(k.key, k.info);
                rails++;
            }
        }
    }
    for (const auto& k : smc_list_) {
        const char kb[4] = {char(k.key >> 24), char(k.key >> 16), char(k.key >> 8), char(k.key)};
        const std::string_view ks(kb, 4);
        const std::string label = k.what.empty() ? std::string(ks) : std::format("{} {}", k.what, ks);
        const std::string_view unit = kb[0] == 'T' ? "C" : kb[0] == 'P' ? "W" : kb[0] == 'V' ? "V" : "A";
        std::optional<double> v;
        if (k.value && sensors::smc_plausible(kb[0], *k.value)) v = k.value;
        sensors::write_row(out, k.group, label, unit, v, std::nullopt);
    }
    for (size_t k = 0; k < fans_.size(); k++)
        sensors::write_row(out, "fans", std::format("Fan {}", k + 1), "rpm", fans_[k].last, fans_[k].max);
    if (auto b = battery(s)) b->write(out);
}

// Discover interfaces and disks (startup and every 60 s).
void MacCollector::scan() {
    scan_nets();
    if (disks_.empty()) scan_disks();
}

void MacCollector::scan_nets() {
    // interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
    std::vector<std::string> wifi, ether;
    if (have_sc_) {
        if (auto all = adopt(sc_.copyAll())) {
            for (CFIndex i = 0, n = CFArrayGetCount(all.get()); i < n; i++) {
                const void* ifc = CFArrayGetValueAtIndex(all.get(), i);
                if (!ifc) continue;
                std::array<char, 32> b1, b2;
                auto bsd = cf_str(sc_.getBSDName(ifc), b1);
                auto ty = cf_str(sc_.getType(ifc), b2);
                if (bsd.empty()) continue;
                if (ty == "IEEE80211" && wifi.size() < 8) wifi.emplace_back(bsd);
                else if (ty == "Ethernet" && ether.size() < 8) ether.emplace_back(bsd);
            }
        }
    }
    // Tailscale: utun with an IPv4 address in 100.64.0.0/10
    std::string ts_name;
    {
        auto ifs = get_ifaddrs();
        for (ifaddrs* it = ifs.get(); it; it = it->ifa_next) {
            if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET) continue;
            sockaddr_in sin;
            std::memcpy(&sin, it->ifa_addr, sizeof sin);
            auto a = reinterpret_cast<const uint8_t*>(&sin.sin_addr);
            if (std::string_view(it->ifa_name).starts_with("utun") && mac::is_cgnat(a[0], a[1])) ts_name = it->ifa_name;
        }
    }
    for (auto& n : nets_) n.seen = false;
    mac::RtIter it(rt_fetch());
    while (auto e = it.next()) {
        std::array<char, IF_NAMESIZE + 1> nb{};
        if (!if_indextoname(e->index, nb.data())) continue;
        std::string_view name(nb.data());
        std::string_view kind;
        if (!ts_name.empty() && name == ts_name) kind = "tailscale";
        else if (std::ranges::find(wifi, name) != wifi.end()) kind = "wifi";
        else if (std::ranges::find(ether, name) != ether.end()) kind = "ether";
        else continue;
        // only interfaces that are up and have carried traffic
        if (!(e->flags & 1) || (e->ibytes == 0 && e->obytes == 0)) continue;
        auto found = std::ranges::find(nets_, name, &Net::name);
        if (found != nets_.end()) {
            found->seen = true;
            found->index = e->index;
            continue;
        }
        if (nets_.size() == kMaxNets) continue;
        Net& n = nets_.emplace_back();
        n.index = e->index;
        n.seen = true;
        n.name = name;
        n.kind = kind;
        n.rx = reg_.addf(1, "n.{}.rx", name);
        n.tx = reg_.addf(1, "n.{}.tx", name);
        n.rxt = reg_.addf(1, "n.{}.rxtot", name);
        n.txt = reg_.addf(1, "n.{}.txtot", name);
    }
}

void MacCollector::scan_disks() {
    io_iterator_t raw = 0;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("IOBlockStorageDriver"), &raw) != KERN_SUCCESS)
        return;
    IOObj iter(raw);
    while (io_object_t o = IOIteratorNext(iter.get())) {
        IOObj obj(o);
        std::string nm;
        io_registry_entry_t c = 0;
        if (IORegistryEntryGetChildEntry(obj.get(), kIOServicePlane, &c) == KERN_SUCCESS) {
            IOObj child(c);
            auto p = adopt(IORegistryEntryCreateCFProperty(child.get(), k_.bsd.get(), nullptr, 0));
            std::array<char, 32> b;
            nm = cf_str(p.get(), b);
        }
        // physical disks only: skip disk images ("Virtual Interface") and idle readers
        if (nm.empty() || disks_.size() == kMaxDisks || is_virtual(obj.get())) continue;
        auto st = disk_stats(obj.get());
        if (!st || sat_addu((*st)[0], (*st)[1]) == 0) continue;
        Disk& dk = disks_.emplace_back();
        dk.obj = std::move(obj);
        dk.name = nm;
        dk.r = reg_.addf(1, "d.{}.r", nm);
        dk.w = reg_.addf(1, "d.{}.w", nm);
        dk.u = reg_.addf(1, "d.{}.u", nm);
    }
}

// The interface list (NET_RT_IFLIST2), with the buffer grown to what sysctl
// says it needs; empty on failure.
std::span<const uint8_t> MacCollector::rt_fetch() {
    int mib[6] = {CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0};
    size_t need = 0;
    if (sysctl(mib, 6, nullptr, &need, nullptr, 0) == 0 && need > rtbuf_.size()) rtbuf_.resize(need + need / 4);
    size_t len = rtbuf_.size();
    if (sysctl(mib, 6, rtbuf_.data(), &len, nullptr, 0) != 0) return {};
    return {rtbuf_.data(), std::min(len, rtbuf_.size())};
}

bool MacCollector::is_virtual(io_object_t obj) const {
    auto pc = adopt(IORegistryEntrySearchCFProperty(obj, kIOServicePlane, k_.proto_chars.get(), nullptr,
                                                    kIORegistryIterateRecursively | kIORegistryIterateParents));
    if (!is_dict(pc.get())) return false;
    std::array<char, 64> b;
    return cf_str(CFDictionaryGetValue(static_cast<CFDictionaryRef>(pc.get()), k_.phys_ic.get()), b) ==
           "Virtual Interface";
}

std::optional<std::array<uint64_t, 3>> MacCollector::disk_stats(io_object_t obj) const {
    auto p = adopt(IORegistryEntryCreateCFProperty(obj, k_.stats.get(), nullptr, 0));
    if (!is_dict(p.get())) return std::nullopt;
    auto d = static_cast<CFDictionaryRef>(p.get());
    auto get = [&](const CF<CFStringRef>& key) { return uint64_t(std::max<int64_t>(dict_i64(d, key.get()).value_or(0), 0)); };
    return std::array<uint64_t, 3>{get(k_.bytes_r), get(k_.bytes_w), sat_addu(get(k_.time_r), get(k_.time_w))};
}

// ------------------------------------------------------------ sampling

Result<> MacCollector::sample(Sample& s) {
    uint64_t now = mono_ns();
    double dt = prev_ns_ > 0 ? double(now - prev_ns_) / 1e9 : 0;
    prev_ns_ = now;
    uint64_t pt = cpu_ns();
    if (now - last_scan_ > 60 * kSec) {
        last_scan_ = now;
        scan();
    }
    mark(0, pt);
    sample_cpu(s);
    std::array<double, 3> la{};
    if (getloadavg(la.data(), 3) == 3) {
        s.setf(id_.load1, 100, la[0]);
        s.setf(id_.load5, 100, la[1]);
        s.setf(id_.load15, 100, la[2]);
    }
    mark(1, pt);
    sample_mem(s, dt);
    mark(2, pt);
    sample_net(s, dt);
    mark(3, pt);
    sample_disk(s, dt);
    fs_.sample(reg_, s, now);
    mark(4, pt);
    // IOReport sampling costs ~4.5 ms of CPU (mostly inside the Energy Model
    // driver), so it runs every 4 s; counters are cumulative, so energy stays
    // exact and the held power is the 4 s average.
    if (ior_prev_ns_ == 0 || now - ior_prev_ns_ >= kIorEveryNs) sample_power(now);
    for (size_t i = 0; i < power_last_.size(); i++)
        if (power_last_[i]) s.setf(power_ids_[i], i == 4 ? 1 : 10, *power_last_[i]);
    mark(5, pt);
    // SMC first: the battery's SystemLoad is the fallback when PSTR is
    // missing or fails to read this sample
    sample_smc(s);
    sample_battery(s);
    sample_gpu_mem(s);
    mark(6, pt);
    if (last_slow_ == 0 || now - last_slow_ >= 10 * kSec) {
        last_slow_ = now;
        read_temps();
        read_fans();
        batt_w_last_ = battery_watts();
    }
    for (size_t k = 0; k < fans_.size(); k++)
        if (fans_[k].last) s.setf(fans_[k].id, 1, *fans_[k].last);
    if (batt_w_id_ && batt_w_last_) s.setf(*batt_w_id_, 10, *batt_w_last_);
    for (size_t i = 0; i < temp_last_.size(); i++)
        if (temp_last_[i]) s.setf(id_.t[i], 1, *temp_last_[i]);
    mark(7, pt);
    if (auto st = thermal_.state()) s.set(id_.thermal, int64_t(std::min<uint64_t>(*st, 100)));
    mark(8, pt);
    if (last_procs_ == 0 || now - last_procs_ >= 30 * kSec) {
        last_procs_ = now;
        scan_procs(s);
    }
    mark(9, pt);
    return {};
}

void MacCollector::sample_cpu(Sample& s) {
    natural_t ncpu = 0;
    processor_info_array_t info = nullptr;
    mach_msg_type_number_t cnt = 0;
    if (host_processor_info(host_.get(), PROCESSOR_CPU_LOAD_INFO, &ncpu, &info, &cnt) != KERN_SUCCESS || !info) return;
    ScopeExit free_info([&] {
        vm_deallocate(mach_task_self(), reinterpret_cast<vm_address_t>(info), cnt * sizeof(integer_t));
    });
    size_t n = std::min<size_t>(ncpu, ncores_);
    n = std::min<size_t>(n, cnt / CPU_STATE_MAX);
    std::array<Ticks, kMaxCores> cur;
    // CPU_STATE_USER 0, SYSTEM 1, IDLE 2, NICE 3
    for (size_t i = 0; i < n; i++)
        for (size_t k = 0; k < 4; k++) cur[i][k] = uint32_t(info[i * CPU_STATE_MAX + k]);
    if (have_prev_) {
        std::array<uint64_t, 4> tot{};
        double grp[2][2] = {{0, 0}, {0, 0}};  // [e/p][busy,total]
        for (size_t i = 0; i < n; i++) {
            std::array<uint64_t, 4> dl;
            uint64_t all = 0;
            for (size_t k = 0; k < 4; k++) {
                dl[k] = uint32_t(cur[i][k] - prev_[i][k]);  // u32 counters wrap
                tot[k] += dl[k];
                all += dl[k];
            }
            if (all == 0) continue;
            uint64_t busy = all - dl[2];
            s.setf(core_ids_[i], 1, 100 * double(busy) / double(all));
            int g = i < n_e_ ? 0 : 1;
            grp[g][0] += double(busy);
            grp[g][1] += double(all);
        }
        uint64_t all = tot[0] + tot[1] + tot[2] + tot[3];
        if (all > 0) {
            double f = 100 / double(all);
            s.setf(id_.cpu, 10, double(all - tot[2]) * f);
            s.setf(id_.usr, 1, double(tot[0]) * f);
            s.setf(id_.sys, 1, double(tot[1]) * f);
            s.setf(id_.nice, 1, double(tot[3]) * f);
        }
        if (n_e_ > 0 && grp[0][1] > 0) s.setf(id_.cpu_e, 1, 100 * grp[0][0] / grp[0][1]);
        if (n_e_ > 0 && grp[1][1] > 0) s.setf(id_.cpu_p, 1, 100 * grp[1][0] / grp[1][1]);
    }
    std::copy_n(cur.begin(), n, prev_.begin());
    have_prev_ = true;
}

void MacCollector::sample_mem(Sample& s, double dt) {
    vm_statistics64_data_t vm{};
    mach_msg_type_number_t cnt = HOST_VM_INFO64_COUNT;
    if (host_statistics64(host_.get(), HOST_VM_INFO64, reinterpret_cast<host_info64_t>(&vm), &cnt) == KERN_SUCCESS) {
        uint64_t pg = page_;
        uint64_t app = sat_subu(vm.internal_page_count, vm.purgeable_count) * pg;
        uint64_t wired = uint64_t(vm.wire_count) * pg;
        uint64_t compressed = uint64_t(vm.compressor_page_count) * pg;
        uint64_t used = app + wired + compressed;
        uint64_t cache = (uint64_t(vm.external_page_count) + vm.purgeable_count) * pg;
        s.set(id_.mtotal, int64_t(mem_total_ >> 20));
        s.set(id_.mused, int64_t(used >> 20));
        s.set(id_.mavail, int64_t(sat_subu(mem_total_, used) >> 20));
        s.set(id_.mcache, int64_t(cache >> 20));
        s.set(id_.mapp, int64_t(app >> 20));
        s.set(id_.mwired, int64_t(wired >> 20));
        s.set(id_.mcomp, int64_t(compressed >> 20));
        s.set(id_.mfree, int64_t((uint64_t(vm.free_count) + vm.speculative_count) * pg >> 20));
        if (prev_vm_ && dt > 0) {
            const auto& p = *prev_vm_;
            s.setf(id_.swin, 1, sig(double(sat_subu(vm.swapins, p.swapins)) / dt, 2));
            s.setf(id_.swout, 1, sig(double(sat_subu(vm.swapouts, p.swapouts)) / dt, 2));
            s.setf(id_.majflt, 1, sig(double(sat_subu(vm.pageins, p.pageins)) / dt, 2));
        }
        prev_vm_ = vm;
    }
    xsw_usage xs{};
    size_t len = sizeof xs;
    if (sysctlbyname("vm.swapusage", &xs, &len, nullptr, 0) == 0) {
        s.set(id_.swtotal, int64_t(xs.xsu_total >> 20));
        s.set(id_.swused, int64_t(xs.xsu_used >> 20));
    }
}

void MacCollector::sample_net(Sample& s, double dt) {
    if (nets_.empty()) return;
    mac::RtIter it(rt_fetch());
    while (auto e = it.next()) {
        for (auto& n : nets_) {
            if (n.index != e->index || !n.seen) continue;
            if (n.prev && dt > 0 && e->ibytes >= (*n.prev)[0] && e->obytes >= (*n.prev)[1]) {
                s.setf(n.rx, 1, sig(double(e->ibytes - (*n.prev)[0]) / 1024 / dt, 2));
                s.setf(n.tx, 1, sig(double(e->obytes - (*n.prev)[1]) / 1024 / dt, 2));
            }
            n.prev = {e->ibytes, e->obytes};
            s.set(n.rxt, int64_t(e->ibytes >> 20));
            s.set(n.txt, int64_t(e->obytes >> 20));
        }
    }
}

void MacCollector::sample_disk(Sample& s, double dt) {
    for (auto& dk : disks_) {
        auto cur = disk_stats(dk.obj.get());
        if (!cur) continue;
        if (dk.prev && dt > 0) {
            const auto& p = *dk.prev;
            s.setf(dk.r, 1, sig(double(sat_subu((*cur)[0], p[0])) / 1024 / dt, 2));
            s.setf(dk.w, 1, sig(double(sat_subu((*cur)[1], p[1])) / 1024 / dt, 2));
            s.setf(dk.u, 1, std::min(100.0, double(sat_subu((*cur)[2], p[2])) / 1e7 / dt));
        }
        dk.prev = cur;
    }
}

void MacCollector::sample_power(uint64_t now_ns) {
    if (!have_ior_) return;
    const IOReportApi& r = ior_;
    auto cur = adopt(r.createSamples(ior_sub_.get(), ior_chans_.get(), nullptr));
    if (!cur) return;
    CFDictionaryRef cur_ref = cur.get();
    auto prev = std::exchange(ior_prev_, std::move(cur));
    uint64_t prev_ns = std::exchange(ior_prev_ns_, now_ns);
    if (!prev) return;
    double dt = double(now_ns - prev_ns) / 1e9;
    if (dt <= 0) return;
    auto delta = adopt(r.createSamplesDelta(prev.get(), cur_ref, nullptr));
    if (!delta) return;
    CFTypeRef arrv = CFDictionaryGetValue(delta.get(), k_.channels.get());
    if (!is_array(arrv)) return;
    auto arr = static_cast<CFArrayRef>(arrv);
    double cpu_j = 0, gpu_j = 0, ane_j = 0, dram_j = 0, gpu_busy = 0, gpu_all = 0, gpu0_j = 0;
    bool have_gpu_energy = false;
    for (CFIndex i = 0, n = CFArrayGetCount(arr); i < n; i++) {
        auto it = static_cast<CFDictionaryRef>(CFArrayGetValueAtIndex(arr, i));
        if (!it) continue;
        std::array<char, 32> gb;
        std::array<char, 64> nb;
        auto grp = cf_str(r.channelGetGroup(it), gb);
        auto name = cf_str(r.channelGetChannelName(it), nb);
        if (grp == "Energy Model") {
            if (name.find("DTL") != std::string_view::npos) continue;  // the per-state breakdowns
            std::array<char, 8> ub;
            double j = mac::energy_j(double(r.simpleGetIntegerValue(it, 0)), cf_str(r.channelGetUnitLabel(it), ub));
            if (name == "CPU Energy") cpu_j += j;
            else if (name == "GPU Energy") {
                gpu_j += j;
                have_gpu_energy = true;
            } else if (name.starts_with("GPU") && !name.starts_with("GPU SRAM")) gpu0_j += j;
            else if (name.starts_with("ANE")) ane_j += j;
            else if (name.starts_with("DRAM")) dram_j += j;
        } else if (grp == "GPU Stats" && name == "GPUPH") {
            int32_t sc = r.stateGetCount(it);
            for (int32_t k = 0; k < sc; k++) {
                double res = double(r.stateGetResidency(it, k));
                std::array<char, 32> sb;
                auto st = cf_str(r.stateGetNameForIndex(it, k), sb);
                gpu_all += res;
                if (st != "OFF" && st != "IDLE" && st != "DOWN") gpu_busy += res;
            }
        }
    }
    if (!have_gpu_energy) gpu_j = gpu0_j;
    power_last_ = {cpu_j / dt, gpu_j / dt, ane_j / dt, dram_j / dt,
                   gpu_all > 0 ? std::optional<double>(100 * gpu_busy / gpu_all) : std::nullopt};
}

void MacCollector::sample_smc(Sample& s) {
    sys_from_smc_ = false;
    if (!smc_) return;
    if (smc_sys_) {
        if (auto w = smc_->read_float(fourcc("PSTR"), *smc_sys_); w && *w > 0) {
            s.setf(id_.p_sys, 10, *w);
            sys_from_smc_ = true;
        }
    }
    if (smc_disp_) {
        if (auto w = smc_->read_float(smc_disp_key_, *smc_disp_); w && *w >= 0) s.setf(id_.p_disp, 10, *w);
    }
}

// Unified memory the GPU has in use / has allocated (bytes -> MiB).
void MacCollector::sample_gpu_mem(Sample& s) {
    if (!agx_) return;
    auto ps = adopt(IORegistryEntryCreateCFProperty(agx_.get(), k_.perf.get(), nullptr, 0));
    if (!is_dict(ps.get())) return;
    auto d = static_cast<CFDictionaryRef>(ps.get());
    auto used = dict_i64(d, k_.gin.get());
    auto alloc = dict_i64(d, k_.galloc.get());
    if (!used || !alloc || *used < 0 || *alloc <= 0) return;
    s.set(id_.gmem, *used >> 20);
    s.set(id_.gmemt, *alloc >> 20);
}

std::optional<int64_t> MacCollector::batt_prop(CFStringRef key) const {
    auto p = adopt(IORegistryEntryCreateCFProperty(batt_.get(), key, nullptr, 0));
    return cf_to_i64(p.get());
}

void MacCollector::sample_battery(Sample& s) {
    if (!batt_) return;
    auto t = adopt(IORegistryEntryCreateCFProperty(batt_.get(), k_.telemetry.get(), nullptr, 0));
    if (is_dict(t.get()) && !sys_from_smc_) {
        if (auto mw = dict_i64(static_cast<CFDictionaryRef>(t.get()), k_.sys_load.get()); mw && *mw > 0)
            s.setf(id_.p_sys, 10, double(*mw) / 1000);
    }
    auto cur = batt_prop(k_.cur_cap.get());
    auto max = batt_prop(k_.max_cap.get());
    if (cur && max && *max > 0) s.setf(id_.batt, 1, 100 * double(*cur) / double(*max));
    if (auto e = batt_prop(k_.ext.get())) s.set(id_.ac, *e);
}

void MacCollector::read_temps() {
    if (!have_hid_) return;
    std::array<double, 4> sum{}, max{-1000, -1000, -1000, -1000}, cnt{};
    for (const Temp& t : temps_) {
        auto ev = adopt(hid_.serviceCopyEvent(t.svc, 15, 0, 0));  // kIOHIDEventTypeTemperature
        if (!ev) continue;
        double v = hid_.eventGetFloatValue(ev.get(), 15 << 16);
        if (!(v > 0 && v <= 150)) continue;  // (also drops NaN, which Zig would keep)
        size_t k = size_t(t.kind);
        sum[k] += v;
        cnt[k] += 1;
        max[k] = std::max(max[k], v);
    }
    for (size_t k = 0; k < 4; k++) {
        // CPU: hottest die sensor (what throttling reacts to); others: average
        if (cnt[k] == 0) temp_last_[k] = std::nullopt;
        else temp_last_[k] = k == 0 ? max[k] : sum[k] / cnt[k];
    }
}

void MacCollector::scan_procs(Sample& s) {
    // size the buffer from the current count (Zig's fixed 8192-pid buffer
    // silently caps procs and the agent counts at 8192)
    int need = proc_listallpids(nullptr, 0);
    if (need <= 0) return;
    pids_.resize(size_t(need) + 64);
    int n = proc_listallpids(pids_.data(), int(pids_.size() * sizeof(pid_t)));
    if (n <= 0) return;
    size_t cnt = std::min<size_t>(size_t(n), pids_.size());
    std::array<int64_t, 3> ag{};
    for (size_t i = 0; i < cnt; i++) {
        std::array<char, 64> nb{};
        int k = proc_name(pids_[i], nb.data(), nb.size());
        if (k <= 0) continue;
        if (auto a = agent_kind(std::string_view(nb.data(), std::min<size_t>(size_t(k), nb.size()))))
            ag[size_t(*a)]++;
    }
    s.set(id_.procs, n);
    for (size_t k = 0; k < 3; k++) s.set(id_.ag[k], ag[k]);
}

// Host description for clients (key=value lines; see docs/PROTOCOL.md).
void MacCollector::info(std::string& out) {
    out += "os=macos\n";
    fs_.info(out);
    out += std::format("cpu={}\ncores={}\n", cpu_name_, ncores_);
    if (n_e_ > 0) out += std::format("cores.e={}\n", n_e_);
    timeval bt{};
    size_t bl = sizeof bt;
    if (sysctlbyname("kern.boottime", &bt, &bl, nullptr, 0) == 0 && bt.tv_sec > 0)
        out += std::format("boot={}\n", int64_t(bt.tv_sec));
    if (have_ior_) out += std::format("gpu.m0={} GPU\n", cpu_name_);
    for (const Net& n : nets_) {
        out += std::format("if.{}={}\n", n.name, n.kind);
        if (auto a = ipv4_of(n.name)) out += std::format("addr.{}={}\n", n.name, *a);
    }
    if (!have_ior_) out += "note.power=IOReport unavailable\n";
    for (size_t k = 0; k < fans_.size(); k++) {
        out += std::format("fan.{}=Fan {}\n", k, k + 1);
        if (fans_[k].max) out += std::format("fan.{}.max={}\n", k, zfmt(*fans_[k].max, 0));
    }
    if (smc_ || batt_) out += "sensors=1\n";
}

void MacCollector::profile(bool enable, size_t n) {
    if (enable) {
        prof_ns_.fill(0);
        return;
    }
    for (size_t i = 0; i < prof_ns_.size(); i++)
        vitals::out("  {}: {} us\n", kProfNames[i], prof_ns_[i] / std::max<size_t>(n, 1) / 1000);
}

}  // namespace

Result<std::unique_ptr<Collector>> make_collector(Registry& reg) {
    return std::make_unique<MacCollector>(reg);
}

}  // namespace vitals
