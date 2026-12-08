// Tiny unit-test harness: TEST(name) { CHECK(...); } in any test file
// registers itself; tests/main.m runs them all (built with ASan + UBSan).
#import "VTCommon.h"

#include <stdio.h>
#include <string.h>

typedef void (*VTTestFn)(void);
void VTTestRegister(const char *name, VTTestFn fn);
extern int VTTestFailures;

#define TEST(name)                                                             \
    static void test_##name(void);                                             \
    __attribute__((constructor)) static void register_##name(void) {           \
        VTTestRegister(#name, test_##name);                                    \
    }                                                                          \
    static void test_##name(void)

#define CHECK(cond)                                                            \
    do {                                                                       \
        if (!(cond)) {                                                         \
            fprintf(stderr, "  %s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond); \
            VTTestFailures++;                                                  \
        }                                                                      \
    } while (0)

#define CHECK_EQ(a, b)                                                         \
    do {                                                                       \
        long long a_ = (long long)(a), b_ = (long long)(b);                    \
        if (a_ != b_) {                                                        \
            fprintf(stderr, "  %s:%d: %s == %s failed: %lld != %lld\n", __FILE__, __LINE__, #a, #b, a_, b_); \
            VTTestFailures++;                                                  \
        }                                                                      \
    } while (0)

#define CHECK_STR(a, b)                                                        \
    do {                                                                       \
        NSString *a_ = (a), *b_ = (b);                                         \
        if (![a_ isEqualToString:b_]) {                                        \
            fprintf(stderr, "  %s:%d: \"%s\" != \"%s\"\n", __FILE__, __LINE__, a_.UTF8String, b_.UTF8String); \
            VTTestFailures++;                                                  \
        }                                                                      \
    } while (0)

// A fresh temp directory for a test (removed by VTTestRmtree).
NSString *VTTestTmpdir(const char *tag);
void VTTestRmtree(NSString *path);
