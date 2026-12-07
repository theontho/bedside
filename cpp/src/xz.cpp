// xz / LZMA2 decoder (see xz.hpp). Structure and error behaviour follow Zig
// 0.17's std.compress.{xz,lzma2,lzma}; names are kept close to make the two
// easy to compare.
#include "xz.hpp"

#include <array>
#include <cstdint>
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

// ------------------------------------------------------------ xz

XR<> read_block(In& in, std::string& out, bool& end) {
    XTRY(first, in.peek_byte());
    if (first == 0) {
        end = true;
        return {};
    }
    const size_t declared = size_t{first} * 4;
    if (in.left() < declared) return std::unexpected(XErr::EndOfStream);
    const size_t hstart = in.pos;
    in.pos++;
    XTRY(flags, in.byte());
    const unsigned filters = (flags & 3) + 1;
    if (filters > 1) return std::unexpected(XErr::Unsupported);
    std::optional<uint64_t> packed_size, unpacked_size;
    if (flags & 0x40) {
        XTRY(v, in.leb128());
        packed_size = v;
    }
    if (flags & 0x80) {
        XTRY(v, in.leb128());
        unpacked_size = v;
    }
    XTRY(filter, in.leb128());
    if (filter != 0x21) return std::unexpected(XErr::Unsupported);
    XTRY(props_size, in.leb128());
    if (props_size != 1) return std::unexpected(XErr::Corrupt);
    XCHECK(in.byte());  // dictionary size: unused (the whole block is the window)
    const size_t actual = in.pos - hstart;
    if (actual > declared) return std::unexpected(XErr::Corrupt);
    for (size_t i = actual; i < declared; i++) {
        XTRY(z, in.byte());
        if (z != 0) return std::unexpected(XErr::Corrupt);
    }
    const uint32_t computed = crc32(in.b.substr(hstart, declared));
    XTRY(stored, in.le32());
    if (computed != stored) return std::unexpected(XErr::Corrupt);  // WrongChecksum
    const size_t before = out.size();
    XTRY(packed_read, lzma2(in, out));
    const size_t unpacked = out.size() - before;
    if (packed_size && *packed_size != packed_read) return std::unexpected(XErr::Corrupt);
    if (unpacked_size && *unpacked_size != unpacked) return std::unexpected(XErr::Corrupt);
    const uint64_t counter = declared + packed_read;
    XTRY(pad, in.take(static_cast<size_t>((4 - counter % 4) % 4)));
    for (char c : pad)
        if (c != 0) return std::unexpected(XErr::Corrupt);
    return {};
}

XR<uint64_t> count_leb128(In& in, uint64_t& counter) {
    if (in.left() < 8) return std::unexpected(XErr::EndOfStream);  // Zig fills 8 bytes first
    const size_t start = in.pos;
    XTRY(v, in.leb128());
    counter += in.pos - start;
    return v;
}

XR<> finish(In& in, uint64_t block_count) {
    const size_t istart = in.pos;
    in.pos++;  // the index indicator (0)
    uint64_t counter = 1;
    XTRY(records, count_leb128(in, counter));
    if (records != block_count) return std::unexpected(XErr::Corrupt);
    for (uint64_t i = 0; i < records; i++) {
        XCHECK(count_leb128(in, counter));
        XCHECK(count_leb128(in, counter));
    }
    XTRY(pad, in.take(static_cast<size_t>((4 - counter % 4) % 4)));
    for (char c : pad)
        if (c != 0) return std::unexpected(XErr::Corrupt);
    const uint32_t computed = crc32(in.b.substr(istart, in.pos - istart));
    XTRY(stored, in.le32());
    if (computed != stored) return std::unexpected(XErr::Corrupt);
    const uint64_t index_size = counter + pad.size() + 4;
    XTRY(fcrc, in.le32());
    if (in.left() < 6) return std::unexpected(XErr::EndOfStream);
    if (fcrc != crc32(in.b.substr(in.pos, 6))) return std::unexpected(XErr::Corrupt);
    XTRY(backward, in.le32());
    if ((uint64_t{backward} + 1) * 4 != index_size) return std::unexpected(XErr::Corrupt);
    in.pos += 2;  // stream flags
    XTRY(magic, in.take(2));
    if (magic != "YZ") return std::unexpected(XErr::Corrupt);
    return {};
}

#undef XTRY
#undef XCHECK

}  // namespace

std::expected<std::string, std::string_view> xz_decode(std::string_view data) {
    In in{data};
    auto magic = in.take(6);
    if (!magic) return std::unexpected("EndOfStream");
    if (*magic != std::string_view("\xFD" "7zXZ\0", 6)) return std::unexpected("NotXzStream");
    if (in.left() < 2) return std::unexpected("EndOfStream");
    const uint32_t computed = crc32(data.substr(in.pos, 2));
    const auto check = static_cast<uint8_t>(data[in.pos + 1] & 0x0F);
    in.pos += 2;
    auto stored = in.le32();
    if (!stored) return std::unexpected("EndOfStream");
    if (computed != *stored) return std::unexpected("WrongChecksum");
    std::string out;
    uint64_t blocks = 0;
    while (true) {
        const size_t mark = out.size();
        bool end = false;
        if (!read_block(in, out, end)) return std::unexpected("ReadFailed");
        if (end) {
            if (!finish(in, blocks)) return std::unexpected("ReadFailed");
            return out;
        }
        size_t check_len = 0;
        switch (check) {
        case 0x00: check_len = 0; break;
        case 0x01: check_len = 4; break;
        case 0x04: check_len = 8; break;
        case 0x0A: check_len = 32; break;
        default: return std::unexpected("ReadFailed");  // Unsupported
        }
        // the input ends inside the check: Zig's reader sees the end of the
        // stream there and drops this block's text
        if (in.left() < check_len) {
            out.resize(mark);
            return out;
        }
        in.pos += check_len;
        blocks++;
    }
}

}  // namespace vitals
