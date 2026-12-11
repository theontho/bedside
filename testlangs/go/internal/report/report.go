package report

import (
	"encoding/json"
	"math"
	"sort"
	"strconv"
	"strings"

	"vitals/internal/codec"
	"vitals/internal/config"
	"vitals/internal/energy"
	"vitals/internal/jobs"
	"vitals/internal/proto"
	"vitals/internal/series"
	"vitals/internal/sys"
)

// maxBuckets per series fetched for statistics (percentiles use bucket
// averages, so they are exact while one bucket holds one sample).
const maxBuckets = 50_000

func isInfNaN(v float64) bool { return math.IsInf(v, 0) || math.IsNaN(v) }

// ---------------------------------------------------------------- summary

type stats struct {
	name, unit             string
	avg, p5, p50, p95, max float64
	thr                    float64
	hasThr                 bool
	above                  float64
}

func computeStats(s *proto.RSeries) (stats, bool) {
	var vals []float64
	var sum, n float64
	mx := math.Inf(-1)
	thr, hasThr := series.DefaultThreshold(s.Name)
	var above float64
	for _, bk := range s.B {
		if bk.N <= 0 {
			continue
		}
		v := real(bk.Avg, s.Scale)
		w := float64(bk.N)
		vals = append(vals, v)
		sum += v * w
		n += w
		mx = max(mx, real(bk.Max, s.Scale))
		if hasThr && v > thr {
			above += w
		}
	}
	if len(vals) == 0 {
		return stats{}, false
	}
	sort.Float64s(vals)
	q := func(p float64) float64 { return vals[int(math.Round(p*float64(len(vals)-1)))] }
	st := stats{
		name: s.Name, unit: series.UnitSuffix(series.UnitOf(s.Name)),
		avg: sum / n, p5: q(0.05), p50: q(0.5), p95: q(0.95), max: mx,
		thr: thr, hasThr: hasThr,
	}
	if hasThr {
		st.above = 100 * above / n
	}
	return st, true
}

func summaryWanted(name string) bool { return !strings.HasPrefix(name, "c.") }

type energyStats struct {
	kwh, coveredS, avgW float64
	idleW               float64
	hasIdle             bool
	method              energy.Method
	hasMethod           bool
}

// bucketLook reads bucket i of a frame as real values.
func bucketLook(f *proto.RFrame, i int) energy.Look {
	return func(name string) (float64, bool) {
		s := f.Find(name)
		if s == nil || i >= len(s.B) {
			return 0, false
		}
		bk := s.B[i]
		if bk.N <= 0 {
			return 0, false
		}
		return real(bk.Avg, s.Scale), true
	}
}

func computeEnergy(src *Source, start, end int64, step uint32) (energyStats, error) {
	var es energyStats
	inputs := energy.Inputs(src.Names)
	if len(inputs) == 0 {
		return es, nil
	}
	f, err := src.Query(inputs, start, end, step)
	if err != nil {
		return es, err
	}
	var ws []float64
	p := src.Params()
	var j float64
	for i := 0; i < int(f.Nb); i++ {
		var n int32
		for _, s := range f.Series {
			if i < len(s.B) {
				n = max(n, s.B[i].N)
			}
		}
		if n <= 0 {
			continue
		}
		wl, ok := energy.WallPower(bucketLook(f, i), src.Names, p)
		if !ok {
			continue
		}
		es.method, es.hasMethod = wl.Method, true
		secs := float64(n) * float64(src.Interval)
		covered := min(secs, float64(step))
		j += wl.W * covered
		es.coveredS += covered
		ws = append(ws, wl.W)
	}
	es.kwh = j / 3.6e6
	if es.coveredS > 0 {
		es.avgW = j / es.coveredS
	}
	if len(ws) > 0 {
		sort.Float64s(ws)
		es.idleW = ws[int(math.Round(0.05*float64(len(ws)-1)))]
		es.hasIdle = true
	}
	return es, nil
}

