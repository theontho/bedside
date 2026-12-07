// Live time-series database: the open raw chunk in memory, an append-only WAL
// for crash safety, hourly sealing into chunk files, rollups and retention.
package vitals

import "core:sys/posix"

NONE32 :: min(i32)

Db :: struct {
	root:          string,
	tiers:         Tiers,
	reg:           ^Registry,
	interval:      u32,
	open_start:    i64,
	slots:         u32,
	// Per registry id: open-chunk column (lazily allocated).
	cols:          [dynamic][]i32,
	scratch:       Scratch,
	wal_fd:        posix.FD,
	wal_buf:       Buf,
	wal_prev:      [dynamic]i64,
	last_sync_ns:  u64,
	sync_every_ns: u64,
	wal_bytes:     u64,
	last_t:        i64,
	sealed:        u64,
	quiet:         bool,
}

db_init :: proc(root: string, tiers: Tiers, reg: ^Registry) -> (Db, Error) {
	if e := mkdirp(root); e != .None do return {}, e
	if e := mkdirp(tier_dir(root, "raw")); e != .None do return {}, e
	return Db {
			root = root,
			tiers = tiers,
			reg = reg,
			interval = tiers.raw.interval,
			slots = tier_slots(tiers.raw),
			wal_fd = -1,
			wal_buf = buf_make(),
			sync_every_ns = 5_000_000_000,
		},
		.None
}

db_destroy :: proc(db: ^Db) {
	for c in db.cols do delete(c)
	delete(db.cols)
	scratch_destroy(&db.scratch)
	buf_destroy(&db.wal_buf)
	delete(db.wal_prev)
	if db.wal_fd >= 0 do posix.close(db.wal_fd)
}

@(private = "file")
db_log :: proc(db: ^Db, msg: string) {
	if !db.quiet do eprintf("vitals: %s\n", msg)
}

@(private = "file")
wal_path :: proc(db: ^Db) -> string {
	return tprintf("%s/wal", db.root)
}

// ------------------------------------------------------------ open chunk

@(private = "file")
col_alloc :: proc(db: ^Db, id: u32) -> []i32 {
	for len(db.cols) <= int(id) do append(&db.cols, nil)
	if db.cols[id] != nil do return db.cols[id]
	c := make([]i32, db.slots)
	for &v in c do v = NONE32
	db.cols[id] = c
	return c
}

@(private = "file")
clear_open :: proc(db: ^Db) {
	for &c in db.cols {
		delete(c)
		c = nil
	}
}

@(private = "file")
db_put :: proc(db: ^Db, id: u32, slot: u32, v: i64) {
	c := col_alloc(db, id)
	c[slot] = i32(clamp(v, i64(min(i32)) + 1, i64(max(i32))))
}

// Value of series id at the slot for time t, or MISSING.
db_value_at :: proc(db: ^Db, id: u32, t: i64) -> i64 {
	if int(id) >= len(db.cols) do return MISSING
	c := db.cols[id]
	if c == nil do return MISSING
	if t < db.open_start do return MISSING
	slot := div_floor(t - db.open_start, i64(db.interval))
	if slot >= i64(db.slots) do return MISSING
	v := c[slot]
	return v == NONE32 ? MISSING : i64(v)
}

// ------------------------------------------------------------ WAL

@(private = "file")
wal_record :: proc(db: ^Db, payload: []u8) {
	buf_u32(&db.wal_buf, u32(len(payload)))
	buf_u32(&db.wal_buf, crc32(payload))
	buf_bytes(&db.wal_buf, payload)
}

@(private = "file")
wal_header :: proc(db: ^Db) {
	p := buf_make(context.temp_allocator)
	buf_byte(&p, 'H')
	buf_i64(&p, db.open_start)
	buf_u32(&p, db.interval)
	wal_record(db, buf_items(&p))
	clear(&db.wal_prev)
}

@(private = "file")
wal_sample :: proc(db: ^Db, slot: u32, vals: []i64) {
	p := buf_make(context.temp_allocator)
	// definitions for new series first
	for len(db.wal_prev) < len(vals) {
		id := u32(len(db.wal_prev))
		s := reg_get(db.reg, id)
		buf_clear(&p)
		buf_byte(&p, 'D')
		buf_varint(&p, u64(id))
		buf_varint(&p, u64(s.scale))
		buf_str(&p, s.name)
		wal_record(db, buf_items(&p))
		append(&db.wal_prev, 0)
	}
	buf_clear(&p)
	buf_byte(&p, 'S')
	buf_varint(&p, u64(slot))
	buf_varint(&p, u64(len(vals)))
	for v, i in vals {
		if v == MISSING {
			buf_varint(&p, 0)
		} else {
			cv := clamp(v, i64(min(i32)) + 1, i64(max(i32)))
			buf_varint(&p, zigzag(cv - db.wal_prev[i]) + 1)
			db.wal_prev[i] = cv
		}
	}
	wal_record(db, buf_items(&p))
}

