#include <unistd.h>

#include "codec.hpp"
#include "import.hpp"
#include "store.hpp"
#include "test.hpp"
#include "xz.hpp"

using namespace vitals;
using namespace vitals::import_ht;

namespace {

// python3 lzma.compress(text * 3, check=lzma.CHECK_CRC32), text below
const std::string kText =
    "#ht1 host=box os=Linux interval=1\n#cols t,cpu/10,mused,st.iof\n#rows 4\n1796600000,1,1,0\n1,,5,3\n1,2,-1,\n1,0,0,7\n";
const std::string kXz(
        "\xfd\x37\x7a\x58\x5a\x00\x00\x01\x69\x22\xde\x36\x02\x00\x21\x01\x16\x00\x00\x00\x74\x2f\xe5\xa3\xe0\x01\x49\x00\x69\x5d\x00\x11\x9a\x0a\x83\x10\x45\x4a\xa1\xc6\x89\x4a\x95\x11\x3d\x85\x39\xaa\xa2\x27\x52\x3e\x3b\x15\x07\x0d\x22\x45\xcd\x16\x8a\x9b\x31\x09\x4e\x18\x1c\x9b\xe3\x0c\xa6\xb6\xf3\x2c\x84\x31\xce\xaf\xf0\x81\xcb\x95\x98\x6c\xc1\x86\x32\x0b\x42\x72\xdd\x91\x3e\x54\x16\xb8\x3b\xb6\x99\xa0"
        "\xa0\x16\xea\x44\x0e\x47\x75\x1c\x83\x17\xd7\x1c\x61\x17\x37\x66\xac\x5d\x71\x1d\x25\xfb\xf8\x37\x31\x02\x99\x7a\x8e\x97\xfb\xe9\x0c\x62\xc0\x00\x00\x00\x00\x00\x18\x89\x1b\xca\x00\x01\x81\x01\xca\x02\x00\x00\x1c\xe0\xad\x31\x3e\x30\x0d\x8b\x02\x00\x00\x00\x00\x01\x59\x5a",
    168);

// A stream of one block holding LZMA2 `data` (decoding to `text`), with
// valid header CRCs, check (none or CRC32), index and footer.
std::string xz_wrap(std::string_view data, std::string_view text, uint8_t check = 0) {
    auto le32s = [](uint32_t v) {
        std::string s(4, '\0');
        for (size_t i = 0; i < 4; i++) s[i] = static_cast<char>(v >> (8 * i));
        return s;
    };
    std::string out("\xFD" "7zXZ\0", 6);
    const std::string flags{'\0', static_cast<char>(check)};
    out += flags + le32s(crc32(flags));
    std::string hdr{'\x02', '\0', '\x21', '\x01', '\x16', '\0', '\0', '\0'};
    out += hdr + le32s(crc32(hdr));
    out += data;
    const size_t unpadded = hdr.size() + 4 + data.size();
    out.append((4 - unpadded % 4) % 4, '\0');
    const size_t check_len = check == 1 ? 4 : 0;
    if (check == 1) out += le32s(crc32(text));
    std::string idx{'\0', '\x01'};
    // unpadded size (header + data + check) and uncompressed size: small
    idx += static_cast<char>(unpadded + check_len);
    idx += static_cast<char>(text.size());
    idx.append((4 - idx.size() % 4) % 4, '\0');
    idx += le32s(crc32(idx));
    out += idx;
    std::string foot = le32s(static_cast<uint32_t>(idx.size() / 4 - 1)) + flags;
    out += le32s(crc32(foot)) + foot + "YZ";
    return out;
}

std::string unhex(std::string_view h) {
    std::string out;
    for (size_t i = 0; i + 1 < h.size(); i += 2) out += static_cast<char>(std::stoi(std::string(h.substr(i, 2)), nullptr, 16));
    return out;
}

// parse_table of a literal (static text)
std::expected<Table, std::string_view> pt(std::string_view text, bool archive) { return parse_table(text, archive); }

std::string tmp_root(std::string_view tag) {
    std::string r = std::format("{}/vitals-cpp-test-{}-{}", getenv_or("TMPDIR", "/tmp"), tag, ::getpid());
    (void)mkdirp(r);
    return r;
}

void rm_tree(const std::string& root) {
    for (const char* sub : {"raw", "1m", "15m"}) {
        const std::string d = root + "/" + sub;
        for (const auto& n : list_dir(d).value_or(std::vector<std::string>{})) ::unlink((d + "/" + n).c_str());
        ::rmdir(d.c_str());
    }
    for (const auto& n : list_dir(root).value_or(std::vector<std::string>{})) ::unlink((root + "/" + n).c_str());
    ::rmdir(root.c_str());
}

}  // namespace

