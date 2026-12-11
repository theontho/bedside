// Tests for the process and sensor panels (ported from procs.zig and
// sensors.zig).
package vitals

import "core:strings"
import "core:sys/posix"
import "core:testing"

@(test)
test_proc_stat_hostile_name :: proc(t: ^testing.T) {
	text := "4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n"
	st, ok := parse_proc_stat(text)
	testing.expect(t, ok)
	testing.expect_value(t, st.comm, "tmux: server (x) ")
	testing.expect_value(t, st.state, u8('S'))
	testing.expect_value(t, st.ppid, i32(1))
	testing.expect_value(t, st.ticks, u64(165))
	testing.expect_value(t, st.threads, u32(3))
	testing.expect_value(t, st.start, u64(99887766))
	testing.expect_value(t, st.rss_pages, u64(2468))
	_, ok = parse_proc_stat("12 (x) S 1 2")
	testing.expect(t, !ok)
	_, ok = parse_proc_stat("garbage")
	testing.expect(t, !ok)
}

@(test)
test_proc_io_status_cmdline :: proc(t: ^testing.T) {
	io, ok := parse_proc_io("rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n")
	testing.expect(t, ok && io == [2]u64{4096, 8192})
	_, ok = parse_proc_io("rchar: 1\n")
	testing.expect(t, !ok)
	uid, oku := parse_status_uid("Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n")
	testing.expect(t, oku && uid == 1000)
	b: [64]u8
	raw := "python3\x00-c\x00print(1)\t\x00"
	testing.expect_value(t, proc_cmdline(transmute([]u8)raw, b[:]), "python3 -c print(1) ")
	testing.expect_value(t, proc_cmdline(nil, b[:]), "")
}

@(test)
test_procargs2_and_nettop :: proc(t: ^testing.T) {
	raw: [64]u8
	put_u32(raw[0:4], 2)
	body := "/bin/zsh\x00\x00\x00zsh\x00-l\x00HOME=/x\x00"
	copy(raw[4:], body)
	b: [64]u8
	testing.expect_value(t, proc_args2(raw[:4 + len(body)], b[:]), "zsh -l")
	pid, rx, _, ok := parse_nettop_line("com.apple.WebKi.8123,3141120,3747468,")
	testing.expect(t, ok && pid == 8123 && rx == 3141120)
	_, _, _, ok = parse_nettop_line(",bytes_in,bytes_out,")
	testing.expect(t, !ok)
}

@(test)
test_procs_top_n :: proc(t: ^testing.T) {
	list := [?]Proc_Info {
		{pid = 10, cpu = 5, mem = 300, rd = 10, wr = 0, watts = 0.5},
		{pid = 11, cpu = 50, mem = 100},
		{pid = 12, mem = 900, rd = 0, wr = 1000, rx = 5, watts = 2},
		{pid = 13, cpu = 50, mem = 200},
	}
	Exp :: struct {
		k:     Proc_Key,
		first: [2]i32,
	}
	exp := [?]Exp{{.Cpu, {11, 13}}, {.Mem, {12, 10}}, {.Disk, {12, 10}}, {.Net, {12, 10}}, {.Energy, {12, 10}}}
	for e in exp {
		top := procs_top_n(list[:], e.k, 2)
		testing.expect_value(t, len(top), 2)
		testing.expectf(t, list[top[0]].pid == e.first[0] && list[top[1]].pid == e.first[1], "%v: %d %d", e.k, list[top[0]].pid, list[top[1]].pid)
	}
	all := procs_top_n(list[:], .Cpu, 99)
	testing.expect_value(t, list[all[3]].pid, i32(12)) // unknown cpu last
	free_all(context.temp_allocator)
}

