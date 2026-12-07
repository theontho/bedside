package collect

import (
	"fmt"
	"strings"
	"testing"
)

func TestFsLabels(t *testing.T) {
	cases := []struct {
		mount string
		parts int
		want  string
	}{
		{"/", 1, "root"},
		{"/mnt/models", 1, "models"},
		{"/Volumes/My Disk", 1, "My_Disk"},
		{"/mnt/a/data", 2, "a-data"},
		{"/mnt/a/data", 5, "mnt-a-data"},
		{"", 1, "fs"},
	}
	for _, c := range cases {
		if got := fsLabelFor(c.mount, c.parts); got != c.want {
			t.Errorf("fsLabelFor(%q, %d) = %q, want %q", c.mount, c.parts, got, c.want)
		}
	}
	long := "/Volumes/" + string(make([]byte, 0)) + "x"
	for len(long) < 300 {
		long += "y"
	}
	if got := fsLabelFor(long, 1); len(got) != fsLabelMax {
		t.Errorf("long label length %d", len(got))
	}
}

func TestFsDistinctLabels(t *testing.T) {
	g := uint64(1) << 30
	mnts := []fsMnt{
		{key: "/dev/sda1", mount: "/mnt/a/data", size: 2 * g, avail: g, used: g},
		{key: "/dev/sdb1", mount: "/mnt/b/data", size: 2 * g, avail: g, used: g},
		{key: "/dev/sdc1", mount: "/srv/models", size: 2 * g, avail: g, used: g},
		{key: "/dev/sdd1", mount: "/x/data", size: 2 * g, avail: g, used: g},
		{key: "/dev/sde1", mount: "/y/data", size: 2 * g, avail: g, used: g},
		{key: "/dev/sdf1", mount: "/small", size: g / 2, avail: g / 4},
	}
	ps := fsPickAll(mnts)
	want := []string{"a-data", "b-data", "models", "x-data", "y-data"}
	if len(ps) != len(want) {
		t.Fatalf("got %d picks", len(ps))
	}
	for i, w := range want {
		if ps[i].label != w {
			t.Errorf("pick %d label %q, want %q", i, ps[i].label, w)
		}
	}
}

func TestFsZfsPool(t *testing.T) {
	g := uint64(1) << 30
	mnts := []fsMnt{
		{key: "tank", zfs: true, mount: "/tank/data", size: 10 * g, avail: 4 * g, used: 3 * g},
		{key: "tank", zfs: true, mount: "/tank", size: 5 * g, avail: 5 * g, used: 1 * g},
		{key: "/dev/sda1", mount: "/", size: 20 * g, avail: 10 * g, used: 10 * g},
		{key: "/dev/sda1", mount: "/home", size: 20 * g, avail: 10 * g, used: 10 * g},
	}
	ps := fsPickAll(mnts)
	if len(ps) != 2 || ps[0].label != "tank" || ps[0].mount != "/tank" || ps[0].size != 8*g || ps[0].avail != 4*g {
		t.Fatalf("zfs pick %+v", ps)
	}
	if ps[1].label != "root" || ps[1].mount != "/" {
		t.Fatalf("root pick %+v", ps[1])
	}
}

func TestFsLabelSuffixesFit(t *testing.T) {
	long := strings.Repeat("L", fsLabelMax)
	if s := fsSuffixed(long, 2); len(s) != fsLabelMax || !strings.HasSuffix(s, "L-2") {
		t.Fatal(s)
	}
	if fsSuffixed("data", 12) != "data-12" {
		t.Fatal()
	}
	path := "/" + strings.Repeat("m", 79)
	ps := fsPickAll([]fsMnt{
		{key: "/dev/sda1", mount: path, size: 2 << 30, avail: 1 << 30, used: 1 << 30},
		{key: "/dev/sdb1", mount: path, size: 2 << 30, avail: 1 << 30, used: 1 << 30},
	})
	if len(ps) != 2 || ps[0].label == ps[1].label || !strings.HasSuffix(ps[1].label, "-2") {
		t.Fatal(ps)
	}
}

func TestFsThreeAtTheSamePath(t *testing.T) {
	var m []fsMnt
	for _, k := range []string{"a", "b", "c", "d"} {
		m = append(m, fsMnt{key: "/dev/sd" + k + "1", mount: "/data", size: 2 << 30, avail: 1 << 30, used: 1 << 30})
	}
	ps := fsPickAll(m)
	for i, want := range []string{"data", "data-2", "data-3", "data-4"} {
		if ps[i].label != want {
			t.Fatal(i, ps[i].label)
		}
	}
}

func TestFsDiskListsAndUdev(t *testing.T) {
	var d []string
	for i := 0; i < 40; i++ {
		d = append(d, fmt.Sprintf("nvme%dn1", i))
	}
	if s := fsJoinDisks(d); strings.Count(s, ",") != 39 || !strings.HasSuffix(s, ",nvme39n1") {
		t.Fatal(s)
	}
	var rec strings.Builder
	for i := 0; i < 120; i++ {
		fmt.Fprintf(&rec, "S:disk/by-id/wwn-0x5000c500%08d-part1\n", i)
	}
	pool := strings.Repeat("p", 200)
	rec.WriteString("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=" + pool + "\n")
	if !fsZfsMemberOf(rec.String(), pool) || fsZfsMemberOf(rec.String(), "p") || fsZfsMemberOf("E:ID_FS_LABEL=tank\n", "tank") || !fsZfsMemberOf("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank", "tank") {
		t.Fatal("zfs member")
	}
}
