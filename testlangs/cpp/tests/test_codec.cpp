#include "codec.hpp"
#include "store.hpp"
#include "test.hpp"

using namespace vitals;

static std::vector<int64_t> roundtrip(const std::vector<int64_t>& in) {
    Scratch s;
    std::string b;
    if (!encode_column(s, b, in)) return {};
    std::vector<int64_t> out(in.size(), 12345);
    Reader r(b);
    if (!decode_column(r, out, s) || !r.done()) return {};
    return out;
}

TEST(codec_modes_roundtrip) {
    std::vector<std::vector<int64_t>> cases = {
        {kMissing, kMissing, kMissing},
        {7, 7, kMissing, 7},
        {1, 2, 3, 4, 5, 6, 7, 8},
        {100, 90, 120, kMissing, kMissing, 80, 81},
        {0, 1000000, -1000000, 5, kMissing},
        {INT32_MAX, INT32_MIN + 1, 0, INT32_MAX},
        {-(int64_t{1} << 59), (int64_t{1} << 59) - 1, 0},
        {42},
    };
    std::vector<int64_t> big(3600);
    for (size_t i = 0; i < big.size(); i++) big[i] = i % 17 == 0 ? kMissing : static_cast<int64_t>(i * i % 1000) - 500;
    cases.push_back(big);
    std::vector<int64_t> zeros(1000, 0);
    zeros[999] = 1;
    cases.push_back(zeros);
    for (const auto& c : cases) CHECK(roundtrip(c) == c);
}

TEST(codec_values_beyond_60_bits_fail_cleanly) {
    Scratch s;
    std::string b;
    std::vector<int64_t> v = {0, int64_t{1} << 62, 0, int64_t{1} << 62};
    CHECK(!encode_column(s, b, v));
}

TEST(codec_simple8b_roundtrip) {
    std::vector<uint64_t> v;
    for (uint64_t i = 0; i < 500; i++) v.push_back(i % 3 == 0 ? 0 : (i * 2654435761u) % (uint64_t{1} << (i % 61)));
    std::string b;
    const size_t nw = simple8b_encode(b, v);
    CHECK_EQ(b.size(), nw * 8);
    std::vector<uint64_t> out(v.size());
    Reader r(b);
    CHECK(simple8b_decode(r, nw, out).has_value());
    CHECK(out == v);
}

TEST(codec_decode_rejects_garbage) {
    Scratch s;
    std::vector<int64_t> out(10);
    const std::string_view bad[] = {std::string_view(""), std::string_view("\x00", 1), std::string_view("\x01\x0a\x09", 3),
                                    std::string_view("\x02\x05\x05\x02", 4), std::string_view("\x01\x0a\x05", 3),
                                    std::string_view("\x01\x0a\x03\x00\x01\xff\xff\xff\xff\xff\xff\xff\xff", 13)};
    for (auto b : bad) {
        Reader r(b);
        CHECK(!decode_column(r, out, s));
    }
}

TEST(codec_wrapping_deltas_decode_without_ub) {
    std::string b;
    put_varint(b, 1);  // one run: all present
    put_varint(b, 3);
    put_u8(b, static_cast<uint8_t>(ColMode::Delta));
    put_svarint(b, INT64_MAX);
    std::vector<uint64_t> d = {kMaxSimple8b, 5};
    std::string w;
    put_varint(b, simple8b_encode(w, d));
    b += w;
    Scratch s;
    std::vector<int64_t> out(3);
    Reader r(b);
    CHECK(decode_column(r, out, s).has_value());
}
