package store

import (
	"os"

	"vitals/internal/sys"
)

// Batch defers durable writes, for import-host-telemetry (docs/FORMAT.md,
// "Durability of import-host-telemetry"; store.zig Batch). A chunk written
// through a batch goes to its temp file .tmp-<name> with no sync and is not
// renamed; reads of it through the batch (Path) see the temp file. Flush
// full-syncs every pending temp file once, then renames the rollup-tier
// files and full-syncs their directories, then renames the raw chunks and
// full-syncs the raw directory. Discard (without a flush) deletes the
// pending temp files.
type Batch struct {
	root    string
	Pending []BatchFile
}

// BatchFile is one pending file of a batch.
type BatchFile struct{ Dir, Name string }

// BatchLimit: import flushes, at a whole raw hour or a whole source file,
// once this many files are pending: about ten days of raw hours with their
// rollups. It bounds the temp files, the batch's memory and the imported
// data a crash can lose.
const BatchLimit = 256

func NewBatch(root string) *Batch { return &Batch{root: root} }

func batchTmp(dir, name string) string { return dir + "/.tmp-" + name }

func (b *Batch) find(dir, name string) bool {
	for _, f := range b.Pending {
		if f.Dir == dir && f.Name == name {
			return true
		}
	}
	return false
}

// Path is the file to read for dir/name: its pending temp file, or itself.
func (b *Batch) Path(dir, name string) string {
	if b.find(dir, name) {
		return batchTmp(dir, name)
	}
	return dir + "/" + name
}

// PendingChunks lists the chunk starts pending in dir.
func (b *Batch) PendingChunks(dir string) []int64 {
	var out []int64
	for _, f := range b.Pending {
		if s, ok := ParseChunkName(f.Name); ok && f.Dir == dir {
			out = append(out, s)
		}
	}
	return out
}

func (b *Batch) Write(dir, name string, data []byte) error {
	if !b.find(dir, name) {
		b.Pending = append(b.Pending, BatchFile{dir, name})
	}
	f, err := os.OpenFile(batchTmp(dir, name), os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o600)
	if err != nil {
		return err
	}
	_, err = f.Write(data)
	if cerr := f.Close(); err == nil {
		err = cerr
	}
	return err
}

// Flush makes every pending file durable under its name.
func (b *Batch) Flush() error {
	if len(b.Pending) == 0 {
		return nil
	}
	rawDir := TierDir(b.root, "raw")
	for _, p := range b.Pending {
		f, err := os.OpenFile(batchTmp(p.Dir, p.Name), os.O_RDWR, 0)
		if err != nil {
			return err
		}
		err = f.Sync() // F_FULLFSYNC on macOS
		_ = f.Close()
		if err != nil {
			return err
		}
	}
	sys.FsyncDir(b.root) // tier directories this import created
	for _, raw := range []bool{false, true} {
		for _, p := range b.Pending {
			if (p.Dir == rawDir) != raw {
				continue
			}
			if err := os.Rename(batchTmp(p.Dir, p.Name), p.Dir+"/"+p.Name); err != nil {
				return err
			}
		}
		for i, p := range b.Pending {
			if (p.Dir == rawDir) != raw {
				continue
			}
			seen := false
			for _, q := range b.Pending[:i] {
				seen = seen || q.Dir == p.Dir
			}
			if !seen {
				sys.FsyncDir(p.Dir)
			}
		}
	}
	b.Pending = b.Pending[:0]
	return nil
}

// Discard deletes the pending temp files.
func (b *Batch) Discard() {
	for _, p := range b.Pending {
		_ = os.Remove(batchTmp(p.Dir, p.Name))
	}
	b.Pending = nil
}

func writeChunk(batch *Batch, dir, name string, data []byte) error {
	if batch != nil {
		return batch.Write(dir, name, data)
	}
	return sys.WriteAtomic(dir, name, data)
}

func readChunkIn(batch *Batch, dir string, start int64) ([]byte, error) {
	if batch == nil {
		return ReadChunk(dir, start)
	}
	return sys.ReadFileMax(batch.Path(dir, ChunkName(start)), 256<<20)
}
