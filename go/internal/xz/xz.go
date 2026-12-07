// Package xz is a small, self-contained decoder for the .xz container format
// restricted to the LZMA2 filter, which is what `xz` produces by default.
//
// The whole input is held in memory and the whole output is produced in one
// call. Hostile input yields an error, never a panic, and the output is
// bounded by the caller's maxOut. The LZMA2 dictionary is the output buffer
// itself (matches copy from bytes already produced, bounded by the dictionary
// size property), so no separate window is allocated.
package xz

import (
	"bytes"
	"crypto/sha256"
	"encoding/binary"
	"errors"
	"fmt"
	"hash"
	"hash/crc32"
	"hash/crc64"
)

var (
	// ErrTruncated reports input that ends before the format says it should.
	ErrTruncated = errors.New("xz: truncated input")
	// ErrTooLarge reports output that would exceed the caller's maxOut.
	ErrTooLarge = errors.New("xz: output exceeds limit")
	// ErrUnsupported reports valid-looking features this decoder lacks.
	ErrUnsupported = errors.New("xz: unsupported feature")
)

func corrupt(what string) error { return fmt.Errorf("xz: corrupt input: %s", what) }

var (
	headerMagic = []byte{0xFD, '7', 'z', 'X', 'Z', 0x00}
	footerMagic = []byte{'Y', 'Z'}
	crc64Table  = crc64.MakeTable(crc64.ECMA)
)

const (
	checkNone   = 0x0
	checkCRC32  = 0x1
	checkCRC64  = 0x4
	checkSHA256 = 0xA
	filterLZMA2 = 0x21
)

// checkSizes gives the size of every check ID the format defines, so that
// unknown checks can be described precisely even though we reject them.
var checkSizes = [16]int{0, 4, 4, 4, 8, 8, 8, 16, 16, 16, 32, 32, 32, 64, 64, 64}

// Decode decompresses a complete .xz file (one or more concatenated streams,
// optionally separated or followed by stream padding). It returns an error if
// the input is malformed, uses unsupported features, or would decompress to
// more than maxOut bytes.
func Decode(data []byte, maxOut int) ([]byte, error) {
	if maxOut < 0 {
		maxOut = 0
	}
	out := []byte{}
	for streams := 0; ; streams++ {
		if streams > 0 {
			pad := 0
			for pad < len(data) && data[pad] == 0 {
				pad++
			}
			if pad%4 != 0 {
				return nil, corrupt("stream padding not a multiple of 4")
			}
			data = data[pad:]
			if len(data) == 0 {
				return out, nil
			}
		}
		var n int
		var err error
		out, n, err = decodeStream(data, out, maxOut)
		if err != nil {
			return nil, err
		}
		data = data[n:]
	}
}

// DecodeFirst decompresses the first stream of data and ignores whatever
// follows its footer (as Zig's import does). Every check in the stream is
// verified: block header CRC32, reserved bits and declared sizes, the block
// checks, the index and the footer.
func DecodeFirst(data []byte, maxOut int) ([]byte, error) {
	out, _, err := decodeStream(data, []byte{}, max(maxOut, 0))
	return out, err
}

type record struct{ unpadded, uncompressed uint64 }

