package tui

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"math"
	"sort"
	"strconv"

	"vitals/internal/jobs"
	"vitals/internal/sys"
)

const maxJobRows = 48

type jobRow struct {
	lease, label, as, locks string
	wall, resCores, resMem  float64
	coresNow                opt
	coresAvg, coresP95      float64
	memNow                  opt
	memPeak                 float64
	vram                    opt
	vramPeak                float64
	sm                      opt
	smAvg                   float64
	watts                   opt
	eWh, end                float64
	spark                   [60]float32 // NaN = none
	sparkOk                 [60]bool
}

// opt is an optional float (Zig ?f64).
type opt struct {
	v  float64
	ok bool
}

func some(v float64) opt { return opt{v, true} }

var none opt

func (o opt) or(d float64) float64 {
	if o.ok {
		return o.v
	}
	return d
}

// JobsView is the jobs view state.
type JobsView struct {
	lastReqNs uint64
	live      []jobRow
	done      []jobRow
	have      bool
	raw       []byte
	cachedAt  int64
	price     opt
	currency  string
	macos     bool // jobs are process trees: measured energy, no pressure or per-process GPU
	off       bool // the daemon's config turns job tracking off (info jobs=0)
	// the answer says agent-coord's state.json is missing (agent_coord false;
	// an older daemon does not say, and counts as found)
	noAgentCoord bool
}

func newJobsView() *JobsView { return &JobsView{currency: "$"} }

// request builds the 'j' request when one is due (every 2 s).
func (v *JobsView) request() []byte {
	now := sys.MonoNs()
	if now-v.lastReqNs < 2_000_000_000 && v.lastReqNs != 0 {
		return nil
	}
	v.lastReqNs = now
	b := make([]byte, 13)
	binary.LittleEndian.PutUint32(b[0:4], 9)
	b[4] = 'j'
	binary.LittleEndian.PutUint64(b[5:13], uint64(sys.Now()-86400))
	return b
}

func (v *JobsView) onJobs(payload []byte) {
	v.raw = append(v.raw[:0], payload...)
	v.cachedAt = 0
	v.parse(payload)
}

func (v *JobsView) restore(payload []byte, saved int64) {
	v.raw = append(v.raw[:0], payload...)
	v.parse(payload)
	if v.have {
		v.cachedAt = saved
	} else {
		v.cachedAt = 0
	}
}

func (v *JobsView) reset() {
	v.have = false
	v.live = v.live[:0]
	v.done = v.done[:0]
	v.cachedAt = 0
	v.raw = v.raw[:0]
	v.lastReqNs = 0
}

func (v *JobsView) parse(payload []byte) {
	d := json.NewDecoder(bytes.NewReader(payload))
	d.UseNumber()
	var val any
	if err := d.Decode(&val); err != nil {
		return
	}
	if d.More() {
		return
	}
	if _, err := d.Token(); err == nil {
		return // trailing data
	}
	m, ok := val.(map[string]any)
	if !ok {
		return
	}
	ac, isb := m["agent_coord"].(bool)
	v.noAgentCoord = isb && !ac
	v.live = fillJobs(v.live[:0], m["live"])
	v.done = fillJobs(v.done[:0], m["done"])
	sort.SliceStable(v.done, func(i, j int) bool { return v.done[i].end > v.done[j].end })
	sort.SliceStable(v.live, func(i, j int) bool { return v.live[i].watts.or(0) > v.live[j].watts.or(0) })
	v.have = true
}

func jstr(x any) string {
	if s, ok := x.(string); ok {
		return s
	}
	return ""
}

func jnum(x any) opt {
	n, ok := x.(json.Number)
	if !ok {
		return none
	}
	f, err := strconv.ParseFloat(string(n), 64)
	if err != nil {
		if ne, ok := err.(*strconv.NumError); !ok || ne.Err != strconv.ErrRange {
			return none
		}
	}
	return some(f)
}

