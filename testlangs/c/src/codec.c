#include "codec.h"

#include <stdlib.h>
#include <string.h>

static const uint8_t sel_count[16] = {240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1};
static const uint8_t sel_bits[16] = {0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60};

void scratch_free(scratch_t *s) {
    free(s->vals);
    free(s->u);
    for (int i = 0; i < 4; i++) buf_free(&s->tmp[i]);
    memset(s, 0, sizeof *s);
}

static void scratch_reserve(scratch_t *s, size_t n) {
    if (n <= s->cap) return;
    s->vals = xrealloc(s->vals, n * sizeof *s->vals);
    s->u = xrealloc(s->u, n * sizeof *s->u);
    s->cap = n;
}

static unsigned bits_needed(uint64_t v) { return v == 0 ? 0 : 64 - (unsigned)__builtin_clzll(v); }

size_t simple8b_encode(buf_t *out, const uint64_t *vals, size_t nvals) {
    size_t i = 0, words = 0;
    while (i < nvals) {
        size_t remaining = nvals - i;
        unsigned sel;
        for (sel = 0; sel < 16; sel++) {
            /* zero-run selectors only for full runs, so the decoder knows n */
            if (sel < 2 && remaining < sel_count[sel]) continue;
            size_t n = sel_count[sel] < remaining ? sel_count[sel] : remaining;
            unsigned bits = sel_bits[sel];
            bool ok = true;
            for (size_t k = 0; k < n; k++)
                if (bits_needed(vals[i + k]) > bits) {
                    ok = false;
                    break;
                }
            if (ok) break;
        }
        if (sel >= 16) abort(); /* caller guarantees values < 2^60 */
        size_t n = sel_count[sel] < remaining ? sel_count[sel] : remaining;
        uint64_t word = (uint64_t)sel << 60;
        if (sel >= 2) {
            unsigned bits = sel_bits[sel];
            for (size_t k = 0; k < n; k++) word |= vals[i + k] << (bits * k);
        }
        buf_u64(out, word);
        words++;
        i += n;
    }
    return words;
}

int simple8b_decode(rd_t *r, size_t nwords, uint64_t *out, size_t nout) {
    size_t i = 0;
    for (size_t w = 0; w < nwords; w++) {
        uint64_t word;
        if (rd_u64(r, &word)) return -1;
        unsigned sel = (unsigned)(word >> 60);
        size_t n = sel_count[sel];
        unsigned bits = sel_bits[sel];
        size_t take = n < nout - i ? n : nout - i;
        if (take == 0) return -1;
        if (sel < 2) {
            if (n > nout - i) return -1;
            memset(out + i, 0, n * sizeof *out);
        } else {
            uint64_t mask = (UINT64_C(1) << bits) - 1;
            for (size_t k = 0; k < take; k++) out[i + k] = (word >> (bits * k)) & mask;
        }
        i += take;
    }
    return i == nout ? 0 : -1;
}

/* Wrapping arithmetic on i64 without UB. */
static inline int64_t wsub(int64_t a, int64_t b) { return (int64_t)((uint64_t)a - (uint64_t)b); }
static inline int64_t wadd(int64_t a, int64_t b) { return (int64_t)((uint64_t)a + (uint64_t)b); }

/* Returns -1 when a value needs more than 60 bits. */
static int encode_mode(scratch_t *s, buf_t *out, int mode, const int64_t *vals, size_t k) {
    size_t nu = 0;
    switch (mode) {
    case MODE_FRAME: {
        int64_t lo = vals[0];
        for (size_t i = 0; i < k; i++)
            if (vals[i] < lo) lo = vals[i];
        buf_svarint(out, lo);
        for (size_t i = 0; i < k; i++) s->u[nu++] = (uint64_t)wsub(vals[i], lo);
        break;
    }
    case MODE_DELTA:
        buf_svarint(out, vals[0]);
        for (size_t i = 1; i < k; i++) s->u[nu++] = zigzag(wsub(vals[i], vals[i - 1]));
        break;
    case MODE_DOD:
        buf_svarint(out, vals[0]);
        if (k >= 2) {
            int64_t pd = wsub(vals[1], vals[0]);
            buf_svarint(out, pd);
            for (size_t i = 2; i < k; i++) {
                int64_t d = wsub(vals[i], vals[i - 1]);
                s->u[nu++] = zigzag(wsub(d, pd));
                pd = d;
            }
        }
        break;
    default:
        return -1;
    }
    for (size_t i = 0; i < nu; i++)
        if (s->u[i] > MAX_SIMPLE8B) return -1;
    buf_t *words = &s->tmp[3];
    buf_clear(words);
    size_t nw = simple8b_encode(words, s->u, nu);
    buf_varint(out, nw);
    buf_bytes(out, words->p, words->len);
    return 0;
}

