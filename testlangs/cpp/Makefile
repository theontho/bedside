# vitals-cpp: C++23, libc/libc++ and the OS frameworks only.
#   make            release binary build/vitals-cpp
#   make debug      unoptimised binary with debug info, build/vitals-cpp-debug
#   make asan       sanitizer build of the binary, build/vitals-cpp-asan
#   make test       unit tests under ASan + UBSan
#   make check      test + short fuzz passes under the sanitizers
#   make -j8 ...    parallel builds work; header dependencies are tracked.
#
# Platform files: *_macos.cpp build on macOS only, *_linux.cpp on Linux only,
# *_windows.cpp on Windows only, *_none.cpp everywhere except Linux.

ifeq ($(OS),Windows_NT)
  CXX := zig c++
  EXE := .exe
  LDLIBS := -lws2_32 -liphlpapi -lpsapi -lntdll -lpowrprof -ladvapi32 -lbcrypt
  SKIP := %_linux.cpp %_macos.cpp %_none.cpp
  PLATFORM_DEFS := -DWIN32_LEAN_AND_MEAN -DNOMINMAX
  RELFLAGS ?= -O2 -g0 -s
  LTO ?=
  SANFLAGS := -O1 -g
  MKDIR_P = if not exist "$(subst /,\,$1)" mkdir "$(subst /,\,$1)"
  RM_BUILD = if exist build rmdir /s /q build
  STRIP_CMD =
else
  UNAME := $(shell uname -s)
  EXE :=
  ifeq ($(UNAME),Darwin)
    LDLIBS := -framework IOKit -framework CoreFoundation -lpthread
    SKIP := %_linux.cpp %_windows.cpp
  else
    LDLIBS := -ldl -lm -lpthread
    SKIP := %_macos.cpp %_none.cpp %_windows.cpp
  endif
  PLATFORM_DEFS := -D_GNU_SOURCE -D_DARWIN_C_SOURCE
  RELFLAGS ?= -O2 -g0
  # link-time optimisation for the release binary (compile and link)
  LTO ?= -flto
  SANFLAGS := -O1 -g -fsanitize=address,undefined -fno-omit-frame-pointer -fno-sanitize-recover=undefined
  MKDIR_P = mkdir -p $1
  RM_BUILD = rm -rf build
  STRIP_CMD = strip $@ 2>/dev/null || true
endif

WARN := -Wall -Wextra -Werror -Wshadow -Wpointer-arith -Wnon-virtual-dtor -Wno-unused-parameter
BASE := -std=c++23 $(PLATFORM_DEFS) $(WARN) -Isrc -MMD -MP
DBGFLAGS := -O0 -g

# fuzz-chunks seeds (make check skips it when absent)
FUZZ_DATA ?= $(HOME)/.local/state/vitals

SRC := $(filter-out $(SKIP),$(wildcard src/*.cpp))
OBJ := $(patsubst src/%.cpp,build/rel/%.o,$(SRC))
DBG_OBJ := $(patsubst src/%.cpp,build/dbg/%.o,$(SRC))
ASAN_OBJ := $(patsubst src/%.cpp,build/asan/%.o,$(SRC))
LIB_ASAN_OBJ := $(filter-out build/asan/main.o,$(ASAN_OBJ))
TEST_SRC := $(wildcard tests/*.cpp)
TEST_OBJ := $(patsubst tests/%.cpp,build/tests/%.o,$(TEST_SRC))

all: build/vitals-cpp$(EXE)

build/vitals-cpp$(EXE): $(OBJ)
	$(CXX) $(RELFLAGS) $(LTO) -o $@ $(OBJ) $(LDLIBS)
	$(STRIP_CMD)

debug: build/vitals-cpp-debug$(EXE)
build/vitals-cpp-debug$(EXE): $(DBG_OBJ)
	$(CXX) $(DBGFLAGS) -o $@ $(DBG_OBJ) $(LDLIBS)

asan: build/vitals-cpp-asan$(EXE)
build/vitals-cpp-asan$(EXE): $(ASAN_OBJ)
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
	$(call MKDIR_P,$@)

build/unit-tests$(EXE): $(TEST_OBJ) $(LIB_ASAN_OBJ)
	$(CXX) $(SANFLAGS) -o $@ $(TEST_OBJ) $(LIB_ASAN_OBJ) $(LDLIBS)

test: build/unit-tests$(EXE)
	./build/unit-tests$(EXE)

check: test build/vitals-cpp-asan$(EXE)
	./build/vitals-cpp-asan$(EXE) fuzz-wal -n 3000 --seed 1
	./build/vitals-cpp-asan$(EXE) fuzz-parsers -n 100000 --seed 1 2>/dev/null
	./build/vitals-cpp-asan$(EXE) fuzz-xz -n 20000 --seed 1
	@if [ -d "$(FUZZ_DATA)/raw" ]; then ./build/vitals-cpp-asan$(EXE) fuzz-chunks --from "$(FUZZ_DATA)" -n 5000 --seed 1; fi

clean:
	$(RM_BUILD)

-include $(OBJ:.o=.d) $(DBG_OBJ:.o=.d) $(ASAN_OBJ:.o=.d) $(TEST_OBJ:.o=.d)

.PHONY: all debug asan test check clean