// Write buffered WAL records and fsync.
db_sync :: proc(db: ^Db) {
	if buf_len(&db.wal_buf) == 0 do return
	if db.wal_fd < 0 do return
	if e := write_all(db.wal_fd, buf_items(&db.wal_buf)); e != .None {
		eprintf("vitals: WAL write failed: %v\n", e)
		return
	}
	db.wal_bytes += u64(buf_len(&db.wal_buf))
	posix.fsync(db.wal_fd)
	buf_clear(&db.wal_buf)
}

@(private = "file")
wal_reset :: proc(db: ^Db) -> Error {
	if db.wal_fd >= 0 do posix.close(db.wal_fd)
	fd, err := open_flags(wal_path(db), {.WRONLY, .CREAT, .TRUNC, .APPEND}, {.IRUSR, .IWUSR})
	if err != .None {
		db.wal_fd = -1
		return err
	}
	db.wal_fd = fd
	buf_clear(&db.wal_buf)
	db.wal_bytes = 0
	wal_header(db)
	return .None
}

// Recover the open chunk from the WAL (tolerating a torn tail), then start a
// fresh WAL. A stale chunk (not the current hour) is sealed right away.
db_recover :: proc(db: ^Db, now: i64) -> Error {
	data, err := read_file(wal_path(db), 1 << 30)
	if err == .Not_Found {
		db.open_start = tier_chunk_start(db.tiers.raw, now)
		return wal_reset(db)
	} else if err != .None {
		return err
	}
	defer delete(data)
	res := replay(db, data)
	if res.ok {
		already := exists(tprintf("%s/%d.vch", tier_dir(db.root, "raw"), db.open_start))
		if already {
			// Sealed but not truncated before a crash: the chunk file is complete.
			clear_open(db)
			db.open_start = tier_chunk_start(db.tiers.raw, now)
		} else if db.open_start + i64(db.tiers.raw.chunk_secs) <= now {
			if e := db_seal_open(db); e != .None do return e
			db.open_start = tier_chunk_start(db.tiers.raw, now)
		}
		if res.torn do db_log(db, tprintf("WAL: dropped torn tail after %d samples", res.samples))
	} else {
		db.open_start = tier_chunk_start(db.tiers.raw, now)
	}
	if e := wal_reset(db); e != .None do return e
	rewrite_wal(db)
	db_sync(db)
	return .None
}

Replay :: struct {
	ok:      bool,
	torn:    bool,
	samples: int,
}

@(private = "file")
replay :: proc(db: ^Db, data: []u8) -> Replay {
	r := Reader{data = data}
	idmap: [dynamic]u32 // wal id -> registry id
	defer delete(idmap)
	prev: [dynamic]i64
	defer delete(prev)
	have_header := false
	samples := 0
	loop: for rd_rest(&r) > 0 {
		if rd_rest(&r) < 8 do return {have_header, true, samples}
		ln, _ := rd_u32(&r)
		crc, _ := rd_u32(&r)
		if u64(ln) > u64(rd_rest(&r)) do return {have_header, true, samples}
		payload, _ := rd_take(&r, int(ln))
		if crc32(payload) != crc || len(payload) == 0 do return {have_header, true, samples}
		pr := Reader{data = payload}
		ty, _ := rd_byte(&pr)
		switch ty {
		case 'H':
			st, ok1 := rd_i64(&pr)
			if !ok1 do return {false, true, 0}
			db.open_start = st
			iv, ok2 := rd_u32(&pr)
			if !ok2 do return {false, true, 0}
			if iv != db.interval do return {false, false, 0}
			// a CRC-valid header with an absurd start would overflow slot
			// times (start + slot * interval) and the seal check
			if !sane_time(st) do return {false, false, 0}
			have_header = true
		case 'D':
			id, ok1 := rd_varint(&pr)
			if !ok1 do break loop
			scale, ok2 := rd_varint(&pr)
			if !ok2 do break loop
			name, ok3 := rd_str(&pr)
			if !ok3 do break loop
			if id != u64(len(idmap)) do break loop
			append(&idmap, reg_add(db.reg, name, u32(clamp(scale, 1, 1 << 30))))
			append(&prev, 0)
		case 'S':
			if !have_header do break loop
			slot, ok1 := rd_varint(&pr)
			if !ok1 do break loop
			n, ok2 := rd_varint(&pr)
			if !ok2 do break loop
			if slot >= u64(db.slots) || n > u64(len(idmap)) do break loop
			for i in 0 ..< int(n) {
				x, okx := rd_varint(&pr)
				if !okx do break
				if x == 0 do continue
				// wrapping (Odin integer arithmetic wraps): a CRC-valid record
				// with wild deltas must not stop the daemon from starting
				prev[i] += unzigzag(x - 1)
				db_put(db, idmap[i], u32(slot), prev[i])
			}
			samples += 1
			db.last_t = db.open_start + i64(slot) * i64(db.interval)
		case:
			break loop
		}
	}
	return {have_header, false, samples}
}

