package vitals

import "core:fmt"
import "core:strings"
import "core:testing"

@(test)
test_fs_labels :: proc(t: ^testing.T) {
	testing.expect_value(t, fs_label_for("/"), "root")
	testing.expect_value(t, fs_label_for("/mnt/models"), "models")
	testing.expect_value(t, fs_label_for("/Volumes/My Disk"), "My_Disk")
	b: [FS_LABEL_MAX]u8
	testing.expect_value(t, fs_label_parts(b[:], "/mnt/a/data", 2), "a-data")
	testing.expect_value(t, fs_label_parts(b[:], "/mnt/a/data", 5), "mnt-a-data")
	u, ok := fs_unescape("/mnt/a\\040b")
	testing.expect(t, ok && u == "/mnt/a b")
	free_all(context.temp_allocator)
}

@(private = "file")
mnt :: proc(key, mount: string) -> FsMnt {
	return {key = key, mount = mount, size = 2 << 30, avail = 1 << 30, used = 1 << 30}
}

@(test)
test_fs_same_last_component :: proc(t: ^testing.T) {
	mnts := [?]FsMnt{mnt("/dev/sda1", "/mnt/a/data"), mnt("/dev/sdb1", "/mnt/b/data"), mnt("/dev/sdc1", "/srv")}
	picks: [4]FsPick
	n := fs_pick_all(mnts[:], picks[:])
	testing.expect_value(t, n, 3)
	testing.expect_value(t, fs_lbl_get(&picks[0].label), "a-data")
	testing.expect_value(t, fs_lbl_get(&picks[1].label), "b-data")
	testing.expect_value(t, fs_lbl_get(&picks[2].label), "srv")
	free_all(context.temp_allocator)
}

// Regression: the disk list was joined in 96 bytes; disks after ~12 were dropped.
@(test)
test_fs_disk_lists_hold_many_disks :: proc(t: ^testing.T) {
	s := new(FsStr)
	defer free(s)
	for i in 0 ..< 40 do fs_append_disk(s, tprintf("nvme%dn1", i))
	fs_append_disk(s, "nvme3n1")
	testing.expect_value(t, strings.count(fs_str_get(s), ",") + 1, 40)
	testing.expect(t, strings.has_suffix(fs_str_get(s), ",nvme39n1"))
	free_all(context.temp_allocator)
}

// Regression: udev records were read into 4 KiB and the wanted line built in
// 128 bytes.
@(test)
test_fs_udev_records_past_4KiB :: proc(t: ^testing.T) {
	rec := strings.builder_make(context.temp_allocator)
	for i in 0 ..< 120 do fmt.sbprintf(&rec, "S:disk/by-id/wwn-0x5000c500%08d-part1\n", i)
	strings.write_string(&rec, "E:ID_FS_TYPE=zfs_member\n")
	pool := strings.repeat("p", 200, context.temp_allocator)
	fmt.sbprintf(&rec, "E:ID_FS_LABEL=%s\n", pool)
	text := strings.to_string(rec)
	testing.expect(t, len(text) > 4096)
	testing.expect(t, fs_zfs_member_of(text, pool))
	testing.expect(t, !fs_zfs_member_of(text, "p"))
	testing.expect(t, !fs_zfs_member_of("E:ID_FS_LABEL=tank\n", "tank"))
	testing.expect(t, fs_zfs_member_of("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank", "tank"))
	free_all(context.temp_allocator)
}

@(private = "file")
statfs_lens: [dynamic]int

@(private = "file")
fake_statfs :: proc(path: string) -> (FsStat, bool) {
	append(&statfs_lens, len(path))
	return {bsize = 4096, blocks = 1 << 20, bfree = 1 << 19, bavail = 1 << 19}, true
}

