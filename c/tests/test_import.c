/* import-host-telemetry and the xz decoder (ports of import.zig's tests plus
 * xz cases). */
#include <stdlib.h>

#include "config.h"
#include "import.h"
#include "store.h"
#include "test.h"
#include "xz.h"

static const uint8_t xz_hello[] = {
    0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x01, 0x69, 0x22, 0xde, 0x36, 0x02, 0x00, 0x21, 0x01, 0x16,
    0x00, 0x00, 0x00, 0x74, 0x2f, 0xe5, 0xa3, 0x01, 0x00, 0x0c, 0x48, 0x65, 0x6c, 0x6c, 0x6f, 0x0a, 0x57,
    0x6f, 0x72, 0x6c, 0x64, 0x21, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x43, 0xa3, 0xa2, 0x15, 0x00, 0x01, 0x21,
    0x0d, 0x75, 0xdc, 0xa8, 0xd2, 0x90, 0x42, 0x99, 0x0d, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x59, 0x5a,
};

/* python: lzma.compress("".join("row %d,%d\n" % (i, i*i%97) for i in range(40)), check=CRC64) */
static const uint8_t xz_rows[] = {
    0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04, 0xe6, 0xd6, 0xb4, 0x46, 0x02, 0x00, 0x21, 0x01, 0x16, 0x00, 0x00,
    0x00, 0x74, 0x2f, 0xe5, 0xa3, 0xe0, 0x01, 0x7e, 0x00, 0x9b, 0x5d, 0x00, 0x39, 0x1b, 0xcb, 0x50, 0x20, 0x9f, 0xe6,
    0x52, 0xa0, 0x24, 0xaf, 0x6a, 0x39, 0xc3, 0x80, 0xa9, 0x37, 0xa5, 0x6a, 0x9e, 0x3b, 0xb6, 0xa7, 0xac, 0x54, 0x3e,
    0x17, 0x77, 0x82, 0xa4, 0x61, 0x59, 0x3b, 0x54, 0x1d, 0xeb, 0x18, 0x4d, 0xbb, 0xab, 0xdb, 0xe1, 0x19, 0x00, 0xcf,
    0x71, 0x9e, 0x9c, 0x95, 0x38, 0x1e, 0xa6, 0x5d, 0x13, 0x85, 0x8f, 0x96, 0xc7, 0x96, 0xa8, 0x42, 0x0a, 0x85, 0x72,
    0x76, 0x8b, 0x69, 0x52, 0x91, 0xfa, 0x70, 0xcd, 0xf9, 0x3a, 0xca, 0x29, 0xa3, 0x04, 0x56, 0xd2, 0x0b, 0x3c, 0x36,
    0x9c, 0x24, 0x2d, 0xae, 0x6f, 0x26, 0xc5, 0x75, 0x6d, 0xd6, 0x96, 0xa2, 0x98, 0xae, 0x12, 0x1d, 0xd8, 0x20, 0xa6,
    0x16, 0x03, 0x86, 0x2a, 0x52, 0x53, 0x4b, 0xe5, 0x02, 0x2a, 0x0f, 0x03, 0x44, 0x67, 0x9d, 0x44, 0x4d, 0x81, 0xa2,
    0x89, 0x28, 0xcd, 0x9c, 0xa9, 0xf9, 0xd3, 0x15, 0xde, 0x03, 0x94, 0x3a, 0x2f, 0xb2, 0x12, 0x5b, 0x4e, 0x25, 0x74,
    0x47, 0x40, 0xd3, 0xbf, 0xc8, 0x0c, 0x75, 0xa1, 0xf3, 0xe9, 0xfe, 0x69, 0x27, 0x14, 0x00, 0x00, 0x00, 0xe8, 0xd1,
    0xa5, 0xbf, 0x1c, 0x1e, 0x97, 0x15, 0x00, 0x01, 0xb7, 0x01, 0xff, 0x02, 0x00, 0x00, 0x3f, 0x0c, 0x7b, 0x24, 0xb1,
    0xc4, 0x67, 0xfb, 0x02, 0x00, 0x00, 0x00, 0x00, 0x04, 0x59, 0x5a,
};

