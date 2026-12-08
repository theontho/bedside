// AMD GPUs through amdgpu sysfs (port of the AMD part of collect_linux.zig).
#include "collect_linux.hpp"
#include "sensors.hpp"

#if VITALS_LINUX
#include <fcntl.h>
#include <unistd.h>

#include "parse.hpp"

namespace vitals {

void Amd::scan(Registry& reg) {
    if (!gpus_.empty()) return;
    auto cards = list_dir("/sys/class/drm");
    if (!cards) return;
    for (const auto& card : *cards) {
        if (!card.starts_with("card") || card.find('-') != std::string::npos) continue;
        if (gpus_.size() == 4) break;
        auto vendor = read_small("/sys/class/drm/" + card + "/device/vendor", 64);
        if (!vendor || *vendor != "0x1002") continue;
        Gpu g;
        g.dev = "/sys/class/drm/" + card + "/device";
        const std::string& dev = g.dev;
        g.busy = open_fd(dev + "/gpu_busy_percent", O_RDONLY);
        g.vram = open_fd(dev + "/mem_info_vram_used", O_RDONLY);
        g.gtt = open_fd(dev + "/mem_info_gtt_used", O_RDONLY);
        g.metrics = open_fd(dev + "/gpu_metrics", O_RDONLY);
        if (auto s = read_small(dev + "/mem_info_vram_total", 64)) g.vram_total = parse_u64(*s).value_or(0);
        if (auto s = read_small(dev + "/mem_info_gtt_total", 64)) g.gtt_total = parse_u64(*s).value_or(0);
        g.apu = g.vram_total <= (uint64_t{2} << 30);
        // hwmon power + temp (the first hwmon entry)
        std::string hdir = dev + "/hwmon";
        if (auto hw = list_dir(hdir); hw && !hw->empty()) {
            const std::string h = hdir + "/" + hw->front();
            g.power = open_fd(h + "/power1_average", O_RDONLY);
            if (!g.power) g.power = open_fd(h + "/power1_input", O_RDONLY);
            g.temp = open_fd(h + "/temp1_input", O_RDONLY);
        }
        size_t i = gpus_.size();
        static constexpr std::string_view names[10] = {"u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"};
        for (size_t k = 0; k < 10; k++) {
            if (names[k].empty()) continue;
            g.ids[k] = reg.addf(k == 5 ? 10 : 1, "a{}.{}", i, names[k]);
        }
        if (g.apu) {
            // as Zig: on an APU the package power replaces a<i>.pw, which
            // stays registered but never gets a value
            g.ids[5] = reg.add("p.apu", 10);
            g.ids[6] = reg.add("p.apu.cpu", 10);
            g.ids[7] = reg.add("p.apu.soc", 10);
            g.ids[8] = reg.add("p.apu.gfx", 10);
        }
        gpus_.push_back(std::move(g));
    }
}

void Amd::sample(Sample& s) {
    for (auto& g : gpus_) {
        if (auto v = read_num_fd(g.busy.get())) s.set(g.ids[0], u2i(*v));
        if (auto v = read_num_fd(g.vram.get())) s.set(g.ids[1], u2i(*v >> 20));
        s.set(g.ids[2], u2i(g.vram_total >> 20));
        if (auto v = read_num_fd(g.gtt.get())) s.set(g.ids[3], u2i(*v >> 20));
        s.set(g.ids[4], u2i(g.gtt_total >> 20));
        if (auto v = read_signed_fd(g.temp.get())) s.set(g.ids[9], milli_to_unit(*v));
        std::optional<double> pw;
        if (auto v = read_num_fd(g.power.get())) pw = static_cast<double>(*v) / 1e6;
        if (g.apu && g.metrics) {
            char mb[512];
            ssize_t n;
            do n = ::pread(g.metrics.get(), mb, sizeof mb, 0);
            while (n < 0 && errno == EINTR);
            if (n > 0) {
                if (auto sp = parse_gpu_metrics_v2(std::string_view(mb, static_cast<size_t>(n)))) {
                    if (sp->socket) pw = sp->socket;
                    s.setf(g.ids[6], 10, sp->cpu);
                    if (sp->gfx) {
                        s.setf(g.ids[8], 10, *sp->gfx);
                        s.setf(g.ids[7], 10, std::max(0.0, sp->soc - *sp->gfx));
                    } else {
                        s.setf(g.ids[7], 10, sp->soc);
                    }
                }
            }
        }
        if (pw) s.setf(g.ids[5], 10, *pw);
    }
}

void Amd::info(std::string& out) const {
    for (size_t i = 0; i < gpus_.size(); i++)
        out += std::format("gpu.a{}={}\n", i, gpus_[i].apu ? "Radeon (integrated)" : "Radeon");
}

void Amd::sensor_list(std::string& out, const Registry& reg, const Sample& s) const {
    for (const auto& a : gpus_) {
        if (!a.apu) continue;
        sensors::write_row(out, "power", "APU package", "W", sval(reg, s, a.ids[5]), std::nullopt);
        sensors::write_row(out, "power", "APU CPU", "W", sval(reg, s, a.ids[6]), std::nullopt);
        sensors::write_row(out, "power", "APU SoC", "W", sval(reg, s, a.ids[7]), std::nullopt);
        sensors::write_row(out, "power", "APU GFX", "W", sval(reg, s, a.ids[8]), std::nullopt);
    }
}

}  // namespace vitals
#endif
