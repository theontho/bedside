# vitals-c: plain C17, libc and the OS frameworks only.
#   make            release binary build/vitals-c
#   make test       unit tests under ASan + UBSan
#   make asan       sanitizer build of the binary (build/vitals-c-asan)
#   make check      test + a short fuzz pass under the sanitizers

ifeq ($(OS),Windows_NT)
  CC ?= zig cc
  EXE := .exe
  LDLIBS := -lws2_32 -liphlpapi -lpsapi -lpowrprof -lntdll -lm -lpthread
  LTO ?=
else
  UNAME := $(shell uname -s)
  EXE :=
  ifeq ($(UNAME),Darwin)
    CC ?= clang
    LDLIBS := -framework IOKit -framework CoreFoundation -lpthread
  else
    CC ?= cc
    LDLIBS := -ldl -lm -lpthread
  endif
  LTO ?= -flto
endif

WARN := -Wall -Wextra -Werror -Wshadow -Wpointer-arith -Wstrict-prototypes -Wmissing-prototypes \
        -Wno-unused-parameter
BASE := -std=c17 -D_GNU_SOURCE -D_DARWIN_C_SOURCE $(WARN) -Isrc
CFLAGS ?= -O2 -g0
SANFLAGS := -O1 -g -fsanitize=address,undefined -fno-omit-frame-pointer -fno-sanitize-recover=undefined

SRC := $(wildcard src/*.c)
OBJ := $(patsubst src/%.c,build/obj/%.o,$(SRC))
ASAN_OBJ := $(patsubst src/%.c,build/asan/%.o,$(SRC))
LIB_ASAN_OBJ := $(filter-out build/asan/main.o,$(ASAN_OBJ))
TEST_SRC := $(wildcard tests/*.c)

all: build/vitals-c$(EXE)

build/vitals-c$(EXE): $(OBJ)
	$(CC) $(CFLAGS) $(LTO) -o $@ $(OBJ) $(LDLIBS)
	strip $@ 2>/dev/null || true

build/obj/%.o: src/%.c $(wildcard src/*.h) | build/obj
	$(CC) $(BASE) $(CFLAGS) $(LTO) -c -o $@ $<

build/asan/%.o: src/%.c $(wildcard src/*.h) | build/asan
	$(CC) $(BASE) $(SANFLAGS) -c -o $@ $<

build/obj build/asan:
	mkdir -p $@

asan: build/vitals-c-asan
build/vitals-c-asan: $(ASAN_OBJ)
	$(CC) $(SANFLAGS) -o $@ $(ASAN_OBJ) $(LDLIBS)

build/unit-tests: $(TEST_SRC) $(LIB_ASAN_OBJ) $(wildcard src/*.h)
	$(CC) $(BASE) $(SANFLAGS) -o $@ $(TEST_SRC) $(LIB_ASAN_OBJ) $(LDLIBS)

test: build/unit-tests
	./build/unit-tests

# differential check of src/zigfmt.c against the old trial-loop formatter
build/zigfmt-diff: tests/zigfmt-diff.c tests/zigfmt_ref.h $(filter-out build/obj/main.o,$(OBJ)) $(wildcard src/*.h)
	$(CC) $(BASE) $(CFLAGS) $(LTO) -DZIGFMT_DIFF_MAIN -o $@ tests/zigfmt-diff.c $(filter-out build/obj/main.o,$(OBJ)) $(LDLIBS)

zigfmt-diff: build/zigfmt-diff
	./build/zigfmt-diff -n $(or $(N),2000000)

check: test build/vitals-c-asan
	./build/vitals-c-asan fuzz-wal -n 3000 --seed 1

clean:
	rm -rf build

.PHONY: all asan test check clean zigfmt-diff
