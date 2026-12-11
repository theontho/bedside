// Byte strings. Zig works on []const u8 everywhere: series names, paths,
// output lines. vitals-cs keeps that model with ordinary .NET strings in
// which every char is one byte (0..255), i.e. the UTF-8 bytes read as
// Latin-1. Lengths, padding and slicing then count bytes exactly as Zig
// does, invalid UTF-8 from a hostile daemon survives untouched, and output
// is written with Latin-1 (one byte per char). Non-ASCII literals in the
// source ("─", "…", braille) must go through B.U(), which turns a real
// Unicode literal into its byte-string form.
using System;
using System.Collections.Generic;
using System.Text;

namespace Vitals;

public static class B
{
    static readonly Dictionary<string, string> ucache = new();

    /// UTF-16 literal -> byte string (its UTF-8 bytes, one char each). Cached.
    public static string U(string s)
    {
        bool ascii = true;
        foreach (char ch in s) if (ch >= 0x80) { ascii = false; break; }
        if (ascii) return s;
        lock (ucache)
        {
            if (ucache.TryGetValue(s, out var v)) return v;
            v = FromBytes(Encoding.UTF8.GetBytes(s));
            ucache[s] = v;
            return v;
        }
    }

    /// A real (UTF-16) string from the OS (argv, env, file names) -> byte string.
    public static string FromUtf16(string s) => U(s);

    public static string FromBytes(ReadOnlySpan<byte> b) => b.Length == 0 ? "" : Encoding.Latin1.GetString(b);
    public static string FromBytes(byte[] b, int off, int len) => len == 0 ? "" : Encoding.Latin1.GetString(b, off, len);

    public static byte[] ToBytes(string s) => Encoding.Latin1.GetBytes(s);

    public static int ToBytes(string s, Span<byte> dst) => Encoding.Latin1.GetBytes(s, dst);

    /// Byte string -> real string, for BCL APIs that take paths or names.
    public static string Real(string s)
    {
        bool ascii = true;
        foreach (char ch in s) if (ch >= 0x80) { ascii = false; break; }
        if (ascii) return s;
        return Encoding.UTF8.GetString(ToBytes(s));
    }

    // ------------------------------------------------------------ padding
    // Zig's {s:<w} / {s:>w} / {s:^w} pad by bytes with spaces (or `fill`).

    public static string PadR(string s, int w, char fill = ' ') => s.Length >= w ? s : s + new string(fill, w - s.Length);
    public static string PadL(string s, int w, char fill = ' ') => s.Length >= w ? s : new string(fill, w - s.Length) + s;
    /// Zig center: left gets pad/2, right the rest.
    public static string PadC(string s, int w, char fill = ' ')
    {
        if (s.Length >= w) return s;
        int pad = w - s.Length;
        int l = pad / 2;
        return new string(fill, l) + s + new string(fill, pad - l);
    }

    /// `n` copies of `s`.
    public static string Repeat(string s, int n)
    {
        if (n <= 0) return "";
        if (s.Length == 1) return new string(s[0], n);
        var sb = new StringBuilder(s.Length * n);
        for (int i = 0; i < n; i++) sb.Append(s);
        return sb.ToString();
    }

    // ------------------------------------------------------------ std.mem helpers

    /// std.mem.trim with a set of bytes.
    public static string Trim(string s, string set)
    {
        int a = 0, e = s.Length;
        while (a < e && set.IndexOf(s[a]) >= 0) a++;
        while (e > a && set.IndexOf(s[e - 1]) >= 0) e--;
        return s.Substring(a, e - a);
    }
    public static string TrimLeft(string s, string set)
    {
        int a = 0;
        while (a < s.Length && set.IndexOf(s[a]) >= 0) a++;
        return s.Substring(a);
    }
    public static string TrimRight(string s, string set)
    {
        int e = s.Length;
        while (e > 0 && set.IndexOf(s[e - 1]) >= 0) e--;
        return s.Substring(0, e);
    }

    public static bool StartsWith(string s, string p) => s.StartsWith(p, StringComparison.Ordinal);
    public static bool EndsWith(string s, string p) => s.EndsWith(p, StringComparison.Ordinal);
    public static int IndexOf(string s, string p) => s.IndexOf(p, StringComparison.Ordinal);
    public static int IndexOf(string s, string p, int from) => s.IndexOf(p, from, StringComparison.Ordinal);
    public static int LastIndexOf(string s, string p) => s.LastIndexOf(p, StringComparison.Ordinal);

    /// std.mem.tokenizeAny: non-empty pieces between any of `delims`.
    public static List<string> Tokenize(string s, string delims)
    {
        var r = new List<string>();
        int i = 0;
        while (i < s.Length)
        {
            while (i < s.Length && delims.IndexOf(s[i]) >= 0) i++;
            int st = i;
            while (i < s.Length && delims.IndexOf(s[i]) < 0) i++;
            if (i > st) r.Add(s.Substring(st, i - st));
        }
        return r;
    }

