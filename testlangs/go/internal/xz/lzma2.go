package xz

import "encoding/binary"

// LZMA model constants.
const (
	numStates     = 12
	posStatesMax  = 1 << 4
	lenToPosState = 4
	distModelEnd  = 14
	fullDistances = 1 << (distModelEnd / 2)
	alignBits     = 4
	literalCoder  = 0x300
	matchLenMin   = 2
	probInit      = 1 << 10
)

// rangeDec is the LZMA range decoder over one LZMA2 chunk. Reads past the end
// of in yield zero bytes; the caller detects the overrun afterwards via pos, so
// the hot path needs no error plumbing and every loop stays bounded.
type rangeDec struct {
	in   []byte
	pos  int
	rng  uint32
	code uint32
}

func (r *rangeDec) init(in []byte) bool {
	if len(in) < 5 || in[0] != 0 {
		return false
	}
	*r = rangeDec{in: in, pos: 5, rng: 0xFFFFFFFF, code: binary.BigEndian.Uint32(in[1:5])}
	return true
}

func (r *rangeDec) normalize() {
	if r.rng < 1<<24 {
		r.rng <<= 8
		r.code <<= 8
		if r.pos < len(r.in) {
			r.code |= uint32(r.in[r.pos])
		}
		r.pos++
	}
}

func (r *rangeDec) bit(p *uint16) uint32 {
	r.normalize()
	bound := (r.rng >> 11) * uint32(*p)
	if r.code < bound {
		r.rng = bound
		*p += (1<<11 - *p) >> 5
		return 0
	}
	r.rng -= bound
	r.code -= bound
	*p -= *p >> 5
	return 1
}

// tree decodes a bits-wide symbol MSB first; len(p) must be >= 1<<bits.
func (r *rangeDec) tree(p []uint16, bits uint) uint32 {
	s := uint32(1)
	for i := uint(0); i < bits; i++ {
		s = s<<1 | r.bit(&p[s])
	}
	return s - 1<<bits
}

// reverse decodes a bits-wide symbol LSB first; len(p) must be >= 1<<bits.
func (r *rangeDec) reverse(p []uint16, bits uint) uint32 {
	s, v := uint32(1), uint32(0)
	for i := uint(0); i < bits; i++ {
		b := r.bit(&p[s])
		s = s<<1 | b
		v |= b << i
	}
	return v
}

func (r *rangeDec) direct(bits uint) uint32 {
	var v uint32
	for ; bits > 0; bits-- {
		r.normalize()
		r.rng >>= 1
		r.code -= r.rng
		mask := 0 - (r.code >> 31) // all ones if code went "negative"
		r.code += r.rng & mask
		v = v<<1 + mask + 1
	}
	return v
}

type lenDec struct {
	choice, choice2 uint16
	low, mid        [posStatesMax][8]uint16
	high            [256]uint16
}

func (l *lenDec) decode(r *rangeDec, posState uint32) uint32 {
	if r.bit(&l.choice) == 0 {
		return matchLenMin + r.tree(l.low[posState][:], 3)
	}
	if r.bit(&l.choice2) == 0 {
		return matchLenMin + 8 + r.tree(l.mid[posState][:], 3)
	}
	return matchLenMin + 16 + r.tree(l.high[:], 8)
}

// probs holds every adaptive probability of the LZMA model.
type probs struct {
	isMatch    [numStates * posStatesMax]uint16
	isRep      [numStates]uint16
	isRep0     [numStates]uint16
	isRep1     [numStates]uint16
	isRep2     [numStates]uint16
	isRep0Long [numStates * posStatesMax]uint16
	distSlot   [lenToPosState][64]uint16
	distSpec   [fullDistances - distModelEnd + 1]uint16 // [0] unused, see distance
	align      [1 << alignBits]uint16
	matchLen   lenDec
	repLen     lenDec
	literal    [literalCoder << 4]uint16 // lc+lp <= 4 in LZMA2
}

var initialProbs = func() (p probs) {
	fill := func(s []uint16) {
		for i := range s {
			s[i] = probInit
		}
	}
	fill(p.isMatch[:])
	fill(p.isRep[:])
	fill(p.isRep0[:])
	fill(p.isRep1[:])
	fill(p.isRep2[:])
	fill(p.isRep0Long[:])
	for i := range p.distSlot {
		fill(p.distSlot[i][:])
	}
	fill(p.distSpec[:])
	fill(p.align[:])
	fill(p.literal[:])
	for _, l := range []*lenDec{&p.matchLen, &p.repLen} {
		l.choice, l.choice2 = probInit, probInit
		for i := range l.low {
			fill(l.low[i][:])
			fill(l.mid[i][:])
		}
		fill(l.high[:])
	}
	return p
}()