@(private = "file")
rewrite_wal :: proc(db: ^Db) {
	nreg := reg_count(db.reg)
	vals := make([]i64, nreg)
	defer delete(vals)
	for slot in 0 ..< db.slots {
		any := false
		for &v, id in vals {
			v = MISSING
			if id < len(db.cols) && db.cols[id] != nil && db.cols[id][slot] != NONE32 {
				v = i64(db.cols[id][slot])
				any = true
			}
		}
		if any do wal_sample(db, slot, vals)
	}
}

// ------------------------------------------------------------ append / seal

// Append a sample (values indexed by registry id) at unix time t.
db_append :: proc(db: ^Db, t: i64, vals: []i64) -> Error {
	if db.wal_fd < 0 {
		if e := db_recover(db, t); e != .None do return e
	}
	if t < db.open_start do return .None // clock went backwards; drop
	if t >= db.open_start + i64(db.tiers.raw.chunk_secs) {
		if e := db_seal_open(db); e != .None do return e
		db.open_start = tier_chunk_start(db.tiers.raw, t)
		if e := wal_reset(db); e != .None do return e
	}
	slot := u32(div_floor(t - db.open_start, i64(db.interval)))
	for v, id in vals do if v != MISSING do db_put(db, u32(id), slot, v)
	wal_sample(db, slot, vals)
	db.last_t = t
	mono := mono_ns()
	if mono - db.last_sync_ns >= db.sync_every_ns {
		db_sync(db)
		db.last_sync_ns = mono
	}
	return .None
}

// Encode the open chunk to raw/<start>.vch, update rollups, apply retention.
db_seal_open :: proc(db: ^Db) -> Error {
	any := false
	for c in db.cols {
		if c != nil {
			any = true
			break
		}
	}
	if !any do return .None
	w := chunk_writer_init(&db.scratch, .Raw, db.open_start, db.interval, db.slots)
	defer chunk_writer_destroy(&w)
	raws: [dynamic]RawSeries
	defer {
		for rs in raws do delete(rs.vals)
		delete(raws)
	}
	for c, id in db.cols {
		if c == nil do continue
		v64 := make([]i64, db.slots)
		for x, i in c do v64[i] = x == NONE32 ? MISSING : i64(x)
		s := reg_get(db.reg, u32(id))
		append(&raws, RawSeries{name = s.name, scale = s.scale, vals = v64})
		cols := [1][]i64{v64}
		chunk_writer_add(&w, s.name, s.scale, cols[:])
	}
	if e := write_atomic(tier_dir(db.root, "raw"), chunk_name(db.open_start), chunk_writer_finish(&w)); e != .None do return e
	for tier in ([2]Tier{db.tiers.m1, db.tiers.m15}) {
		if e := rollup_into(&db.scratch, db.root, tier, db.open_start, db.interval, raws[:]); e != .None {
			eprintf("vitals: rollup %s failed: %v\n", tier.name, e)
		}
	}
	clear_open(db)
	db.sealed += 1
	db_retention(db, now())
	return .None
}

db_retention :: proc(db: ^Db, now: i64) {
	for t in ([3]Tier{db.tiers.raw, db.tiers.m1, db.tiers.m15}) do apply_retention(db.root, t, now)
}

// Flush (the open chunk stays in the WAL for the next start).
db_close :: proc(db: ^Db) {
	db_sync(db)
}

// Range query across files of the chosen tier plus the open chunk.
db_query :: proc(db: ^Db, names: []string, start: i64, end: i64, step: u32) -> Result {
	tier := pick_tier(&db.tiers, start, step, now())
	res := new_result(names, start, end, step, tier.name)
	query_files(db.root, tier, &res)
	for s, si in res.series {
		id, ok := reg_find(db.reg, s.name)
		if !ok do continue
		if int(id) >= len(db.cols) do continue
		c := db.cols[id]
		if c == nil do continue
		result_add_raw_i32(&res, si, db.open_start, db.interval, c, reg_get(db.reg, id).scale)
	}
	return res
}
