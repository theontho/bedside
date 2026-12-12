// Filesystem space (port of fs.zig at 783f5bc): fs.<label>.used and
// fs.<label>.size in MiB, where used = size - available-to-users (so used +
// free = size, as df users expect on btrfs, ZFS and APFS).
//
// Only local, persistent filesystems of at least 1 GiB are listed, and each
// device (Linux), ZFS pool or APFS container (macOS) appears once, under its
// shortest mount point. Labels: "/" -> "root", otherwise the last path
// component (sanitised); a ZFS pool is labelled with the pool name. When two
// filesystems would share a label (/mnt/a/data and /mnt/b/data), both take
// more of their path ("a-data", "b-data"); a label, once given to a
// filesystem, is kept while the daemon runs.
//
// As Zig main (0d0eb43): mount paths that do not fit in 1024 bytes are
// skipped (cut, statfs would measure another directory), udev records and
// disk lists have no size limit, a "-N" suffix cuts the label so the whole
// fits in 80 bytes, and filesystems left with the same label are numbered
// data, data-2, data-3. Block-size products saturate (Zig: they cannot
// overflow on real filesystems).
#include "fs.hpp"

#include <climits>

#if VITALS_WINDOWS
#include <windows.h>
#else
#include <sys/mount.h>
#include <unistd.h>
#if VITALS_LINUX
#include <sys/vfs.h>
#endif
#endif

