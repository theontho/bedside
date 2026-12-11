package vitals

// std.json.Value for vitals-kt: parse a byte string into a tree. Strings
// are byte strings (UTF-8 bytes, escapes decoded); numbers keep their text
// (Zig's .integer/.float/.number_string all end as f64 through `num`).
// Errors (any malformed input, invalid UTF-8 in a string, duplicate object
// keys as std.json's default rejects, trailing data, nesting over 1000)
// throw VErr("SyntaxError").

sealed class JVal {
    class Obj(val m: LinkedHashMap<String, JVal>) : JVal() {
        fun get(k: String): JVal? = m[k]
    }
    class Arr(val items: ArrayList<JVal>) : JVal()
    class Str(val s: String) : JVal()
    class Num(val text: String, val isInt: Boolean) : JVal()
    class Bool(val b: Boolean) : JVal()
    object Null : JVal()
}

/** jstr: a string's bytes, "" for anything else or null. */
fun jstr(v: JVal?): String = (v as? JVal.Str)?.s ?: ""

/** jnum: a number as f64 (integers through i64 as Zig does), null for anything else. */
fun jnumOrNull(v: JVal?): Double? {
    val n = v as? JVal.Num ?: return null
    if (n.isInt) parseI64(n.text)?.let { return it.toDouble() }
    return parseF64(n.text)
}

fun jnum(v: JVal?): Double = jnumOrNull(v) ?: 0.0

object Json {
    fun parse(text: String): JVal {
        val p = P(text)
        p.ws()
        val v = p.value(0)
        p.ws()
        if (p.i != text.length) err()
        return v
    }

    fun parseOrNull(text: String): JVal? = try { parse(text) } catch (e: VErr) { null }

    private fun err(): Nothing = verr("SyntaxError")

    private class P(val s: String) {
        var i = 0

        fun ws() {
            while (i < s.length) {
                val c = s[i]
                if (c == ' ' || c == '\t' || c == '\n' || c == '\r') i++ else break
            }
        }

        fun value(depth: Int): JVal {
            if (depth > 1000) err()
            if (i >= s.length) err()
            return when (s[i]) {
                '{' -> obj(depth)
                '[' -> arr(depth)
                '"' -> JVal.Str(str())
                't' -> lit("true", JVal.Bool(true))
                'f' -> lit("false", JVal.Bool(false))
                'n' -> lit("null", JVal.Null)
                else -> num()
            }
        }

        fun lit(w: String, v: JVal): JVal {
            if (!s.startsWith(w, i)) err()
            i += w.length
            return v
        }

        fun obj(depth: Int): JVal {
            i++
            val m = LinkedHashMap<String, JVal>()
            ws()
            if (i < s.length && s[i] == '}') { i++; return JVal.Obj(m) }
            while (true) {
                ws()
                if (i >= s.length || s[i] != '"') err()
                val k = str()
                ws()
                if (i >= s.length || s[i] != ':') err()
                i++
                ws()
                val v = value(depth + 1)
                if (m.containsKey(k)) err()
                m[k] = v
                ws()
                if (i >= s.length) err()
                if (s[i] == ',') { i++; continue }
                if (s[i] == '}') { i++; return JVal.Obj(m) }
                err()
            }
        }

        fun arr(depth: Int): JVal {
            i++
            val a = ArrayList<JVal>()
            ws()
            if (i < s.length && s[i] == ']') { i++; return JVal.Arr(a) }
            while (true) {
                ws()
                a.add(value(depth + 1))
                ws()
                if (i >= s.length) err()
                if (s[i] == ',') { i++; continue }
                if (s[i] == ']') { i++; return JVal.Arr(a) }
                err()
            }
        }

