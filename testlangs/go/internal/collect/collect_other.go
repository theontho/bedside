//go:build !linux && !darwin && !windows

package collect

import (
	"errors"

	"vitals/internal/series"
)

func New(reg *series.Registry) (Collector, error) {
	return nil, errors.New("vitals supports Linux and macOS")
}
