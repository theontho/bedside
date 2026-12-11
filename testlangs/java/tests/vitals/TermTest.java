package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import vitals.Term.Screen;

/** term.zig tests. */
public final class TermTest {
    private TermTest() {}

    public static void testTo256AndSgr() {
        eq(16, Term.to256(0, 0, 0));
        eq(231, Term.to256(255, 255, 255));
        eq(196, Term.to256(255, 0, 0));
        eq(46, Term.to256(0, 255, 0));
        eq(244, Term.to256(128, 128, 128));
        int saved = Term.colorMode;
        try {
            Term.colorMode = Term.TRUECOLOR;
            eq("\u001b[0;1;38;2;1;2;3;48;5;236m", Term.sgrStr(Term.style(Term.rgb(1, 2, 3), Term.inkIdx(236), true, false)));
            Term.colorMode = Term.X256;
            eq("\u001b[0;38;5;196m", Term.sgrStr(Term.ink(Term.rgb(255, 0, 0))));
            eq("\u001b[0;31m", Term.sgrStr(Term.fgc(Term.RED)));
            Term.colorMode = Term.TRUECOLOR;
            check(Term.sgrStr(Term.style(Term.rgb(255, 255, 255), Term.rgb(255, 255, 255), true, true)).length() <= Term.MAX_SGR, "max sgr");
        } finally {
            Term.colorMode = saved;
        }
    }

    public static void testInvalidUtf8() {
        Screen s = new Screen();
        s.resize(8, 1);
        s.clear();
        eq(3, s.text(0, 0, "aâ\u0082", Term.PLAIN, 8));
        eq(2, s.text(3, 0, "\u0080Ã©", Term.PLAIN, 8));
        eq((int) 'a', s.ch[0]);
        for (int i = 1; i < 4; i++) eq(0xFFFD, s.ch[i]);
        eq(0xE9, s.ch[4]);
    }

    public static void testPutClips() {
        Screen s = new Screen();
        s.resize(4, 2);
        s.clear();
        s.put(4, 0, 'x', Term.PLAIN);
        s.put(0, 2, 'x', Term.PLAIN);
        eq(2L, s.clipped);
        s.put(3, 1, 'y', Term.PLAIN);
        eq((int) 'y', s.ch[7]);
    }
}
