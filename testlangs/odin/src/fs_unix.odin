#+build linux, darwin
// Unix (Linux/macOS) filesystem listing and statvfs.
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"

fs_statvfs :: proc(path: string) -> (FsStat, bool) {
	st: posix.statvfs_t
	if posix.statvfs(cz(path), &st) != .OK do return {}, false
	return {bsize = u64(st.f_frsize > 0 ? st.f_frsize : st.f_bsize), blocks = u64(st.f_blocks), bfree = u64(st.f_bfree), bavail = u64(st.f_bavail)}, true
}

when IS_LINUX {
	fs_list_linux :: proc() -> []FsMnt {
		text, err := read_file("/proc/self/mounts", 64 << 20, context.temp_allocator)
		if err != .None do return nil
		return fs_parse_mounts(string(text), fs_statvfs)
	}

	fs_linux_devs :: proc(key: string, is_zfs: bool, out: ^FsStr) {
		out.len = 0
		if is_zfs {
			names, ok := list_dir("/sys/class/block", context.temp_allocator)
			if !ok do return
			for name in names {
				db: [32]u8
				dev, okd := read_small(tprintf("/sys/class/block/%s/dev", name), db[:])
				if !okd do continue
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

	fs_list_mac :: proc() -> []FsMnt {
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
			if strings.has_prefix(mnt, "/System/Volumes/") do continue
			if st.f_flags & MNT_DONTBROWSE != 0 && mnt != "/" do continue
			if !strings.has_prefix(from, "/dev/disk") do continue
			dn := from[5:]
			e := 4
			for e < len(dn) && dn[e] >= '0' && dn[e] <= '9' do e += 1
			key := ty == "apfs" ? dn[:e] : dn
			bs := u64(st.f_bsize)
			append(&out, FsMnt {
				key   = strings.clone(key, context.temp_allocator),
				mount = strings.clone(mnt, context.temp_allocator),
				size  = st.f_blocks * bs,
				avail = st.f_bavail * bs,
				used  = fs_sat_sub(st.f_blocks, st.f_bfree) * bs,
			})
		}
		return out[:]
	}
}