// decodeStream decodes one stream at the start of p, appending to out. It
// returns the extended output and the number of input bytes consumed.
func decodeStream(p, out []byte, maxOut int) ([]byte, int, error) {
	if len(p) < 12 {
		return nil, 0, ErrTruncated
	}
	if !bytes.Equal(p[:6], headerMagic) {
		return nil, 0, corrupt("bad stream header magic")
	}
	flags := p[6:8]
	if crc32.ChecksumIEEE(flags) != binary.LittleEndian.Uint32(p[8:12]) {
		return nil, 0, corrupt("stream header CRC32 mismatch")
	}
	if flags[0] != 0 || flags[1]&0xF0 != 0 {
		return nil, 0, fmt.Errorf("%w: stream flags %#x", ErrUnsupported, flags)
	}
	check := flags[1] & 0x0F
	if check != checkNone && check != checkCRC32 && check != checkCRC64 && check != checkSHA256 {
		return nil, 0, fmt.Errorf("%w: check type %#x", ErrUnsupported, check)
	}
	checkSize := checkSizes[check]

	pos := 12
	var records []record
	for {
		if pos >= len(p) {
			return nil, 0, ErrTruncated
		}
		if p[pos] == 0 { // index indicator
			break
		}
		var rec record
		var n int
		var err error
		out, n, rec, err = decodeBlock(p[pos:], out, maxOut, check, checkSize)
		if err != nil {
			return nil, 0, err
		}
		pos += n
		records = append(records, rec)
	}

	// Index.
	idxStart := pos
	pos++
	count, n, err := uvarint(p[pos:])
	if err != nil {
		return nil, 0, err
	}
	pos += n
	if count != uint64(len(records)) {
		return nil, 0, corrupt("index record count mismatch")
	}
	for _, rec := range records {
		for _, want := range [2]uint64{rec.unpadded, rec.uncompressed} {
			v, n, err := uvarint(p[pos:])
			if err != nil {
				return nil, 0, err
			}
			if v != want {
				return nil, 0, corrupt("index does not match blocks")
			}
			pos += n
		}
	}
	for (pos-idxStart)%4 != 0 {
		if pos >= len(p) {
			return nil, 0, ErrTruncated
		}
		if p[pos] != 0 {
			return nil, 0, corrupt("nonzero index padding")
		}
		pos++
	}
	if pos+4 > len(p) {
		return nil, 0, ErrTruncated
	}
	if crc32.ChecksumIEEE(p[idxStart:pos]) != binary.LittleEndian.Uint32(p[pos:]) {
		return nil, 0, corrupt("index CRC32 mismatch")
	}
	pos += 4
	indexSize := uint64(pos - idxStart)

	// Stream footer.
	if pos+12 > len(p) {
		return nil, 0, ErrTruncated
	}
	f := p[pos : pos+12]
	if crc32.ChecksumIEEE(f[4:10]) != binary.LittleEndian.Uint32(f[0:4]) {
		return nil, 0, corrupt("stream footer CRC32 mismatch")
	}
	if (uint64(binary.LittleEndian.Uint32(f[4:8]))+1)*4 != indexSize {
		return nil, 0, corrupt("backward size does not match index")
	}
	if !bytes.Equal(f[8:10], flags) || !bytes.Equal(f[10:12], footerMagic) {
		return nil, 0, corrupt("bad stream footer")
	}
	return out, pos + 12, nil
}

