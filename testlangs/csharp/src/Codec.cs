// codec.zig: column codec, integer series -> compact bytes (docs/FORMAT.md,
// "Column encoding"): presence runs, a mode byte, Simple-8b payload.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;

namespace Vitals;

public static class Codec
{
    /// Missing value marker inside i64 columns.
    public const long MISSING = long.MinValue;

    public enum Mode : byte { Empty = 0, Constant = 1, Frame = 2, Delta = 3, Dod = 4 }

    public static ulong Zigzag(long v) => unchecked((ulong)((v << 1) ^ (v >> 63)));
    public static long Unzigzag(ulong u) => unchecked((long)(u >> 1) ^ -(long)(u & 1));

    /// Growable byte buffer.
    public sealed class Buf
    {
        public byte[] Data;
        public int Len;

        public Buf(int cap = 256) { Data = new byte[Math.Max(cap, 16)]; }

        public Span<byte> Items() => Data.AsSpan(0, Len);
        public ReadOnlySpan<byte> RO() => Data.AsSpan(0, Len);
        public byte[] ToArray() => Data.AsSpan(0, Len).ToArray();
        public void Clear() => Len = 0;

        public void Ensure(int extra)
        {
            if (Len + extra <= Data.Length) return;
            long want = Math.Max((long)Data.Length * 2, (long)Len + extra);
            if (want > Array.MaxLength) want = Math.Max((long)Len + extra, Array.MaxLength);
            if (want > Array.MaxLength) throw new ZErr("OutOfMemory");
            Array.Resize(ref Data, (int)want);
        }
        public void Byte(byte v)
        {
            if (Len == Data.Length) Ensure(1);
            Data[Len++] = v;
        }
        public void Bytes(ReadOnlySpan<byte> v)
        {
            Ensure(v.Length);
            v.CopyTo(Data.AsSpan(Len));
            Len += v.Length;
        }
        /// Append a byte string (one byte per char).
        public void Text(string s)
        {
            Ensure(s.Length);
            for (int i = 0; i < s.Length; i++) Data[Len + i] = (byte)s[i];
            Len += s.Length;
        }
        public void Varint(ulong v)
        {
            while (v >= 0x80)
            {
                Byte(unchecked((byte)(v | 0x80)));
                v >>= 7;
            }
            Byte((byte)v);
        }
        public void Svarint(long v) => Varint(Zigzag(v));
        public void U16(ushort v) { Ensure(2); BinaryPrimitives.WriteUInt16LittleEndian(Data.AsSpan(Len), v); Len += 2; }
        public void U32(uint v) { Ensure(4); BinaryPrimitives.WriteUInt32LittleEndian(Data.AsSpan(Len), v); Len += 4; }
        public void U64(ulong v) { Ensure(8); BinaryPrimitives.WriteUInt64LittleEndian(Data.AsSpan(Len), v); Len += 8; }
        public void I32(int v) { Ensure(4); BinaryPrimitives.WriteInt32LittleEndian(Data.AsSpan(Len), v); Len += 4; }
        public void I64(long v) { Ensure(8); BinaryPrimitives.WriteInt64LittleEndian(Data.AsSpan(Len), v); Len += 8; }
        /// Length-prefixed (varint) string.
        public void Str(string s)
        {
            Varint((ulong)s.Length);
            Text(s);
        }
        public void StrBytes(ReadOnlySpan<byte> s)
        {
            Varint((ulong)s.Length);
            Bytes(s);
        }
        /// Remove the first n bytes.
        public void Consume(int n)
        {
            if (n >= Len) { Len = 0; return; }
            Buffer.BlockCopy(Data, n, Data, 0, Len - n);
            Len -= n;
        }
        public override string ToString() => B.FromBytes(Data, 0, Len);
    }

    /// Bounds-checked reader over bytes. Errors are ZErr("Corrupt").
    public struct Reader
    {
        public readonly byte[] Data;
        public readonly int Off; // first byte
        public readonly int End; // one past the last byte
        public int Pos; // relative to Off

