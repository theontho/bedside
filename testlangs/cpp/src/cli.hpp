// Command-line helpers shared by main.cpp, the TUI and the unit tests.
#pragma once

#include <cstdint>
#include <expected>
#include <optional>
#include <span>
#include <string_view>
#include <utility>
#include <vector>

namespace vitals {

// The positional words of `args` (the command, then its arguments), wherever
// they are among the options (`vitals --data D daemon`); option values are
// skipped. nullopt for an unknown option (named in `bad`), which is
// rejected rather than ignored. At most 8 positionals are kept, as Zig.
std::optional<std::vector<std::string_view>> split_args(std::span<const std::string_view> args, std::string_view& bad);

// std.fmt.parseInt(usize, s, 10): optional sign, '_' between digits; the
// error is the name Zig gives it.
std::expected<uint64_t, std::string_view> parse_dump_usize(std::string_view s);
// `WxH` for --dump: at most 900x1000 (a row must fit the line buffer); 0x0
// is an empty frame.
std::optional<std::pair<size_t, size_t>> parse_dump_size(std::string_view spec);

}  // namespace vitals
