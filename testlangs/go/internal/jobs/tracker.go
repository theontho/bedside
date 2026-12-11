package jobs

// The tracker logic is OS-neutral so it can be tested against a fake cgroup
// tree or a fake process table; NewTracker (tracker_linux.go: cgroups,
// tracker_darwin.go: process trees) is the only way to get one in the daemon.
//
// macOS has no cgroups: every 2 s the tracker reads state.json when it
// changed, takes one process table snapshot and walks each lease's process
// tree from its pid (tree.go), summing proc_pid_rusage: CPU time (own plus
// reaped children), phys_footprint, disk bytes and ri_energy_nj. Pressure and
// GPU fields are unavailable there (null in the JSON).

import (
	"encoding/json"
	"errors"
	"io"
	"math"
	"os"
	"strconv"
	"strings"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
	"vitals/internal/store"
	"vitals/internal/sys"
)

const (
	gpuEvery = 10
	maxJobs  = 64
)

type gpuProc struct {
	pid  uint32
	used uint64
}

type gpuUtil struct {
	pid uint32
	sm  uint32
}

// gpus is the NVML view the tracker needs (nvml through the Linux collector).
type gpus interface {
	n() int
	procs(d int) []gpuProc
	utils(d int) []gpuUtil
}

type Lease struct {
	ID, Agent, Label, Repo, RunUnit, Unit string
	Cores, Mem, Granted                   float64
	GpuLock                               bool
	Locks                                 string
	Pid                                   int64 // macOS: root of the job's process tree (0: none)
}

type cpuStat = collect.CpuStat

type job struct {
	lease     Lease
	unit      string
	files     [8]*os.File // cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs
	start     int64
	seenStart int64
	lastSeen  int64

	prevCpu    *cpuStat
	prevIo     *[2]uint64
	prevPsi    [3]*uint64
	prevNs     uint64
	cpu        cpuStat
	io         [2]uint64
	psiUs      [3]uint64
	psiBase    [3]*uint64
	cpuBase    *cpuStat
	ioBase     *[2]uint64
	memPeak    uint64
	memSum     float64
	memN       uint64
	coresMax   float64
	hist       [256]uint32 // cores in 0.25 steps
	vramPeak   uint64
	smSum      float64
	smN        uint64
	gpuActiveS float64
	eCpuJ      float64
	eGpuJ      float64

	vramNow    uint64
	smNow      float64
	smSeen     bool
	cpuDeltaUs float64

	blockStart int64
	block      [ns][BlockSlots]int32
	blockUsed  bool
	last       [ns]int64
	spark      [60]float32 // cores, last 2 minutes
	sparkHead  int
	alive      bool

	// macOS: the lease's process tree
	tree      *procTree
	treeRoot  int32
	treeStart uint64    // the root's start time (µs), 0 until seen
	lifeBase  [2]uint64 // tree CPU (ns) from before the grant
	prevE     *uint64   // energy counter (nJ) at the previous tick
}

func (j *job) clearBlock(start int64) {
	j.blockStart = start
	for s := range j.block {
		for i := range j.block[s] {
			j.block[s][i] = math.MinInt32
		}
	}
	j.blockUsed = false
}

func newJob(l Lease, unit string, now int64) *job {
	j := &job{lease: l, unit: unit, start: now, seenStart: now, lastSeen: now, alive: true}
	j.start = grantTime(l.Granted, now)
	for i := range j.last {
		j.last[i] = codec.Missing
	}
	for i := range j.spark {
		j.spark[i] = float32(math.NaN())
	}
	j.clearBlock(alignDown(now))
	return j
}

func alignDown(t int64) int64 { return store.FloorDiv(t, Interval) * Interval }

// Tracker follows running agent-coord jobs (Linux cgroups, macOS process trees).
type Tracker struct {
	cfg           *config.Config
	gpu           gpus
	jobs          []*job
	leases        []Lease
	stateMtime    int64
	stateCheck    uint64
	accBusyUs     float64
	accPkgJ       float64
	accPkgOK      bool
	accGpuJ       [collect.MaxGpus]float64
	lastGpuQ      int64
	lastPersist   int64
	lastRetention int64
	dir           string
	scratch       codec.Scratch
	buf           []byte
	nowFn         func() int64
	src           procSource // macOS: process trees instead of cgroups
	procs         []procEntry
}

func newTracker(cfg *config.Config, g gpus) (*Tracker, error) {
	dir := cfg.DataDir + "/jobs"
	if err := sys.Mkdirp(dir); err != nil {
		return nil, err
	}
	return &Tracker{cfg: cfg, gpu: g, dir: dir, buf: make([]byte, 4096), nowFn: sys.Now}, nil
}

