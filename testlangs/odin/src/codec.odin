// Column codec: integer series -> compact bytes. See docs/FORMAT.md in the
// Zig repository ("Column encoding").
//
//   presence   varint run count, then run lengths (present, missing, present, ...)
//   mode       u8: 0 empty, 1 const, 2 frame-of-reference, 3 delta, 4 delta-of-delta
//   payload    mode-specific header varints + Simple-8b words
package vitals

import "base:intrinsics"
import "core:hash"

// Missing value marker inside i64 columns.
MISSING :: min(i64)

Mode :: enum u8 {
	Empty    = 0,
	Constant = 1,
	Frame    = 2,
	Delta    = 3,
	Dod      = 4,
}

zigzag :: #force_inline proc(v: i64) -> u64 {
	return u64((v << 1) ~ (v >> 63))
}

unzigzag :: #force_inline proc(u: u64) -> i64 {
	return i64(u >> 1) ~ -i64(u & 1)
}

crc32 :: proc(data: []u8) -> u32 {
	return hash.crc32(data)
}

// ---------------------------------------------------------------- Buf

Buf :: struct {
	list: [dynamic]u8,
}

buf_make :: proc(allocator := context.allocator) -> Buf {
	return Buf{list = make([dynamic]u8, allocator)}
}

buf_destroy :: proc(b: ^Buf) {
	delete(b.list)
}

buf_clear :: #force_inline proc(b: ^Buf) {
	clear(&b.list)
}

buf_len :: #force_inline proc(b: ^Buf) -> int {
	return len(b.list)
}

buf_items :: #force_inline proc(b: ^Buf) -> []u8 {
	return b.list[:]
}

buf_byte :: #force_inline proc(b: ^Buf, v: u8) {
	append(&b.list, v)
}

buf_bytes :: proc(b: ^Buf, v: []u8) {
	append(&b.list, ..v)
}

buf_string :: proc(b: ^Buf, v: string) {
	append(&b.list, v)
}

buf_varint :: proc(b: ^Buf, v_in: u64) {
	v := v_in
	for v >= 0x80 {
		append(&b.list, u8(v) | 0x80)
		v >>= 7
	}
	append(&b.list, u8(v))
}

buf_svarint :: proc(b: ^Buf, v: i64) {
	buf_varint(b, zigzag(v))
}

buf_u16 :: proc(b: ^Buf, v: u16) {
	append(&b.list, u8(v), u8(v >> 8))
}

buf_u32 :: proc(b: ^Buf, v: u32) {
	append(&b.list, u8(v), u8(v >> 8), u8(v >> 16), u8(v >> 24))
}

buf_i32 :: proc(b: ^Buf, v: i32) {
	buf_u32(b, u32(v))
}

buf_u64 :: proc(b: ^Buf, v: u64) {
	for i in 0 ..< 8 do append(&b.list, u8(v >> (8 * uint(i))))
}

buf_i64 :: proc(b: ^Buf, v: i64) {
	buf_u64(b, u64(v))
}

// Length-prefixed (varint) string.
buf_str :: proc(b: ^Buf, s: string) {
	buf_varint(b, u64(len(s)))
	append(&b.list, s)
}

put_u32 :: proc(dst: []u8, v: u32) {
	dst[0] = u8(v)
	dst[1] = u8(v >> 8)
	dst[2] = u8(v >> 16)
	dst[3] = u8(v >> 24)
}

get_u32 :: proc(s: []u8) -> u32 {
	return u32(s[0]) | u32(s[1]) << 8 | u32(s[2]) << 16 | u32(s[3]) << 24
}

get_u64 :: proc(s: []u8) -> u64 {
	v: u64
	for i in 0 ..< 8 do v |= u64(s[i]) << (8 * uint(i))
	return v
}

// ---------------------------------------------------------------- Reader

// Bounds-checked reader over a byte slice. Every read returns ok=false on
// truncation, which callers treat as corrupt input.
Reader :: struct {
	data: []u8,
	pos:  int,
}

rd_rest :: #force_inline proc(r: ^Reader) -> int {
	return len(r.data) - r.pos
}

rd_byte :: proc(r: ^Reader) -> (v: u8, ok: bool) {
	if r.pos >= len(r.data) do return 0, false
	r.pos += 1
	return r.data[r.pos - 1], true
}

rd_take :: proc(r: ^Reader, n: int) -> (v: []u8, ok: bool) {
	if n < 0 || n > rd_rest(r) do return nil, false
	r.pos += n
	return r.data[r.pos - n:r.pos], true
}

rd_varint :: proc(r: ^Reader) -> (res: u64, ok: bool) {
	v: u64 = 0
	shift: uint = 0
	for {
		b := rd_byte(r) or_return
		if shift == 63 && b > 1 do return 0, false
		v |= u64(b & 0x7f) << shift
		if b & 0x80 == 0 do return v, true
		shift += 7
		if shift > 63 do return 0, false
	}
}

