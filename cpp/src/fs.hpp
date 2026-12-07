// Filesystem space series fs.<label>.used / fs.<label>.size (MiB), shared by
// both collectors (port of fs.zig at 783f5bc: unique labels for same-named
// mounts, no fixed mount or name limits).
#pragma once

#include <memory>
#include <string>
#include <string_view>
#include <vector>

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

// Pure helpers of fs.cpp, exposed for the unit tests.
namespace fs_detail {

// One mounted filesystem as listed by the OS.
struct Mnt {
    std::string key;    // device / ZFS pool / APFS container
    std::string mount;  // mount point
    bool zfs = false;   // key is a ZFS pool
    uint64_t size = 0, avail = 0;
    uint64_t used = 0;  // size - free (for ZFS summing)
};

// One filesystem a refresh lists: its size, shortest mount and a label
// unique among the picks.
struct Pick {
    std::string key, mount;
    bool zfs = false;
    uint64_t size = 0, avail = 0;
    std::string label;
};

std::vector<Pick> pick_all(const std::vector<Mnt>& mnts);
// The last `parts` path components joined with '-', sanitised; "/" is root.
std::string label_for(std::string_view mount, size_t parts);
std::string sanitize(std::string_view s);
// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
std::string unescape_mount(std::string_view s);

}  // namespace fs_detail

}  // namespace vitals
