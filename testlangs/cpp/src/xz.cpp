// xz / LZMA2 decoder (see xz.hpp). The LZMA2/LZMA data follows Zig 0.17's
// std.compress.{lzma2,lzma}; the container (headers, checks, index, footer)
// follows the Zig reference's own xzText/xzBody in testlangs/zig/src/import.zig, which also
// adds one check std lacks: every LZMA chunk's range coder ends at code 0.
// Names are kept close to make them easy to compare.
#include "xz.hpp"

#include <array>
#include <cstdint>
#include <optional>
#include <utility>
#include <vector>

#include "util.hpp"

namespace vitals {

namespace {

// Decoding errors; only their kind matters to the caller (see xz.hpp).
enum class XErr : uint8_t { EndOfStream, Corrupt, Unsupported, Overflow };

template <class T = void>
using XR = std::expected<T, XErr>;

// The compressed input (Zig's fixed std.Io.Reader).
struct In {
    std::string_view b;
    size_t pos = 0;
    [[nodiscard]] size_t left() const { return b.size() - pos; }
    XR<uint8_t> byte() {
        if (pos >= b.size()) return std::unexpected(XErr::EndOfStream);
        return static_cast<uint8_t>(b[pos++]);
    }
    XR<uint8_t> peek_byte() const {
        if (pos >= b.size()) return std::unexpected(XErr::EndOfStream);
        return static_cast<uint8_t>(b[pos]);
    }
    XR<std::string_view> take(size_t n) {
        if (left() < n) return std::unexpected(XErr::EndOfStream);
        std::string_view v = b.substr(pos, n);
        pos += n;
        return v;
    }
    XR<uint32_t> le32() {
        auto v = take(4);
        if (!v) return std::unexpected(v.error());
        return vitals::le32(v->data());
    }
    XR<uint16_t> be16() {
        auto v = take(2);
        if (!v) return std::unexpected(v.error());
        return static_cast<uint16_t>((uint8_t((*v)[0]) << 8) | uint8_t((*v)[1]));
    }
    XR<uint32_t> be32() {
        auto v = take(4);
        if (!v) return std::unexpected(v.error());
        uint32_t x = 0;
        for (char c : *v) x = (x << 8) | static_cast<uint8_t>(c);
        return x;
    }
    // Unsigned LEB128 into 64 bits (Zig takeLeb128(u64)): Overflow when the
    // value needs more bits; continuation bytes after the 10th must be zero.
    XR<uint64_t> leb128() {
        uint64_t val = 0;
        for (size_t i = 0; i < 10; i++) {
            auto b8 = byte();
            if (!b8) return std::unexpected(b8.error());
            const uint64_t bits = *b8 & 0x7f;
            const bool more = (*b8 & 0x80) != 0;
            val |= bits << (7 * i);
            if (i == 9) {
                bool fits = (bits >> 1) == 0;
                bool m = more;
                while (m) {
                    auto nb = byte();
                    if (!nb) return std::unexpected(nb.error());
                    if ((*nb & 0x7f) != 0) fits = false;
                    m = (*nb & 0x80) != 0;
                }
                if (!fits) return std::unexpected(XErr::Overflow);
                return val;
            }
            if (!more) return val;
        }
        return val;  // not reached
    }
};

#define XTRY(var, expr)                                     \
    auto var##_r = (expr);                                  \
    if (!var##_r) return std::unexpected(var##_r.error()); \
    auto var = *var##_r
#define XCHECK(expr)                                    \
    do {                                                \
        auto r_ = (expr);                               \
        if (!r_) return std::unexpected(r_.error());    \
    } while (0)

// ------------------------------------------------------------ range decoder

struct Range {
    uint32_t range = 0xFFFFFFFF, code = 0;

    static XR<Range> init(In& in, uint64_t& n_read) {
        XTRY(reserved, in.byte());
        n_read += 1;
        if (reserved != 0) return std::unexpected(XErr::Corrupt);  // InvalidRangeCode
        XTRY(code, in.be32());
        n_read += 4;
        Range r;
        r.code = code;
        return r;
    }
    [[nodiscard]] bool finished() const { return code == 0; }
    XR<> normalize(In& in, uint64_t& n_read) {
        if (range < 0x01000000) {
            range <<= 8;
            XTRY(b, in.byte());
            code = (code << 8) ^ b;
            n_read += 1;
        }
        return {};
    }
    XR<bool> get_bit(In& in, uint64_t& n_read) {
        range >>= 1;
        const bool bit = code >= range;
        if (bit) code -= range;
        XCHECK(normalize(in, n_read));
        return bit;
    }
    XR<uint32_t> get(In& in, size_t count, uint64_t& n_read) {
        uint32_t result = 0;
        for (size_t i = 0; i < count; i++) {
            XTRY(b, get_bit(in, n_read));
            result = (result << 1) ^ static_cast<uint32_t>(b);
        }
        return result;
    }
    XR<bool> bit(In& in, uint16_t& prob, uint64_t& n_read) {
        const uint32_t bound = (range >> 11) * prob;
        if (code < bound) {
            prob = static_cast<uint16_t>(prob + ((0x800 - prob) >> 5));
            range = bound;
            XCHECK(normalize(in, n_read));
            return false;
        }
        prob = static_cast<uint16_t>(prob - (prob >> 5));
        code -= bound;
        range -= bound;
        XCHECK(normalize(in, n_read));
        return true;
    }
    XR<uint32_t> bit_tree(In& in, unsigned num_bits, uint16_t* probs, uint64_t& n_read) {
        uint32_t tmp = 1;
        for (unsigned i = 0; i < num_bits; i++) {
            XTRY(b, bit(in, probs[tmp], n_read));
            tmp = (tmp << 1) ^ static_cast<uint32_t>(b);
        }
        return tmp - (uint32_t{1} << num_bits);
    }
    XR<uint32_t> reverse_bit_tree(In& in, unsigned num_bits, uint16_t* probs, size_t offset, uint64_t& n_read) {
        uint32_t result = 0;
        size_t tmp = 1;
        for (unsigned i = 0; i < num_bits; i++) {
            XTRY(b, bit(in, probs[offset + tmp], n_read));
            tmp = (tmp << 1) ^ static_cast<size_t>(b);
            result ^= static_cast<uint32_t>(b) << i;
        }
        return result;
    }
};

template <unsigned N>
struct BitTree {
    std::array<uint16_t, size_t{1} << N> probs;
    BitTree() { reset(); }
    void reset() { probs.fill(0x400); }
    XR<uint32_t> parse(In& in, Range& rc, uint64_t& n) { return rc.bit_tree(in, N, probs.data(), n); }
    XR<uint32_t> parse_reverse(In& in, Range& rc, uint64_t& n) { return rc.reverse_bit_tree(in, N, probs.data(), 0, n); }
};

struct LenDecoder {
    uint16_t choice = 0x400, choice2 = 0x400;
    std::array<BitTree<3>, 16> low, mid;
    BitTree<8> high;
    void reset() {
        choice = choice2 = 0x400;
        for (auto& t : low) t.reset();
        for (auto& t : mid) t.reset();
        high.reset();
    }
    XR<size_t> decode(In& in, Range& rc, size_t pos_state, uint64_t& n) {
        XTRY(c1, rc.bit(in, choice, n));
        if (!c1) {
            XTRY(v, low[pos_state].parse(in, rc, n));
            return size_t{v};
        }
        XTRY(c2, rc.bit(in, choice2, n));
        if (!c2) {
            XTRY(v, mid[pos_state].parse(in, rc, n));
            return size_t{v} + 8;
        }
        XTRY(v, high.parse(in, rc, n));
        return size_t{v} + 16;
    }
};

// ------------------------------------------------------------ LZMA2 output

// Everything since the last dictionary reset (Zig's lzma2.AccumBuffer: the
// window is the whole output of the dictionary, not its declared size).
struct Accum {
    std::string buf;
    size_t len = 0;
    void reset(std::string& out) {
        out += buf;
        buf.clear();
        len = 0;
    }
    [[nodiscard]] uint8_t last_or(uint8_t lit) const { return buf.empty() ? lit : static_cast<uint8_t>(buf.back()); }
    XR<uint8_t> last_n(size_t dist) const {
        if (dist > buf.size()) return std::unexpected(XErr::Corrupt);
        return static_cast<uint8_t>(buf[buf.size() - dist]);
    }
    void literal(uint8_t b) {
        buf.push_back(static_cast<char>(b));
        len++;
    }
    XR<> lz(size_t n, size_t dist) {
        const size_t bl = buf.size();
        if (dist > bl) return std::unexpected(XErr::Corrupt);
        buf.resize(bl + n);
        // byte by byte: overlapping copies repeat the pattern
        for (size_t i = 0; i < n; i++) buf[bl + i] = buf[bl - dist + i];
        len += n;
        return {};
    }
};

struct Props {
    unsigned lc = 0, lp = 0, pb = 0;
};

struct Lzma {
    Props props;
    std::vector<uint16_t> literal_probs;
    std::array<BitTree<6>, 4> pos_slot;
    BitTree<4> align;
    std::array<uint16_t, 115> pos_decoders{};
    std::array<uint16_t, 192> is_match{}, is_rep_0long{};
    std::array<uint16_t, 12> is_rep{}, is_rep_g0{}, is_rep_g1{}, is_rep_g2{};
    size_t state = 0;
    std::array<size_t, 4> rep{};
    LenDecoder len_dec, rep_len_dec;

    Lzma() { reset_state(Props{}); }

    void reset_state(Props p) {
        props = p;
        literal_probs.assign((size_t{1} << (p.lc + p.lp)) * 0x300, 0x400);
        for (auto& t : pos_slot) t.reset();
        align.reset();
        pos_decoders.fill(0x400);
        is_match.fill(0x400);
        is_rep.fill(0x400);
        is_rep_g0.fill(0x400);
        is_rep_g1.fill(0x400);
        is_rep_g2.fill(0x400);
        is_rep_0long.fill(0x400);
        state = 0;
        rep.fill(0);
        len_dec.reset();
        rep_len_dec.reset();
    }

    XR<uint8_t> literal(In& in, const Accum& acc, Range& rc, uint64_t& n) {
        const size_t prev = acc.last_or(0);
        size_t result = 1;
        const size_t lit_state = ((acc.len & ((size_t{1} << props.lp) - 1)) << props.lc) + (prev >> (8 - props.lc));
        uint16_t* probs = literal_probs.data() + lit_state * 0x300;
        if (state >= 7) {
            XTRY(mb, acc.last_n(rep[0] + 1));
            size_t match_byte = mb;
            while (result < 0x100) {
                const size_t match_bit = (match_byte >> 7) & 1;
                match_byte <<= 1;
                XTRY(b, rc.bit(in, probs[((1 + match_bit) << 8) + result], n));
                result = (result << 1) ^ static_cast<size_t>(b);
                if (match_bit != static_cast<size_t>(b)) break;
            }
        }
        while (result < 0x100) {
            XTRY(b, rc.bit(in, probs[result], n));
            result = (result << 1) ^ static_cast<size_t>(b);
        }
        return static_cast<uint8_t>(result - 0x100);
    }

    XR<size_t> distance(In& in, Range& rc, size_t length, uint64_t& n) {
        const size_t len_state = length > 3 ? 3 : length;
        XTRY(slot32, pos_slot[len_state].parse(in, rc, n));
        const size_t pslot = slot32;
        if (pslot < 4) return pslot;
        const auto direct = static_cast<unsigned>((pslot >> 1) - 1);
        size_t result = (2 ^ (pslot & 1)) << direct;
        if (pslot < 14) {
            XTRY(v, rc.reverse_bit_tree(in, direct, pos_decoders.data(), result - pslot, n));
            result += v;
        } else {
            XTRY(hi, rc.get(in, direct - 4, n));
            result += size_t{hi} << 4;
            XTRY(lo, align.parse_reverse(in, rc, n));
            result += lo;
        }
        return result;
    }

    // One literal or match; false when the end marker was read.
    XR<bool> process(In& in, Accum& acc, Range& rc, uint64_t& n) {
        const size_t pos_state = acc.len & ((size_t{1} << props.pb) - 1);
        XTRY(m, rc.bit(in, is_match[(state << 4) + pos_state], n));
        if (!m) {
            XTRY(byte, literal(in, acc, rc, n));
            acc.literal(byte);
            state = state < 4 ? 0 : state < 10 ? state - 3 : state - 6;
            return true;
        }
        size_t len = 0;
        XTRY(is_r, rc.bit(in, is_rep[state], n));
        if (is_r) {
            XTRY(g0, rc.bit(in, is_rep_g0[state], n));
            if (!g0) {
                XTRY(long0, rc.bit(in, is_rep_0long[(state << 4) + pos_state], n));
                if (!long0) {
                    state = state < 7 ? 9 : 11;
                    XCHECK(acc.lz(1, rep[0] + 1));
                    return true;
                }
            } else {
                size_t idx = 3;
                XTRY(g1, rc.bit(in, is_rep_g1[state], n));
                if (!g1) {
                    idx = 1;
                } else {
                    XTRY(g2, rc.bit(in, is_rep_g2[state], n));
                    if (!g2) idx = 2;
                }
                const size_t dist = rep[idx];
                for (size_t i = idx; i > 0; i--) rep[i] = rep[i - 1];
                rep[0] = dist;
            }
            XTRY(l, rep_len_dec.decode(in, rc, pos_state, n));
            len = l;
            state = state < 7 ? 8 : 11;
        } else {
            rep[3] = rep[2];
            rep[2] = rep[1];
            rep[1] = rep[0];
            XTRY(l, len_dec.decode(in, rc, pos_state, n));
            len = l;
            state = state < 7 ? 7 : 10;
            XTRY(r0, distance(in, rc, len, n));
            rep[0] = r0;
            if (rep[0] == 0xFFFFFFFF) {
                if (rc.finished()) return false;
                return std::unexpected(XErr::Corrupt);
            }
        }
        len += 2;
        XCHECK(acc.lz(len, rep[0] + 1));
        return true;
    }
};

// ------------------------------------------------------------ LZMA2

// One LZMA chunk; returns the bytes it read after the control byte.
XR<uint64_t> lzma_chunk(In& in, Lzma& ld, Accum& acc, std::string& out, uint8_t status) {
    if ((status & 0x80) == 0) return std::unexpected(XErr::Corrupt);
    const unsigned mode = (status >> 5) & 3;
    const bool reset_dict = mode == 3, reset_state = mode >= 1, reset_props = mode >= 2;
    uint64_t n = 0;
    XTRY(us, in.be16());
    n += 2;
    const uint64_t unpacked = ((uint64_t{status & 0x1Fu} << 16) | us) + 1;
    XTRY(ps, in.be16());
    n += 2;
    const uint64_t packed = uint64_t{ps} + 1;
    if (reset_dict) acc.reset(out);
    if (reset_state) {
        Props np = ld.props;
        if (reset_props) {
            XTRY(pr, in.byte());
            n += 1;
            unsigned p = pr;
            if (p >= 225) return std::unexpected(XErr::Corrupt);
            np.lc = p % 9;
            p /= 9;
            np.lp = p % 5;
            np.pb = p / 5;
            if (np.lc + np.lp > 4) return std::unexpected(XErr::Corrupt);
        }
        ld.reset_state(np);
    }
    const uint64_t expected = acc.len + unpacked;
    const uint64_t start = n;
    XTRY(rc0, Range::init(in, n));
    Range rc = rc0;
    while (acc.len < expected) {
        XTRY(more, ld.process(in, acc, rc, n));
        if (!more) break;
    }
    if (acc.len != expected) return std::unexpected(XErr::Corrupt);  // DecompressedSizeMismatch
    if (n - start != packed) return std::unexpected(XErr::Corrupt);  // CompressedSizeMismatch
    // the range coder must end at code 0, as liblzma's rc_is_finished (the
    // Zig reference's lzma2Decompress): else damage in a chunk's last bytes
    // that decodes to the same bytes (the block check then matches too)
    // would pass
    if (!rc.finished()) return std::unexpected(XErr::Corrupt);
    return n;
}

// An LZMA2 stream (one xz block's data) into out; returns the bytes read.
XR<uint64_t> lzma2(In& in, std::string& out) {
    Lzma ld;
    Accum acc;
    uint64_t n_read = 0;
    while (true) {
        XTRY(status, in.byte());
        n_read += 1;
        if (status == 0) break;
        if (status == 1 || status == 2) {
            XTRY(sz, in.be16());
            const size_t un = size_t{sz} + 1;
            if (status == 1) acc.reset(out);
            XTRY(raw, in.take(un));  // Zig takes byte by byte: the same on success
            for (char c : raw) acc.literal(static_cast<uint8_t>(c));
            n_read += 2 + un;
            continue;
        }
        XTRY(k, lzma_chunk(in, ld, acc, out, status));
        n_read += k;
    }
    acc.reset(out);
    return n_read;
}

// ------------------------------------------------------------ checks

constexpr std::array<uint64_t, 256> make_crc64_table() {
    std::array<uint64_t, 256> t{};
    for (uint64_t i = 0; i < 256; i++) {
        uint64_t c = i;
        for (int k = 0; k < 8; k++) c = (c & 1) ? 0xC96C5795D7870F42ull ^ (c >> 1) : c >> 1;
        t[i] = c;
    }
    return t;
}
constexpr auto kCrc64Table = make_crc64_table();

// CRC-64/XZ (ECMA-182, reflected), the xz CRC64 check.
uint64_t crc64(std::string_view data) {
    uint64_t c = ~uint64_t{0};
    for (unsigned char ch : data) c = kCrc64Table[(c ^ ch) & 0xff] ^ (c >> 8);
    return ~c;
}

// SHA-256 (FIPS 180-4), the xz SHA-256 check.
std::array<uint8_t, 32> sha256(std::string_view data) {
    static constexpr std::array<uint32_t, 64> k = {
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2};
    std::array<uint32_t, 8> h = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                                 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
    auto rotr = [](uint32_t x, unsigned n) { return (x >> n) | (x << (32 - n)); };
    auto block = [&](const uint8_t* p) {
        std::array<uint32_t, 64> w{};
        for (size_t i = 0; i < 16; i++)
            w[i] = (uint32_t{p[4 * i]} << 24) | (uint32_t{p[4 * i + 1]} << 16) | (uint32_t{p[4 * i + 2]} << 8) | p[4 * i + 3];
        for (size_t i = 16; i < 64; i++) {
            const uint32_t s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >> 3);
            const uint32_t s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16] + s0 + w[i - 7] + s1;
        }
        uint32_t a = h[0], b = h[1], c = h[2], d = h[3], e = h[4], f = h[5], g = h[6], hh = h[7];
        for (size_t i = 0; i < 64; i++) {
            const uint32_t t1 = hh + (rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25)) + ((e & f) ^ (~e & g)) + k[i] + w[i];
            const uint32_t t2 = (rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22)) + ((a & b) ^ (a & c) ^ (b & c));
            hh = g;
            g = f;
            f = e;
            e = d + t1;
            d = c;
            c = b;
            b = a;
            a = t1 + t2;
        }
        h[0] += a, h[1] += b, h[2] += c, h[3] += d, h[4] += e, h[5] += f, h[6] += g, h[7] += hh;
    };
    const auto* p = reinterpret_cast<const uint8_t*>(data.data());
    size_t n = data.size();
    for (; n >= 64; n -= 64, p += 64) block(p);
    std::array<uint8_t, 128> tail{};
    for (size_t i = 0; i < n; i++) tail[i] = p[i];
    tail[n] = 0x80;
    const size_t tl = n + 9 <= 64 ? 64 : 128;
    const uint64_t bits = uint64_t{data.size()} * 8;
    for (size_t i = 0; i < 8; i++) tail[tl - 1 - i] = static_cast<uint8_t>(bits >> (8 * i));
    block(tail.data());
    if (tl == 128) block(tail.data() + 64);
    std::array<uint8_t, 32> out{};
    for (size_t i = 0; i < 8; i++)
        for (size_t j = 0; j < 4; j++) out[4 * i + j] = static_cast<uint8_t>(h[i] >> (24 - 8 * j));
    return out;
}

