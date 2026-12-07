// Pure helpers of the macOS collector and the CF RAII wrappers.
#include "util.hpp"

#if VITALS_MACOS
#include <string>

#include "collect.hpp"
#include "darwin_cf.hpp"
#include "darwin_mac.hpp"
#include "test.hpp"

using namespace vitals;
using mac::TempKind;

TEST(mac_classify_temp) {
    CHECK(mac::classify_temp("PMU tdie3") == TempKind::Cpu);
    CHECK(mac::classify_temp("PMU TP2g") == TempKind::Gpu);
    CHECK(!mac::classify_temp("PMU TP2s"));
    CHECK(!mac::classify_temp("PMU TP"));
    CHECK(mac::classify_temp("pACC MTR Temp Sensor4") == TempKind::Cpu);
    CHECK(mac::classify_temp("eACC MTR Temp Sensor0") == TempKind::Cpu);
    CHECK(mac::classify_temp("GPU MTR Temp Sensor1") == TempKind::Gpu);
    CHECK(mac::classify_temp("NAND CH0 temp") == TempKind::Ssd);
    CHECK(mac::classify_temp("gas gauge battery") == TempKind::Batt);
    CHECK(!mac::classify_temp("gas gauge battery 2"));
    CHECK(!mac::classify_temp(""));
}

TEST(mac_want_channel) {
    CHECK(mac::want_channel("CPU Energy"));
    CHECK(mac::want_channel("GPU Energy"));
    CHECK(mac::want_channel("GPU0"));
    CHECK(mac::want_channel("GPUPH"));
    CHECK(mac::want_channel("ANE0"));
    CHECK(mac::want_channel("DRAM0"));
    CHECK(!mac::want_channel("DRAM0 DTL"));
    CHECK(!mac::want_channel("ECPU0"));
    CHECK(!mac::want_channel("GPU SRAM0"));
}

TEST(mac_energy_j) {
    CHECK_EQ(mac::energy_j(1500, "mJ"), 1.5);
    CHECK_EQ(mac::energy_j(2e6, "uJ"), 2.0);
    CHECK_EQ(mac::energy_j(3e9, "nJ"), 3.0);
    CHECK_EQ(mac::energy_j(4000, ""), 4.0);  // unknown unit: as Zig, millijoules
}

TEST(mac_is_cgnat) {
    CHECK(mac::is_cgnat(100, 64));
    CHECK(mac::is_cgnat(100, 127));
    CHECK(!mac::is_cgnat(100, 128));
    CHECK(!mac::is_cgnat(100, 63));
    CHECK(!mac::is_cgnat(10, 64));
}

namespace {
// One RTM_IFINFO2 message of `len` bytes (>= 112 for a full entry).
void put_ifinfo2(std::string& b, uint16_t len, uint8_t type, uint16_t index, uint32_t flags, uint64_t ib, uint64_t ob) {
    std::string m(len, '\0');
    m[0] = char(len & 0xff);
    m[1] = char(len >> 8);
    m[3] = char(type);
    if (len >= 14) {
        wr_le32(m.data() + 8, flags);
        m[12] = char(index & 0xff);
        m[13] = char(index >> 8);
    }
    if (len >= 112) {
        wr_le64(m.data() + 96, ib);
        wr_le64(m.data() + 104, ob);
    }
    b += m;
}
std::span<const uint8_t> bytes(const std::string& s) { return {reinterpret_cast<const uint8_t*>(s.data()), s.size()}; }
}  // namespace

TEST(mac_rt_iter) {
    std::string b;
    put_ifinfo2(b, 112, 0x12, 4, 0x8863, 1000, 2000);
    put_ifinfo2(b, 40, 0x13, 0, 0, 0, 0);  // another message type: skipped
    put_ifinfo2(b, 60, 0x12, 5, 1, 0, 0);  // too short for if_data64: skipped
    put_ifinfo2(b, 120, 0x12, 7, 1, 1ULL << 40, 3);
    mac::RtIter it(bytes(b));
    auto e = it.next();
    CHECK(e && e->index == 4 && e->flags == 0x8863 && e->ibytes == 1000 && e->obytes == 2000);
    e = it.next();
    CHECK(e && e->index == 7 && e->ibytes == (1ULL << 40) && e->obytes == 3);
    CHECK(!it.next());
}

TEST(mac_rt_iter_malformed) {
    // a length running past the buffer, a zero length and a short tail stop the walk
    std::string b;
    put_ifinfo2(b, 112, 0x12, 1, 1, 1, 1);
    std::string bad = b;
    bad[0] = char(200);  // claims 200 bytes, only 112 present
    CHECK(!mac::RtIter(bytes(bad)).next());
    std::string zero(8, '\0');
    CHECK(!mac::RtIter(bytes(zero)).next());
    std::string tail = b + std::string(3, '\x7f');
    mac::RtIter it(bytes(tail));
    CHECK(it.next());
    CHECK(!it.next());
    CHECK(!mac::RtIter({}).next());
}

TEST(mac_cf_wrappers) {
    using namespace darwin;
    // long enough not to be a tagged-pointer string (those have no real count)
    auto s = cfstr("IOReportChannels and a long tail");
    CHECK(bool(s));
    CHECK_EQ(CFGetRetainCount(s.get()), CFIndex(1));
    {
        auto r = CF<CFStringRef>::retain(s.get());
        CHECK_EQ(CFGetRetainCount(s.get()), CFIndex(2));
        auto moved = std::move(r);
        CHECK(!r);
        CHECK_EQ(CFGetRetainCount(s.get()), CFIndex(2));
    }
    CHECK_EQ(CFGetRetainCount(s.get()), CFIndex(1));
    std::array<char, 64> buf;
    CHECK(cf_str(s.get(), buf) == "IOReportChannels and a long tail");
    std::array<char, 8> small;
    CHECK(cf_str(s.get(), small).empty());  // does not fit: "" as Zig's cfToStr
    CHECK(cf_str(nullptr, buf).empty());
    auto u = cfstr("Gr\xc3\xbc\xc3\x9f" "e");  // non-ASCII: copied through the buffer
    CHECK(cf_str(u.get(), buf) == "Gr\xc3\xbc\xc3\x9f" "e");
    int64_t v = -42;
    auto n = adopt(CFNumberCreate(nullptr, kCFNumberSInt64Type, &v));
    CHECK(cf_to_i64(n.get()) == -42);
    CHECK(cf_to_i64(kCFBooleanTrue) == 1);
    CHECK(!cf_to_i64(s.get()));
    CHECK(cf_str(n.get(), buf).empty());
}

TEST(mac_collector_live) {
    // two samples on the real machine: the core series exist and look sane
    Registry reg;
    auto col = make_collector(reg);
    CHECK(col.has_value());
    if (!col) return;
    Sample s;
    s.reset(reg.size(), 0);
    CHECK((*col)->sample(s).has_value());
    sleep_ms(50);
    s.reset(reg.size(), 0);
    CHECK((*col)->sample(s).has_value());
    auto get = [&](std::string_view name) {
        auto id = reg.find(name);
        return id ? s.get(*id) : kMissing;
    };
    CHECK(get("mem.total") > 0);
    CHECK(get("cpu") >= 0 && get("cpu") <= 1000);
    CHECK(get("load1") >= 0);
    CHECK(reg.find("c.0").has_value());
    std::string info;
    (*col)->info(info);
    CHECK(info.starts_with("os=macos\n"));
    CHECK(info.find("\ncpu=") != std::string::npos);
    CHECK(info.find("\ncores=") != std::string::npos);
}
#endif
