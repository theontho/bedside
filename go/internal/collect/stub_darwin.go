//go:build darwin

package collect

import (
	"errors"

	"vitals/internal/series"
)

// New returns the macOS collector. STUB.
func New(reg *series.Registry) (Collector, error) { return nil, errors.New("stub") }
