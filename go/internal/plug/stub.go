// Package plug reads wall power from a Shelly or Tasmota smart plug. STUB.
package plug

import (
	"errors"

	"vitals/internal/config"
	"vitals/internal/series"
)

type Plug struct{}

func New(cfg config.Plug, reg *series.Registry) (*Plug, error) { return nil, errors.New("stub") }
func (p *Plug) Sample(s *series.Sample)                        {}
func (p *Plug) Close()                                         {}
