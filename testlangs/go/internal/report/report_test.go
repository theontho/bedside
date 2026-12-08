package report

import (
	"encoding/hex"
	"errors"
	"testing"

	"vitals/internal/codec"
	"vitals/internal/config"
	"vitals/internal/proto"
	"vitals/internal/sys"
)

func TestJobRowsCorrupt(t *testing.T) {
	// Zig regression: an array or scalar J reply panicked
	for _, text := range []string{"[1,2]", "3", `"x"`, "null", "{", ""} {
		if _, err := jobRows([]byte(text), ""); !errors.Is(err, codec.ErrCorrupt) {
			t.Fatal(text, err)
		}
	}
	rows, err := jobRows([]byte(`{"live":[],"done":[{"lease":"L1","label":"b","wall":10,"e_wh":2},3,[]]}`), "")
	if err != nil || len(rows) != 1 || rows[0].key != "b" {
		t.Fatal(rows, err)
	}
	if _, err := jobRows([]byte(`{"live":5,"done":{}}`), "label"); err != nil {
		t.Fatal(err)
	}
}

func TestFileModeHugeSince(t *testing.T) {
	// Zig regression: export --since 999999999999d without a daemon
	// allocated ~22 GB
	cfg := config.Default()
	cfg.DataDir = t.TempDir()
	src := &Source{cfg: cfg}
	now := sys.Now()
	startRaw := now - 999999999999*86400
	step := pickStep(1, now-startRaw, 200_000)
	if _, err := src.Query([]string{"cpu"}, startRaw-startRaw%int64(step), now, step); !errors.Is(err, proto.ErrBadRange) {
		t.Fatal(err)
	}
	f, err := src.Query([]string{"cpu"}, now-3600, now, 60)
	if err != nil || f.Nb != 60 {
		t.Fatal(err)
	}
}

func unhex(s string) []byte {
	b, err := hex.DecodeString(s)
	if err != nil {
		panic(err)
	}
	return b
}

func TestXzVerifiedLikeZig(t *testing.T) {
	// the test vectors of Zig's import.zig "xz: block checks, index and
	// footer are verified; any cut is an error"
	text := "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n"
	all := [][]byte{
		unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a"),
		unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a"),
		unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a"),
		unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a"),
		unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a"),
	}
	for xi, x := range all {
		if got, err := xzText(x); err != nil || string(got) != text {
			t.Fatal(xi, err)
		}
		// bytes after the footer are ignored
		if got, err := xzText(append(append([]byte{}, x...), "\x00\x00\x00\x00junk"...)); err != nil || string(got) != text {
			t.Fatal(xi, "trailing", err)
		}
		for n := 0; n < len(x); n++ {
			if _, err := xzText(x[:n]); err == nil {
				t.Fatal(xi, "cut at", n, "decoded")
			}
		}
		for i := 12; i < len(x); i++ {
			bad := append([]byte{}, x...)
			bad[i] ^= 0x10
			got, err := xzText(bad)
			if err == nil && string(got) != text && xi != 3 {
				t.Fatal(xi, "flip at", i, "decoded wrong text")
			}
			if err != nil && err.Error() != "ReadFailed" {
				t.Fatal(xi, i, err)
			}
		}
	}
	for _, c := range []struct {
		in   []byte
		want string
	}{{[]byte("not xz at all"), "NotXzStream"}, {all[0][:8], "EndOfStream"}} {
		if _, err := xzText(c.in); err == nil || err.Error() != c.want {
			t.Fatal(c.want, err)
		}
	}
	hb := append([]byte{}, all[0]...)
	hb[7] = 4
	if _, err := xzText(hb); err == nil || err.Error() != "WrongChecksum" {
		t.Fatal(err)
	}
}
