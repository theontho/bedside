// The xz decoding of import.zig (`xzText`): the .xz container walked and
// verified as import.zig does, with LZMA2/LZMA decoded the way Zig 0.17's
// std.compress.lzma2 / std.compress.lzma do (the .NET BCL has no xz). The
// accept/reject decisions follow Zig, not liblzma: std's decoder needs no
// dictionary reset or properties before the first chunk (lc=lp=pb=0 until a
// chunk sets them), ignores the declared dictionary size (the dictionary is
// everything since the last dictionary reset), reads its range coder past a
// chunk's packed size (an error later), and import.zig adds the check that
// the range coder ends each LZMA chunk with code == 0.
//
// Errors are named as Zig's are: EndOfStream, NotXzStream or WrongChecksum
// for the 12-byte stream header, ReadFailed for anything after it.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;

namespace Vitals;

public static class Xz
{
    /// Any error after the stream header: surfaces as ReadFailed.
    sealed class Fail : Exception
    {
        public Fail(string what) : base(what) { }
    }

    /// The first xz stream of `blob`, decompressed and verified (bytes after
    /// its footer are ignored, as std does).
    public static byte[] Text(byte[] blob)
    {
        if (blob.Length < 6) throw new ZErr("EndOfStream");
        if (blob[0] != 0xFD || blob[1] != '7' || blob[2] != 'z' || blob[3] != 'X' || blob[4] != 'Z' || blob[5] != 0) throw new ZErr("NotXzStream");
        if (blob.Length < 12) throw new ZErr("EndOfStream");
        if (Crc32.Hash(blob.AsSpan(6, 2)) != BinaryPrimitives.ReadUInt32LittleEndian(blob.AsSpan(8))) throw new ZErr("WrongChecksum");
        try { return Body(blob); }
        catch (Fail) { throw new ZErr("ReadFailed"); }
    }

    /// std.Io.Reader.fixed over blob[pos..end]: EndOfStream (here Fail) when short.
    sealed class Rd
    {
        readonly byte[] d;
        public int Pos;
        readonly int end;
        public Rd(byte[] d, int pos, int end) { this.d = d; Pos = pos; this.end = end; }
        public int Left => end - Pos;
        public byte[] Buf => d;
        public byte Peek()
        {
            if (Pos >= end) throw new Fail("EndOfStream");
            return d[Pos];
        }
        public byte Byte()
        {
            if (Pos >= end) throw new Fail("EndOfStream");
            return d[Pos++];
        }
        /// Offset of the next n bytes, consumed.
        public int Take(ulong n)
        {
            if (n > (ulong)(end - Pos)) throw new Fail("EndOfStream");
            int at = Pos;
            Pos += (int)n;
            return at;
        }
        public ushort U16BE()
        {
            int at = Take(2);
            return BinaryPrimitives.ReadUInt16BigEndian(d.AsSpan(at));
        }
        public uint U32BE()
        {
            int at = Take(4);
            return BinaryPrimitives.ReadUInt32BigEndian(d.AsSpan(at));
        }
        public uint U32LE()
        {
            int at = Take(4);
            return BinaryPrimitives.ReadUInt32LittleEndian(d.AsSpan(at));
        }
        /// std.Io.Reader.takeLeb128(u64): up to 10 groups; extra groups of
        /// zero bits are consumed and accepted, anything that does not fit
        /// is Overflow.
        public ulong Leb()
        {
            ulong val = 0;
            for (int i = 0; i < 10; i++)
            {
                byte b = Byte();
                ulong bits = (ulong)(b & 0x7f);
                if (i < 9) val |= bits << (7 * i);
                else val |= unchecked(bits << 63);
                if (i == 9)
                {
                    bool fits = (bits >> 1) == 0;
                    while ((b & 0x80) != 0)
                    {
                        b = Byte();
                        if ((b & 0x7f) != 0) fits = false;
                    }
                    if (!fits) throw new Fail("Overflow");
                    return val;
                }
                if ((b & 0x80) == 0) return val;
            }
            throw new Fail("unreachable");
        }
    }

    /// Growable output; the LZMA2 dictionary of a block is Data[DictStart..Len].
    sealed class OutBuf
    {
        public byte[] Data = new byte[4096];
        public int Len;
        public void Ensure(long extra)
        {
            long need = Len + extra;
            if (need <= Data.Length) return;
            if (need > Array.MaxLength) throw new Fail("OutOfMemory");
            long cap = Math.Max(need, Math.Min((long)Data.Length * 2, Array.MaxLength));
            Array.Resize(ref Data, (int)cap);
        }
        public void Add(byte b)
        {
            if (Len == Data.Length) Ensure(1);
            Data[Len++] = b;
        }
    }