@(test)
test_procs_payload_round_trip :: proc(t: ^testing.T) {
	b := buf_make()
	defer buf_destroy(&b)
	buf_string(&b, "sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n")
	p := Proc_Info {
		pid   = 77,
		cpu   = 12.34,
		mem   = 1 << 30,
		rd    = 512,
		watts = 1.5,
	}
	proc_set_name(&p, "my\tproc")
	procs_write_row(&b, &p, "alice", "my proc --flag\twith tab")
	buf_string(&b, "88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n")
	hdr: Procs_Header
	rows: [4]Proc_Row
	n := procs_parse(string(buf_items(&b)), &hdr, rows[:])
	testing.expect_value(t, n, 2)
	testing.expect_value(t, hdr.sort, Proc_Key.Mem)
	testing.expect(t, hdr.keys[int(Proc_Key.Disk)] && !hdr.keys[int(Proc_Key.Net)])
	testing.expect(t, hdr.energy_est)
	testing.expect_value(t, hdr.procs, 412)
	testing.expect_value(t, hdr.unreadable, 3)
	testing.expect_value(t, hdr.interval, 4)
	testing.expect_value(t, rows[0].pid, i32(77))
	testing.expect_value(t, rows[0].user, "alice")
	cpu, _ := rows[0].cpu.?
	testing.expect(t, abs(cpu - 12.3) < 0.001)
	mem, _ := rows[0].mem.?
	testing.expect_value(t, mem, f64(1 << 30))
	testing.expect(t, rows[0].wr == nil && rows[0].rx == nil)
	testing.expect_value(t, rows[0].name, "my proc")
	testing.expect_value(t, rows[0].args, "my proc --flag with tab")
	testing.expect_value(t, rows[1].name, "sh")
	testing.expect(t, rows[1].mem == nil)
	testing.expect_value(t, procs_parse("", &hdr, rows[:]), 0)
	testing.expect_value(t, procs_parse("sort=bogus\n\nnot-a-pid\tx\n", &hdr, rows[:]), 0)
	testing.expect_value(t, hdr.sort, Proc_Key.Cpu)
	free_all(context.temp_allocator)
}

@(test)
test_procs_live_scan :: proc(t: ^testing.T) {
	s: Proc_Scanner
	procs_init(&s)
	defer procs_destroy(&s)
	procs_scan(&s, mono_ns(), 10)
	sleep_ms(50)
	procs_scan(&s, mono_ns(), 10)
	testing.expect(t, len(s.list) > 0)
	me := i32(posix.getpid())
	found := false
	for p in s.list {
		if p.pid != me do continue
		found = true
		m, _ := p.mem.?
		testing.expect(t, m > 0)
		testing.expect(t, p.cpu != nil)
	}
	testing.expect(t, found)
	b := buf_make()
	defer buf_destroy(&b)
	procs_write(&s, &b, {key = .Mem, n = 5, args = true})
	hdr: Procs_Header
	rows: [8]Proc_Row
	n := procs_parse(string(buf_items(&b)), &hdr, rows[:])
	testing.expect(t, n > 0 && n <= 5)
	testing.expect(t, len(rows[0].name) > 0)
	if n > 1 {
		a, _ := rows[0].mem.?
		c, _ := rows[1].mem.?
		testing.expect(t, a >= c)
	}
	when IS_LINUX {
		testing.expect(t, s.open_fds > 0 && s.open_fds <= s.fd_budget)
		held := 0
		for _, v in s.prev {
			if v.stat_fd >= 0 do held += 1
			if v.io_fd >= 0 do held += 1
		}
		testing.expect_value(t, s.open_fds, held)
		procs_reset(&s)
		testing.expect_value(t, s.open_fds, 0)
	}
	free_all(context.temp_allocator)
}

@(test)
test_sensors_payload_round_trip :: proc(t: ^testing.T) {
	b := buf_make()
	defer buf_destroy(&b)
	buf_string(&b, "t=1800000000\nfuture=1\n\n")
	sensor_write_row(&b, "cpu", "k10temp Tctl", "C", 70.875, 95)
	sensor_write_row(&b, "fans", "nct6798 fan2\twith tab", "rpm", 1203, nil)
	sensor_write_row(&b, "voltage", "in0", "V", nil, nil)
	sensor_write_text(&b, "battery", "State", "charging")
	buf_string(&b, "gpu\tg0\tW\t-\nbad line\n")
	rows: [8]Sensor_Entry
	n := sensors_parse(string(buf_items(&b)), rows[:])
	testing.expect_value(t, n, 4)
	testing.expect_value(t, rows[0].group, "cpu")
	testing.expect_value(t, rows[0].label, "k10temp Tctl")
	v0, _ := rows[0].value.?
	testing.expect(t, abs(v0 - 70.88) < 0.001)
	m0, _ := rows[0].max.?
	testing.expect_value(t, m0, 95.0)
	testing.expect_value(t, rows[1].label, "nct6798 fan2 with tab")
	testing.expect(t, rows[1].max == nil)
	testing.expect_value(t, rows[2].text, "charging")
	testing.expect(t, rows[2].value == nil && rows[3].value == nil)
	testing.expect(t, sensor_group_rank("cpu") < sensor_group_rank("fans") && sensor_group_rank("bogus") == len(SENSOR_GROUPS))
	free_all(context.temp_allocator)
}