namespace vitals {

using namespace fs_detail;

namespace {

constexpr size_t kMaxFs = 32;
constexpr size_t kMaxMounts = 512;
constexpr size_t kLabelMax = 80;  // fs.<label>.used must stay a short series name
constexpr size_t kPathMax = 1024;
constexpr uint64_t kRefreshNs = 30ULL * 1'000'000'000;
constexpr uint64_t kMinSize = uint64_t{1} << 30;

uint64_t mulu(uint64_t a, uint64_t b) {
    uint64_t r = 0;
    return __builtin_mul_overflow(a, b, &r) ? std::numeric_limits<uint64_t>::max() : r;
}
uint64_t addu(uint64_t a, uint64_t b) { return a + b < a ? std::numeric_limits<uint64_t>::max() : a + b; }
uint64_t subs(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }

bool is_alnum(char ch) { return (ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z'); }

}  // namespace

// ------------------------------------------------------------------ labels

std::string fs_detail::sanitize(std::string_view s) {
    std::string out;
    for (char ch : s) {
        if (out.size() == kLabelMax) break;
        out.push_back(is_alnum(ch) || ch == '-' || ch == '_' ? ch : '_');
    }
    return out.empty() ? std::string("fs") : out;
}

std::string fs_detail::label_for(std::string_view mount, size_t parts) {
    if (mount == "/") return "root";
    if (mount.size() == 3 && mount[1] == ':' && (mount[2] == '\\' || mount[2] == '/')) {
        char c = mount[0];
        if (c >= 'A' && c <= 'Z') c = static_cast<char>(c - 'A' + 'a');
        return std::string(1, c);
    }
    auto trimmed = mount;
    while (!trimmed.empty() && trimmed.back() == '/') trimmed.remove_suffix(1);
    size_t start = trimmed.size();
    for (size_t k = 0; k < parts && start > 0; k++) {
        auto i = trimmed.substr(0, start).rfind('/');
        start = i == std::string_view::npos ? 0 : i;
    }
    auto rest = trimmed.substr(start);
    while (!rest.empty() && rest.front() == '/') rest.remove_prefix(1);
    // components joined with '-' (empty ones kept, as Zig), at most 80 bytes
    std::string tb;
    while (!rest.empty() && tb.size() < kLabelMax) {
        size_t e = rest.find('/');
        if (e == std::string_view::npos) e = rest.size();
        if (!tb.empty()) tb.push_back('-');
        tb.append(rest.substr(0, std::min(e, kLabelMax - std::min(tb.size(), kLabelMax))));
        rest = e < rest.size() ? rest.substr(e + 1) : std::string_view{};
    }
    if (tb.size() > kLabelMax) tb.resize(kLabelMax);
    return sanitize(tb);
}

std::string fs_detail::unescape_mount(std::string_view s) {
    std::string out;
    size_t i = 0;
    while (i < s.size()) {
        if (s[i] == '\\' && i + 3 < s.size()) {
            unsigned v = 0;
            bool ok = true;
            for (size_t k = 1; k <= 3; k++) {
                char c = s[i + k];
                if (c < '0' || c > '7') ok = false;
                else v = v * 8 + static_cast<unsigned>(c - '0');
            }
            if (ok && v <= 255) {
                out.push_back(static_cast<char>(v));
                i += 4;
                continue;
            }
        }
        out.push_back(s[i]);
        i++;
    }
    return out;
}

std::string fs_detail::suffixed(std::string_view base, size_t k) {
    const std::string suf = std::format("-{}", k);
    std::string out(base.substr(0, std::min(base.size(), kLabelMax - suf.size())));
    return out + suf;
}

namespace {

// Picks sharing a label take one more path component each round ("data" ->
// "a-data"), up to the whole path; any left equal get "-2"...
void unique_labels(std::vector<Pick>& ps) {
    for (size_t depth = 2; depth <= 16; depth++) {
        // find every clashing pick first, then lengthen them together
        std::vector<bool> hit(ps.size(), false);
        bool clash = false;
        for (size_t i = 0; i < ps.size(); i++)
            for (size_t j = 0; j < ps.size(); j++)
                if (i != j && ps[i].label == ps[j].label) {
                    hit[i] = !ps[i].zfs;
                    clash = clash || hit[i];
                }
        if (!clash) return;
        for (size_t i = 0; i < ps.size(); i++)
            if (hit[i]) ps[i].label = label_for(ps[i].mount, depth);
    }
    // still equal (the same path): the first keeps the label, the others get
    // -2, -3, ... in order ("data", "data-2", "data-3")
    for (size_t i = 0; i < ps.size(); i++) {
        const std::string base = ps[i].label;
        auto taken = [&](std::string_view l) {
            for (size_t q = 0; q < i; q++)
                if (ps[q].label == l) return true;
            return false;
        };
        for (size_t k = 2; taken(ps[i].label); k++) ps[i].label = suffixed(base, k);
    }
}

}  // namespace

std::vector<Pick> fs_detail::pick_all(const std::vector<Mnt>& mnts) {
    std::vector<Pick> out;
    for (size_t i = 0; i < mnts.size(); i++) {
        const Mnt& m = mnts[i];
        bool done = false;
        for (size_t p = 0; p < i; p++)
            if (mnts[p].key == m.key) done = true;
        if (done) continue;
        uint64_t size = m.size, avail = m.avail;
        std::string_view mount = m.mount;
        if (m.zfs) {
            // pool: size = avail + sum of used over its mounted datasets
            uint64_t used = 0;
            avail = std::numeric_limits<uint64_t>::max();
            for (size_t o = i; o < mnts.size(); o++) {
                if (mnts[o].key != m.key) continue;
                used = addu(used, mnts[o].used);
                avail = std::min(avail, mnts[o].avail);
                if (mnts[o].mount.size() < mount.size()) mount = mnts[o].mount;
            }
            size = addu(used, avail);
        } else {
            for (size_t o = i; o < mnts.size(); o++)
                if (mnts[o].key == m.key && mnts[o].mount.size() < mount.size()) mount = mnts[o].mount;
        }
        if (size < kMinSize || out.size() == kMaxFs) continue;
        Pick pk;
        pk.key = m.key;
        pk.mount = std::string(mount);
        pk.zfs = m.zfs;
        pk.size = size;
        pk.avail = avail;
        pk.label = m.zfs ? sanitize(m.key) : label_for(mount, 1);
        out.push_back(std::move(pk));
    }
    unique_labels(out);
    return out;
}

// ------------------------------------------------------------------ Linux

namespace {

constexpr std::string_view kLinuxTypes[] = {"ext2", "ext3",  "ext4",    "xfs",  "btrfs", "f2fs", "bcachefs", "zfs",
                                            "ntfs3", "ntfs", "exfat",   "fuseblk", "vfat", "jfs", "reiserfs"};

}  // namespace

// The filesystems of a /proc/self/mounts text, measured with `statfs_fn`.
std::vector<Mnt> fs_detail::parse_mounts(std::string_view text, const StatfsFn& statfs_fn) {
    std::vector<Mnt> out;
    Lines lines(text);
    while (auto line = lines.next()) {
        if (out.size() == kMaxMounts) break;
        Split it(*line, ' ');
        std::string_view tok[3];
        size_t nt = 0;
        while (nt < 3) {
            auto t = it.next();
            if (!t) break;
            if (t->empty()) continue;  // tokenizeScalar skips empty tokens
            tok[nt++] = *t;
        }
        if (nt < 3) continue;
        std::string_view dev = tok[0], mnt_esc = tok[1], ty = tok[2];
        if (mnt_esc == "/boot" || mnt_esc == "/efi" || mnt_esc.starts_with("/boot/")) continue;
        bool ok = false;
        for (auto t : kLinuxTypes)
            if (t == ty) ok = true;
        if (!ok) continue;
        // a path too long to keep is skipped: cut, statfs would measure
        // another directory (or fail)
        std::string mnt = unescape_mount(mnt_esc);
        if (mnt.size() > kPathMax) continue;
        auto st = statfs_fn(mnt);
        if (!st) continue;
        const uint64_t bs = st->frsize > 0 ? st->frsize : st->bsize;
        bool zfs = ty == "zfs";
        std::string_view key = dev;
        if (zfs) key = dev.substr(0, dev.find('/'));
        if (key.size() > kPathMax) continue;
        Mnt m;
        m.key = std::string(key);
        m.mount = std::move(mnt);
        m.zfs = zfs;
        m.size = mulu(st->blocks, bs);
        m.avail = mulu(st->bavail, bs);
        m.used = mulu(subs(st->blocks, st->bfree), bs);
        out.push_back(std::move(m));
    }
    return out;
}

bool fs_detail::zfs_member_of(std::string_view text, std::string_view pool) {
    bool type_ok = false, label_ok = false;
    Split it(text, '\n');
    while (auto line = it.next()) {
        if (*line == "E:ID_FS_TYPE=zfs_member") type_ok = true;
        if (line->starts_with("E:ID_FS_LABEL=") && line->substr(14) == pool) label_ok = true;
    }
    return type_ok && label_ok;
}

namespace {

#if VITALS_LINUX
std::vector<Mnt> list_linux() {
    // the mount table can be large (containers, snaps): read it whole
    auto text = read_file("/proc/self/mounts");
    if (!text) return {};
    return parse_mounts(*text, [](const std::string& path) -> std::optional<Space> {
        struct statfs st {};
        if (::statfs(path.c_str(), &st) != 0) return std::nullopt;
        return Space{static_cast<uint64_t>(st.f_bsize), static_cast<uint64_t>(st.f_frsize), static_cast<uint64_t>(st.f_blocks),
                     static_cast<uint64_t>(st.f_bfree), static_cast<uint64_t>(st.f_bavail)};
    });
}

// Append the whole disk of block device `name` (a partition's parent).
void add_disk(std::string& out, const std::string& name) {
    std::string disk = name;
    if (path_exists("/sys/class/block/" + name + "/partition")) {
        char lb[4096];
        ssize_t n = ::readlink(("/sys/class/block/" + name).c_str(), lb, sizeof lb);
        if (n > 0) {
            std::string_view t(lb, static_cast<size_t>(n));
            auto last = t.rfind('/');
            if (last == std::string_view::npos || last == 0) return;
            auto prev = t.substr(0, last).rfind('/');
            if (prev == std::string_view::npos) return;
            disk = std::string(t.substr(prev + 1, last - prev - 1));
        }
    }
    Split it(out, ',');
    while (auto x = it.next())
        if (*x == disk) return;
    if (!out.empty()) out.push_back(',');
    out += disk;
}

void leaves(std::string& out, const std::string& name, size_t depth) {
    if (depth > 4) return;
    bool any = false;
    if (auto slaves = list_dir("/sys/class/block/" + name + "/slaves")) {
        for (const auto& sl : *slaves) {
            any = true;
            leaves(out, sl, depth + 1);
        }
    }
    if (!any) add_disk(out, name);
}

// Block devices (as in the d.<d> series) under a filesystem: partitions map
// to their disk, device-mapper/md devices to their slaves, and a ZFS pool to
// the disks whose udev record says zfs_member with the pool label.
std::string linux_devs(const std::string& key, bool zfs) {
    std::string out;
    if (zfs) {
        auto names = list_dir("/sys/class/block");
        if (!names) return out;
        for (const auto& name : *names) {
            auto dev = read_small("/sys/class/block/" + name + "/dev", 32);
            if (!dev) continue;
            auto text = read_file("/run/udev/data/b" + *dev, size_t{1} << 20);
            if (!text) continue;
            if (!zfs_member_of(*text, key)) continue;
            add_disk(out, name);
        }
        return out;
    }
    if (!key.starts_with("/dev/")) return out;
    char real[PATH_MAX];
    if (!::realpath(key.c_str(), real)) return out;
    std::string rs(real);
    auto slash = rs.rfind('/');
    leaves(out, slash == std::string::npos ? rs : rs.substr(slash + 1), 0);
    return out;
}
#endif

// ------------------------------------------------------------------ macOS

#if VITALS_MACOS
std::vector<Mnt> list_mac() {
    std::vector<Mnt> out;
    // as many entries as are mounted (getfsstat with no buffer counts them)
    int want = ::getfsstat(nullptr, 0, MNT_NOWAIT);
    if (want <= 0) return out;
    std::vector<struct statfs> buf(static_cast<size_t>(want) + 16);
    int cnt = ::getfsstat(buf.data(), static_cast<int>(std::min<size_t>(buf.size() * sizeof(struct statfs), INT_MAX)), MNT_NOWAIT);
    if (cnt <= 0) return out;
    for (size_t i = 0; i < static_cast<size_t>(cnt) && i < buf.size(); i++) {
        const struct statfs& st = buf[i];
        if (out.size() == kMaxMounts) break;
        if ((st.f_flags & MNT_LOCAL) == 0) continue;
        std::string_view mnt(st.f_mntonname, ::strnlen(st.f_mntonname, sizeof st.f_mntonname));
        std::string_view from(st.f_mntfromname, ::strnlen(st.f_mntfromname, sizeof st.f_mntfromname));
        std::string_view ty(st.f_fstypename, ::strnlen(st.f_fstypename, sizeof st.f_fstypename));
        if (ty == "devfs" || ty == "autofs") continue;
        // the sealed system volume and its siblings live under /System/Volumes;
        // "/" stands for the whole boot container.
        if (mnt.starts_with("/System/Volumes/")) continue;
        if ((st.f_flags & MNT_DONTBROWSE) != 0 && mnt != "/") continue;
        if (!from.starts_with("/dev/disk")) continue;
        // APFS container identity: /dev/diskNsM[sK] -> diskN
        auto dn = from.substr(5);
        size_t e = 4;
        while (e < dn.size() && dn[e] >= '0' && dn[e] <= '9') e++;
        auto key = ty == "apfs" ? dn.substr(0, e) : dn;
        uint64_t bs = st.f_bsize;
        Mnt m;
        m.key = std::string(key);
        m.mount = std::string(mnt);
        m.size = mulu(st.f_blocks, bs);
        m.avail = mulu(st.f_bavail, bs);
        m.used = mulu(subs(st.f_blocks, st.f_bfree), bs);
        out.push_back(std::move(m));
    }
    return out;
}
#endif

#if VITALS_WINDOWS
std::vector<Mnt> list_win() {
    std::vector<Mnt> out;
    const DWORD mask = ::GetLogicalDrives();
    for (int i = 0; i < 26; i++) {
        if ((mask & (1u << i)) == 0) continue;
        wchar_t root[4] = {static_cast<wchar_t>(L'A' + i), L':', L'\\', L'\0'};
        if (::GetDriveTypeW(root) != DRIVE_FIXED) continue;
        ULARGE_INTEGER avail{}, total{}, free_bytes{};
        if (!::GetDiskFreeSpaceExW(root, &avail, &total, &free_bytes)) continue;
        if (total.QuadPart == 0) continue;
        char letter = static_cast<char>('a' + i);
        std::string key(1, letter);
        std::string mount;
        mount.push_back(static_cast<char>('A' + i));
        mount += ":\\";
        Mnt m;
        m.key = key;
        m.mount = mount;
        m.size = total.QuadPart;
        m.avail = avail.QuadPart;
        m.used = subs(total.QuadPart, free_bytes.QuadPart);
        out.push_back(std::move(m));
    }
    return out;
}
#endif

std::vector<Mnt> list_mounts() {
#if VITALS_LINUX
    return list_linux();
#elif VITALS_WINDOWS
    return list_win();
#else
    return list_mac();
#endif
}

}  // namespace

// ------------------------------------------------------------------ Fs

struct Fs::Impl {
    struct Entry {
        std::string label, mount, key;
        std::string devs;  // underlying block devices (Linux), comma-separated
        uint32_t used_id = 0, size_id = 0;
        std::optional<int64_t> used_mib, size_mib;
        bool seen = false;
    };
    std::vector<Entry> entries;
    uint64_t last_ns = 0;

    bool label_used(std::string_view label) const {
        for (const auto& e : entries)
            if (e.label == label) return true;
        return false;
    }
    Entry* find(std::string_view key) {
        for (auto& e : entries)
            if (e.key == key) return &e;
        return nullptr;
    }

    void refresh(Registry& reg) {
        for (auto& e : entries) e.seen = false;
        // the filesystems this refresh lists (one per key) and their labels,
        // made unique among themselves before any is registered
        for (auto& pk : pick_all(list_mounts())) {
            Entry* e = find(pk.key);
            if (!e) {
                if (entries.size() == kMaxFs) continue;
                // a label taken by an earlier filesystem (one that went away
                // or was relabelled) gets a numeric suffix
                std::string label = pk.label;
                for (size_t k = 2; label_used(label); k++) label = suffixed(pk.label, k);
                Entry ne;
                ne.key = pk.key;
                ne.label = label;
                ne.used_id = reg.addf(1, "fs.{}.used", label);
                ne.size_id = reg.addf(1, "fs.{}.size", label);
#if VITALS_LINUX
                ne.devs = linux_devs(pk.key, pk.zfs);
#endif
                entries.push_back(std::move(ne));
                e = &entries.back();
            }
            e->mount = pk.mount;
            e->seen = true;
            // a u64 shifted right by 20 always fits an i64
            e->size_mib = static_cast<int64_t>(pk.size >> 20);
            e->used_mib = static_cast<int64_t>(subs(pk.size, pk.avail) >> 20);
        }
    }
};

Fs::Fs() : impl_(std::make_unique<Impl>()) {}
Fs::~Fs() = default;

void Fs::sample(Registry& reg, Sample& s, uint64_t now_ns) {
    if (impl_->last_ns == 0 || now_ns - impl_->last_ns >= kRefreshNs) {
        impl_->last_ns = now_ns;
        impl_->refresh(reg);
    }
    for (const auto& e : impl_->entries) {
        if (!e.seen) continue;
        if (e.used_mib) s.set(e.used_id, *e.used_mib);
        if (e.size_mib) s.set(e.size_id, *e.size_mib);
    }
}

void Fs::info(std::string& out) {
    for (const auto& e : impl_->entries) {
        if (!e.seen) continue;
        out += std::format("fs.{}={}\n", e.label, e.mount);
        if (!e.devs.empty()) out += std::format("fs.{}.dev={}\n", e.label, e.devs);
    }
}

}  // namespace vitals