static bool xz_is(const uint8_t *in, size_t n, const char *want_text, const char *want_err) {
    buf_t out = {0};
    const char *err = NULL;
    int rc = xz_decode(in, n, &out, &err);
    bool ok = want_err ? rc != 0 && !strcmp(err, want_err) && out.len == 0
                       : rc == 0 && out.len == strlen(want_text) && !memcmp(out.p, want_text, out.len);
    if (!ok) fprintf(stderr, "  xz: rc=%d err=%s len=%zu\n", rc, rc ? err : "-", out.len);
    buf_free(&out);
    return ok;
}

TEST(xz_decodes_stored_and_lzma_blocks) {
    CHECK(xz_is(xz_hello, sizeof xz_hello, "Hello\nWorld!\n", NULL));
    buf_t want = {0};
    for (int i = 0; i < 40; i++) buf_printf(&want, "row %d,%d\n", i, i * i % 97);
    buf_byte(&want, 0);
    CHECK(xz_is(xz_rows, sizeof xz_rows, (const char *)want.p, NULL));
    buf_free(&want);
}

TEST(xz_errors_are_zigs) {
    CHECK(xz_is(xz_hello, 4, NULL, "EndOfStream"));
    uint8_t bad[sizeof xz_hello];
    memcpy(bad, xz_hello, sizeof bad);
    bad[0] = 0;
    CHECK(xz_is(bad, sizeof bad, NULL, "NotXzStream"));
    memcpy(bad, xz_hello, sizeof bad);
    bad[8] ^= 1; /* stream header CRC */
    CHECK(xz_is(bad, sizeof bad, NULL, "WrongChecksum"));
    memcpy(bad, xz_hello, sizeof bad);
    bad[20] ^= 1; /* block header CRC */
    CHECK(xz_is(bad, sizeof bad, NULL, "ReadFailed"));
    /* the block check is verified (std.compress.xz skipped it) */
    memcpy(bad, xz_hello, sizeof bad);
    bad[44] ^= 0xFF;
    CHECK(xz_is(bad, sizeof bad, NULL, "ReadFailed"));
    /* cut inside the check field: an error (std ended without that block) */
    CHECK(xz_is(xz_hello, 46, NULL, "ReadFailed"));
    /* cut in the index or footer */
    CHECK(xz_is(xz_hello, sizeof xz_hello - 1, NULL, "ReadFailed"));
    CHECK(xz_is(xz_rows, 100, NULL, "ReadFailed"));
    /* every truncation and single-byte flip of a real stream stays in bounds */
    for (size_t n = 0; n <= sizeof xz_rows; n++) {
        buf_t out = {0};
        const char *err;
        xz_decode(xz_rows, n, &out, &err);
        buf_free(&out);
    }
    uint8_t flip[sizeof xz_rows];
    for (size_t i = 12; i < sizeof xz_rows; i++)
        for (int bit = 0; bit < 8; bit++) {
            memcpy(flip, xz_rows, sizeof flip);
            flip[i] ^= (uint8_t)(1 << bit);
            buf_t out = {0};
            const char *err;
            xz_decode(flip, sizeof flip, &out, &err);
            buf_free(&out);
        }
}

static size_t unhex(const char *h, uint8_t *out) {
    size_t n = strlen(h) / 2;
    for (size_t i = 0; i < n; i++) {
        unsigned v;
        sscanf(h + 2 * i, "%2x", &v);
        out[i] = (uint8_t)v;
    }
    return n;
}

/* import.zig "xz: an LZMA chunk whose range coder does not end at code 0
 * is corrupt" (regression: a chunk whose last bytes were damaged decoded to
 * the same bytes, so the block check matched too; liblzma, xz and Python
 * reject it, and so does the import now: PATH: ReadFailed) */
