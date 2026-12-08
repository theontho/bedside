// .xz (LZMA2) decoder for import-host-telemetry, written to accept and reject
// exactly what the Zig reference's xzText (testlangs/zig/src/import.zig) does, so both
// binaries print the same lines for the same archives: block checks, index
// and footer are verified, and any failure or cut is ReadFailed.
#pragma once

#import "VTCUtil.h"

// 0 with the text appended to out, or -1 with *err set to the Zig error name
// (NotXzStream, WrongChecksum, EndOfStream, ReadFailed).
int xz_decode(const uint8_t *in, size_t n, buf_t *out, const char **err);
// SHA-256 of p[0..n) into out (the xz SHA-256 check).
void vt_sha256(const uint8_t *p, size_t n, uint8_t out[32]);

