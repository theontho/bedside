// Filesystem space: fs.<label>.used and fs.<label>.size in MiB, where
// used = size - available-to-users (so used + free = size, as `df` users
// expect on btrfs, ZFS and APFS where "free" is shared).
//
// Only local, persistent filesystems at least 1 GiB in size are listed, and
// each device (Linux), ZFS pool or APFS container (macOS) appears once, under
// its shortest mount point. Labels: "/" -> "root", otherwise the last path
// component (sanitised); a ZFS pool is labelled with the pool name. When two
// filesystems would share a label (/mnt/a/data and /mnt/b/data), both take
// more of their path ("a-data", "b-data"); a label, once given to a
// filesystem, is kept while the daemon runs. As fs.zig.
//
// The mount table and statfs are refreshed every 30 s; between refreshes the
// cached values are written every sample so live views always have them.
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"

FS_MAX :: 32
// Longest mount path kept; longer Linux mount paths are skipped.
FS_PATH_MAX :: 1024
// Longest label (fs.<label>.used must stay a short series name).
FS_LABEL_MAX :: 80
@(private = "file")
FS_REFRESH_NS :: u64(30_000_000_000)
@(private = "file")
FS_MIN_SIZE :: u64(1) << 30
@(private = "file")
FS_MAX_MOUNTS :: 512

// Fixed-size string (keeps Fs a plain value: the zero value is valid and
// nothing needs freeing).
FsStr :: struct {
	buf: [FS_PATH_MAX]u8,
	len: int,
}

fs_str_set :: proc(n: ^FsStr, s: string) {
	l := min(len(s), FS_PATH_MAX)
	copy(n.buf[:l], s[:l])
	n.len = l
}

fs_str_get :: proc(n: ^FsStr) -> string {
	return string(n.buf[:n.len])
}

FsLbl :: struct {
	buf: [FS_LABEL_MAX]u8,
	len: int,
}

fs_lbl_set :: proc(n: ^FsLbl, s: string) {
	l := min(len(s), FS_LABEL_MAX)
	copy(n.buf[:l], s[:l])
	n.len = l
}

fs_lbl_get :: proc(n: ^FsLbl) -> string {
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
	// the filesystems this refresh will list (one per key) and their labels,
	// made unique among themselves before any is registered
	picks: [FS_MAX]FsPick
	np := fs_pick_all(mnts, picks[:])
	for &pk in picks[:np] {
		e: ^FsEntry = nil
		for &x in f.entries[:f.n] do if fs_str_get(&x.key) == pk.key do e = &x
		if e == nil {
			if f.n == FS_MAX do continue
			// a label taken by an earlier filesystem (one that went away or
			// was relabelled) gets a numeric suffix
			lb2: [FS_LABEL_MAX]u8
			label := fs_lbl_get(&pk.label)
			for k := 2; fs_label_used(f, label); k += 1 do label = fs_suffixed(&lb2, fs_lbl_get(&pk.label), k)
			e = &f.entries[f.n]
			e^ = {}
			fs_str_set(&e.key, pk.key)
			fs_str_set(&e.label, label)
			e.used_id = reg_addf(reg, 1, "fs.%s.used", label)
			e.size_id = reg_addf(reg, 1, "fs.%s.size", label)
			when IS_LINUX do fs_linux_devs(pk.key, pk.zfs, &e.devs)
			f.n += 1
		}
		fs_str_set(&e.mount, pk.mount)
		e.seen = true
		e.have = true
		e.size_mib = i64(pk.size >> 20)
		e.used_mib = i64(fs_sat_sub(pk.size, pk.avail) >> 20)
	}
}

@(private = "file")
fs_label_used :: proc(f: ^Fs, label: string) -> bool {
	for &e in f.entries[:f.n] do if fs_str_get(&e.label) == label do return true
	return false
}

FsPick :: struct {
	key:   string,
	mount: string,
	zfs:   bool,
	size:  u64,
	avail: u64,
	label: FsLbl,
}

// base with "-k" appended, base cut so the whole fits in a label: the suffix
// is never dropped, or two filesystems would write the same series.
fs_suffixed :: proc(buf: ^[FS_LABEL_MAX]u8, base: string, k: int) -> string {
	suf := tprintf("-%d", k)
	keep_n := min(len(base), FS_LABEL_MAX - len(suf))
	copy(buf[:keep_n], base[:keep_n])
	copy(buf[keep_n:keep_n + len(suf)], suf)
	return string(buf[:keep_n + len(suf)])
}

