/* The trial-loop zfmt() that vitals-c used until branch smallfix5 (and
 * vitals-objc as vt_zfmt): snprintf("%.*e", p) + strtod for p = 0, 1, ...
 * until the digits read back. Kept only as the reference for the
 * differential tests of src/zigfmt.c (test_zigfmt.c, zigfmt-diff.c). */
#pragma once

#include <math.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "util.h"

/* Shortest decimal digits that round-trip (what Ryu gives Zig). */
static void ref_shortest(double v, uint64_t *mant, int *exp10) {
    char tmp[40];
    for (int p = 0; p < 17; p++) {
        snprintf(tmp, sizeof tmp, "%.*e", p, v);
        if (strtod(tmp, NULL) == v || p == 16) break;
    }
    /* tmp is d.ddddde[+-]XX */
    uint64_t m = 0;
    int nd = 0;
    char *s = tmp;
    for (; *s && *s != 'e'; s++) {
        if (*s >= '0' && *s <= '9') {
            m = m * 10 + (uint64_t)(*s - '0');
            nd++;
        }
    }
    int e = atoi(s + 1);
    /* drop trailing zeros */
    while (m != 0 && m % 10 == 0) {
        m /= 10;
        nd--;
    }
    if (m == 0) {
        *mant = 0;
        *exp10 = 0;
        return;
    }
    *mant = m;
    *exp10 = e - (nd - 1);
}

static unsigned ref_dec_len(uint64_t v) {
    unsigned n = 1;
    while (v >= 10) {
        v /= 10;
        n++;
    }
    return n;
}

static bool ref_pow10ish(uint64_t n) {
    while (n != 0) {
        if (n % 10 != 0) return false;
        n /= 10;
    }
    return true;
}

static char *ref_zfmt(char *buf, size_t cap, double v, int prec) {
    if (isnan(v)) {
        snprintf(buf, cap, "%snan", signbit(v) ? "-" : "");
        return buf;
    }
    if (isinf(v)) {
        snprintf(buf, cap, "%sinf", v < 0 ? "-" : "");
        return buf;
    }
    bool neg = signbit(v);
    uint64_t m;
    int e;
    ref_shortest(fabs(v), &m, &e);
    unsigned olen = ref_dec_len(m);
    if (prec >= 0) {
        size_t round_digit = 0;
        if (e > 0) {
            round_digit = (olen - 1) + (size_t)prec + (size_t)e;
        } else {
            size_t min_exp = (size_t)(-e);
            if ((size_t)prec + olen > min_exp) round_digit = (size_t)prec + olen - min_exp;
        }
        if (round_digit < olen) {
            for (size_t i = round_digit + 1; i < olen; i++) {
                m /= 10;
                e++;
            }
            if (m % 10 >= 5) {
                m = m / 10 + 1;
                e++;
                if (ref_pow10ish(m)) {
                    m /= 10;
                    e++;
                }
            } else {
                /* Zig keeps the rounding digit when not rounding up */
            }
        }
        olen = ref_dec_len(m);
    }
    char digits[32];
    snprintf(digits, sizeof digits, "%llu", (unsigned long long)m);
    /* Zig writes exactly olen digits of the (possibly rounded) mantissa */
    buf_t b = {0};
    if (neg) buf_byte(&b, '-');
    int dp = e + (int)olen;
    if (dp <= 0) {
        buf_cstr(&b, "0.");
        size_t dpi = b.len;
        for (int i = 0; i < -dp; i++) buf_byte(&b, '0');
        buf_bytes(&b, digits, olen);
        if (prec >= 0) {
            size_t written = b.len - dpi;
            for (size_t i = written; i < (size_t)prec; i++) buf_byte(&b, '0');
            b.len = dpi + (size_t)prec - (prec == 0);
        }
    } else if ((unsigned)dp >= olen) {
        buf_bytes(&b, digits, olen);
        for (unsigned i = olen; i < (unsigned)dp; i++) buf_byte(&b, '0');
        if (prec > 0) {
            buf_byte(&b, '.');
            for (int i = 0; i < prec; i++) buf_byte(&b, '0');
        }
    } else {
        buf_bytes(&b, digits, (size_t)dp);
        buf_byte(&b, '.');
        size_t dpi = b.len;
        buf_bytes(&b, digits + dp, olen - (unsigned)dp);
        if (prec >= 0) {
            size_t written = olen - (unsigned)dp;
            for (size_t i = written; i < (size_t)prec; i++) buf_byte(&b, '0');
            b.len = dpi + (size_t)prec - (prec == 0);
        }
    }
    size_t n = b.len < cap - 1 ? b.len : cap - 1;
    memcpy(buf, b.p, n);
    buf[n] = 0;
    buf_free(&b);
    return buf;
}

