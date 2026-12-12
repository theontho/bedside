#![no_main]
// the input's layout and checks: bedside::fuzzing::agents_files (src/fuzzing.rs)
libfuzzer_sys::fuzz_target!(|data: &[u8]| bedside::fuzzing::agents_files(data));
