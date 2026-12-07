// STUB: replaced by the port of fs.zig.
#include "fs.hpp"

namespace vitals {
struct Fs::Impl {};
Fs::Fs() : impl_(std::make_unique<Impl>()) {}
Fs::~Fs() = default;
void Fs::sample(Registry&, Sample&, uint64_t) {}
void Fs::info(std::string&) {}
}  // namespace vitals