TEST(xz_lzma_chunk_range_coder_must_end_at_code_0) {
    static const char text[] = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n";
    /* python lzma.compress(text, check=CHECK_CRC32, preset=0): one LZMA
     * chunk, its data at bytes 30..85 */
    uint8_t good[128], y[128];
    size_t n = unhex("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a", good);
    CHECK(xz_is(good, n, text, NULL));
    /* the last data byte 0x00 -> 0x01: same text, but code != 0 at the end */
    memcpy(y, good, n);
    y[84] ^= 0x01;
    CHECK(xz_is(y, n, NULL, "ReadFailed"));
    /* python rejects every one of the 440 single-bit flips of the LZMA data;
     * so does xz_decode (Zig's std accepted 20 of them with the right text) */
    int decoded = 0;
    for (size_t i = 30; i < 85; i++)
        for (int bit = 0; bit < 8; bit++) {
            memcpy(y, good, n);
            y[i] ^= (uint8_t)(1 << bit);
            buf_t out = {0};
            const char *err;
            if (xz_decode(y, n, &out, &err) == 0) {
                fprintf(stderr, "  flip %zu.%d decoded\n", i, bit);
                decoded++;
            }
            buf_free(&out);
        }
    CHECK_EQ(decoded, 0);
}

/* import.zig "xz: block checks, index and footer are verified; any cut is an
 * error" (regression: std's decoder did not verify block checks, and an
 * archive cut inside a block's check field decoded as a clean end) */
TEST(xz_checks_index_and_footer_are_verified_any_cut_is_an_error) {
    static const char text[] = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n";
    /* python lzma (preset 0: one stored LZMA2 chunk, so a flipped data byte
     * still decodes) and `xz -0 --block-size=20` (three blocks with sizes) */
    static const char *hex[5] = {
        "fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a",
        "fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a",
        "fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a",
        "fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a",
        "fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a",
    };
    uint8_t x[5][256], bad[300];
    size_t xn[5];
    for (size_t k = 0; k < 5; k++) xn[k] = unhex(hex[k], x[k]);
    for (size_t k = 0; k < 5; k++) {
        CHECK(xz_is(x[k], xn[k], text, NULL));
        /* trailing bytes after the footer are ignored, as std does */
        memcpy(bad, x[k], xn[k]);
        memcpy(bad + xn[k], "\0\0\0\0junk", 8);
        CHECK(xz_is(bad, xn[k] + 8, text, NULL));
        /* every cut is an error */
        for (size_t n = 0; n < xn[k]; n++) {
            buf_t out = {0};
            const char *err;
            if (xz_decode(x[k], n, &out, &err) == 0) {
                fprintf(stderr, "  cut at %zu of %zu decoded\n", n, xn[k]);
                CHECK(false);
            }
            CHECK_EQ(out.len, 0);
            buf_free(&out);
        }
    }
    /* the single-block CRC32 archive cut in its check field (std: "0 rows") */
    CHECK(xz_is(x[0], 12 + 12 + 3 + 52 + 1 + 2, NULL, "ReadFailed"));
    /* a data byte changed ("1,2" -> "1,3") is caught by the check */
    static const size_t checked[] = {0, 1, 2, 4};
    for (size_t c = 0; c < 4; c++) {
        size_t k = checked[c];
        memcpy(bad, x[k], xn[k]);
        size_t at = SIZE_MAX;
        for (size_t i = 0; i + 4 <= xn[k]; i++)
            if (!memcmp(bad + i, "1,2\n", 4)) at = i;
        CHECK(at != SIZE_MAX);
        bad[at + 2] = '3';
        CHECK(xz_is(bad, xn[k], NULL, "ReadFailed"));
    }
    /* a flipped bit anywhere after the stream header is caught (a block with
     * check none relies on the index's sizes and CRC) */
    for (size_t k = 0; k < 5; k++)
        for (size_t i = 12; i < xn[k]; i++) {
            memcpy(bad, x[k], xn[k]);
            bad[i] ^= 0x10;
            buf_t out = {0};
            const char *err;
            if (xz_decode(bad, xn[k], &out, &err) == 0 && k != 3 &&
                (out.len != strlen(text) || memcmp(out.p, text, out.len))) {
                fprintf(stderr, "  flip at %zu decoded wrong text\n", i);
                CHECK(false);
            }
            buf_free(&out);
        }
    /* the stream header keeps std's error names */
    CHECK(xz_is((const uint8_t *)"not xz at all", 13, NULL, "NotXzStream"));
    CHECK(xz_is(x[0], 8, NULL, "EndOfStream"));
    memcpy(bad, x[0], xn[0]);
    bad[7] = 4;
    CHECK(xz_is(bad, xn[0], NULL, "WrongChecksum"));
}