// One pick per key (device, ZFS pool, APFS container): its size, its
// shortest mount, and a label unique among the picks.
fs_pick_all :: proc(mnts: []FsMnt, out: []FsPick) -> int {
	n := 0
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
				used = sat_add_u64(used, o.used)
				avail = min(avail, o.avail)
				if len(o.mount) < len(mount) do mount = o.mount
			}
			size = sat_add_u64(used, avail)
		} else {
			for o in mnts[i:] do if o.key == m.key && len(o.mount) < len(mount) do mount = o.mount
		}
		if size < FS_MIN_SIZE || n == len(out) do continue
		out[n] = FsPick{key = m.key, mount = mount, zfs = m.is_zfs, size = size, avail = avail}
		lb: [FS_LABEL_MAX]u8
		fs_lbl_set(&out[n].label, m.is_zfs ? fs_sanitize_into(lb[:], m.zfs_pool) : fs_label_parts(lb[:], mount, 1))
		n += 1
	}
	fs_unique_labels(out[:n])
	return n
}

// Picks sharing a label take one more path component each round ("data" ->
// "a-data"), up to the whole path; any left equal get "-2", "-3", ...
@(private = "file")
fs_unique_labels :: proc(ps: []FsPick) {
	for depth in 2 ..= 16 {
		// find every clashing pick first, then lengthen them together
		hit: [FS_MAX]bool
		clash := false
		for &p, i in ps {
			for &q, j in ps {
				if i != j && fs_lbl_get(&p.label) == fs_lbl_get(&q.label) {
					hit[i] = !p.zfs
					clash = clash || hit[i]
				}
			}
		}
		if !clash do break
		for &p, i in ps {
			if !hit[i] do continue
			lb: [FS_LABEL_MAX]u8
			fs_lbl_set(&p.label, fs_label_parts(lb[:], p.mount, depth))
		}
	}
	// still equal (the same path): the first keeps the label, the others get
	// -2, -3, ... in order ("data", "data-2", "data-3")
	for &p, i in ps {
		base: FsLbl
		fs_lbl_set(&base, fs_lbl_get(&p.label))
		for k := 2; fs_label_in(ps[:i], fs_lbl_get(&p.label)); k += 1 {
			lb: [FS_LABEL_MAX]u8
			fs_lbl_set(&p.label, fs_suffixed(&lb, fs_lbl_get(&base), k))
		}
	}
}

@(private = "file")
fs_label_in :: proc(ps: []FsPick, label: string) -> bool {
	for &q in ps do if fs_lbl_get(&q.label) == label do return true
	return false
}

fs_label_for :: proc(mount: string) -> string {
	lb := make([]u8, FS_LABEL_MAX, context.temp_allocator)
	return fs_label_parts(lb, mount, 1)
}

// The last parts path components joined with '-', sanitised; "/" is root.
fs_label_parts :: proc(buf: []u8, mount: string, parts: int) -> string {
	if mount == "/" do return "root"
	trimmed := strings.trim_right(mount, "/")
	start := len(trimmed)
	for k := 0; k < parts && start > 0; k += 1 {
		i := strings.last_index_byte(trimmed[:start], '/')
		start = i >= 0 ? i : 0
	}
	rest := strings.trim_left(trimmed[start:], "/")
	tb: [FS_LABEL_MAX]u8
	n := 0
	for len(rest) > 0 && n < len(tb) {
		e := strings.index_byte(rest, '/')
		if e < 0 do e = len(rest)
		if n > 0 && n < len(tb) {
			tb[n] = '-'
			n += 1
		}
		l := min(e, len(tb) - n)
		copy(tb[n:n + l], rest[:l])
		n += l
		rest = e < len(rest) ? rest[e + 1:] : rest[len(rest):]
	}
	return fs_sanitize_into(buf, string(tb[:n]))
}

