// .xz / LZMA2 decoder (see VTXz.h). The LZMA2 data follows Zig 0.17's
// std.compress.lzma2 step by step (the dictionary size property is ignored:
// the whole block is the window). The container follows the Zig reference's
// own xzText (testlangs/zig/src/import.zig), which verifies everything: each block
// header's CRC32, reserved bits and declared sizes; each block's check
// (CRC32, CRC64 or SHA-256); the index (record count, unpadded and
// uncompressed sizes, padding, CRC32); the footer (CRC32, backward size,
// stream flags, "YZ"). Any failure or cut after the stream header is
// ReadFailed; bytes after the stream footer are ignored.
#import "VTXz.h"

#include <stdlib.h>
#include <string.h>

typedef struct {
    const uint8_t *p;
    size_t n, pos;
} xin_t;

static int take(xin_t *r, uint8_t *b) {
    if (r->pos >= r->n) return -1;
    *b = r->p[r->pos++];
    return 0;
}

static int take_be16(xin_t *r, uint32_t *v) {
    if (r->n - r->pos < 2) return -1;
    *v = (uint32_t)r->p[r->pos] << 8 | r->p[r->pos + 1];
    r->pos += 2;
    return 0;
}

static uint32_t le32(const uint8_t *p) { return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24; }

// Reader.takeLeb128(u64)
static int take_leb(xin_t *r, uint64_t *out) {
    uint64_t v = 0;
    for (int it = 0; it < 10; it++) {
        uint8_t b;
        if (take(r, &b)) return -1;
        v |= (uint64_t)(b & 0x7F) << (7 * it);
        if (it == 9) {
            bool fits = ((b & 0x7F) >> 1) == 0;
            while (b & 0x80) {
                if (take(r, &b)) return -1;
                if ((b & 0x7F) != 0) fits = false;
            }
            if (!fits) return -1;
            *out = v;
            return 0;
        }
        if (!(b & 0x80)) {
            *out = v;
            return 0;
        }
    }
    return -1;
}

// ------------------------------------------------------------ range coder

typedef struct {
    uint32_t range, code;
} rc_t;

static int rc_init(rc_t *rc, xin_t *r) {
    uint8_t b;
    if (take(r, &b) || b != 0) return -1;
    if (r->n - r->pos < 4) return -1;
    rc->code = (uint32_t)r->p[r->pos] << 24 | (uint32_t)r->p[r->pos + 1] << 16 | (uint32_t)r->p[r->pos + 2] << 8 |
               r->p[r->pos + 3];
    r->pos += 4;
    rc->range = 0xFFFFFFFFu;
    return 0;
}

static int rc_norm(rc_t *rc, xin_t *r) {
    if (rc->range < 0x01000000u) {
        uint8_t b;
        if (take(r, &b)) return -1;
        rc->range <<= 8;
        rc->code = (rc->code << 8) ^ b;
    }
    return 0;
}

// 0/1 = bit, -1 = input ended
static int rc_bit(rc_t *rc, xin_t *r, uint16_t *prob) {
    uint32_t bound = (rc->range >> 11) * *prob;
    int bit;
    if (rc->code < bound) {
        *prob = (uint16_t)(*prob + ((0x800 - *prob) >> 5));
        rc->range = bound;
        bit = 0;
    } else {
        *prob = (uint16_t)(*prob - (*prob >> 5));
        rc->code -= bound;
        rc->range -= bound;
        bit = 1;
    }
    return rc_norm(rc, r) ? -1 : bit;
}

static int rc_direct(rc_t *rc, xin_t *r, unsigned count, uint32_t *out) {
    uint32_t v = 0;
    for (unsigned i = 0; i < count; i++) {
        rc->range >>= 1;
        uint32_t bit = rc->code >= rc->range;
        if (bit) rc->code -= rc->range;
        if (rc_norm(rc, r)) return -1;
        v = (v << 1) ^ bit;
    }
    *out = v;
    return 0;
}

