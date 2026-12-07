/* .xz (LZMA2) decoder for import-host-telemetry, written to accept and reject
 * exactly what Zig 0.17's std.compress.xz.Decompress does through
 * Reader.allocRemaining (import.zig xzText), so both binaries print the same
 * lines for the same archives. */
#ifndef VITALS_XZ_H
#define VITALS_XZ_H

#include "util.h"

/* 0 with the text appended to out, or -1 with *err set to the Zig error name
 * (NotXzStream, WrongChecksum, EndOfStream, ReadFailed). */
int xz_decode(const uint8_t *in, size_t n, buf_t *out, const char **err);

#endif