        fun num(): JVal {
            val st = i
            var isInt = true
            if (i < s.length && s[i] == '-') i++
            if (i >= s.length) err()
            if (s[i] == '0') i++
            else if (s[i] in '1'..'9') { while (i < s.length && s[i] in '0'..'9') i++ }
            else err()
            if (i < s.length && s[i] == '.') {
                isInt = false
                i++
                if (i >= s.length || s[i] !in '0'..'9') err()
                while (i < s.length && s[i] in '0'..'9') i++
            }
            if (i < s.length && (s[i] == 'e' || s[i] == 'E')) {
                isInt = false
                i++
                if (i < s.length && (s[i] == '+' || s[i] == '-')) i++
                if (i >= s.length || s[i] !in '0'..'9') err()
                while (i < s.length && s[i] in '0'..'9') i++
            }
            return JVal.Num(s.substring(st, i), isInt)
        }

        private fun hex4(): Int {
            if (i + 4 > s.length) err()
            var v = 0
            for (k in 0 until 4) {
                val c = s[i + k]
                val d = when (c) {
                    in '0'..'9' -> c - '0'
                    in 'a'..'f' -> c - 'a' + 10
                    in 'A'..'F' -> c - 'A' + 10
                    else -> err()
                }
                v = v * 16 + d
            }
            i += 4
            return v
        }

        private fun putUtf8(sb: StringBuilder, cp: Int) {
            when {
                cp < 0x80 -> sb.append(cp.toChar())
                cp < 0x800 -> { sb.append((0xC0 or (cp shr 6)).toChar()); sb.append((0x80 or (cp and 0x3f)).toChar()) }
                cp < 0x10000 -> {
                    sb.append((0xE0 or (cp shr 12)).toChar()); sb.append((0x80 or ((cp shr 6) and 0x3f)).toChar()); sb.append((0x80 or (cp and 0x3f)).toChar())
                }
                else -> {
                    sb.append((0xF0 or (cp shr 18)).toChar()); sb.append((0x80 or ((cp shr 12) and 0x3f)).toChar())
                    sb.append((0x80 or ((cp shr 6) and 0x3f)).toChar()); sb.append((0x80 or (cp and 0x3f)).toChar())
                }
            }
        }

        /** A string token (at '"'): its UTF-8 bytes with escapes decoded. */
        fun str(): String {
            i++
            val sb = StringBuilder()
            while (true) {
                if (i >= s.length) err()
                val c = s[i].code
                when {
                    c == '"'.code -> { i++; return sb.toString() }
                    c == '\\'.code -> {
                        i++
                        if (i >= s.length) err()
                        when (s[i]) {
                            '"' -> sb.append('"'); '\\' -> sb.append('\\'); '/' -> sb.append('/')
                            'b' -> sb.append('\b'); 'f' -> sb.append('\u000c'); 'n' -> sb.append('\n')
                            'r' -> sb.append('\r'); 't' -> sb.append('\t')
                            'u' -> {
                                i++
                                var cp = hex4()
                                if (cp in 0xD800..0xDBFF) {
                                    if (i + 2 > s.length || s[i] != '\\' || s[i + 1] != 'u') err()
                                    i += 2
                                    val lo = hex4()
                                    if (lo !in 0xDC00..0xDFFF) err()
                                    cp = 0x10000 + ((cp - 0xD800) shl 10) + (lo - 0xDC00)
                                } else if (cp in 0xDC00..0xDFFF) err()
                                putUtf8(sb, cp)
                                continue
                            }
                            else -> err()
                        }
                        i++
                    }
                    c < 0x20 -> err()
                    c < 0x80 -> { sb.append(c.toChar()); i++ }
                    else -> {
                        // validate one UTF-8 sequence
                        val n = when {
                            c in 0xC2..0xDF -> 1
                            c in 0xE0..0xEF -> 2
                            c in 0xF0..0xF4 -> 3
                            else -> err()
                        }
                        if (i + n >= s.length) err()
                        val b1 = s[i + 1].code
                        if (c == 0xE0 && b1 < 0xA0) err()
                        if (c == 0xED && b1 > 0x9F) err()
                        if (c == 0xF0 && b1 < 0x90) err()
                        if (c == 0xF4 && b1 > 0x8F) err()
                        for (k in 1..n) if ((s[i + k].code and 0xC0) != 0x80) err()
                        for (k in 0..n) sb.append(s[i + k])
                        i += n + 1
                    }
                }
            }
        }
    }
}
