package xz

import (
	"bytes"
	"encoding/hex"
	"errors"
	"fmt"
	"math/rand/v2"
	"os/exec"
	"testing"
	"time"
)

// emptyXZ is `printf "" | xz --check=crc64`, used when no xz binary exists.
var emptyXZ, _ = hex.DecodeString("fd377a585a000004e6d6b446000000001cdf44211fb6f37d010000000004595a")

func findXZ() string {
	for _, p := range []string{"/opt/homebrew/bin/xz", "/usr/bin/xz", "/usr/local/bin/xz", "xz"} {
		if path, err := exec.LookPath(p); err == nil {
			return path
		}
	}
	return ""
}

func xzPath(t testing.TB) string {
	t.Helper()
	p := findXZ()
	if p == "" {
		t.Skip("xz binary not found")
	}
	return p
}

func compress(t testing.TB, data []byte, args ...string) []byte {
	t.Helper()
	cmd := exec.Command(xzPath(t), append([]string{"-c", "-T1"}, args...)...)
	cmd.Stdin = bytes.NewReader(data)
	var out, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &stderr
	if err := cmd.Run(); err != nil {
		t.Fatalf("xz %v: %v: %s", args, err, stderr.Bytes())
	}
	return out.Bytes()
}

func csvData(n int, seed uint64) []byte {
	r := rand.New(rand.NewPCG(seed, 1))
	var b bytes.Buffer
	ts := int64(1_700_000_000)
	for b.Len() < n {
		ts += int64(r.IntN(5) + 1)
		fmt.Fprintf(&b, "%d,host-%02d,cpu%d,%.2f,%d,%s\n", ts, r.IntN(8), r.IntN(16),
			r.Float64()*100, r.IntN(1<<20), []string{"ok", "warn", "crit"}[r.IntN(3)])
	}
	return b.Bytes()[:n]
}

func randomData(n int, seed uint64) []byte {
	r := rand.New(rand.NewPCG(seed, 2))
	b := make([]byte, n)
	for i := range b {
		b[i] = byte(r.Uint32())
	}
	return b
}

func roundTrip(t *testing.T, data []byte, args ...string) {
	t.Helper()
	got, err := Decode(compress(t, data, args...), len(data))
	if err != nil {
		t.Fatalf("xz %v (%d bytes): %v", args, len(data), err)
	}
	if !bytes.Equal(got, data) {
		t.Fatalf("xz %v (%d bytes): output mismatch (got %d bytes)", args, len(data), len(got))
	}
}

func TestRoundTripMatrix(t *testing.T) {
	inputs := map[string][]byte{
		"empty":   {},
		"byte":    {'x'},
		"csv-1k":  csvData(1000, 1),
		"csv-70k": csvData(70_000, 2),
		"rnd-70k": randomData(70_000, 3),
		"zeros":   make([]byte, 300_000),
	}
	for _, preset := range []string{"-0", "-6", "-9e"} {
		for _, check := range []string{"none", "crc32", "crc64", "sha256"} {
			for name, data := range inputs {
				t.Run(preset+"/"+check+"/"+name, func(t *testing.T) {
					roundTrip(t, data, preset, "--check="+check)
				})
			}
		}
	}
}

func TestRoundTripLarge(t *testing.T) {
	if testing.Short() {
		t.Skip("short")
	}
	csv, rnd := csvData(5<<20, 4), randomData(5<<20, 5)
	for _, preset := range []string{"-0", "-6", "-9e"} {
		t.Run(preset+"/csv", func(t *testing.T) { roundTrip(t, csv, preset) })
		t.Run(preset+"/random", func(t *testing.T) { roundTrip(t, rnd, preset, "--check=sha256") })
	}
	// Small dictionary exercises the distance bound against a 4 KiB window.
	t.Run("dict4k", func(t *testing.T) { roundTrip(t, csv, "--format=xz", "--lzma2=dict=4KiB") })
	// Small blocks give multi-block streams with sizes in the block headers.
	t.Run("blocks", func(t *testing.T) { roundTrip(t, csv[:1<<20], "--block-size=100KiB") })
}

func TestConcatAndPadding(t *testing.T) {
	a, b := csvData(20_000, 6), randomData(5_000, 7)
	xa, xb := compress(t, a), compress(t, b, "--check=crc32")
	want := append(append([]byte{}, a...), b...)
	for name, in := range map[string][]byte{
		"concat":       append(append([]byte{}, xa...), xb...),
		"padded":       append(append(append([]byte{}, xa...), make([]byte, 8)...), xb...),
		"trailing-pad": append(append(append([]byte{}, xa...), xb...), make([]byte, 4)...),
	} {
		got, err := Decode(in, len(want))
		if err != nil || !bytes.Equal(got, want) {
			t.Errorf("%s: err=%v equal=%v", name, err, bytes.Equal(got, want))
		}
	}
	for name, in := range map[string][]byte{
		"bad-pad":  append(append([]byte{}, xa...), 0, 0, 0),
		"garbage":  append(append([]byte{}, xa...), "junk"...),
		"empty":    {},
		"pad-only": make([]byte, 4),
	} {
		if _, err := Decode(in, 1<<20); err == nil {
			t.Errorf("%s: expected error", name)
		}
	}
}

