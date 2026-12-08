// Minimal JSON reader and the Zig-compatible string escaper.
#include "json.hpp"

#include <cstdlib>

namespace vitals {

namespace {

constexpr int kMaxDepth = 64;

struct Parser {
    std::string_view s;
    size_t p = 0;
    int depth = 0;

    void ws() {
        while (p < s.size() && (s[p] == ' ' || s[p] == '\t' || s[p] == '\n' || s[p] == '\r')) p++;
    }
    static int hexval(char c) {
        if (c >= '0' && c <= '9') return c - '0';
        if (c >= 'a' && c <= 'f') return c - 'a' + 10;
        if (c >= 'A' && c <= 'F') return c - 'A' + 10;
        return -1;
    }
    std::optional<uint32_t> hex4(size_t at) const {
        if (at + 4 > s.size()) return std::nullopt;
        uint32_t cp = 0;
        for (size_t i = 0; i < 4; i++) {
            const int h = hexval(s[at + i]);
            if (h < 0) return std::nullopt;
            cp = cp * 16 + static_cast<uint32_t>(h);
        }
        return cp;
    }
    static void put_utf8(std::string& b, uint32_t cp) {
        auto put = [&](uint32_t v) { b.push_back(static_cast<char>(v)); };
        if (cp < 0x80) {
            put(cp);
        } else if (cp < 0x800) {
            put(0xC0 | (cp >> 6));
            put(0x80 | (cp & 0x3F));
        } else if (cp < 0x10000) {
            put(0xE0 | (cp >> 12));
            put(0x80 | ((cp >> 6) & 0x3F));
            put(0x80 | (cp & 0x3F));
        } else {
            put(0xF0 | (cp >> 18));
            put(0x80 | ((cp >> 12) & 0x3F));
            put(0x80 | ((cp >> 6) & 0x3F));
            put(0x80 | (cp & 0x3F));
        }
    }

    std::optional<std::string> string() {
        if (p >= s.size() || s[p] != '"') return std::nullopt;
        p++;
        std::string b;
        while (p < s.size() && s[p] != '"') {
            char c = s[p++];
            if (c != '\\') {
                b.push_back(c);
                continue;
            }
            if (p >= s.size()) return std::nullopt;
            c = s[p++];
            switch (c) {
            case '"': b.push_back('"'); break;
            case '\\': b.push_back('\\'); break;
            case '/': b.push_back('/'); break;
            case 'b': b.push_back('\b'); break;
            case 'f': b.push_back('\f'); break;
            case 'n': b.push_back('\n'); break;
            case 'r': b.push_back('\r'); break;
            case 't': b.push_back('\t'); break;
            case 'u': {
                auto cp = hex4(p);
                if (!cp) return std::nullopt;
                p += 4;
                if (*cp >= 0xD800 && *cp < 0xDC00 && p + 6 <= s.size() && s[p] == '\\' && s[p + 1] == 'u') {
                    auto lo = hex4(p + 2);
                    if (lo && *lo >= 0xDC00 && *lo < 0xE000) {
                        *cp = 0x10000 + ((*cp - 0xD800) << 10) + (*lo - 0xDC00);
                        p += 6;
                    }
                }
                put_utf8(b, *cp);
                break;
            }
            default: return std::nullopt;
            }
        }
        if (p >= s.size()) return std::nullopt;
        p++;
        return b;
    }

    bool lit(std::string_view w) {
        if (s.substr(p).starts_with(w)) {
            p += w.size();
            return true;
        }
        return false;
    }

    bool value(Json& v) {
        ws();
        if (p >= s.size()) return false;
        const char c = s[p];
        if (c == '"') {
            v.type = Json::Type::Str;
            auto str = string();
            if (!str) return false;
            v.str = std::move(*str);
            return true;
        }
        if (c == '{' || c == '[') {
            if (++depth > kMaxDepth) return false;
            const bool obj = c == '{';
            const char close = obj ? '}' : ']';
            v.type = obj ? Json::Type::Obj : Json::Type::Arr;
            p++;
            ws();
            if (p < s.size() && s[p] == close) {
                p++;
                depth--;
                return true;
            }
            for (;;) {
                if (obj) {
                    ws();
                    auto k = string();
                    if (!k) return false;
                    ws();
                    if (p >= s.size() || s[p] != ':') return false;
                    p++;
                    v.keys.push_back(std::move(*k));
                }
                if (!value(v.items.emplace_back())) return false;
                ws();
                if (p >= s.size()) return false;
                if (s[p] == ',') {
                    p++;
                    continue;
                }
                if (s[p] == close) {
                    p++;
                    depth--;
                    return true;
                }
                return false;
            }
        }
        if (lit("null")) {
            v.type = Json::Type::Null;
            return true;
        }
        if (lit("true")) {
            v.type = Json::Type::Bool;
            v.b = true;
            return true;
        }
        if (lit("false")) {
            v.type = Json::Type::Bool;
            return true;
        }
        size_t n = 0;
        while (p + n < s.size() && n < 63 && std::string_view("+-0123456789.eE").find(s[p + n]) != std::string_view::npos) n++;
        if (n == 0) return false;
        auto d = parse_f64(s.substr(p, n));
        if (!d) return false;
        v.type = Json::Type::Num;
        v.num = *d;
        p += n;
        return true;
    }
};

}  // namespace

std::optional<Json> Json::parse(std::string_view text) {
    Parser ps{text};
    Json v;
    if (!ps.value(v)) return std::nullopt;
    ps.ws();
    if (ps.p != text.size()) return std::nullopt;
    return v;
}

const Json* Json::get(std::string_view key) const {
    if (type != Type::Obj) return nullptr;
    const Json* found = nullptr;
    for (size_t i = 0; i < keys.size() && i < items.size(); i++)
        if (keys[i] == key) found = &items[i];
    return found;
}

std::string_view Json::as_str() const { return type == Type::Str ? std::string_view(str) : std::string_view(); }
double Json::as_num() const { return type == Type::Num ? num : 0; }

void json_escape(std::string& out, std::string_view s) {
    for (char ch : s) {
        const auto c = static_cast<uint8_t>(ch);
        switch (c) {
        case '"': out += "\\\""; break;
        case '\\': out += "\\\\"; break;
        case '\n': out += "\\n"; break;
        case '\r': out += "\\r"; break;
        case '\t': out += "\\t"; break;
        default:
            if (c < 32) out += std::format("\\u{:04x}", c);
            else out.push_back(ch);
        }
    }
}

void json_quote(std::string& out, std::string_view s) {
    out.push_back('"');
    json_escape(out, s);
    out.push_back('"');
}

}  // namespace vitals
