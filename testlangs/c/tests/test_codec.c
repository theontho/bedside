#include <stdlib.h>

#include "codec.h"
#include "test.h"

static uint64_t seed = 0xC0FFEE;
static uint64_t rnd(void) {
    uint64_t z = (seed += 0x9E3779B97F4A7C15ULL);
    z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
    z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
    return z ^ (z >> 31);
}

static size_t round_trip(const int64_t *slots, size_t n) {
    scratch_t s = {0};
    buf_t out = {0};
    CHECK_EQ(encode_column(&s, &out, slots, n), 0);
    int64_t *back = xmalloc((n + 1) * sizeof *back);
    uint64_t *u = xmalloc((n + 1) * sizeof *u);
    rd_t r = rd_init(out.p, out.len);
    CHECK_EQ(decode_column(&r, back, n, u), 0);
    CHECK_EQ(r.pos, out.len);
    CHECK(memcmp(back, slots, n * sizeof *slots) == 0);
    size_t len = out.len;
    free(back);
    free(u);
    buf_free(&out);
    scratch_free(&s);
    return len;
}

TEST(zigzag_varint) {
    int64_t cases[] = {0, 1, -1, 2, -2, INT64_MAX, INT64_MIN + 1, INT64_MIN};
    for (size_t i = 0; i < ARRAY_LEN(cases); i++) CHECK_EQ(unzigzag(zigzag(cases[i])), cases[i]);
    CHECK_EQ(zigzag(-1), 1);
    CHECK_EQ(zigzag(1), 2);
    buf_t b = {0};
    uint64_t vs[] = {0, 1, 127, 128, 300, 1ULL << 35, UINT64_MAX};
    for (size_t i = 0; i < ARRAY_LEN(vs); i++) buf_varint(&b, vs[i]);
    rd_t r = rd_init(b.p, b.len);
    for (size_t i = 0; i < ARRAY_LEN(vs); i++) {
        uint64_t v;
        CHECK_EQ(rd_varint(&r, &v), 0);
        CHECK(v == vs[i]);
    }
    uint64_t v;
    CHECK_EQ(rd_varint(&r, &v), -1);
    buf_free(&b);
}

TEST(simple8b_round_trip) {
    uint64_t vals[1000], out[1000];
    for (int i = 0; i < 1000; i++) vals[i] = i % 97 < 50 ? 0 : rnd() >> (4 + rnd() % 60);
    buf_t b = {0};
    size_t n = simple8b_encode(&b, vals, 1000);
    rd_t r = rd_init(b.p, b.len);
    CHECK_EQ(simple8b_decode(&r, n, out, 1000), 0);
    CHECK(memcmp(vals, out, sizeof vals) == 0);
    buf_free(&b);
}

TEST(column_modes) {
    static int64_t c[3600];
    for (int i = 0; i < 3600; i++) c[i] = 42;
    CHECK(round_trip(c, 3600) < 10);
    for (int i = 0; i < 3600; i++) c[i] = MISSING;
    CHECK(round_trip(c, 3600) < 6);
    for (int i = 0; i < 3600; i++) c[i] = (int64_t)i * 7 + 1000;
    CHECK(round_trip(c, 3600) < 150);
    for (int i = 0; i < 3600; i++) c[i] = i % 600 < 30 ? MISSING : i % 17;
    round_trip(c, 3600);
    int64_t a[] = {5}, b[] = {5, -9}, d[] = {MISSING, 3}, e[] = {INT32_MAX, INT32_MIN, 0, INT32_MAX};
    round_trip(a, 1);
    round_trip(b, 2);
    round_trip(d, 2);
    round_trip(e, 4);
}

TEST(column_fuzz) {
    static int64_t buf[4000];
    for (int iter = 0; iter < 400; iter++) {
        size_t n = 1 + rnd() % 4000;
        int style = (int)(rnd() % 5);
        int64_t amp = (int64_t)1 << (rnd() % 40);
        int64_t x = (int64_t)(rnd() % (uint64_t)(2 * amp + 1)) - amp;
        for (size_t i = 0; i < n; i++) {
            switch (style) {
            case 0: x = (int64_t)(rnd() % (uint64_t)(2 * amp + 1)) - amp; break;
            case 1: x += (int64_t)(rnd() % 7) - 3; break;
            case 2: x += 5; break;
            case 3: x = rnd() & 1 ? 0 : amp; break;
            default: x = (int64_t)(int32_t)rnd();
            }
            buf[i] = rnd() % 100 < 3 ? MISSING : x;
        }
        round_trip(buf, n);
    }
}

TEST(column_extremes_rejected_not_crashing) {
    int64_t v[] = {INT64_MAX, INT64_MIN + 1, 0};
    scratch_t s = {0};
    buf_t out = {0};
    CHECK_EQ(encode_column(&s, &out, v, 3), -1); /* spans more than 2^60 */
    buf_free(&out);
    scratch_free(&s);
}

TEST(decode_garbage_never_crashes) {
    uint8_t bytes[256];
    int64_t out[500];
    uint64_t u[500];
    for (int iter = 0; iter < 20000; iter++) {
        size_t n = rnd() % sizeof bytes;
        for (size_t i = 0; i < n; i++) bytes[i] = (uint8_t)rnd();
        size_t m = 1 + rnd() % 500;
        rd_t r = rd_init(bytes, n);
        decode_column(&r, out, m, u);
    }
}

TEST(zfmt_matches_zig) {
    char b[64];
    CHECK_STR(zfmt(b, sizeof b, 45.7, -1), "45.7");
    CHECK_STR(zfmt(b, sizeof b, 30, -1), "30");
    CHECK_STR(zfmt(b, sizeof b, 0.55, -1), "0.55");
    CHECK_STR(zfmt(b, sizeof b, 1.0 / 3, -1), "0.3333333333333333");
    CHECK_STR(zfmt(b, sizeof b, 0.125, 2), "0.13"); /* Zig rounds the shortest digits half up */
    CHECK_STR(zfmt(b, sizeof b, 2.5, 0), "3");
    CHECK_STR(zfmt(b, sizeof b, 0.004, 2), "0.00");
    CHECK_STR(zfmt(b, sizeof b, 0.006, 2), "0.01");
    CHECK_STR(zfmt(b, sizeof b, 99.96, 1), "100.0");
    CHECK_STR(zfmt(b, sizeof b, 0, 3), "0.000");
    CHECK_STR(zfmt(b, sizeof b, -1.5, 1), "-1.5");
    CHECK_STR(zfmt(b, sizeof b, 1e21, -1), "1000000000000000000000");
    CHECK_STR(zfmt(b, sizeof b, 12345.678, 0), "12346");
}
