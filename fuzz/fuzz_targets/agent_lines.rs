#![no_main]
// the input's layout and checks: bedside::fuzzing::agent_lines (src/fuzzing.rs)
libfuzzer_sys::fuzz_target!(|data: &[u8]| bedside::fuzzing::agent_lines(data));
