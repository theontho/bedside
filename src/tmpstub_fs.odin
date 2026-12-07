#+build linux
// Temporary no-op filesystem sampler (fs.odin comes from the macOS fork).
package vitals

Fs :: struct {}

fs_sample :: proc(f: ^Fs, reg: ^Registry, s: ^Sample, now_ns: u64) {}
fs_info :: proc(f: ^Fs, out: ^Buf) {}