/* import.zig "csv rows: memory grows linearly with the row count" (C's
 * columns double; Zig copied each column one row longer per row) */
TEST(import_csv_memory_is_linear_in_rows) {
    static const size_t sizes[] = {500, 1000, 2000};
    for (size_t k = 0; k < 3; k++) {
        size_t rows = sizes[k];
        buf_t text = {0};
        buf_printf(&text, "#ht1 host=t\n#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10\n");
        for (size_t i = 0; i < rows; i++)
            buf_printf(&text, "%zu,%zu,%zu,%zu,%zu,%zu\n", 1796600000 + i, i % 1000, i % 300, i, i * 2, 400 + i % 90);
        table_t t;
        CHECK(parse_table((const char *)text.p, text.len, false, &t) == NULL);
        CHECK_EQ(t.segs[0].rows, rows);
        CHECK_EQ(t.segs[0].cols[0][rows - 1], (int64_t)(1796600000 + rows - 1));
        CHECK_EQ(t.segs[0].cols[3][rows - 1], (int64_t)(rows - 1));
        CHECK(t.segs[0].cap < 2 * rows + 64);
        table_free(&t);
        buf_free(&text);
    }
}

TEST(import_parse_archive_and_csv_text) {
    const char *archive = "#ht1 host=gpu-box os=Linux interval=1\n"
                          "#meta {\"if\":{\"eth0\":\"ether\"}}\n"
                          "#cols t,cpu/10,mused\n"
                          "#rows 3\n"
                          "1796600000,1,1\n"
                          "455,,5\n"
                          "20000,0,-100\n";
    table_t t;
    CHECK(parse_table(archive, strlen(archive), true, &t) == NULL);
    CHECK(str_eqc(t.host, "gpu-box"));
    CHECK_EQ(t.nsegs, 1);
    CHECK_EQ(t.segs[0].rows, 3);
    CHECK_EQ(t.segs[0].cols[0][2], 1796600002);
    CHECK(t.segs[0].cols[1][1] == MISSING);
    CHECK_EQ(t.segs[0].cols[1][2], 460);
    CHECK_EQ(t.segs[0].cols[2][2], 19900);
    table_free(&t);
    const char *csv = "#ht1 host=gpu-box os=Linux interval=1\n"
                      "#cols t,cpu/10,load1/100\n"
                      "1796600000,455,120\n"
                      "1796600001,,130\n"
                      "1796600002,44";
    CHECK(parse_table(csv, strlen(csv), false, &t) == NULL);
    CHECK_EQ(t.segs[0].rows, 2); /* torn last line dropped */
    CHECK(t.segs[0].cols[1][1] == MISSING);
    table_free(&t);
}

TEST(import_name_mapping_and_conversion) {
    target_t tg;
    CHECK(map_name(str_c("st.iof"), &tg));
    CHECK_STR(tg.name, "psi.io.f");
    CHECK_EQ(import_convert(250, 1, &tg), 25); /* 250 ms/s stalled = 25% */
    free(tg.name);
    CHECK(map_name(str_c("t.cpu"), &tg));
    CHECK_EQ(import_convert(731, 10, &tg), 73);
    free(tg.name);
    CHECK(map_name(str_c("cbusy"), &tg));
    CHECK_STR(tg.name, "ht.cbusy");
    CHECK_EQ(import_convert(7, 1, &tg), 7);
    free(tg.name);
    CHECK(!map_name(str_c("psi.cpu"), &tg));
    CHECK(map_name(str_c("nic"), &tg));
    CHECK_STR(tg.name, "cpu.nice");
    free(tg.name);
    /* regression: 9e18 in a cpu/1 column (scale 10) */
    CHECK(map_name(str_c("cpu"), &tg));
    CHECK(import_convert(INT64_C(9000000000000000000), 1, &tg) == INT64_MAX);
    CHECK(import_convert(-INT64_C(9000000000000000000), 1, &tg) == INT64_MIN);
    free(tg.name);
    CHECK_EQ(spec_scale(str_c("cpu/0")), 1);
    CHECK_EQ(spec_scale(str_c("cpu/1_0")), 10);
    CHECK_EQ(spec_scale(str_c("cpu/x")), 1);
}

