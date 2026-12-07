package store

import (
	"math"
)

// Agg aggregates samples in one result bucket.
type Agg struct {
	N   int64
	Min int64
	Max int64
	Sum float64
}

func NewAgg() Agg { return Agg{Min: math.MaxInt64, Max: math.MinInt64} }

func (a *Agg) AddRaw(v int64) {
	a.N++
	a.Min = min(a.Min, v)
	a.Max = max(a.Max, v)
	a.Sum += float64(v)
}

func (a *Agg) AddRollup(n, lo, mean, hi int64) {
	a.N = satAdd(a.N, n) // n comes from disk
	a.Min = min(a.Min, lo)
	a.Max = max(a.Max, hi)
	a.Sum += float64(mean) * float64(n)
}

func (a *Agg) Avg() (float64, bool) {
	if a.N == 0 {
		return 0, false
	}
	return a.Sum / float64(a.N), true
}

type SeriesResult struct {
	Name  string
	Scale uint32
	Aggs  []Agg
}

type Result struct {
	Start  int64
	Step   uint32
	Nb     int
	Series []SeriesResult
	Tier   string
}

func (r *Result) Find(name string) *SeriesResult {
	for i := range r.Series {
		if r.Series[i].Name == name {
			return &r.Series[i]
		}
	}
	return nil
}

// AddRawSlots adds raw slots (the open chunk) into the buckets.
func (r *Result) AddRawSlots(si int, start int64, interval uint32, vals []int32, scale uint32) {
	s := &r.Series[si]
	if s.Scale == 0 {
		s.Scale = scale
	}
	for i, v32 := range vals {
		if v32 == math.MinInt32 {
			continue
		}
		t := satAdd(start, satMul(int64(i), int64(interval)))
		if t < r.Start {
			continue
		}
		b := FloorDiv(satSub(t, r.Start), int64(r.Step))
		if b >= int64(r.Nb) {
			continue
		}
		s.Aggs[b].AddRaw(Rescale(int64(v32), scale, s.Scale))
	}
}

// NewResult allocates nb = ceil((end-start)/step) buckets per name.
// Callers bound the bucket count before calling.
func NewResult(names []string, start, end int64, step uint32, tier string) *Result {
	step = max(step, 1)
	// saturating: start and end may come from a client or the command line
	span := max(satSub(end, start), 0)
	nb := int(span / int64(step))
	if span%int64(step) != 0 {
		nb++
	}
	r := &Result{Start: start, Step: step, Nb: nb, Tier: tier, Series: make([]SeriesResult, len(names))}
	for i, n := range names {
		aggs := make([]Agg, nb)
		for k := range aggs {
			aggs[k] = NewAgg()
		}
		r.Series[i] = SeriesResult{Name: n, Aggs: aggs}
	}
	return r
}

// PickTier chooses the coarsest tier with slot interval <= step that still
// retains start; else the finest that does; else 15m.
func PickTier(tiers *Tiers, start int64, step uint32, now int64) Tier {
	all := tiers.All()
	for i := len(all) - 1; i >= 0; i-- {
		t := all[i]
		if t.Interval <= step && start >= satSub(now, t.Retention) {
			return t
		}
	}
	for _, t := range all {
		if start >= satSub(now, t.Retention) {
			return t
		}
	}
	return tiers.M15
}

// QueryFiles fills res from chunk files of tier under root.
func QueryFiles(root string, tier Tier, res *Result) {
	dir := TierDir(root, tier.Name)
	end := satAdd(res.Start, satMul(int64(res.Nb), int64(res.Step)))
	var colsBuf []int64
	var u []uint64
	index := make(map[string]int, len(res.Series))
	for i := len(res.Series) - 1; i >= 0; i-- {
		index[res.Series[i].Name] = i
	}
	for _, s := range ListChunks(dir) {
		if s >= end || satAdd(s, int64(tier.ChunkSecs)) <= res.Start {
			continue
		}
		data, err := ReadChunk(dir, s)
		if err != nil {
			continue
		}
		cr, err := OpenChunk(data)
		if err != nil || !cr.Sane() {
			continue
		}
		for {
			e, err := cr.Next()
			if e == nil || err != nil {
				break
			}
			si, ok := index[string(e.Name)]
			if !ok {
				continue
			}
			slots := int(cr.Slots)
			if cap(colsBuf) < slots*e.Ncols {
				colsBuf = make([]int64, slots*e.Ncols)
			}
			outs := make([][]int64, e.Ncols)
			for k := range outs {
				outs[k] = colsBuf[k*slots : (k+1)*slots]
			}
			if u, err = DecodeEntry(e, outs, u); err != nil {
				continue
			}
			sr := &res.Series[si]
			if sr.Scale == 0 {
				sr.Scale = e.Scale
			}
			for i := 0; i < slots; i++ {
				t := cr.Start + int64(i)*int64(cr.Interval)
				if t < res.Start || t >= end {
					continue
				}
				off := t - res.Start
				if (res.Start < 0 && off < t) || (res.Start > 0 && off > t) {
					continue // overflow (Zig: std.math.sub catch continue)
				}
				b := FloorDiv(off, int64(res.Step))
				if b >= int64(res.Nb) {
					continue
				}
				if cr.Kind == KindRaw {
					v := outs[0][i]
					if v == Missing {
						continue
					}
					sr.Aggs[b].AddRaw(Rescale(v, e.Scale, sr.Scale))
				} else {
					n := outs[ColN][i]
					if n == Missing || n <= 0 {
						continue
					}
					sr.Aggs[b].AddRollup(n, Rescale(outs[ColMin][i], e.Scale, sr.Scale), Rescale(outs[ColAvg][i], e.Scale, sr.Scale), Rescale(outs[ColMax][i], e.Scale, sr.Scale))
				}
			}
		}
	}
}