// Close persists the live accumulators and flushes open blocks.
func (t *Tracker) Close() {
	t.persist()
	for _, j := range t.jobs {
		t.flushBlock(j)
		closeJob(j)
	}
	t.jobs = nil
}

// ------------------------------------------------------------ agent-coord state

func jstr(v any) string {
	s, _ := v.(string)
	return s
}

func jnum(v any) float64 {
	switch x := v.(type) {
	case float64:
		return x
	case json.Number:
		f, _ := x.Float64()
		return f
	}
	return 0
}

// parseLeases decodes the leases array of state.json.
func parseLeases(data []byte) ([]Lease, bool) {
	sl := leasesSlice(data)
	if sl == nil {
		return nil, false
	}
	var arr []any
	if err := json.Unmarshal(sl, &arr); err != nil {
		return nil, false
	}
	var out []Lease
	for _, x := range arr {
		o, ok := x.(map[string]any)
		if !ok {
			continue
		}
		l := Lease{
			ID: strCut(jstr(o["id"])), Agent: strCut(jstr(o["agent"])), Label: strCut(jstr(o["label"])),
			Repo: strCut(jstr(o["repo"])), RunUnit: strCut(jstr(o["run_unit"])), Unit: strCut(jstr(o["unit"])),
			Cores: jnum(o["cores"]), Mem: jnum(o["mem"]), Granted: jnum(o["granted"]),
		}
		if pid := jnum(o["pid"]); pid >= 1 && pid <= math.MaxInt32 {
			l.Pid = int64(pid)
		}
		if lk, ok := o["locks"].([]any); ok {
			// joined into a 96-byte buffer as in Zig: stop at the first
			// lock that does not fit
			var lb []byte
			for _, it := range lk {
				s, ok := it.(string)
				if !ok {
					continue
				}
				if s == "gpu" {
					l.GpuLock = true
				}
				sep := ""
				if len(lb) > 0 {
					sep = ","
				}
				if len(lb)+len(sep)+len(s) > 96 {
					break
				}
				lb = append(append(lb, sep...), s...)
			}
			l.Locks = string(lb)
		}
		if l.ID != "" {
			out = append(out, l)
		}
	}
	return out, true
}

// refreshLeases rereads state.json when it changed (checked at most every 60 s
// unless forced).
func (t *Tracker) refreshLeases(force bool) {
	now := sys.MonoNs()
	if !force && t.stateCheck != 0 && now-t.stateCheck < 60e9 {
		return
	}
	t.stateCheck = now
	path := t.cfg.AgentCoordDir + "/state.json"
	mt, ok := sys.MtimeNs(path)
	if !ok || mt == t.stateMtime {
		return
	}
	data, err := sys.ReadFileMax(path, 64<<20)
	if err != nil {
		return
	}
	ls, ok := parseLeases(data)
	if !ok {
		return
	}
	t.leases = ls
	t.stateMtime = mt
}

func (t *Tracker) findLease(id string) (Lease, bool) {
	for _, l := range t.leases {
		if l.ID == id {
			return l, true
		}
	}
	return Lease{}, false
}

func (t *Tracker) findLeaseByUnit(unit string) (Lease, bool) {
	for _, l := range t.leases {
		if (l.RunUnit != "" && l.RunUnit == unit) || (l.Unit != "" && l.Unit == unit) {
			return l, true
		}
	}
	return Lease{}, false
}

// ------------------------------------------------------------ discovery

func (t *Tracker) findJob(unit string) *job {
	for _, j := range t.jobs {
		if j.unit == unit {
			return j
		}
	}
	return nil
}

func (t *Tracker) discover(now int64) {
	root := t.cfg.CgroupRoot
	for _, sliceName := range sys.ListDirSorted(root) {
		if !strings.HasSuffix(sliceName, ".slice") {
			continue
		}
		sdir := root + "/" + sliceName
		for _, unit := range sys.ListDirSorted(sdir) {
			isScope := strings.HasPrefix(unit, "agent-coord-L") && strings.HasSuffix(unit, ".scope")
			isService := strings.HasSuffix(unit, ".service") && unit != "agent-coord.service"
			if !isScope && !isService {
				continue
			}
			if !strFits(unit) {
				continue // a unit is kept whole so findJob matches it again
			}
			if j := t.findJob(unit); j != nil {
				j.lastSeen = now
				continue
			}
			var lease Lease
			if isScope {
				rest := unit[len("agent-coord-"):]
				id := rest
				if d := strings.IndexByte(rest, '-'); d >= 0 {
					id = rest[:d]
				}
				l, ok := t.findLease(id)
				if !ok {
					t.refreshLeases(true)
					l, ok = t.findLease(id)
				}
				if !ok {
					l = Lease{ID: id}
				}
				lease = l
			} else {
				l, ok := t.findLeaseByUnit(unit)
				if !ok {
					continue
				}
				lease = l
			}
			if len(t.jobs) >= maxJobs {
				return
			}
			t.addJob(lease, unit, sdir+"/"+unit, now)
		}
	}
}