static int rc_tree(rc_t *rc, xin_t *r, unsigned bits, uint16_t *probs, uint32_t *out) {
    uint32_t t = 1;
    for (unsigned i = 0; i < bits; i++) {
        int b = rc_bit(rc, r, &probs[t]);
        if (b < 0) return -1;
        t = (t << 1) ^ (uint32_t)b;
    }
    *out = t - (1u << bits);
    return 0;
}

static int rc_rtree(rc_t *rc, xin_t *r, unsigned bits, uint16_t *probs, size_t off, uint32_t *out) {
    uint32_t v = 0;
    size_t t = 1;
    for (unsigned i = 0; i < bits; i++) {
        int b = rc_bit(rc, r, &probs[off + t]);
        if (b < 0) return -1;
        t = (t << 1) ^ (size_t)b;
        v ^= (uint32_t)b << i;
    }
    *out = v;
    return 0;
}

// ------------------------------------------------------------ LZMA

typedef struct {
    uint16_t choice, choice2, low[16][8], mid[16][8], high[256];
} lend_t;

typedef struct {
    unsigned lc, lp, pb;
    uint16_t lit[0x300 << 4]; // lc + lp <= 4
    uint16_t pos_slot[4][64], align_[16], pos_dec[115];
    uint16_t is_match[192], is_rep[12], g0[12], g1[12], g2[12], rep0long[192];
    size_t state;
    uint64_t rep[4];
    lend_t len, rlen;
    // the window: output since the last dictionary reset
    buf_t *out;
    size_t dict;
} lzma_t;

static void fill16(uint16_t *p, size_t n) {
    for (size_t i = 0; i < n; i++) p[i] = 0x400;
}

static void lz_reset(lzma_t *d, unsigned lc, unsigned lp, unsigned pb) {
    d->lc = lc;
    d->lp = lp;
    d->pb = pb;
    fill16(d->lit, (size_t)0x300 << (lc + lp));
    fill16(&d->pos_slot[0][0], 4 * 64);
    fill16(d->align_, 16);
    fill16(d->pos_dec, 115);
    fill16(d->is_match, 192);
    fill16(d->is_rep, 12);
    fill16(d->g0, 12);
    fill16(d->g1, 12);
    fill16(d->g2, 12);
    fill16(d->rep0long, 192);
    d->state = 0;
    memset(d->rep, 0, sizeof d->rep);
    lend_t *ls[2] = {&d->len, &d->rlen};
    for (int i = 0; i < 2; i++) fill16((uint16_t *)ls[i], sizeof(lend_t) / 2);
}

static size_t win_len(const lzma_t *d) { return d->out->len - d->dict; }

static int lz_append(lzma_t *d, size_t len, uint64_t dist) {
    size_t have = win_len(d);
    if (dist > have) return -1;
    buf_reserve(d->out, len);
    uint8_t *p = d->out->p;
    size_t at = d->out->len;
    for (size_t i = 0; i < len; i++) p[at + i] = p[at + i - (size_t)dist]; // repeats patterns on purpose
    d->out->len += len;
    return 0;
}

static int len_decode(lend_t *l, rc_t *rc, xin_t *r, size_t ps, size_t *out) {
    uint32_t v;
    int b = rc_bit(rc, r, &l->choice);
    if (b < 0) return -1;
    if (!b) {
        if (rc_tree(rc, r, 3, l->low[ps], &v)) return -1;
        *out = v;
        return 0;
    }
    b = rc_bit(rc, r, &l->choice2);
    if (b < 0) return -1;
    if (!b) {
        if (rc_tree(rc, r, 3, l->mid[ps], &v)) return -1;
        *out = (size_t)v + 8;
        return 0;
    }
    if (rc_tree(rc, r, 8, l->high, &v)) return -1;
    *out = (size_t)v + 16;
    return 0;
}

