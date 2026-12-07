// Filesystem space: fs.<label>.used and fs.<label>.size in MiB, where
// used = size - available-to-users (so used + free = size, as `df` users
// expect on btrfs, ZFS and APFS where "free" is shared).
//
// Only local, persistent filesystems at least 1 GiB in size are listed, and
// each device (Linux), ZFS pool or APFS container (macOS) appears once, under
// its shortest mount point. Labels: "/" -> "root", otherwise the last path
// component (sanitised); a ZFS pool is labelled with the pool name.
//
// The mount table and statfs are refreshed every 30 s; between refreshes the
// cached values are written every sample so live views always have them.
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"

FS_MAX :: 16
@(private = "file")
FS_REFRESH_NS :: u64(30_000_000_000)
@(private = "file")
FS_MIN_SIZE :: u64(1) << 30
@(private = "file")
FS_STR :: 96

// Fixed-size string (keeps Fs a plain value: the zero value is valid and
// nothing needs freeing).
@(private = "file")
FsStr :: struct {
	buf: [FS_STR]u8,
	len: int,
}

@(private = "file")
fs_str_set :: proc(n: ^FsStr, s: string) {
	l := min(len(s), FS_STR)
	copy(n.buf[:l], s[:l])
	n.len = l
}

@(private = "file")
fs_str_get :: proc(n: ^FsStr) -> string {
	return string(n.buf[:n.len])
}

@(private = "file")
FsEntry :: struct {
	label:    FsStr,
	mount:    FsStr,
	key:      FsStr, // device / pool / container identity
	devs:     FsStr, // underlying block devices (Linux), comma-separated
	used_id:  u32,
	size_id:  u32,
	used_mib: i64,
	size_mib: i64,
	have:     bool,
	seen:     bool,
}

// One mounted filesystem as listed by the OS.
@(private = "file")
FsMnt :: struct {
	key:      string,
	mount:    string,
	zfs_pool: string, // "" when not ZFS
	is_zfs:   bool,
	size:     u64,
	avail:    u64,
	used:     u64, // size - free (for ZFS summing)
}

Fs :: struct {
	entries: [FS_MAX]FsEntry,
	n:       int,
	last_ns: u64,
}

// Refresh if due, then write the cached values into the sample.
fs_sample :: proc(f: ^Fs, reg: ^Registry, s: ^Sample, now_ns: u64) {
	if f.last_ns == 0 || now_ns - f.last_ns >= FS_REFRESH_NS {
		f.last_ns = now_ns
		fs_refresh(f, reg)
	}
	for &e in f.entries[:f.n] {
		if !e.seen || !e.have do continue
		sample_set(s, e.used_id, e.used_mib)
		sample_set(s, e.size_id, e.size_mib)
	}
}

// fs.<label>=<mount point> lines for the host description.
fs_info :: proc(f: ^Fs, out: ^Buf) {
	for &e in f.entries[:f.n] {
		if !e.seen do continue
		buf_string(out, tprintf("fs.%s=%s\n", fs_str_get(&e.label), fs_str_get(&e.mount)))
		if e.devs.len > 0 do buf_string(out, tprintf("fs.%s.dev=%s\n", fs_str_get(&e.label), fs_str_get(&e.devs)))
	}
}

@(private = "file")
fs_sat_sub :: #force_inline proc(a, b: u64) -> u64 {
	return a > b ? a - b : 0
}

@(private = "file")
fs_refresh :: proc(f: ^Fs, reg: ^Registry) {
	for &e in f.entries[:f.n] do e.seen = false
	mnts := fs_list()
	// group: first by key; ZFS datasets of one pool share the pool's space.
	outer: for m, i in mnts {
		for p in mnts[:i] do if p.key == m.key do continue outer
		size := m.size
		avail := m.avail
		mount := m.mount
		if m.is_zfs {
			// pool: size = avail + sum of used over its mounted datasets
			used: u64 = 0
			avail = max(u64)
			for o in mnts[i:] {
				if o.key != m.key do continue
				used += o.used
				avail = min(avail, o.avail)
				if len(o.mount) < len(mount) do mount = o.mount
			}
			size = used + avail
		} else {
			for o in mnts[i:] do if o.key == m.key && len(o.mount) < len(mount) do mount = o.mount
		}
		if size < FS_MIN_SIZE do continue
		label := m.is_zfs ? fs_sanitize(m.zfs_pool) : fs_label_for(mount)
		e: ^FsEntry = nil
		for &x in f.entries[:f.n] do if fs_str_get(&x.key) == m.key do e = &x
		if e == nil {
			if f.n == FS_MAX do continue
			e = &f.entries[f.n]
			e^ = {}
			fs_str_set(&e.key, m.key)
			fs_str_set(&e.label, label)
			e.used_id = reg_addf(reg, 1, "fs.%s.used", label)
			e.size_id = reg_addf(reg, 1, "fs.%s.size", label)
			when IS_LINUX do fs_linux_devs(m.key, m.is_zfs, &e.devs)
			f.n += 1
		}
		fs_str_set(&e.mount, mount)
		e.seen = true
		e.have = true
		e.size_mib = i64(size >> 20)
		e.used_mib = i64(fs_sat_sub(size, avail) >> 20)
	}
}

