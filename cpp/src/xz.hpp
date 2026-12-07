// xz / LZMA2 decoder for `import-host-telemetry` (.htz archives). A port of
// the decoder the Zig reference uses (std.compress.xz in Zig 0.17), so the
// same archives give the same text and fail the same way:
//   - errors before the first block: NotXzStream, WrongChecksum, EndOfStream;
//   - any error while decoding a block or the index: ReadFailed;
//   - input ending inside a block's check field: success, with the text of
//     the blocks before it (that block's text is dropped);
//   - block check fields (CRC32/CRC64/SHA-256) are skipped, not verified;
//   - data after the stream footer is ignored.
#pragma once

#include <expected>
#include <string>
#include <string_view>

namespace vitals {

// Decompressed text, or the error name Zig would print.
std::expected<std::string, std::string_view> xz_decode(std::string_view in);

}  // namespace vitals
