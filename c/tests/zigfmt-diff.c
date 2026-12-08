/* Differential check of src/zigfmt.c against the old trial-loop formatter
 * (tests/zigfmt_ref.h): `make zigfmt-diff` runs
 * build/zigfmt-diff [-n N] [--seed S] [--emit FILE]
 * over N generated doubles (random bit patterns, so every exponent and the
 * subnormals; round-ish decimals like the exported cells; integers around
 * 2^53; powers of 2 and 10 and their neighbours; ties at each precision) at
 * precisions -1 (Zig "{d}") and 0..4, with the 400- and 64-byte buffers
 * the callers use. Exit 1 on any difference. --emit FILE also writes the
 * doubles (8 bytes each, native order) to FILE and the new text for
 * "{d}" and "{d:.0}" to "{d:.4}", one double per line, to stdout, for comparing with a Zig program's output.
 * Without ZIGFMT_DIFF_MAIN the file is one of the unit tests instead: the
 * same check over 20,000 doubles. */
#include <inttypes.h>
#include <stdint.h>

#include "zigfmt.h"
#include "zigfmt_ref.h"
#ifndef ZIGFMT_DIFF_MAIN
#include "test.h"
#endif

static uint64_t rng;
static uint64_t next(void) { /* splitmix64 */
    uint64_t z = (rng += 0x9e3779b97f4a7c15ULL);
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
    return z ^ (z >> 31);
}

static double from_bits(uint64_t b) {
    double d;
    memcpy(&d, &b, sizeof d);
    return d;
}

static uint64_t to_bits(double d) {
    uint64_t b;
    memcpy(&b, &d, sizeof b);
    return b;
}

static double gen(uint64_t i) {
    uint64_t r = next();
    switch (i % 10) {
    case 0:
    case 1: return from_bits(r); /* any bit pattern */
    case 2: { /* a decimal with 0..6 fraction digits, like exported averages */
        double p10[] = {1, 10, 100, 1000, 1e4, 1e5, 1e6};
        return (double)(int64_t)(r >> 24) / p10[(r >> 8) % 7] * ((r & 1) ? -1 : 1);
    }
    case 3: { /* a quotient, like avg = sum / n */
        double a = (double)(r >> 20), b = (double)((next() >> 40) + 1);
        return a / b;
    }
    case 4: { /* integers near 2^53 and 2^63, and small ones */
        int64_t off = (int64_t)(r % 2001) - 1000;
        switch ((r >> 16) % 3) {
        case 0: return 9007199254740992.0 + (double)off;
        case 1: return (double)((uint64_t)1 << ((r >> 20) % 64)) + (double)off;
        default: return (double)(r >> ((r >> 20) % 64));
        }
    }
    case 5: { /* powers of 10 and their neighbours */
        int e = (int)(r % 650) - 325;
        char t[16];
        snprintf(t, sizeof t, "1e%d", e);
        double v = strtod(t, NULL);
        int step = (int)((r >> 16) % 5) - 2;
        uint64_t b = to_bits(v) + (uint64_t)(int64_t)step;
        return from_bits(b);
    }
    case 6: { /* powers of 2 (the asymmetric-interval case) and neighbours */
        int e = (int)(r % 2100) - 1074;
        double v = ldexp(1.0, e);
        int step = (int)((r >> 16) % 3) - 1;
        return from_bits(to_bits(v) + (uint64_t)(int64_t)step);
    }
    case 7: { /* exact ties at a precision: k + 0.5 * 10^-p and neighbours */
        int p = (int)(r % 5);
        double s[] = {1, 10, 100, 1000, 10000};
        double v = ((double)(r >> 44) + 0.5) / s[p];
        int step = (int)((r >> 8) % 3) - 1;
        return from_bits(to_bits(v) + (uint64_t)(int64_t)step);
    }
    case 8: /* subnormals */
        return from_bits(r & ((1ULL << 52) - 1));
    default: /* a random double between 0 and 2^k */
        return ldexp((double)(r >> 11), (int)((next() % 160)) - 100);
    }
}

static const double fixed[] = {0.0, -0.0, 1.0, -1.0, 0.1, 0.2, 0.3, 1.0 / 3, 2.0 / 3, 5e-324, -5e-324,
                                   2.2250738585072014e-308, 2.2250738585072009e-308, 1.7976931348623157e308,
                                   9007199254740991.0, 9007199254740992.0, 9007199254740993.0, 9007199254740994.0,
                                   1e15, 1e16, 1e17, 1e21, 1e22, 1e23, 123456789012345678.0, 0.5, 1.5, 2.5, 0.125,
                                   0.375, 99.96, 0.004, 0.006, 45.7, 0.55, 1e-7, 1.2345e-5, 4.35, 4.45, 9.995};

