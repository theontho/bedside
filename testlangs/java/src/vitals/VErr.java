package vitals;

/** A Zig error value: `name` is what @errorName would print. No stack trace. */
public final class VErr extends RuntimeException {
    public final String name;

    public VErr(String name) {
        super(name, null, false, false);
        this.name = name;
    }

    /** Name of any throwable as vitals prints it. */
    public static String nameOf(Throwable t) {
        if (t instanceof VErr v) return v.name;
        if (t instanceof OutOfMemoryError) return "OutOfMemory";
        return "Unexpected";
    }
}
