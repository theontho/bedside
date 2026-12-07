// Pure helpers of the macOS collector (collect_macos.cpp), exposed for the
// unit tests (tests/test_macos.cpp). No system calls here.
#pragma once

#include <cstdint>
#include <optional>
#include <span>
#include <string_view>

namespace vitals::mac {

// Sensor groups read through IOHIDEventSystem; the index is the slot in the
// t.cpu / m0.t / t.ssd / t.batt series.
enum class TempKind : uint8_t { Cpu, Gpu, Ssd, Batt };

// Sensor product name -> kind, for the Apple Silicon generations seen so far:
// M1/M1 Pro "PMU tdie*" (CPU die) and "PMU TP*g" (GPU); M2+ "pACC/eACC MTR
// Temp Sensor*" and "GPU MTR Temp Sensor*"; "NAND CH0 temp"; "gas gauge battery".
std::optional<TempKind> classify_temp(std::string_view name);

// IOReport channels worth subscribing to (energy and GPU residency, no "DTL").
bool want_channel(std::string_view name);

// An IOReport energy counter in its unit label (mJ, uJ, nJ) -> joules.
double energy_j(double v, std::string_view unit);

// True for an IPv4 address in 100.64.0.0/10 (Tailscale's CGNAT range).
constexpr bool is_cgnat(uint8_t a0, uint8_t a1) { return a0 == 100 && (a1 & 0xc0) == 64; }

// Walks sysctl NET_RT_IFLIST2 RTM_IFINFO2 messages (struct if_msghdr2 with
// struct if_data64 at offset 32: ibytes at +64, obytes at +72). Stops at
// the first malformed message length.
class RtIter {
public:
    struct Entry {
        uint32_t index = 0, flags = 0;
        uint64_t ibytes = 0, obytes = 0;
    };
    explicit RtIter(std::span<const uint8_t> buf) : buf_(buf) {}
    std::optional<Entry> next();

private:
    std::span<const uint8_t> buf_;
    size_t pos_ = 0;
};

}  // namespace vitals::mac