func fillJobs(rows []jobRow, x any) []jobRow {
	arr, ok := x.([]any)
	if !ok {
		return rows
	}
	for _, o := range arr {
		m, ok := o.(map[string]any)
		if !ok || len(rows) == maxJobRows {
			continue
		}
		r := jobRow{
			lease: jstr(m["lease"]), label: jstr(m["label"]), as: jstr(m["as"]), locks: jstr(m["locks"]),
			wall: jnum(m["wall"]).or(0), resCores: jnum(m["res_cores"]).or(0), resMem: jnum(m["res_mem"]).or(0),
			coresAvg: jnum(m["cores_avg"]).or(0), coresP95: jnum(m["cores_p95"]).or(0),
			memPeak: jnum(m["mem_peak"]).or(0), vramPeak: jnum(m["vram_peak"]).or(0),
			smAvg: jnum(m["sm_avg"]).or(0), eWh: jnum(m["e_wh"]).or(0), end: jnum(m["end"]).or(0),
		}
		if nw, ok := m["now"].(map[string]any); ok {
			r.coresNow = jnum(nw["cpu"])
			r.memNow = jnum(nw["mem"])
			r.vram = jnum(nw["vram"])
			r.sm = jnum(nw["sm"])
			r.watts = jnum(nw["w"])
		}
		if sp, ok := m["spark"].([]any); ok {
			for i, e := range sp {
				if i >= len(r.spark) {
					break
				}
				if f := jnum(e); f.ok {
					r.spark[i] = float32(f.v)
					r.sparkOk[i] = true
				}
			}
		}
		rows = append(rows, r)
	}
	return rows
}

func jobDur(sIn float64) string {
	f := zmax(sIn, 0)
	var s uint64
	if f >= 1.8e19 {
		s = math.MaxUint64
	} else {
		s = uint64(f)
	}
	if s < 3600 {
		return fmt.Sprintf("%dm%02ds", s/60, s%60)
	}
	if s < 86400 {
		return fmt.Sprintf("%dh%02dm", s/3600, s%3600/60)
	}
	return fmt.Sprintf("%dd%02dh", s/86400, s%86400/3600)
}

func (r *jobRow) name() string {
	if r.label != "" {
		return r.label
	}
	return r.lease
}

func (v *JobsView) costStr(wh float64) string {
	if !v.price.ok {
		return ""
	}
	return " " + v.currency + sys.ZF(wh/1000*v.price.v, 2)
}

