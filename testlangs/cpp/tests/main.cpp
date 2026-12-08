#include <cstdio>
#include <cstring>

#include "test.hpp"

namespace vt {
std::vector<Case>& registry() {
    static std::vector<Case> r;
    return r;
}
static int g_fail = 0;
void failed(const char* file, int line, const std::string& what) {
    std::fprintf(stderr, "  FAIL %s:%d: %s\n", file, line, what.c_str());
    g_fail++;
}
}  // namespace vt

// usage: unit-tests [substring]
int main(int argc, char** argv) {
    int ran = 0, bad = 0;
    for (auto& c : vt::registry()) {
        if (argc > 1 && !std::strstr(c.name, argv[1])) continue;
        int before = vt::g_fail;
        c.fn();
        ran++;
        if (vt::g_fail != before) {
            bad++;
            std::fprintf(stderr, "FAIL %s\n", c.name);
        }
    }
    std::printf("%d tests, %d failed\n", ran, bad);
    return bad ? 1 : 0;
}
