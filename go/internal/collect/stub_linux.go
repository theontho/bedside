//go:build linux

package collect

import (
	"errors"

	"vitals/internal/series"
)

// New returns the Linux collector. STUB.
func New(reg *series.Registry) (Collector, error) { return nil, errors.New("stub") }
