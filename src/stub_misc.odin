// Placeholders for development commands not yet ported.
package vitals

import_run :: proc(cfg: ^Config, dir: string) -> bool { eprintf("vitals: import-host-telemetry is not ported\n"); return false }
fuzz_chunks_cmd :: proc(args: ^Args) {}
fuzz_wal_cmd :: proc(args: ^Args) {}
bench_sample :: proc(args: ^Args) {}
