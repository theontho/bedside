#![no_main]
// the input's layout and checks: bedside::fuzzing::wal (src/fuzzing.rs)
libfuzzer_sys::fuzz_target!(|data: &[u8]| bedside::fuzzing::wal(data));