        public Reader(byte[] data) { Data = data; Off = 0; End = data.Length; Pos = 0; }
        public Reader(byte[] data, int off, int len) { Data = data; Off = off; End = off + len; Pos = 0; }

        public int Length => End - Off;
        public int Rest => End - Off - Pos;

        static ZErr Corrupt() => new ZErr("Corrupt");

        public byte Byte()
        {
            if (Off + Pos >= End) throw Corrupt();
            return Data[Off + Pos++];
        }
        /// Take n bytes; returns their absolute offset in Data.
        public int Take(int n)
        {
            if (n < 0 || n > Rest) throw Corrupt();
            int at = Off + Pos;
            Pos += n;
            return at;
        }
        public ReadOnlySpan<byte> TakeSpan(int n)
        {
            int at = Take(n);
            return Data.AsSpan(at, n);
        }
        public string TakeStr(int n)
        {
            int at = Take(n);
            return B.FromBytes(Data, at, n);
        }
        public ulong Varint()
        {
            ulong v = 0;
            int shift = 0;
            while (true)
            {
                byte b = Byte();
                if (shift == 63 && b > 1) throw Corrupt();
                v |= (ulong)(b & 0x7f) << shift;
                if ((b & 0x80) == 0) return v;
                shift += 7;
                if (shift > 63) throw Corrupt();
            }
        }
        public long Svarint() => Unzigzag(Varint());
        public byte U8() => Byte();
        public ushort U16() { int at = Take(2); return BinaryPrimitives.ReadUInt16LittleEndian(Data.AsSpan(at)); }
        public uint U32() { int at = Take(4); return BinaryPrimitives.ReadUInt32LittleEndian(Data.AsSpan(at)); }
        public ulong U64() { int at = Take(8); return BinaryPrimitives.ReadUInt64LittleEndian(Data.AsSpan(at)); }
        public int I32() { int at = Take(4); return BinaryPrimitives.ReadInt32LittleEndian(Data.AsSpan(at)); }
        public long I64() { int at = Take(8); return BinaryPrimitives.ReadInt64LittleEndian(Data.AsSpan(at)); }
        /// Varint-length-prefixed string.
        public string Str()
        {
            ulong n = Varint();
            if (n > (ulong)Rest) throw Corrupt();
            return TakeStr((int)n);
        }
    }

    // ------------------------------------------------------------ Simple-8b

    static readonly byte[] SelCount = { 240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1 };
    static readonly byte[] SelBits = { 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60 };

    public const ulong MaxSimple8b = (1UL << 60) - 1;

    static int BitsNeeded(ulong v) => v == 0 ? 0 : 64 - System.Numerics.BitOperations.LeadingZeroCount(v);

    /// Append Simple-8b words for vals (each <= MaxSimple8b). Returns words written.
    public static int Simple8bEncode(Buf output, ReadOnlySpan<ulong> vals)
    {
        int i = 0;
        int words = 0;
        while (i < vals.Length)
        {
            int remaining = vals.Length - i;
            int sel = 0;
            for (; sel < 16; sel++)
            {
                int n0 = Math.Min(SelCount[sel], remaining);
                if (sel < 2 && remaining < SelCount[sel]) continue;
                int bits0 = SelBits[sel];
                bool ok = true;
                for (int k = i; k < i + n0; k++)
                {
                    if (BitsNeeded(vals[k]) > bits0) { ok = false; break; }
                }
                if (ok) break;
            }
            if (sel >= 16) throw new InvalidOperationException("simple8b: value too large");
            int n = Math.Min(SelCount[sel], remaining);
            ulong word = (ulong)sel << 60;
            if (sel >= 2)
            {
                int bits = SelBits[sel];
                for (int k = 0; k < n; k++) word |= vals[i + k] << (bits * k);
            }
            output.U64(word);
            words++;
            i += n;
        }
        return words;
    }