    static ulong Crc64(ReadOnlySpan<byte> data)
    {
        ulong crc = ulong.MaxValue;
        foreach (byte b in data) crc = Crc64Table[unchecked((byte)(crc ^ b))] ^ (crc >> 8);
        return ~crc;
    }

    static readonly ulong[] Crc64Table = MakeCrc64Table();

    static ulong[] MakeCrc64Table()
    {
        var t = new ulong[256];
        for (uint i = 0; i < 256; i++)
        {
            ulong c = i;
            for (int k = 0; k < 8; k++) c = (c & 1) != 0 ? (c >> 1) ^ 0xC96C5795D7870F42UL : c >> 1;
            t[i] = c;
        }
        return t;
    }

    static byte[] Body(byte[] blob)
    {
        // stream flags: a zero byte, then the check type in the low 4 bits
        if (blob[6] != 0 || (blob[7] & 0xf0) != 0) throw new Fail("CorruptInput");
        byte check = blob[7];
        int checkLen = check switch
        {
            0x00 => 0,
            0x01 => 4,
            0x04 => 8,
            0x0a => 32,
            _ => throw new Fail("Unsupported"),
        };
        var input = new Rd(blob, 12, blob.Length);
        var output = new OutBuf();
        // per block: unpadded size (header + data + check), uncompressed size
        var records = new List<(ulong unpadded, ulong size)>();
        while (true)
        {
            byte first = input.Peek();
            if (first == 0) break; // the index
            int hsize = (first + 1) * 4;
            int hdr = input.Take((ulong)hsize);
            if (Crc32.Hash(blob.AsSpan(hdr, hsize - 4)) != BinaryPrimitives.ReadUInt32LittleEndian(blob.AsSpan(hdr + hsize - 4))) throw new Fail("WrongChecksum");
            var hr = new Rd(blob, hdr + 1, hdr + hsize - 4);
            byte flags = hr.Byte();
            if ((flags & 0x3c) != 0) throw new Fail("CorruptInput"); // reserved bits
            if ((flags & 0x03) != 0) throw new Fail("Unsupported"); // more than one filter
            ulong? packedSize = (flags & 0x40) != 0 ? hr.Leb() : null;
            ulong? unpackedSize = (flags & 0x80) != 0 ? hr.Leb() : null;
            if (hr.Leb() != 0x21) throw new Fail("Unsupported"); // LZMA2 only
            if (hr.Leb() != 1) throw new Fail("CorruptInput");
            hr.Byte(); // dictionary size (std's decoder grows as needed)
            while (hr.Left > 0) if (hr.Byte() != 0) throw new Fail("CorruptInput");

            int before = output.Len;
            ulong packedN = Lzma2(input, output);
            int dataLen = output.Len - before;
            if (packedSize is ulong ps && ps != packedN) throw new Fail("CorruptInput");
            if (unpackedSize is ulong us && us != (ulong)dataLen) throw new Fail("CorruptInput");
            ulong pad = (4 - ((ulong)hsize + packedN) % 4) % 4;
            int padAt = input.Take(pad);
            for (int i = 0; i < (int)pad; i++) if (blob[padAt + i] != 0) throw new Fail("CorruptInput");
            int want = input.Take((ulong)checkLen);
            var data = output.Data.AsSpan(before, dataLen);
            bool ok = check switch
            {
                0x00 => true,
                0x01 => Crc32.Hash(data) == BinaryPrimitives.ReadUInt32LittleEndian(blob.AsSpan(want)),
                0x04 => Crc64(data) == BinaryPrimitives.ReadUInt64LittleEndian(blob.AsSpan(want)),
                _ => System.Security.Cryptography.SHA256.HashData(data).AsSpan().SequenceEqual(blob.AsSpan(want, 32)),
            };
            if (!ok) throw new Fail("WrongChecksum");
            records.Add(((ulong)hsize + packedN + (ulong)checkLen, (ulong)dataLen));
        }
        // index
        int istart = input.Pos;
        input.Take(1);
        if (input.Leb() != (ulong)records.Count) throw new Fail("CorruptInput");
        foreach (var r in records)
        {
            if (input.Leb() != r.unpadded) throw new Fail("CorruptInput");
            if (input.Leb() != r.size) throw new Fail("CorruptInput");
        }
        int ipad = (4 - (input.Pos - istart) % 4) % 4;
        int ipadAt = input.Take((ulong)ipad);
        for (int i = 0; i < ipad; i++) if (blob[ipadAt + i] != 0) throw new Fail("CorruptInput");
        int isize = input.Pos - istart;
        uint icrc = Crc32.Hash(blob.AsSpan(istart, input.Pos - istart));
        if (icrc != input.U32LE()) throw new Fail("WrongChecksum");
        // footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
        int foot = input.Take(12);
        if (Crc32.Hash(blob.AsSpan(foot + 4, 6)) != BinaryPrimitives.ReadUInt32LittleEndian(blob.AsSpan(foot))) throw new Fail("WrongChecksum");
        if (((ulong)BinaryPrimitives.ReadUInt32LittleEndian(blob.AsSpan(foot + 4)) + 1) * 4 != (ulong)isize + 4) throw new Fail("CorruptInput");
        if (blob[foot + 8] != blob[6] || blob[foot + 9] != blob[7] || blob[foot + 10] != 'Y' || blob[foot + 11] != 'Z') throw new Fail("CorruptInput");
        return output.Data.AsSpan(0, output.Len).ToArray();
    }

