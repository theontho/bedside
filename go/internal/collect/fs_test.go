package collect

import "testing"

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
