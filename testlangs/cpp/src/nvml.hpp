// NVIDIA Management Library through dlopen("libnvidia-ml.so.1") (port of
// nvml.zig). No link dependency and no process is ever spawned. Every
// symbol is optional except init/count/handle.
#pragma once

#include <array>
#include <memory>
#include <optional>
#include <span>
#include <string>

#include "util.hpp"

namespace vitals {

inline constexpr size_t kNvmlMaxDevs = 8;

// nvmlProcessInfo_t (v2/v3 layout).
struct NvmlProcessInfo {
    unsigned pid;
    unsigned long long used_gpu_memory;
    unsigned gpu_instance_id;
    unsigned compute_instance_id;
};
// nvmlProcessUtilizationSample_t.
struct NvmlProcessUtil {
    unsigned pid;
    unsigned long long timestamp;
    unsigned sm_util, mem_util, enc_util, dec_util;
};

struct NvmlStats {
    std::optional<uint32_t> util, mem_util;
    std::optional<uint64_t> mem_used, mem_total;
    std::optional<double> power_w, limit_w;
    std::optional<uint32_t> temp, sm_mhz, mem_mhz;
    std::optional<uint64_t> reasons;
    std::optional<uint32_t> fan;
    std::optional<int32_t> pstate;
};

class Nvml {
public:
    // nullptr without the library, a working driver or any device.
    static std::unique_ptr<Nvml> load();
    ~Nvml();
    Nvml(const Nvml&) = delete;
    Nvml& operator=(const Nvml&) = delete;

    [[nodiscard]] size_t count() const { return n_; }
    [[nodiscard]] const std::string& name(size_t i) const { return names_[i]; }
    // Read device i. `slow` also reads the rarely changing, expensive fields
    // (fan, limit, pstate).
    NvmlStats read(size_t i, bool slow);
    // Processes using device i (compute and graphics); never more than out.size().
    size_t processes(size_t i, std::span<NvmlProcessInfo> out);
    // Per-process SM utilization samples since the previous call.
    size_t process_util(size_t i, std::span<NvmlProcessUtil> out);

    // nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
    // again: MADV_PAGEOUT those anonymous mappings (Linux 5.4+). Bytes advised.
    static size_t page_out_init_memory();
    // The path of a /proc/self/maps line: everything after the five fields
    // (address, perms, offset, dev, inode), spaces included.
    static std::string_view maps_path(std::string_view line);

    struct Fns;

private:
    Nvml();
    struct DlClose {
        void operator()(void* h) const;
    };
    std::unique_ptr<void, DlClose> lib_;
    std::unique_ptr<Fns> f_;
#if !VITALS_WINDOWS
    std::array<void*, kNvmlMaxDevs> devs_{};
#endif
    std::array<std::string, kNvmlMaxDevs> names_;
#if !VITALS_WINDOWS
    std::array<unsigned long long, kNvmlMaxDevs> last_putil_ts_{};
#endif
    size_t n_ = 0;
};

}  // namespace vitals