    /// std.mem.splitScalar: every piece, empty ones included.
    public static string[] Split(string s, char d) => s.Split(d);

    /// Ordinal byte-wise comparison (std.mem.order / lessThan on bytes).
    public static int Cmp(string a, string b) => string.CompareOrdinal(a, b);
    public static bool Less(string a, string b) => string.CompareOrdinal(a, b) < 0;

    /// Number of UTF-8 code points in a byte string (continuation bytes skipped).
    public static int CodepointCount(string s)
    {
        int n = 0;
        foreach (char ch in s) if ((ch & 0xC0) != 0x80) n++;
        return n;
    }

    /// std.fmt.parseInt(T, s, 10) for i64: optional sign, digits (and '_'
    /// separators, as Zig allows), no spaces. Null on error or overflow.
    public static long? ParseI64(string s, int radix = 10)
    {
        if (s.Length == 0) return null;
        int i = 0;
        bool neg = false;
        if (s[0] == '-' || s[0] == '+') { neg = s[0] == '-'; i = 1; }
        if (i >= s.Length) return null;
        if (radix == 0)
        {
            radix = 10;
            if (s.Length - i > 2 && s[i] == '0')
            {
                char p = (char)(s[i + 1] | 0x20);
                if (p == 'x') { radix = 16; i += 2; }
                else if (p == 'o') { radix = 8; i += 2; }
                else if (p == 'b') { radix = 2; i += 2; }
            }
        }
        UInt128 v = 0;
        bool any = false;
        char prev = '\0';
        for (; i < s.Length; i++)
        {
            char c = s[i];
            if (c == '_')
            {
                if (!any) return null;
                prev = c;
                continue;
            }
            int d;
            if (c >= '0' && c <= '9') d = c - '0';
            else if (c >= 'a' && c <= 'z') d = c - 'a' + 10;
            else if (c >= 'A' && c <= 'Z') d = c - 'A' + 10;
            else return null;
            if (d >= radix) return null;
            v = v * (uint)radix + (uint)d;
            if (v > (UInt128)long.MaxValue + 1) return null;
            any = true;
            prev = c;
        }
        if (!any || prev == '_') return null;
        if (neg)
        {
            if (v == (UInt128)long.MaxValue + 1) return long.MinValue;
            return -(long)v;
        }
        if (v > long.MaxValue) return null;
        return (long)v;
    }

    /// parseInt for an unsigned type with maximum `max` (u8: 255, u32: ...).
    /// Zig rejects a '-' sign for unsigned types except "-0".
    public static ulong? ParseU(string s, ulong max, int radix = 10)
    {
        if (s.Length == 0) return null;
        int i = 0;
        if (s[0] == '+') i = 1;
        else if (s[0] == '-')
        {
            var z = ParseI64(s, radix);
            return z == 0 ? 0UL : null;
        }
        if (i >= s.Length) return null;
        UInt128 v = 0;
        bool any = false;
        char prev = '\0';
        for (; i < s.Length; i++)
        {
            char c = s[i];
            if (c == '_')
            {
                if (!any) return null;
                prev = c;
                continue;
            }
            int d;
            if (c >= '0' && c <= '9') d = c - '0';
            else if (c >= 'a' && c <= 'z') d = c - 'a' + 10;
            else if (c >= 'A' && c <= 'Z') d = c - 'A' + 10;
            else return null;
            if (d >= radix) return null;
            v = v * (uint)radix + (uint)d;
            if (v > max) return null;
            any = true;
            prev = c;
        }
        if (!any || prev == '_') return null;
        return (ulong)v;
    }

    public static uint? ParseU32(string s) => ParseU(s, uint.MaxValue) is ulong v ? (uint)v : null;
    public static ulong? ParseU64(string s) => ParseU(s, ulong.MaxValue);
    public static byte? ParseU8(string s) => ParseU(s, byte.MaxValue) is ulong v ? (byte)v : null;
    public static ushort? ParseU16(string s) => ParseU(s, ushort.MaxValue) is ulong v ? (ushort)v : null;
    public static int? ParseI32(string s) => ParseI64(s) is long v && v >= int.MinValue && v <= int.MaxValue ? (int)v : null;

