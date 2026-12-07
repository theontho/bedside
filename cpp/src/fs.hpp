// Filesystem space series fs.<label>.used / fs.<label>.size (MiB), shared by
// both collectors (port of fs.zig at 783f5bc: unique labels for same-named
// mounts, no fixed mount or name limits).
#pragma once

#include <memory>
#include <string>

#include "series.hpp"

namespace vitals {

class Fs {
public:
    Fs();
    ~Fs();
    Fs(const Fs&) = delete;
    Fs& operator=(const Fs&) = delete;
    // Refresh the mount table every 30 s, then write the cached values.
    void sample(Registry& reg, Sample& s, uint64_t now_ns);
    // fs.<label>=<mount> and fs.<label>.dev=<disks> info lines.
    void info(std::string& out);

private:
    struct Impl;
    std::unique_ptr<Impl> impl_;
};

}  // namespace vitals
