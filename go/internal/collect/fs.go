package collect

// Filesystem space: fs.<label>.used and fs.<label>.size in MiB, where used =
// size - available-to-users (so used + free = size, as df users expect on
// btrfs, ZFS and APFS where "free" is shared).
//
// Only local, persistent filesystems of at least 1 GiB are listed, and each
// device (Linux), ZFS pool or APFS container (macOS) appears once, under its
// shortest mount point. Labels: "/" -> "root", otherwise the last path
// component (sanitised); a ZFS pool is labelled with the pool name. When two
// filesystems would share a label (/mnt/a/data and /mnt/b/data), both take
// more of their path ("a-data", "b-data"); a label, once given to a
// filesystem, is kept while the daemon runs.
//
// The mount table and statfs are refreshed every 30 s; between refreshes the
// cached values are written every sample so live views always have them.

import (
	"strconv"
	"strings"

	"vitals/internal/codec"
	"vitals/internal/series"
)

const (
	fsMax       = 32
	fsRefreshNs = 30_000_000_000
	fsMinSize   = 1 << 30
	fsLabelMax  = 80 // Zig's label buffer; kept so series names match
)

type fsEntry struct {
	label, mount, key, devs string
	usedID, sizeID          uint32
	usedMib, sizeMib        int64
	hasVals                 bool
	seen                    bool
}

// fsMnt is one mounted filesystem as listed by the OS.
type fsMnt struct {
	key   string
	mount string
	zfs   bool // key is a ZFS pool name
	size  uint64
	avail uint64
	used  uint64 // size - free (for ZFS summing)
}

// Fs reports filesystem space.
type Fs struct {
	entries []fsEntry
	lastNs  uint64
}

// Sample refreshes the mount table when due (every 30 s) and writes the
// cached fs.<label>.used/size values into s.
func (f *Fs) Sample(reg *series.Registry, s *series.Sample, nowNs uint64) {
	if f.lastNs == 0 || nowNs-f.lastNs >= fsRefreshNs {
		f.lastNs = nowNs
		f.refresh(reg, fsList())
	}
	for i := range f.entries {
		e := &f.entries[i]
		if !e.seen || !e.hasVals {
			continue
		}
		s.Set(e.usedID, e.usedMib)
		s.Set(e.sizeID, e.sizeMib)
	}
}

// Info appends fs.<label>=<mount> and fs.<label>.dev=<devs> lines.
func (f *Fs) Info(b *codec.Buf) {
	for i := range f.entries {
		e := &f.entries[i]
		if !e.seen {
			continue
		}
		b.String("fs." + e.label + "=" + e.mount + "\n")
		if e.devs != "" {
			b.String("fs." + e.label + ".dev=" + e.devs + "\n")
		}
	}
}

func (f *Fs) refresh(reg *series.Registry, mnts []fsMnt) {
	for i := range f.entries {
		f.entries[i].seen = false
	}
	for _, pk := range fsPickAll(mnts) {
		e := f.find(pk.key)
		if e == nil {
			if len(f.entries) == fsMax {
				continue
			}
			// a label taken by an earlier filesystem (one that went away or
			// was relabelled) gets a numeric suffix
			label := pk.label
			for k := 2; f.labelUsed(label); k++ {
				label = fsSuffixed(pk.label, k)
			}
			f.entries = append(f.entries, fsEntry{key: pk.key, label: label})
			e = &f.entries[len(f.entries)-1]
			e.usedID = reg.Add("fs."+label+".used", 1)
			e.sizeID = reg.Add("fs."+label+".size", 1)
			e.devs = fsDevs(pk.key, pk.zfs)
		}
		e.mount = pk.mount
		e.seen = true
		e.hasVals = true
		e.sizeMib = int64(pk.size >> 20)
		e.usedMib = int64(satSubU(pk.size, pk.avail) >> 20)
	}
}

func satSubU(a, b uint64) uint64 {
	if b > a {
		return 0
	}
	return a - b
}

func (f *Fs) labelUsed(label string) bool {
	for i := range f.entries {
		if f.entries[i].label == label {
			return true
		}
	}
	return false
}

func (f *Fs) find(key string) *fsEntry {
	for i := range f.entries {
		if f.entries[i].key == key {
			return &f.entries[i]
		}
	}
	return nil
}

type fsPick struct {
	key, mount  string
	zfs         bool
	size, avail uint64
	label       string
}