    /// import.zig lzma2Decompress: the LZMA2 data of one block appended to
    /// `output`; returns the compressed bytes read.
    static ulong Lzma2(Rd input, OutBuf output)
    {
        var ld = new Lzma(0, 0, 0);
        int dictStart = output.Len; // AccumBuffer: output[dictStart..]
        ulong nRead = 0;
        while (true)
        {
            byte status = input.Byte();
            nRead++;
            if (status == 0) break;
            if (status == 1 || status == 2)
            {
                // uncompressed chunk (1: with a dictionary reset)
                int size = input.U16BE() + 1;
                if (status == 1) dictStart = output.Len;
                int at = input.Take((ulong)size);
                output.Ensure(size);
                System.Buffer.BlockCopy(input.Buf, at, output.Data, output.Len, size);
                output.Len += size;
                nRead += 2 + (ulong)size;
                continue;
            }
            if ((status & 0x80) == 0) throw new Fail("CorruptInput");
            int reset = (status >> 5) & 0x3; // 0 none, 1 state, 2 state+props, 3 all
            ulong unpacked = (((ulong)(status & 0x1f) << 16) | input.U16BE()) + 1;
            ulong packedSize = (ulong)input.U16BE() + 1;
            nRead += 4;
            if (reset == 3) dictStart = output.Len;
            if (reset >= 1)
            {
                int lc = ld.Lc, lp = ld.Lp, pb = ld.Pb;
                if (reset >= 2)
                {
                    int b = input.Byte();
                    nRead++;
                    if (b >= 225) throw new Fail("CorruptInput");
                    lc = b % 9;
                    b /= 9;
                    lp = b % 5;
                    b /= 5;
                    if (lc + lp > 4) throw new Fail("CorruptInput");
                    pb = b;
                }
                ld.ResetState(lc, lp, pb);
            }
            long want = (output.Len - dictStart) + (long)unpacked;
            ulong start = nRead;
            var rc = new RangeDecoder(input, ref nRead);
            while (output.Len - dictStart < want)
            {
                if (!ld.Process(input, output, dictStart, ref rc, ref nRead)) break;
            }
            if (output.Len - dictStart != want) throw new Fail("DecompressedSizeMismatch");
            if (nRead - start != packedSize) throw new Fail("CompressedSizeMismatch");
            if (rc.Code != 0) throw new Fail("CorruptInput"); // liblzma: rc_is_finished
        }
        return nRead;
    }

    /// std.compress.lzma.RangeDecoder (normalizes after each bit).
    struct RangeDecoder
    {
        public uint Range;
        public uint Code;

        public RangeDecoder(Rd input, ref ulong nRead)
        {
            byte reserved = input.Byte();
            nRead++;
            if (reserved != 0) throw new Fail("InvalidRangeCode");
            Code = input.U32BE();
            nRead += 4;
            Range = 0xFFFF_FFFF;
        }

        void Normalize(Rd input, ref ulong nRead)
        {
            if (Range < 0x0100_0000)
            {
                Range <<= 8;
                Code = unchecked((Code << 8) ^ input.Byte());
                nRead++;
            }
        }

        bool GetBit(Rd input, ref ulong nRead)
        {
            Range >>= 1;
            bool bit = Code >= Range;
            if (bit) Code -= Range;
            Normalize(input, ref nRead);
            return bit;
        }

