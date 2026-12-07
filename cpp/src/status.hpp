// vitals status, fsck and chunk-stats.
#pragma once

#include <string>

#include "config.hpp"

namespace vitals {

int cmd_status(Config& cfg);
// Verify every chunk (CRC, header, every column); returns the bad count.
size_t cmd_fsck(Config& cfg);
int cmd_chunk_stats(const std::string& path);

// Pad s with spaces to `width` bytes (Zig's {s:<N} / {s:>N} on byte strings).
std::string padl(std::string_view s, size_t width);  // left-aligned
std::string padr(std::string_view s, size_t width);  // right-aligned
// Zig sys.localTm: times from disk or another host are clamped to years
// 0001..9999 (a day inside each end) before local-time conversion.
constexpr int64_t printable_time(int64_t t) { return clamp_i64(t, -62167219200 + 86400, 253402300799 - 86400); }

}  // namespace vitals
