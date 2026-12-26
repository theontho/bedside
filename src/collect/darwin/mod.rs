//! macOS FFI: Mach host statistics, sysctl, libproc, notify, CoreFoundation and
//! IOKit (linked), plus private IOReport / IOHIDEventSystem / SystemConfiguration
//! symbols resolved with dlopen/dlsym at runtime (the SDK ships no stubs for
//! the private ones). Declarations are hand-written; no bindings crate.
#![allow(non_upper_case_globals, non_camel_case_types, clippy::upper_case_acronyms)]

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr::NonNull;

pub type kern_return_t = c_int;
pub type mach_port_t = c_uint;
pub type natural_t = c_uint;
pub type io_object_t = mach_port_t;
pub type CFTypeRef = *const c_void;
pub type CFIndex = isize;

pub const PROCESSOR_CPU_LOAD_INFO: c_int = 2;
pub const HOST_VM_INFO64: c_int = 4;
pub const UTF8: u32 = 0x0800_0100;
pub const kCFNumberSInt32Type: CFIndex = 3;
pub const kCFNumberSInt64Type: CFIndex = 4;

/// Opaque C object that is only ever used by address.
#[repr(C)]
pub struct Opaque {
    _p: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VmStats64 {
    pub free_count: natural_t,
    pub active_count: natural_t,
    pub inactive_count: natural_t,
    pub wire_count: natural_t,
    pub zero_fill_count: u64,
    pub reactivations: u64,
    pub pageins: u64,
    pub pageouts: u64,
    pub faults: u64,
    pub cow_faults: u64,
    pub lookups: u64,
    pub hits: u64,
    pub purges: u64,
    pub purgeable_count: natural_t,
    pub speculative_count: natural_t,
    pub decompressions: u64,
    pub compressions: u64,
    pub swapins: u64,
    pub swapouts: u64,
    pub compressor_page_count: natural_t,
    pub throttled_count: natural_t,
    pub external_page_count: natural_t,
    pub internal_page_count: natural_t,
    pub total_uncompressed_pages_in_compressor: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XswUsage {
    pub total: u64,
    pub avail: u64,
    pub used: u64,
    pub pagesize: u32,
    pub encrypted: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TimebaseInfo {
    pub numer: u32,
    pub denom: u32,
}

/// struct rusage_info_v6 (sys/resource.h): a 16-byte UUID, then u64 fields.
/// `f[k]` is the k-th u64: 0 user_time, 1 system_time (mach absolute units),
/// 7 phys_footprint, 8 proc_start_abstime, 16/17 diskio bytes read/written,
/// 31 billed_energy, 40 energy_nj. Sized past every SDK's v6 so a newer
/// kernel's longer struct never overruns it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RusageV6 {
    pub uuid: [u8; 16],
    pub f: [u64; 80],
}

/// struct proc_bsdshortinfo (PROC_PIDTBSDSHORTINFO = 13), 64 bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BsdShortInfo {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub status: u32,
    pub comm: [u8; 16],
    pub flags: u32,
    pub uid: u32,
    pub gid: u32,
    pub ruid: u32,
    pub rgid: u32,
    pub svuid: u32,
    pub svgid: u32,
    pub rfu: u32,
}

const _: () = assert!(std::mem::size_of::<BsdShortInfo>() == 64, "proc_bsdshortinfo must be 64 bytes");

/// Subset of `struct proc_taskinfo` (`PROC_PIDTASKINFO = 4`, 96 bytes):
/// `pti_csw` at offset 80 (`i32`) and `pti_threadnum` at offset 84 (`i32`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProcTaskInfo {
    pub _pad0: [u8; 80],
    pub pti_csw: i32,
    pub pti_threadnum: i32,
    pub _pad1: [u8; 8],
}

const _: () = assert!(std::mem::size_of::<ProcTaskInfo>() == 96, "proc_taskinfo must be 96 bytes");

