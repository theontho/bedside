// Windows collector (port of src/collect/windows.rs), using Win32 and Native
// APIs without WMI, PDH, or administrator rights.
#include "util.hpp"

#if VITALS_WINDOWS

#include <winsock2.h>
#include <ws2tcpip.h>
#include <iphlpapi.h>
#include <netioapi.h>
#include <windows.h>
#include <winioctl.h>
#include <winternl.h>
#include <psapi.h>
#include <winreg.h>

#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <format>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

#include "collect.hpp"
#include "fs.hpp"
#include "parse.hpp"

namespace vitals {

namespace {

constexpr size_t kMaxCores = 1024;
constexpr size_t kMaxDisks = 16;
constexpr size_t kMaxNets = 16;
constexpr uint64_t kNsPerS = 1'000'000'000ull;
constexpr uint64_t kRescanNs = 60 * kNsPerS;
constexpr uint64_t kMediumNs = 5 * kNsPerS;
constexpr uint64_t kLoadNs = 5 * kNsPerS;
constexpr ULONG kSysProcPerfInfo = 8;
constexpr ULONG kSysProcInfo = 5;
constexpr ULONG kSysPageFileInfo = 18;
constexpr ULONG kPowerProcInfo = 11;
constexpr NTSTATUS kStatusInfoLengthMismatch = static_cast<NTSTATUS>(0xC0000004L);

using NtQuerySysInfoFn = NTSTATUS(NTAPI*)(ULONG, PVOID, ULONG, PULONG);
using CallNtPowerInfoFn = NTSTATUS(WINAPI*)(ULONG, PVOID, ULONG, PVOID, ULONG);

struct SysProcPerfInfo {
    LARGE_INTEGER IdleTime;
    LARGE_INTEGER KernelTime;
    LARGE_INTEGER UserTime;
    LARGE_INTEGER DpcTime;
    LARGE_INTEGER InterruptTime;
    ULONG InterruptCount;
};

struct ProcPowerInfo {
    ULONG Number;
    ULONG MaxMhz;
    ULONG CurrentMhz;
    ULONG MhzLimit;
    ULONG MaxIdleState;
    ULONG CurrentIdleState;
};

// Matches x86_64 Windows SYSTEM_THREAD_INFORMATION layout
struct WinThreadInfo {
    LARGE_INTEGER KernelTime;
    LARGE_INTEGER UserTime;
    LARGE_INTEGER CreateTime;
    ULONG WaitTime;
    ULONG Pad0;
    PVOID StartAddress;
    PVOID UniqueProcess;
    PVOID UniqueThread;
    LONG Priority;
    LONG BasePriority;
    ULONG ContextSwitches;
    ULONG ThreadState;
    ULONG WaitReason;
    ULONG Pad1;
};

// Matches x86_64 Windows SYSTEM_PROCESS_INFORMATION layout (256 bytes)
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

static_assert(sizeof(WinProcInfo) == 256, "WinProcInfo layout mismatch");
static_assert(sizeof(WinThreadInfo) == 80, "WinThreadInfo layout mismatch");

NtQuerySysInfoFn get_nt_query() {
    static NtQuerySysInfoFn fn = []() -> NtQuerySysInfoFn {
        HMODULE h = GetModuleHandleW(L"ntdll.dll");
        return h ? reinterpret_cast<NtQuerySysInfoFn>(reinterpret_cast<void*>(GetProcAddress(h, "NtQuerySystemInformation")))
                 : nullptr;
    }();
    return fn;
}

CallNtPowerInfoFn get_nt_power() {
    static CallNtPowerInfoFn fn = []() -> CallNtPowerInfoFn {
        HMODULE h = LoadLibraryW(L"powrprof.dll");
        return h ? reinterpret_cast<CallNtPowerInfoFn>(reinterpret_cast<void*>(GetProcAddress(h, "CallNtPowerInformation")))
                 : nullptr;
    }();
    return fn;
}

std::string wide_to_utf8(const wchar_t* ws, size_t len) {
    if (!ws || len == 0) return {};
    int n = WideCharToMultiByte(CP_UTF8, 0, ws, static_cast<int>(len), nullptr, 0, nullptr, nullptr);
    if (n <= 0) return {};
    std::string out(static_cast<size_t>(n), '\0');
    WideCharToMultiByte(CP_UTF8, 0, ws, static_cast<int>(len), out.data(), n, nullptr, nullptr);
    return out;
}

std::string wide_cstr_to_utf8(const wchar_t* ws) {
    if (!ws) return {};
    return wide_to_utf8(ws, std::wcslen(ws));
}

std::string reg_string_hklm(const wchar_t* subkey, const wchar_t* value) {
    wchar_t buf[256];
    DWORD sz = sizeof(buf);
    DWORD type = 0;
    if (RegGetValueW(HKEY_LOCAL_MACHINE, subkey, value, RRF_RT_REG_SZ, &type, buf, &sz) != ERROR_SUCCESS) return {};
    size_t n = sz / sizeof(wchar_t);
    while (n > 0 && buf[n - 1] == L'\0') n--;
    return wide_to_utf8(buf, n);
}

std::string net_name(std::string_view alias) {
    std::string out;
    out.reserve(alias.size());
    for (char c : alias) {
        if (c >= 'A' && c <= 'Z') {
            out.push_back(static_cast<char>(c - 'A' + 'a'));
        } else if ((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' || c == '-') {
            out.push_back(c);
        } else if (!out.empty() && out.back() != '-') {
            out.push_back('-');
        }
    }
    while (!out.empty() && out.front() == '-') out.erase(out.begin());
    while (!out.empty() && out.back() == '-') out.pop_back();
    if (out.empty()) return "if";
    return std::string(utf8_prefix(out, 32));
}

void damp_load(std::array<double, 3>& load, double n, double dt) {
    constexpr std::array<double, 3> periods = {60.0, 300.0, 900.0};
    for (size_t i = 0; i < 3; i++) {
        double e = std::exp(-dt / periods[i]);
        load[i] = load[i] * e + n * (1.0 - e);
    }
}

double kib_per_s(uint64_t bytes, double dt) {
    return dt > 0.0 ? static_cast<double>(bytes) / 1024.0 / dt : 0.0;
}

int64_t bytes_to_mib(uint64_t b) {
    return static_cast<int64_t>((b + (1ull << 19)) >> 20);
}

std::optional<DISK_PERFORMANCE> query_disk_perf(HANDLE h) {
    DISK_PERFORMANCE p{};
    DWORD ret = 0;
    if (!DeviceIoControl(h, IOCTL_DISK_PERFORMANCE, nullptr, 0, &p, sizeof p, &ret, nullptr)) return std::nullopt;
    return p;
}

std::optional<double> query_cpu_mhz(size_t ncores) {
    auto fn = get_nt_power();
    if (!fn || ncores == 0) return std::nullopt;
    std::vector<ProcPowerInfo> info(ncores);
    if (fn(kPowerProcInfo, nullptr, 0, info.data(), static_cast<ULONG>(info.size() * sizeof(ProcPowerInfo))) != 0)
        return std::nullopt;
    double sum = 0.0;
    size_t cnt = 0;
    for (const auto& p : info) {
        if (p.CurrentMhz > 0) {
            sum += static_cast<double>(p.CurrentMhz);
            cnt++;
        }
    }
    return cnt > 0 ? std::optional<double>(sum / static_cast<double>(cnt)) : std::nullopt;
}

std::unordered_map<uint32_t, std::string> ipv4_by_if_index() {
    std::unordered_map<uint32_t, std::string> out;
    ULONG sz = 16384;
    std::vector<uint8_t> buf(sz);
    ULONG rc = GetAdaptersAddresses(AF_INET, GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                                    nullptr, reinterpret_cast<IP_ADAPTER_ADDRESSES*>(buf.data()), &sz);
    if (rc == ERROR_BUFFER_OVERFLOW) {
        buf.resize(sz);
        rc = GetAdaptersAddresses(AF_INET, GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                                  nullptr, reinterpret_cast<IP_ADAPTER_ADDRESSES*>(buf.data()), &sz);
    }
    if (rc != NO_ERROR) return out;
    for (auto* a = reinterpret_cast<IP_ADAPTER_ADDRESSES*>(buf.data()); a != nullptr; a = a->Next) {
        for (auto* u = a->FirstUnicastAddress; u != nullptr; u = u->Next) {
            if (!u->Address.lpSockaddr || u->Address.lpSockaddr->sa_family != AF_INET) continue;
            auto* sin = reinterpret_cast<const sockaddr_in*>(u->Address.lpSockaddr);
            char txt[INET_ADDRSTRLEN]{};
            if (inet_ntop(AF_INET, &sin->sin_addr, txt, sizeof txt) != nullptr) {
                out.emplace(static_cast<uint32_t>(a->IfIndex), txt);
                break;
            }
        }
    }
    return out;
}

struct WinHandle {
    HANDLE h = INVALID_HANDLE_VALUE;
    WinHandle() = default;
    explicit WinHandle(HANDLE v) : h(v) {}
    ~WinHandle() {
        if (h != INVALID_HANDLE_VALUE && h != nullptr) CloseHandle(h);
    }
    WinHandle(const WinHandle&) = delete;
    WinHandle& operator=(const WinHandle&) = delete;
    WinHandle(WinHandle&& o) noexcept : h(o.h) { o.h = INVALID_HANDLE_VALUE; }
    WinHandle& operator=(WinHandle&& o) noexcept {
        if (this != &o) {
            if (h != INVALID_HANDLE_VALUE && h != nullptr) CloseHandle(h);
            h = o.h;
            o.h = INVALID_HANDLE_VALUE;
        }
        return *this;
    }
};

struct DiskDev {
    std::string name;
    WinHandle h;
    uint32_t r = 0, w = 0, u = 0;
    std::optional<std::array<uint64_t, 4>> prev;
};

struct NetDev {
    uint64_t luid = 0;
    uint32_t index = 0;
    std::string name;
    const char* kind = "ether";
    uint32_t rx = 0, tx = 0, rxt = 0, txt = 0;
    std::optional<std::array<uint64_t, 2>> prev;
    bool seen = false;
};

class WinCollector final : public Collector {
public:
    explicit WinCollector(Registry& reg) : reg_(reg) {
        boot_ = now_s() - static_cast<int64_t>(GetTickCount64() / 1000ull);
        id_cpu_ = reg.add("cpu", 10);
        id_usr_ = reg.add("cpu.usr", 1);
        id_sys_ = reg.add("cpu.sys", 1);
        id_load1_ = reg.add("load1", 100);
        id_load5_ = reg.add("load5", 100);
        id_load15_ = reg.add("load15", 100);
        id_run_ = reg.add("procs.run", 1);
        id_mtotal_ = reg.add("mem.total", 1);
        id_mavail_ = reg.add("mem.avail", 1);
        id_mused_ = reg.add("mem.used", 1);
        id_mcache_ = reg.add("mem.cache", 1);
        id_mfree_ = reg.add("mem.free", 1);
        id_mwired_ = reg.add("mem.wired", 1);
        id_mapp_ = reg.add("mem.app", 1);
        id_swused_ = reg.add("swap.used", 1);
        id_swtotal_ = reg.add("swap.total", 1);
        id_procs_ = reg.add("procs", 1);
        id_ag_[0] = reg.add("ag.claude", 1);
        id_ag_[1] = reg.add("ag.codex", 1);
        id_ag_[2] = reg.add("ag.node", 1);
        id_cmax_ = reg.add("cpu.max", 10);
        id_cbusy_ = reg.add("cpu.nbusy", 1);
        id_mhz_ = reg.add("cpu.mhz", 1);

        std::string raw = reg_string_hklm(L"HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", L"ProcessorNameString");
        cpu_name_ = raw.empty() ? "CPU" : clean_cpu_name(raw);

        SYSTEM_POWER_STATUS ps{};
        if (GetSystemPowerStatus(&ps) && ps.BatteryFlag != 128 && ps.BatteryFlag != 255) {
            batt_ids_ = std::array<uint32_t, 3>{reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1)};
        }

        scan_disks();
        last_scan_ = mono_ns();
    }

    Result<> sample(Sample& s) override {
        const uint64_t now = mono_ns();
        const bool rescan = (now - last_scan_) >= kRescanNs;
        if (rescan) {
            scan_disks();
            last_scan_ = now;
        }
        const double dt = prev_ns_ != 0 ? static_cast<double>(now - prev_ns_) / 1e9 : 0.0;

        sample_cpu(s);
        if (!last_load_ || (now - *last_load_) >= kLoadNs) {
            const double ldt = last_load_ ? static_cast<double>(now - *last_load_) / 1e9 : 0.0;
            last_load_ = now;
            sample_procs(s, ldt);
        }
        if (load_) {
            s.setf(id_load1_, 100, (*load_)[0]);
            s.setf(id_load5_, 100, (*load_)[1]);
            s.setf(id_load15_, 100, (*load_)[2]);
        }
        sample_mem(s);
        sample_disks(s, dt);
        sample_nets(s, dt, rescan || prev_ns_ == 0);
        if (!last_medium_ || (now - *last_medium_) >= kMediumNs) {
            last_medium_ = now;
            mhz_last_ = query_cpu_mhz(std::max<size_t>(ncores_, 1));
        }
        if (mhz_last_) s.setf(id_mhz_, 1, *mhz_last_);
        sample_battery(s);
        fs_.sample(reg_, s, now);

        prev_ns_ = now;
        return {};
    }

    void info(std::string& out) override {
        out += "os=windows\n";
        fs_.info(out);
        out += std::format("cpu={}\ncores={}\nboot={}\n", cpu_name_, ncores_, boot_);
        auto addrs = ipv4_by_if_index();
        for (const auto& n : nets_) {
            if (!n.seen) continue;
            out += std::format("if.{}={}\n", n.name, n.kind);
            if (auto it = addrs.find(n.index); it != addrs.end()) {
                out += std::format("addr.{}={}\n", n.name, it->second);
            }
        }
    }

    void sensor_list(std::string&, const Sample&) override {}

private:
    void scan_disks() {
        for (size_t i = 0; i < kMaxDisks; i++) {
            std::string name = std::format("disk{}", i);
            bool exists = false;
            for (const auto& d : disks_)
                if (d.name == name) exists = true;
            if (exists) continue;
            std::wstring path = std::format(L"\\\\.\\PhysicalDrive{}", i);
            HANDLE h = CreateFileW(path.c_str(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr, OPEN_EXISTING, 0, nullptr);
            if (h == INVALID_HANDLE_VALUE) continue;
            WinHandle wh(h);
            if (!query_disk_perf(wh.h)) continue;
            DiskDev d;
            d.name = std::move(name);
            d.h = std::move(wh);
            d.r = reg_.addf(1, "d.{}.r", d.name);
            d.w = reg_.addf(1, "d.{}.w", d.name);
            d.u = reg_.addf(1, "d.{}.u", d.name);
            disks_.push_back(std::move(d));
        }
    }

    void sample_cpu(Sample& s) {
        auto fn = get_nt_query();
        if (!fn) return;
        size_t n = std::clamp<size_t>(GetActiveProcessorCount(ALL_PROCESSOR_GROUPS), 1, kMaxCores);
        cur_cpu_.resize(n);
        ULONG ret = 0;
        if (fn(kSysProcPerfInfo, cur_cpu_.data(), static_cast<ULONG>(n * sizeof(SysProcPerfInfo)), &ret) != 0) return;
        n = std::min<size_t>(ret / sizeof(SysProcPerfInfo), n);
        while (core_ids_.size() < n) core_ids_.push_back(reg_.addf(1, "c.{}", core_ids_.size()));
        if (prev_cpu_.size() == n) {
            uint64_t tot = 0, idle = 0, user = 0;
            double mx = 0.0;
            int64_t nbusy = 0;
            bool any = false;
            for (size_t i = 0; i < n; i++) {
                const auto& c = cur_cpu_[i];
                const auto& p = prev_cpu_[i];
                int64_t di_s = c.IdleTime.QuadPart - p.IdleTime.QuadPart;
                int64_t dk_s = c.KernelTime.QuadPart - p.KernelTime.QuadPart;
                int64_t du_s = c.UserTime.QuadPart - p.UserTime.QuadPart;
                uint64_t di = di_s > 0 ? static_cast<uint64_t>(di_s) : 0;
                uint64_t dk = dk_s > 0 ? static_cast<uint64_t>(dk_s) : 0;
                uint64_t du = du_s > 0 ? static_cast<uint64_t>(du_s) : 0;
                uint64_t t = dk + du;  // kernel includes idle
                uint64_t id_c = std::min(di, t);
                tot += t;
                idle += id_c;
                user += du;
                if (t > 0) {
                    double b = 100.0 * static_cast<double>(t - id_c) / static_cast<double>(t);
                    s.setf(core_ids_[i], 1, b);
                    if (!any || b > mx) mx = b;
                    any = true;
                    if (b >= 50.0) nbusy++;
                }
            }
            if (tot > 0) {
                double b = static_cast<double>(tot - idle);
                double u = static_cast<double>(user);
                s.setf(id_cpu_, 10, 100.0 * b / static_cast<double>(tot));
                s.setf(id_usr_, 1, 100.0 * u / static_cast<double>(tot));
                s.setf(id_sys_, 1, 100.0 * std::max(0.0, b - u) / static_cast<double>(tot));
            }
            if (any) {
                s.setf(id_cmax_, 10, mx);
                s.set(id_cbusy_, nbusy);
            }
        }
        ncores_ = n;
        prev_cpu_.assign(cur_cpu_.begin(), cur_cpu_.begin() + static_cast<ptrdiff_t>(n));
    }

    void sample_procs(Sample& s, double dt) {
        auto fn = get_nt_query();
        if (!fn) return;
        if (proc_buf_.empty()) proc_buf_.resize(64 * 1024, 0);
        bool ok = false;
        ULONG ret = 0;
        for (int attempt = 0; attempt < 5; attempt++) {
            NTSTATUS st = fn(kSysProcInfo, proc_buf_.data(), static_cast<ULONG>(proc_buf_.size() * 8), &ret);
            if (st == kStatusInfoLengthMismatch) {
                size_t want = std::max<size_t>(ret, proc_buf_.size() * 8) * 5 / 4;
                proc_buf_.resize((want + 7) / 8, 0);
                continue;
            }
            ok = (st == 0);
            break;
        }
        if (!ok) return;

        int64_t n_procs = 0;
        uint32_t runnable = 0;
        std::array<int64_t, 3> ag{0, 0, 0};

        const auto* base = reinterpret_cast<const uint8_t*>(proc_buf_.data());
        const size_t total = proc_buf_.size() * 8;
        size_t off = 0;
        while (off + sizeof(WinProcInfo) <= total) {
            const auto* e = reinterpret_cast<const WinProcInfo*>(base + off);
            uintptr_t pid = reinterpret_cast<uintptr_t>(e->UniqueProcessId);
            if (pid != 0) {
                n_procs++;
                if (e->ImageName.Buffer && e->ImageName.Length > 0) {
                    std::string name = wide_to_utf8(e->ImageName.Buffer, e->ImageName.Length / 2);
                    for (char& ch : name)
                        if (ch >= 'A' && ch <= 'Z') ch = static_cast<char>(ch - 'A' + 'a');
                    std::string_view sv = name;
                    if (sv.ends_with(".exe")) sv.remove_suffix(4);
                    if (auto k = agent_kind(sv)) ag[static_cast<size_t>(*k)]++;
                }
                const size_t nt = e->NumberOfThreads;
                const size_t t0 = off + sizeof(WinProcInfo);
                if (t0 + nt * sizeof(WinThreadInfo) <= total) {
                    const auto* threads = reinterpret_cast<const WinThreadInfo*>(base + t0);
                    for (size_t k = 0; k < nt; k++) {
                        ULONG ts = threads[k].ThreadState;
                        if (ts == 1 || ts == 2 || ts == 7) runnable++;
                    }
                }
            }
            if (e->NextEntryOffset == 0) break;
            off += e->NextEntryOffset;
        }
        if (proc_buf_.size() > (4u << 20)) {
            std::vector<uint64_t>().swap(proc_buf_);
        }

        s.set(id_procs_, n_procs);
        s.set(id_run_, static_cast<int64_t>(runnable));
        for (size_t i = 0; i < 3; i++) s.set(id_ag_[i], ag[i]);
        double r = static_cast<double>(runnable);
        if (!load_) {
            load_ = std::array<double, 3>{r, r, r};
        } else if (dt > 0.0) {
            damp_load(*load_, r, dt);
        }
    }

    void sample_mem(Sample& s) {
        MEMORYSTATUSEX m{};
        m.dwLength = sizeof m;
        PERFORMANCE_INFORMATION pi{};
        pi.cb = sizeof pi;
        if (GlobalMemoryStatusEx(&m)) {
            uint64_t used = m.ullTotalPhys > m.ullAvailPhys ? m.ullTotalPhys - m.ullAvailPhys : 0;
            s.set(id_mtotal_, bytes_to_mib(m.ullTotalPhys));
            s.set(id_mavail_, bytes_to_mib(m.ullAvailPhys));
            s.set(id_mused_, bytes_to_mib(used));
            if (GetPerformanceInfo(&pi, pi.cb)) {
                uint64_t page = static_cast<uint64_t>(pi.PageSize);
                uint64_t wired = static_cast<uint64_t>(pi.KernelNonpaged) * page;
                uint64_t cache = static_cast<uint64_t>(pi.SystemCache) * page;
                s.set(id_mwired_, bytes_to_mib(wired));
                s.set(id_mcache_, bytes_to_mib(cache));
                s.set(id_mfree_, bytes_to_mib(m.ullAvailPhys > cache ? m.ullAvailPhys - cache : 0));
                s.set(id_mapp_, bytes_to_mib(used > wired ? used - wired : 0));
            }
        }
        if (auto pf = query_pagefiles()) {
            s.set(id_swtotal_, bytes_to_mib(pf->first));
            s.set(id_swused_, bytes_to_mib(pf->second));
        }
    }

    std::optional<std::pair<uint64_t, uint64_t>> query_pagefiles() {
        auto fn = get_nt_query();
        if (!fn) return std::nullopt;
        if (pf_buf_.empty()) pf_buf_.resize(512, 0);
        ULONG ret = 0;
        if (fn(kSysPageFileInfo, pf_buf_.data(), static_cast<ULONG>(pf_buf_.size() * 8), &ret) != 0)
            return std::nullopt;
        constexpr uint64_t kPage = 4096;
        const auto* base = reinterpret_cast<const uint8_t*>(pf_buf_.data());
        uint64_t total = 0, used = 0;
        size_t off = 0;
        while (off + 16 <= ret) {
            uint32_t f[4]{};
            std::memcpy(f, base + off, sizeof f);
            total += static_cast<uint64_t>(f[1]) * kPage;
            used += static_cast<uint64_t>(f[2]) * kPage;
            if (f[0] == 0) break;
            off += f[0];
        }
        return std::make_pair(total, used);
    }

    void sample_disks(Sample& s, double dt) {
        for (auto& d : disks_) {
            auto p = query_disk_perf(d.h.h);
            if (!p) continue;
            std::array<uint64_t, 4> cur = {
                static_cast<uint64_t>(p->BytesRead.QuadPart),
                static_cast<uint64_t>(p->BytesWritten.QuadPart),
                static_cast<uint64_t>(p->IdleTime.QuadPart),
                static_cast<uint64_t>(p->QueryTime.QuadPart),
            };
            if (d.prev && dt > 0.0) {
                const auto& o = *d.prev;
                uint64_t dr = cur[0] > o[0] ? cur[0] - o[0] : 0;
                uint64_t dw = cur[1] > o[1] ? cur[1] - o[1] : 0;
                s.setf(d.r, 1, kib_per_s(dr, dt));
                s.setf(d.w, 1, kib_per_s(dw, dt));
                uint64_t q = cur[3] > o[3] ? cur[3] - o[3] : 0;
                if (q > 0) {
                    uint64_t idle = cur[2] > o[2] ? std::min(cur[2] - o[2], q) : 0;
                    s.setf(d.u, 1, 100.0 * static_cast<double>(q - idle) / static_cast<double>(q));
                }
            }
            d.prev = cur;
        }
    }

    void scan_nets() {
        PMIB_IF_TABLE2 tbl = nullptr;
        if (GetIfTable2(&tbl) != NO_ERROR || !tbl) return;
        ScopeExit free_tbl([&] { FreeMibTable(tbl); });
        for (ULONG i = 0; i < tbl->NumEntries; i++) {
            if (nets_.size() >= kMaxNets) break;
            const MIB_IF_ROW2& r = tbl->Table[i];
            uint64_t luid = r.InterfaceLuid.Value;
            bool exists = false;
            for (const auto& n : nets_)
                if (n.luid == luid) exists = true;
            if (exists) continue;
            std::string alias = wide_cstr_to_utf8(r.Alias);
            std::string lower = alias;
            for (char& ch : lower)
                if (ch >= 'A' && ch <= 'Z') ch = static_cast<char>(ch - 'A' + 'a');
            bool hw = r.InterfaceAndOperStatusFlags.HardwareInterface != 0;
            bool filter = r.InterfaceAndOperStatusFlags.FilterInterface != 0;
            const char* kind = nullptr;
            if (lower.starts_with("tailscale")) {
                kind = "tailscale";
            } else if (!hw || filter) {
                continue;
            } else if (r.Type == IF_TYPE_IEEE80211) {
                kind = "wifi";
            } else if (r.Type == IF_TYPE_ETHERNET_CSMACD) {
                kind = "ether";
            } else {
                continue;
            }
            std::string name = net_name(alias);
            for (const auto& n : nets_) {
                if (n.name == name) {
                    name = std::format("{}-{}", name, r.InterfaceIndex);
                    break;
                }
            }
            NetDev nd;
            nd.luid = luid;
            nd.index = static_cast<uint32_t>(r.InterfaceIndex);
            nd.name = std::move(name);
            nd.kind = kind;
            nd.rx = reg_.addf(1, "n.{}.rx", nd.name);
            nd.tx = reg_.addf(1, "n.{}.tx", nd.name);
            nd.rxt = reg_.addf(1, "n.{}.rxtot", nd.name);
            nd.txt = reg_.addf(1, "n.{}.txtot", nd.name);
            nets_.push_back(std::move(nd));
        }
    }

    void sample_nets(Sample& s, double dt, bool rescan) {
        if (rescan) scan_nets();
        for (auto& n : nets_) {
            MIB_IF_ROW2 row{};
            row.InterfaceLuid.Value = n.luid;
            n.seen = (GetIfEntry2(&row) == NO_ERROR);
            if (!n.seen) {
                n.prev.reset();
                continue;
            }
            uint64_t rx = row.InOctets;
            uint64_t tx = row.OutOctets;
            if (n.prev && dt > 0.0) {
                uint64_t drx = rx >= (*n.prev)[0] ? rx - (*n.prev)[0] : 0;
                uint64_t dtx = tx >= (*n.prev)[1] ? tx - (*n.prev)[1] : 0;
                s.setf(n.rx, 1, kib_per_s(drx, dt));
                s.setf(n.tx, 1, kib_per_s(dtx, dt));
            }
            s.set(n.rxt, bytes_to_mib(rx));
            s.set(n.txt, bytes_to_mib(tx));
            n.prev = std::array<uint64_t, 2>{rx, tx};
        }
    }

    void sample_battery(Sample& s) {
        if (!batt_ids_) return;
        SYSTEM_POWER_STATUS ps{};
        if (!GetSystemPowerStatus(&ps)) return;
        if (ps.BatteryLifePercent <= 100) s.set((*batt_ids_)[0], ps.BatteryLifePercent);
        if (ps.ACLineStatus <= 1) s.set((*batt_ids_)[1], ps.ACLineStatus);
        if (ps.BatteryLifeTime != 0xFFFFFFFFu && ps.ACLineStatus == 0)
            s.set((*batt_ids_)[2], static_cast<int64_t>(ps.BatteryLifeTime / 60u));
    }

    Registry& reg_;
    uint32_t id_cpu_ = 0, id_usr_ = 0, id_sys_ = 0;
    uint32_t id_load1_ = 0, id_load5_ = 0, id_load15_ = 0, id_run_ = 0;
    uint32_t id_mtotal_ = 0, id_mavail_ = 0, id_mused_ = 0, id_mcache_ = 0, id_mfree_ = 0, id_mwired_ = 0, id_mapp_ = 0;
    uint32_t id_swused_ = 0, id_swtotal_ = 0, id_procs_ = 0;
    std::array<uint32_t, 3> id_ag_{};
    uint32_t id_cmax_ = 0, id_cbusy_ = 0, id_mhz_ = 0;
    std::optional<std::array<uint32_t, 3>> batt_ids_;

    std::vector<uint32_t> core_ids_;
    std::vector<SysProcPerfInfo> prev_cpu_, cur_cpu_;
    size_t ncores_ = 0;
    uint64_t prev_ns_ = 0;
    uint64_t last_scan_ = 0;
    std::optional<uint64_t> last_medium_;
    std::optional<uint64_t> last_load_;
    std::optional<double> mhz_last_;
    std::optional<std::array<double, 3>> load_;
    std::vector<uint64_t> proc_buf_;
    std::vector<uint64_t> pf_buf_;
    std::vector<DiskDev> disks_;
    std::vector<NetDev> nets_;
    Fs fs_;
    std::string cpu_name_;
    int64_t boot_ = 0;
};

}  // namespace

Result<std::unique_ptr<Collector>> make_collector(Registry& reg) {
    return std::unique_ptr<Collector>(std::make_unique<WinCollector>(reg));
}

}  // namespace vitals

#endif  // VITALS_WINDOWS