// Summary prints metric statistics, power and cost.
func Summary(cfg *config.Config, host, since string, asJSON bool) error {
	src, err := Open(cfg, host)
	if err != nil {
		return err
	}
	defer src.Close()
	now := sys.Now()
	startRaw, err := parseSince(since, "7d")
	if err != nil {
		return err
	}
	span := now - startRaw
	step := pickStep(src.Interval, span, maxBuckets)
	start := startRaw - floorMod(startRaw, int64(step))
	var all []stats
	tier := ""
	coverage := 0.0
	for _, name := range src.Names {
		if !summaryWanted(name) {
			continue
		}
		f, err := src.Query([]string{name}, start, now, step)
		if err != nil {
			return err
		}
		if len(f.Series) == 0 {
			continue
		}
		tier = f.Tier
		if name == "cpu" {
			var n float64
			for _, bk := range f.Series[0].B {
				if bk.N > 0 {
					n += float64(bk.N)
				}
			}
			perBucket := float64(step) / float64(src.Interval)
			coverage = 100 * n / (perBucket * float64(f.Nb))
		}
		if st, ok := computeStats(&f.Series[0]); ok {
			all = append(all, st)
		}
	}
	es, err := computeEnergy(src, start, now, step)
	if err != nil {
		return err
	}
	price, hasPrice := src.Num("price_per_kwh")
	cur, ok := src.Get("currency")
	if !ok {
		cur = "$"
	}
	out := sys.NewOut()
	defer out.Flush()
	if asJSON {
		out.Write(`{"host":`)
		jsonStr(out, src.Label)
		out.Printf(`,"start":%d,"end":%d,"step":%d,"tier":`, start, now, step)
		jsonStr(out, tier)
		out.Write(`,"coverage_pct":`)
		jsonNum(out, coverage, true)
		out.Write(`,"series":[`)
		for i, s := range all {
			if i > 0 {
				out.Write(",")
			}
			out.Write(`{"name":`)
			jsonStr(out, s.name)
			out.Write(`,"unit":`)
			jsonStr(out, s.unit)
			for _, kv := range []struct {
				k string
				v float64
			}{{"avg", s.avg}, {"p5", s.p5}, {"p50", s.p50}, {"p95", s.p95}, {"max", s.max}} {
				out.Write(`,"` + kv.k + `":`)
				jsonNum(out, kv.v, true)
			}
			out.Write(`,"threshold":`)
			jsonNum(out, s.thr, s.hasThr)
			out.Write(`,"above_pct":`)
			jsonNum(out, s.above, s.hasThr)
			out.Write("}")
		}
		out.Write(`],"energy":{"kwh":`)
		jsonNum(out, es.kwh, true)
		out.Write(`,"avg_w":`)
		jsonNum(out, es.avgW, true)
		out.Write(`,"covered_s":`)
		jsonNum(out, es.coveredS, true)
		out.Write(`,"cost":`)
		jsonNum(out, es.kwh*price, hasPrice)
		out.Write(`,"currency":`)
		jsonStr(out, cur)
		out.Write(`,"idle_w":`)
		jsonNum(out, es.idleW, es.hasIdle)
		out.Write(`,"idle_kwh_year":`)
		jsonNum(out, es.idleW*8.766, es.hasIdle)
		out.Write(`,"idle_cost_year":`)
		jsonNum(out, es.idleW*8.766*price, es.hasIdle && hasPrice)
		out.Write(`,"method":`)
		m := "none"
		if es.hasMethod {
			m = es.method.Name()
		}
		jsonStr(out, m)
		out.Write("}}\n")
		return nil
	}
	out.Printf("%s  ·  %s → %s  ·  coverage %s%%  ·  %s tier, %ds buckets\n\n", src.Label, fmtTime(start), fmtTime(now), sys.ZF(coverage, 1), tier, step)
	out.Write(sys.PadL("series", 18) + " " + sys.PadR("unit", 6) + " " + sys.PadR("avg", 9) + " " + sys.PadR("p5", 9) + " " + sys.PadR("p50", 9) + " " + sys.PadR("p95", 9) + " " + sys.PadR("max", 9) + "  time above\n")
	for _, s := range all {
		above := ""
		if s.hasThr {
			above = sys.PadR(sys.ZF(s.above, 1), 5) + "% >" + sys.ZF(s.thr, -1)
		}
		out.Write(sys.PadL(s.name, 18) + " " + sys.PadR(s.unit, 6))
		for _, v := range []float64{s.avg, s.p5, s.p50, s.p95, s.max} {
			out.Write(" " + sys.PadR(sys.ZF(v, 1), 9))
		}
		out.Write("  " + above + "\n")
	}
	out.Write("\n")
	if es.hasMethod {
		out.Printf("energy   %s kWh over %s h  ·  avg %s W  ·  %s\n", sys.ZF(es.kwh, 2), sys.ZF(es.coveredS/3600, 1), sys.ZF(es.avgW, 0), energy.MethodText(es.method))
		if hasPrice {
			out.Printf("cost     %s%s at %s%s/kWh\n", cur, sys.ZF(es.kwh*price, 2), cur, sys.ZF(price, -1))
		}
		if es.hasIdle {
			w := es.idleW
			out.Printf("idle     floor (p5) %s W  ·  %s kWh/year", sys.ZF(w, 0), sys.ZF(w*8.766, 0))
			if hasPrice {
				out.Printf("  ·  %s%s/year", cur, sys.ZF(w*8.766*price, 0))
			}
			out.Write("\n")
		}
	} else {
		out.Write("energy   no power series recorded\n")
	}
	return nil
}