/// Read `(threads, context_switches)` for a process via `PROC_PIDTASKINFO`.
pub fn read_task_info(pid: c_int) -> Option<(u32, u64)> {
    // SAFETY: ProcTaskInfo is plain old data.
    let mut ti: ProcTaskInfo = unsafe { std::mem::zeroed() };
    let sz = std::mem::size_of::<ProcTaskInfo>() as c_int;
    // SAFETY: ti is a 96-byte proc_taskinfo buffer.
    let n = unsafe { proc_pidinfo(pid, 4, 0, (&mut ti as *mut ProcTaskInfo).cast(), sz) };
    if n != sz || ti.pti_threadnum < 0 || ti.pti_csw < 0 {
        return None;
    }
    Some((ti.pti_threadnum as u32, ti.pti_csw as u64))
}

/// System-wide thread count from Mach `processor_set_statistics(PROCESSOR_SET_LOAD_INFO)`.
pub fn system_thread_count(host: mach_port_t) -> Option<u32> {
    let mut pset: mach_port_t = 0;
    // SAFETY: `host` is a live mach host port; `pset` is a valid out-pointer.
    if unsafe { processor_set_default(host, &mut pset) } != 0 || pset == 0 {
        return None;
    }
    // `struct processor_set_load_info`: [task_count, thread_count, load_average, mach_factor]
    let mut info = [0u32; 4];
    let mut count = info.len() as c_uint;
    // SAFETY: `info` has 4 u32 slots matching `PROCESSOR_SET_LOAD_INFO_COUNT` (4).
    let kr = unsafe { processor_set_statistics(pset, 4, info.as_mut_ptr().cast(), &mut count) };
    // SAFETY: release send right obtained from `processor_set_default`.
    unsafe { mach_port_deallocate(mach_task_self(), pset) };
    (kr == 0 && count >= 2 && info[1] > 0).then_some(info[1])
}

/// Every pid, in a buffer grown to what the kernel reports (plus slack for
/// processes started meanwhile; a full buffer is grown and asked again).
pub fn list_all_pids(buf: &mut Vec<c_int>) -> &[c_int] {
    loop {
        // SAFETY: a NULL buffer asks for the count only.
        let need = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        let want = need.max(64) as usize + 64;
        if buf.len() < want {
            buf.resize(want + want / 4, 0);
        }
        // SAFETY: buf holds buf.len() c_ints.
        let n = unsafe { proc_listallpids(buf.as_mut_ptr() as *mut c_void, (buf.len() * std::mem::size_of::<c_int>()) as c_int) };
        if n <= 0 {
            return &[];
        }
        let k = n as usize;
        if k < buf.len() {
            return &buf[..k];
        }
        let l = buf.len() * 2;
        buf.resize(l, 0);
    }
}

// Functions without pointer arguments are declared `safe`.
unsafe extern "C" {
    pub safe fn mach_host_self() -> mach_port_t;
    pub safe fn mach_task_self() -> mach_port_t;
    pub fn host_processor_info(host: mach_port_t, flavor: c_int, out_count: *mut natural_t, info: *mut *mut c_int, info_count: *mut c_uint) -> kern_return_t;
    pub fn host_statistics64(host: mach_port_t, flavor: c_int, info: *mut c_void, count: *mut c_uint) -> kern_return_t;
    pub fn processor_set_default(host: mach_port_t, default_set: *mut mach_port_t) -> kern_return_t;
    pub fn processor_set_statistics(pset: mach_port_t, flavor: c_int, info: *mut c_void, count: *mut c_uint) -> kern_return_t;
    pub fn vm_deallocate(task: mach_port_t, addr: usize, size: usize) -> kern_return_t;
    pub fn proc_listallpids(buf: *mut c_void, size: c_int) -> c_int;
    pub fn proc_name(pid: c_int, buf: *mut c_void, size: u32) -> c_int;
    pub fn proc_pid_rusage(pid: c_int, flavor: c_int, buf: *mut RusageV6) -> c_int;
    pub fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buf: *mut c_void, size: c_int) -> c_int;
    pub fn mach_timebase_info(info: *mut TimebaseInfo) -> kern_return_t;
    pub fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) -> kern_return_t;
    pub fn notify_register_check(name: *const c_char, token: *mut c_int) -> u32;
    pub fn notify_check(token: c_int, check: *mut c_int) -> u32;
    pub fn notify_get_state(token: c_int, state: *mut u64) -> u32;
    pub fn notify_cancel(token: c_int) -> u32;
    pub fn sysctlnametomib(name: *const c_char, mibp: *mut c_int, sizep: *mut usize) -> c_int;
}

