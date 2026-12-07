#pragma once

#include <span>
#include <string_view>

#include "config.hpp"

namespace vitals {

int daemon_main(Config& cfg);
void install_signals();
bool daemon_stopping();
// Validate a client's 'q' before any arithmetic on it (Zig checkQuery):
// nullptr when fine, else the error name ("BadRange" or "TooLarge").
const char* check_query(int64_t start, int64_t stop, uint32_t step, std::span<const std::string_view> names);

}  // namespace vitals
