// Linux collector internals shared by collect_linux.cpp, amd.cpp and the job
// tracker (jobs_linux.cpp), which reaches the collector's latest machine
// readings and NVML through LinuxCollector (dynamic_cast from Collector).
#pragma once

#include <array>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include "collect.hpp"
#include "nvml.hpp"
#include "util.hpp"

namespace vitals {

// Latest whole-machine readings for the job tracker.
struct CollectorShared {
    double dt_s = 0;
    double busy_us = 0;  // all-CPU busy time during the last interval (0 when unknown)
    std::optional<double> pkg_w;
    std::array<std::optional<double>, kNvmlMaxDevs> gpu_w;
};

// AMD GPUs through amdgpu sysfs: a<i>.u/.vram/.vramt/.gtt/.gttt/.pw/.t, and
// on APUs the gpu_metrics v2 power split p.apu, p.apu.cpu/.soc/.gfx.
class Amd {
public:
    // Discover cards once (no-op after the first find, as Zig).
    void scan(Registry& reg);
    void sample(Sample& s);
    void info(std::string& out) const;
    // APU power rows of the sensors panel.
    void sensor_list(std::string& out, const Registry& reg, const Sample& s) const;

private:
    struct Gpu {
        std::string dev;
        bool apu = false;
        Fd busy, vram, gtt, power, metrics, temp;
        uint64_t vram_total = 0, gtt_total = 0;
        std::array<uint32_t, 10> ids{};  // u vram vramt gtt gttt pw cpu soc gfx t
    };
    std::vector<Gpu> gpus_;
};

class LinuxCollector : public Collector {
public:
    explicit LinuxCollector(Registry& reg);
    ~LinuxCollector() override;
    LinuxCollector(const LinuxCollector&) = delete;
    LinuxCollector& operator=(const LinuxCollector&) = delete;

    Result<> sample(Sample& s) override;
    void info(std::string& out) override;
    void sensor_list(std::string& out, const Sample& s) override;
    void profile(bool enable, size_t n) override;

    [[nodiscard]] const CollectorShared& shared() const;
    // nullptr without NVIDIA GPUs.
    [[nodiscard]] Nvml* nvml();

    struct Impl;

private:
    std::unique_ptr<Impl> impl_;
};

// Small helpers shared by the Linux files.
// Whole file at an open fd into buf (grown as needed); nullopt on error.
std::optional<std::string_view> pread_all(int fd, std::string& buf, size_t max = size_t{64} << 20);
// Unsigned decimal in a small file at fd (trimmed of " \n").
std::optional<uint64_t> read_num_fd(int fd);
// Signed decimal in a small file at fd (trimmed of " \n\t").
std::optional<int64_t> read_signed_fd(int fd);
// u64 -> i64, saturating.
constexpr int64_t u2i(uint64_t v) {
    return v > static_cast<uint64_t>(std::numeric_limits<int64_t>::max()) ? std::numeric_limits<int64_t>::max()
                                                                          : static_cast<int64_t>(v);
}
// millidegrees -> degrees, rounded as Zig's @divFloor(v + 500, 1000).
constexpr int64_t milli_to_unit(int64_t v) { return div_floor(sat_add(v, 500), 1000); }

}  // namespace vitals