/// A process's name (empty when it is gone); `proc_name` works for every
/// user's processes.
pub fn name_of(pid: c_int, buf: &mut [u8; 64]) -> &[u8] {
    // SAFETY: buf is writable for its length.
    let k = unsafe { proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    &buf[..k.max(0) as usize]
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    pub fn CFGetTypeID(cf: CFTypeRef) -> usize;
    pub safe fn CFStringGetTypeID() -> usize;
    pub safe fn CFNumberGetTypeID() -> usize;
    pub safe fn CFDictionaryGetTypeID() -> usize;
    pub safe fn CFBooleanGetTypeID() -> usize;
    pub safe fn CFDataGetTypeID() -> usize;
    pub fn CFDataGetLength(d: CFTypeRef) -> CFIndex;
    pub fn CFDataGetBytePtr(d: CFTypeRef) -> *const u8;
    pub fn CFBooleanGetValue(b: CFTypeRef) -> u8;
    pub fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, enc: u32) -> CFTypeRef;
    pub fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, size: CFIndex, enc: u32) -> u8;
    pub fn CFUUIDGetConstantUUIDWithBytes(
        alloc: *const c_void,
        b0: u8,
        b1: u8,
        b2: u8,
        b3: u8,
        b4: u8,
        b5: u8,
        b6: u8,
        b7: u8,
        b8: u8,
        b9: u8,
        b10: u8,
        b11: u8,
        b12: u8,
        b13: u8,
        b14: u8,
        b15: u8,
    ) -> CFTypeRef;
    pub fn CFUUIDGetUUIDBytes(uuid: CFTypeRef) -> CFUUIDBytes;
    pub fn CFDictionaryGetValue(d: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    pub fn CFDictionaryGetCount(d: CFTypeRef) -> CFIndex;
    pub fn CFDictionaryGetKeysAndValues(d: CFTypeRef, keys: *mut CFTypeRef, values: *mut CFTypeRef);
    pub fn CFDictionaryCreateMutableCopy(alloc: *const c_void, cap: CFIndex, d: CFTypeRef) -> CFTypeRef;
    pub fn CFDictionaryCreateMutable(alloc: *const c_void, cap: CFIndex, kcb: *const Opaque, vcb: *const Opaque) -> CFTypeRef;
    pub fn CFDictionarySetValue(d: CFTypeRef, key: CFTypeRef, value: CFTypeRef);
    pub fn CFArrayCreateMutable(alloc: *const c_void, cap: CFIndex, cb: *const Opaque) -> CFTypeRef;
    pub fn CFArrayAppendValue(a: CFTypeRef, v: CFTypeRef);
    pub fn CFArrayGetCount(a: CFTypeRef) -> CFIndex;
    pub fn CFArrayGetValueAtIndex(a: CFTypeRef, i: CFIndex) -> CFTypeRef;
    pub fn CFNumberCreate(alloc: *const c_void, ty: CFIndex, v: *const c_void) -> CFTypeRef;
    pub fn CFNumberGetValue(n: CFTypeRef, ty: CFIndex, v: *mut c_void) -> u8;
    pub fn CFPreferencesCopyValue(key: CFTypeRef, app: CFTypeRef, user: CFTypeRef, host: CFTypeRef) -> CFTypeRef;
    pub static kCFPreferencesAnyApplication: CFTypeRef;
    pub static kCFPreferencesCurrentUser: CFTypeRef;
    pub static kCFPreferencesAnyHost: CFTypeRef;
    pub static kCFTypeArrayCallBacks: Opaque;
    pub static kCFTypeDictionaryKeyCallBacks: Opaque;
    pub static kCFTypeDictionaryValueCallBacks: Opaque;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    pub fn IOServiceMatching(name: *const c_char) -> CFTypeRef;
    pub fn IOServiceNameMatching(name: *const c_char) -> CFTypeRef;
    /// Consumes `matching`.
    pub fn IOServiceGetMatchingService(main: mach_port_t, matching: CFTypeRef) -> io_object_t;
    /// Consumes `matching`.
    pub fn IOServiceGetMatchingServices(main: mach_port_t, matching: CFTypeRef, it: *mut io_object_t) -> kern_return_t;
    pub fn IOBSDNameMatching(main: mach_port_t, options: u32, bsd_name: *const c_char) -> CFTypeRef;
    pub fn IORegistryEntryCreateIterator(entry: io_object_t, plane: *const c_char, options: u32, it: *mut io_object_t) -> kern_return_t;
    pub safe fn IOIteratorNext(it: io_object_t) -> io_object_t;
    pub safe fn IOObjectRelease(o: io_object_t) -> kern_return_t;
    /// Nonzero when both refer to the same kernel object.
    pub safe fn IOObjectIsEqualTo(a: io_object_t, b: io_object_t) -> c_int;
    pub fn IORegistryEntryCreateCFProperty(e: io_object_t, key: CFTypeRef, alloc: *const c_void, opts: u32) -> CFTypeRef;
    pub fn IORegistryEntryCreateCFProperties(e: io_object_t, props: *mut CFTypeRef, alloc: *const c_void, opts: u32) -> kern_return_t;
    pub fn IORegistryEntrySearchCFProperty(e: io_object_t, plane: *const c_char, key: CFTypeRef, alloc: *const c_void, opts: u32) -> CFTypeRef;
    pub fn IORegistryEntryGetChildEntry(e: io_object_t, plane: *const c_char, child: *mut io_object_t) -> kern_return_t;
    pub fn IORegistryEntryGetChildIterator(e: io_object_t, plane: *const c_char, it: *mut io_object_t) -> kern_return_t;
    /// CFDictionary of pid (CFNumber) -> CFArray of assertion dictionaries (+1).
    pub fn IOPMCopyAssertionsByProcess(out: *mut CFTypeRef) -> kern_return_t;
    pub fn IORegistryEntryGetName(e: io_object_t, name: *mut c_char) -> kern_return_t;
    pub fn IOServiceOpen(svc: io_object_t, task: mach_port_t, ty: u32, conn: *mut io_object_t) -> kern_return_t;
    pub safe fn IOServiceClose(conn: io_object_t) -> kern_return_t;
    pub fn IOConnectCallStructMethod(
        conn: io_object_t,
        sel: u32,
        input: *const c_void,
        in_size: usize,
        output: *mut c_void,
        out_size: *mut usize,
    ) -> kern_return_t;
    pub fn IOCreatePlugInInterfaceForService(
        service: io_object_t,
        plugin_type: CFTypeRef,
        interface_type: CFTypeRef,
        the_interface: *mut *mut *mut IOCFPlugInInterface,
        the_score: *mut i32,
    ) -> kern_return_t;
    pub fn IODestroyPlugInInterface(interface: *mut *mut IOCFPlugInInterface) -> kern_return_t;
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CFUUIDBytes {
    pub bytes: [u8; 16],
}

#[repr(C)]
pub struct IOCFPlugInInterface {
    pub _reserved: *mut c_void,
    pub query_interface: unsafe extern "C" fn(*mut c_void, CFUUIDBytes, *mut *mut c_void) -> i32,
    pub add_ref: unsafe extern "C" fn(*mut c_void) -> u32,
    pub release: unsafe extern "C" fn(*mut c_void) -> u32,
    pub version: u16,
    pub revision: u16,
}

#[repr(C)]
pub struct IONVMeSMARTInterface {
    pub _reserved: *mut c_void,
    pub query_interface: unsafe extern "C" fn(*mut c_void, CFUUIDBytes, *mut *mut c_void) -> i32,
    pub add_ref: unsafe extern "C" fn(*mut c_void) -> u32,
    pub release: unsafe extern "C" fn(*mut c_void) -> u32,
    pub version: u16,
    pub revision: u16,
    pub smart_read_data: unsafe extern "C" fn(*mut c_void, *mut [u8; 512]) -> kern_return_t,
}

/// Resolve a macOS BSD disk/container name (such as APFS container `disk3` or
/// partition `disk4s1`) to its backing physical whole-disk BSD names (such as
/// `["disk0"]`, or multiple disks for a multi-store APFS container) by walking
/// ancestor `IOMedia` entries with `Whole = true` in IOKit's `IOService` plane.
pub fn physical_whole_disks(bsd_name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(c_name) = CString::new(bsd_name) else { return out };
    // SAFETY: `c_name` is NUL-terminated; `IOServiceGetMatchingService` consumes the dict.
    let matching = unsafe { IOBSDNameMatching(0, 0, c_name.as_ptr()) };
    if matching.is_null() {
        return out;
    }
    // SAFETY: `matching` is a non-null matching dictionary (+1, consumed).
    let svc = unsafe { IOServiceGetMatchingService(0, matching) };
    if svc == 0 {
        return out;
    }
    let k_bsd = CfStr::new("BSD Name");
    let k_whole = CfStr::new("Whole");
    let mut parents: io_object_t = 0;
    // kIORegistryIterateRecursively (1) | kIORegistryIterateParents (2) = 3
    // SAFETY: `svc` is live, plane is static NUL-terminated, `parents` is out-pointer.
    if unsafe { IORegistryEntryCreateIterator(svc, c"IOService".as_ptr(), 3, &mut parents) } == 0 && parents != 0 {
        loop {
            let obj = IOIteratorNext(parents);
            if obj == 0 {
                break;
            }
            // SAFETY: `obj` is live; `k_whole`/`k_bsd` are valid CFStrings.
            let whole = unsafe { IORegistryEntryCreateCFProperty(obj, k_whole.ptr(), std::ptr::null(), 0) };
            let is_whole = !whole.is_null() && unsafe { CFGetTypeID(whole) == CFBooleanGetTypeID() && CFBooleanGetValue(whole) != 0 };
            if !whole.is_null() {
                // SAFETY: `whole` was retained by CreateCFProperty (+1).
                unsafe { CFRelease(whole) };
            }
            if is_whole {
                // SAFETY: `obj` is live and `k_bsd` is a valid CFString.
                let bsd = unsafe { IORegistryEntryCreateCFProperty(obj, k_bsd.ptr(), std::ptr::null(), 0) };
                if !bsd.is_null() {
                    let s = to_string(bsd);
                    // SAFETY: `bsd` was retained by CreateCFProperty (+1).
                    unsafe { CFRelease(bsd) };
                    if s.starts_with("disk") && s[4..].bytes().all(|b| b.is_ascii_digit()) && !out.contains(&s) {
                        out.push(s);
                    }
                }
            }
            IOObjectRelease(obj);
            if out.len() >= 16 {
                break;
            }
        }
        IOObjectRelease(parents);
    }
    IOObjectRelease(svc);
    out
}

/// Read NVMe SMART / Health Information (Log Page `0x02`) from all internal
/// NVMe block devices via IOKit `NVMeSMARTLib.plugin` (no root required).
pub fn read_nvme_smart() -> Vec<super::smart_raw::SmartHealth> {
    let mut out = Vec::new();
    let mut iter: io_object_t = 0;
    // SAFETY: literal class name; matching dict consumed; iter is a valid out-pointer.
    if unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(c"IOBlockStorageDevice".as_ptr()), &mut iter) } != 0 {
        return out;
    }
    let k_capable = CfStr::new("NVMe SMART Capable");
    let k_bsd = CfStr::new("BSD Name");
    // SAFETY: constant UUID bytes from NVMeSMARTLibExternal.h and IOCFPlugIn.h.
    let (user_client_id, plugin_iid, smart_iid) = unsafe {
        (
            CFUUIDGetConstantUUIDWithBytes(std::ptr::null(), 0xAA, 0x0F, 0xA6, 0xF9, 0xC2, 0xD6, 0x45, 0x7F, 0xB1, 0x0B, 0x59, 0xA1, 0x32, 0x53, 0x29, 0x2F),
            CFUUIDGetConstantUUIDWithBytes(std::ptr::null(), 0xC2, 0x44, 0xE8, 0x58, 0x10, 0x9C, 0x11, 0xD4, 0x91, 0xD4, 0x00, 0x50, 0xE4, 0xC6, 0x42, 0x6F),
            CFUUIDGetConstantUUIDWithBytes(std::ptr::null(), 0xCC, 0xD1, 0xDB, 0x19, 0xFD, 0x9A, 0x4D, 0xAF, 0xBF, 0x95, 0x12, 0x45, 0x4B, 0x23, 0x0A, 0xB6),
        )
    };
    let mut idx = 0usize;
    loop {
        let obj = IOIteratorNext(iter);
        if obj == 0 {
            break;
        }
        // SAFETY: `obj` is a live registry entry and `k_capable` is a CFString.
        let cap = unsafe { IORegistryEntryCreateCFProperty(obj, k_capable.ptr(), std::ptr::null(), 0) };
        let is_smart = !cap.is_null() && unsafe { CFGetTypeID(cap) == CFBooleanGetTypeID() && CFBooleanGetValue(cap) != 0 };
        if !cap.is_null() {
            // SAFETY: `cap` was created by IORegistryEntryCreateCFProperty (+1).
            unsafe { CFRelease(cap) };
        }
        if !is_smart {
            IOObjectRelease(obj);
            continue;
        }
        // SAFETY: `obj` is live and `k_bsd` is a CFString; opts=1 searches children for IOMedia.
        let bsd_ref = unsafe { IORegistryEntrySearchCFProperty(obj, c"IOService".as_ptr(), k_bsd.ptr(), std::ptr::null(), 1) };
        let dev = if !bsd_ref.is_null() {
            let s = to_string(bsd_ref);
            // SAFETY: `bsd_ref` was retained by SearchCFProperty (+1).
            unsafe { CFRelease(bsd_ref) };
            if s.is_empty() { format!("nvme{idx}") } else { s }
        } else {
            format!("nvme{idx}")
        };
        idx += 1;

        let mut plugin: *mut *mut IOCFPlugInInterface = std::ptr::null_mut();
        let mut score: i32 = 0;
        // SAFETY: valid UUIDs and out-pointers for IOCreatePlugInInterfaceForService.
        let kr = unsafe { IOCreatePlugInInterfaceForService(obj, user_client_id, plugin_iid, &mut plugin, &mut score) };
        if kr == 0 && !plugin.is_null() {
            let mut smart_raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: `plugin` is a valid COM interface pointer returned above.
            let hr = unsafe { ((*(*plugin)).query_interface)(plugin.cast(), CFUUIDGetUUIDBytes(smart_iid), &mut smart_raw) };
            if hr == 0 && !smart_raw.is_null() {
                let smart = smart_raw as *mut *mut IONVMeSMARTInterface;
                let mut log = [0u8; 512];
                // SAFETY: `smart` is a valid IONVMeSMARTInterface; `log` is 512 bytes.
                if unsafe { ((*(*smart)).smart_read_data)(smart.cast(), &mut log) } == 0 {
                    out.push(super::smart_raw::parse_nvme_smart_log(&dev, &log));
                }
                // SAFETY: balance QueryInterface's AddRef.
                unsafe { ((*(*smart)).release)(smart.cast()) };
            }
            // SAFETY: release plugin created by IOCreatePlugInInterfaceForService.
            unsafe { IODestroyPlugInInterface(plugin) };
        }
        IOObjectRelease(obj);
        if out.len() >= 32 {
            break;
        }
    }
    IOObjectRelease(iter);
    out
}