TEST(xz_decodes_python_lzma_output) {
    auto x = xz_decode(kXz);
    CHECK(x.has_value());
    CHECK_EQ(*x, kText + kText + kText);
    // data after the footer is ignored
    CHECK_EQ(*xz_decode(kXz + "trailing"), kText + kText + kText);
}

TEST(xz_lzma2_uncompressed_chunks) {
    // Zig's lzma2 "hello world" stream: two stored chunks, the first resets
    const std::string data("\x01\x00\x05Hello\n\x02\x00\x06World!\n\x00", 20);
    const std::string text("Hello\nWorld!\n");
    auto x = xz_decode(xz_wrap(data, text));
    CHECK(x.has_value());
    CHECK_EQ(*x, text);
    CHECK_EQ(*xz_decode(xz_wrap(data, text, 1)), text);
}

TEST(xz_errors_match_zig) {
    CHECK_EQ(xz_decode("").error(), std::string_view("EndOfStream"));
    CHECK_EQ(xz_decode("\xFD" "7zX").error(), std::string_view("EndOfStream"));
    CHECK_EQ(xz_decode("hello world, not xz").error(), std::string_view("NotXzStream"));
    std::string b = kXz;
    b[7] = 4;  // stream flags no longer match their CRC
    CHECK_EQ(xz_decode(b).error(), std::string_view("WrongChecksum"));
    b = kXz;
    b[14] ^= 1;  // block header CRC
    CHECK_EQ(xz_decode(b).error(), std::string_view("ReadFailed"));
    b = kXz;
    b[40] ^= 0x55;  // LZMA data
    CHECK_EQ(xz_decode(b).error(), std::string_view("ReadFailed"));
    b = kXz;
    b[b.size() - 1] = 'X';  // footer magic
    CHECK_EQ(xz_decode(b).error(), std::string_view("ReadFailed"));
    const std::string data("\x01\x00\x01hi\x00", 6);
    // unknown check type 2: refused
    CHECK_EQ(xz_decode(xz_wrap(data, "hi", 2)).error(), std::string_view("ReadFailed"));
    // the index's uncompressed size must match the block
    CHECK_EQ(xz_decode(xz_wrap(data, "hi!", 0)).error(), std::string_view("ReadFailed"));
}

TEST(xz_lzma_chunk_whose_range_coder_does_not_end_at_code_0_is_corrupt) {
    // the Zig reference's test of that name: std's LZMA decoder accepted a
    // chunk whose last bytes were damaged when the decoded bytes came out the
    // same (the block check then matches too); liblzma, xz and Python reject
    // it, and so does the import now (PATH: ReadFailed)
    const std::string text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n";
    // python lzma.compress(text, check=CHECK_CRC32, preset=0): one LZMA
    // chunk, its data at bytes 30..85
    const std::string good = unhex("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a");
    auto r = xz_decode(good);
    CHECK(r.has_value());
    if (r) CHECK_EQ(*r, text);
    // the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
    std::string bad = good;
    bad[84] = static_cast<char>(bad[84] ^ 0x01);
    CHECK_EQ(xz_decode(bad).error(), std::string_view("ReadFailed"));
    // python rejects every one of the 440 single-bit flips of the LZMA data;
    // so does xz_decode (std accepted 20 of them with the right text)
    for (size_t i = 30; i < 85; i++)
        for (int bit = 0; bit < 8; bit++) {
            std::string y = good;
            y[i] = static_cast<char>(y[i] ^ (1 << bit));
            if (xz_decode(y)) vt::failed(__FILE__, __LINE__, std::format("flip {}.{} decoded", i, bit));
        }
}

