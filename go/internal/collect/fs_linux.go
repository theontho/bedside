//go:build linux

package collect

import (
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
)

var fsLinuxTypes = map[string]bool{
	"ext2": true, "ext3": true, "ext4": true, "xfs": true, "btrfs": true, "f2fs": true,
	"bcachefs": true, "zfs": true, "ntfs3": true, "ntfs": true, "exfat": true, "fuseblk": true,
	"vfat": true, "jfs": true, "reiserfs": true,
}

func fsList() []fsMnt {
	// the mount table can be large (containers, snaps): read it whole
	text, err := os.ReadFile("/proc/self/mounts")
	if err != nil {
		return nil
	}
	return fsParseMounts(string(text), func(path string) (size, avail, used uint64, ok bool) {
		var st syscall.Statfs_t
		if syscall.Statfs(path, &st) != nil {
			return 0, 0, 0, false
		}
		bs := uint64(st.Bsize)
		if st.Frsize > 0 {
			bs = uint64(st.Frsize)
		}
		return st.Blocks * bs, st.Bavail * bs, satSubU(st.Blocks, st.Bfree) * bs, true
	})
}

// fsParseMounts turns /proc/self/mounts text into mounts, using statfs for
// sizes (a parameter so tests can use fixtures).
func fsParseMounts(text string, statfs func(string) (uint64, uint64, uint64, bool)) []fsMnt {
	var out []fsMnt
	for _, line := range strings.Split(text, "\n") {
		f := strings.FieldsFunc(line, func(r rune) bool { return r == ' ' })
		if len(f) < 3 {
			continue
		}
		dev, mntEsc, ty := f[0], f[1], f[2]
		if mntEsc == "/boot" || mntEsc == "/efi" || strings.HasPrefix(mntEsc, "/boot/") {
			continue
		}
		if !fsLinuxTypes[ty] {
			continue
		}
		// a path too long for Zig's 1024-byte buffer is skipped (Zig would
		// otherwise measure the cut path)
		mnt := fsUnescape(mntEsc)
		if len(mnt) > fsPathMax {
			continue
		}
		size, avail, used, ok := statfs(mnt)
		if !ok {
			continue
		}
		m := fsMnt{key: dev, mount: mnt, size: size, avail: avail, used: used}
		if ty == "zfs" {
			pool := dev
			if k := strings.IndexByte(dev, '/'); k >= 0 {
				pool = dev[:k]
			}
			m.key, m.zfs = pool, true
		}
		if len(m.key) > fsPathMax {
			continue
		}
		out = append(out, m)
	}
	return out
}

// fsUnescape undoes the octal escapes /proc/self/mounts uses for space,
// tab, \n and \\.
func fsUnescape(s string) string {
	if !strings.Contains(s, "\\") {
		return s
	}
	var b []byte
	for i := 0; i < len(s); {
		if s[i] == '\\' && i+3 < len(s) {
			if v, err := strconv.ParseUint(s[i+1:i+4], 8, 8); err == nil {
				b = append(b, byte(v))
				i += 4
				continue
			}
		}
		b = append(b, s[i])
		i++
	}
	return string(b)
}

// fsDevs lists the block devices (as in the d.<d> series) under a
// filesystem: partitions map to their disk, device-mapper/md devices to
// their slaves, and a ZFS pool to the disks whose udev record says
// zfs_member with the pool label.
func fsDevs(key string, isZfs bool) string {
	var out []string
	if isZfs {
		for _, name := range fsListDir("/sys/class/block") {
			dev, err := os.ReadFile("/sys/class/block/" + name + "/dev")
			if err != nil {
				continue
			}
			text, err := os.ReadFile("/run/udev/data/b" + strings.Trim(string(dev), " \t\r\n"))
			if err != nil {
				continue
			}
			if !fsZfsMemberOf(string(text), key) {
				continue
			}
			out = fsAddDisk(out, name)
		}
		return fsJoinDisks(out)
	}
	if !strings.HasPrefix(key, "/dev/") {
		return ""
	}
	real, err := filepath.EvalSymlinks(key)
	if err != nil {
		return ""
	}
	out = fsLeaves(out, real[strings.LastIndexByte(real, '/')+1:], 0)
	return fsJoinDisks(out)
}

func fsListDir(dir string) []string {
	f, err := os.Open(dir)
	if err != nil {
		return nil
	}
	defer f.Close()
	n, _ := f.Readdirnames(-1)
	return n
}

func fsLeaves(out []string, name string, depth int) []string {
	if depth > 4 {
		return out
	}
	slaves, err := os.Open("/sys/class/block/" + name + "/slaves")
	any := false
	if err == nil {
		names, _ := slaves.Readdirnames(-1)
		slaves.Close()
		for _, sl := range names {
			any = true
			out = fsLeaves(out, sl, depth+1)
		}
	}
	if !any {
		out = fsAddDisk(out, name)
	}
	return out
}

// fsAddDisk appends the whole disk of block device name (a partition's parent).
func fsAddDisk(out []string, name string) []string {
	disk := name
	if _, err := os.Stat("/sys/class/block/" + name + "/partition"); err == nil {
		if t, err := os.Readlink("/sys/class/block/" + name); err == nil {
			last := strings.LastIndexByte(t, '/')
			if last < 0 {
				return out
			}
			prev := strings.LastIndexByte(t[:last], '/')
			if prev < 0 {
				return out
			}
			disk = t[prev+1 : last]
		}
	}
	for _, x := range out {
		if x == disk {
			return out
		}
	}
	return append(out, disk)
}