struct CfStr(CFTypeRef);
impl CfStr {
    fn new(s: &str) -> Self {
        let Ok(c) = CString::new(s) else { return CfStr(std::ptr::null()) };
        // SAFETY: `c` is NUL-terminated UTF-8.
        CfStr(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) })
    }
    fn ptr(&self) -> CFTypeRef {
        self.0
    }
}
impl Drop for CfStr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created by CFStringCreateWithCString (+1).
            unsafe { CFRelease(self.0) };
        }
    }
}

// ---------------------------------------------------------------- SMC
// AppleSMC user client (no root needed), as used by macmon: open the
// "AppleSMCKeysEndpoint" service and call selector 2 with SMCKeyData_t.

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SmcKeyData {
    pub key: u32,
    /// major, minor, build, reserved, u16 release, 2 pad
    pub vers: [u8; 8],
    pub plimit: [u8; 16],
    pub info_size: u32,
    pub info_type: u32,
    pub info_attr: u8,
    pub _pad0: [u8; 3],
    pub result: u8,
    pub status: u8,
    pub data8: u8,
    pub _pad1: u8,
    pub data32: u32,
    pub bytes: [u8; 32],
}

const _: () = assert!(std::mem::size_of::<SmcKeyData>() == 80, "SMCKeyData_t must be 80 bytes");

