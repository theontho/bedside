// Development commands (not in the usage text): recode, rebuild-rollups,
// fuzz-chunks, fuzz-wal, fuzz-parsers, bench-sample.
#pragma once

#include <optional>
#include <string>

#include "config.hpp"

namespace vitals {

int dev_recode(const std::string& in, const std::string& out);
int dev_rebuild_rollups(Config& cfg, const std::string& src, const std::string& dst);
int dev_fuzz_chunks(const std::optional<std::string>& from, const std::optional<std::string>& out, uint64_t iters, uint64_t seed);
int dev_fuzz_wal(uint64_t iters, uint64_t seed);
// Mutated 'R' payloads, config texts and JSON documents.
int dev_fuzz_parsers(uint64_t iters, uint64_t seed);
// Mutated xz archives through the decoder and the archive parser.
int dev_fuzz_xz(const std::optional<std::string>& from, uint64_t iters, uint64_t seed);
int dev_bench_sample(size_t n, unsigned pause_ms);

}  // namespace vitals
