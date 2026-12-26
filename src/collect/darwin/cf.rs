use super::*;

// ---------------------------------------------------------------- CF helpers

/// An owned CoreFoundation object (Create/Copy rule), released on Drop.
pub struct Cf(NonNull<c_void>);

impl Cf {
    /// Take ownership of a +1 reference; None for NULL.
    pub fn new(p: CFTypeRef) -> Option<Cf> {
        NonNull::new(p as *mut c_void).map(Cf)
    }
    /// Take a +1 reference to a borrowed (Get rule) object; None for NULL.
    pub fn retain(p: CFTypeRef) -> Option<Cf> {
        // SAFETY: p is a live CF object (checked non-null); CFRetain returns it +1.
        Cf::new(if p.is_null() { p } else { unsafe { CFRetain(p) } })
    }
    pub fn ptr(&self) -> CFTypeRef {
        self.0.as_ptr()
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: we own one reference to a live CF object.
        unsafe { CFRelease(self.0.as_ptr()) }
    }
}

/// A CFString that lives as long as the returned guard.
pub fn cfstr(s: &str) -> Cf {
    let c = CString::new(s).expect("no NUL in key");
    // SAFETY: c is a valid NUL-terminated string; the result is +1.
    Cf::new(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) }).expect("CFString")
}

/// An immutable `CFString` safe to cache in a `OnceLock` across threads.
pub struct StaticCf(Cf);

// SAFETY: only constructed from immutable CFStrings; CF reference counting is atomic.
unsafe impl Send for StaticCf {}
// SAFETY: immutable CFString reads are thread-safe in CoreFoundation.
unsafe impl Sync for StaticCf {}

impl StaticCf {
    pub fn cfstr(s: &str) -> Self {
        Self(cfstr(s))
    }

    pub fn as_cf(&self) -> &Cf {
        &self.0
    }
}

pub fn type_of(p: CFTypeRef) -> usize {
    if p.is_null() {
        return 0;
    }
    // SAFETY: p is a non-null CF object from a CF/IOKit getter.
    unsafe { CFGetTypeID(p) }
}

/// A CFString (or NULL / other type) as a Rust string ("" otherwise).
pub fn to_string(p: CFTypeRef) -> String {
    to_str(p, &mut [0; 256]).to_owned()
}

/// A CFString (or NULL / other type) as a `&str` in `buf`, without
/// allocating ("" otherwise, and for strings longer than the buffer).
pub fn to_str(p: CFTypeRef, buf: &mut [u8; 256]) -> &str {
    if type_of(p) != CFStringGetTypeID() {
        return "";
    }
    // SAFETY: p is a CFString; buf is writable for its length.
    if unsafe { CFStringGetCString(p, buf.as_mut_ptr().cast(), buf.len() as CFIndex, UTF8) } == 0 {
        return "";
    }
    // CFStringGetCString NUL-terminated buf with UTF-8, so this never fails
    let n = buf.iter().position(|&b| b == 0).unwrap_or(0);
    std::str::from_utf8(&buf[..n]).unwrap_or("")
}

/// A CFNumber or CFBoolean as i64.
pub fn to_i64(p: CFTypeRef) -> Option<i64> {
    let t = type_of(p);
    if t == 0 {
        return None;
    }
    if t == CFNumberGetTypeID() {
        let mut out = 0i64;
        // SAFETY: p is a CFNumber; out is a valid i64 out-pointer.
        let ok = unsafe { CFNumberGetValue(p, kCFNumberSInt64Type, &mut out as *mut i64 as *mut c_void) };
        return (ok != 0).then_some(out);
    }
    if t == CFBooleanGetTypeID() {
        // SAFETY: p is a CFBoolean.
        return Some(unsafe { CFBooleanGetValue(p) } as i64);
    }
    None
}

/// Borrowed value for `key` in a `CFDictionary` already verified by the caller.
///
/// # Safety
/// `d` must be a non-null `CFDictionary`.
pub unsafe fn dict_get_raw(d: CFTypeRef, key: &Cf) -> CFTypeRef {
    // SAFETY: caller guarantees `d` is a CFDictionary and `key` is a CFString.
    unsafe { CFDictionaryGetValue(d, key.ptr()) }
}