// fsPickAll makes one pick per key (device, ZFS pool, APFS container): its
// size, its shortest mount, and a label unique among the picks.
func fsPickAll(mnts []fsMnt) []fsPick {
	var out []fsPick
	for i, m := range mnts {
		done := false
		for _, p := range mnts[:i] {
			if p.key == m.key {
				done = true
			}
		}
		if done {
			continue
		}
		size, avail, mount := m.size, m.avail, m.mount
		if m.zfs {
			// pool: size = avail + sum of used over its mounted datasets
			var used uint64
			avail = ^uint64(0)
			for _, o := range mnts[i:] {
				if o.key == m.key {
					used += o.used
					avail = min(avail, o.avail)
					if len(o.mount) < len(mount) {
						mount = o.mount
					}
				}
			}
			size = used + avail
		} else {
			for _, o := range mnts[i:] {
				if o.key == m.key && len(o.mount) < len(mount) {
					mount = o.mount
				}
			}
		}
		if size < fsMinSize || len(out) == fsMax {
			continue
		}
		p := fsPick{key: m.key, mount: mount, zfs: m.zfs, size: size, avail: avail}
		if m.zfs {
			p.label = fsSanitize(m.key)
		} else {
			p.label = fsLabelFor(mount, 1)
		}
		out = append(out, p)
	}
	fsUniqueLabels(out)
	return out
}

// fsUniqueLabels: picks sharing a label take one more path component each
// round ("data" -> "a-data"), up to the whole path; any left equal get "-2"...
func fsUniqueLabels(ps []fsPick) {
	for depth := 2; depth <= 16; depth++ {
		hit := make([]bool, len(ps))
		clash := false
		for i := range ps {
			for j := range ps {
				if i != j && ps[i].label == ps[j].label {
					hit[i] = !ps[i].zfs
					clash = clash || hit[i]
				}
			}
		}
		if !clash {
			return
		}
		for i := range ps {
			if hit[i] {
				ps[i].label = fsLabelFor(ps[i].mount, depth)
			}
		}
	}
	// still equal (the same path): the first keeps the label, the others
	// get -2, -3, ... in order ("data", "data-2", "data-3")
	for i := range ps {
		base := ps[i].label
		for k := 2; fsLabelIn(ps[:i], ps[i].label); k++ {
			ps[i].label = fsSuffixed(base, k)
		}
	}
}

func fsLabelIn(ps []fsPick, label string) bool {
	for _, q := range ps {
		if q.label == label {
			return true
		}
	}
	return false
}

// fsSuffixed is base with "-k" appended, base cut so the whole fits in a
// label: the suffix is never dropped, or two filesystems would write the
// same series.
func fsSuffixed(base string, k int) string {
	suf := "-" + strconv.Itoa(k)
	return base[:min(len(base), fsLabelMax-len(suf))] + suf
}

// fsPathMax is Zig's path buffer: longer mount paths are skipped, and disk
// lists stop growing there.
const fsPathMax = 1024

// fsJoinDisks joins disk names with ',' up to fsPathMax bytes (Zig's
// field; about 100 names).
func fsJoinDisks(disks []string) string {
	var b []byte
	for _, d := range disks {
		sep := 0
		if len(b) > 0 {
			sep = 1
		}
		if d == "" || len(b)+sep+len(d) > fsPathMax {
			continue
		}
		if sep == 1 {
			b = append(b, ',')
		}
		b = append(b, d...)
	}
	return string(b)
}

// fsZfsMemberOf: a udev record (/run/udev/data/bM:N) is a member of ZFS
// pool `pool`.
func fsZfsMemberOf(text, pool string) bool {
	typeOk, labelOk := false, false
	for _, line := range strings.Split(text, "\n") {
		if line == "E:ID_FS_TYPE=zfs_member" {
			typeOk = true
		}
		if strings.HasPrefix(line, "E:ID_FS_LABEL=") && line[len("E:ID_FS_LABEL="):] == pool {
			labelOk = true
		}
	}
	return typeOk && labelOk
}

// fsLabelFor joins the last parts path components with '-', sanitised;
// "/" is "root".
func fsLabelFor(mount string, parts int) string {
	if mount == "/" {
		return "root"
	}
	trimmed := strings.TrimRight(mount, "/")
	start := len(trimmed)
	for k := 0; k < parts && start > 0; k++ {
		start = max(strings.LastIndexByte(trimmed[:start], '/'), 0)
	}
	rest := strings.TrimLeft(trimmed[start:], "/")
	tb := make([]byte, 0, fsLabelMax)
	for len(rest) > 0 && len(tb) < fsLabelMax {
		e := strings.IndexByte(rest, '/')
		if e < 0 {
			e = len(rest)
		}
		if len(tb) > 0 && len(tb) < fsLabelMax {
			tb = append(tb, '-')
		}
		l := min(e, fsLabelMax-len(tb))
		tb = append(tb, rest[:l]...)
		if e < len(rest) {
			rest = rest[e+1:]
		} else {
			rest = ""
		}
	}
	return fsSanitize(string(tb))
}

func fsSanitize(s string) string {
	b := make([]byte, 0, min(len(s), fsLabelMax))
	for i := 0; i < len(s) && len(b) < fsLabelMax; i++ {
		ch := s[i]
		if (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') || ch == '-' || ch == '_' {
			b = append(b, ch)
		} else {
			b = append(b, '_')
		}
	}
	if len(b) == 0 {
		return "fs"
	}
	return string(b)
}