fs_label_for :: proc(mount: string) -> string {
	if mount == "/" do return "root"
	base := mount
	if i := strings.last_index_byte(mount, '/'); i >= 0 do base = mount[i + 1:]
	return fs_sanitize(base)
}

fs_sanitize :: proc(s: string) -> string {
	b := make([]u8, min(len(s), 64), context.temp_allocator)
	for i in 0 ..< len(b) {
		ch := s[i]
		ok := (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') || ch == '-' || ch == '_'
		b[i] = ok ? ch : '_'
	}
	return len(b) == 0 ? "fs" : string(b)
}

@(private = "file")
fs_list :: proc() -> []FsMnt {
	when IS_LINUX {
		return fs_list_linux()
	} else when IS_MACOS {
		return fs_list_mac()
	} else {
		return nil
	}
}

// ------------------------------------------------------------------ Linux

// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
fs_unescape :: proc(s: string) -> string {
	b := make([dynamic]u8, 0, len(s), context.temp_allocator)
	i := 0
	for i < len(s) {
		if s[i] == '\\' && i + 3 < len(s) {
			v: int = 0
			ok := true
			for k in 1 ..= 3 {
				d := s[i + k]
				if d < '0' || d > '7' {
					ok = false
					break
				}
				v = v * 8 + int(d - '0')
			}
			if ok && v <= 255 {
				append(&b, u8(v))
				i += 4
				continue
			}
		}
		append(&b, s[i])
		i += 1
	}
	return string(b[:])
}

when IS_LINUX {
	@(private = "file")
	LINUX_FS_TYPES := [?]string{"ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs"}

	@(private = "file")
	fs_list_linux :: proc() -> []FsMnt {
		out := make([dynamic]FsMnt, context.temp_allocator)
		tb := make([]u8, 65536, context.temp_allocator)
		fd, err := open_read("/proc/self/mounts")
		if err != .None do return nil
		text, e2 := pread_all(fd, tb)
		fd_close(fd)
		if e2 != .None do return nil
		it := string(text)
		for line in strings.split_iterator(&it, "\n") {
			if len(out) == 64 do break
			fields := strings.fields(line, context.temp_allocator)
			if len(fields) < 3 do continue
			dev, mnt_esc, ty := fields[0], fields[1], fields[2]
			if mnt_esc == "/boot" || mnt_esc == "/efi" || strings.has_prefix(mnt_esc, "/boot/") do continue
			ok := false
			for t in LINUX_FS_TYPES do if t == ty do ok = true
			if !ok do continue
			mnt := fs_unescape(mnt_esc)
			st: posix.statvfs_t
			if posix.statvfs(cz(mnt), &st) != .OK do continue
			bs := u64(st.f_frsize > 0 ? st.f_frsize : st.f_bsize)
			is_zfs := ty == "zfs"
			pool := dev
			if is_zfs {
				if k := strings.index_byte(dev, '/'); k >= 0 do pool = dev[:k]
			}
			append(&out, FsMnt {
				key = is_zfs ? pool : dev,
				mount = mnt,
				zfs_pool = is_zfs ? pool : "",
				is_zfs = is_zfs,
				size = u64(st.f_blocks) * bs,
				avail = u64(st.f_bavail) * bs,
				used = fs_sat_sub(u64(st.f_blocks), u64(st.f_bfree)) * bs,
			})
		}
		return out[:]
	}

	// Block devices (as in the d.<d> series) under a filesystem: partitions
	// map to their disk, device-mapper/md devices to their slaves, and a ZFS
	// pool to the disks whose udev record says zfs_member with the pool label.
	@(private = "file")
	fs_linux_devs :: proc(key: string, is_zfs: bool, out: ^FsStr) {
		out.len = 0
		if is_zfs {
			names, ok := list_dir("/sys/class/block", context.temp_allocator)
			if !ok do return
			want := tprintf("E:ID_FS_LABEL=%s\n", key)
			for name in names {
				db: [32]u8
				dev, okd := read_small(tprintf("/sys/class/block/%s/dev", name), db[:])
				if !okd do continue
				ub := make([]u8, 4096, context.temp_allocator)
				fd, err := open_read(tprintf("/run/udev/data/b%s", dev))
				if err != .None do continue
				text, e2 := pread_all(fd, ub)
				fd_close(fd)
				if e2 != .None do continue
				t := string(text)
				if !strings.contains(t, "E:ID_FS_TYPE=zfs_member\n") do continue
				if !strings.contains(t, want) do continue
				fs_add_disk(out, name)
			}
			return
		}
		if !strings.has_prefix(key, "/dev/") do return
		rb: [4096]u8
		real := posix.realpath(cz(key), &rb[0])
		if real == nil do return
		rs := string(real)
		base := rs
		if i := strings.last_index_byte(rs, '/'); i >= 0 do base = rs[i + 1:]
		fs_leaves(out, strings.clone(base, context.temp_allocator), 0)
	}

	@(private = "file")
	fs_leaves :: proc(out: ^FsStr, name: string, depth: int) {
		if depth > 4 do return
		any := false
		if slaves, ok := list_dir(tprintf("/sys/class/block/%s/slaves", name), context.temp_allocator); ok {
			for sl in slaves {
				any = true
				fs_leaves(out, sl, depth + 1)
			}
		}
		if !any do fs_add_disk(out, name)
	}

	// Append the whole disk of block device name (a partition's parent).
	@(private = "file")
	fs_add_disk :: proc(out: ^FsStr, name: string) {
		disk := name
		if exists(tprintf("/sys/class/block/%s/partition", name)) {
			lb: [512]u8
			n := posix.readlink(cz(tprintf("/sys/class/block/%s", name)), &lb[0], len(lb))
			if n > 0 {
				t := string(lb[:n])
				last := strings.last_index_byte(t, '/')
				if last < 0 do return
				prev := strings.last_index_byte(t[:last], '/')
				if prev < 0 do return
				disk = strings.clone(t[prev + 1:last], context.temp_allocator)
			}
		}
		cur := fs_str_get(out)
		it := cur
		for x in strings.split_iterator(&it, ",") do if x == disk do return
		if out.len == 0 {
			if len(disk) > FS_STR do return
			fs_str_set(out, disk)
		} else {
			s := tprintf("%s,%s", cur, disk)
			if len(s) > FS_STR do return
			fs_str_set(out, s)
		}
	}
}

// ------------------------------------------------------------------ macOS

when IS_MACOS {
	@(private = "file")
	MacStatfs :: struct {
		f_bsize:       u32,
		f_iosize:      i32,
		f_blocks:      u64,
		f_bfree:       u64,
		f_bavail:      u64,
		f_files:       u64,
		f_ffree:       u64,
		f_fsid:        [2]i32,
		f_owner:       u32,
		f_type:        u32,
		f_flags:       u32,
		f_fssubtype:   u32,
		f_fstypename:  [16]u8,
		f_mntonname:   [1024]u8,
		f_mntfromname: [1024]u8,
		f_flags_ext:   u32,
		f_reserved:    [7]u32,
	}
	#assert(size_of(MacStatfs) == 2168)

	@(private = "file")
	MNT_LOCAL :: u32(0x1000)
	@(private = "file")
	MNT_DONTBROWSE :: u32(0x100000)
	@(private = "file")
	MNT_NOWAIT :: c.int(2)

	foreign import fs_libc "system:System.framework"

	@(default_calling_convention = "c")
	foreign fs_libc {
		@(link_name = "getfsstat" when ODIN_ARCH == .arm64 else "getfsstat$INODE64")
		fs_getfsstat :: proc(buf: [^]MacStatfs, bufsize: c.int, mode: c.int) -> c.int ---
	}

	@(private = "file")
	fs_cstr :: proc(b: []u8) -> string {
		for ch, i in b do if ch == 0 do return string(b[:i])
		return string(b)
	}

	@(private = "file")
	fs_list_mac :: proc() -> []FsMnt {
		buf := make([]MacStatfs, 48, context.temp_allocator)
		cnt := fs_getfsstat(raw_data(buf), c.int(size_of(MacStatfs) * len(buf)), MNT_NOWAIT)
		if cnt <= 0 do return nil
		out := make([dynamic]FsMnt, context.temp_allocator)
		for &st in buf[:min(int(cnt), len(buf))] {
			if len(out) == 64 do break
			if st.f_flags & MNT_LOCAL == 0 do continue
			mnt := fs_cstr(st.f_mntonname[:])
			from := fs_cstr(st.f_mntfromname[:])
			ty := fs_cstr(st.f_fstypename[:])
			if ty == "devfs" || ty == "autofs" do continue
			// the sealed system volume and its siblings live under /System/Volumes;
			// "/" stands for the whole boot container.
			if strings.has_prefix(mnt, "/System/Volumes/") do continue
			if st.f_flags & MNT_DONTBROWSE != 0 && mnt != "/" do continue
			if !strings.has_prefix(from, "/dev/disk") do continue
			// APFS container identity: /dev/diskNsM[sK] -> diskN
			dn := from[5:]
			e := 4
			for e < len(dn) && dn[e] >= '0' && dn[e] <= '9' do e += 1
			key := ty == "apfs" ? dn[:e] : dn
			bs := u64(st.f_bsize)
			append(&out, FsMnt {
				key = strings.clone(key, context.temp_allocator),
				mount = strings.clone(mnt, context.temp_allocator),
				size = st.f_blocks * bs,
				avail = st.f_bavail * bs,
				used = fs_sat_sub(st.f_blocks, st.f_bfree) * bs,
			})
		}
		return out[:]
	}
}