/// Integer/boolean value for `key` in a `CFDictionary` already verified by the caller.
///
/// # Safety
/// `d` must be a non-null `CFDictionary`.
pub unsafe fn dict_i64_raw(d: CFTypeRef, key: &Cf) -> Option<i64> {
    // SAFETY: forwarded to `dict_get_raw`.
    to_i64(unsafe { dict_get_raw(d, key) })
}

/// Borrowed value for `key` in a CFDictionary (NULL if absent or `d` is not a dictionary).
pub fn dict_get(d: CFTypeRef, key: &Cf) -> CFTypeRef {
    if type_of(d) != CFDictionaryGetTypeID() {
        return std::ptr::null();
    }
    // SAFETY: d is a CFDictionary and key a CFString.
    unsafe { CFDictionaryGetValue(d, key.ptr()) }
}

pub fn dict_i64(d: CFTypeRef, key: &Cf) -> Option<i64> {
    to_i64(dict_get(d, key))
}

/// Visit each non-null item of a `CFArray` without allocating.
pub fn for_each_array_item(a: CFTypeRef, mut f: impl FnMut(CFTypeRef)) {
    if type_of(a) != CFArrayGetTypeID() {
        return;
    }
    // SAFETY: a is a CFArray; indices are within its count.
    unsafe {
        let n = CFArrayGetCount(a);
        for i in 0..n {
            let p = CFArrayGetValueAtIndex(a, i);
            if !p.is_null() {
                f(p);
            }
        }
    }
}

/// Populate `out` with the non-null borrowed items of a `CFArray`, reusing its
/// allocation across calls.
pub fn array_items_into(a: CFTypeRef, out: &mut Vec<CFTypeRef>) {
    out.clear();
    if type_of(a) != CFArrayGetTypeID() {
        return;
    }
    // SAFETY: a is a CFArray; indices are within its count.
    unsafe {
        let n = CFArrayGetCount(a).max(0) as usize;
        out.reserve(n);
        for i in 0..n as CFIndex {
            let p = CFArrayGetValueAtIndex(a, i);
            if !p.is_null() {
                out.push(p);
            }
        }
    }
}

/// Borrowed items of a CFArray.
#[cfg_attr(not(test), allow(dead_code))]
pub fn array_items(a: CFTypeRef) -> Vec<CFTypeRef> {
    let mut out = Vec::new();
    array_items_into(a, &mut out);
    out
}

/// Owned bytes copied from a CFData (None if NULL or not a CFData).
pub fn data_bytes(p: CFTypeRef) -> Option<Vec<u8>> {
    if type_of(p) != CFDataGetTypeID() {
        return None;
    }
    // SAFETY: p is a CFData.
    let len = unsafe { CFDataGetLength(p) };
    if len <= 0 {
        return Some(Vec::new());
    }
    // SAFETY: p is a non-empty CFData.
    let ptr = unsafe { CFDataGetBytePtr(p) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: ptr is valid for len bytes for the lifetime of p.
    Some(unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec())
}

/// Owned IOKit registry property.
pub fn io_property(obj: io_object_t, key: &Cf) -> Option<Cf> {
    // SAFETY: key is a CFString; the result follows the Create rule.
    Cf::new(unsafe { IORegistryEntryCreateCFProperty(obj, key.ptr(), std::ptr::null(), 0) })
}

/// Pre-resolved sysctl numeric OID (`sysctlnametomib` once at startup, then
/// direct `sysctl` per sample without the extra name-lookup syscall).
#[derive(Clone, Copy, Debug)]
pub struct SysctlOid {
    pub(super) mib: [c_int; 8],
    pub(super) len: c_uint,
}

impl SysctlOid {
    pub fn resolve(name: &CStr) -> Option<Self> {
        let mut mib = [0 as c_int; 8];
        let mut len = mib.len();
        // SAFETY: name is NUL-terminated; mib holds len ints.
        let r = unsafe { sysctlnametomib(name.as_ptr(), mib.as_mut_ptr(), &mut len) };
        (r == 0 && len > 0 && len <= mib.len()).then_some(Self { mib, len: len as c_uint })
    }

    pub fn read<T: Copy + Default>(&self) -> Option<T> {
        let mut v = T::default();
        let mut sz = std::mem::size_of::<T>();
        // SAFETY: mib holds self.len valid OID elements; v is writable for sz bytes.
        let r = unsafe { libc::sysctl(self.mib.as_ptr() as *mut c_int, self.len, &mut v as *mut T as *mut c_void, &mut sz, std::ptr::null_mut(), 0) };
        (r == 0).then_some(v)
    }
}

/// `net.link.generic` `struct ifmibdata` layout (identical on arm64 and x86_64
/// macOS, packed to 4 bytes under `#pragma pack(4)` in `<net/if_var.h>`).
pub const IFMIB_SIZE: usize = 180;
pub(super) const PF_LINK: c_int = 18;
pub(super) const NETLINK_GENERIC: c_int = 0;
pub(super) const IFMIB_IFDATA: c_int = 2;
pub(super) const IFMIB_IFALLDATA: c_int = 3;
pub(super) const IFDATA_GENERAL: c_int = 1;
pub(super) const IFMD_NAME_LEN: usize = 16;
pub(super) const IFMD_FLAGS_OFF: usize = 20;
pub(super) const IFMD_IPACKETS_OFF: usize = 76;
pub(super) const IFMD_IERRORS_OFF: usize = 84;
pub(super) const IFMD_OPACKETS_OFF: usize = 92;
pub(super) const IFMD_OERRORS_OFF: usize = 100;
pub(super) const IFMD_IBYTES_OFF: usize = 116;
pub(super) const IFMD_OBYTES_OFF: usize = 124;
pub(super) const IFMD_IQDROPS_OFF: usize = 148;

/// Parsed fields of a macOS `struct ifmibdata` (`IFDATA_GENERAL`), carrying
/// true 64-bit byte, packet, error, and drop counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IfMibEntry<'a> {
    pub name: &'a [u8],
    pub flags: u32,
    pub ibytes: u64,
    pub obytes: u64,
    pub ipackets: u64,
    pub opackets: u64,
    pub ierrors: u64,
    pub oerrors: u64,
    pub iqdrops: u64,
}