// Regression: the path was cut to 1024 bytes before statfs, measuring (and
// labelling) a different directory.
@(test)
test_fs_long_mount_paths_skipped :: proc(t: ^testing.T) {
	sb := strings.builder_make(context.temp_allocator)
	strings.write_string(&sb, "/dev/nvme0n1p2 / ext4 rw 0 0\n")
	strings.write_string(&sb, "proc /proc proc rw 0 0\n")
	strings.write_string(&sb, "/dev/sda1 /mnt/")
	strings.write_string(&sb, strings.repeat("x", 1100, context.temp_allocator))
	strings.write_string(&sb, " xfs rw 0 0\n")
	// 1020 bytes, of which one escape: fits after unescaping
	strings.write_string(&sb, "/dev/sdb1 /mnt/a\\040b")
	strings.write_string(&sb, strings.repeat("y", 1020 - len("/mnt/a b"), context.temp_allocator))
	strings.write_string(&sb, " ext4 rw 0 0\n")
	strings.write_string(&sb, "tank/home /home zfs rw 0 0\n")
	statfs_lens = make([dynamic]int)
	defer delete(statfs_lens)
	m := fs_parse_mounts(strings.to_string(sb), fake_statfs)
	testing.expect_value(t, len(m), 3)
	testing.expect_value(t, len(statfs_lens), 3)
	if len(m) == 3 {
		testing.expect_value(t, m[0].mount, "/")
		testing.expect_value(t, len(m[1].mount), 1020)
		testing.expect(t, strings.has_prefix(m[1].mount, "/mnt/a b"))
		testing.expect_value(t, m[2].key, "tank")
		testing.expect_value(t, m[2].zfs_pool, "tank")
	}
	for l in statfs_lens do testing.expect(t, l < 1100)
	free_all(context.temp_allocator)
}

// Regression: "{label}-2" did not fit in 80 bytes and the suffix was dropped,
// so two filesystems wrote the same series.
@(test)
test_fs_label_suffixes_fit :: proc(t: ^testing.T) {
	b: [FS_LABEL_MAX]u8
	long := strings.repeat("L", FS_LABEL_MAX, context.temp_allocator)
	sfx := fs_suffixed(&b, long, 2)
	testing.expect_value(t, len(sfx), FS_LABEL_MAX)
	testing.expect(t, strings.has_suffix(sfx, "L-2"))
	testing.expect_value(t, fs_suffixed(&b, "data", 12), "data-12")
	path := strings.concatenate({"/", strings.repeat("m", 79, context.temp_allocator)}, context.temp_allocator)
	mnts := [?]FsMnt{mnt("/dev/sda1", path), mnt("/dev/sdb1", path)}
	picks: [4]FsPick
	n := fs_pick_all(mnts[:], picks[:])
	testing.expect_value(t, n, 2)
	testing.expect(t, fs_lbl_get(&picks[0].label) != fs_lbl_get(&picks[1].label))
	testing.expect(t, strings.has_suffix(fs_lbl_get(&picks[1].label), "-2"))
	free_all(context.temp_allocator)
}

// Regression: the third was labelled data-2-3.
@(test)
test_fs_three_at_same_path :: proc(t: ^testing.T) {
	mnts := [?]FsMnt{mnt("/dev/sda1", "/data"), mnt("/dev/sdb1", "/data"), mnt("/dev/sdc1", "/data"), mnt("/dev/sdd1", "/data")}
	picks: [4]FsPick
	fs_pick_all(mnts[:], picks[:])
	testing.expect_value(t, fs_lbl_get(&picks[0].label), "data")
	testing.expect_value(t, fs_lbl_get(&picks[1].label), "data-2")
	testing.expect_value(t, fs_lbl_get(&picks[2].label), "data-3")
	testing.expect_value(t, fs_lbl_get(&picks[3].label), "data-4")
	free_all(context.temp_allocator)
}

// Live: list this host's filesystems (printed for manual comparison with Zig).
@(test)
test_fs_live :: proc(t: ^testing.T) {
	reg: Registry
	defer reg_destroy(&reg)
	f := new(Fs)
	defer free(f)
	s: Sample
	defer sample_destroy(&s)
	fs_sample(f, &reg, &s, 1)
	b := buf_make()
	defer buf_destroy(&b)
	fs_info(f, &b)
	fmt.printf("%s", string(buf_items(&b)))
	for sr, i in reg.list do fmt.printf("%s=%d\n", sr.name, sample_get(&s, u32(i)))
	testing.expect(t, f.n > 0)
	free_all(context.temp_allocator)
}
