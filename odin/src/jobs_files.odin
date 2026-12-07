// Job summary files shared by the tracker (Linux) and the reports.
package vitals

import "core:slice"
import "core:strings"

// "YYYY-MM" (UTC) of a Unix time.
month_name :: proc(ts: i64) -> string {
	// up to the end of year 9999: a client's `since` can be anything
	days := clamp(ts, 0, 253_402_300_799) / 86400
	y, m, _ := civil_from_days(days)
	return tprintf("%04d-%02d", y, m)
}

// Howard Hinnant's civil_from_days.
civil_from_days :: proc(z_in: i64) -> (y: i64, m: i64, d: i64) {
	z := z_in + 719468
	era := (z >= 0 ? z : z - 146096) / 146097
	doe := z - era * 146097
	yoe := (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365
	y = yoe + era * 400
	doy := doe - (365 * yoe + yoe / 4 - yoe / 100)
	mp := (5 * doy + 2) / 153
	d = doy - (153 * mp + 2) / 5 + 1
	m = mp < 10 ? mp + 3 : mp - 9
	if m <= 2 do y += 1
	return
}

days_from_civil :: proc(y_in: i64, m: i64, d: i64) -> i64 {
	y := m <= 2 ? y_in - 1 : y_in
	era := (y >= 0 ? y : y - 399) / 400
	yoe := y - era * 400
	mp := m > 2 ? m - 3 : m + 9
	doy := (153 * mp + 2) / 5 + d - 1
	doe := yoe * 365 + yoe / 4 - yoe / 100 + doy
	return era * 146097 + doe - 719468
}

// Append the JSON objects of finished jobs that ended at or after since,
// comma-separated, from dir/YYYY-MM.jsonl.
append_summaries :: proc(dir: string, since: i64, out: ^Buf) {
	names, ok := list_dir(dir, context.temp_allocator)
	if !ok do return
	since_month := month_name(since)
	first := true
	// directory order depends on the filesystem: sort for stable output
	slice.sort(names)
	for name in names {
		if len(name) != 13 || !strings.has_suffix(name, ".jsonl") do continue
		if name[0:7] < since_month do continue
		data, err := read_file(tprintf("%s/%s", dir, name), 256 << 20)
		if err != .None do continue
		defer delete(data)
		it := string(data)
		for line in strings.split_iterator(&it, "\n") {
			if len(line) < 2 || line[0] != '{' || line[len(line) - 1] != '}' do continue
			e := strings.index(line, "\"end\":")
			if e < 0 do continue
			k := e + 6
			for k < len(line) && ((line[k] >= '0' && line[k] <= '9') || line[k] == '-') do k += 1
			end, okp := parse_int(line[e + 6:k])
			if !okp do continue
			if end < since do continue
			if !first do buf_byte(out, ',')
			first = false
			buf_string(out, line)
		}
	}
}