fs_sanitize_into :: proc(buf: []u8, s: string) -> string {
	n := 0
	for i in 0 ..< len(s) {
		if n == len(buf) do break
		ch := s[i]
		ok := (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') || ch == '-' || ch == '_'
		buf[n] = ok ? ch : '_'
		n += 1
	}
	return n == 0 ? "fs" : string(buf[:n])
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
// ok=false if the path does not fit in FS_PATH_MAX bytes.
fs_unescape :: proc(s: string) -> (string, bool) {
	b := make([dynamic]u8, 0, min(len(s), FS_PATH_MAX), context.temp_allocator)
	i := 0
	for i < len(s) {
		if len(b) == FS_PATH_MAX do return "", false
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
	return string(b[:]), true
}

FS_LINUX_TYPES := [?]string{"ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs"}

// Block counts of one filesystem (statfs), ok=false when it fails.
FsStat :: struct {
	bsize, blocks, bfree, bavail: u64,
}
Fs_Statfs_Proc :: #type proc(path: string) -> (FsStat, bool)

fs_statvfs :: proc(path: string) -> (FsStat, bool) {
	st: posix.statvfs_t
	if posix.statvfs(cz(path), &st) != .OK do return {}, false
	return {bsize = u64(st.f_frsize > 0 ? st.f_frsize : st.f_bsize), blocks = u64(st.f_blocks), bfree = u64(st.f_bfree), bavail = u64(st.f_bavail)}, true
}

// The filesystems of a /proc/self/mounts text, measured with statfs.
fs_parse_mounts :: proc(text: string, statfs: Fs_Statfs_Proc) -> []FsMnt {
	out := make([dynamic]FsMnt, context.temp_allocator)
	it := text
	for line in strings.split_iterator(&it, "\n") {
		if len(out) == FS_MAX_MOUNTS do break
		fields := strings.fields(line, context.temp_allocator)
		if len(fields) < 3 do continue
		dev, mnt_esc, ty := fields[0], fields[1], fields[2]
		if mnt_esc == "/boot" || mnt_esc == "/efi" || strings.has_prefix(mnt_esc, "/boot/") do continue
		ok := false
		for t in FS_LINUX_TYPES do if t == ty do ok = true
		if !ok do continue
		// a path too long to keep is skipped: cut, statfs would measure
		// another directory (or fail)
		mnt, okm := fs_unescape(mnt_esc)
		if !okm do continue
		st, oks := statfs(mnt)
		if !oks do continue
		is_zfs := ty == "zfs"
		pool := dev
		if is_zfs {
			if k := strings.index_byte(dev, '/'); k >= 0 do pool = dev[:k]
		}
		if len(pool) > FS_PATH_MAX do continue
		append(&out, FsMnt {
			key = is_zfs ? pool : utf8_cut(dev, FS_PATH_MAX),
			mount = mnt,
			zfs_pool = is_zfs ? pool : "",
			is_zfs = is_zfs,
			size = st.blocks * st.bsize,
			avail = st.bavail * st.bsize,
			used = fs_sat_sub(st.blocks, st.bfree) * st.bsize,
		})
	}
	return out[:]
}

@(private = "file")
utf8_cut :: proc(s: string, n: int) -> string {
	return len(s) > n ? s[:n] : s
}

// Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool pool.
fs_zfs_member_of :: proc(text: string, pool: string) -> bool {
	type_ok, label_ok := false, false
	it := text
	for line in strings.split_iterator(&it, "\n") {
		if line == "E:ID_FS_TYPE=zfs_member" do type_ok = true
		if strings.has_prefix(line, "E:ID_FS_LABEL=") && line[len("E:ID_FS_LABEL="):] == pool do label_ok = true
	}
	return type_ok && label_ok
}

// Add disk to the comma-separated list unless it is there (or the list is
// full: FS_PATH_MAX bytes, about 100 disk names).
fs_append_disk :: proc(out: ^FsStr, disk: string) {
	it := fs_str_get(out)
	for x in strings.split_iterator(&it, ",") do if x == disk do return
	sep := out.len > 0 ? 1 : 0
	if len(disk) == 0 || out.len + sep + len(disk) > FS_PATH_MAX do return
	if sep == 1 do out.buf[out.len] = ','
	copy(out.buf[out.len + sep:], disk)
	out.len += sep + len(disk)
}

when IS_LINUX {
	@(private = "file")
	fs_list_linux :: proc() -> []FsMnt {
		// the mount table can be large (containers, snaps): read it whole
		text, err := read_file("/proc/self/mounts", 64 << 20, context.temp_allocator)
		if err != .None do return nil
		return fs_parse_mounts(string(text), fs_statvfs)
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
			for name in names {
				db: [32]u8
				dev, okd := read_small(tprintf("/sys/class/block/%s/dev", name), db[:])
				if !okd do continue
				// a udev record lists every symlink: it can pass 4 KiB
				text, err := read_file(tprintf("/run/udev/data/b%s", strings.trim(dev, " \n")), 1 << 20, context.temp_allocator)
				if err != .None do continue
				if !fs_zfs_member_of(string(text), key) do continue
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
		fs_append_disk(out, disk)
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
		// as many entries as are mounted (getfsstat with no buffer counts them)
		want := fs_getfsstat(nil, 0, MNT_NOWAIT)
		if want <= 0 do return nil
		buf := make([]MacStatfs, int(want) + 16, context.temp_allocator)
		cnt := fs_getfsstat(raw_data(buf), c.int(size_of(MacStatfs) * len(buf)), MNT_NOWAIT)
		if cnt <= 0 do return nil
		out := make([dynamic]FsMnt, context.temp_allocator)
		for &st in buf[:min(int(cnt), len(buf))] {
			if len(out) == FS_MAX_MOUNTS do break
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
