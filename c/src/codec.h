/* Column codec: integer series -> compact bytes (docs/FORMAT.md, "Column
 * encoding"). A column is a fixed number of slots; each slot holds a scaled
 * integer or MISSING. */
#ifndef VITALS_CODEC_H
#define VITALS_CODEC_H

#include "util.h"

enum { MODE_EMPTY = 0, MODE_CONST = 1, MODE_FRAME = 2, MODE_DELTA = 3, MODE_DOD = 4 };
#define MAX_SIMPLE8B ((UINT64_C(1) << 60) - 1)

/* Scratch space reused across columns so steady-state encoding doesn't allocate. */
typedef struct {
    int64_t *vals;
    uint64_t *u;
    size_t cap;
    buf_t tmp[4];
} scratch_t;

void scratch_free(scratch_t *s);

/* Append Simple-8b words for vals (each <= MAX_SIMPLE8B); returns word count. */
size_t simple8b_encode(buf_t *out, const uint64_t *vals, size_t n);
/* Decode exactly n values from nwords words. 0 or -1 (corrupt). */
int simple8b_decode(rd_t *r, size_t nwords, uint64_t *out, size_t n);

/* Encode one column of n slots (MISSING = absent). Returns 0, or -1 when the
 * present values span more than 2^60 (never produced by vitals). */
int encode_column(scratch_t *s, buf_t *out, const int64_t *slots, size_t n);
/* Decode a column of n slots into out. `u` is caller-owned scratch of at
 * least n entries. 0 or -1 (corrupt). */
int decode_column(rd_t *r, int64_t *out, size_t n, uint64_t *u);

#endif
