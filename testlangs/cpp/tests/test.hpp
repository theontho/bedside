// Tiny self-registering unit test framework (no third-party deps).
//   TEST(codec_roundtrip) { CHECK(x == y); CHECK_EQ(a, b); }
#pragma once

#include <format>
#include <functional>
#include <string>
#include <vector>

namespace vt {

struct Case {
    const char* name;
    void (*fn)();
};
std::vector<Case>& registry();
void failed(const char* file, int line, const std::string& what);
struct Reg {
    Reg(const char* n, void (*f)()) { registry().push_back({n, f}); }
};

}  // namespace vt

#define TEST(name)                                   \
    static void test_##name();                       \
    static vt::Reg reg_##name(#name, &test_##name); \
    static void test_##name()

#define CHECK(cond)                                                \
    do {                                                           \
        if (!(cond)) vt::failed(__FILE__, __LINE__, "CHECK(" #cond ")"); \
    } while (0)

#define CHECK_EQ(a, b)                                                                              \
    do {                                                                                            \
        const auto va_ = (a);                                                                      \
        const auto vb_ = (b);                                                                      \
        if (!(va_ == vb_)) vt::failed(__FILE__, __LINE__, std::format("{} == {}: {} vs {}", #a, #b, va_, vb_)); \
    } while (0)