    /// Decode exactly out.Length values from nwords words read from r.
    public static void Simple8bDecode(ref Reader r, int nwords, Span<ulong> output)
    {
        int i = 0;
        for (int w = 0; w < nwords; w++)
        {
            ulong word = r.U64();
            int sel = (int)(word >> 60);
            int n = SelCount[sel];
            int bits = SelBits[sel];
            int take = Math.Min(n, output.Length - i);
            if (take == 0) throw new ZErr("Corrupt");
            if (sel < 2)
            {
                if (n > output.Length - i) throw new ZErr("Corrupt");
                output.Slice(i, n).Clear();
            }
            else
            {
                ulong mask = (1UL << bits) - 1;
                for (int k = 0; k < take; k++) output[i + k] = (word >> (bits * k)) & mask;
            }
            i += take;
        }
        if (i != output.Length) throw new ZErr("Corrupt");
    }

    // ------------------------------------------------------------ columns

    /// Scratch space reused across columns.
    public sealed class Scratch
    {
        public List<long> Vals = new();
        public ulong[] U = new ulong[64];
        public int ULen;
        public Buf[] Tmp = { new Buf(), new Buf(), new Buf(), new Buf() };

        public void UAppend(ulong v)
        {
            if (ULen == U.Length) Array.Resize(ref U, U.Length * 2);
            U[ULen++] = v;
        }
    }

    sealed class OverflowErr : Exception { }

    static void EncodeMode(Scratch s, Buf output, Mode mode, List<long> vals)
    {
        s.ULen = 0;
        unchecked
        {
            switch (mode)
            {
                case Mode.Empty: break;
                case Mode.Constant: output.Svarint(vals[0]); break;
                case Mode.Frame:
                    {
                        long lo = vals[0];
                        foreach (long v in vals) lo = Math.Min(lo, v);
                        output.Svarint(lo);
                        foreach (long v in vals) s.UAppend((ulong)(v - lo));
                        break;
                    }
                case Mode.Delta:
                    {
                        output.Svarint(vals[0]);
                        long prev = vals[0];
                        for (int i = 1; i < vals.Count; i++)
                        {
                            s.UAppend(Zigzag(vals[i] - prev));
                            prev = vals[i];
                        }
                        break;
                    }
                case Mode.Dod:
                    {
                        output.Svarint(vals[0]);
                        if (vals.Count >= 2)
                        {
                            long pd = vals[1] - vals[0];
                            output.Svarint(pd);
                            long prev = vals[1];
                            for (int i = 2; i < vals.Count; i++)
                            {
                                long d = vals[i] - prev;
                                s.UAppend(Zigzag(d - pd));
                                pd = d;
                                prev = vals[i];
                            }
                        }
                        break;
                    }
            }
        }
        if (mode == Mode.Empty || mode == Mode.Constant) return;
        for (int i = 0; i < s.ULen; i++) if (s.U[i] > MaxSimple8b) throw new OverflowErr();
        var words = s.Tmp[3];
        words.Clear();
        int n = Simple8bEncode(words, s.U.AsSpan(0, s.ULen));
        output.Varint((ulong)n);
        output.Bytes(words.RO());
    }

    /// Encode one column of slots.Length slots (MISSING = absent) onto output.
    public static void EncodeColumn(Scratch s, Buf output, ReadOnlySpan<long> slots)
    {
        s.Vals.Clear();
        {
            int nruns = 0;
            bool present = true;
            ulong run = 0;
            var tmp = s.Tmp[0];
            tmp.Clear();
            for (int i = 0; i < slots.Length; i++)
            {
                bool p = slots[i] != MISSING;
                if (p != present)
                {
                    tmp.Varint(run);
                    nruns++;
                    run = 0;
                    present = p;
                }
                run++;
                if (p) s.Vals.Add(slots[i]);
            }
            tmp.Varint(run);
            nruns++;
            output.Varint((ulong)nruns);
            output.Bytes(tmp.RO());
        }
        var vals = s.Vals;
        if (vals.Count == 0)
        {
            output.Byte((byte)Mode.Empty);
            return;
        }
        bool allSame = true;
        foreach (long v in vals) if (v != vals[0]) { allSame = false; break; }
        if (allSame)
        {
            output.Byte((byte)Mode.Constant);
            output.Svarint(vals[0]);
            return;
        }
        Mode? best = null;
        int bestLen = int.MaxValue;
        foreach (var m in new[] { Mode.Frame, Mode.Delta, Mode.Dod })
        {
            var cand = s.Tmp[1];
            cand.Clear();
            try { EncodeMode(s, cand, m, vals); }
            catch (OverflowErr) { continue; }
            if (cand.Len < bestLen)
            {
                bestLen = cand.Len;
                best = m;
                (s.Tmp[1], s.Tmp[2]) = (s.Tmp[2], s.Tmp[1]);
            }
        }
        if (best == null) throw new ZErr("Overflow");
        output.Byte((byte)best.Value);
        output.Bytes(s.Tmp[2].RO());
    }