func (t *Tracker) addJob(lease Lease, unit, cdir string, now int64) {
	// a restarted managed unit keeps its lease: reuse the finished entry
	if lease.ID != "" {
		for _, j := range t.jobs {
			if j.lease.ID == lease.ID {
				closeJob(j)
				j.unit = unit
				j.alive = true
				j.prevCpu, j.prevIo, j.prevPsi = nil, nil, [3]*uint64{}
				j.cpuBase, j.ioBase, j.psiBase = nil, nil, [3]*uint64{}
				openFiles(j, cdir)
				return
			}
		}
	}
	j := newJob(lease, unit, now)
	openFiles(j, cdir)
	t.jobs = append(t.jobs, j)
	t.restore(j)
}

var cgFiles = [8]string{"cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"}

func openFiles(j *job, cdir string) {
	for i, f := range cgFiles {
		fh, err := sys.OpenRead(cdir + "/" + f)
		if err == nil {
			j.files[i] = fh
		}
	}
}

func closeJob(j *job) {
	for i, f := range j.files {
		if f != nil {
			f.Close()
			j.files[i] = nil
		}
	}
}

// ------------------------------------------------------------ sampling

func (t *Tracker) tick(now int64, sh *collect.Shared) {
	if t.src != nil {
		if store.FloorDiv(now, Interval)*Interval != now {
			return
		}
		t.tickTrees(now)
		t.endTick(now)
		return
	}
	t.accBusyUs += sh.BusyUs
	if sh.HasPkg {
		t.accPkgJ += sh.PkgW * sh.DtS
		t.accPkgOK = true
	}
	for i := range sh.GpuW {
		if sh.HasGpu[i] {
			t.accGpuJ[i] += sh.GpuW[i] * sh.DtS
		}
	}
	if store.FloorDiv(now, Interval)*Interval != now {
		return
	}
	t.refreshLeases(false)
	t.discover(now)
	nowNs := sys.MonoNs()
	totalJobCpu := 0.0
	for _, j := range t.jobs {
		if !j.alive {
			continue
		}
		t.sampleJob(j, now, nowNs)
		totalJobCpu += j.cpuDeltaUs
	}
	t.sampleGpu(now)
	// energy apportioning
	busy := max(t.accBusyUs, totalJobCpu)
	smTotal := 0.0
	lockHolders := 0
	for _, j := range t.jobs {
		if !j.alive {
			continue
		}
		if j.smSeen {
			smTotal += j.smNow
		}
		if j.lease.GpuLock {
			lockHolders++
		}
	}
	gpuJ := 0.0
	for _, x := range t.accGpuJ {
		gpuJ += x
	}
	for _, j := range t.jobs {
		if !j.alive {
			continue
		}
		ej, eg := 0.0, 0.0
		if t.accPkgOK && busy > 0 {
			ej = t.accPkgJ * (j.cpuDeltaUs / busy)
		}
		if smTotal > 0 {
			eg = gpuJ * (j.smNow / smTotal)
		} else if lockHolders > 0 && j.lease.GpuLock {
			eg = gpuJ / float64(lockHolders)
		}
		j.eCpuJ += ej
		j.eGpuJ += eg
		t.record(j, now, sW, sys.RoundI64((ej+eg)/Interval*10))
		if j.vramNow > 0 || j.smSeen {
			t.record(j, now, sVram, int64(j.vramNow>>20))
			t.record(j, now, sSm, sys.RoundI64(j.smNow))
		}
	}
	t.accBusyUs, t.accPkgJ, t.accPkgOK = 0, 0, false
	t.accGpuJ = [collect.MaxGpus]float64{}
	t.endTick(now)
}