// ------------------------------------------------------------ xz

// One block (its first byte, the header size, is not 0); appends its text to
// out and returns its unpadded size (header + data + check).
XR<uint64_t> read_block(In& in, std::string& out, uint8_t check, size_t check_len) {
    XTRY(first, in.peek_byte());
    const size_t hsize = (size_t{first} + 1) * 4;
    XTRY(hdr, in.take(hsize));
    if (crc32(hdr.substr(0, hsize - 4)) != le32(hdr.data() + hsize - 4)) return std::unexpected(XErr::Corrupt);
    In hr{hdr.substr(0, hsize - 4), 1};
    XTRY(flags, hr.byte());
    if (flags & 0x3c) return std::unexpected(XErr::Corrupt);       // reserved bits
    if (flags & 0x03) return std::unexpected(XErr::Unsupported);   // more than one filter
    std::optional<uint64_t> packed_size, unpacked_size;
    if (flags & 0x40) {
        XTRY(v, hr.leb128());
        packed_size = v;
    }
    if (flags & 0x80) {
        XTRY(v, hr.leb128());
        unpacked_size = v;
    }
    XTRY(filter, hr.leb128());
    if (filter != 0x21) return std::unexpected(XErr::Unsupported);  // LZMA2 only
    XTRY(props_size, hr.leb128());
    if (props_size != 1) return std::unexpected(XErr::Corrupt);
    XCHECK(hr.byte());  // dictionary size: unused (the whole block is the window)
    for (size_t i = hr.pos; i < hr.b.size(); i++)
        if (hr.b[i] != 0) return std::unexpected(XErr::Corrupt);

    const size_t before = out.size();
    XTRY(packed_n, lzma2(in, out));
    const std::string_view data = std::string_view(out).substr(before);
    if (packed_size && *packed_size != packed_n) return std::unexpected(XErr::Corrupt);
    if (unpacked_size && *unpacked_size != data.size()) return std::unexpected(XErr::Corrupt);
    XTRY(pad, in.take(static_cast<size_t>((4 - (hsize + packed_n) % 4) % 4)));
    for (char c : pad)
        if (c != 0) return std::unexpected(XErr::Corrupt);
    XTRY(want, in.take(check_len));
    bool ok = true;
    switch (check) {
    case 0x01: ok = crc32(data) == le32(want.data()); break;
    case 0x04: ok = crc64(data) == le64(want.data()); break;
    case 0x0A: {
        const auto h = sha256(data);
        ok = want == std::string_view(reinterpret_cast<const char*>(h.data()), h.size());
        break;
    }
    default: break;
    }
    if (!ok) return std::unexpected(XErr::Corrupt);  // WrongChecksum
    return hsize + packed_n + check_len;
}

