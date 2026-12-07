// Package codec encodes integer columns (presence runs + Simple-8b words) and
// provides the little-endian buffer and bounds-checked reader used by every
// on-disk and on-wire format. See docs/FORMAT.md, "Column encoding".
package codec

import (
	"encoding/binary"
	"errors"
	"math"
	"math/bits"
)

// Missing marks an absent slot in int64 columns.
const Missing int64 = math.MinInt64

// Column modes.
const (
	ModeEmpty    = 0
	ModeConstant = 1
	ModeFrame    = 2
	ModeDelta    = 3
	ModeDod      = 4
)

// ErrCorrupt is returned for any malformed input.
var ErrCorrupt = errors.New("Corrupt")

// ErrOverflow: values span more than 2^60 (not encodable).
var ErrOverflow = errors.New("Overflow")

func Zigzag(v int64) uint64   { return uint64((v << 1) ^ (v >> 63)) }
func Unzigzag(u uint64) int64 { return int64(u>>1) ^ -int64(u&1) }

// Buf is a growable little-endian byte buffer.
type Buf struct{ B []byte }

func (b *Buf) Len() int          { return len(b.B) }
func (b *Buf) Clear()            { b.B = b.B[:0] }
func (b *Buf) Byte(v byte)       { b.B = append(b.B, v) }
func (b *Buf) Bytes(v []byte)    { b.B = append(b.B, v...) }
func (b *Buf) String(v string)   { b.B = append(b.B, v...) }
func (b *Buf) U16(v uint16)      { b.B = binary.LittleEndian.AppendUint16(b.B, v) }
func (b *Buf) U32(v uint32)      { b.B = binary.LittleEndian.AppendUint32(b.B, v) }
func (b *Buf) U64(v uint64)      { b.B = binary.LittleEndian.AppendUint64(b.B, v) }
func (b *Buf) I32(v int32)       { b.U32(uint32(v)) }
func (b *Buf) I64(v int64)       { b.U64(uint64(v)) }
func (b *Buf) Svarint(v int64)   { b.Varint(Zigzag(v)) }
func (b *Buf) Varint(v uint64)   { b.B = binary.AppendUvarint(b.B, v) }
func (b *Buf) Str(s string)      { b.Varint(uint64(len(s))); b.String(s) }
func (b *Buf) StrBytes(s []byte) { b.Varint(uint64(len(s))); b.Bytes(s) }

// Reader is a bounds-checked cursor over a byte slice.
type Reader struct {
	Data []byte
	Pos  int
}

func NewReader(d []byte) *Reader { return &Reader{Data: d} }

func (r *Reader) Rest() int { return len(r.Data) - r.Pos }

func (r *Reader) Byte() (byte, error) {
	if r.Pos >= len(r.Data) {
		return 0, ErrCorrupt
	}
	r.Pos++
	return r.Data[r.Pos-1], nil
}

func (r *Reader) Take(n uint64) ([]byte, error) {
	if n > uint64(r.Rest()) {
		return nil, ErrCorrupt
	}
	s := r.Data[r.Pos : r.Pos+int(n)]
	r.Pos += int(n)
	return s, nil
}

// Varint reads an unsigned LEB128 value of at most 10 bytes (< 2^64).
func (r *Reader) Varint() (uint64, error) {
	var v uint64
	var shift uint
	for {
		b, err := r.Byte()
		if err != nil {
			return 0, err
		}
		if shift == 63 && b > 1 {
			return 0, ErrCorrupt
		}
		v |= uint64(b&0x7f) << shift
		if b&0x80 == 0 {
			return v, nil
		}
		shift += 7
		if shift > 63 {
			return 0, ErrCorrupt
		}
	}
}

func (r *Reader) Svarint() (int64, error) {
	u, err := r.Varint()
	return Unzigzag(u), err
}

func (r *Reader) U16() (uint16, error) {
	s, err := r.Take(2)
	if err != nil {
		return 0, err
	}
	return binary.LittleEndian.Uint16(s), nil
}

func (r *Reader) U32() (uint32, error) {
	s, err := r.Take(4)
	if err != nil {
		return 0, err
	}
	return binary.LittleEndian.Uint32(s), nil
}

func (r *Reader) U64() (uint64, error) {
	s, err := r.Take(8)
	if err != nil {
		return 0, err
	}
	return binary.LittleEndian.Uint64(s), nil
}

