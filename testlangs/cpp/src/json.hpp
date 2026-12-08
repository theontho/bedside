// Minimal JSON reader (agent-coord state, the jobs API) and string escaper.
#pragma once

#include <map>
#include <memory>
#include <string>
#include <string_view>
#include <vector>

#include "util.hpp"

namespace vitals {

struct Json {
    enum class Type { Null, Bool, Num, Str, Arr, Obj };
    Type type = Type::Null;
    bool b = false;
    double num = 0;
    std::string str;  // decoded
    std::vector<Json> items;                 // Arr values / Obj values
    std::vector<std::string> keys;           // Obj keys (parallel to items, document order)

    // Depth-limited parse of the whole text; nullopt when malformed.
    static std::optional<Json> parse(std::string_view text);
    // Member of an object (the last duplicate wins, like std.json), nullptr otherwise.
    [[nodiscard]] const Json* get(std::string_view key) const;
    [[nodiscard]] std::string_view as_str() const;  // "" unless a string
    [[nodiscard]] double as_num() const;            // 0 unless a number
};

// Append s as JSON string contents (no surrounding quotes), escaped exactly
// like jobs.zig jsonStr: \" \\ \n \r \t, other control bytes as \u00XX, every
// other byte (including invalid UTF-8) as is, so output matches Zig's.
void json_escape(std::string& out, std::string_view s);
// The same with the surrounding quotes.
void json_quote(std::string& out, std::string_view s);

}  // namespace vitals