@(test)
test_hwmon_names_and_groups :: proc(t: ^testing.T) {
	k, n, ok := hwmon_file("temp3_input")
	testing.expect(t, ok && k == .Temp && n == 3)
	k, _, ok = hwmon_file("power1_average")
	testing.expect(t, ok && k == .Power)
	_, _, ok = hwmon_file("temp1_label")
	testing.expect(t, !ok)
	_, _, ok = hwmon_file("fan1_average")
	testing.expect(t, !ok)
	_, _, ok = hwmon_file("in_input")
	testing.expect(t, !ok)
	_, _, ok = hwmon_file("uevent")
	testing.expect(t, !ok)
	testing.expect_value(t, chip_group("k10temp"), "cpu")
	testing.expect_value(t, chip_group("nct6798"), "board")
	testing.expect_value(t, chip_group("gigabyte_wmi"), "board")
	testing.expect_value(t, chip_group("nvme"), "drives")
	testing.expect_value(t, chip_group("amdgpu"), "gpu")
	testing.expect_value(t, chip_group("iwlwifi_1"), "other")
	testing.expect_value(t, chip_group("acpitz"), "other")
	testing.expect(t, !hw_plausible(.Temp, 0) && hw_plausible(.Temp, 45) && !hw_plausible(.Temp, -273))
}

@(test)
test_hwmon_tree :: proc(t: ^testing.T) {
	root := clone_str(test_dir("hwmon"))
	defer delete(root)
	defer rm_tree(root)
	files := [?][2]string {
		{"hwmon0/name", "k10temp\n"},
		{"hwmon0/temp1_input", "70875\n"},
		{"hwmon0/temp1_label", "Tctl\n"},
		{"hwmon0/temp3_input", "75250\n"},
		{"hwmon0/temp3_label", "Tccd1\n"},
		{"hwmon2/name", "nct6798\n"},
		{"hwmon2/fan2_input", "1203\n"},
		{"hwmon2/fan2_max", "2400\n"},
		{"hwmon2/in0_input", "1218\n"},
		{"hwmon2/temp1_input", "41000\n"},
		{"hwmon2/temp2_input", "-273000\n"},
		{"hwmon2/temp7_input", "52000\n"},
		{"hwmon2/temp7_crit", "100000\n"},
		{"hwmon10/name", "amdgpu\n"},
		{"hwmon10/power1_input", "32000000\n"},
		{"hwmon10/power1_average", "31000000\n"},
		{"hwmon10/in0_input", "949\n"},
		{"hwmon10/in0_label", "vddnb\n"},
	}
	for f in files {
		path := tprintf("%s/%s", root, f[0])
		slash := strings.last_index_byte(path, '/')
		mkdirp(path[:slash])
		write_atomic(path[:slash], path[slash + 1:], transmute([]u8)f[1])
	}
	h: Hwmon
	hwmon_init(&h)
	defer hwmon_destroy(&h)
	h.root = root
	hwmon_refresh_all(&h, mono_ns())
	b := buf_make()
	defer buf_destroy(&b)
	buf_string(&b, "\n")
	hwmon_write(&h, &b)
	rows: [32]Sensor_Entry
	n := sensors_parse(string(buf_items(&b)), rows[:])
	testing.expect_value(t, n, 8)
	if n == 8 {
		testing.expect_value(t, rows[0].label, "k10temp Tctl")
		testing.expect_value(t, rows[0].group, "cpu")
		testing.expect_value(t, rows[1].label, "k10temp Tccd1")
		testing.expect_value(t, rows[2].label, "nct6798 temp1")
		testing.expect_value(t, rows[2].group, "board")
		testing.expect_value(t, rows[3].label, "nct6798 temp7")
		testing.expect_value(t, rows[3].max.?, 100.0)
		testing.expect_value(t, rows[4].group, "fans")
		testing.expect_value(t, rows[4].max.?, 2400.0)
		testing.expect_value(t, rows[5].group, "voltage")
		testing.expect(t, abs(rows[5].value.? - 1.218) < 1e-9)
		testing.expect_value(t, rows[6].label, "amdgpu vddnb")
		testing.expect_value(t, rows[6].group, "gpu")
		testing.expect_value(t, rows[7].label, "amdgpu power1")
		testing.expect_value(t, rows[7].value.?, 32.0)
	}
	bm, okb := hwmon_board_max(&h).?
	testing.expect(t, okb && bm == 52)
	free_all(context.temp_allocator)
}

