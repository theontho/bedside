package vitals;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * A strict JSON parser with std.json.Value semantics (parseFromSliceLeaky
 * into std.json.Value with default options): RFC 8259 grammar, UTF-8
 * validated strings, duplicate keys rejected, numbers that look like
 * integers become Long (or NumStr past i64), others Double (or NumStr when
 * not finite). Strings are byte strings (see Sys). Throws VErr("SyntaxError")
 * (or "DuplicateField") on bad input.
 */
public final class Json {
    private Json() {}

    /** JSON null. */
    public static final Object NULL = new Object() {
        @Override
        public String toString() { return "null"; }
    };

    /** A number kept as text (std.json number_string). */
    public record NumStr(String text) {}

    public static Object parse(String text) {
        Json.P p = new Json.P(text);
        p.ws();
        Object v = p.value(0);
        p.ws();
        if (p.i != p.s.length()) throw new VErr("SyntaxError");
        return v;
    }

    /** Parse, or null on any error (the "catch return" pattern). */
    public static Object parseOrNull(String text) {
        try {
            return parse(text);
        } catch (VErr | StackOverflowError e) {
            return null;
        }
    }

    @SuppressWarnings("unchecked")
    public static Map<String, Object> obj(Object v) {
        return v instanceof Map ? (Map<String, Object>) v : null;
    }

    @SuppressWarnings("unchecked")
    public static List<Object> arr(Object v) {
        return v instanceof List ? (List<Object>) v : null;
    }

    /** jstr: the string value or "". */
    public static String str(Object v) {
        return v instanceof String s ? s : "";
    }

    /** jnum: integer, float or number_string as f64, else 0. */
    public static double num(Object v) {
        if (v instanceof Long l) return (double) l;
        if (v instanceof Double d) return d;
        if (v instanceof NumStr ns) {
            Double d = Sys.parseFloat(ns.text());
            return d == null ? 0 : d;
        }
        return 0;
    }

    static final class P {
        final String s;
        int i = 0;

        P(String s) { this.s = s; }

        VErr err() { return new VErr("SyntaxError"); }

        void ws() {
            while (i < s.length()) {
                char c = s.charAt(i);
                if (c == ' ' || c == '\t' || c == '\n' || c == '\r') i++;
                else break;
            }
        }

        char peek() {
            if (i >= s.length()) throw new VErr("UnexpectedEndOfInput");
            return s.charAt(i);
        }

        Object value(int depth) {
            char c = peek();
            switch (c) {
                case '{' -> {
                    i++;
                    Map<String, Object> m = new LinkedHashMap<>();
                    ws();
                    if (peek() == '}') {
                        i++;
                        return m;
                    }
                    while (true) {
                        ws();
                        if (peek() != '"') throw err();
                        String k = string();
                        ws();
                        if (peek() != ':') throw err();
                        i++;
                        ws();
                        Object v = value(depth + 1);
                        if (m.containsKey(k)) throw new VErr("DuplicateField");
                        m.put(k, v);
                        ws();
                        char d = peek();
                        i++;
                        if (d == '}') return m;
                        if (d != ',') throw err();
                    }
                }
                case '[' -> {
                    i++;
                    List<Object> a = new ArrayList<>();
                    ws();
                    if (peek() == ']') {
                        i++;
                        return a;
                    }
                    while (true) {
                        ws();
                        a.add(value(depth + 1));
                        ws();
                        char d = peek();
                        i++;
                        if (d == ']') return a;
                        if (d != ',') throw err();
                    }
                }
                case '"' -> {
                    return string();
                }
                case 't' -> {
                    lit("true");
                    return Boolean.TRUE;
                }
                case 'f' -> {
                    lit("false");
                    return Boolean.FALSE;
                }
                case 'n' -> {
                    lit("null");
                    return NULL;
                }
                default -> {
                    if (c == '-' || (c >= '0' && c <= '9')) return number();
                    throw err();
                }
            }
        }

        void lit(String w) {
            for (int k = 0; k < w.length(); k++) {
                if (peek() != w.charAt(k)) throw err();
                i++;
            }
        }