func floorMod(a, b int64) int64 {
	m := a % b
	if m != 0 && (m < 0) != (b < 0) {
		m += b
	}
	return m
}

// ---------------------------------------------------------------- jobs

type jobRow struct {
	key                                 string
	count, live                         int
	wall, resCoreS, usedCoreS, p95Max   float64
	memPeak, resMem, vramPeak, gpuS, wh float64
}

func jstr(m map[string]any, k string) string {
	if v, ok := m[k].(string); ok {
		return v
	}
	return ""
}

func jnum(m map[string]any, k string) float64 {
	switch v := m[k].(type) {
	case json.Number:
		f, err := v.Float64()
		if err != nil {
			return 0
		}
		return f
	case float64:
		return v
	}
	return 0
}

// cutUTF8 shortens s to at most n bytes without splitting a character
// (Zig cuts at a byte, which can leave invalid UTF-8).
func cutUTF8(s string, n int) string {
	if len(s) <= n {
		return s
	}
	for n > 0 && n < len(s) && s[n]&0xC0 == 0x80 {
		n--
	}
	return s[:n]
}

// jobRows groups the daemon's J reply into rows. The reply comes from the
// socket or the network: anything but a JSON object is Corrupt.
func jobRows(text []byte, keyField string) ([]*jobRow, error) {
	dec := json.NewDecoder(strings.NewReader(string(text)))
	dec.UseNumber()
	var v map[string]any
	if err := dec.Decode(&v); err != nil || v == nil {
		return nil, codec.ErrCorrupt
	}
	var rows []*jobRow
	for _, part := range []string{"live", "done"} {
		arr, ok := v[part].([]any)
		if !ok {
			continue
		}
		for _, o := range arr {
			m, ok := o.(map[string]any)
			if !ok {
				continue
			}
			key := jstr(m, "lease")
			if keyField != "" {
				key = jstr(m, keyField)
			}
			var row *jobRow
			if keyField != "" {
				for _, r := range rows {
					if r.key == key {
						row = r
					}
				}
			}
			if row == nil {
				k := key
				if keyField == "" && jstr(m, "label") != "" {
					k = jstr(m, "label")
				}
				row = &jobRow{key: k}
				rows = append(rows, row)
			}
			wall := jnum(m, "wall")
			row.count++
			if part == "live" {
				row.live++
			}
			row.wall += wall
			row.resCoreS += jnum(m, "res_cores") * wall
			row.usedCoreS += jnum(m, "cores_avg") * wall
			row.p95Max = max(row.p95Max, jnum(m, "cores_p95"))
			row.memPeak = max(row.memPeak, jnum(m, "mem_peak"))
			row.resMem = max(row.resMem, jnum(m, "res_mem"))
			row.vramPeak = max(row.vramPeak, jnum(m, "vram_peak"))
			row.gpuS += jnum(m, "gpu_active_s")
			row.wh += jnum(m, "e_wh")
		}
	}
	return rows, nil
}