func TestEmptyBuiltin(t *testing.T) {
	got, err := Decode(emptyXZ, 0)
	if err != nil || len(got) != 0 {
		t.Fatalf("got %q, %v", got, err)
	}
}

func TestErrors(t *testing.T) {
	data := csvData(100_000, 8)
	if _, err := Decode(compress(t, data), len(data)-1); !errors.Is(err, ErrTooLarge) {
		t.Errorf("limit: got %v, want ErrTooLarge", err)
	}
	if _, err := Decode(compress(t, data, "--block-size=10KiB"), 50_000); !errors.Is(err, ErrTooLarge) {
		t.Errorf("limit with sizes in headers: got %v, want ErrTooLarge", err)
	}
	for _, args := range [][]string{{"--x86", "--lzma2"}, {"--delta=dist=4", "--lzma2"}} {
		if _, err := Decode(compress(t, data, args...), len(data)); !errors.Is(err, ErrUnsupported) {
			t.Errorf("%v: got %v, want ErrUnsupported", args, err)
		}
	}
	if _, err := Decode(compress(t, data, "--format=lzma"), len(data)); err == nil {
		t.Error("lzma-alone format: expected error")
	}
	x := compress(t, data)
	for i := 1; i < len(x); i += max(1, len(x)/50) {
		if _, err := Decode(x[:i], len(data)); err == nil {
			t.Fatalf("truncated to %d: expected error", i)
		}
	}
}

// mutate applies one random bit flip, truncation, insertion or byte overwrite.
func mutate(r *rand.Rand, in []byte) []byte {
	b := append([]byte{}, in...)
	if len(b) == 0 {
		return []byte{byte(r.Uint32())}
	}
	for n := 1 + r.IntN(3); n > 0; n-- {
		i := r.IntN(len(b))
		switch r.IntN(4) {
		case 0:
			b[i] ^= 1 << r.IntN(8)
		case 1:
			b = b[:i]
		case 2:
			b = append(b[:i], append([]byte{byte(r.Uint32())}, b[i:]...)...)
		case 3:
			b[i] = byte(r.Uint32())
		}
		if len(b) == 0 {
			break
		}
	}
	return b
}

func mutationSeeds(t testing.TB) [][]byte {
	small := csvData(3000, 9)
	return [][]byte{
		compress(t, small, "-0"),
		compress(t, small, "-6", "--check=crc32"),
		compress(t, small, "-9e", "--check=none"),
		compress(t, randomData(1500, 10), "--check=sha256"),
		compress(t, small, "--lzma2=dict=4KiB", "--block-size=1KiB"),
		compress(t, []byte("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaabaaaaaa"), "--check=none"),
		emptyXZ,
	}
}

func TestMutations(t *testing.T) {
	seeds := mutationSeeds(t)
	r := rand.New(rand.NewPCG(42, 42))
	start, accepted := time.Now(), 0
	for i := 0; i < 20_000; i++ {
		in := mutate(r, seeds[i%len(seeds)])
		if _, err := Decode(in, 1<<20); err == nil {
			accepted++ // e.g. flips in a check=none payload literal
		}
	}
	t.Logf("20000 mutations in %v, %d still decoded", time.Since(start), accepted)
}

func FuzzDecode(f *testing.F) {
	f.Add(emptyXZ)
	if findXZ() != "" {
		for _, s := range mutationSeeds(f) {
			f.Add(s)
		}
	}
	f.Fuzz(func(t *testing.T, in []byte) {
		out, err := Decode(in, 1<<20)
		if err == nil && len(out) > 1<<20 {
			t.Fatalf("output %d exceeds limit", len(out))
		}
		// The container CRCs stop most mutations early, so also feed the
		// bytes after a stream and block header straight to the LZMA2 decoder.
		if len(in) > 12 {
			if hdr := 12 + (int(in[12])+1)*4; hdr < len(in) {
				out, _, err = decodeLZMA2(in[hdr:], nil, 1<<20, 20)
				if err == nil && len(out) > 1<<20 {
					t.Fatalf("LZMA2 output %d exceeds limit", len(out))
				}
			}
		}
	})
}

func BenchmarkDecode5MB(b *testing.B) {
	data := csvData(5<<20, 4)
	x := compress(b, data, "-6")
	b.SetBytes(int64(len(data)))
	b.ResetTimer()
	for range b.N {
		if _, err := Decode(x, len(data)); err != nil {
			b.Fatal(err)
		}
	}
}