    static void ReadWords(ref Reader r, Span<ulong> output)
    {
        ulong nw = r.Varint();
        if (nw > (ulong)(r.Rest / 8)) throw new ZErr("Corrupt");
        Simple8bDecode(ref r, (int)nw, output);
    }

    /// Decode a column into output (whose length is the slot count).
    public static void DecodeColumn(ref Reader r, Span<long> output, ref ulong[] uScratch)
    {
        ulong nruns = r.Varint();
        if (nruns == 0 || nruns > (ulong)output.Length + 1) throw new ZErr("Corrupt");
        int pos = 0;
        bool present = true;
        int npresent = 0;
        for (ulong k = 0; k < nruns; k++)
        {
            ulong run = r.Varint();
            if (run > (ulong)(output.Length - pos)) throw new ZErr("Corrupt");
            int n = (int)run;
            output.Slice(pos, n).Fill(present ? 0 : MISSING);
            if (present) npresent += n;
            pos += n;
            present = !present;
        }
        if (pos != output.Length) throw new ZErr("Corrupt");
        byte mb = r.Byte();
        if (mb > 4) throw new ZErr("Corrupt");
        var mode = (Mode)mb;
        if (mode == Mode.Empty)
        {
            if (npresent != 0) throw new ZErr("Corrupt");
            return;
        }
        if (npresent == 0) throw new ZErr("Corrupt");
        if (uScratch.Length < npresent) uScratch = new ulong[Math.Max(npresent, uScratch.Length * 2)];
        var vals = uScratch.AsSpan(0, npresent);
        unchecked
        {
            switch (mode)
            {
                case Mode.Constant:
                    {
                        long c = r.Svarint();
                        vals.Fill((ulong)c);
                        break;
                    }
                case Mode.Frame:
                    {
                        long lo = r.Svarint();
                        ReadWords(ref r, vals);
                        for (int i = 0; i < vals.Length; i++) vals[i] = (ulong)(lo + (long)vals[i]);
                        break;
                    }
                case Mode.Delta:
                    {
                        long prev = r.Svarint();
                        var tail = vals.Slice(1);
                        ReadWords(ref r, tail);
                        vals[0] = (ulong)prev;
                        for (int i = 0; i < tail.Length; i++)
                        {
                            prev += Unzigzag(tail[i]);
                            tail[i] = (ulong)prev;
                        }
                        break;
                    }
                case Mode.Dod:
                    {
                        long prev = r.Svarint();
                        vals[0] = (ulong)prev;
                        if (vals.Length >= 2)
                        {
                            long d = r.Svarint();
                            prev += d;
                            vals[1] = (ulong)prev;
                            var tail = vals.Slice(2);
                            ReadWords(ref r, tail);
                            for (int i = 0; i < tail.Length; i++)
                            {
                                d += Unzigzag(tail[i]);
                                prev += d;
                                tail[i] = (ulong)prev;
                            }
                        }
                        else ReadWords(ref r, vals.Slice(0, 0));
                        break;
                    }
            }
            int j = 0;
            for (int i = 0; i < output.Length; i++)
            {
                if (output[i] != MISSING)
                {
                    output[i] = (long)vals[j];
                    j++;
                }
            }
        }
    }
}
