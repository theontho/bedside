//go:build linux

package collect

import "testing"

func TestFsParseMounts(t *testing.T) {
	text := "/dev/nvme0n1p2 / ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/sda1 /mnt/a\\040b xfs rw 0 0\n" +
		"/dev/nvme0n1p1 /boot vfat rw 0 0\ntank/data /tank/data zfs rw 0 0\n"
	got := fsParseMounts(text, func(p string) (uint64, uint64, uint64, bool) { return 2 << 30, 1 << 30, 1 << 30, true })
	if len(got) != 3 || got[1].mount != "/mnt/a b" || got[2].key != "tank" || !got[2].zfs {
		t.Fatalf("%+v", got)
	}
	if fsUnescape("/mnt/a\\040b") != "/mnt/a b" {
		t.Fatal("unescape")
	}
}

func TestFsLive(t *testing.T) {
	var f Fs
	for _, p := range fsPickAll(fsList()) {
		t.Logf("%s %s key=%s devs=%s size=%d avail=%d", p.label, p.mount, p.key, fsDevs(p.key, p.zfs), p.size>>20, p.avail>>20)
	}
	_ = f
}