/// Parse one 180-byte `struct ifmibdata` record.
pub fn parse_ifmib_record(rec: &[u8]) -> Option<IfMibEntry<'_>> {
    if rec.len() < IFMIB_SIZE {
        return None;
    }
    let raw_name = &rec[..IFMD_NAME_LEN];
    let end = raw_name.iter().position(|&b| b == 0).unwrap_or(IFMD_NAME_LEN);
    let u64_at = |off: usize| Some(u64::from_le_bytes(rec[off..off + 8].try_into().ok()?));
    let flags = u32::from_le_bytes(rec[IFMD_FLAGS_OFF..IFMD_FLAGS_OFF + 4].try_into().ok()?);
    Some(IfMibEntry {
        name: &raw_name[..end],
        flags,
        ibytes: u64_at(IFMD_IBYTES_OFF)?,
        obytes: u64_at(IFMD_OBYTES_OFF)?,
        ipackets: u64_at(IFMD_IPACKETS_OFF)?,
        opackets: u64_at(IFMD_OPACKETS_OFF)?,
        ierrors: u64_at(IFMD_IERRORS_OFF)?,
        oerrors: u64_at(IFMD_OERRORS_OFF)?,
        iqdrops: u64_at(IFMD_IQDROPS_OFF)?,
    })
}