// decodeBlock decodes one block (header, LZMA2 data, padding, check) at the
// start of p and returns the extended output, bytes consumed and its index
// record.
func decodeBlock(p, out []byte, maxOut int, check byte, checkSize int) ([]byte, int, record, error) {
	var rec record
	hdrSize := (int(p[0]) + 1) * 4
	if hdrSize > len(p) {
		return nil, 0, rec, ErrTruncated
	}
	hdr := p[:hdrSize]
	if crc32.ChecksumIEEE(hdr[:hdrSize-4]) != binary.LittleEndian.Uint32(hdr[hdrSize-4:]) {
		return nil, 0, rec, corrupt("block header CRC32 mismatch")
	}
	flags := hdr[1]
	if flags&0x3C != 0 {
		return nil, 0, rec, fmt.Errorf("%w: block flags %#x", ErrUnsupported, flags)
	}
	r := hdr[2 : hdrSize-4]
	field := func() (uint64, error) {
		v, n, err := uvarint(r)
		if err != nil {
			return 0, corrupt("block header field")
		}
		r = r[n:]
		return v, nil
	}
	compSize, uncSize := int64(-1), int64(-1)
	if flags&0x40 != 0 {
		v, err := field()
		if err != nil {
			return nil, 0, rec, err
		}
		if v == 0 || v > uint64(len(p)) {
			return nil, 0, rec, corrupt("bad compressed size")
		}
		compSize = int64(v)
	}
	if flags&0x80 != 0 {
		v, err := field()
		if err != nil {
			return nil, 0, rec, err
		}
		if v > uint64(maxOut-len(out)) {
			return nil, 0, rec, ErrTooLarge
		}
		uncSize = int64(v)
	}
	if flags&0x03 != 0 {
		return nil, 0, rec, fmt.Errorf("%w: filter chain with %d filters", ErrUnsupported, flags&3+1)
	}
	id, err := field()
	if err != nil {
		return nil, 0, rec, err
	}
	if id != filterLZMA2 {
		return nil, 0, rec, fmt.Errorf("%w: filter %#x (only LZMA2 is supported)", ErrUnsupported, id)
	}
	if psize, err := field(); err != nil || psize != 1 || len(r) < 1 {
		return nil, 0, rec, corrupt("bad LZMA2 filter properties")
	}
	dictProp := r[0]
	for _, b := range r[1:] {
		if b != 0 {
			return nil, 0, rec, corrupt("nonzero block header padding")
		}
	}

	data := p[hdrSize:]
	if compSize >= 0 {
		if compSize > int64(len(data)) {
			return nil, 0, rec, ErrTruncated
		}
		data = data[:compSize]
	}
	start := len(out)
	if uncSize >= 0 && cap(out)-start < int(uncSize) {
		grown := make([]byte, start, start+int(uncSize))
		copy(grown, out)
		out = grown
	}
	out, n, err := decodeLZMA2(data, out, maxOut, dictProp)
	if err != nil {
		return nil, 0, rec, err
	}
	if compSize >= 0 && int64(n) != compSize {
		return nil, 0, rec, corrupt("compressed size mismatch")
	}
	produced := len(out) - start
	if uncSize >= 0 && int64(produced) != uncSize {
		return nil, 0, rec, corrupt("uncompressed size mismatch")
	}
	pos := hdrSize + n
	for pad := n; pad%4 != 0; pad++ {
		if pos >= len(p) {
			return nil, 0, rec, ErrTruncated
		}
		if p[pos] != 0 {
			return nil, 0, rec, corrupt("nonzero block padding")
		}
		pos++
	}
	if pos+checkSize > len(p) {
		return nil, 0, rec, ErrTruncated
	}
	if !verifyCheck(check, out[start:], p[pos:pos+checkSize]) {
		return nil, 0, rec, corrupt("block check mismatch")
	}
	pos += checkSize
	rec.unpadded = uint64(hdrSize + n + checkSize)
	rec.uncompressed = uint64(produced)
	return out, pos, rec, nil
}

func verifyCheck(check byte, data, want []byte) bool {
	var h hash.Hash
	switch check {
	case checkNone:
		return true
	case checkCRC32:
		return crc32.ChecksumIEEE(data) == binary.LittleEndian.Uint32(want)
	case checkCRC64:
		return crc64.Checksum(data, crc64Table) == binary.LittleEndian.Uint64(want)
	case checkSHA256:
		h = sha256.New()
	default:
		return false
	}
	h.Write(data)
	return bytes.Equal(h.Sum(nil), want)
}

// uvarint reads the xz multibyte integer encoding: at most 9 bytes, little
// endian 7-bit groups, with no redundant trailing zero group.
func uvarint(b []byte) (uint64, int, error) {
	var v uint64
	for i := 0; i < 9; i++ {
		if i >= len(b) {
			return 0, 0, ErrTruncated
		}
		c := b[i]
		v |= uint64(c&0x7F) << (7 * i)
		if c&0x80 == 0 {
			if c == 0 && i > 0 {
				return 0, 0, corrupt("non-minimal integer")
			}
			return v, i + 1, nil
		}
	}
	return 0, 0, corrupt("integer too long")
}
