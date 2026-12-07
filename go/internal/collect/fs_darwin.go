//go:build darwin

package collect

import (
	"strings"
	"syscall"
)

const (
	mntLocal      = 0x1000
	mntDontBrowse = 0x100000
	mntNowait     = 2
)

func i8str(b []int8) string {
	s := make([]byte, 0, 32)
	for _, c := range b {
		if c == 0 {
			break
		}
		s = append(s, byte(c))
	}
	return string(s)
}

func fsList() []fsMnt {
	// as many entries as are mounted (getfsstat with no buffer counts them)
	want, err := syscall.Getfsstat(nil, mntNowait)
	if err != nil || want <= 0 {
		return nil
	}
	buf := make([]syscall.Statfs_t, want+16)
	cnt, err := syscall.Getfsstat(buf, mntNowait)
	if err != nil || cnt <= 0 {
		return nil
	}
	var out []fsMnt
	for i := range buf[:cnt] {
		st := &buf[i]
		if st.Flags&mntLocal == 0 {
			continue
		}
		mnt := i8str(st.Mntonname[:])
		from := i8str(st.Mntfromname[:])
		ty := i8str(st.Fstypename[:])
		if ty == "devfs" || ty == "autofs" {
			continue
		}
		// the sealed system volume and its siblings live under
		// /System/Volumes; "/" stands for the whole boot container
		if strings.HasPrefix(mnt, "/System/Volumes/") {
			continue
		}
		if st.Flags&mntDontBrowse != 0 && mnt != "/" {
			continue
		}
		if !strings.HasPrefix(from, "/dev/disk") {
			continue
		}
		// APFS container identity: /dev/diskNsM[sK] -> diskN
		dn := from[5:]
		e := 4
		for e < len(dn) && dn[e] >= '0' && dn[e] <= '9' {
			e++
		}
		key := dn
		if ty == "apfs" {
			key = dn[:e]
		}
		bs := uint64(st.Bsize)
		out = append(out, fsMnt{
			key: key, mount: mnt,
			size:  st.Blocks * bs,
			avail: st.Bavail * bs,
			used:  satSubU(st.Blocks, st.Bfree) * bs,
		})
	}
	return out
}

func fsDevs(key string, isZfs bool) string { return "" }
