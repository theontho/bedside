//go:build !linux && !darwin

package jobs

import (
	"errors"

	"vitals/internal/collect"
	"vitals/internal/config"
)

// NewTracker: job tracking needs Linux or macOS.
func NewTracker(cfg *config.Config, col collect.Collector) (*Tracker, error) {
	return nil, errors.New("NoJobs")
}
