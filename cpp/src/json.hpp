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
    // Member of an object (first match), nullptr otherwise.
    [[nodiscard]] const Json* get(std::string_view key) const;
    [[nodiscard]] std::string_view as_str() const;  // "" unless a string
    [[nodiscard]] double as_num() const;            // 0 unless a number
};

// Append s as JSON string contents (no surrounding quotes); invalid UTF-8
// bytes are replaced so the output is always valid JSON.
void json_escape(std::string& out, std::string_view s);

}  // namespace vitals
