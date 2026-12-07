/* .xz / LZMA2 decoder (see xz.h). It follows Zig 0.17's std.compress.xz and
 * std.compress.lzma2 step by step, including what they do not check:
 * - the block check (CRC32/CRC64/SHA-256) is skipped, not verified;
 * - the dictionary size property is ignored (the whole block is the window);
 * - index records and the footer's stream flags are not compared;
 * - a stream cut off inside a block's check field ends the text before that
 *   block instead of failing (Reader.allocRemaining sees EndOfStream);
 * - bytes after the stream footer are ignored.
 * Every error after the stream header is ReadFailed, as allocRemaining
 * reports it. */
#include "xz.h"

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

/* Reader.takeLeb128(u64) */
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

/* ------------------------------------------------------------ range coder */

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

/* 0/1 = bit, -1 = input ended */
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

/* ------------------------------------------------------------ LZMA */

typedef struct {
    uint16_t choice, choice2, low[16][8], mid[16][8], high[256];
} lend_t;

typedef struct {
    unsigned lc, lp, pb;
    uint16_t lit[0x300 << 4]; /* lc + lp <= 4 */
    uint16_t pos_slot[4][64], align_[16], pos_dec[115];
    uint16_t is_match[192], is_rep[12], g0[12], g1[12], g2[12], rep0long[192];
    size_t state;
    uint64_t rep[4];
    lend_t len, rlen;
    /* the window: output since the last dictionary reset */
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
    for (size_t i = 0; i < len; i++) p[at + i] = p[at + i - (size_t)dist]; /* repeats patterns on purpose */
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

/* 0 = more, 1 = end marker, -1 = corrupt or input ended */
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

/* ------------------------------------------------------------ LZMA2 */

static int lzma2_chunk(lzma_t *d, xin_t *r, uint8_t status) {
    if (!(status & 0x80)) return -1;
    unsigned reset = (status >> 5) & 3; /* 0 none, 1 state, 2 state+props, 3 dict+state+props */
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
    return 0;
}

/* One block's LZMA2 data; the number of input bytes it took, or -1. */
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

/* ------------------------------------------------------------ container */

enum { BLK_OK, BLK_END, BLK_ERR };

static int read_block(lzma_t *d, xin_t *r) {
    if (r->pos >= r->n) return BLK_ERR;
    size_t first = r->p[r->pos];
    if (first == 0) return BLK_END;
    size_t hs = first * 4;
    if (r->n - r->pos < hs) return BLK_ERR;
    size_t hstart = r->pos++;
    uint8_t flags;
    if (take(r, &flags)) return BLK_ERR;
    if (flags & 3) return BLK_ERR; /* more than one filter */
    uint64_t packed = 0, unpacked = 0, v;
    bool has_packed = flags & 0x40, has_unpacked = flags & 0x80;
    if (has_packed && take_leb(r, &packed)) return BLK_ERR;
    if (has_unpacked && take_leb(r, &unpacked)) return BLK_ERR;
    if (take_leb(r, &v) || v != 0x21) return BLK_ERR;
    if (take_leb(r, &v) || v != 1) return BLK_ERR;
    uint8_t prop;
    if (take(r, &prop)) return BLK_ERR;
    size_t actual = r->pos - hstart;
    if (actual > hs) return BLK_ERR;
    for (size_t i = actual; i < hs; i++) {
        uint8_t z;
        if (take(r, &z) || z != 0) return BLK_ERR;
    }
    if (r->n - r->pos < 4) return BLK_ERR;
    if (crc32(r->p + hstart, hs) != le32(r->p + r->pos)) return BLK_ERR;
    r->pos += 4;
    size_t before = d->out->len;
    long long got = lzma2_block(d, r);
    if (got < 0) return BLK_ERR;
    if (has_packed && packed != (uint64_t)got) return BLK_ERR;
    if (has_unpacked && unpacked != d->out->len - before) return BLK_ERR;
    size_t pad = (4 - ((hs + (size_t)got) % 4)) % 4;
    if (r->n - r->pos < pad) return BLK_ERR;
    for (size_t i = 0; i < pad; i++)
        if (r->p[r->pos + i]) return BLK_ERR;
    r->pos += pad;
    return BLK_OK;
}

/* countLeb128: fill(8) first, so fewer than 8 bytes left is an error */
static int count_leb(xin_t *r, uint64_t *v, uint64_t *counter, buf_t *hashed) {
    if (r->n - r->pos < 8) return -1;
    size_t s = r->pos;
    if (take_leb(r, v)) return -1;
    buf_bytes(hashed, r->p + s, r->pos - s);
    *counter += r->pos - s;
    return 0;
}

static int finish(xin_t *r, size_t blocks) {
    buf_t h = {0};
    int rc = -1;
    uint64_t counter = 1, count, x;
    buf_byte(&h, 0);
    r->pos++;
    if (count_leb(r, &count, &counter, &h) || count != blocks) goto out;
    for (uint64_t i = 0; i < count; i++)
        if (count_leb(r, &x, &counter, &h) || count_leb(r, &x, &counter, &h)) goto out;
    size_t pad = (size_t)((4 - counter % 4) % 4);
    if (r->n - r->pos < pad) goto out;
    for (size_t i = 0; i < pad; i++)
        if (r->p[r->pos + i]) goto out;
    buf_bytes(&h, r->p + r->pos, pad);
    r->pos += pad;
    if (r->n - r->pos < 4 || crc32(h.p, h.len) != le32(r->p + r->pos)) goto out;
    r->pos += 4;
    uint64_t index_size = counter + pad + 4;
    if (r->n - r->pos < 4) goto out;
    uint32_t declared = le32(r->p + r->pos);
    r->pos += 4;
    if (r->n - r->pos < 6 || crc32(r->p + r->pos, 6) != declared) goto out;
    uint64_t backward = ((uint64_t)le32(r->p + r->pos) + 1) * 4;
    r->pos += 4;
    if (backward != index_size) goto out;
    r->pos += 2;
    if (r->n - r->pos < 2 || r->p[r->pos] != 'Y' || r->p[r->pos + 1] != 'Z') goto out;
    r->pos += 2;
    rc = 0;
out:
    buf_free(&h);
    return rc;
}

int xz_decode(const uint8_t *in, size_t n, buf_t *out, const char **err) {
    static const uint8_t magic[6] = {0xFD, '7', 'z', 'X', 'Z', 0};
    xin_t r = {in, n, 0};
    if (n < 6) return *err = "EndOfStream", -1;
    if (memcmp(in, magic, 6)) return *err = "NotXzStream", -1;
    if (n < 12) return *err = "EndOfStream", -1;
    if (crc32(in + 6, 2) != le32(in + 8)) return *err = "WrongChecksum", -1;
    unsigned check = in[7] & 0x0F;
    r.pos = 12;
    size_t base = out->len, blocks = 0;
    lzma_t *d = xcalloc(1, sizeof *d);
    d->out = out;
    int rc = -1;
    *err = "ReadFailed";
    for (;;) {
        size_t block_start = out->len;
        int b = read_block(d, &r);
        if (b == BLK_ERR) break;
        if (b == BLK_END) {
            if (finish(&r, blocks) == 0) rc = 0;
            break;
        }
        size_t csize = check == 0 ? 0 : check == 1 ? 4 : check == 4 ? 8 : check == 0x0A ? 32 : SIZE_MAX;
        if (csize == SIZE_MAX) break;
        if (r.n - r.pos < csize) {
            /* allocRemaining ends quietly; this block's text never left the
             * reader's buffer */
            out->len = block_start;
            rc = 0;
            break;
        }
        r.pos += csize;
        blocks++;
    }
    free(d);
    if (rc) out->len = base;
    return rc;
}