@(test)
test_battery_uevent :: proc(t: ^testing.T) {
	text := "POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CYCLE_COUNT=412\nPOWER_SUPPLY_VOLTAGE_NOW=11800000\nPOWER_SUPPLY_POWER_NOW=9500000\nPOWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\nPOWER_SUPPLY_ENERGY_FULL=48450000\nPOWER_SUPPLY_ENERGY_NOW=19000000\nPOWER_SUPPLY_CAPACITY=39\nPOWER_SUPPLY_TEMP=312\n"
	b := parse_uevent(text)
	testing.expect_value(t, b.state, "discharging")
	testing.expect_value(t, b.pct.?, 39.0)
	testing.expect_value(t, b.cycles.?, 412.0)
	testing.expect(t, abs(b.health.? - 85) < 1e-9)
	testing.expect(t, abs(b.watts.? + 9.5) < 1e-9)
	testing.expect(t, abs(b.minutes.? - 120) < 1e-6)
	testing.expect(t, abs(b.temp.? - 31.2) < 1e-9)
	c2 := parse_uevent("POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\nPOWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n")
	testing.expect(t, abs(c2.watts.? - 18) < 1e-9)
	testing.expect(t, abs(c2.health.? - 80) < 1e-9)
	testing.expect(t, abs(c2.minutes.? - 60) < 1e-6)
	testing.expect(t, parse_uevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").pct == nil)
}

@(test)
test_smc_key_groups :: proc(t: ^testing.T) {
	g, w, ok := smc_group("Tp01")
	testing.expect(t, ok && g == "cpu")
	g, w, ok = smc_group("Te05")
	testing.expect_value(t, w, "E-core")
	g, w, ok = smc_group("Tg0D")
	testing.expect_value(t, g, "gpu")
	g, w, ok = smc_group("Ts0P")
	testing.expect_value(t, w, "Palm rest")
	g, w, ok = smc_group("PSTR")
	testing.expect_value(t, w, "System total")
	g, w, ok = smc_group("VD0R")
	testing.expect_value(t, g, "voltage")
	_, _, ok = smc_group("F0Ac")
	testing.expect(t, !ok)
	_, _, ok = smc_group("Tp0")
	testing.expect(t, !ok)
}

// Regression: NaN passed `v <= 0 || v > 150` and reached an int conversion.
@(test)
test_nan_temperatures_not_plausible :: proc(t: ^testing.T) {
	nan := transmute(f64)u64(0x7ff8000000000001)
	inf := transmute(f64)u64(0x7ff0000000000000)
	when IS_MACOS {
		testing.expect(t, !plausible_temp(nan))
		testing.expect(t, !plausible_temp(inf))
		testing.expect(t, !plausible_temp(0))
		testing.expect(t, plausible_temp(45.5))
	}
	s: Sample
	defer sample_destroy(&s)
	sample_reset(&s, 1, 0)
	sample_setf(&s, 0, 1, nan)
	testing.expect_value(t, sample_get(&s, 0), MISSING)
}
