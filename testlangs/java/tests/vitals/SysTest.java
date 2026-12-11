package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** sys.zig tests. Byte strings are Latin-1 Strings; Sys.u() gives UTF-8 bytes. */
final class SysTest {
    private SysTest() {}

    static void testUtf8Prefix() {
        eq("ab", Sys.utf8Prefix("ab", 5));
        eq("a", Sys.utf8Prefix(Sys.u("aé"), 2)); // é is 2 bytes
        eq(Sys.u("aé"), Sys.utf8Prefix(Sys.u("aéb"), 3));
        eq("", Sys.utf8Prefix(Sys.u("€"), 2));
        eq("", Sys.utf8Prefix("abc", 0));
    }

    static void testFmtCutKeepsWhatFitsAndEndsACutTextWithAnEllipsis() {
        // Zig formats into a fixed buffer; Java's fmtCut takes the formatted text
        eq("abc 12", Sys.fmtCut(10, "abc" + " " + 12));
        eq("0123456789", Sys.fmtCut(10, "0123456789")); // exactly full
        eq(Sys.u("0123456…"), Sys.fmtCut(10, "0123456789a"));
        // never inside a character: "é" (2 bytes) would straddle byte 7
        eq(Sys.u("abcdef…"), Sys.fmtCut(10, "abcdef" + Sys.u("ééé")));
        eq(Sys.u("€€…"), Sys.fmtCut(10, Sys.u("€€€€")));
        eq("a", Sys.fmtCut(2, "abc"));
    }

    static void testParseDuration() {
        eq(7L * 86400, Sys.parseDuration("7d"));
        eq(90L, Sys.parseDuration("90"));
        eq(1800L, Sys.parseDuration("30m"));
        eq(null, Sys.parseDuration("x"));
        eq(null, Sys.parseDuration("999999999999999999y")); // overflowed
    }

    static void testLocalTmStaysWithinPrintableYears() {
        for (long t : new long[] {Long.MIN_VALUE, (long) -1e15, 0, Long.MAX_VALUE}) {
            Sys.Tm tm = Sys.localTm(t);
            check(tm.year + 1900 >= 0 && tm.year + 1900 <= 9999, "year " + (tm.year + 1900) + " for " + t);
        }
        String s = Sys.fmtLocal(Long.MIN_VALUE);
        check(s.length() == 16, "fmtLocal(minInt) = " + s);
    }
}
