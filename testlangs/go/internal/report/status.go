package report

import (
	"errors"
	"strings"
	"time"

	"vitals/internal/codec"
	"vitals/internal/config"
	"vitals/internal/proto"
	"vitals/internal/store"
	"vitals/internal/sys"
)

var errSyntax = errors.New("SyntaxError")

type tierUse struct {
	files            int
	bytes, fullBytes int64
	oldest, newest   int64
	fullFiles        int
}

func useOf(root string, t store.Tier, now int64) tierUse {
	dir := store.TierDir(root, t.Name)
	starts := store.ListChunks(dir)
	u := tierUse{files: len(starts)}
	for i, s := range starts {
		size := max(sys.FileSize(store.ChunkPath(dir, s)), 0)
		u.bytes += size
		if i == 0 {
			u.oldest = s
		}
		u.newest = s
		if s+int64(t.ChunkSecs) <= now && i > 0 {
			u.fullBytes += size
			u.fullFiles++
		}
	}
	return u
}

// Status prints daemon and storage status.
func Status(cfg *config.Config) error {
	out := sys.NewOut()
	defer out.Flush()
	now := sys.Now()
	if c, err := proto.Dial(cfg.Socket); err == nil {
		cn := proto.NewConn(c)
		info := []byte{}
		if cn.Send(proto.SimpleReq(proto.ReqInfo)) == nil {
			if b, err := cn.Await(proto.RespInfo, 3*time.Second); err == nil {
				info = b
			}
		}
		cn.Close()
		out.Printf("daemon     running (%s)\n", cfg.Socket)
		for _, line := range strings.Split(string(info), "\n") {
			if line != "" {
				out.Printf("  %s\n", line)
			}
		}
	} else {
		out.Printf("daemon     not running (no answer on %s)\n", cfg.Socket)
	}
	out.Printf("data       %s\n", cfg.DataDir)
	if w := sys.FileSize(cfg.DataDir + "/wal"); w >= 0 {
		out.Printf("wal        %s\n", sys.HumanBytes(float64(w)))
	}
	projected := 0.0
	out.Write(sys.PadL("tier", 6) + " " + sys.PadR("files", 6) + " " + sys.PadR("size", 11) + " " + sys.PadR("per day", 12) + " " + sys.PadR("oldest", 17) + "  retention\n")
	for _, t := range cfg.Tiers.All() {
		u := useOf(cfg.DataDir, t, now)
		perDay := 0.0
		if u.fullFiles > 0 {
			perDay = float64(u.fullBytes) / float64(u.fullFiles) * 86400.0 / float64(t.ChunkSecs)
		}
		retDays := store.FloorDiv(t.Retention, 86400)
		projected += perDay * float64(retDays)
		pd := "-"
		if u.fullFiles > 0 {
			pd = sys.HumanBytes(perDay)
		}
		oldest := "-"
		if u.files > 0 {
			oldest = sys.FmtLocal(u.oldest)
		}
		out.Write(sys.PadL(t.Name, 6) + " " + sys.PadR(sys.Itoa(int64(u.files)), 6) + " " + sys.PadR(sys.HumanBytes(float64(u.bytes)), 11) + " " + sys.PadR(pd, 12) + " " + sys.PadR(oldest, 17) + "  " + sys.Itoa(retDays) + "d\n")
	}
	out.Printf("full-retention projection: %s (from complete chunks so far)\n", sys.HumanBytes(projected))
	jdir := cfg.DataDir + "/jobs"
	var jbytes int64
	jfiles := 0
	for _, name := range sys.ListDir(jdir) {
		jbytes += max(sys.FileSize(jdir+"/"+name), 0)
		jfiles++
	}
	if jfiles > 0 {
		out.Printf("jobs       %d files, %s\n", jfiles, sys.HumanBytes(float64(jbytes)))
	}
	return nil
}

// Fsck verifies every chunk file; returns the number of bad files.
func Fsck(cfg *config.Config) int {
	out := sys.NewOut()
	defer out.Flush()
	bad, total := 0, 0
	var u []uint64
	var cols []int64
	for _, t := range cfg.Tiers.All() {
		dir := store.TierDir(cfg.DataDir, t.Name)
		starts := store.ListChunks(dir)
		nseries := 0
		for _, s := range starts {
			total++
			data, err := store.ReadChunk(dir, s)
			if err != nil {
				out.Printf("%s/%d.vch: unreadable\n", dir, s)
				bad++
				continue
			}
			ok := func() bool {
				cr, err := store.OpenChunk(data)
				if err != nil {
					return false
				}
				if cr.Start != s || cr.Interval != t.Interval || cr.Slots != t.Slots() {
					out.Printf("%s/%d.vch: header does not match tier (interval %d, slots %d)\n", dir, s, cr.Interval, cr.Slots)
				}
				for {
					e, err := cr.Next()
					if err != nil {
						return false
					}
					if e == nil {
						break
					}
					n := int(cr.Slots) * e.Ncols
					if cap(cols) < n {
						cols = make([]int64, n)
					}
					outs := make([][]int64, e.Ncols)
					for k := range outs {
						outs[k] = cols[k*int(cr.Slots) : (k+1)*int(cr.Slots)]
					}
					if u, err = store.DecodeEntry(e, outs, u); err != nil {
						return false
					}
					nseries++
				}
				return cr.Seen == cr.Nseries
			}()
			if !ok {
				out.Printf("%s/%d.vch: CORRUPT\n", dir, s)
				bad++
			}
		}
		out.Printf("%s %d chunks, %d series columns checked\n", sys.PadL(t.Name, 4), len(starts), nseries)
	}
	out.Printf("%d of %d chunk files OK\n", total-bad, total)
	return bad
}

// ChunkStats prints the per-series encoded size of one chunk file.
func ChunkStats(path string) error {
	data, err := sys.ReadFileMax(path, 256<<20)
	if err != nil {
		return err
	}
	cr, err := store.OpenChunk(data)
	if err != nil {
		return err
	}
	out := sys.NewOut()
	defer out.Flush()
	col := make([]int64, int(cr.Slots)*4)
	var u []uint64
	total := 0
	for {
		e, err := cr.Next()
		if err != nil {
			return err
		}
		if e == nil {
			break
		}
		outs := make([][]int64, e.Ncols)
		for k := range outs {
			outs[k] = col[k*int(cr.Slots) : (k+1)*int(cr.Slots)]
		}
		if u, err = store.DecodeEntry(e, outs, u); err != nil {
			return err
		}
		present, runs := 0, 0
		prev := codec.Missing
		for _, v := range outs[0] {
			if v != codec.Missing {
				present++
			}
			if v != prev {
				runs++
			}
			prev = v
		}
		mode := 0
		if len(e.Body) > 0 {
			mode = int(e.Body[0])
		}
		out.Printf("%s %s B  %s present  %s changes  %s bits/value  mode %d\n", sys.PadL(string(e.Name), 20), sys.PadR(sys.Itoa(int64(len(e.Body))), 6), sys.PadR(sys.Itoa(int64(present)), 5), sys.PadR(sys.Itoa(int64(runs)), 5), sys.ZF(float64(len(e.Body)*8)/float64(max(present, 1)), 2), mode)
		total += len(e.Body)
	}
	out.Printf("total %d B of %d (header+names %d)\n", total, len(data), len(data)-total)
	return nil
}
