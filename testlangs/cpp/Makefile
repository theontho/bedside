# vitals-cpp: C++23, libc/libc++ and the OS frameworks only.
#   make            release binary build/vitals-cpp
#   make debug      unoptimised binary with debug info, build/vitals-cpp-debug
#   make asan       sanitizer build of the binary, build/vitals-cpp-asan
#   make test       unit tests under ASan + UBSan
#   make check      test + short fuzz passes under the sanitizers
#   make -j8 ...    parallel builds work; header dependencies are tracked.
#
# Platform files: *_macos.cpp build on macOS only, *_linux.cpp on Linux only,
# *_none.cpp everywhere except Linux.

UNAME := $(shell uname -s)
ifeq ($(UNAME),Darwin)
  LDLIBS := -framework IOKit -framework CoreFoundation -lpthread
  SKIP := %_linux.cpp
else
  LDLIBS := -ldl -lm -lpthread
  SKIP := %_macos.cpp %_none.cpp
endif

WARN := -Wall -Wextra -Werror -Wshadow -Wpointer-arith -Wnon-virtual-dtor -Wno-unused-parameter
BASE := -std=c++23 -D_GNU_SOURCE -D_DARWIN_C_SOURCE $(WARN) -Isrc -MMD -MP
RELFLAGS ?= -O2 -g0
# link-time optimisation for the release binary (compile and link)
LTO ?= -flto
DBGFLAGS := -O0 -g
SANFLAGS := -O1 -g -fsanitize=address,undefined -fno-omit-frame-pointer -fno-sanitize-recover=undefined

# fuzz-chunks seeds (make check skips it when absent)
FUZZ_DATA ?= $(HOME)/.local/state/vitals

SRC := $(filter-out $(SKIP),$(wildcard src/*.cpp))
OBJ := $(patsubst src/%.cpp,build/rel/%.o,$(SRC))
DBG_OBJ := $(patsubst src/%.cpp,build/dbg/%.o,$(SRC))
ASAN_OBJ := $(patsubst src/%.cpp,build/asan/%.o,$(SRC))
LIB_ASAN_OBJ := $(filter-out build/asan/main.o,$(ASAN_OBJ))
TEST_SRC := $(wildcard tests/*.cpp)
TEST_OBJ := $(patsubst tests/%.cpp,build/tests/%.o,$(TEST_SRC))

all: build/vitals-cpp

build/vitals-cpp: $(OBJ)
	$(CXX) $(RELFLAGS) $(LTO) -o $@ $(OBJ) $(LDLIBS)
	strip $@ 2>/dev/null || true

debug: build/vitals-cpp-debug
build/vitals-cpp-debug: $(DBG_OBJ)
	$(CXX) $(DBGFLAGS) -o $@ $(DBG_OBJ) $(LDLIBS)

asan: build/vitals-cpp-asan
build/vitals-cpp-asan: $(ASAN_OBJ)
	$(CXX) $(SANFLAGS) -o $@ $(ASAN_OBJ) $(LDLIBS)

build/rel/%.o: src/%.cpp | build/rel
	$(CXX) $(BASE) $(RELFLAGS) $(LTO) -c -o $@ $<
build/dbg/%.o: src/%.cpp | build/dbg
	$(CXX) $(BASE) $(DBGFLAGS) -c -o $@ $<
build/asan/%.o: src/%.cpp | build/asan
	$(CXX) $(BASE) $(SANFLAGS) -c -o $@ $<
build/tests/%.o: tests/%.cpp | build/tests
	$(CXX) $(BASE) $(SANFLAGS) -c -o $@ $<

build/rel build/dbg build/asan build/tests:
	mkdir -p $@

build/unit-tests: $(TEST_OBJ) $(LIB_ASAN_OBJ)
	$(CXX) $(SANFLAGS) -o $@ $(TEST_OBJ) $(LIB_ASAN_OBJ) $(LDLIBS)

test: build/unit-tests
	./build/unit-tests

check: test build/vitals-cpp-asan
	./build/vitals-cpp-asan fuzz-wal -n 3000 --seed 1
	./build/vitals-cpp-asan fuzz-parsers -n 100000 --seed 1 2>/dev/null
	./build/vitals-cpp-asan fuzz-xz -n 20000 --seed 1
	@if [ -d "$(FUZZ_DATA)/raw" ]; then ./build/vitals-cpp-asan fuzz-chunks --from "$(FUZZ_DATA)" -n 5000 --seed 1; fi

clean:
	rm -rf build

-include $(OBJ:.o=.d) $(DBG_OBJ:.o=.d) $(ASAN_OBJ:.o=.d) $(TEST_OBJ:.o=.d)

.PHONY: all debug asan test check clean