int encode_column(scratch_t *s, buf_t *out, const int64_t *slots, size_t n) {
    scratch_reserve(s, n);
    /* presence runs, present values gathered into s->vals */
    size_t k = 0, nruns = 0, run = 0;
    bool present = true;
    buf_t *runs = &s->tmp[0];
    buf_clear(runs);
    for (size_t i = 0; i < n; i++) {
        bool p = slots[i] != MISSING;
        if (p != present) {
            buf_varint(runs, run);
            nruns++;
            run = 0;
            present = p;
        }
        run++;
        if (p) s->vals[k++] = slots[i];
    }
    buf_varint(runs, run);
    nruns++;
    buf_varint(out, nruns);
    buf_bytes(out, runs->p, runs->len);
    if (k == 0) {
        buf_byte(out, MODE_EMPTY);
        return 0;
    }
    bool same = true;
    for (size_t i = 1; i < k; i++)
        if (s->vals[i] != s->vals[0]) {
            same = false;
            break;
        }
    if (same) {
        buf_byte(out, MODE_CONST);
        buf_svarint(out, s->vals[0]);
        return 0;
    }
    int best = -1;
    size_t best_len = SIZE_MAX;
    static const int modes[3] = {MODE_FRAME, MODE_DELTA, MODE_DOD};
    for (int m = 0; m < 3; m++) {
        buf_clear(&s->tmp[1]);
        if (encode_mode(s, &s->tmp[1], modes[m], s->vals, k)) continue;
        if (s->tmp[1].len < best_len) {
            best_len = s->tmp[1].len;
            best = modes[m];
            buf_swap(&s->tmp[1], &s->tmp[2]);
        }
    }
    if (best < 0) return -1;
    buf_byte(out, (uint8_t)best);
    buf_bytes(out, s->tmp[2].p, s->tmp[2].len);
    return 0;
}

static int read_words(rd_t *r, uint64_t *out, size_t n) {
    uint64_t nw;
    if (rd_varint(r, &nw)) return -1;
    if (nw > rd_rest(r) / 8) return -1;
    return simple8b_decode(r, (size_t)nw, out, n);
}

int decode_column(rd_t *r, int64_t *out, size_t n, uint64_t *u) {
    uint64_t nruns;
    if (rd_varint(r, &nruns)) return -1;
    if (nruns == 0 || nruns > (uint64_t)n + 1) return -1;
    size_t pos = 0, npresent = 0;
    bool present = true;
    for (uint64_t k = 0; k < nruns; k++) {
        uint64_t run;
        if (rd_varint(r, &run)) return -1;
        if (run > n - pos) return -1;
        for (size_t i = 0; i < run; i++) out[pos + i] = present ? 0 : MISSING;
        if (present) npresent += (size_t)run;
        pos += (size_t)run;
        present = !present;
    }
    if (pos != n) return -1;
    uint8_t mode;
    if (rd_byte(r, &mode)) return -1;
    if (mode > MODE_DOD) return -1;
    if (mode == MODE_EMPTY) return npresent == 0 ? 0 : -1;
    if (npresent == 0) return -1;
    uint64_t *v = u;
    switch (mode) {
    case MODE_CONST: {
        int64_t c;
        if (rd_svarint(r, &c)) return -1;
        for (size_t i = 0; i < npresent; i++) v[i] = (uint64_t)c;
        break;
    }
    case MODE_FRAME: {
        int64_t lo;
        if (rd_svarint(r, &lo) || read_words(r, v, npresent)) return -1;
        for (size_t i = 0; i < npresent; i++) v[i] = (uint64_t)wadd(lo, (int64_t)v[i]);
        break;
    }
    case MODE_DELTA: {
        int64_t prev;
        if (rd_svarint(r, &prev) || read_words(r, v + 1, npresent - 1)) return -1;
        v[0] = (uint64_t)prev;
        for (size_t i = 1; i < npresent; i++) {
            prev = wadd(prev, unzigzag(v[i]));
            v[i] = (uint64_t)prev;
        }
        break;
    }
    case MODE_DOD: {
        int64_t prev;
        if (rd_svarint(r, &prev)) return -1;
        v[0] = (uint64_t)prev;
        if (npresent >= 2) {
            int64_t d;
            if (rd_svarint(r, &d)) return -1;
            prev = wadd(prev, d);
            v[1] = (uint64_t)prev;
            if (read_words(r, v + 2, npresent - 2)) return -1;
            for (size_t i = 2; i < npresent; i++) {
                d = wadd(d, unzigzag(v[i]));
                prev = wadd(prev, d);
                v[i] = (uint64_t)prev;
            }
        } else if (read_words(r, v, 0)) {
            return -1;
        }
        break;
    }
    }
    size_t j = 0;
    for (size_t i = 0; i < n; i++)
        if (out[i] != MISSING) out[i] = (int64_t)v[j++];
    return 0;
}