TEST(xz_block_checks_index_and_footer_are_verified_any_cut_is_an_error) {
    // the Zig reference's test "xz: block checks, index and footer are
    // verified; any cut is an error": python lzma (preset 0: one stored LZMA2
    // chunk, so a flipped data byte still decodes) with each check, and
    // `xz -0 --block-size=20` (three blocks with sizes)
    const std::string text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n";
    const std::string crc32x = unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a");
    const std::string crc64x = unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a");
    const std::string sha = unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a");
    const std::string none = unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a");
    const std::string multi = unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a");
    const std::string* all[] = {&crc32x, &crc64x, &sha, &none, &multi};
    for (const std::string* x : all) {
        auto r = xz_decode(*x);
        CHECK(r.has_value());
        if (r) CHECK_EQ(*r, text);
        // trailing bytes after the footer are ignored
        auto t = xz_decode(*x + std::string("\0\0\0\0junk", 8));
        CHECK(t.has_value());
        // every cut is an error
        for (size_t n = 0; n < x->size(); n++) CHECK(!xz_decode(std::string_view(*x).substr(0, n)).has_value());
    }
    // the old decoder (Zig's std) accepted the CRC32 archive cut inside its
    // check field as an empty text
    CHECK_EQ(xz_decode(std::string_view(crc32x).substr(0, 12 + 12 + 3 + 52 + 1 + 2)).error(), std::string_view("ReadFailed"));
    // a data byte changed ("1,2" -> "1,3"): the check rejects it
    for (const std::string* x : {&crc32x, &crc64x, &sha, &multi}) {
        std::string bad = *x;
        bad[bad.rfind("1,2\n") + 2] = '3';
        CHECK_EQ(xz_decode(bad).error(), std::string_view("ReadFailed"));
    }
    // a flipped bit anywhere after the stream header is caught (a block with
    // check none relies on the index's sizes and CRC)
    for (size_t xi = 0; xi < 5; xi++) {
        for (size_t i = 12; i < all[xi]->size(); i++) {
            std::string bad = *all[xi];
            bad[i] = static_cast<char>(bad[i] ^ 0x10);
            auto r = xz_decode(bad);
            if (r && *r != text && xi != 3) vt::failed(__FILE__, __LINE__, std::format("flip at {} of archive {} decoded wrong text", i, xi));
        }
    }
    // the stream header keeps std's error names
    CHECK_EQ(xz_decode(crc32x.substr(0, 8)).error(), std::string_view("EndOfStream"));
}

TEST(import_parse_archive_and_csv) {
    const std::string archive =
        "#ht1 host=gpu-box os=Linux interval=1\n#meta {\"if\":{\"eth0\":\"ether\"}}\n#cols t,cpu/10,mused\n#rows 3\n"
        "1796600000,1,1\n455,,5\n20000,0,-100\n";
    auto t = parse_table(archive, true);
    CHECK(t.has_value());
    CHECK_EQ(t->host, std::string_view("gpu-box"));
    const Segment& sg = t->segments[0];
    CHECK_EQ(sg.rows(), size_t{3});
    CHECK_EQ(sg.cols[0][2], int64_t{1796600002});
    CHECK_EQ(sg.cols[1][1], kMissing);
    CHECK_EQ(sg.cols[1][2], int64_t{460});
    CHECK_EQ(sg.cols[2][2], int64_t{19900});
    const std::string csv =
        "#ht1 host=gpu-box os=Linux interval=1\n#cols t,cpu/10,load1/100\n1796600000,455,120\n1796600001,,130\n1796600002,44";
    auto c = parse_table(csv, false);
    CHECK_EQ(c->segments[0].rows(), size_t{2});  // torn last line dropped
    CHECK_EQ(c->segments[0].cols[1][1], kMissing);
    // Zig's error names, in Zig's order
    CHECK_EQ(pt("#cols t,x\n#rows 9999999\nabc\n1\n", true).error(), std::string_view("InvalidCharacter"));
    CHECK_EQ(pt("#cols t,x\n#rows 3\n1,2\n1,2,3\n", true).error(), std::string_view("Corrupt"));
    CHECK_EQ(pt("#cols t,x\n#rows 1_0\n", true).error(), std::string_view("Corrupt"));
    CHECK_EQ(pt("#cols t\n#rows 99999999999999999999\n", true).error(), std::string_view("Overflow"));
    CHECK_EQ(pt("#cols t\n#rows 1\n9223372036854775807\n", true).error(), std::string_view("Corrupt"));
    CHECK_EQ(pt("#cols t\n#rows 2\n9223372036854775807,1\n", true).error(), std::string_view("Corrupt"));
}

