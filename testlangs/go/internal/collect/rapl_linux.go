//go:build linux

package collect

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"syscall"
	"time"

	"vitals/internal/sys"
)

const (
	raplNone = iota
	raplDirect
	raplHelper
)

// Rapl reads CPU package/core energy from powercap directly (root) or
// through the vitals-rapl helper (cap_dac_read_search), one line per request.
type Rapl struct {
	mode    int
	files   [2]*os.File
	max     [2]uint64
	cmd     *exec.Cmd
	to      *os.File
	from    *os.File
	legacy  bool
	prev    [2]uint64
	hasPrev [2]bool
	prevNs  uint64
	problem string
	line    []byte
}

var raplZoneE = [2]string{"/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj"}
var raplZoneM = [2]string{"/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"}

func (r *Rapl) init() {
	if !sys.Exists(raplZoneE[0]) {
		r.problem = "no RAPL powercap zone"
		return
	}
	for i := 0; i < 2; i++ {
		if s, ok := sys.ReadSmall(raplZoneM[i]); ok {
			r.max[i], _ = ParseU64(s)
		}
	}
	if f, err := os.Open(raplZoneE[0]); err == nil {
		var tmp [32]byte
		if _, err := f.ReadAt(tmp[:], 0); err == nil || isEOF(err) {
			r.files[0] = f
			r.files[1], _ = os.Open(raplZoneE[1])
			r.mode = raplDirect
			return
		}
		f.Close()
	}
	r.spawnHelper()
}

func (r *Rapl) spawnHelper() {
	var paths []string
	if exe, err := os.Readlink("/proc/self/exe"); err == nil {
		paths = append(paths, filepath.Dir(exe)+"/vitals-rapl")
	}
	paths = append(paths, "/usr/local/bin/vitals-rapl")
	for _, p := range paths {
		if syscall.Access(p, 1) != nil { // X_OK
			continue
		}
		if r.tryHelper(p) {
			return
		}
	}
	r.problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)"
}

func (r *Rapl) tryHelper(path string) bool {
	inR, inW, err := os.Pipe()
	if err != nil {
		return false
	}
	outR, outW, err := os.Pipe()
	if err != nil {
		inR.Close()
		inW.Close()
		return false
	}
	cmd := &exec.Cmd{Path: path, Args: []string{path}, Env: []string{}, Stdin: inR, Stdout: outW}
	if err := cmd.Start(); err != nil {
		inR.Close()
		inW.Close()
		outR.Close()
		outW.Close()
		return false
	}
	inR.Close()
	outW.Close()
	r.cmd, r.to, r.from = cmd, inW, outR
	first, ok := r.readLine()
	if !ok {
		r.stopHelper()
		return false
	}
	if _, ok := ParseU64(first); !ok {
		r.stopHelper()
		return false
	}
	// probe the extended request; a legacy helper answers with one number
	resp, ok := r.request()
	if !ok {
		r.stopHelper()
		return false
	}
	r.legacy = len(Fields(resp)) < 4
	r.mode = raplHelper
	return true
}

func (r *Rapl) readLine() (string, bool) {
	r.line = r.line[:0]
	var buf [128]byte
	for len(r.line) < 128 {
		r.from.SetReadDeadline(time.Now().Add(500 * time.Millisecond))
		k, err := r.from.Read(buf[:128-len(r.line)])
		if k <= 0 || (err != nil && k == 0) {
			return "", false
		}
		r.line = append(r.line, buf[:k]...)
		if nl := bytes.IndexByte(r.line, '\n'); nl >= 0 {
			return string(bytes.Trim(r.line[:nl], " \r")), true
		}
	}
	return "", false
}

func (r *Rapl) request() (string, bool) {
	r.to.SetWriteDeadline(time.Now().Add(500 * time.Millisecond))
	if _, err := r.to.Write([]byte("z\n")); err != nil {
		return "", false
	}
	return r.readLine()
}

func (r *Rapl) stopHelper() {
	if r.to != nil {
		r.to.Close()
	}
	if r.from != nil {
		r.from.Close()
	}
	r.to, r.from = nil, nil
	if r.cmd != nil && r.cmd.Process != nil {
		r.cmd.Process.Signal(syscall.SIGTERM)
		r.cmd.Wait()
	}
	r.cmd = nil
	r.mode = raplNone
}

func (r *Rapl) close() {
	if r.mode == raplHelper {
		r.stopHelper()
	}
	for _, f := range r.files {
		if f != nil {
			f.Close()
		}
	}
}

// read returns the current (pkg, core) energy counters in microjoules.
func (r *Rapl) read() (e [2]uint64, ok [2]bool) {
	switch r.mode {
	case raplDirect:
		var buf [32]byte
		for i := 0; i < 2; i++ {
			if r.files[i] == nil {
				continue
			}
			n, err := r.files[i].ReadAt(buf[:], 0)
			if err != nil && !isEOF(err) {
				continue
			}
			e[i], ok[i] = ParseU64(string(bytes.Trim(buf[:n], " \n")))
		}
	case raplHelper:
		resp, good := r.request()
		if !good {
			r.stopHelper()
			r.problem = "vitals-rapl helper stopped answering"
			return
		}
		e, ok = parseHelperReply(resp, r.legacy, &r.max)
	}
	return
}

// parseHelperReply reads "<pkg_uj> <core_uj> <pkg_max> <core_max>" ("-" if
// absent; a legacy helper sends only pkg). Each token is read in place, so a
// missing core max never takes the package's.
func parseHelperReply(resp string, legacy bool, mx *[2]uint64) (e [2]uint64, ok [2]bool) {
	f := fieldIter{s: resp}
	x, _ := f.next()
	e[0], ok[0] = ParseU64(orStr(x, "-"))
	if legacy {
		return
	}
	x, _ = f.next()
	e[1], ok[1] = ParseU64(orStr(x, "-"))
	for i := range mx {
		x, _ = f.next()
		v, _ := ParseU64(orStr(x, "-"))
		if mx[i] == 0 {
			mx[i] = v
		}
	}
	return
}

// watts returns (pkg, core) power since the previous call.
func (r *Rapl) watts(nowNs uint64) (w [2]float64, ok [2]bool) {
	e, have := r.read()
	dt := float64(nowNs-r.prevNs) / 1e9
	for i := 0; i < 2; i++ {
		if have[i] && r.hasPrev[i] && dt > 0.05 {
			d := WrapDelta(e[i], r.prev[i], r.max[i])
			w[i], ok[i] = float64(d)/1e6/dt, true
		}
		r.prev[i], r.hasPrev[i] = e[i], have[i]
	}
	r.prevNs = nowNs
	return
}
