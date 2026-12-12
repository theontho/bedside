#include "nvml.hpp"

#if VITALS_WINDOWS

namespace vitals {

struct Nvml::Fns {};
Nvml::Nvml() = default;
Nvml::~Nvml() = default;
void Nvml::DlClose::operator()(void*) const {}
std::unique_ptr<Nvml> Nvml::load() { return nullptr; }
NvmlStats Nvml::read(size_t, bool) { return {}; }
size_t Nvml::processes(size_t, std::span<NvmlProcessInfo>) { return 0; }
size_t Nvml::process_util(size_t, std::span<NvmlProcessUtil>) { return 0; }
size_t Nvml::page_out_init_memory() { return 0; }

std::string_view Nvml::maps_path(std::string_view line) {
    size_t i = 0;
    for (int k = 0; k < 5; k++) {
        while (i < line.size() && line[i] == ' ') i++;
        while (i < line.size() && line[i] != ' ') i++;
    }
    while (i < line.size() && line[i] == ' ') i++;
    return line.substr(i);
}

}  // namespace vitals

#else

#include <dlfcn.h>
#include <sys/mman.h>
#include <unistd.h>

#include <cstring>

namespace vitals {

namespace {

using Ret = int;
using Dev = void*;
struct Utilization {
    unsigned gpu, memory;
};
struct Memory {
    unsigned long long total, free, used;
};

template <class F>
void sym(void* lib, F*& field, const char* name) {
    void* p = ::dlsym(lib, name);
    // object -> function pointer through memcpy (no conditionally-supported cast)
    if (p) std::memcpy(&field, &p, sizeof p);
}

std::string_view strip(std::string_view s, std::string_view prefix) {
    return s.starts_with(prefix) ? s.substr(prefix.size()) : s;
}

}  // namespace

struct Nvml::Fns {
    Ret (*init)() = nullptr;
    Ret (*shutdown)() = nullptr;
    Ret (*count)(unsigned*) = nullptr;
    Ret (*handle)(unsigned, Dev*) = nullptr;
    Ret (*name)(Dev, char*, unsigned) = nullptr;
    Ret (*util)(Dev, Utilization*) = nullptr;
    Ret (*mem)(Dev, Memory*) = nullptr;
    Ret (*power)(Dev, unsigned*) = nullptr;
    Ret (*limit)(Dev, unsigned*) = nullptr;
    Ret (*temp)(Dev, int, unsigned*) = nullptr;
    Ret (*clock)(Dev, int, unsigned*) = nullptr;
    Ret (*reasons)(Dev, unsigned long long*) = nullptr;
    Ret (*fan)(Dev, unsigned*) = nullptr;
    Ret (*pstate)(Dev, int*) = nullptr;
    Ret (*compute)(Dev, unsigned*, NvmlProcessInfo*) = nullptr;
    Ret (*graphics)(Dev, unsigned*, NvmlProcessInfo*) = nullptr;
    Ret (*putil)(Dev, NvmlProcessUtil*, unsigned*, unsigned long long) = nullptr;
    bool initialized = false;
};

void Nvml::DlClose::operator()(void* h) const {
    if (h) ::dlclose(h);
}

Nvml::Nvml() : f_(std::make_unique<Fns>()) {}

Nvml::~Nvml() {
    // Zig never shuts NVML down; do it before the library is unloaded so no
    // driver state outlives its code.
    if (f_ && f_->initialized && f_->shutdown) f_->shutdown();
}

std::unique_ptr<Nvml> Nvml::load() {
    // no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
    // first, which stays mapped after dlclose (as Zig)
    if (::access("/proc/driver/nvidia/version", F_OK) != 0) return nullptr;
    void* h = ::dlopen("libnvidia-ml.so.1", RTLD_LAZY);
    if (!h) return nullptr;
    std::unique_ptr<Nvml> nv(new Nvml());  // private constructor: no make_unique
    nv->lib_.reset(h);
    Fns& f = *nv->f_;
    sym(h, f.init, "nvmlInit_v2");
    sym(h, f.count, "nvmlDeviceGetCount_v2");
    sym(h, f.handle, "nvmlDeviceGetHandleByIndex_v2");
    if (!f.init || !f.count || !f.handle) return nullptr;
    sym(h, f.shutdown, "nvmlShutdown");
    sym(h, f.name, "nvmlDeviceGetName");
    sym(h, f.util, "nvmlDeviceGetUtilizationRates");
    sym(h, f.mem, "nvmlDeviceGetMemoryInfo");
    sym(h, f.power, "nvmlDeviceGetPowerUsage");
    sym(h, f.limit, "nvmlDeviceGetEnforcedPowerLimit");
    sym(h, f.temp, "nvmlDeviceGetTemperature");
    sym(h, f.clock, "nvmlDeviceGetClockInfo");
    sym(h, f.reasons, "nvmlDeviceGetCurrentClocksEventReasons");
    if (!f.reasons) sym(h, f.reasons, "nvmlDeviceGetCurrentClocksThrottleReasons");
    sym(h, f.fan, "nvmlDeviceGetFanSpeed");
    sym(h, f.pstate, "nvmlDeviceGetPerformanceState");
    sym(h, f.compute, "nvmlDeviceGetComputeRunningProcesses_v3");
    if (!f.compute) sym(h, f.compute, "nvmlDeviceGetComputeRunningProcesses_v2");
    sym(h, f.graphics, "nvmlDeviceGetGraphicsRunningProcesses_v3");
    if (!f.graphics) sym(h, f.graphics, "nvmlDeviceGetGraphicsRunningProcesses_v2");
    sym(h, f.putil, "nvmlDeviceGetProcessUtilization");
    if (f.init() != 0) return nullptr;
    f.initialized = true;
    unsigned count = 0;
    if (f.count(&count) != 0) return nullptr;
    for (unsigned i = 0; i < count && nv->n_ < kNvmlMaxDevs; i++) {
        Dev dev = nullptr;
        if (f.handle(i, &dev) != 0) continue;
        nv->devs_[nv->n_] = dev;
        std::array<char, 96> buf{};
        std::string_view name = "NVIDIA GPU";
        if (f.name && f.name(dev, buf.data(), static_cast<unsigned>(buf.size() - 1)) == 0) name = buf.data();
        name = strip(strip(name, "NVIDIA "), "GeForce ");
        // Zig keeps 63 bytes; never cut inside a UTF-8 sequence
        size_t l = std::min<size_t>(name.size(), 63);
        while (l < name.size() && l > 0 && (static_cast<uint8_t>(name[l]) & 0xC0) == 0x80) l--;
        nv->names_[nv->n_] = std::string(name.substr(0, l));
        nv->n_++;
    }
    if (nv->n_ == 0) return nullptr;
    return nv;
}

NvmlStats Nvml::read(size_t i, bool slow) {
    NvmlStats s;
    if (i >= n_) return s;
    Dev h = devs_[i];
    const Fns& f = *f_;
    if (f.util) {
        Utilization u{};
        if (f.util(h, &u) == 0) {
            s.util = u.gpu;
            s.mem_util = u.memory;
        }
    }
    if (f.mem) {
        Memory m{};
        if (f.mem(h, &m) == 0) {
            s.mem_used = m.used;
            s.mem_total = m.total;
        }
    }
    unsigned x = 0;
    if (f.power && f.power(h, &x) == 0) s.power_w = static_cast<double>(x) / 1000;
    if (slow && f.limit && f.limit(h, &x) == 0) s.limit_w = static_cast<double>(x) / 1000;
    if (f.temp && f.temp(h, 0, &x) == 0) s.temp = x;
    if (f.clock) {
        if (f.clock(h, 1, &x) == 0) s.sm_mhz = x;   // NVML_CLOCK_SM
        if (f.clock(h, 2, &x) == 0) s.mem_mhz = x;  // NVML_CLOCK_MEM
    }
    if (f.reasons) {
        unsigned long long r = 0;
        if (f.reasons(h, &r) == 0) s.reasons = r;
    }
    if (slow) {
        if (f.fan && f.fan(h, &x) == 0) s.fan = x;
        int p = 0;
        if (f.pstate && f.pstate(h, &p) == 0) s.pstate = p;
    }
    return s;
}

size_t Nvml::processes(size_t i, std::span<NvmlProcessInfo> out) {
    if (i >= n_) return 0;
    size_t n = 0;
    for (auto fn : {f_->compute, f_->graphics}) {
        if (!fn || out.size() - n == 0) continue;
        auto cnt = static_cast<unsigned>(std::min<size_t>(out.size() - n, std::numeric_limits<unsigned>::max()));
        // the driver reports the count it wrote; never trust it past the buffer
        if (fn(devs_[i], &cnt, out.data() + n) == 0) n += std::min<size_t>(cnt, out.size() - n);
    }
    return n;
}

size_t Nvml::process_util(size_t i, std::span<NvmlProcessUtil> out) {
    if (i >= n_ || !f_->putil || out.empty()) return 0;
    auto cnt = static_cast<unsigned>(std::min<size_t>(out.size(), std::numeric_limits<unsigned>::max()));
    if (f_->putil(devs_[i], out.data(), &cnt, last_putil_ts_[i]) != 0) return 0;
    size_t n = std::min<size_t>(cnt, out.size());
    unsigned long long newest = last_putil_ts_[i];
    for (size_t k = 0; k < n; k++) newest = std::max(newest, out[k].timestamp);
    last_putil_ts_[i] = newest;
    return n;
}

std::string_view Nvml::maps_path(std::string_view line) {
    size_t i = 0;
    for (int k = 0; k < 5; k++) {
        while (i < line.size() && line[i] == ' ') i++;
        while (i < line.size() && line[i] != ' ') i++;
    }
    while (i < line.size() && line[i] == ' ') i++;
    return line.substr(i);
}

size_t Nvml::page_out_init_memory() {
#if VITALS_LINUX
    auto maps = read_file("/proc/self/maps");
    if (!maps) return 0;
    size_t total = 0;
    bool prev_nv = false;
    Lines it(*maps);
    while (auto line = it.next()) {
        // fields: range perms offset dev inode [path]
        const std::string_view range = line->substr(0, line->find(' '));
        const std::string_view path = maps_path(*line);
        if (range.empty()) continue;
        auto dash = range.find('-');
        if (dash == std::string_view::npos) continue;
        uint64_t lo = 0, hi = 0;
        auto hex = [](std::string_view s, uint64_t& v) {
            if (s.empty() || s.size() > 16) return false;
            v = 0;
            for (char ch : s) {
                int d = ch >= '0' && ch <= '9' ? ch - '0' : ch >= 'a' && ch <= 'f' ? ch - 'a' + 10 : ch >= 'A' && ch <= 'F' ? ch - 'A' + 10 : -1;
                if (d < 0) return false;
                v = v * 16 + static_cast<uint64_t>(d);
            }
            return true;
        };
        if (!hex(range.substr(0, dash), lo) || !hex(range.substr(dash + 1), hi) || hi < lo) continue;
        if (path.empty() && prev_nv && hi - lo >= (uint64_t{1} << 20)) {
            // MADV_PAGEOUT (21): contents are preserved in swap/zram
            if (::madvise(reinterpret_cast<void*>(static_cast<uintptr_t>(lo)), static_cast<size_t>(hi - lo), 21) == 0)
                total += static_cast<size_t>(hi - lo);
        }
        prev_nv = path.find("libnvidia-ml") != std::string_view::npos || path.find("libcuda") != std::string_view::npos;
    }
    return total;
#else
    return 0;
#endif
}

}  // namespace vitals

#endif
