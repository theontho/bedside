//go:build windows

package jobs

import (
	"vitals/internal/collect"
	"vitals/internal/config"
)

// NewTracker: job tracking is not supported on Windows; return nil so the
// daemon runs with jobs=0.
func NewTracker(cfg *config.Config, col collect.Collector) (*Tracker, error) {
	return nil, nil
}