/// Fetch one interface's `ifmibdata` directly by BSD interface index via
/// `IFMIB_IFDATA` (~23× faster than `NET_RT_IFLIST2`, with true 64-bit byte
/// counters and no address-list traversal).
pub fn if_mib_for(index: u32, buf: &mut [u8; IFMIB_SIZE]) -> Option<IfMibEntry<'_>> {
    let mut mib: [c_int; 6] = [libc::CTL_NET, PF_LINK, NETLINK_GENERIC, IFMIB_IFDATA, index as c_int, IFDATA_GENERAL];
    let mut len = buf.len();
    // SAFETY: buf is writable for IFMIB_SIZE bytes matching struct ifmibdata.
    let r = unsafe { libc::sysctl(mib.as_mut_ptr(), mib.len() as c_uint, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    if r != 0 || len < IFMIB_SIZE {
        return None;
    }
    parse_ifmib_record(&buf[..len])
}

/// Walk every interface's `ifmibdata` in one `IFMIB_IFALLDATA` sysctl call,
/// reusing `buf` across 60 s rescans.
pub fn for_each_if_mib(buf: &mut Vec<u8>, mut f: impl FnMut(IfMibEntry<'_>)) {
    let mut mib: [c_int; 6] = [libc::CTL_NET, PF_LINK, NETLINK_GENERIC, IFMIB_IFALLDATA, 0, IFDATA_GENERAL];
    if buf.len() < 32 * IFMIB_SIZE {
        buf.resize(32 * IFMIB_SIZE, 0);
    }
    for _ in 0..4 {
        let mut len = buf.len();
        // SAFETY: buf is writable for len bytes.
        let r = unsafe { libc::sysctl(mib.as_mut_ptr(), mib.len() as c_uint, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
        if r == 0 {
            for rec in buf[..len.min(buf.len())].as_chunks::<IFMIB_SIZE>().0 {
                if let Some(e) = parse_ifmib_record(rec) {
                    f(e);
                }
            }
            return;
        }
        let mut need = 0usize;
        // SAFETY: null oldp queries the required buffer size.
        if unsafe { libc::sysctl(mib.as_mut_ptr(), mib.len() as c_uint, std::ptr::null_mut(), &mut need, std::ptr::null_mut(), 0) } != 0 || need == 0 {
            return;
        }
        let next = (need + 8 * IFMIB_SIZE).max(buf.len() * 2);
        buf.resize(next, 0);
    }
}

/// Resolve an interface name (<= 15 bytes) to its BSD interface index without
/// heap allocation.
pub fn name_to_index(name: &[u8]) -> Option<u32> {
    if name.is_empty() || name.len() >= IFMD_NAME_LEN || name.contains(&0) {
        return None;
    }
    let mut cbuf = [0 as c_char; IFMD_NAME_LEN];
    for (dst, &b) in cbuf.iter_mut().zip(name) {
        *dst = b as c_char;
    }
    // SAFETY: cbuf is NUL-terminated.
    let idx = unsafe { libc::if_nametoindex(cbuf.as_ptr()) };
    (idx != 0).then_some(idx)
}

/// sysctlbyname into `buf`; the length written.
pub(super) fn sysctl_raw(name: &CStr, buf: *mut c_void, cap: usize) -> Option<usize> {
    let mut len = cap;
    // SAFETY: buf is valid for cap bytes.
    let r = unsafe { libc::sysctlbyname(name.as_ptr(), buf, &mut len, std::ptr::null_mut(), 0) };
    (r == 0).then_some(len)
}

/// sysctlbyname for a plain integer value (or struct).
pub fn sysctl_int<T: Copy + Default>(name: &CStr) -> Option<T> {
    let mut v = T::default();
    sysctl_raw(name, &mut v as *mut T as *mut c_void, std::mem::size_of::<T>())?;
    Some(v)
}

pub fn sysctl_str(name: &CStr) -> Option<String> {
    let mut buf = [0u8; 128];
    let len = sysctl_raw(name, buf.as_mut_ptr() as *mut c_void, buf.len())?.min(buf.len());
    if len == 0 {
        return None;
    }
    let n = buf[..len].iter().position(|&b| b == 0).unwrap_or(len);
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// Kernel TCP statistics (`net.inet.tcp.stats` + `net.inet.tcp.pcblist`).
/// On macOS 15+/26+/27+ unprivileged processes get zeroed counters / empty
/// pcblist, so `macos-helper` (`T` query, running as root) reads this directly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpStats {
    pub estab: u64,
    pub retrans: u64,
    pub active: u64,
    pub passive: u64,
}

/// Parse `net.inet.tcp.stats` (`struct tcpstat`, 912 bytes on arm64/x86_64):
/// `tcps_connattempt` @ 0, `tcps_accepts` @ 4, `tcps_sndrexmitpack` @ 72.
pub fn parse_tcpstat_bytes(buf: &[u8]) -> Option<(u64, u64, u64)> {
    if buf.len() < 76 {
        return None;
    }
    let u32_at = |off: usize| Some(u32::from_le_bytes(buf[off..off + 4].try_into().ok()?) as u64);
    Some((u32_at(72)?, u32_at(0)?, u32_at(4)?))
}

/// Count `TCPS_ESTABLISHED` (`t_state == 4` at offset 244 of `struct xtcpcb`,
/// 524 bytes) entries in a `net.inet.tcp.pcblist` buffer.
pub fn parse_pcblist_established(buf: &[u8]) -> Option<u64> {
    const XINPGEN_SIZE: usize = 24;
    const XTCPCB_SIZE: usize = 524;
    const T_STATE_OFF: usize = 244;
    const TCPS_ESTABLISHED: i32 = 4;
    if buf.len() <= 2 * XINPGEN_SIZE {
        return None;
    }
    let mut off = u32::from_le_bytes(buf[0..4].try_into().ok()?) as usize;
    if off < XINPGEN_SIZE || off >= buf.len() {
        return None;
    }
    let mut total = 0u64;
    let mut estab = 0u64;
    while off + XINPGEN_SIZE <= buf.len() {
        let len = u32::from_le_bytes(buf[off..off + 4].try_into().ok()?) as usize;
        if len <= XINPGEN_SIZE || off + len > buf.len() {
            break;
        }
        if len >= XTCPCB_SIZE {
            total += 1;
            let state = i32::from_le_bytes(buf[off + T_STATE_OFF..off + T_STATE_OFF + 4].try_into().ok()?);
            if state == TCPS_ESTABLISHED {
                estab += 1;
            }
        }
        off += len;
    }
    (total > 0).then_some(estab)
}

/// Read live macOS TCP counters (`estab`, `retrans`, `active`, `passive`).
/// Returns `None` when the kernel redacts both `tcp.stats` and `pcblist`
/// (unprivileged caller on modern macOS).
pub fn read_tcp_stats() -> Option<TcpStats> {
    let mut ts_buf = [0u8; 1024];
    let ts_len = sysctl_raw(c"net.inet.tcp.stats", ts_buf.as_mut_ptr().cast(), ts_buf.len()).unwrap_or(0);
    let (retrans, active, passive) = parse_tcpstat_bytes(&ts_buf[..ts_len]).unwrap_or((0, 0, 0));

    let mut need = 0usize;
    let mut estab = None;
    for _ in 0..4 {
        // SAFETY: null oldp queries required pcblist size.
        if unsafe { libc::sysctlbyname(c"net.inet.tcp.pcblist".as_ptr(), std::ptr::null_mut(), &mut need, std::ptr::null_mut(), 0) } != 0
            || need < 48
            || need >= 16 * 1024 * 1024
        {
            break;
        }
        if need == 48 {
            estab = Some(0);
            break;
        }
        let mut pbuf = vec![0u8; need + 65536];
        let mut cap = pbuf.len();
        // SAFETY: pbuf is writable for cap bytes.
        let r = unsafe { libc::sysctlbyname(c"net.inet.tcp.pcblist".as_ptr(), pbuf.as_mut_ptr().cast(), &mut cap, std::ptr::null_mut(), 0) };
        if r == 0 {
            let slice = &pbuf[..cap.min(pbuf.len())];
            estab = if slice.len() == 48 { Some(0) } else { parse_pcblist_established(slice) };
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
            break;
        }
    }
    // On modern macOS, unprivileged callers get redacted all-zero tcp.stats
    // even when pcblist returns their own sockets; require non-zero tcp.stats
    // counters so we never seed a zero baseline before the root helper answers.
    if retrans == 0 && active == 0 && passive == 0 {
        return None;
    }
    let estab = estab?;
    Some(TcpStats { estab, retrans, active, passive })
}

/// Read Bluetooth / Apple wireless HID peripheral batteries (Magic Keyboard,
/// Magic Trackpad, Magic Mouse, etc.) via unprivileged IORegistry
/// `AppleDeviceManagementHIDEventService` (`Product` + `BatteryPercent`).
pub fn read_bt_batteries() -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = Vec::new();
    let mut iter: io_object_t = 0;
    // SAFETY: literal class name; matching dict consumed; iter is a valid out-pointer.
    if unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(c"AppleDeviceManagementHIDEventService".as_ptr()), &mut iter) } != 0 {
        return out;
    }
    let k_prod = cfstr("Product");
    let k_pct = cfstr("BatteryPercent");
    let mut buf = [0u8; 256];
    loop {
        let obj = IOIteratorNext(iter);
        if obj == 0 {
            break;
        }
        if let Some(pct) = io_property(obj, &k_pct).and_then(|p| to_i64(p.ptr())).filter(|&v| (0..=100).contains(&v))
            && let Some(prod) = io_property(obj, &k_prod)
        {
            let name = to_str(prod.ptr(), &mut buf).trim();
            if !name.is_empty() && !out.iter().any(|(s, _)| s == name) && out.len() < 16 {
                out.push((name.to_owned(), pct as f64));
            }
        }
        IOObjectRelease(obj);
    }
    IOObjectRelease(iter);
    out
}