type lzmaDec struct {
	lc, lp, pb uint
	dictSize   uint32
	state      uint32
	rep        [4]uint32
	p          probs
}

func (d *lzmaDec) setProps(b byte) bool {
	if b >= 9*5*5 {
		return false
	}
	d.lc, d.lp, d.pb = uint(b%9), uint(b/9%5), uint(b/45)
	return d.lc+d.lp <= 4
}

func (d *lzmaDec) resetState() {
	d.state = 0
	d.rep = [4]uint32{}
	d.p = initialProbs
}

// chunk decodes one LZMA chunk whose compressed bytes are exactly in, filling
// out[pos:end]. Bytes from dictStart on are the current dictionary.
func (d *lzmaDec) chunk(in, out []byte, dictStart, pos, end int) error {
	var r rangeDec
	if !r.init(in) {
		return corrupt("bad LZMA chunk start")
	}
	p := &d.p
	pbMask := uint32(1)<<d.pb - 1
	lpMask := uint32(1)<<d.lp - 1
	state, rep := d.state, d.rep
	for pos < end {
		dpos := uint32(pos - dictStart) // < 2^32: dictionary positions fit in uint32
		posState := dpos & pbMask
		if r.bit(&p.isMatch[state<<4|posState]) == 0 {
			prev := uint32(0)
			if pos > dictStart {
				prev = uint32(out[pos-1])
			}
			lit := p.literal[literalCoder*(((dpos&lpMask)<<d.lc)+prev>>(8-d.lc)):][:literalCoder]
			sym := uint32(1)
			if state < 7 {
				for sym < 0x100 {
					sym = sym<<1 | r.bit(&lit[sym])
				}
			} else {
				var mb uint32
				if rep[0] < dpos {
					mb = uint32(out[pos-int(rep[0])-1])
				}
				mb <<= 1
				offset := uint32(0x100)
				for sym < 0x100 {
					mbit := mb & offset
					mb <<= 1
					b := r.bit(&lit[offset+mbit+sym])
					sym = sym<<1 | b
					if b != 0 {
						offset = mbit
					} else {
						offset &^= mbit
					}
				}
			}
			out[pos] = byte(sym)
			pos++
			switch {
			case state < 4:
				state = 0
			case state < 10:
				state -= 3
			default:
				state -= 6
			}
			continue
		}

		var length uint32
		if r.bit(&p.isRep[state]) == 0 { // plain match
			rep[3], rep[2], rep[1] = rep[2], rep[1], rep[0]
			length = p.matchLen.decode(&r, posState)
			state = stateAfter(state, 7, 10)
			rep[0] = d.distance(&r, length)
			if rep[0] == 0xFFFFFFFF {
				return corrupt("end marker inside LZMA2 chunk")
			}
		} else {
			if r.bit(&p.isRep0[state]) == 0 {
				if r.bit(&p.isRep0Long[state<<4|posState]) == 0 { // short rep
					state = stateAfter(state, 9, 11)
					length = 1
				}
			} else {
				var dist uint32
				if r.bit(&p.isRep1[state]) == 0 {
					dist = rep[1]
				} else {
					if r.bit(&p.isRep2[state]) == 0 {
						dist = rep[2]
					} else {
						dist = rep[3]
						rep[3] = rep[2]
					}
					rep[2] = rep[1]
				}
				rep[1] = rep[0]
				rep[0] = dist
			}
			if length == 0 {
				state = stateAfter(state, 8, 11)
				length = p.repLen.decode(&r, posState)
			}
		}

		dist := int(rep[0]) + 1
		if rep[0] >= dpos || rep[0] >= d.dictSize {
			return corrupt("match distance beyond dictionary")
		}
		if int(length) > end-pos {
			return corrupt("match crosses chunk end")
		}
		src := pos - dist
		if dist >= int(length) {
			copy(out[pos:pos+int(length)], out[src:])
			pos += int(length)
		} else {
			for i := 0; i < int(length); i++ {
				out[pos] = out[src+i]
				pos++
			}
		}
	}
	r.normalize()
	d.state, d.rep = state, rep
	if r.pos != len(in) {
		return corrupt("LZMA chunk size mismatch")
	}
	// the range coder must end at code 0 (liblzma's rc_is_finished, and
	// Zig's import since zig-fixes3): a flip in the chunk's last bytes that
	// decodes to the same bytes is still corrupt
	if r.code != 0 {
		return corrupt("LZMA chunk does not end at code 0")
	}
	return nil
}

