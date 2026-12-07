//go:build darwin

package collect

import (
	"fmt"
	"os"
	"strconv"
	"testing"
	"time"

	"vitals/internal/codec"
	"vitals/internal/series"
)

// TestSampleDump samples a few times 2 s apart and prints Info and every
// series (VITALS_SAMPLES=N changes the count).
func TestSampleDump(t *testing.T) {
	n := 3
	if v, err := strconv.Atoi(os.Getenv("VITALS_SAMPLES")); err == nil {
		n = v
	}
	reg := series.NewRegistry()
	c, err := New(reg)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	pause := 2 * time.Second
	if v, err := strconv.Atoi(os.Getenv("VITALS_SLEEP_MS")); err == nil {
		pause = time.Duration(v) * time.Millisecond
	}
	var s series.Sample
	sawProcs := false
	for i := 0; i < n; i++ {
		if i > 0 {
			time.Sleep(pause)
		}
		s.Reset(reg.Count(), time.Now().Unix())
		if err := c.Sample(&s); err != nil {
			t.Fatal(err)
		}
		if id, ok := reg.Find("procs"); ok && s.Get(id) > 0 {
			sawProcs = true
		}
	}
	if !sawProcs {
		t.Error("procs never sampled")
	}
	var b codec.Buf
	c.Info(&b)
	if testing.Verbose() {
		fmt.Print(string(b.B))
		for i, sr := range reg.List {
			v := s.Get(uint32(i))
			if v == series.Missing {
				fmt.Printf("%s=-  ", sr.Name)
			} else {
				fmt.Printf("%s=%d/%d  ", sr.Name, v, sr.Scale)
			}
		}
		fmt.Println()
	}
	if s.Get(0) == series.Missing {
		t.Error("cpu missing")
	}
}

func TestIflist2Garbage(t *testing.T) {
	_ = parseIflist2([]byte{1, 0, 0, 0, 0xff, 0xff})
	_ = parseIflist2(make([]byte, 200))
}

func TestMacUtf8Prefix(t *testing.T) {
	if macUtf8Prefix("ab", 5) != "ab" || macUtf8Prefix("aé", 2) != "a" || macUtf8Prefix("aéb", 3) != "aé" {
		t.Fatal("utf8 prefix")
	}
}