    /// std.fmt.parseFloat(f64, s): Zig accepts decimal and hex floats, inf,
    /// nan, an optional sign and '_' between digits; no surrounding spaces.
    public static double? ParseF64(string s)
    {
        if (s.Length == 0) return null;
        string t = s;
        int i = 0;
        bool neg = false;
        if (t[0] == '+' || t[0] == '-') { neg = t[0] == '-'; i = 1; }
        string body = t.Substring(i);
        string lb = body.ToLowerInvariant();
        if (lb == "inf" || lb == "infinity") return neg ? double.NegativeInfinity : double.PositiveInfinity;
        if (lb == "nan") return double.NaN;
        if (body.Length == 0) return null;
        if (lb.StartsWith("0x", StringComparison.Ordinal)) return ParseHexFloat(lb.Substring(2), neg);
        // validate the decimal grammar: digits [. digits] [e [sign] digits], '_' between digits
        var sb = new StringBuilder(body.Length);
        int j = 0;
        bool digits = false;
        char prev = '\0';
        for (; j < body.Length && (char.IsAsciiDigit(body[j]) || body[j] == '_'); j++)
        {
            if (body[j] == '_') { if (!char.IsAsciiDigit(prev)) return null; }
            else { sb.Append(body[j]); digits = true; }
            prev = body[j];
        }
        if (prev == '_') return null;
        if (j < body.Length && body[j] == '.')
        {
            sb.Append('.');
            j++;
            prev = '.';
            for (; j < body.Length && (char.IsAsciiDigit(body[j]) || body[j] == '_'); j++)
            {
                if (body[j] == '_') { if (!char.IsAsciiDigit(prev)) return null; }
                else { sb.Append(body[j]); digits = true; }
                prev = body[j];
            }
            if (prev == '_') return null;
        }
        if (!digits) return null;
        if (j < body.Length && (body[j] == 'e' || body[j] == 'E'))
        {
            sb.Append('e');
            j++;
            if (j < body.Length && (body[j] == '+' || body[j] == '-')) { sb.Append(body[j]); j++; }
            bool ed = false;
            prev = '\0';
            for (; j < body.Length && (char.IsAsciiDigit(body[j]) || body[j] == '_'); j++)
            {
                if (body[j] == '_') { if (!char.IsAsciiDigit(prev)) return null; }
                else { sb.Append(body[j]); ed = true; }
                prev = body[j];
            }
            if (!ed || prev == '_') return null;
        }
        if (j != body.Length) return null;
        if (!double.TryParse(sb.ToString(), System.Globalization.NumberStyles.Float, System.Globalization.CultureInfo.InvariantCulture, out double v)) return null;
        return neg ? -v : v;
    }

    static double? ParseHexFloat(string h, bool neg)
    {
        // mantissa hex digits [. hex digits] [p [sign] dec digits]
        UInt128 m = 0;
        int exp = 0;
        int i = 0;
        bool any = false;
        bool overflowBits = false;
        for (; i < h.Length && (Uri.IsHexDigit(h[i]) || h[i] == '_'); i++)
        {
            if (h[i] == '_') continue;
            any = true;
            if (m >> 120 != 0) { exp += 4; overflowBits = true; continue; }
            m = m * 16 + (uint)Convert.ToInt32(h[i].ToString(), 16);
        }
        if (i < h.Length && h[i] == '.')
        {
            i++;
            for (; i < h.Length && (Uri.IsHexDigit(h[i]) || h[i] == '_'); i++)
            {
                if (h[i] == '_') continue;
                any = true;
                if (m >> 120 != 0) continue;
                m = m * 16 + (uint)Convert.ToInt32(h[i].ToString(), 16);
                exp -= 4;
            }
        }
        _ = overflowBits;
        if (!any) return null;
        if (i < h.Length && h[i] == 'p')
        {
            i++;
            bool en = false;
            if (i < h.Length && (h[i] == '+' || h[i] == '-')) { en = h[i] == '-'; i++; }
            long e = 0;
            bool ed = false;
            for (; i < h.Length && char.IsAsciiDigit(h[i]); i++) { e = Math.Min(e * 10 + (h[i] - '0'), 100000); ed = true; }
            if (!ed) return null;
            exp += (int)(en ? -e : e);
        }
        if (i != h.Length) return null;
        double v = (double)m * Math.Pow(2, exp);
        return neg ? -v : v;
    }

    public static bool IsDigit(char c) => c >= '0' && c <= '9';
    public static bool IsAlpha(char c) => (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z');
    public static bool IsAlnum(char c) => IsDigit(c) || IsAlpha(c);
    public static bool IsSpace(char c) => c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\x0b' || c == '\x0c';
    public static bool IsPrint(char c) => c >= ' ' && c <= '~';

    /// Zig `{x}` on an integer: lowercase hex.
    public static string Hex(ulong v) => v.ToString("x");
}

/// A Zig error value. The message is the error's name (what Zig's
/// @errorName prints, e.g. "Corrupt", "NotFound").
public sealed class ZErr : Exception
{
    public string Name { get; }
    public ZErr(string name) : base(name) { Name = name; }
}
