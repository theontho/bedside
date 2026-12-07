// Package jobs tracks agent-coord jobs per cgroup (Linux) and reads the job
// files (any OS). STUB: replaced by the Linux port.
package jobs

import (
	"errors"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
	"vitals/internal/store"
)

// JSONStr appends s as a JSON string literal, escaped exactly as Zig does.
func JSONStr(b *codec.Buf, s string) { b.Byte('"'); b.String(s); b.Byte('"') }

// AppendSummaries appends the JSON objects of jobs that ended at or after
// since, read from dir's YYYY-MM.jsonl files, comma-separated.
func AppendSummaries(dir string, since int64, out *codec.Buf) error { return nil }

// Tracker follows running agent-coord jobs (Linux only).
type Tracker struct{}

// NewTracker returns an error on systems without job tracking.
func NewTracker(cfg *config.Config, col collect.Collector) (*Tracker, error) {
	return nil, errors.New("NoJobs")
}
func (t *Tracker) Tick(now int64, col collect.Collector) error { return nil }
func (t *Tracker) WriteJSON(out *codec.Buf, since int64)       {}
func (t *Tracker) Series(key string) (*store.Result, error)    { return nil, errors.New("NoJobs") }
func (t *Tracker) Close()                                      {}