pub const fn fourcc(k: [u8; 4]) -> u32 {
    (k[0] as u32) << 24 | (k[1] as u32) << 16 | (k[2] as u32) << 8 | k[3] as u32
}

/// An open AppleSMC user client, closed on Drop.
pub struct Smc {
    conn: io_object_t,
}

impl Smc {
    pub fn open() -> Option<Smc> {
        let mut it: io_object_t = 0;
        // SAFETY: literal class name; the matching dictionary is consumed by the call.
        if unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(c"AppleSMC".as_ptr()), &mut it) } != 0 {
            return None;
        }
        let mut found = None;
        loop {
            let o = IOIteratorNext(it);
            if o == 0 {
                break;
            }
            let mut nb = [0 as c_char; 128];
            // SAFETY: nb is the io_name_t (128 bytes) the call fills.
            let named = unsafe { IORegistryEntryGetName(o, nb.as_mut_ptr()) } == 0
                // SAFETY: IORegistryEntryGetName NUL-terminates nb.
                && unsafe { CStr::from_ptr(nb.as_ptr()) }.to_bytes() == b"AppleSMCKeysEndpoint";
            if named {
                let mut conn: io_object_t = 0;
                // SAFETY: o is a live service; conn is a valid out-pointer.
                if unsafe { IOServiceOpen(o, mach_task_self(), 0, &mut conn) } == 0 {
                    found = Some(Smc { conn });
                }
                IOObjectRelease(o);
                break;
            }
            IOObjectRelease(o);
        }
        IOObjectRelease(it);
        found
    }

    fn call(&self, input: &SmcKeyData) -> Option<SmcKeyData> {
        let mut out = SmcKeyData::default();
        let mut sz = std::mem::size_of::<SmcKeyData>();
        // SAFETY: both buffers are SMCKeyData_t-sized; selector 2 is the struct call.
        let r = unsafe {
            IOConnectCallStructMethod(
                self.conn,
                2,
                input as *const SmcKeyData as *const c_void,
                std::mem::size_of::<SmcKeyData>(),
                &mut out as *mut SmcKeyData as *mut c_void,
                &mut sz,
            )
        };
        (r == 0 && out.result == 0).then_some(out)
    }

    /// Key info (size, type) for `key`, or None if the key does not exist.
    pub fn key_info(&self, key: u32) -> Option<[u32; 2]> {
        let out = self.call(&SmcKeyData { key, data8: 9, ..Default::default() })?;
        Some([out.info_size, out.info_type])
    }

    /// The key at `index` (0 .. key_count), for enumeration.
    pub fn key_at(&self, index: u32) -> Option<u32> {
        let out = self.call(&SmcKeyData { data8: 8, data32: index, ..Default::default() })?;
        Some(out.key)
    }

    /// Number of keys ('#KEY', big-endian ui32).
    pub fn key_count(&self) -> u32 {
        let k = fourcc(*b"#KEY");
        let Some(b) = self.key_info(k).and_then(|inf| self.read_bytes(k, inf)) else { return 0 };
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }

    /// The raw value bytes of `key` (`info` from key_info).
    fn read_bytes(&self, key: u32, info: [u32; 2]) -> Option<[u8; 32]> {
        let out = self.call(&SmcKeyData { key, info_size: info[0], info_type: info[1], data8: 5, ..Default::default() })?;
        Some(out.bytes)
    }

    /// Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
    /// (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
    pub fn read_value(&self, key: u32, info: [u32; 2]) -> Option<f64> {
        if !Smc::numeric_type(info) {
            return None;
        }
        if info[1] == fourcc(*b"flt ") {
            return self.read_float(key, info).map(f64::from);
        }
        let b = self.read_bytes(key, info)?;
        match info[1] {
            t if t == fourcc(*b"sp78") => Some(i16::from_be_bytes([b[0], b[1]]) as f64 / 256.0),
            t if t == fourcc(*b"fpe2") => Some(u16::from_be_bytes([b[0], b[1]]) as f64 / 4.0),
            t if t == fourcc(*b"ui8 ") => Some(b[0] as f64),
            t if t == fourcc(*b"ui16") => Some(u16::from_be_bytes([b[0], b[1]]) as f64),
            t if t == fourcc(*b"ui32") => Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64),
            _ => None,
        }
    }

    pub fn numeric_type(info: [u32; 2]) -> bool {
        match info[1] {
            t if t == fourcc(*b"flt ") => info[0] == 4,
            t if t == fourcc(*b"sp78") || t == fourcc(*b"fpe2") || t == fourcc(*b"ui16") => info[0] == 2,
            t if t == fourcc(*b"ui8 ") => info[0] == 1,
            t if t == fourcc(*b"ui32") => info[0] == 4,
            _ => false,
        }
    }

    /// Read a 'flt ' key (little-endian f32). `info` comes from key_info.
    pub fn read_float(&self, key: u32, info: [u32; 2]) -> Option<f32> {
        if info[0] != 4 || info[1] != fourcc(*b"flt ") {
            return None;
        }
        let b = self.read_bytes(key, info)?;
        let v = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        v.is_finite().then_some(v)
    }
}