func stateAfter(state, ifLit, ifMatch uint32) uint32 {
	if state < 7 {
		return ifLit
	}
	return ifMatch
}

func (d *lzmaDec) distance(r *rangeDec, length uint32) uint32 {
	lenState := min(length-matchLenMin, lenToPosState-1)
	slot := r.tree(d.p.distSlot[lenState][:], 6)
	if slot < 4 {
		return slot
	}
	n := uint(slot>>1 - 1)
	dist := (2 | slot&1) << n
	if slot < distModelEnd {
		// The reference decoder indexes dist_special[dist-slot-1+s] for tree
		// node s >= 1; distSpec is shifted by one so the base is never < 0.
		return dist + r.reverse(d.p.distSpec[dist-slot:], n)
	}
	dist += r.direct(n-alignBits) << alignBits
	return dist + r.reverse(d.p.align[:], alignBits)
}

// decodeLZMA2 decodes LZMA2 chunks from in until the end marker, appending to
// out. It returns the extended output and the number of input bytes used.
func decodeLZMA2(in, out []byte, maxOut int, dictProp byte) ([]byte, int, error) {
	if dictProp > 40 {
		return nil, 0, corrupt("bad LZMA2 dictionary size")
	}
	d := &lzmaDec{dictSize: 0xFFFFFFFF}
	if dictProp < 40 {
		d.dictSize = (2 | uint32(dictProp)&1) << (dictProp/2 + 11)
	}
	needDictReset, needProps := true, true
	dictStart := len(out)
	pos := 0
	for {
		if pos >= len(in) {
			return nil, 0, ErrTruncated
		}
		c := in[pos]
		pos++
		if c == 0x00 {
			return out, pos, nil
		}
		if c >= 0xE0 || c == 0x01 {
			needDictReset, needProps = false, true
			dictStart = len(out)
		} else if needDictReset {
			return nil, 0, corrupt("LZMA2 stream does not start with a dictionary reset")
		}
		if c < 0x80 && c > 0x02 {
			return nil, 0, corrupt("bad LZMA2 control byte")
		}
		hdr := 2
		if c >= 0x80 {
			hdr = 4
		}
		if pos+hdr > len(in) {
			return nil, 0, ErrTruncated
		}
		unpacked := int(binary.BigEndian.Uint16(in[pos:])) + 1
		pos += hdr
		if c < 0x80 { // uncompressed chunk
			if pos+unpacked > len(in) {
				return nil, 0, ErrTruncated
			}
			if unpacked > maxOut-len(out) {
				return nil, 0, ErrTooLarge
			}
			out = grow(out, unpacked, maxOut)
			copy(out[len(out)-unpacked:], in[pos:])
			pos += unpacked
			continue
		}
		unpacked += int(c&0x1F) << 16
		packed := int(binary.BigEndian.Uint16(in[pos-2:])) + 1
		if c >= 0xC0 {
			if pos >= len(in) {
				return nil, 0, ErrTruncated
			}
			if !d.setProps(in[pos]) {
				return nil, 0, corrupt("bad LZMA properties")
			}
			pos++
			needProps = false
		} else if needProps {
			return nil, 0, corrupt("LZMA chunk without properties")
		}
		if c >= 0xA0 {
			d.resetState()
		}
		if pos+packed > len(in) {
			return nil, 0, ErrTruncated
		}
		if unpacked > maxOut-len(out) {
			return nil, 0, ErrTooLarge
		}
		start := len(out)
		out = grow(out, unpacked, maxOut)
		if err := d.chunk(in[pos:pos+packed], out, dictStart, start, len(out)); err != nil {
			return nil, 0, err
		}
		pos += packed
	}
}

// grow extends out by n bytes, amortizing reallocations without reserving
// more than limit bytes (the caller guarantees len(out)+n <= limit).
func grow(out []byte, n, limit int) []byte {
	if need := len(out) + n; need > cap(out) {
		grown := make([]byte, len(out), max(need, min(2*cap(out), limit)))
		copy(grown, out)
		out = grown
	}
	return out[:len(out)+n]
}