// endTick drops finished jobs (summary line), persists and applies retention.
func (t *Tracker) endTick(now int64) {
	// finished jobs: cgroup (or process tree) gone
	for i := 0; i < len(t.jobs); {
		j := t.jobs[i]
		if !j.alive && now-j.lastSeen > 10 {
			t.finish(j, now)
			t.jobs[i] = t.jobs[len(t.jobs)-1]
			t.jobs = t.jobs[:len(t.jobs)-1]
		} else {
			i++
		}
	}
	if now-t.lastPersist >= 60 {
		t.persist()
		t.lastPersist = now
	}
	if now-t.lastRetention >= 86400 {
		t.retention(now)
		t.lastRetention = now
	}
}

func (t *Tracker) read(f *os.File) (string, bool) {
	if f == nil {
		return "", false
	}
	n := 0
	for {
		if n == len(t.buf) {
			t.buf = append(t.buf, make([]byte, len(t.buf))...)
		}
		k, err := f.ReadAt(t.buf[n:], int64(n))
		n += k
		if err != nil {
			if isEOF(err) {
				break
			}
			return "", false
		}
		if k == 0 {
			break
		}
	}
	return string(t.buf[:n]), true
}

func satSub(a, b uint64) uint64 {
	if a < b {
		return 0
	}
	return a - b
}

func (t *Tracker) sampleJob(j *job, now int64, nowNs uint64) {
	dt := 0.0
	if j.prevNs > 0 {
		dt = float64(nowNs-j.prevNs) / 1e9
	}
	j.cpuDeltaUs = 0
	text, ok := t.read(j.files[0])
	if !ok {
		j.alive = false
		return
	}
	j.lastSeen = now
	t.recordCpu(j, now, dt, collect.ParseCpuStat(text))
	if m, ok := t.read(j.files[1]); ok {
		if cur, ok := collect.ParseU64(strings.Trim(m, " \n")); ok {
			t.recordMem(j, now, cur)
		}
	}
	if m, ok := t.read(j.files[2]); ok {
		if pk, ok := collect.ParseU64(strings.Trim(m, " \n")); ok {
			j.memPeak = max(j.memPeak, pk)
		}
	}
	if m, ok := t.read(j.files[3]); ok {
		t.recordIo(j, now, dt, collect.ParseIoStat(m))
	}
	for k := 0; k < 3; k++ {
		text, ok := t.read(j.files[4+k])
		if !ok {
			continue
		}
		ps := collect.ParsePressure(text)
		if !ps.HasSome {
			continue
		}
		v := ps.SomeUs
		if j.psiBase[k] == nil {
			b := v
			j.psiBase[k] = &b
		}
		if p := j.prevPsi[k]; p != nil && dt > 0 {
			t.record(j, now, sPsiCpu+k, sys.RoundI64(min(100, float64(satSub(v, *p))/(dt*1e4))))
		}
		pv := v
		j.prevPsi[k] = &pv
		j.psiUs[k] = v
	}
	j.prevNs = nowNs
}

// recordCpu takes a job's cumulative CPU: the cpu and cpu.sys series, peaks,
// sparkline.
func (t *Tracker) recordCpu(j *job, now int64, dt float64, cs cpuStat) {
	if j.cpuBase == nil {
		c := cs
		j.cpuBase = &c
	}
	if p := j.prevCpu; p != nil && dt > 0 {
		d := float64(satSub(cs.UsageUs, p.UsageUs))
		j.cpuDeltaUs = d
		cores := d / 1e6 / dt
		t.record(j, now, sCpu, sys.RoundI64(cores*100))
		t.record(j, now, sCpuSys, sys.RoundI64(float64(satSub(cs.SystemUs, p.SystemUs))/1e6/dt*100))
		j.coresMax = max(j.coresMax, cores)
		j.hist[int(min(255, math.Round(cores*4)))]++
		j.spark[j.sparkHead] = float32(cores)
		j.sparkHead = (j.sparkHead + 1) % len(j.spark)
	}
	c := cs
	j.prevCpu = &c
	j.cpu = cs
}

// recordMem takes the memory in use now (bytes): the mem series, average and
// peak.
func (t *Tracker) recordMem(j *job, now int64, cur uint64) {
	t.record(j, now, sMem, int64(cur>>20))
	j.memSum += float64(cur)
	j.memN++
	j.memPeak = max(j.memPeak, cur)
}