// The index (one record per block: unpadded and uncompressed size), then the
// stream footer.
XR<> finish(In& in, const std::vector<std::array<uint64_t, 2>>& records, std::string_view flags) {
    const size_t istart = in.pos;
    in.pos++;  // the index indicator (0)
    XTRY(count, in.leb128());
    if (count != records.size()) return std::unexpected(XErr::Corrupt);
    for (const auto& r : records) {
        XTRY(unpadded, in.leb128());
        if (unpadded != r[0]) return std::unexpected(XErr::Corrupt);
        XTRY(uncompressed, in.leb128());
        if (uncompressed != r[1]) return std::unexpected(XErr::Corrupt);
    }
    XTRY(pad, in.take((4 - (in.pos - istart) % 4) % 4));
    for (char c : pad)
        if (c != 0) return std::unexpected(XErr::Corrupt);
    const size_t index_size = in.pos - istart;
    const uint32_t computed = crc32(in.b.substr(istart, index_size));
    XTRY(stored, in.le32());
    if (computed != stored) return std::unexpected(XErr::Corrupt);
    // footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
    XTRY(foot, in.take(12));
    if (crc32(foot.substr(4, 6)) != le32(foot.data())) return std::unexpected(XErr::Corrupt);
    if ((uint64_t{le32(foot.data() + 4)} + 1) * 4 != index_size + 4) return std::unexpected(XErr::Corrupt);
    if (foot.substr(8, 2) != flags || foot.substr(10, 2) != "YZ") return std::unexpected(XErr::Corrupt);
    return {};
}