static const char *parse_err(const char *text, bool archive) {
    table_t t;
    const char *e = parse_table(text, strlen(text), archive, &t);
    table_free(&t);
    return e ? e : "ok";
}

TEST(import_impossible_timestamps_and_bad_fields) {
    CHECK_STR(parse_err("#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n", true), "Corrupt");
    CHECK_STR(parse_err("#cols t,cpu/10\n#rows 2\n,1\n1,1\n", true), "Corrupt");
    CHECK_STR(parse_err("#cols t,cpu/10\n9000000000000000000,5\n", false), "Corrupt");
    CHECK_STR(parse_err("#cols t,cpu/10\n#rows 2\n1,x\n1,1\n", true), "InvalidCharacter");
    CHECK_STR(parse_err("#cols t,cpu/10\n#rows 1\n99999999999999999999x\n1\n", true), "Overflow");
    CHECK_STR(parse_err("#cols t,cpu/10\n#rows 1\n9223372036854775807\n1\n", true), "Corrupt");
    CHECK_STR(parse_err("#cols t,cpu/10\n#rows 2\n1,1,1\n1,1\n", true), "Corrupt");
    CHECK_STR(parse_err("#cols t,cpu/10\n#rows -0\n\n\n", true), "ok");
    CHECK_STR(parse_err("#cols t,cpu/10\n#rows -1\n", true), "Overflow");
    CHECK_STR(parse_err("#cols t\n#rows 1\n", true), "Corrupt");
    CHECK_STR(parse_err("#cols t,cpu\n#rows 1_0\n1,1,1,1,1,1,1,1,1,1\n", true), "Corrupt");
    CHECK_STR(parse_err("1,2\n#cols t\n+5\n-0\n1_0\n_1\n", false), "ok");
}

TEST(import_rows_out_of_time_order) {
    /* regression: raw rows 3700,100,7300 and 1m rows 1000,100 */
    char *root = test_tmpdir("import");
    config_t cfg;
    memset(&cfg, 0, sizeof cfg);
    cfg.data_dir = root;
    cfg.tiers = tiers_default();
    scratch_t s = {0};
    import_stats_t st = {0};
    batch_t batch;
    batch_init(&batch, root);
    int64_t base = 1796594400; /* an hour boundary */
    char text[256];
    table_t t;
    snprintf(text, sizeof text, "#cols t,cpu/10\n%lld,5\n%lld,6\n%lld,7\n", (long long)(base + 3700),
             (long long)(base + 100), (long long)(base + 7300));
    CHECK(parse_table(text, strlen(text), false, &t) == NULL);
    CHECK(import_raw(&cfg, &s, &t, base + 30 * 86400, &st, &batch) == NULL);
    CHECK_EQ(st.hours, 2);
    table_free(&t);
    const tier_t *targets[2] = {&cfg.tiers.m1, &cfg.tiers.m15};
    snprintf(text, sizeof text, "#cols t,cpu/10\n%lld,5\n%lld,6\n", (long long)(base + 1000), (long long)(base + 100));
    CHECK(parse_table(text, strlen(text), false, &t) == NULL);
    CHECK(import_buckets(&cfg, &s, &t, targets, 2, base + 86400, &st, &batch) == NULL);
    table_free(&t);
    snprintf(text, sizeof text, "#cols t,cpu/10\n%lld,5\n%lld,6\n%lld,7\n", (long long)(base + 120),
             (long long)(base + 60), (long long)(base + 240));
    CHECK(parse_table(text, strlen(text), false, &t) == NULL);
    CHECK(import_buckets(&cfg, &s, &t, targets, 2, base + 86400, &st, &batch) == NULL);
    CHECK_EQ(st.buckets_files, 2);
    CHECK_EQ(batch_flush(&batch), 0);
    batch_free(&batch);
    table_free(&t);
    scratch_free(&s);
    test_rmtree(root);
    free(root);
}