rd_svarint :: proc(r: ^Reader) -> (v: i64, ok: bool) {
	u := rd_varint(r) or_return
	return unzigzag(u), true
}

rd_u16 :: proc(r: ^Reader) -> (v: u16, ok: bool) {
	s := rd_take(r, 2) or_return
	return u16(s[0]) | u16(s[1]) << 8, true
}

rd_u32 :: proc(r: ^Reader) -> (v: u32, ok: bool) {
	s := rd_take(r, 4) or_return
	return get_u32(s), true
}

rd_i32 :: proc(r: ^Reader) -> (res: i32, ok: bool) {
	v := rd_u32(r) or_return
	return i32(v), true
}

rd_u64 :: proc(r: ^Reader) -> (v: u64, ok: bool) {
	s := rd_take(r, 8) or_return
	return get_u64(s), true
}

rd_i64 :: proc(r: ^Reader) -> (res: i64, ok: bool) {
	v := rd_u64(r) or_return
	return i64(v), true
}

// varint-length-prefixed bytes
rd_str :: proc(r: ^Reader) -> (v: string, ok: bool) {
	n := rd_varint(r) or_return
	if n > u64(rd_rest(r)) do return "", false
	s := rd_take(r, int(n)) or_return
	return string(s), true
}

// ---------------------------------------------------------------- Simple-8b

@(rodata)
SEL_COUNT := [16]u8{240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1}
@(rodata)
SEL_BITS := [16]u8{0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60}

MAX_SIMPLE8B :: (u64(1) << 60) - 1

bits_needed :: #force_inline proc(v: u64) -> u8 {
	if v == 0 do return 0
	return u8(64 - intrinsics.count_leading_zeros(v))
}

// Append Simple-8b words for vals (each must be <= MAX_SIMPLE8B). Returns words written.
simple8b_encode :: proc(out: ^Buf, vals: []u64) -> int {
	i := 0
	words := 0
	for i < len(vals) {
		remaining := len(vals) - i
		sel := 0
		for ; sel < 16; sel += 1 {
			if sel < 2 && remaining < int(SEL_COUNT[sel]) do continue
			n := min(int(SEL_COUNT[sel]), remaining)
			bits := SEL_BITS[sel]
			ok := true
			for v in vals[i:i + n] {
				if bits_needed(v) > bits {
					ok = false
					break
				}
			}
			if ok do break
		}
		assert(sel < 16)
		n := min(int(SEL_COUNT[sel]), remaining)
		word := u64(sel) << 60
		if sel >= 2 {
			bits := uint(SEL_BITS[sel])
			for v, k in vals[i:i + n] do word |= v << (bits * uint(k))
		}
		buf_u64(out, word)
		words += 1
		i += n
	}
	return words
}

// Decode exactly len(out) values from nwords words read from r.
simple8b_decode :: proc(r: ^Reader, nwords: int, out: []u64) -> bool {
	i := 0
	for _ in 0 ..< nwords {
		word := rd_u64(r) or_return
		sel := word >> 60
		n := int(SEL_COUNT[sel])
		bits := uint(SEL_BITS[sel])
		take := min(n, len(out) - i)
		if take == 0 do return false
		if sel < 2 {
			if n > len(out) - i do return false
			for k in 0 ..< n do out[i + k] = 0
		} else {
			mask := (u64(1) << bits) - 1
			for k in 0 ..< take do out[i + k] = (word >> (bits * uint(k))) & mask
		}
		i += take
	}
	return i == len(out)
}

// ---------------------------------------------------------------- columns

// Scratch space reused across columns so steady-state encoding doesn't allocate.
Scratch :: struct {
	vals: [dynamic]i64,
	u:    [dynamic]u64,
	tmp:  [4]Buf,
}

scratch_make :: proc() -> Scratch {
	return Scratch{}
}

scratch_destroy :: proc(s: ^Scratch) {
	delete(s.vals)
	delete(s.u)
	for &t in s.tmp do buf_destroy(&t)
}

