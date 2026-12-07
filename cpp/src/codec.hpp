// Column codec: integer series -> compact bytes (docs/FORMAT.md, "Column
// encoding"). A column is a fixed number of slots; each slot holds a scaled
// integer or kMissing.
#pragma once

#include <span>
#include <string>
#include <vector>

#include "util.hpp"

namespace vitals {

enum class ColMode : uint8_t { Empty = 0, Const = 1, Frame = 2, Delta = 3, Dod = 4 };
inline constexpr uint64_t kMaxSimple8b = (uint64_t{1} << 60) - 1;

// Scratch space reused across columns so steady-state encoding doesn't allocate.
struct Scratch {
    std::vector<int64_t> vals;
    std::vector<uint64_t> u;
    std::string tmp[4];
};

// Append Simple-8b words for vals (each <= kMaxSimple8b); returns word count.
size_t simple8b_encode(std::string& out, std::span<const uint64_t> vals);
// Decode exactly out.size() values from nwords words.
Result<> simple8b_decode(Reader& r, size_t nwords, std::span<uint64_t> out);

// Encode one column; fails when present values span more than 2^60
// (never produced by vitals).
Result<> encode_column(Scratch& s, std::string& out, std::span<const int64_t> slots);
// Decode a column of out.size() slots.
Result<> decode_column(Reader& r, std::span<int64_t> out, Scratch& s);

}  // namespace vitals