        public uint Get(Rd input, int count, ref ulong nRead)
        {
            uint result = 0;
            for (int i = 0; i < count; i++) result = unchecked((result << 1) ^ (GetBit(input, ref nRead) ? 1u : 0u));
            return result;
        }

        public bool DecodeBit(Rd input, ref ushort prob, ref ulong nRead)
        {
            uint bound = unchecked((Range >> 11) * prob);
            if (Code < bound)
            {
                prob += (ushort)((0x800 - prob) >> 5);
                Range = bound;
                Normalize(input, ref nRead);
                return false;
            }
            prob -= (ushort)(prob >> 5);
            Code -= bound;
            Range -= bound;
            Normalize(input, ref nRead);
            return true;
        }

        public uint BitTree(Rd input, int numBits, ushort[] probs, int baseIdx, ref ulong nRead)
        {
            uint tmp = 1;
            for (int i = 0; i < numBits; i++)
            {
                bool bit = DecodeBit(input, ref probs[baseIdx + (int)tmp], ref nRead);
                tmp = (tmp << 1) ^ (bit ? 1u : 0u);
            }
            return tmp - (1u << numBits);
        }

        public uint ReverseBitTree(Rd input, int numBits, ushort[] probs, int offset, ref ulong nRead)
        {
            uint result = 0;
            int tmp = 1;
            for (int i = 0; i < numBits; i++)
            {
                uint bit = DecodeBit(input, ref probs[offset + tmp], ref nRead) ? 1u : 0u;
                tmp = (tmp << 1) ^ (int)bit;
                result ^= bit << i;
            }
            return result;
        }
    }

    /// std.compress.lzma.Decode, over an AccumBuffer (output[dictStart..]).
    sealed class Lzma
    {
        public int Lc, Lp, Pb;
        ushort[] literal = Array.Empty<ushort>();
        readonly ushort[] posSlot = new ushort[4 * 64];
        readonly ushort[] align = new ushort[16];
        readonly ushort[] posDecoders = new ushort[115];
        readonly ushort[] isMatch = new ushort[192];
        readonly ushort[] isRep = new ushort[12];
        readonly ushort[] isRepG0 = new ushort[12];
        readonly ushort[] isRepG1 = new ushort[12];
        readonly ushort[] isRepG2 = new ushort[12];
        readonly ushort[] isRep0Long = new ushort[192];
        // LenDecoder: [0] choice, [1] choice2, [2..130) low 16x8, [130..258) mid 16x8, [258..514) high
        readonly ushort[] lenDec = new ushort[514];
        readonly ushort[] repLenDec = new ushort[514];
        ulong state;
        readonly ulong[] rep = new ulong[4];

        public Lzma(int lc, int lp, int pb) => ResetState(lc, lp, pb);

        public void ResetState(int lc, int lp, int pb)
        {
            Lc = lc;
            Lp = lp;
            Pb = pb;
            int n = 0x300 << (lc + lp);
            if (literal.Length != n) literal = new ushort[n];
            Array.Fill(literal, (ushort)0x400);
            Array.Fill(posSlot, (ushort)0x400);
            Array.Fill(align, (ushort)0x400);
            Array.Fill(posDecoders, (ushort)0x400);
            Array.Fill(isMatch, (ushort)0x400);
            Array.Fill(isRep, (ushort)0x400);
            Array.Fill(isRepG0, (ushort)0x400);
            Array.Fill(isRepG1, (ushort)0x400);
            Array.Fill(isRepG2, (ushort)0x400);
            Array.Fill(isRep0Long, (ushort)0x400);
            Array.Fill(lenDec, (ushort)0x400);
            Array.Fill(repLenDec, (ushort)0x400);
            state = 0;
            Array.Clear(rep);
        }

        static ulong DecodeLen(ushort[] l, Rd input, ref RangeDecoder rc, int posState, ref ulong nRead)
        {
            if (!rc.DecodeBit(input, ref l[0], ref nRead)) return rc.BitTree(input, 3, l, 2 + posState * 8, ref nRead);
            if (!rc.DecodeBit(input, ref l[1], ref nRead)) return (ulong)rc.BitTree(input, 3, l, 130 + posState * 8, ref nRead) + 8;
            return (ulong)rc.BitTree(input, 8, l, 258, ref nRead) + 16;
        }