// Returns false when a value does not fit Simple-8b (span > 2^60).
@(private = "file")
encode_mode :: proc(s: ^Scratch, out: ^Buf, mode: Mode, vals: []i64) -> bool {
	clear(&s.u)
	reserve(&s.u, len(vals))
	switch mode {
	case .Empty:
	case .Constant:
		buf_svarint(out, vals[0])
	case .Frame:
		lo := vals[0]
		for v in vals do lo = min(lo, v)
		buf_svarint(out, lo)
		for v in vals do append(&s.u, u64(v - lo))
	case .Delta:
		buf_svarint(out, vals[0])
		prev := vals[0]
		for v in vals[1:] {
			append(&s.u, zigzag(v - prev))
			prev = v
		}
	case .Dod:
		buf_svarint(out, vals[0])
		if len(vals) >= 2 {
			pd := vals[1] - vals[0]
			buf_svarint(out, pd)
			prev := vals[1]
			for v in vals[2:] {
				d := v - prev
				append(&s.u, zigzag(d - pd))
				pd = d
				prev = v
			}
		}
	}
	if mode == .Empty || mode == .Constant do return true
	for x in s.u do if x > MAX_SIMPLE8B do return false
	words := &s.tmp[3]
	buf_clear(words)
	n := simple8b_encode(words, s.u[:])
	buf_varint(out, u64(n))
	buf_bytes(out, buf_items(words))
	return true
}

// Encode one column of len(slots) slots (MISSING = absent) onto out.
// Returns false if the values cannot be encoded (span > 2^60).
encode_column :: proc(s: ^Scratch, out: ^Buf, slots: []i64) -> bool {
	clear(&s.vals)
	{
		nruns := 0
		present := true
		run: u64 = 0
		tmp := &s.tmp[0]
		buf_clear(tmp)
		for v in slots {
			p := v != MISSING
			if p != present {
				buf_varint(tmp, run)
				nruns += 1
				run = 0
				present = p
			}
			run += 1
			if p do append(&s.vals, v)
		}
		buf_varint(tmp, run)
		nruns += 1
		buf_varint(out, u64(nruns))
		buf_bytes(out, buf_items(tmp))
	}
	vals := s.vals[:]
	if len(vals) == 0 {
		buf_byte(out, u8(Mode.Empty))
		return true
	}
	all_same := true
	for v in vals {
		if v != vals[0] {
			all_same = false
			break
		}
	}
	if all_same {
		buf_byte(out, u8(Mode.Constant))
		buf_svarint(out, vals[0])
		return true
	}
	best := Mode.Empty
	have := false
	best_len := max(int)
	for m in ([3]Mode{.Frame, .Delta, .Dod}) {
		cand := &s.tmp[1]
		buf_clear(cand)
		if !encode_mode(s, cand, m, vals) do continue
		if buf_len(cand) < best_len {
			best_len = buf_len(cand)
			best = m
			have = true
			s.tmp[1], s.tmp[2] = s.tmp[2], s.tmp[1]
		}
	}
	if !have do return false
	buf_byte(out, u8(best))
	buf_bytes(out, buf_items(&s.tmp[2]))
	return true
}

@(private = "file")
read_words :: proc(r: ^Reader, out: []u64) -> bool {
	nw := rd_varint(r) or_return
	if nw > u64(rd_rest(r) / 8) do return false
	return simple8b_decode(r, int(nw), out)
}

// Decode a column into out (whose length is the slot count).
decode_column :: proc(r: ^Reader, out: []i64, u_scratch: ^[dynamic]u64) -> bool {
	nruns := rd_varint(r) or_return
	if nruns == 0 || nruns > u64(len(out)) + 1 do return false
	pos := 0
	present := true
	npresent := 0
	for _ in 0 ..< nruns {
		run := rd_varint(r) or_return
		if run > u64(len(out) - pos) do return false
		n := int(run)
		fill: i64 = present ? 0 : MISSING
		for k in 0 ..< n do out[pos + k] = fill
		if present do npresent += n
		pos += n
		present = !present
	}
	if pos != len(out) do return false
	mb := rd_byte(r) or_return
	if mb > 4 do return false
	mode := Mode(mb)
	if mode == .Empty do return npresent == 0
	if npresent == 0 do return false
	resize(u_scratch, npresent)
	vals := u_scratch[:]
	switch mode {
	case .Empty:
		unreachable()
	case .Constant:
		cv := rd_svarint(r) or_return
		for &v in vals do v = u64(cv)
	case .Frame:
		lo := rd_svarint(r) or_return
		read_words(r, vals) or_return
		for &v in vals do v = u64(lo + i64(v))
	case .Delta:
		prev := rd_svarint(r) or_return
		tail := vals[1:]
		read_words(r, tail) or_return
		vals[0] = u64(prev)
		for &v in tail {
			prev += unzigzag(v)
			v = u64(prev)
		}
	case .Dod:
		prev := rd_svarint(r) or_return
		vals[0] = u64(prev)
		if len(vals) >= 2 {
			d := rd_svarint(r) or_return
			prev += d
			vals[1] = u64(prev)
			tail := vals[2:]
			read_words(r, tail) or_return
			for &v in tail {
				d += unzigzag(v)
				prev += d
				v = u64(prev)
			}
		} else {
			read_words(r, vals[0:0]) or_return
		}
	}
	j := 0
	for &o in out {
		if o != MISSING {
			o = i64(vals[j])
			j += 1
		}
	}
	return true
}