func (r *Reader) I32() (int32, error) { v, err := r.U32(); return int32(v), err }
func (r *Reader) I64() (int64, error) { v, err := r.U64(); return int64(v), err }

// Str reads a varint-length-prefixed string (bytes alias the input).
func (r *Reader) Str() ([]byte, error) {
	n, err := r.Varint()
	if err != nil {
		return nil, err
	}
	return r.Take(n)
}

// ---------------------------------------------------------------- Simple-8b

var selCount = [16]int{240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1}
var selBits = [16]uint{0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60}

// MaxSimple8b is the largest value a Simple-8b word can hold.
const MaxSimple8b uint64 = 1<<60 - 1

// Simple8bEncode appends words for vals (each <= MaxSimple8b); returns the
// number of words.
func Simple8bEncode(out *Buf, vals []uint64) int {
	i, words := 0, 0
	for i < len(vals) {
		remaining := len(vals) - i
		sel := 0
		for ; sel < 16; sel++ {
			if sel < 2 && remaining < selCount[sel] {
				continue // zero runs only when full
			}
			n := min(selCount[sel], remaining)
			b := selBits[sel]
			ok := true
			for _, v := range vals[i : i+n] {
				if uint(bits.Len64(v)) > b {
					ok = false
					break
				}
			}
			if ok {
				break
			}
		}
		n := min(selCount[sel], remaining)
		word := uint64(sel) << 60
		if sel >= 2 {
			b := selBits[sel]
			for k, v := range vals[i : i+n] {
				word |= v << (b * uint(k))
			}
		}
		out.U64(word)
		words++
		i += n
	}
	return words
}

// Simple8bDecode decodes exactly len(out) values from nwords words.
func Simple8bDecode(r *Reader, nwords int, out []uint64) error {
	i := 0
	for w := 0; w < nwords; w++ {
		word, err := r.U64()
		if err != nil {
			return err
		}
		sel := word >> 60
		n := selCount[sel]
		take := min(n, len(out)-i)
		if take == 0 {
			return ErrCorrupt
		}
		if sel < 2 {
			if n > len(out)-i {
				return ErrCorrupt
			}
			clear(out[i : i+n])
		} else {
			b := selBits[sel]
			mask := uint64(1)<<b - 1
			for k := 0; k < take; k++ {
				out[i+k] = (word >> (b * uint(k))) & mask
			}
		}
		i += take
	}
	if i != len(out) {
		return ErrCorrupt
	}
	return nil
}

// ---------------------------------------------------------------- columns

// Scratch is reused across columns so steady-state encoding doesn't allocate.
type Scratch struct {
	vals  []int64
	u     []uint64
	runs  Buf
	cand  Buf
	best  Buf
	words Buf
}

func (s *Scratch) encodeMode(out *Buf, mode int, vals []int64) error {
	s.u = s.u[:0]
	switch mode {
	case ModeFrame:
		lo := vals[0]
		for _, v := range vals {
			lo = min(lo, v)
		}
		out.Svarint(lo)
		for _, v := range vals {
			s.u = append(s.u, uint64(v-lo))
		}
	case ModeDelta:
		out.Svarint(vals[0])
		prev := vals[0]
		for _, v := range vals[1:] {
			s.u = append(s.u, Zigzag(v-prev))
			prev = v
		}
	case ModeDod:
		out.Svarint(vals[0])
		if len(vals) >= 2 {
			pd := vals[1] - vals[0]
			out.Svarint(pd)
			prev := vals[1]
			for _, v := range vals[2:] {
				d := v - prev
				s.u = append(s.u, Zigzag(d-pd))
				pd = d
				prev = v
			}
		}
	}
	for _, x := range s.u {
		if x > MaxSimple8b {
			return ErrOverflow
		}
	}
	s.words.Clear()
	n := Simple8bEncode(&s.words, s.u)
	out.Varint(uint64(n))
	out.Bytes(s.words.B)
	return nil
}

