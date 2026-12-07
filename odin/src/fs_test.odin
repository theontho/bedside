package vitals

import "core:fmt"
import "core:testing"

@(test)
test_fs_labels :: proc(t: ^testing.T) {
	testing.expect_value(t, fs_label_for("/"), "root")
	testing.expect_value(t, fs_label_for("/mnt/models"), "models")
	testing.expect_value(t, fs_label_for("/Volumes/My Disk"), "My_Disk")
	testing.expect_value(t, fs_unescape("/mnt/a\\040b"), "/mnt/a b")
	free_all(context.temp_allocator)
}

// Live: list this host's filesystems (printed for manual comparison with Zig).
@(test)
test_fs_live :: proc(t: ^testing.T) {
	reg: Registry
	defer reg_destroy(&reg)
	f: Fs
	s: Sample
	defer sample_destroy(&s)
	fs_sample(&f, &reg, &s, 1)
	b := buf_make()
	defer buf_destroy(&b)
	fs_info(&f, &b)
	fmt.printf("%s", string(buf_items(&b)))
	for sr, i in reg.list do fmt.printf("%s=%d\n", sr.name, sample_get(&s, u32(i)))
	testing.expect(t, f.n > 0)
	free_all(context.temp_allocator)
}