static int lz_literal(lzma_t *d, rc_t *rc, xin_t *r, uint8_t *out) {
    size_t wl = win_len(d);
    size_t prev = wl ? d->out->p[d->out->len - 1] : 0;
    size_t ls = ((wl & (((size_t)1 << d->lp) - 1)) << d->lc) + (prev >> (8 - d->lc));
    uint16_t *probs = d->lit + ls * 0x300;
    size_t res = 1;
    if (d->state >= 7) {
        uint64_t dist = d->rep[0] + 1;
        if (dist > wl) return -1;
        size_t mb = d->out->p[d->out->len - (size_t)dist];
        while (res < 0x100) {
            size_t mbit = (mb >> 7) & 1;
            mb <<= 1;
            int b = rc_bit(rc, r, &probs[((1 + mbit) << 8) + res]);
            if (b < 0) return -1;
            res = (res << 1) ^ (size_t)b;
            if (mbit != (size_t)b) break;
        }
    }
    while (res < 0x100) {
        int b = rc_bit(rc, r, &probs[res]);
        if (b < 0) return -1;
        res = (res << 1) ^ (size_t)b;
    }
    *out = (uint8_t)(res - 0x100);
    return 0;
}

static int lz_distance(lzma_t *d, rc_t *rc, xin_t *r, size_t len, uint64_t *out) {
    size_t lst = len > 3 ? 3 : len;
    uint32_t slot;
    if (rc_tree(rc, r, 6, d->pos_slot[lst], &slot)) return -1;
    if (slot < 4) {
        *out = slot;
        return 0;
    }
    unsigned ndb = (slot >> 1) - 1;
    uint64_t res = (uint64_t)(2 ^ (slot & 1)) << ndb;
    uint32_t v;
    if (slot < 14) {
        if (rc_rtree(rc, r, ndb, d->pos_dec, (size_t)(res - slot), &v)) return -1;
        res += v;
    } else {
        if (rc_direct(rc, r, ndb - 4, &v)) return -1;
        res += (uint64_t)v << 4;
        if (rc_rtree(rc, r, 4, d->align_, 0, &v)) return -1;
        res += v;
    }
    *out = res;
    return 0;
}

// 0 = more, 1 = end marker, -1 = corrupt or input ended
static int lz_step(lzma_t *d, rc_t *rc, xin_t *r) {
    size_t ps = win_len(d) & (((size_t)1 << d->pb) - 1);
    int b = rc_bit(rc, r, &d->is_match[(d->state << 4) + ps]);
    if (b < 0) return -1;
    if (!b) {
        uint8_t lit;
        if (lz_literal(d, rc, r, &lit)) return -1;
        buf_byte(d->out, lit);
        d->state = d->state < 4 ? 0 : d->state < 10 ? d->state - 3 : d->state - 6;
        return 0;
    }
    size_t len;
    if ((b = rc_bit(rc, r, &d->is_rep[d->state])) < 0) return -1;
    if (b) {
        if ((b = rc_bit(rc, r, &d->g0[d->state])) < 0) return -1;
        if (!b) {
            if ((b = rc_bit(rc, r, &d->rep0long[(d->state << 4) + ps])) < 0) return -1;
            if (!b) {
                d->state = d->state < 7 ? 9 : 11;
                return lz_append(d, 1, d->rep[0] + 1);
            }
        } else {
            size_t idx;
            if ((b = rc_bit(rc, r, &d->g1[d->state])) < 0) return -1;
            if (!b) {
                idx = 1;
            } else {
                if ((b = rc_bit(rc, r, &d->g2[d->state])) < 0) return -1;
                idx = b ? 3 : 2;
            }
            uint64_t dist = d->rep[idx];
            for (size_t i = idx; i > 0; i--) d->rep[i] = d->rep[i - 1];
            d->rep[0] = dist;
        }
        if (len_decode(&d->rlen, rc, r, ps, &len)) return -1;
        d->state = d->state < 7 ? 8 : 11;
    } else {
        d->rep[3] = d->rep[2];
        d->rep[2] = d->rep[1];
        d->rep[1] = d->rep[0];
        if (len_decode(&d->len, rc, r, ps, &len)) return -1;
        d->state = d->state < 7 ? 7 : 10;
        uint64_t r0;
        if (lz_distance(d, rc, r, len, &r0)) return -1;
        d->rep[0] = r0;
        if (r0 == 0xFFFFFFFFu) return rc->code == 0 ? 1 : -1;
    }
    return lz_append(d, len + 2, d->rep[0] + 1);
}

