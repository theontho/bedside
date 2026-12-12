"""Filesystem space: fs.<label>.used / fs.<label>.size in MiB (fs.zig).

used = size - available-to-users. Only local, persistent filesystems of at
least 1 GiB; one entry per device (Linux), ZFS pool or APFS container (macOS)
under its shortest mount point. Refreshed every 30 s; cached values are
written every sample.
"""
from __future__ import annotations

import ctypes as C
import os
from dataclasses import dataclass, field

from .. import util
from ..series import Registry, Sample

MAX_FS = 32
MAX_MOUNTS = 512
REFRESH_NS = 30_000_000_000
MIN_SIZE = 1 << 30
PATH_MAX = 1024
LBL = 80


@dataclass
class Mnt:
    key: bytes
    mount: bytes
    zfs_pool: bytes | None
    size: int
    avail: int
    used: int


@dataclass
class Pick:
    key: bytes
    mount: bytes
    zfs: bool
    size: int
    avail: int
    label: bytes = b""


@dataclass
class Entry:
    label: bytes = b""
    mount: bytes = b""
    key: bytes = b""
    devs: bytes = b""
    used_id: int = 0
    size_id: int = 0
    used_mib: int | None = None
    size_mib: int | None = None
    seen: bool = False
    pairs: list[tuple[int, int]] = field(default_factory=list)


def _b2s(b: bytes) -> str:
    return b.decode("utf-8", "surrogateescape")


class Fs:
    def __init__(self) -> None:
        self.entries: list[Entry] = []
        self.last_ns = 0

    def sample(self, reg: Registry, s: Sample, now_ns: int) -> None:
        if self.last_ns == 0 or now_ns - self.last_ns >= REFRESH_NS:
            self.last_ns = now_ns
            try:
                self.refresh(reg)
            except OSError:
                pass
        for e in self.entries:
            if not e.seen:
                continue
            if e.used_mib is not None:
                s.set(e.used_id, e.used_mib)
            if e.size_mib is not None:
                s.set(e.size_id, e.size_mib)

    def info(self, out: bytearray) -> None:
        for e in self.entries:
            if not e.seen:
                continue
            out += b"fs." + e.label + b"=" + e.mount + b"\n"
            if e.devs:
                out += b"fs." + e.label + b".dev=" + e.devs + b"\n"

    def refresh(self, reg: Registry) -> None:
        for e in self.entries:
            e.seen = False
        mnts = list_mounts()
        for pk in pick_all(mnts):
            ent = next((x for x in self.entries if x.key == pk.key), None)
            if ent is None:
                if len(self.entries) == MAX_FS:
                    continue
                label = pk.label
                k = 2
                while any(x.label == label for x in self.entries):
                    label = suffixed(pk.label, k)
                    k += 1
                ent = Entry(label=label, key=pk.key[:PATH_MAX])
                ent.used_id = reg.add(f"fs.{_b2s(label)}.used", 1)
                ent.size_id = reg.add(f"fs.{_b2s(label)}.size", 1)
                if util.IS_LINUX:
                    ent.devs = linux_devs(pk.key, pk.zfs)
                self.entries.append(ent)
            ent.mount = pk.mount[:PATH_MAX]
            ent.seen = True
            ent.size_mib = pk.size >> 20
            ent.used_mib = max(pk.size - pk.avail, 0) >> 20


def pick_all(mnts: list[Mnt]) -> list[Pick]:
    out: list[Pick] = []
    for i, m in enumerate(mnts):
        if any(p.key == m.key for p in mnts[:i]):
            continue
        size, avail, mount = m.size, m.avail, m.mount
        if m.zfs_pool is not None:
            used = 0
            avail = (1 << 64) - 1
            for o in mnts[i:]:
                if o.key == m.key:
                    used += o.used
                    avail = min(avail, o.avail)
                    if len(o.mount) < len(mount):
                        mount = o.mount
            size = used + avail
        else:
            for o in mnts[i:]:
                if o.key == m.key and len(o.mount) < len(mount):
                    mount = o.mount
        if size < MIN_SIZE or len(out) == MAX_FS:
            continue
        p = Pick(m.key, mount, m.zfs_pool is not None, size, avail)
        p.label = (sanitize(m.zfs_pool) if m.zfs_pool is not None else label_for(mount, 1))[:LBL]
        out.append(p)
    unique_labels(out)
    return out