// Jobs prints agent-coord job efficiency.
func Jobs(cfg *config.Config, host, since, by string, asJSON bool) error {
	src, err := Open(cfg, host)
	if err != nil {
		return err
	}
	defer src.Close()
	sinceT, err := parseSince(since, "7d")
	if err != nil {
		return err
	}
	text, err := src.JobsJSON(sinceT)
	if err != nil {
		return err
	}
	out := sys.NewOut()
	defer out.Flush()
	if asJSON && by == "" {
		out.WriteBytes(text)
		out.Write("\n")
		return nil
	}
	keyField := ""
	if by != "" {
		switch by {
		case "label", "as", "repo":
			keyField = by
		case "agent", "requester":
			keyField = "as"
		default:
			sys.Eprintf("vitals: --by takes label, as (requester) or repo\n")
			return ErrBadArgs
		}
	}
	rows, err := jobRows(text, keyField)
	if err != nil {
		return err
	}
	sort.SliceStable(rows, func(i, j int) bool { return rows[i].wh > rows[j].wh })
	price, hasPrice := src.Num("price_per_kwh")
	cur, ok := src.Get("currency")
	if !ok {
		cur = "$"
	}
	if asJSON {
		out.Write("[")
		for i, r := range rows {
			if i > 0 {
				out.Write(",")
			}
			out.Write(`{"key":`)
			jsonStr(out, r.key)
			out.Printf(`,"jobs":%d,"live":%d,"wall_s":%s,"reserved_core_h":%s,"used_core_h":%s,"cores_p95_max":%s,"mem_peak":%s,"res_mem":%s,"vram_peak":%s,"gpu_active_s":%s,"wh":%s,"cost":`,
				r.count, r.live, sys.ZF(r.wall, 0), sys.ZF(r.resCoreS/3600, 2), sys.ZF(r.usedCoreS/3600, 2), sys.ZF(r.p95Max, 2), sys.ZF(r.memPeak, 0), sys.ZF(r.resMem, 0), sys.ZF(r.vramPeak, 0), sys.ZF(r.gpuS, 0), sys.ZF(r.wh, 2))
			jsonNum(out, r.wh/1000*price, hasPrice)
			out.Write("}")
		}
		out.Write("]\n")
		return nil
	}
	tail := ""
	if !src.Connected() {
		tail = " (finished jobs only)"
	}
	out.Printf("%s  ·  jobs since %s%s\n\n", src.Label, fmtTime(sinceT), tail)
	head := keyField
	if head == "" {
		head = "job"
	}
	out.Write(sys.PadL(head, 30) + " " + sys.PadR("n", 4) + " " + sys.PadR("wall", 8) + " " + sys.PadR("core-h used/res", 13) + " " + sys.PadR("p95", 5) + " " + sys.PadR("mem peak/res", 15) + " " + sys.PadR("vram", 7) + " " + sys.PadR("gpu-h", 6) + " " + sys.PadR("energy", 9) + " " + sys.PadR("cost", 8) + "\n")
	for _, r := range rows {
		key := r.key
		if key == "" {
			key = "(none)"
		}
		key = cutUTF8(key, 30)
		res := "-"
		if r.resMem > 0 {
			res = bytesStr(r.resMem)
		}
		vram := "-"
		if r.vramPeak > 0 {
			vram = bytesStr(r.vramPeak)
		}
		cost := "-"
		if hasPrice {
			cost = cur + sys.ZF(r.wh/1000*price, 2)
		}
		running := ""
		if r.live > 0 {
			running = "  (running)"
		}
		out.Write(sys.PadL(key, 30) + " " + sys.PadR(sys.Itoa(int64(r.count)), 4) + " " + sys.PadR(dur(r.wall), 8) + " " +
			sys.PadR(sys.ZF(r.usedCoreS/3600, 1)+"/"+sys.ZF(r.resCoreS/3600, 1), 13) + " " + sys.PadR(sys.ZF(r.p95Max, 1), 5) + " " +
			sys.PadR(bytesStr(r.memPeak)+"/"+res, 15) + " " + sys.PadR(vram, 7) + " " + sys.PadR(sys.ZF(r.gpuS/3600, 1), 6) + " " +
			sys.PadR(sys.ZF(r.wh, 1)+"Wh", 9) + " " + sys.PadR(cost, 8) + running + "\n")
	}
	if len(rows) == 0 {
		ji, jok := src.Get("jobs")
		out.Write(noJobsNote(text, ji, jok) + "\n")
	}
	return nil
}

// noJobsNote says why `vitals jobs` lists nothing: tracking off (info jobs=0),
// agent-coord not installed (the answer's agent_coord is false), or no jobs.
func noJobsNote(text []byte, jobsInfo string, hasInfo bool) string {
	if hasInfo && jobsInfo == "0" {
		return jobs.MsgOff
	}
	var v map[string]any
	if json.Unmarshal(text, &v) == nil {
		if ac, ok := v["agent_coord"].(bool); ok && !ac {
			return jobs.MsgNoAgentCoord
		}
	}
	return "no agent-coord jobs in this period"
}

func dur(sIn float64) string {
	s := uint64(sys.SatI64(max(sIn, 0)))
	switch {
	case s < 3600:
		return sys.Utoa(s/60) + "m" + pad2(s%60) + "s"
	case s < 86400*2:
		return sys.Utoa(s/3600) + "h" + pad2(s%3600/60) + "m"
	}
	return sys.Utoa(s/86400) + "d" + pad2(s%86400/3600) + "h"
}

func pad2(v uint64) string {
	if v < 10 {
		return "0" + sys.Utoa(v)
	}
	return sys.Utoa(v)
}

func bytesStr(n float64) string { return sys.HumanBytes(max(n, 0)) }

// ---------------------------------------------------------------- export