// ------------------------------------------------------------ LZMA2

static int lzma2_chunk(lzma_t *d, xin_t *r, uint8_t status) {
    if (!(status & 0x80)) return -1;
    unsigned reset = (status >> 5) & 3; // 0 none, 1 state, 2 state+props, 3 dict+state+props
    uint32_t lo, pk;
    if (take_be16(r, &lo)) return -1;
    uint64_t unpacked = (((uint64_t)(status & 0x1F) << 16) | lo) + 1;
    if (take_be16(r, &pk)) return -1;
    size_t packed = (size_t)pk + 1;
    if (reset == 3) d->dict = d->out->len;
    if (reset >= 1) {
        unsigned lc = d->lc, lp = d->lp, pb = d->pb;
        if (reset >= 2) {
            uint8_t p;
            if (take(r, &p)) return -1;
            if (p >= 225) return -1;
            lc = p % 9;
            p /= 9;
            lp = p % 5;
            pb = p / 5;
            if (lc + lp > 4) return -1;
        }
        lz_reset(d, lc, lp, pb);
    }
    uint64_t expect = win_len(d) + unpacked;
    size_t start = r->pos;
    rc_t rc;
    if (rc_init(&rc, r)) return -1;
    for (;;) {
        if (win_len(d) >= expect) break;
        int s = lz_step(d, &rc, r);
        if (s < 0) return -1;
        if (s == 1) break;
    }
    if (win_len(d) != expect) return -1;
    if (r->pos - start != packed) return -1;
    // the range coder must end at code 0 (liblzma's rc_is_finished, Zig since
    // zig-fixes3): damage in the chunk's last bytes that decodes to the same
    // bytes is still corrupt
    if (rc.code != 0) return -1;
    return 0;
}

// One block's LZMA2 data; the number of input bytes it took, or -1.
static long long lzma2_block(lzma_t *d, xin_t *r) {
    size_t start = r->pos;
    d->dict = d->out->len;
    lz_reset(d, 0, 0, 0);
    for (;;) {
        uint8_t st;
        if (take(r, &st)) return -1;
        if (st == 0) break;
        if (st == 1 || st == 2) {
            uint32_t n;
            if (take_be16(r, &n)) return -1;
            if (st == 1) d->dict = d->out->len;
            if (r->n - r->pos < (size_t)n + 1) return -1;
            buf_bytes(d->out, r->p + r->pos, (size_t)n + 1);
            r->pos += (size_t)n + 1;
        } else if (lzma2_chunk(d, r, st)) {
            return -1;
        }
    }
    return (long long)(r->pos - start);
}

// ------------------------------------------------------------ checks

// CRC-64/XZ (ECMA-182, reflected), the xz CRC64 check.
static uint64_t crc64(const uint8_t *p, size_t n) {
    static uint64_t table[256];
    static bool ready = false;
    if (!ready) {
        for (uint64_t i = 0; i < 256; i++) {
            uint64_t c = i;
            for (int k = 0; k < 8; k++) c = (c & 1) ? 0xC96C5795D7870F42ull ^ (c >> 1) : c >> 1;
            table[i] = c;
        }
        ready = true;
    }
    uint64_t c = ~(uint64_t)0;
    for (size_t i = 0; i < n; i++) c = table[(c ^ p[i]) & 0xff] ^ (c >> 8);
    return ~c;
}

static uint32_t rotr32(uint32_t x, unsigned n) { return (x >> n) | (x << (32 - n)); }