def unique_labels(ps: list[Pick]) -> None:
    for depth in range(2, 17):
        hit = [False] * len(ps)
        clash = False
        for i, p in enumerate(ps):
            for j, q in enumerate(ps):
                if i != j and p.label == q.label:
                    hit[i] = not p.zfs
                    clash = clash or hit[i]
        if not clash:
            return
        for i, p in enumerate(ps):
            if hit[i]:
                p.label = label_for(p.mount, depth)[:LBL]
    # still equal (the same path): the first keeps the label, the others
    # get -2, -3, ... in order ("data", "data-2", "data-3")
    for i, p in enumerate(ps):
        base = p.label
        k = 2
        while any(q.label == p.label for q in ps[:i]):
            p.label = suffixed(base, k)
            k += 1


def suffixed(base: bytes, k: int) -> bytes:
    """`base` with "-k" appended, `base` cut so the whole fits in a label:
    the suffix is never dropped, or two filesystems would write the same series."""
    suf = b"-%d" % k
    return base[:LBL - len(suf)] + suf


def label_for(mount: bytes, parts: int) -> bytes:
    if mount == b"/":
        return b"root"
    if 2 <= len(mount) <= 3 and ((65 <= mount[0] <= 90) or (97 <= mount[0] <= 122)) and mount[1] == 58:
        return bytes([mount[0] | 32])
    trimmed = mount.rstrip(b"/")
    start = len(trimmed)
    k = 0
    while k < parts and start > 0:
        i = trimmed.rfind(b"/", 0, start)
        start = i if i >= 0 else 0
        k += 1
    rest = trimmed[start:].lstrip(b"/")
    joined = b"-".join(rest.split(b"/")) if rest else b""
    return sanitize(joined[:LBL])


def sanitize(s: bytes) -> bytes:
    out = bytes(ch if (48 <= ch <= 57 or 65 <= ch <= 90 or 97 <= ch <= 122 or ch in (45, 95)) else 95 for ch in s[:LBL])
    return out if out else b"fs"


# ------------------------------------------------------------------ Linux

LINUX_TYPES = {b"ext2", b"ext3", b"ext4", b"xfs", b"btrfs", b"f2fs", b"bcachefs", b"zfs", b"ntfs3", b"ntfs", b"exfat",
               b"fuseblk", b"vfat", b"jfs", b"reiserfs"}


def unescape(s: bytes) -> bytes:
    out = bytearray()
    i = 0
    while i < len(s):
        if s[i] == 0x5C and i + 3 < len(s):
            t = s[i + 1:i + 4]
            if all(0x30 <= c <= 0x37 for c in t) and int(t, 8) < 256:
                out.append(int(t, 8))
                i += 4
                continue
        out.append(s[i])
        i += 1
    return bytes(out)


def list_linux() -> list[Mnt]:
    try:
        with open("/proc/self/mounts", "rb") as f:
            text = f.read(64 << 20)
    except OSError:
        return []
    out: list[Mnt] = []
    for line in text.split(b"\n"):
        if len(out) == MAX_MOUNTS:
            break
        parts = [p for p in line.split(b" ") if p]
        if len(parts) < 3:
            continue
        dev, mnt_esc, ty = parts[0], parts[1], parts[2]
        if mnt_esc in (b"/boot", b"/efi") or mnt_esc.startswith(b"/boot/"):
            continue
        if ty not in LINUX_TYPES:
            continue
        mnt = unescape(mnt_esc)
        # a path too long to keep is skipped: cut, statfs would measure
        # another directory (or fail)
        if len(mnt) > PATH_MAX:
            continue
        try:
            st = os.statvfs(mnt)
        except (OSError, ValueError):
            continue
        bs = st.f_frsize if st.f_frsize > 0 else st.f_bsize
        is_zfs = ty == b"zfs"
        pool = dev.split(b"/", 1)[0] if is_zfs else dev
        if len(pool) > PATH_MAX:
            continue
        key = (pool if is_zfs else dev)[:PATH_MAX]
        out.append(Mnt(key, mnt, key if is_zfs else None, st.f_blocks * bs, st.f_bavail * bs,
                       max(st.f_blocks - st.f_bfree, 0) * bs))
    return out


