# vitals-objc: Objective-C with ARC and Foundation.
#   make            release binary build/vitals-objc
#   make debug      unoptimized build/vitals-objc-debug
#   make test       unit tests under ASan + UBSan
#   make asan       sanitizer build of the binary (build/vitals-objc-asan)
#   make check      test + a short fuzz pass under the sanitizers
#   make mrr        manual retain/release build of the storage core (for comparison)
#
# Sources: src/*.m everywhere, src/mac/*.m on macOS, src/linux/*.m on Linux
# (and src/linux/VTLinuxParse.m on macOS too).
# On Linux Foundation is GNUstep Base on libobjc2, built user-level under
# $(GNUSTEP) (see README.md); the binary finds them through an $ORIGIN rpath.

UNAME := $(shell uname -s)
CC := clang
ifeq ($(UNAME),Darwin)
  PLAT := mac
  OBJCRT :=
  LDLIBS := -framework Foundation -framework IOKit -framework CoreFoundation
  STRIP := strip -x
else
  PLAT := linux
  GNUSTEP ?= $(HOME)/.local/opt/gnustep
  OBJCRT := -fobjc-runtime=gnustep-2.2 -fblocks -isystem $(GNUSTEP)/include -DGNUSTEP -DGNUSTEP_BASE_LIBRARY=1 \
            -DGNU_RUNTIME=1 -D_NATIVE_OBJC_EXCEPTIONS -fexceptions -fobjc-exceptions
  LIBDIR ?= $(GNUSTEP)/lib
  RPATH ?= -Wl,-rpath,'$$ORIGIN/../lib/vitals-objc' -Wl,-rpath,$(LIBDIR)
  LDLIBS := -L$(LIBDIR) $(RPATH) -lgnustep-base -lobjc -ldl -lm -lpthread
  STRIP := strip
endif

WARN := -Wall -Wextra -Werror -Wshadow -Wpointer-arith -Wno-unused-parameter -Wno-missing-field-initializers \
        -Wstrict-prototypes -Wno-gnu-zero-variadic-macro-arguments -Wno-nullability-completeness -Wno-nullability-inferred-on-nested-type -Wno-nullability-completeness-on-arrays
BASE := -fobjc-arc -std=gnu17 -D_GNU_SOURCE -D_DARWIN_C_SOURCE $(OBJCRT) $(WARN) -Isrc
OPT ?= -O2 -g0
# link-time optimisation for the release binary (compile and link)
LTO ?= -flto
DBG := -O0 -g
SANFLAGS := -O1 -g -fsanitize=address,undefined -fno-omit-frame-pointer -fno-sanitize-recover=undefined

SRC := $(wildcard src/*.m) $(wildcard src/$(PLAT)/*.m)
ifeq ($(PLAT),mac)
  # the portable /proc-style parsers: the job tracker (VTJobsTracker.m) uses them on macOS too
  SRC += src/linux/VTLinuxParse.m
endif
HDR := $(wildcard src/*.h) $(wildcard src/$(PLAT)/*.h) ../c/src/zigfmt.h ../c/src/zigfmt.c ../c/src/crc32.h ../c/src/crc32.c
OBJ := $(patsubst src/%.m,build/obj/%.o,$(SRC))
DOBJ := $(patsubst src/%.m,build/dbg/%.o,$(SRC))
AOBJ := $(patsubst src/%.m,build/asan/%.o,$(SRC))
LIB_AOBJ := $(filter-out build/asan/main.o,$(AOBJ))
TEST_SRC := $(wildcard tests/*.m)

all: build/vitals-objc

build/vitals-objc: $(OBJ)
	$(CC) $(OPT) $(LTO) -fobjc-arc -o $@ $(OBJ) $(LDLIBS)
	$(STRIP) $@ 2>/dev/null || true

build/obj/%.o: src/%.m $(HDR)
	@mkdir -p $(dir $@)
	$(CC) $(BASE) $(OPT) $(LTO) -c -o $@ $<

debug: build/vitals-objc-debug
build/vitals-objc-debug: $(DOBJ)
	$(CC) $(DBG) -fobjc-arc -o $@ $(DOBJ) $(LDLIBS)

build/dbg/%.o: src/%.m $(HDR)
	@mkdir -p $(dir $@)
	$(CC) $(BASE) $(DBG) -c -o $@ $<

build/asan/%.o: src/%.m $(HDR)
	@mkdir -p $(dir $@)
	$(CC) $(BASE) $(SANFLAGS) -c -o $@ $<

asan: build/vitals-objc-asan
build/vitals-objc-asan: $(AOBJ)
	$(CC) $(SANFLAGS) -fobjc-arc -o $@ $(AOBJ) $(LDLIBS)

build/unit-tests: $(TEST_SRC) $(LIB_AOBJ) $(HDR) $(wildcard tests/*.h)
	$(CC) $(BASE) -Itests $(SANFLAGS) -o $@ $(TEST_SRC) $(LIB_AOBJ) $(LDLIBS)

test: build/unit-tests
	./build/unit-tests

check: test build/vitals-objc-asan
	./build/vitals-objc-asan fuzz-wal -n 3000 --seed 1

# Syntax-check every source without linking (useful while modules land).
syntax:
	@for f in $(SRC); do $(CC) $(BASE) -fsyntax-only $$f || exit 1; done

clean:
	rm -rf build

.PHONY: all debug asan test check syntax clean