// recordIo takes the cumulative disk bytes read and written: the io.r and io.w
// series.
func (t *Tracker) recordIo(j *job, now int64, dt float64, io [2]uint64) {
	if j.ioBase == nil {
		b := io
		j.ioBase = &b
	}
	if p := j.prevIo; p != nil && dt > 0 {
		t.record(j, now, sIoR, int64(collect.Sig(float64(satSub(io[0], p[0]))/1024/dt, 2)))
		t.record(j, now, sIoW, int64(collect.Sig(float64(satSub(io[1], p[1]))/1024/dt, 2)))
	}
	p := io
	j.prevIo = &p
	j.io = io
}

// ------------------------------------------------------------ macOS trees

func (t *Tracker) jobOfLease(id string) *job {
	for _, j := range t.jobs {
		if j.lease.ID == id {
			return j
		}
	}
	return nil
}

func treeUnit(l Lease) string {
	if l.RunUnit != "" {
		return l.RunUnit
	}
	if l.Unit != "" {
		return l.Unit
	}
	return "pid-" + sys.Itoa(l.Pid)
}

func (t *Tracker) sampleTree(j *job, now int64, nowNs uint64) {
	tr := j.tree
	if j.treeStart == 0 {
		for _, p := range t.procs {
			if p.pid == j.treeRoot {
				j.treeStart = p.startUs
			}
		}
		if j.treeStart == 0 {
			j.alive = false
			return
		}
	}
	if !tr.sample(t.procs, j.treeRoot, j.treeStart, t.src.read) {
		j.alive = false
		return
	}
	j.lastSeen = now
	dt := 0.0
	if j.prevNs > 0 {
		dt = float64(nowNs-j.prevNs) / 1e9
	}
	j.cpuDeltaUs = 0
	// a root older than the grant (hold --pid of a shell): its earlier CPU
	// time is not the job's
	if j.cpuBase == nil {
		rootS := float64(j.treeStart) / 1e6
		if j.lease.Granted > 0 && rootS < j.lease.Granted-2 {
			j.lifeBase = [2]uint64{tr.u, tr.s}
		}
	}
	var cs cpuStat
	cs.UserUs = satSub(tr.u, j.lifeBase[0]) / 1000
	cs.SystemUs = satSub(tr.s, j.lifeBase[1]) / 1000
	cs.UsageUs = cs.UserUs + cs.SystemUs
	t.recordCpu(j, now, dt, cs)
	t.recordMem(j, now, tr.mem)
	t.recordIo(j, now, dt, [2]uint64{tr.rd, tr.wr})
	if tr.hasE {
		if j.prevE != nil && dt > 0 {
			ej := float64(satSub(tr.e, *j.prevE)) / 1e9
			j.eCpuJ += ej
			t.record(j, now, sW, sys.RoundI64(ej/dt*10))
		}
		e := tr.e
		j.prevE = &e
	}
	j.prevNs = nowNs
}

// tickTrees makes leases with a pid jobs and walks each job's process tree in
// one process table snapshot.
func (t *Tracker) tickTrees(now int64) {
	t.refreshLeases(true)
	for _, j := range t.jobs {
		j.alive = false
	}
	wantNew := false
	for _, l := range t.leases {
		if l.Pid <= 0 {
			continue
		}
		j := t.jobOfLease(l.ID)
		if j == nil {
			wantNew = true
			continue
		}
		if int64(j.treeRoot) != l.Pid {
			// the lease's pid changed (a restarted unit or pidfile): follow
			// the new tree; the job's totals keep counting
			j.treeRoot = int32(l.Pid)
			j.treeStart = 0
			j.tree.members = j.tree.members[:0]
			j.unit = strCut(treeUnit(l))
		}
		j.alive = true
	}
	any := wantNew
	for _, j := range t.jobs {
		any = any || j.alive
	}
	if !any {
		return
	}
	var ok bool
	if t.procs, ok = t.src.load(t.procs[:0]); !ok {
		return
	}
	// a lease becomes a job once its process is seen (a lease whose process
	// has ended is not tracked again)
	if wantNew {
		for _, l := range t.leases {
			if l.Pid <= 0 || t.jobOfLease(l.ID) != nil {
				continue
			}
			if len(t.jobs) >= maxJobs {
				break
			}
			seen := false
			for _, p := range t.procs {
				seen = seen || int64(p.pid) == l.Pid
			}
			if !seen {
				continue
			}
			j := newJob(l, strCut(treeUnit(l)), now)
			j.tree = &procTree{}
			j.treeRoot = int32(l.Pid)
			t.jobs = append(t.jobs, j)
			t.restore(j)
		}
	}
	nowNs := sys.MonoNs()
	for _, j := range t.jobs {
		if j.alive {
			t.sampleTree(j, now, nowNs)
		}
	}
}