var sparkBlocks = [9]rune{' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588}

// draw: tracked is -1 unknown, 0 untracked, 1 tracked.
func (v *JobsView) draw(s *Screen, host string, connected bool, tracked int) {
	y := 0
	s.Text(0, y, host, bold, s.W)
	hw := ulen(host) // columns, not bytes
	tx := hw + s.Text(hw, y, " · jobs", dimSt, max(0, s.W-hw))
	if v.cachedAt != 0 && v.have {
		age := max(0, sys.Now()-v.cachedAt)
		s.Text(tx, y, fmt.Sprintf(" · cached %ds ago", age), dimSt, max(0, s.W-tx))
	}
	y++
	if !connected {
		s.Text(0, y+1, "jobs need a daemon (vitals daemon)", dimSt, s.W)
		return
	}
	if tracked < 0 {
		s.Text(0, y+1, "loading…", dimSt, s.W)
		return
	}
	if tracked == 0 {
		msg := jobs.MsgOld
		if v.off {
			msg = jobs.MsgOff
		}
		s.Text(0, y+1, msg, dimSt, s.W)
		return
	}
	if !v.have {
		s.Text(0, y+1, "loading…", dimSt, s.W)
		return
	}
	w := s.W
	s.Repeat(0, y, 0x2500, w, dimSt)
	s.Text(2, y, fmt.Sprintf(" running %d ", len(v.live)), bold, w)
	y++
	if len(v.live) == 0 {
		msg := "no agent-coord jobs running"
		if v.noAgentCoord {
			msg = jobs.MsgNoAgentCoord
		}
		s.Text(0, y, msg, dimSt, w)
		y++
	}
	nameW := min(28, w/4)
	for i := range v.live {
		r := &v.live[i]
		if y+2 >= s.H {
			break
		}
		s.Text(0, y, r.name(), bold, nameW)
		x := nameW + 1
		s.Text(x, y, sys.FmtCut(r.as+" "+r.lease, 256), dimSt, max(0, w-x))
		wall := jobDur(r.wall)
		if w > len(wall) {
			s.Text(w-len(wall), y, wall, dimSt, len(wall))
		}
		y++
		cn := r.coresNow.or(0)
		pct := none
		if r.resCores > 0 {
			pct = some(cn / r.resCores * 100)
		}
		head := "CPU " + sys.PadR(sys.ZF(cn, 2), 5) + "/" + sys.PadL(sys.ZF(r.resCores, 1), 4)
		x = s.Text(0, y, head, pctColor(pct), w)
		x++
		sw := min(30, w/4)
		top := float32(zmax(r.resCores, 1))
		for k, ok := range r.sparkOk {
			if ok {
				top = float32(zmax(float64(top), float64(r.spark[k])))
			}
		}
		for i := 0; i < sw; i++ {
			idx := len(r.spark) - sw + i
			if !r.sparkOk[idx] {
				continue
			}
			val := r.spark[idx]
			lf := zmin(8, math.Round(float64(val/top*8)))
			lvl := 0
			if lf > 0 {
				lvl = int(lf)
			}
			sty := fgc(ColCyan)
			if r.resCores > 0 && float64(val) > r.resCores*1.05 {
				sty = fgc(ColRed)
			}
			s.Put(x+i, y, sparkBlocks[lvl], sty)
		}
		x += sw + 2
		res := "-"
		if r.resMem > 0 {
			res = human(r.resMem, "")
		}
		mem := "mem " + human(r.memNow.or(0)*1024*1024, "") + " pk " + human(r.memPeak, "") + "/" + res
		x += s.Text(x, y, mem, plain, max(0, w-x)) + 2
		if r.vram.ok || r.vramPeak > 0 {
			g := "GPU " + sys.ZF(r.sm.or(0), 0) + "% " + human(r.vram.or(0)*1024*1024, "")
			x += s.Text(x, y, g, pctColor(r.sm), max(0, w-x)) + 2
		}
		ws := "n/a"
		if r.watts.ok {
			ws = wattsStr(r.watts.v)
		}
		pw := ws + " " + sys.ZF(r.eWh, 1) + "Wh" + v.costStr(r.eWh)
		if w > x+len(pw) {
			s.Text(w-len(pw), y, pw, fgc(ColYellow), len(pw))
		} else {
			s.Text(x, y, pw, fgc(ColYellow), max(0, w-x))
		}
		y++
	}
	if y+2 < s.H {
		s.Repeat(0, y, 0x2500, w, dimSt)
		s.Text(2, y, fmt.Sprintf(" ended in 24h: %d ", len(v.done)), bold, w)
		y++
	}
	for i := range v.done {
		r := &v.done[i]
		if y+1 >= s.H {
			break
		}
		s.Text(0, y, r.name(), plain, nameW)
		tm := localTm(sys.SatI64(r.end))
		line := fmt.Sprintf("%02d:%02d %s cores %s/%s p95 %s  pk %s  %sWh%s", tm.Hour(), tm.Minute(),
			sys.PadR(jobDur(r.wall), 7), sys.ZF(r.coresAvg, 1), sys.ZF(r.resCores, 1), sys.ZF(r.coresP95, 1),
			human(r.memPeak, ""), sys.ZF(r.eWh, 1), v.costStr(r.eWh))
		over := r.resCores > 0 && r.coresP95 > r.resCores*1.1
		sty := dimSt
		if over {
			sty = fgc(ColYellow)
		}
		s.Text(nameW+1, y, line, sty, max(0, w-(nameW+1)))
		y++
	}
	foot := "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM"
	if v.macos {
		foot = "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
	}
	s.Text(0, s.H-1, foot, dimSt, w)
}