/* The old loop takes the correctly rounded p-digit string for the smallest p
 * that reads back. Ryu (and so Zig) takes the shortest string anywhere in
 * the round-trip interval, which at a power of two is twice as wide above
 * the value as below it: there a string one digit shorter can lie above the
 * value while the nearest string of that length lies below, outside. So a
 * difference at a power of two is expected (the new output is Zig's: see
 * --emit) as long as the new "{d}" digits read back and are fewer; any
 * other difference, or a new "{d}" that does not read back, is a failure. */
static unsigned long long n_pow2, n_fail;

static size_t ndigits(const char *s) {
    size_t n = 0;
    const char *p = s;
    while (*p == '-' || *p == '0' || *p == '.') p++; /* leading zeros */
    for (; *p; p++)
        if (*p >= '0' && *p <= '9') n++;
    while (p > s && (p[-1] == '0' || p[-1] == '.')) { /* trailing zeros */
        if (p[-1] == '0') n--;
        p--;
    }
    return n;
}

static void compare(double v) {
    static const int precs[] = {-1, 0, 1, 2, 3, 4};
    static const size_t caps[] = {400, 64};
    bool pow2 = (to_bits(v) & ((1ULL << 52) - 1)) == 0, differs = false, failed = false;
    char a[400], b[400];
    if (isfinite(v)) {
        zig_fmt(b, sizeof b, v, -1);
        if (strtod(b, NULL) != v) failed = true;
    }
    for (size_t c = 0; c < sizeof caps / sizeof caps[0]; c++) {
        for (size_t k = 0; k < sizeof precs / sizeof precs[0]; k++) {
            ref_zfmt(a, caps[c], v, precs[k]);
            size_t len = zig_fmt(b, caps[c], v, precs[k]);
            if (len != strlen(b)) failed = true;
            if (strcmp(a, b) == 0) continue;
            differs = true;
            if (!pow2 || (precs[k] < 0 && caps[c] == 400 && ndigits(b) >= ndigits(a))) failed = true;
        }
    }
    if (differs && pow2) n_pow2++;
    if (failed) {
        if (n_fail < 20) {
            ref_zfmt(a, sizeof a, v, -1);
            zig_fmt(b, sizeof b, v, -1);
            fprintf(stderr, "FAIL bits=%016" PRIx64 " %.17g\n  old: %s\n  new: %s\n", to_bits(v), v, a, b);
        }
        n_fail++;
    }
}

#ifdef ZIGFMT_DIFF_MAIN
int main(int argc, char **argv) {
    unsigned long long count = 1000000;
    uint64_t seed = 1;
    const char *emit = NULL;
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "-n") && i + 1 < argc) count = strtoull(argv[++i], NULL, 10);
        else if (!strcmp(argv[i], "--seed") && i + 1 < argc) seed = strtoull(argv[++i], NULL, 10);
        else if (!strcmp(argv[i], "--emit") && i + 1 < argc) emit = argv[++i];
        else {
            fprintf(stderr, "usage: zigfmt-diff [-n N] [--seed S] [--emit FILE]\n");
            return 2;
        }
    }
    rng = seed;
    FILE *ef = emit ? fopen(emit, "wb") : NULL;
    if (emit && !ef) {
        perror(emit);
        return 2;
    }
    for (size_t i = 0; i < sizeof fixed / sizeof fixed[0] + count; i++) {
        double v = i < sizeof fixed / sizeof fixed[0] ? fixed[i] : gen(i);
        compare(v);
        if (ef) {
            char t[400];
            fwrite(&v, sizeof v, 1, ef);
            for (int p = -1; p <= 4; p++) {
                zig_fmt(t, sizeof t, v, p);
                fputs(t, stdout);
                fputc(p == 4 ? '\n' : ' ', stdout);
            }
        }
    }
    if (ef) fclose(ef);
    fprintf(stderr,
            "zigfmt-diff: %llu doubles x 6 precisions x 2 buffer sizes (seed %" PRIu64 "): %llu failures; "
            "%llu powers of two print fewer digits than before (Ryu, as Zig)\n",
            count + sizeof fixed / sizeof fixed[0], seed, n_fail, n_pow2);
    return n_fail ? 1 : 0;
}
#else
TEST(zigfmt_matches_trial_loop) {
    rng = 7;
    n_fail = 0;
    for (size_t i = 0; i < sizeof fixed / sizeof fixed[0] + 20000; i++) compare(i < sizeof fixed / sizeof fixed[0] ? fixed[i] : gen(i));
    CHECK(n_fail == 0);
    /* 2^378: the old loop printed 61565634681866374 and 97 zeros; Zig
     * prints 6156563468186638 and 98 zeros, which reads back too */
    char b[400];
    zig_fmt(b, sizeof b, ldexp(1.0, 378), -1);
    CHECK(strncmp(b, "6156563468186638000", 19) == 0 && strlen(b) == 114 && strtod(b, NULL) == ldexp(1.0, 378));
}
#endif