// EncodeColumn appends one column of len(slots) slots (Missing = absent).
func (s *Scratch) EncodeColumn(out *Buf, slots []int64) error {
	s.vals = s.vals[:0]
	s.runs.Clear()
	nruns := 0
	present := true
	run := uint64(0)
	for _, v := range slots {
		p := v != Missing
		if p != present {
			s.runs.Varint(run)
			nruns++
			run = 0
			present = p
		}
		run++
		if p {
			s.vals = append(s.vals, v)
		}
	}
	s.runs.Varint(run)
	nruns++
	out.Varint(uint64(nruns))
	out.Bytes(s.runs.B)
	vals := s.vals
	if len(vals) == 0 {
		out.Byte(ModeEmpty)
		return nil
	}
	same := true
	for _, v := range vals {
		if v != vals[0] {
			same = false
			break
		}
	}
	if same {
		out.Byte(ModeConstant)
		out.Svarint(vals[0])
		return nil
	}
	best := -1
	bestLen := math.MaxInt
	for _, m := range [...]int{ModeFrame, ModeDelta, ModeDod} {
		s.cand.Clear()
		if err := s.encodeMode(&s.cand, m, vals); err != nil {
			continue
		}
		if s.cand.Len() < bestLen {
			bestLen = s.cand.Len()
			best = m
			s.cand, s.best = s.best, s.cand
		}
	}
	if best < 0 {
		return ErrOverflow
	}
	out.Byte(byte(best))
	out.Bytes(s.best.B)
	return nil
}

func readWords(r *Reader, out []uint64) error {
	nw, err := r.Varint()
	if err != nil {
		return err
	}
	if nw > uint64(r.Rest()/8) {
		return ErrCorrupt
	}
	return Simple8bDecode(r, int(nw), out)
}

// DecodeColumn decodes a column into out (whose length is the slot count).
// u is scratch space, returned grown.
func DecodeColumn(r *Reader, out []int64, u []uint64) ([]uint64, error) {
	nruns, err := r.Varint()
	if err != nil {
		return u, err
	}
	if nruns == 0 || nruns > uint64(len(out))+1 {
		return u, ErrCorrupt
	}
	pos, npresent := 0, 0
	present := true
	for k := uint64(0); k < nruns; k++ {
		run, err := r.Varint()
		if err != nil {
			return u, err
		}
		if run > uint64(len(out)-pos) {
			return u, ErrCorrupt
		}
		n := int(run)
		fill := Missing
		if present {
			fill = 0
			npresent += n
		}
		for i := pos; i < pos+n; i++ {
			out[i] = fill
		}
		pos += n
		present = !present
	}
	if pos != len(out) {
		return u, ErrCorrupt
	}
	mode, err := r.Byte()
	if err != nil {
		return u, err
	}
	if mode > ModeDod {
		return u, ErrCorrupt
	}
	if mode == ModeEmpty {
		if npresent != 0 {
			return u, ErrCorrupt
		}
		return u, nil
	}
	if npresent == 0 {
		return u, ErrCorrupt
	}
	if cap(u) < npresent {
		u = make([]uint64, npresent)
	}
	vals := u[:npresent]
	switch mode {
	case ModeConstant:
		c, err := r.Svarint()
		if err != nil {
			return u, err
		}
		for i := range vals {
			vals[i] = uint64(c)
		}
	case ModeFrame:
		lo, err := r.Svarint()
		if err != nil {
			return u, err
		}
		if err := readWords(r, vals); err != nil {
			return u, err
		}
		for i := range vals {
			vals[i] = uint64(lo + int64(vals[i]))
		}
	case ModeDelta:
		prev, err := r.Svarint()
		if err != nil {
			return u, err
		}
		tail := vals[1:]
		if err := readWords(r, tail); err != nil {
			return u, err
		}
		vals[0] = uint64(prev)
		for i := range tail {
			prev += Unzigzag(tail[i])
			tail[i] = uint64(prev)
		}
	case ModeDod:
		prev, err := r.Svarint()
		if err != nil {
			return u, err
		}
		vals[0] = uint64(prev)
		if len(vals) >= 2 {
			d, err := r.Svarint()
			if err != nil {
				return u, err
			}
			prev += d
			vals[1] = uint64(prev)
			tail := vals[2:]
			if err := readWords(r, tail); err != nil {
				return u, err
			}
			for i := range tail {
				d += Unzigzag(tail[i])
				prev += d
				tail[i] = uint64(prev)
			}
		} else if err := readWords(r, vals[:0]); err != nil {
			return u, err
		}
	}
	j := 0
	for i := range out {
		if out[i] != Missing {
			out[i] = int64(vals[j])
			j++
		}
	}
	return u, nil
}