static void sha256_block(uint32_t h[8], const uint8_t *p) {
    static const uint32_t k[64] = {
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2};
    uint32_t w[64];
    for (int i = 0; i < 16; i++)
        w[i] = (uint32_t)p[4 * i] << 24 | (uint32_t)p[4 * i + 1] << 16 | (uint32_t)p[4 * i + 2] << 8 | p[4 * i + 3];
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = h[0], b = h[1], c = h[2], dd = h[3], e = h[4], f = h[5], g = h[6], hh = h[7];
    for (int i = 0; i < 64; i++) {
        uint32_t t1 = hh + (rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25)) + ((e & f) ^ (~e & g)) + k[i] + w[i];
        uint32_t t2 = (rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22)) + ((a & b) ^ (a & c) ^ (b & c));
        hh = g;
        g = f;
        f = e;
        e = dd + t1;
        dd = c;
        c = b;
        b = a;
        a = t1 + t2;
    }
    h[0] += a, h[1] += b, h[2] += c, h[3] += dd, h[4] += e, h[5] += f, h[6] += g, h[7] += hh;
}

// SHA-256 (FIPS 180-4), the xz SHA-256 check.
void vt_sha256(const uint8_t *p, size_t n, uint8_t out[32]) {
    uint32_t h[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
    const uint64_t bits = (uint64_t)n * 8;
    for (; n >= 64; n -= 64, p += 64) sha256_block(h, p);
    uint8_t tail[128] = {0};
    if (n) memcpy(tail, p, n);
    tail[n] = 0x80;
    size_t tl = n + 9 <= 64 ? 64 : 128;
    for (int i = 0; i < 8; i++) tail[tl - 1 - i] = (uint8_t)(bits >> (8 * i));
    sha256_block(h, tail);
    if (tl == 128) sha256_block(h, tail + 64);
    for (int i = 0; i < 8; i++)
        for (int j = 0; j < 4; j++) out[4 * i + j] = (uint8_t)(h[i] >> (24 - 8 * j));
}

// ------------------------------------------------------------ container
//
// Walked as the Zig reference's xzText/xzBody (testlangs/zig/src/import.zig) do.

typedef struct {
    uint64_t unpadded, size;  // header + data + check; uncompressed
} rec_t;

// One block (its first byte, the header size, is not 0): its text appended,
// its index record in *rec; -1 on any error.
static int read_block(lzma_t *d, xin_t *r, unsigned check, size_t csize, rec_t *rec) {
    size_t hs = ((size_t)r->p[r->pos] + 1) * 4;
    if (r->n - r->pos < hs) return -1;
    const uint8_t *hdr = r->p + r->pos;
    if (vt_crc32(hdr, hs - 4) != le32(hdr + hs - 4)) return -1;
    xin_t hr = {hdr, hs - 4, 1};
    r->pos += hs;
    uint8_t flags;
    if (take(&hr, &flags)) return -1;
    if (flags & 0x3C) return -1; // reserved bits
    if (flags & 0x03) return -1; // more than one filter
    uint64_t packed = 0, unpacked = 0, v;
    bool has_packed = flags & 0x40, has_unpacked = flags & 0x80;
    if (has_packed && take_leb(&hr, &packed)) return -1;
    if (has_unpacked && take_leb(&hr, &unpacked)) return -1;
    if (take_leb(&hr, &v) || v != 0x21) return -1; // LZMA2 only
    if (take_leb(&hr, &v) || v != 1) return -1;
    uint8_t prop;
    if (take(&hr, &prop)) return -1; // dictionary size: the whole block is the window
    for (size_t i = hr.pos; i < hr.n; i++)
        if (hdr[i]) return -1;

    size_t before = d->out->len;
    long long got = lzma2_block(d, r);
    if (got < 0) return -1;
    size_t size = d->out->len - before;
    if (has_packed && packed != (uint64_t)got) return -1;
    if (has_unpacked && unpacked != size) return -1;
    size_t pad = (4 - ((hs + (size_t)got) % 4)) % 4;
    if (r->n - r->pos < pad) return -1;
    for (size_t i = 0; i < pad; i++)
        if (r->p[r->pos + i]) return -1;
    r->pos += pad;
    if (r->n - r->pos < csize) return -1;
    const uint8_t *want = r->p + r->pos, *data = d->out->p + before;
    bool ok = true;
    if (check == 0x01) ok = vt_crc32(data, size) == le32(want);
    else if (check == 0x04) ok = crc64(data, size) == ((uint64_t)le32(want) | (uint64_t)le32(want + 4) << 32);
    else if (check == 0x0A) {
        uint8_t h[32];
        vt_sha256(data, size, h);
        ok = memcmp(h, want, 32) == 0;
    }
    if (!ok) return -1;
    r->pos += csize;
    rec->unpadded = hs + (uint64_t)got + csize;
    rec->size = size;
    return 0;
}

// The index (one record per block, padding, CRC32), then the footer (CRC32
// of backward size and flags, backward size, the header's flags, "YZ").
static int finish(xin_t *r, const rec_t *recs, size_t nrec, const uint8_t flags[2]) {
    size_t istart = r->pos++;
    uint64_t v;
    if (take_leb(r, &v) || v != nrec) return -1;
    for (size_t i = 0; i < nrec; i++) {
        if (take_leb(r, &v) || v != recs[i].unpadded) return -1;
        if (take_leb(r, &v) || v != recs[i].size) return -1;
    }
    size_t pad = (4 - (r->pos - istart) % 4) % 4;
    if (r->n - r->pos < pad) return -1;
    for (size_t i = 0; i < pad; i++)
        if (r->p[r->pos + i]) return -1;
    r->pos += pad;
    size_t isize = r->pos - istart;
    if (r->n - r->pos < 4 || vt_crc32(r->p + istart, isize) != le32(r->p + r->pos)) return -1;
    r->pos += 4;
    if (r->n - r->pos < 12) return -1;
    const uint8_t *foot = r->p + r->pos;
    if (vt_crc32(foot + 4, 6) != le32(foot)) return -1;
    if (((uint64_t)le32(foot + 4) + 1) * 4 != (uint64_t)isize + 4) return -1;
    if (foot[8] != flags[0] || foot[9] != flags[1] || foot[10] != 'Y' || foot[11] != 'Z') return -1;
    r->pos += 12;
    return 0;
}

int xz_decode(const uint8_t *in, size_t n, buf_t *out, const char **err) {
    static const uint8_t magic[6] = {0xFD, '7', 'z', 'X', 'Z', 0};
    xin_t r = {in, n, 0};
    if (n < 6) return *err = "EndOfStream", -1;
    if (memcmp(in, magic, 6)) return *err = "NotXzStream", -1;
    if (n < 12) return *err = "EndOfStream", -1;
    if (vt_crc32(in + 6, 2) != le32(in + 8)) return *err = "WrongChecksum", -1;
    *err = "ReadFailed";
    // stream flags: a zero byte, then the check type in the low 4 bits
    if (in[6] != 0 || (in[7] & 0xF0)) return -1;
    unsigned check = in[7];
    size_t csize = check == 0 ? 0 : check == 1 ? 4 : check == 4 ? 8 : check == 0x0A ? 32 : SIZE_MAX;
    if (csize == SIZE_MAX) return -1;
    r.pos = 12;
    size_t base = out->len, nrec = 0, cap = 0;
    rec_t *recs = NULL;
    lzma_t *d = xcalloc(1, sizeof *d);
    d->out = out;
    int rc = -1;
    for (;;) {
        if (r.pos >= r.n) break;
        if (r.p[r.pos] == 0) { // the index
            if (finish(&r, recs, nrec, in + 6) == 0) rc = 0;
            break;
        }
        if (nrec == cap) {
            cap = cap ? cap * 2 : 8;
            recs = xrealloc(recs, cap * sizeof *recs);
        }
        if (read_block(d, &r, check, csize, &recs[nrec])) break;
        nrec++;
    }
    free(recs);
    free(d);
    if (rc) out->len = base;
    return rc;
}