// sampleGpu maps NVML per-process VRAM and SM utilisation to jobs through
// /proc/PID/cgroup. The per-process queries cost ~1.5 ms each, so they run
// every 10 s (and only while a job runs); values are held in between.
func (t *Tracker) sampleGpu(now int64) {
	if t.gpu == nil {
		return
	}
	any := false
	for _, j := range t.jobs {
		any = any || j.alive
	}
	if any && now-t.lastGpuQ >= gpuEvery {
		t.lastGpuQ = now
		for _, j := range t.jobs {
			j.vramNow, j.smNow, j.smSeen = 0, 0, false
		}
		for d := 0; d < t.gpu.n(); d++ {
			for _, p := range t.gpu.procs(d) {
				if j := t.jobOfPid(p.pid); j != nil && p.used < 1<<50 {
					j.vramNow += p.used
				}
			}
			// several samples per pid are possible: average them per pid
			ps := t.gpu.utils(d)
			for k, u := range ps {
				dup := false
				for _, e := range ps[:k] {
					dup = dup || e.pid == u.pid
				}
				if dup {
					continue
				}
				sum, cnt := 0.0, 0.0
				for _, e := range ps[k:] {
					if e.pid == u.pid {
						sum += float64(e.sm)
						cnt++
					}
				}
				if j := t.jobOfPid(u.pid); j != nil {
					j.smNow += sum / cnt
					j.smSeen = true
				}
			}
		}
		for _, j := range t.jobs {
			j.smNow = min(j.smNow, 100)
		}
	}
	for _, j := range t.jobs {
		if !j.alive {
			continue
		}
		j.vramPeak = max(j.vramPeak, j.vramNow)
		if j.smSeen {
			j.smSum += j.smNow
			j.smN++
			if j.smNow > 0 {
				j.gpuActiveS += Interval
			}
		}
	}
}

// jobOfPid finds the live job whose cgroup contains pid. The unit must be a
// whole path component (Zig matched any substring, so "a.service" also
// claimed "xa.service").
func (t *Tracker) jobOfPid(pid uint32) *job {
	b, err := sys.ReadFile("/proc/" + strconv.FormatUint(uint64(pid), 10) + "/cgroup")
	if err != nil {
		return nil
	}
	cg, ok := collect.CgroupV2Path(string(b))
	if !ok {
		return nil
	}
	return t.jobOfCgroup(cg)
}

func (t *Tracker) jobOfCgroup(cg string) *job {
	for _, j := range t.jobs {
		if !j.alive {
			continue
		}
		u := "/" + j.unit
		if i := strings.Index(cg, u); i >= 0 {
			rest := cg[i+len(u):]
			if rest == "" || rest[0] == '/' {
				return j
			}
		}
	}
	return nil
}

func (t *Tracker) record(j *job, now int64, s int, v int64) {
	if now >= j.blockStart+BlockSlots*Interval {
		t.flushBlock(j)
		j.clearBlock(alignDown(now))
	}
	if now < j.blockStart {
		return
	}
	slot := (now - j.blockStart) / Interval
	j.block[s][slot] = int32(max(math.MinInt32+1, min(math.MaxInt32, v)))
	j.blockUsed = true
	j.last[s] = v
}

// ------------------------------------------------------------ files

// flushBlock appends the job's current block to jobs/<day>.vjs.
func (t *Tracker) flushBlock(j *job) {
	if !j.blockUsed {
		return
	}
	var p codec.Buf
	encodeBlock(&p, &t.scratch, j.lease.ID, j.unit, j.blockStart, &j.block)
	path := t.dir + "/" + strconv.FormatInt(dayStart(j.blockStart), 10) + ".vjs"
	if appendFileSync(path, frame(p.B)) != nil {
		return
	}
	j.blockUsed = false
}

func (t *Tracker) finish(j *job, now int64) {
	t.flushBlock(j)
	closeJob(j)
	var b codec.Buf
	summaryJSON(&b, j, now)
	b.Byte('\n')
	appendFileSync(t.dir+"/"+monthName(now)+".jsonl", b.B)
}

// persist saves live accumulators so a daemon restart keeps job energy and peaks.
func (t *Tracker) persist() {
	var b codec.Buf
	for _, j := range t.jobs {
		if !j.alive {
			continue
		}
		b.String(j.unit + " " + sys.Itoa(j.start) + " " + sys.ZF(j.eCpuJ, 3) + " " + sys.ZF(j.eGpuJ, 3) + " " +
			sys.ZF(j.coresMax, 3) + " " + sys.Utoa(j.memPeak) + " " + sys.Utoa(j.vramPeak) + " " +
			sys.ZF(j.smSum, 1) + " " + sys.Utoa(j.smN) + " " + sys.ZF(j.gpuActiveS, 1) + "\n")
	}
	sys.WriteAtomic(t.dir, "live.state", b.B)
}

