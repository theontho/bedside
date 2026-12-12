// Development: collector cost per sample (`vitals bench-sample [-n N] [--sleep-ms MS]`).
package vitals

bench_sample :: proc(args: ^Args) {
	n := 20
	if v, ok := args_opt(args, "-n").?; ok {
		if x, ok2 := parse_uint(v); ok2 && x > 0 do n = int(x)
	}
	pause: u64 = 100
	if v, ok := args_opt(args, "--sleep-ms").?; ok {
		if x, ok2 := parse_uint(v); ok2 do pause = x
	}
	reg: Registry
	defer reg_destroy(&reg)
	col: Collector
	if !collector_init(&col, &reg) {
		eprintf("vitals: collector init failed\n")
		return
	}
	defer collector_destroy(&col)
	s: Sample
	defer sample_destroy(&s)
	sample_reset(&s, reg_count(&reg), now())
	collector_sample(&col, &s)
	t0 := mono_ns()
	c0 := process_cpu_us()
	for _ in 0 ..< n {
		sleep_ms(pause)
		sample_reset(&s, reg_count(&reg), now())
		collector_sample(&col, &s)
		free_all(context.temp_allocator)
	}
	el := mono_ns() - t0 - u64(n) * pause * 1_000_000
	cpu_us := process_cpu_us() - c0
	out := out_make()
	defer out_destroy(&out)
	out_printf(&out, "%d series, %d samples, avg %d us/sample wall, %d us/sample CPU\n", reg_count(&reg), n, el / u64(n) / 1000, cpu_us / i64(n))
	when IS_MACOS {
		for ns, i in mac_prof_ns do out_printf(&out, "  %s: %d us\n", mac_prof_names[i], ns / u64(n + 1) / 1000)
	}
	for sr, i in reg.list {
		v := sample_get(&s, u32(i))
		if v == MISSING do out_printf(&out, "%s=-  ", sr.name)
		else do out_printf(&out, "%s=%d/%d  ", sr.name, v, sr.scale)
	}
	out_write(&out, "\n")
}
