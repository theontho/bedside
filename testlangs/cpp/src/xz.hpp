// xz / LZMA2 decoder for `import-host-telemetry` (.htz archives). A port of
// the Zig reference's xzText (testlangs/zig/src/import.zig: the container walked by hand,
// LZMA2 data through std.compress.lzma2), so the same archives give the same
// text and fail the same way:
//   - errors in the 12-byte stream header: EndOfStream, NotXzStream,
//     WrongChecksum;
//   - anything wrong after it is ReadFailed: a block header's CRC32, reserved
//     flag bits or declared sizes; a block's check (CRC32, CRC64 or SHA-256
//     of its text); the index (record count, each record's unpadded and
//     uncompressed size, zero padding, CRC32); the footer (CRC32, backward
//     size, stream flags equal to the header's, "YZ"); and any cut, including
//     one inside a check field;
//   - data after the stream footer is ignored.
#pragma once

#include <expected>
#include <string>
#include <string_view>

namespace vitals {

// Decompressed text, or the error name Zig would print.
std::expected<std::string, std::string_view> xz_decode(std::string_view in);

}  // namespace vitals