func (t *Tracker) restore(j *job) {
	data, err := sys.ReadFileMax(t.dir+"/live.state", 1<<20)
	if err != nil {
		return
	}
	for _, line := range strings.Split(string(data), "\n") {
		f := strings.FieldsFunc(line, func(r rune) bool { return r == ' ' })
		if len(f) == 0 || f[0] != j.unit {
			continue
		}
		get := func(i int) string {
			if i < len(f) {
				return f[i]
			}
			return "0"
		}
		pf := func(i int) float64 {
			v, err := strconv.ParseFloat(get(i), 64)
			if err != nil || math.IsNaN(v) || math.IsInf(v, 0) {
				return 0
			}
			return v
		}
		pu := func(i int) uint64 { v, _ := strconv.ParseUint(get(i), 10, 64); return v }
		if s, err := strconv.ParseInt(get(1), 10, 64); err == nil {
			if saneTime(s) {
				j.start = s
			}
		}
		j.eCpuJ, j.eGpuJ, j.coresMax = pf(2), pf(3), pf(4)
		j.memPeak, j.vramPeak = pu(5), pu(6)
		j.smSum, j.smN, j.gpuActiveS = pf(7), pu(8), pf(9)
		return
	}
}

func (t *Tracker) retention(now int64) {
	for _, name := range retentionNames(t.dir, satSubI(now, t.cfg.JobsRetention)) {
		os.Remove(t.dir + "/" + name)
	}
}

// ------------------------------------------------------------ API

// WriteJSON writes {"live":[...],"done":[...]}: live jobs plus summaries of
// jobs that ended since `since` (none when since is 0).
func (t *Tracker) WriteJSON(out *codec.Buf, since int64) {
	now := t.nowFn()
	out.String(`{"live":[`)
	first := true
	for _, j := range t.jobs {
		if !j.alive {
			continue
		}
		if !first {
			out.Byte(',')
		}
		first = false
		liveJSON(out, j, now)
	}
	out.String(`],"done":[`)
	if since > 0 {
		AppendSummaries(t.dir, since, out)
	}
	// agent-coord is optional: say whether its state file exists
	if _, err := os.Stat(t.cfg.AgentCoordDir + "/state.json"); err == nil {
		out.String(`],"agent_coord":true}`)
	} else {
		out.String(`],"agent_coord":false}`)
	}
}

// Series returns one job's series (by lease id or unit).
func (t *Tracker) Series(key string) (*store.Result, error) {
	// An empty key is no error (as Zig): it matches live jobs and stored
	// blocks without a unit or lease id, and otherwise gives an empty result.
	var live *job
	for _, j := range t.jobs {
		if j.lease.ID == key || j.unit == key {
			live = j
		}
	}
	hint := int64(0)
	if live != nil {
		hint = live.start
	}
	res := ReadJobSeries(t.dir, key, hint, t.nowFn())
	if live != nil && live.blockUsed {
		for s := 0; s < ns; s++ {
			res.AddRawSlots(s, live.blockStart, Interval, live.block[s][:], SeriesScales[s])
		}
	}
	return res, nil
}

// ------------------------------------------------------------ JSON

func kv(b *codec.Buf, key, val string) {
	b.Byte(',')
	JSONStr(b, key)
	b.Byte(':')
	b.String(val)
}

func coresP95(j *job) float64 {
	var n uint64
	for _, x := range j.hist {
		n += uint64(x)
	}
	if n == 0 {
		return 0
	}
	target := (n*95 + 99) / 100
	var acc uint64
	for i, x := range j.hist {
		acc += uint64(x)
		if acc >= target {
			return float64(i) / 4
		}
	}
	return j.coresMax
}