// Export prints CSV of bucket averages.
func Export(cfg *config.Config, host, since, until, stepArg, metrics string, withWall bool) error {
	src, err := Open(cfg, host)
	if err != nil {
		return err
	}
	defer src.Close()
	startRaw, err := parseSince(since, "1d")
	if err != nil {
		return err
	}
	end := sys.Now()
	if until != "" {
		t, ok := sys.ParseTime(until, sys.Now())
		if !ok {
			return ErrBadArgs
		}
		end = t
	}
	if end <= startRaw {
		return ErrBadArgs
	}
	// the store cannot hold times outside ±2^62 s; refusing them here keeps
	// the bucket arithmetic below from overflowing
	if !saneTime(startRaw) || !saneTime(end) {
		return ErrBadArgs
	}
	span := end - startRaw
	var step uint32
	if stepArg != "" {
		d, ok := sys.ParseDuration(stepArg)
		if !ok || d > math.MaxUint32 {
			return ErrBadArgs
		}
		step = uint32(d)
	} else {
		step = pickStep(src.Interval, span, 200_000)
	}
	step = max(step, src.Interval)
	if span/int64(step) > 200_000 {
		step = pickStep(src.Interval, span, 200_000)
	}
	start := startRaw - floorMod(startRaw, int64(step))
	// before the columns are allocated (daemon or not)
	if err := proto.CheckQuery(start, end, step, nil); err != nil {
		return err
	}
	var names []string
	if metrics != "" {
		for _, n := range strings.Split(metrics, ",") {
			if n != "" {
				names = append(names, n)
			}
		}
	} else {
		for _, n := range src.Names {
			if summaryWanted(n) {
				names = append(names, n)
			}
		}
	}
	nb := int((end - start + int64(step) - 1) / int64(step))
	cols := make([][]float64, len(names))
	for c, n := range names {
		col := make([]float64, nb)
		for i := range col {
			col[i] = math.NaN()
		}
		f, err := src.Query([]string{n}, start, end, step)
		if err != nil {
			return err
		}
		if len(f.Series) > 0 {
			s := &f.Series[0]
			for i, bk := range s.B {
				if bk.N > 0 && i < nb {
					col[i] = real(bk.Avg, s.Scale)
				}
			}
		}
		cols[c] = col
	}
	var wallCol []float64
	if withWall {
		if inputs := energy.Inputs(src.Names); len(inputs) > 0 {
			f, err := src.Query(inputs, start, end, step)
			if err != nil {
				return err
			}
			wc := make([]float64, nb)
			for i := range wc {
				wc[i] = math.NaN()
			}
			for i := 0; i < min(nb, int(f.Nb)); i++ {
				if w, ok := energy.WallPower(bucketLook(f, i), src.Names, src.Params()); ok {
					wc[i] = w.W
				}
			}
			wallCol = wc
		}
	}
	out := sys.NewOut()
	defer out.Flush()
	out.Write("time,unix")
	for _, n := range names {
		out.Write("," + n)
	}
	if wallCol != nil {
		out.Write(",wall_w")
	}
	out.Write("\n")
	var line []byte
	for i := 0; i < nb; i++ {
		any := false
		for _, col := range cols {
			any = any || !math.IsNaN(col[i])
		}
		if !any {
			continue
		}
		t := start + int64(i)*int64(step)
		tm := sys.LocalTm(t)
		line = line[:0]
		yr, mo, dy := tm.Date()
		hh, mm, ss := tm.Clock()
		line = appendPad(line, yr, 4)
		line = append(line, '-')
		line = appendPad(line, int(mo), 2)
		line = append(line, '-')
		line = appendPad(line, dy, 2)
		line = append(line, 'T')
		line = appendPad(line, hh, 2)
		line = append(line, ':')
		line = appendPad(line, mm, 2)
		line = append(line, ':')
		line = appendPad(line, ss, 2)
		line = append(line, ',')
		line = strconv.AppendInt(line, t, 10)
		for _, col := range cols {
			line = append(line, ',')
			if !math.IsNaN(col[i]) {
				line = sys.AppendZF(line, col[i], -1)
			}
		}
		if wallCol != nil {
			line = append(line, ',')
			if !math.IsNaN(wallCol[i]) {
				line = sys.AppendZF(line, wallCol[i], 1)
			}
		}
		line = append(line, '\n')
		out.WriteBytes(line)
	}
	return nil
}

func appendPad(b []byte, v, w int) []byte {
	var nb [24]byte
	s := strconv.AppendInt(nb[:0], int64(v), 10)
	for i := len(s); i < w; i++ {
		b = append(b, '0')
	}
	return append(b, s...)
}

func saneTime(t int64) bool { return t > -sys.SaneTime && t < sys.SaneTime }
