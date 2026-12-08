// Column codec (docs/FORMAT.md, "Column encoding"): presence runs, then one
// of empty / const / frame-of-reference / delta / delta-of-delta, with the
// residuals packed as Simple-8b words. Byte-identical to codec.zig.
#include "codec.hpp"

#include <algorithm>
#include <array>
#include <bit>

namespace vitals {

namespace {

constexpr std::array<uint8_t, 16> kSelCount = {240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1};
constexpr std::array<uint8_t, 16> kSelBits = {0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60};

unsigned bits_needed(uint64_t v) { return v == 0 ? 0 : 64 - static_cast<unsigned>(std::countl_zero(v)); }

// Encodes vals in `mode` into out; false when a residual needs more than 60 bits.
bool encode_mode(Scratch& s, std::string& out, ColMode mode, std::span<const int64_t> vals) {
    const size_t k = vals.size();
    auto& u = s.u;
    u.clear();
    switch (mode) {
    case ColMode::Frame: {
        int64_t lo = vals[0];
        for (int64_t v : vals) lo = v < lo ? v : lo;
        put_svarint(out, lo);
        for (int64_t v : vals) u.push_back(static_cast<uint64_t>(wrap_sub(v, lo)));
        break;
    }
    case ColMode::Delta:
        put_svarint(out, vals[0]);
        for (size_t i = 1; i < k; i++) u.push_back(zigzag(wrap_sub(vals[i], vals[i - 1])));
        break;
    case ColMode::Dod:
        put_svarint(out, vals[0]);
        if (k >= 2) {
            int64_t pd = wrap_sub(vals[1], vals[0]);
            put_svarint(out, pd);
            for (size_t i = 2; i < k; i++) {
                int64_t d = wrap_sub(vals[i], vals[i - 1]);
                u.push_back(zigzag(wrap_sub(d, pd)));
                pd = d;
            }
        }
        break;
    default:
        return false;
    }
    for (uint64_t x : u)
        if (x > kMaxSimple8b) return false;
    std::string& words = s.tmp[3];
    words.clear();
    size_t nw = simple8b_encode(words, u);
    put_varint(out, nw);
    out.append(words);
    return true;
}

Result<> read_words(Reader& r, std::span<uint64_t> out) {
    auto nw = r.varint();
    if (!nw || *nw > r.rest() / 8) return fail("Corrupt");
    return simple8b_decode(r, static_cast<size_t>(*nw), out);
}

}  // namespace

size_t simple8b_encode(std::string& out, std::span<const uint64_t> vals) {
    size_t i = 0, words = 0;
    const size_t nvals = vals.size();
    while (i < nvals) {
        const size_t remaining = nvals - i;
        unsigned sel = 0;
        for (; sel < 16; sel++) {
            // zero-run selectors only for full runs, so the decoder knows n
            if (sel < 2 && remaining < kSelCount[sel]) continue;
            const size_t n = std::min<size_t>(kSelCount[sel], remaining);
            const unsigned bits = kSelBits[sel];
            bool ok = true;
            for (size_t k = 0; k < n; k++)
                if (bits_needed(vals[i + k]) > bits) {
                    ok = false;
                    break;
                }
            if (ok) break;
        }
        if (sel >= 16) sel = 15;  // unreachable: callers keep values <= kMaxSimple8b
        const size_t n = std::min<size_t>(kSelCount[sel], remaining);
        uint64_t word = uint64_t{sel} << 60;
        if (sel >= 2) {
            const unsigned bits = kSelBits[sel];
            const uint64_t mask = bits == 64 ? ~uint64_t{0} : (uint64_t{1} << bits) - 1;
            for (size_t k = 0; k < n; k++) word |= (vals[i + k] & mask) << (bits * k);
        }
        put_u64(out, word);
        words++;
        i += n;
    }
    return words;
}

Result<> simple8b_decode(Reader& r, size_t nwords, std::span<uint64_t> out) {
    size_t i = 0;
    const size_t nout = out.size();
    for (size_t w = 0; w < nwords; w++) {
        auto word = r.u64();
        if (!word) return fail("Corrupt");
        const unsigned sel = static_cast<unsigned>(*word >> 60);
        const size_t n = kSelCount[sel];
        const unsigned bits = kSelBits[sel];
        const size_t take = std::min(n, nout - i);
        if (take == 0) return fail("Corrupt");
        if (sel < 2) {
            if (n > nout - i) return fail("Corrupt");
            std::fill_n(out.begin() + static_cast<ptrdiff_t>(i), n, 0);
        } else {
            const uint64_t mask = (uint64_t{1} << bits) - 1;
            for (size_t k = 0; k < take; k++) out[i + k] = (*word >> (bits * k)) & mask;
        }
        i += take;
    }
    if (i != nout) return fail("Corrupt");
    return {};
}

Result<> encode_column(Scratch& s, std::string& out, std::span<const int64_t> slots) {
    // presence runs; present values gathered into s.vals
    auto& vals = s.vals;
    vals.clear();
    std::string& runs = s.tmp[0];
    runs.clear();
    size_t nruns = 0, run = 0;
    bool present = true;
    for (int64_t v : slots) {
        const bool p = v != kMissing;
        if (p != present) {
            put_varint(runs, run);
            nruns++;
            run = 0;
            present = p;
        }
        run++;
        if (p) vals.push_back(v);
    }
    put_varint(runs, run);
    nruns++;
    put_varint(out, nruns);
    out.append(runs);
    if (vals.empty()) {
        put_u8(out, static_cast<uint8_t>(ColMode::Empty));
        return {};
    }
    bool same = true;
    for (int64_t v : vals)
        if (v != vals[0]) {
            same = false;
            break;
        }
    if (same) {
        put_u8(out, static_cast<uint8_t>(ColMode::Const));
        put_svarint(out, vals[0]);
        return {};
    }
    std::optional<ColMode> best;
    size_t best_len = SIZE_MAX;
    for (ColMode m : {ColMode::Frame, ColMode::Delta, ColMode::Dod}) {
        s.tmp[1].clear();
        if (!encode_mode(s, s.tmp[1], m, vals)) continue;
        if (s.tmp[1].size() < best_len) {
            best_len = s.tmp[1].size();
            best = m;
            std::swap(s.tmp[1], s.tmp[2]);
        }
    }
    if (!best) return fail("ValueTooLarge");
    put_u8(out, static_cast<uint8_t>(*best));
    out.append(s.tmp[2]);
    return {};
}

Result<> decode_column(Reader& r, std::span<int64_t> out, Scratch& s) {
    const size_t n = out.size();
    auto nruns = r.varint();
    if (!nruns || *nruns == 0 || *nruns > uint64_t{n} + 1) return fail("Corrupt");
    size_t pos = 0, npresent = 0;
    bool present = true;
    for (uint64_t k = 0; k < *nruns; k++) {
        auto run = r.varint();
        if (!run || *run > n - pos) return fail("Corrupt");
        std::fill_n(out.begin() + static_cast<ptrdiff_t>(pos), *run, present ? 0 : kMissing);
        if (present) npresent += static_cast<size_t>(*run);
        pos += static_cast<size_t>(*run);
        present = !present;
    }
    if (pos != n) return fail("Corrupt");
    auto mode = r.u8();
    if (!mode || *mode > static_cast<uint8_t>(ColMode::Dod)) return fail("Corrupt");
    if (*mode == static_cast<uint8_t>(ColMode::Empty)) return npresent == 0 ? Result<>{} : fail("Corrupt");
    if (npresent == 0) return fail("Corrupt");
    if (s.u.size() < npresent) s.u.resize(npresent);
    std::span<uint64_t> v(s.u.data(), npresent);
    switch (static_cast<ColMode>(*mode)) {
    case ColMode::Const: {
        auto c = r.svarint();
        if (!c) return fail("Corrupt");
        std::fill(v.begin(), v.end(), static_cast<uint64_t>(*c));
        break;
    }
    case ColMode::Frame: {
        auto lo = r.svarint();
        if (!lo) return fail("Corrupt");
        if (auto e = read_words(r, v); !e) return e;
        for (auto& x : v) x = static_cast<uint64_t>(wrap_add(*lo, static_cast<int64_t>(x)));
        break;
    }
    case ColMode::Delta: {
        auto first = r.svarint();
        if (!first) return fail("Corrupt");
        if (auto e = read_words(r, v.subspan(1)); !e) return e;
        int64_t prev = *first;
        v[0] = static_cast<uint64_t>(prev);
        for (size_t i = 1; i < npresent; i++) {
            prev = wrap_add(prev, unzigzag(v[i]));
            v[i] = static_cast<uint64_t>(prev);
        }
        break;
    }
    case ColMode::Dod: {
        auto first = r.svarint();
        if (!first) return fail("Corrupt");
        int64_t prev = *first;
        v[0] = static_cast<uint64_t>(prev);
        if (npresent >= 2) {
            auto d0 = r.svarint();
            if (!d0) return fail("Corrupt");
            int64_t d = *d0;
            prev = wrap_add(prev, d);
            v[1] = static_cast<uint64_t>(prev);
            if (auto e = read_words(r, v.subspan(2)); !e) return e;
            for (size_t i = 2; i < npresent; i++) {
                d = wrap_add(d, unzigzag(v[i]));
                prev = wrap_add(prev, d);
                v[i] = static_cast<uint64_t>(prev);
            }
        } else if (auto e = read_words(r, v.subspan(1)); !e) {
            return e;
        }
        break;
    }
    default:
        return fail("Corrupt");
    }
    size_t j = 0;
    for (auto& x : out)
        if (x != kMissing) x = static_cast<int64_t>(v[j++]);
    return {};
}

}  // namespace vitals