func commonJSON(b *codec.Buf, j *job, now int64) {
	b.String(`{"v":1,"lease":`)
	JSONStr(b, j.lease.ID)
	b.String(`,"unit":`)
	JSONStr(b, j.unit)
	b.String(`,"label":`)
	JSONStr(b, j.lease.Label)
	b.String(`,"as":`)
	JSONStr(b, j.lease.Agent)
	b.String(`,"repo":`)
	JSONStr(b, j.lease.Repo)
	b.String(`,"locks":`)
	JSONStr(b, j.lease.Locks)
	kv(b, "start", sys.Itoa(j.start))
	kv(b, "wall", sys.Itoa(now-j.start))
	kv(b, "res_cores", sys.ZF(j.lease.Cores, 2))
	kv(b, "res_mem", sys.ZF(j.lease.Mem, 0))
	base := j.cpu
	if j.cpuBase != nil {
		base = *j.cpuBase
	}
	userS := float64(satSub(j.cpu.UserUs, base.UserUs)) / 1e6
	sysS := float64(satSub(j.cpu.SystemUs, base.SystemUs)) / 1e6
	// CPU time since the cgroup was created when we saw it from the start
	totalUser := float64(j.cpu.UserUs) / 1e6
	totalSys := float64(j.cpu.SystemUs) / 1e6
	kv(b, "cpu_user_s", sys.ZF(totalUser, 1))
	kv(b, "cpu_sys_s", sys.ZF(totalSys, 1))
	kv(b, "cpu_seen_s", sys.ZF(userS+sysS, 1))
	wall := float64(max(now-j.start, 1))
	// without a grant time the cgroup may predate what we saw: use observed CPU only
	avg := (userS + sysS) / float64(max(now-j.seenStart, 1))
	if j.lease.Granted > 0 {
		avg = (totalUser + totalSys) / wall
	}
	kv(b, "cores_avg", sys.ZF(avg, 2))
	kv(b, "cores_p95", sys.ZF(coresP95(j), 2))
	kv(b, "cores_max", sys.ZF(j.coresMax, 2))
	kv(b, "mem_peak", sys.Utoa(j.memPeak))
	memAvg := 0.0
	if j.memN > 0 {
		memAvg = j.memSum / float64(j.memN)
	}
	kv(b, "mem_avg", sys.ZF(memAvg, 0))
	kv(b, "io_r", sys.Utoa(j.io[0]))
	kv(b, "io_w", sys.Utoa(j.io[1]))
	if j.tree != nil {
		// macOS process trees: no pressure, no per-process GPU
		b.String(`,"psi_cpu_s":null,"psi_mem_s":null,"psi_io_s":null,"vram_peak":null,"sm_avg":null,"gpu_active_s":null`)
	} else {
		kv(b, "psi_cpu_s", sys.ZF(float64(j.psiUs[0])/1e6, 1))
		kv(b, "psi_mem_s", sys.ZF(float64(j.psiUs[1])/1e6, 1))
		kv(b, "psi_io_s", sys.ZF(float64(j.psiUs[2])/1e6, 1))
		kv(b, "vram_peak", sys.Utoa(j.vramPeak))
		smAvg := 0.0
		if j.smN > 0 {
			smAvg = j.smSum / float64(j.smN)
		}
		kv(b, "sm_avg", sys.ZF(smAvg, 1))
		kv(b, "gpu_active_s", sys.ZF(j.gpuActiveS, 0))
	}
	kv(b, "e_cpu_wh", sys.ZF(j.eCpuJ/3600, 3))
	kv(b, "e_gpu_wh", sys.ZF(j.eGpuJ/3600, 3))
	kv(b, "e_wh", sys.ZF((j.eCpuJ+j.eGpuJ)/3600, 3))
}

func summaryJSON(b *codec.Buf, j *job, now int64) {
	commonJSON(b, j, now)
	kv(b, "end", sys.Itoa(now))
	b.Byte('}')
}

func liveJSON(b *codec.Buf, j *job, now int64) {
	commonJSON(b, j, now)
	b.String(`,"now":{`)
	first := true
	for s := 0; s < ns; s++ {
		if j.last[s] == codec.Missing {
			continue
		}
		if !first {
			b.Byte(',')
		}
		first = false
		JSONStr(b, SeriesNames[s])
		b.Byte(':')
		b.String(sys.ZF(float64(j.last[s])/float64(SeriesScales[s]), -1))
	}
	b.String(`},"spark":[`)
	for i := range j.spark {
		if i > 0 {
			b.Byte(',')
		}
		x := j.spark[(j.sparkHead+i)%len(j.spark)]
		if x != x {
			b.String("null")
		} else {
			b.String(sys.ZF32(x, 2))
		}
	}
	b.String("]}")
}

// Tick is called every daemon tick (1 s); jobs are sampled every 2 s.
func (t *Tracker) Tick(now int64, col collect.Collector) error {
	t.tick(now, col.Shared())
	return nil
}

func isEOF(err error) bool { return errors.Is(err, io.EOF) }
