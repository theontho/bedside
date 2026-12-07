#include "series.hpp"
#include "test.hpp"
#include "util.hpp"

using namespace vitals;

TEST(util_zfmt) {
    CHECK_EQ(zfmt(0.0), std::string("0"));
    CHECK_EQ(zfmt(1.5), std::string("1.5"));
    CHECK_EQ(zfmt(0.1 + 0.2), std::string("0.30000000000000004"));
    CHECK_EQ(zfmt(123456789.0), std::string("123456789"));
    CHECK_EQ(zfmt(2.25, 1), std::string("2.3"));
    CHECK_EQ(zfmt(0.05, 0), std::string("0"));
    CHECK_EQ(zfmt(9.96, 1), std::string("10.0"));
    CHECK_EQ(zfmt(-3.0, 2), std::string("-3.00"));
    CHECK_EQ(zfmt(1e-7), std::string("0.0000001"));
}

TEST(util_reader_varint) {
    std::string b;
    put_varint(b, 300);
    put_svarint(b, -5);
    put_str(b, "hi");
    Reader r(b);
    CHECK_EQ(*r.varint(), uint64_t{300});
    CHECK_EQ(*r.svarint(), int64_t{-5});
    CHECK(*r.str() == "hi");
    CHECK(!r.u8());
    std::string bad(11, '\xff');
    Reader r2(bad);
    CHECK(!r2.varint());
}

TEST(util_parse) {
    CHECK_EQ(*parse_duration("15m"), int64_t{900});
    CHECK(!parse_duration("x"));
    CHECK_EQ(*parse_i64(" -12\n"), int64_t{-12});
    CHECK(!parse_u64("18446744073709551616"));
    CHECK_EQ(crc32("123456789"), 0xCBF43926u);
    Lines ls("a\nb\n");
    int n = 0;
    while (ls.next()) n++;
    CHECK_EQ(n, 3);
}

TEST(series_registry) {
    Registry r;
    auto a = r.add("cpu", 10);
    CHECK_EQ(r.add("cpu", 1), a);
    CHECK_EQ(r.generation(), 1u);
    Sample s;
    s.reset(r.size(), 5);
    s.setf(a, 10, 12.34);
    CHECK_EQ(s.get(a), int64_t{123});
    CHECK(unit_of("p.cpu") == Unit::Watts);
}

TEST(util_fmt_local_extremes) {
    for (int64_t t : {std::numeric_limits<int64_t>::min(), int64_t{-1000000000000000}, int64_t{0},
                      std::numeric_limits<int64_t>::max()}) {
        auto s = fmt_local(t);
        CHECK_EQ(s.size(), size_t{16});
    }
    CHECK(!parse_duration("999999999999999999y"));
}
