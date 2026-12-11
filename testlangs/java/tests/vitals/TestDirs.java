package vitals;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Comparator;
import java.util.stream.Stream;

/** Temporary directories for tests (under java.io.tmpdir, removed afterwards). */
final class TestDirs {
    private TestDirs() {}

    static String make(String prefix) {
        try {
            return Files.createTempDirectory("vitals-java-test-" + prefix + "-").toString();
        } catch (IOException e) {
            throw new RuntimeException(e);
        }
    }

    static void remove(String dir) {
        if (dir == null || !dir.contains("vitals-java-test-")) return;
        Path p = Path.of(dir);
        if (!Files.exists(p)) return;
        try (Stream<Path> w = Files.walk(p)) {
            w.sorted(Comparator.reverseOrder()).forEach(q -> {
                try {
                    Files.deleteIfExists(q);
                } catch (IOException e) {
                    // best effort
                }
            });
        } catch (IOException e) {
            // best effort
        }
    }
}