        Object number() {
            int st = i;
            if (peek() == '-') i++;
            char c = peek();
            if (c == '0') {
                i++;
            } else if (c >= '1' && c <= '9') {
                while (i < s.length() && Character.isDigit(s.charAt(i)) && s.charAt(i) < 128) i++;
            } else throw err();
            if (i < s.length() && s.charAt(i) == '.') {
                i++;
                if (!(i < s.length() && s.charAt(i) >= '0' && s.charAt(i) <= '9')) {
                    if (i >= s.length()) throw new VErr("UnexpectedEndOfInput");
                    throw err();
                }
                while (i < s.length() && s.charAt(i) >= '0' && s.charAt(i) <= '9') i++;
            }
            if (i < s.length() && (s.charAt(i) == 'e' || s.charAt(i) == 'E')) {
                i++;
                if (i < s.length() && (s.charAt(i) == '+' || s.charAt(i) == '-')) i++;
                if (!(i < s.length() && s.charAt(i) >= '0' && s.charAt(i) <= '9')) {
                    if (i >= s.length()) throw new VErr("UnexpectedEndOfInput");
                    throw err();
                }
                while (i < s.length() && s.charAt(i) >= '0' && s.charAt(i) <= '9') i++;
            }
            String t = s.substring(st, i);
            boolean intLike = !t.equals("-0") && t.indexOf('.') < 0 && t.indexOf('e') < 0 && t.indexOf('E') < 0;
            if (!intLike) {
                double f = Double.parseDouble(t);
                if (Double.isFinite(f)) return f;
                return new NumStr(t);
            }
            Long v = Sys.parseI64(t);
            if (v != null) return v;
            return new NumStr(t);
        }

        int hex4() {
            int v = 0;
            for (int k = 0; k < 4; k++) {
                char c = peek();
                i++;
                int d = Character.digit(c, 16);
                if (d < 0 || c > 127) throw err();
                v = v * 16 + d;
            }
            return v;
        }

        /** A string (at the opening quote); returns the byte string of its UTF-8. */
        String string() {
            i++; // "
            StringBuilder b = null;
            int run = i;
            while (true) {
                char c = peek();
                if (c == '"') {
                    String out = b == null ? s.substring(run, i) : b.append(s, run, i).toString();
                    i++;
                    return out;
                }
                if (c == '\\') {
                    if (b == null) b = new StringBuilder();
                    b.append(s, run, i);
                    i++;
                    char e = peek();
                    i++;
                    switch (e) {
                        case '"' -> b.append('"');
                        case '\\' -> b.append('\\');
                        case '/' -> b.append('/');
                        case 'b' -> b.append('\b');
                        case 'f' -> b.append('\f');
                        case 'n' -> b.append('\n');
                        case 'r' -> b.append('\r');
                        case 't' -> b.append('\t');
                        case 'u' -> {
                            int cp = hex4();
                            if (cp >= 0xD800 && cp <= 0xDBFF) {
                                if (peek() != '\\') throw err();
                                i++;
                                if (peek() != 'u') throw err();
                                i++;
                                int lo = hex4();
                                if (lo < 0xDC00 || lo > 0xDFFF) throw err();
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            } else if (cp >= 0xDC00 && cp <= 0xDFFF) {
                                throw err();
                            }
                            b.append(Sys.u(new String(Character.toChars(cp))));
                        }
                        default -> throw err();
                    }
                    run = i;
                    continue;
                }
                if (c < 0x20) throw err();
                if (c >= 0x80) {
                    // validate one UTF-8 sequence
                    int n = utf8Len(c);
                    if (n == 0 || i + n > s.length()) {
                        if (n != 0 && i + n > s.length()) throw new VErr("UnexpectedEndOfInput");
                        throw err();
                    }
                    int cp = c & (0x7f >> n);
                    for (int k = 1; k < n; k++) {
                        char cc = s.charAt(i + k);
                        if ((cc & 0xC0) != 0x80) throw err();
                        cp = (cp << 6) | (cc & 0x3f);
                    }
                    if ((n == 2 && cp < 0x80) || (n == 3 && cp < 0x800) || (n == 4 && (cp < 0x10000 || cp > 0x10FFFF))
                            || (cp >= 0xD800 && cp <= 0xDFFF)) throw err();
                    i += n;
                    continue;
                }
                i++;
            }
        }

        static int utf8Len(char c) {
            if (c >= 0xC2 && c <= 0xDF) return 2;
            if (c >= 0xE0 && c <= 0xEF) return 3;
            if (c >= 0xF0 && c <= 0xF4) return 4;
            return 0;
        }
    }
}