impl Drop for Smc {
    fn drop(&mut self) {
        IOServiceClose(self.conn);
    }
}

mod cf;
mod dlsym;

pub use cf::*;
pub use dlsym::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_nvme_smart_runs_and_returns_valid_data() {
        let items = read_nvme_smart();
        for item in &items {
            assert!(!item.dev.is_empty(), "device name should be non-empty");
            if let Some(spare) = item.avail_spare {
                assert!(spare <= 100, "avail_spare out of range: {spare}");
            }
            if let Some(t) = item.temp_c {
                assert!((-40..=150).contains(&t), "temp_c out of range: {t}");
            }
        }
    }

    #[test]
    fn corewlan_channel_cca_and_power_mode_formatting() {
        assert_eq!(format_corewlan_channel(153, 2, 3, 6), "5g153/80 ax");
        assert_eq!(format_corewlan_channel(153, 2, 3, 0), "5g153/80");
        assert_eq!(format_corewlan_channel(6, 1, 1, 4), "2g6/20 n");
        assert_eq!(format_corewlan_channel(37, 3, 4, 7), "6g37/160 be");
        assert_eq!(format_corewlan_channel(1, 3, 5, 0), "6g1/320");
        assert_eq!(format_corewlan_channel(36, 2, 0, 5), "5g36 ac");
        assert_eq!(format_corewlan_channel(0, 2, 3, 6), "");

        assert_eq!(parse_cca_channel_num("Channel CCA 153"), Some(153));
        assert_eq!(parse_cca_channel_num("Channel CCA   1"), Some(1));
        assert_eq!(parse_cca_channel_num("Channel CCA  36"), Some(36));
        assert_eq!(parse_cca_channel_num("Channel Noise 153"), None);
        assert_eq!(parse_cca_channel_num("Channel CCA 0"), None);

        assert_eq!(parse_power_mode(Some(0), None, None), Some("Automatic"));
        assert_eq!(parse_power_mode(Some(1), None, None), Some("Low Power"));
        assert_eq!(parse_power_mode(Some(0), Some(1), None), Some("High Power"));
        assert_eq!(parse_power_mode(None, None, Some(2)), Some("High Power"));
        assert_eq!(parse_power_mode(None, None, Some(1)), Some("Low Power"));
        assert_eq!(parse_power_mode(None, None, Some(0)), Some("Automatic"));
        assert_eq!(parse_power_mode(None, None, None), None);
        // macOS VMs (such as GitHub Actions macos-latest runners) may omit
        // power-management preferences; validate the returned label when present.
        if let Some(m) = read_power_mode(true) {
            assert!(matches!(m, "Low Power" | "Automatic" | "High Power"), "unexpected power mode: {m}");
        }
    }
}