def linux_devs(key: bytes, is_zfs: bool) -> bytes:
    out: list[bytes] = []
    if is_zfs:
        try:
            names = os.listdir(b"/sys/class/block")
        except OSError:
            return b""
        for name in names:
            dev = util.read_small(f"/sys/class/block/{_b2s(name)}/dev")
            if dev is None:
                continue
            # a udev record lists every symlink: it can pass 4 KiB
            try:
                with open(f"/run/udev/data/b{dev.strip()}", "rb") as f:
                    text = f.read(1 << 20)
            except OSError:
                continue
            if not zfs_member_of(text, key):
                continue
            _add_disk(out, name)
        return b",".join(out)
    if not key.startswith(b"/dev/"):
        return b""
    try:
        real = os.path.realpath(key)
    except OSError:
        return b""
    _leaves(out, real[real.rfind(b"/") + 1:], 0)
    return b",".join(out)


def zfs_member_of(text: bytes, pool: bytes) -> bool:
    """Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`."""
    type_ok = label_ok = False
    for line in text.split(b"\n"):
        if line == b"E:ID_FS_TYPE=zfs_member":
            type_ok = True
        if line.startswith(b"E:ID_FS_LABEL=") and line[14:] == pool:
            label_ok = True
    return type_ok and label_ok


def _leaves(out: list[bytes], name: bytes, depth: int) -> None:
    if depth > 4:
        return
    try:
        slaves = os.listdir(b"/sys/class/block/" + name + b"/slaves")
    except OSError:
        slaves = []
    for sl in slaves:
        _leaves(out, sl, depth + 1)
    if not slaves:
        _add_disk(out, name)


def _add_disk(out: list[bytes], name: bytes) -> None:
    disk = name
    if os.path.exists(b"/sys/class/block/" + name + b"/partition"):
        try:
            t = os.readlink(b"/sys/class/block/" + name)
        except OSError:
            t = b""
        if t:
            last = t.rfind(b"/")
            if last < 0:
                return
            prev = t.rfind(b"/", 0, last)
            if prev < 0:
                return
            disk = t[prev + 1:last]
    append_disk(out, disk)


def append_disk(out: list[bytes], disk: bytes) -> None:
    """Add `disk` unless it is listed (or the comma-joined list would pass
    PATH_MAX bytes, about 100 disk names)."""
    if disk in out:
        return
    used = sum(len(x) for x in out) + max(len(out) - 1, 0)
    sep = 1 if out else 0
    if not disk or used + sep + len(disk) > PATH_MAX:
        return
    out.append(disk)


# ------------------------------------------------------------------ macOS

class MacStatfs(C.Structure):
    _fields_ = [("f_bsize", C.c_uint32), ("f_iosize", C.c_int32), ("f_blocks", C.c_uint64), ("f_bfree", C.c_uint64),
                ("f_bavail", C.c_uint64), ("f_files", C.c_uint64), ("f_ffree", C.c_uint64), ("f_fsid", C.c_int32 * 2),
                ("f_owner", C.c_uint32), ("f_type", C.c_uint32), ("f_flags", C.c_uint32), ("f_fssubtype", C.c_uint32),
                ("f_fstypename", C.c_char * 16), ("f_mntonname", C.c_char * 1024), ("f_mntfromname", C.c_char * 1024),
                ("f_flags_ext", C.c_uint32), ("f_reserved", C.c_uint32 * 7)]


MNT_LOCAL = 0x1000
MNT_DONTBROWSE = 0x100000
MNT_NOWAIT = 2
_getfsstat = None