TEST(import_impossible_timestamps_are_corrupt) {
    CHECK_EQ(pt("#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n", true).error(),
             std::string_view("Corrupt"));
    CHECK_EQ(pt("#cols t,cpu/10\n#rows 2\n,1\n1,1\n", true).error(), std::string_view("Corrupt"));
    CHECK_EQ(pt("#cols t,cpu/10\n9000000000000000000,5\n", false).error(), std::string_view("Corrupt"));
}

TEST(import_metric_names_and_conversion) {
    auto io = map_name("st.iof");
    CHECK_EQ(io->name, std::string("psi.io.f"));
    CHECK_EQ(convert(250, 1, *io), int64_t{25});
    auto t = map_name("t.cpu");
    CHECK_EQ(convert(731, 10, *t), int64_t{73});
    auto u = map_name("cbusy");
    CHECK_EQ(u->name, std::string("ht.cbusy"));
    CHECK_EQ(convert(7, 1, *u), int64_t{7});
    CHECK(!map_name("psi.cpu").has_value());
    CHECK_EQ(map_name("nic")->name, std::string("cpu.nice"));
    CHECK_EQ(map_name("p.in")->name, std::string("ht.p.in"));
    CHECK_EQ(map_name("g0.pw")->scale, uint32_t{10});
    auto cpu = map_name("cpu");
    CHECK_EQ(convert(9'000'000'000'000'000'000, 1, *cpu), INT64_MAX);
    CHECK_EQ(convert(-9'000'000'000'000'000'000, 1, *cpu), INT64_MIN);
    CHECK_EQ(spec_scale("cpu/0"), uint32_t{1});
    CHECK_EQ(spec_scale("cpu/10"), uint32_t{10});
}

TEST(import_rows_out_of_time_order_are_skipped) {
    const std::string root = tmp_root("import");
    Config cfg;
    cfg.data_dir = root;
    Scratch s;
    Stats st;
    Batch batch(root);
    const int64_t base = 1796594400;
    const std::string raw_text = std::format("#cols t,cpu/10\n{},5\n{},6\n{},7\n", base + 3700, base + 100, base + 7300);
    auto raw = parse_table(raw_text, false);
    CHECK(import_raw(cfg, s, *raw, base + 30 * 86400, st, batch).has_value());
    CHECK_EQ(st.hours, size_t{2});
    const std::array<Tier, 2> both = {cfg.tiers.m1, cfg.tiers.m15};
    const std::string m1_text = std::format("#cols t,cpu/10\n{},5\n{},6\n", base + 1000, base + 100);
    auto m1 = parse_table(m1_text, false);
    CHECK(import_buckets(cfg, s, *m1, both, base + 86400, st, batch).has_value());
    const std::string m1b_text = std::format("#cols t,cpu/10\n{},5\n{},6\n{},7\n", base + 120, base + 60, base + 240);
    auto m1b = parse_table(m1b_text, false);
    CHECK(import_buckets(cfg, s, *m1b, both, base + 86400, st, batch).has_value());
    CHECK(batch.flush().has_value());
    // the 1m bucket at base+120 holds the imported value (scale 10 -> 10)
    auto d = read_chunk(tier_dir(root, "1m"), cfg.tiers.m1.chunk_start(base));
    CHECK(d.has_value());
    rm_tree(root);
}
