#pragma once
/* Zig's "{d}" / "{d:.N}" float formatting, shared by vitals-c and
 * vitals-objc (objc/src/VTZigFmt.m includes zigfmt.c). Plain C17, libc only. */

#include <stddef.h>
#include <stdint.h>

/* Shortest decimal digits of v (finite; the sign is ignored) that read back
 * as v, exactly as Zig's std.fmt.float (Ryu) picks them: v = mant * 10^exp10,
 * mant without trailing zeros; 0 gives mant 0, exp10 0. */
void zig_shortest(double v, uint64_t *mant, int *exp10);

/* Format v the way Zig's "{d}" (prec < 0) and "{d:.prec}" do into buf
 * (cap >= 1, always NUL-terminated, truncated to cap - 1 bytes). Returns the
 * length written, not counting the NUL. */
size_t zig_fmt(char *buf, size_t cap, double v, int prec);