def list_mac() -> list[Mnt]:
    global _getfsstat
    if _getfsstat is None:
        import platform
        lib = C.CDLL("/usr/lib/libSystem.B.dylib")
        _getfsstat = getattr(lib, "getfsstat$INODE64" if platform.machine() == "x86_64" else "getfsstat")
        _getfsstat.restype = C.c_int
        _getfsstat.argtypes = [C.c_void_p, C.c_int, C.c_int]
    want = _getfsstat(None, 0, MNT_NOWAIT)
    if want <= 0:
        return []
    buf = (MacStatfs * (want + 16))()
    cnt = _getfsstat(buf, C.sizeof(buf), MNT_NOWAIT)
    out: list[Mnt] = []
    for st in buf[: max(cnt, 0)]:
        if len(out) == MAX_MOUNTS:
            break
        if st.f_flags & MNT_LOCAL == 0:
            continue
        mnt = st.f_mntonname
        frm = st.f_mntfromname
        ty = st.f_fstypename
        if ty in (b"devfs", b"autofs"):
            continue
        if mnt.startswith(b"/System/Volumes/"):
            continue
        if st.f_flags & MNT_DONTBROWSE and mnt != b"/":
            continue
        if not frm.startswith(b"/dev/disk"):
            continue
        dn = frm[5:]
        e = 4
        while e < len(dn) and 48 <= dn[e] <= 57:
            e += 1
        key = dn[:e] if ty == b"apfs" else dn
        bs = st.f_bsize
        out.append(Mnt(key, mnt, None, st.f_blocks * bs, st.f_bavail * bs, max(st.f_blocks - st.f_bfree, 0) * bs))
    return out


# ------------------------------------------------------------------ Windows

DRIVE_FIXED = 3


def list_windows() -> list[Mnt]:
    from ctypes import wintypes
    k32 = C.WinDLL("kernel32", use_last_error=True)
    k32.GetLogicalDriveStringsW.argtypes = [wintypes.DWORD, wintypes.LPWSTR]
    k32.GetLogicalDriveStringsW.restype = wintypes.DWORD
    k32.GetDriveTypeW.argtypes = [wintypes.LPCWSTR]
    k32.GetDriveTypeW.restype = wintypes.UINT
    k32.GetDiskFreeSpaceExW.argtypes = [
        wintypes.LPCWSTR,
        C.POINTER(C.c_uint64),
        C.POINTER(C.c_uint64),
        C.POINTER(C.c_uint64),
    ]
    k32.GetDiskFreeSpaceExW.restype = wintypes.BOOL
    k32.GetVolumeInformationW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.LPWSTR,
        wintypes.DWORD,
        C.POINTER(wintypes.DWORD),
        C.POINTER(wintypes.DWORD),
        C.POINTER(wintypes.DWORD),
        wintypes.LPWSTR,
        wintypes.DWORD,
    ]
    k32.GetVolumeInformationW.restype = wintypes.BOOL

    buf = C.create_unicode_buffer(512)
    n = k32.GetLogicalDriveStringsW(512, buf)
    if n == 0 or n > 512:
        return []
    raw = buf[:n]
    out: list[Mnt] = []
    for root in raw.split("\0"):
        if not root:
            continue
        if len(out) == MAX_MOUNTS:
            break
        if k32.GetDriveTypeW(root) != DRIVE_FIXED:
            continue
        avail = C.c_uint64(0)
        total = C.c_uint64(0)
        free = C.c_uint64(0)
        if not k32.GetDiskFreeSpaceExW(root, C.byref(avail), C.byref(total), C.byref(free)):
            continue
        serial = wintypes.DWORD(0)
        k32.GetVolumeInformationW(root, None, 0, C.byref(serial), None, None, None, 0)
        mnt_b = root.encode("utf-8", "surrogateescape")
        key = f"{serial.value:08x}".encode("ascii") if serial.value else mnt_b
        out.append(Mnt(key, mnt_b, None, total.value, avail.value, max(total.value - free.value, 0)))
    return out


def list_mounts() -> list[Mnt]:
    if util.IS_LINUX:
        return list_linux()
    if util.IS_MACOS:
        return list_mac()
    if util.IS_WINDOWS:
        return list_windows()
    return []
