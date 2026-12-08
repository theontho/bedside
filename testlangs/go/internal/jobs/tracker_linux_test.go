//go:build linux

package jobs

import (
	"fmt"
	"os"
	"testing"
	"time"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
	"vitals/internal/series"
)

// TestLiveHost watches the real cgroup tree for VITALS_JOBS_LIVE seconds
// (read-only: job files go to a temp dir) and prints the tracker's JSON.
func TestLiveHost(t *testing.T) {
	secs := os.Getenv("VITALS_JOBS_LIVE")
	if secs == "" {
		t.Skip("set VITALS_JOBS_LIVE=seconds")
	}
	var n int
	fmt.Sscan(secs, &n)
	home, _ := os.UserHomeDir()
	uid := os.Getuid()
	cfg := &config.Config{
		DataDir:       t.TempDir(),
		AgentCoordDir: home + "/.local/state/agent-coord",
		CgroupRoot:    fmt.Sprintf("/sys/fs/cgroup/user.slice/user-%d.slice/user@%d.service", uid, uid),
		JobsRetention: 180 * 86400,
	}
	reg := series.NewRegistry()
	col, err := collect.New(reg)
	if err != nil {
		t.Fatal(err)
	}
	defer col.Close()
	tr, err := NewTracker(cfg, col)
	if err != nil {
		t.Fatal(err)
	}
	var s series.Sample
	for i := 0; i < n; i++ {
		now := time.Now().Unix()
		s.Reset(reg.Count(), now)
		col.Sample(&s)
		tr.Tick(now, col)
		time.Sleep(time.Until(time.Unix(now+1, 0)))
	}
	var b codec.Buf
	tr.WriteJSON(&b, 1)
	fmt.Printf("leases=%d jobs=%d gpu=%v\n%s\n", len(tr.leases), len(tr.jobs), tr.gpu != nil, b.B)
	for _, j := range tr.jobs {
		r, _ := tr.Series(j.lease.ID)
		fmt.Printf("series %s: step=%d nb=%d\n", j.lease.ID, r.Step, r.Nb)
	}
	tr.Close()
}