        /// One literal or match; false when the end marker is reached with
        /// the range coder finished (`.finished`).
        public bool Process(Rd input, OutBuf output, int dictStart, ref RangeDecoder rc, ref ulong nRead)
        {
            long bufLen = output.Len - dictStart;
            int posState = (int)(bufLen & ((1L << Pb) - 1));
            if (!rc.DecodeBit(input, ref isMatch[(int)(state << 4) + posState], ref nRead))
            {
                byte b = DecodeLiteral(input, output, dictStart, ref rc, ref nRead);
                output.Add(b);
                state = state < 4 ? 0 : state < 10 ? state - 3 : state - 6;
                return true;
            }
            ulong len;
            if (rc.DecodeBit(input, ref isRep[state], ref nRead))
            {
                if (!rc.DecodeBit(input, ref isRepG0[state], ref nRead))
                {
                    if (!rc.DecodeBit(input, ref isRep0Long[(int)(state << 4) + posState], ref nRead))
                    {
                        state = state < 7 ? 9UL : 11UL;
                        AppendLz(output, dictStart, 1, rep[0] + 1);
                        return true;
                    }
                }
                else
                {
                    int idx = !rc.DecodeBit(input, ref isRepG1[state], ref nRead) ? 1
                        : !rc.DecodeBit(input, ref isRepG2[state], ref nRead) ? 2 : 3;
                    ulong dist = rep[idx];
                    for (int i = idx; i > 0; i--) rep[i] = rep[i - 1];
                    rep[0] = dist;
                }
                len = DecodeLen(repLenDec, input, ref rc, posState, ref nRead);
                state = state < 7 ? 8UL : 11UL;
            }
            else
            {
                rep[3] = rep[2];
                rep[2] = rep[1];
                rep[1] = rep[0];
                len = DecodeLen(lenDec, input, ref rc, posState, ref nRead);
                state = state < 7 ? 7UL : 10UL;
                rep[0] = DecodeDistance(input, ref rc, len, ref nRead);
                if (rep[0] == 0xFFFF_FFFF)
                {
                    if (rc.Code == 0) return false;
                    throw new Fail("CorruptInput");
                }
            }
            len += 2;
            AppendLz(output, dictStart, len, rep[0] + 1);
            return true;
        }

        byte DecodeLiteral(Rd input, OutBuf output, int dictStart, ref RangeDecoder rc, ref ulong nRead)
        {
            long bufLen = output.Len - dictStart;
            int prev = bufLen == 0 ? 0 : output.Data[output.Len - 1];
            int litState = (int)(((bufLen & ((1L << Lp) - 1)) << Lc) + (prev >> (8 - Lc)));
            int probs = litState * 0x300;
            int result = 1;
            if (state >= 7)
            {
                ulong dist = rep[0] + 1;
                if (dist > (ulong)bufLen) throw new Fail("CorruptInput");
                int matchByte = output.Data[output.Len - (int)dist];
                while (result < 0x100)
                {
                    int matchBit = (matchByte >> 7) & 1;
                    matchByte <<= 1;
                    int bit = rc.DecodeBit(input, ref literal[probs + ((1 + matchBit) << 8) + result], ref nRead) ? 1 : 0;
                    result = (result << 1) ^ bit;
                    if (matchBit != bit) break;
                }
            }
            while (result < 0x100) result = (result << 1) ^ (rc.DecodeBit(input, ref literal[probs + result], ref nRead) ? 1 : 0);
            return unchecked((byte)(result - 0x100));
        }

        ulong DecodeDistance(Rd input, ref RangeDecoder rc, ulong length, ref ulong nRead)
        {
            int lenState = length > 3 ? 3 : (int)length;
            ulong slot = rc.BitTree(input, 6, posSlot, lenState * 64, ref nRead);
            if (slot < 4) return slot;
            int ndb = (int)((slot >> 1) - 1);
            ulong result = (2 ^ (slot & 1)) << ndb;
            if (slot < 14)
            {
                result += rc.ReverseBitTree(input, ndb, posDecoders, (int)(result - slot), ref nRead);
            }
            else
            {
                result += (ulong)rc.Get(input, ndb - 4, ref nRead) << 4;
                result += rc.ReverseBitTree(input, 4, align, 0, ref nRead);
            }
            return result;
        }

        /// AccumBuffer.appendLz: copy `len` bytes from `dist` back, one byte
        /// at a time (overlapping copies repeat the pattern).
        static void AppendLz(OutBuf output, int dictStart, ulong len, ulong dist)
        {
            long bufLen = output.Len - dictStart;
            if (dist > (ulong)bufLen) throw new Fail("CorruptInput");
            output.Ensure((long)len);
            int src = output.Len - (int)dist;
            var d = output.Data;
            int n = (int)len;
            int dst = output.Len;
            for (int i = 0; i < n; i++) d[dst + i] = d[src + i];
            output.Len += n;
        }
    }
}
