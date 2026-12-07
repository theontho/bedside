// Filesystem space series fs.<label>.used / fs.<label>.size (MiB), shared by
// both collectors (port of fs.zig at 783f5bc: unique labels for same-named
// mounts, no fixed mount or name limits).
#pragma once

#include <functional>
#include <memory>
#include <optional>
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
// `base` with "-k" appended, `base` cut so the whole fits in 80 bytes: the
// suffix is never dropped, or two filesystems would write the same series.
std::string suffixed(std::string_view base, size_t k);
// statfs(2) fields parse_mounts uses.
struct Space {
    uint64_t bsize = 0, frsize = 0, blocks = 0, bfree = 0, bavail = 0;
};
using StatfsFn = std::function<std::optional<Space>(const std::string& path)>;
// The filesystems of a /proc/self/mounts text, measured with statfs_fn.
std::vector<Mnt> parse_mounts(std::string_view text, const StatfsFn& statfs_fn);
// Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`.
bool zfs_member_of(std::string_view text, std::string_view pool);
// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
std::string unescape_mount(std::string_view s);

}  // namespace fs_detail

}  // namespace vitals