XR<std::string> body(std::string_view data) {
    // stream flags: a zero byte, then the check type in the low 4 bits
    const auto f0 = static_cast<uint8_t>(data[6]), check = static_cast<uint8_t>(data[7]);
    if (f0 != 0 || (check & 0xf0) != 0) return std::unexpected(XErr::Corrupt);
    size_t check_len = 0;
    switch (check) {
    case 0x00: check_len = 0; break;
    case 0x01: check_len = 4; break;
    case 0x04: check_len = 8; break;
    case 0x0A: check_len = 32; break;
    default: return std::unexpected(XErr::Unsupported);
    }
    In in{data, 12};
    std::string out;
    std::vector<std::array<uint64_t, 2>> records;
    while (true) {
        XTRY(first, in.peek_byte());
        if (first == 0) break;  // the index
        const size_t before = out.size();
        XTRY(unpadded, read_block(in, out, check, check_len));
        records.push_back({unpadded, out.size() - before});
    }
    XCHECK(finish(in, records, data.substr(6, 2)));
    return out;
}

#undef XTRY
#undef XCHECK

}  // namespace

std::expected<std::string, std::string_view> xz_decode(std::string_view data) {
    if (data.size() < 6) return std::unexpected("EndOfStream");
    if (data.substr(0, 6) != std::string_view("\xFD" "7zXZ\0", 6)) return std::unexpected("NotXzStream");
    if (data.size() < 12) return std::unexpected("EndOfStream");
    if (crc32(data.substr(6, 2)) != le32(data.data() + 8)) return std::unexpected("WrongChecksum");
    auto r = body(data);
    if (!r) return std::unexpected("ReadFailed");
    return std::move(*r);
}

}  // namespace vitals
