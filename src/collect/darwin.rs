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
        let c = CString::new(s).unwrap();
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

pub const fn fourcc(k: &[u8; 4]) -> u32 {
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
        let k = fourcc(b"#KEY");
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
        if info[1] == fourcc(b"flt ") {
            return self.read_float(key, info).map(f64::from);
        }
        let b = self.read_bytes(key, info)?;
        match info[1] {
            t if t == fourcc(b"sp78") => Some(i16::from_be_bytes([b[0], b[1]]) as f64 / 256.0),
            t if t == fourcc(b"fpe2") => Some(u16::from_be_bytes([b[0], b[1]]) as f64 / 4.0),
            t if t == fourcc(b"ui8 ") => Some(b[0] as f64),
            t if t == fourcc(b"ui16") => Some(u16::from_be_bytes([b[0], b[1]]) as f64),
            t if t == fourcc(b"ui32") => Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64),
            _ => None,
        }
    }

    pub fn numeric_type(info: [u32; 2]) -> bool {
        match info[1] {
            t if t == fourcc(b"flt ") => info[0] == 4,
            t if t == fourcc(b"sp78") || t == fourcc(b"fpe2") || t == fourcc(b"ui16") => info[0] == 2,
            t if t == fourcc(b"ui8 ") => info[0] == 1,
            t if t == fourcc(b"ui32") => info[0] == 4,
            _ => false,
        }
    }

    /// Read a 'flt ' key (little-endian f32). `info` comes from key_info.
    pub fn read_float(&self, key: u32, info: [u32; 2]) -> Option<f32> {
        if info[0] != 4 || info[1] != fourcc(b"flt ") {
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
    if a.is_null() {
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
    if a.is_null() {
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
    mib: [c_int; 8],
    len: c_uint,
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
const PF_LINK: c_int = 18;
const NETLINK_GENERIC: c_int = 0;
const IFMIB_IFDATA: c_int = 2;
const IFMIB_IFALLDATA: c_int = 3;
const IFDATA_GENERAL: c_int = 1;
const IFMD_NAME_LEN: usize = 16;
const IFMD_FLAGS_OFF: usize = 20;
const IFMD_IPACKETS_OFF: usize = 76;
const IFMD_IERRORS_OFF: usize = 84;
const IFMD_OPACKETS_OFF: usize = 92;
const IFMD_OERRORS_OFF: usize = 100;
const IFMD_IBYTES_OFF: usize = 116;
const IFMD_OBYTES_OFF: usize = 124;
const IFMD_IQDROPS_OFF: usize = 148;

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
fn sysctl_raw(name: &CStr, buf: *mut c_void, cap: usize) -> Option<usize> {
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
    // SAFETY: null oldp queries required pcblist size.
    if unsafe { libc::sysctlbyname(c"net.inet.tcp.pcblist".as_ptr(), std::ptr::null_mut(), &mut need, std::ptr::null_mut(), 0) } == 0
        && need > 48
        && need < 16 * 1024 * 1024
    {
        let mut pbuf = vec![0u8; need + 8192];
        let mut cap = pbuf.len();
        // SAFETY: pbuf is writable for cap bytes.
        if unsafe { libc::sysctlbyname(c"net.inet.tcp.pcblist".as_ptr(), pbuf.as_mut_ptr().cast(), &mut cap, std::ptr::null_mut(), 0) } == 0 {
            estab = parse_pcblist_established(&pbuf[..cap.min(pbuf.len())]);
        }
    }
    // On modern macOS, unprivileged callers get redacted all-zero tcp.stats
    // even when pcblist returns their own sockets; require non-zero tcp.stats
    // counters so we never seed a zero baseline before the root helper answers.
    if retrans == 0 && active == 0 && passive == 0 {
        return None;
    }
    Some(TcpStats { estab: estab.unwrap_or(0), retrans, active, passive })
}

/// Read Bluetooth / Apple wireless HID peripheral batteries (Magic Keyboard,
/// Magic Trackpad, Magic Mouse, etc.) via unprivileged IORegistry
/// `AppleDeviceManagementHIDEventService` (`Product` + `BatteryPercent`).
pub fn read_bt_batteries() -> Vec<(String, f64)> {
    let mut out = Vec::new();
    let mut iter: io_object_t = 0;
    // SAFETY: literal class name; matching dict consumed; iter is a valid out-pointer.
    if unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(c"AppleDeviceManagementHIDEventService".as_ptr()), &mut iter) } != 0 {
        return out;
    }
    let k_prod = cfstr("Product");
    let k_pct = cfstr("BatteryPercent");
    let mut seen: Vec<String> = Vec::new();
    loop {
        let obj = IOIteratorNext(iter);
        if obj == 0 {
            break;
        }
        if let Some(pct) = io_property(obj, &k_pct).and_then(|p| to_i64(p.ptr())).filter(|&v| (0..=100).contains(&v)) {
            let name = io_property(obj, &k_prod).map(|p| to_string(p.ptr())).unwrap_or_default();
            let name = name.trim().to_string();
            if !name.is_empty() && !seen.iter().any(|s| s == &name) && out.len() < 16 {
                seen.push(name.clone());
                out.push((name, pct as f64));
            }
        }
        IOObjectRelease(obj);
    }
    IOObjectRelease(iter);
    out
}

// ---------------------------------------------------------------- dlsym tables

fn dl_open(path: &CStr) -> Option<*mut c_void> {
    // SAFETY: valid path string; RTLD_LAZY.
    let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY) };
    (!h.is_null()).then_some(h)
}

use crate::sys::dlsym as dl_sym;

type D = CFTypeRef;

/// Private libIOReport.dylib (what powermetrics and macmon use).
#[derive(Clone, Copy)]
pub struct IOReport {
    pub copy_channels_in_group: unsafe extern "C" fn(D, D, u64, u64, u64) -> D,
    pub merge_channels: unsafe extern "C" fn(D, D, D),
    pub create_subscription: unsafe extern "C" fn(*const c_void, D, *mut D, u64, D) -> *const c_void,
    pub create_samples: unsafe extern "C" fn(*const c_void, D, D) -> D,
    pub create_samples_delta: unsafe extern "C" fn(D, D, D) -> D,
    pub channel_get_group: unsafe extern "C" fn(D) -> D,
    pub channel_get_sub_group: unsafe extern "C" fn(D) -> D,
    pub channel_get_channel_name: unsafe extern "C" fn(D) -> D,
    pub channel_get_unit_label: unsafe extern "C" fn(D) -> D,
    pub channel_get_format: unsafe extern "C" fn(D) -> i32,
    pub simple_get_integer_value: unsafe extern "C" fn(D, i32) -> i64,
    pub state_get_count: unsafe extern "C" fn(D) -> i32,
    pub state_get_name_for_index: unsafe extern "C" fn(D, i32) -> D,
    pub state_get_residency: unsafe extern "C" fn(D, i32) -> i64,
}

impl IOReport {
    pub fn load() -> Option<IOReport> {
        let h = dl_open(c"/usr/lib/libIOReport.dylib")?;
        // SAFETY: each type matches the (reverse-engineered, widely used) IOReport signature.
        unsafe {
            Some(IOReport {
                copy_channels_in_group: dl_sym(h, c"IOReportCopyChannelsInGroup")?,
                merge_channels: dl_sym(h, c"IOReportMergeChannels")?,
                create_subscription: dl_sym(h, c"IOReportCreateSubscription")?,
                create_samples: dl_sym(h, c"IOReportCreateSamples")?,
                create_samples_delta: dl_sym(h, c"IOReportCreateSamplesDelta")?,
                channel_get_group: dl_sym(h, c"IOReportChannelGetGroup")?,
                channel_get_sub_group: dl_sym(h, c"IOReportChannelGetSubGroup")?,
                channel_get_channel_name: dl_sym(h, c"IOReportChannelGetChannelName")?,
                channel_get_unit_label: dl_sym(h, c"IOReportChannelGetUnitLabel")?,
                channel_get_format: dl_sym(h, c"IOReportChannelGetFormat")?,
                simple_get_integer_value: dl_sym(h, c"IOReportSimpleGetIntegerValue")?,
                state_get_count: dl_sym(h, c"IOReportStateGetCount")?,
                state_get_name_for_index: dl_sym(h, c"IOReportStateGetNameForIndex")?,
                state_get_residency: dl_sym(h, c"IOReportStateGetResidency")?,
            })
        }
    }
}

/// Private IOHIDEventSystemClient API (temperature sensors without SMC or sudo).
#[derive(Clone, Copy)]
pub struct Hid {
    pub client_create: unsafe extern "C" fn(*const c_void) -> D,
    pub set_matching: unsafe extern "C" fn(D, D) -> c_int,
    pub copy_services: unsafe extern "C" fn(D) -> D,
    pub service_copy_property: unsafe extern "C" fn(D, D) -> D,
    pub service_copy_event: unsafe extern "C" fn(D, i64, i32, i64) -> D,
    pub event_get_float_value: unsafe extern "C" fn(D, i32) -> f64,
}

impl Hid {
    pub fn load() -> Option<Hid> {
        let h = dl_open(c"/System/Library/Frameworks/IOKit.framework/IOKit")?;
        // SAFETY: signatures as used by every IOHID temperature reader.
        unsafe {
            Some(Hid {
                client_create: dl_sym(h, c"IOHIDEventSystemClientCreate")?,
                set_matching: dl_sym(h, c"IOHIDEventSystemClientSetMatching")?,
                copy_services: dl_sym(h, c"IOHIDEventSystemClientCopyServices")?,
                service_copy_property: dl_sym(h, c"IOHIDServiceClientCopyProperty")?,
                service_copy_event: dl_sym(h, c"IOHIDServiceClientCopyEvent")?,
                event_get_float_value: dl_sym(h, c"IOHIDEventGetFloatValue")?,
            })
        }
    }
}

/// SystemConfiguration network interface kinds (public API, loaded lazily).
#[derive(Clone, Copy)]
pub struct Sc {
    pub copy_all: unsafe extern "C" fn() -> D,
    pub get_bsd_name: unsafe extern "C" fn(D) -> D,
    pub get_type: unsafe extern "C" fn(D) -> D,
}

impl Sc {
    pub fn load() -> Option<Sc> {
        let h = dl_open(c"/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration")?;
        // SAFETY: documented SCNetworkInterface signatures.
        unsafe {
            Some(Sc {
                copy_all: dl_sym(h, c"SCNetworkInterfaceCopyAll")?,
                get_bsd_name: dl_sym(h, c"SCNetworkInterfaceGetBSDName")?,
                get_type: dl_sym(h, c"SCNetworkInterfaceGetInterfaceType")?,
            })
        }
    }
}

/// Raw PHY fields returned by CoreWLAN `CWInterface` + `CWChannel`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CoreWlanPhy {
    pub power_on: bool,
    pub associated: bool,
    pub rssi: isize,
    pub noise: isize,
    pub tx_rate: f64,
    pub channel_num: isize,
    /// `CWChannelBand`: 1 = 2.4 GHz, 2 = 5 GHz, 3 = 6 GHz.
    pub channel_band: isize,
    /// `CWChannelWidth`: 1 = 20 MHz, 2 = 40 MHz, 3 = 80 MHz, 4 = 160 MHz, 5 = 320 MHz.
    pub channel_width: isize,
    /// `CWPHYMode`: 1 = 11a, 2 = 11b, 3 = 11g, 4 = 11n, 5 = 11ac, 6 = 11ax, 7 = 11be.
    pub phy_mode: isize,
}

/// Format CoreWLAN `CWChannel` + `CWPHYMode` into the compact channel tag
/// (e.g. `"5g153/80 ax"`, `"2g6/20"`).
pub fn format_corewlan_channel(num: isize, band: isize, width: isize, phy_mode: isize) -> String {
    if num <= 0 {
        return String::new();
    }
    let band_pfx = match band {
        1 => "2g",
        2 => "5g",
        3 => "6g",
        _ => "",
    };
    let width_mhz: Option<u32> = match width {
        1 => Some(20),
        2 => Some(40),
        3 => Some(80),
        4 => Some(160),
        5 => Some(320),
        _ => None,
    };
    let phy = match phy_mode {
        1 => " a",
        2 => " b",
        3 => " g",
        4 => " n",
        5 => " ac",
        6 => " ax",
        7 => " be",
        _ => "",
    };
    match width_mhz {
        Some(w) => format!("{band_pfx}{num}/{w}{phy}"),
        None => format!("{band_pfx}{num}{phy}"),
    }
}

/// Parse an IOReport `Channel / CCA Last Reported` channel name such as
/// `"Channel CCA 153"` or `"Channel CCA   1"` into its IEEE 802.11 channel number.
pub fn parse_cca_channel_num(name: &str) -> Option<i32> {
    let rest = name.trim().strip_prefix("Channel CCA")?.trim();
    let num: i32 = rest.parse().ok()?;
    (num > 0).then_some(num)
}

/// Persistent unprivileged IOReport reader for Wi-Fi channel busyness (CCA %,
/// `Channel / CCA Last Reported`). Intended to run on a background polling
/// thread (each sample talks to the WLAN driver, ~25–30 ms wall time).
pub struct WifiCcaReader {
    r: IOReport,
    sub: *const c_void,
    chans: Cf,
    _subbed: Option<Cf>,
    k_channels: Cf,
    items: Vec<CFTypeRef>,
}

// SAFETY: only used from the single background poller thread that owns it.
unsafe impl Send for WifiCcaReader {}

impl WifiCcaReader {
    pub fn open() -> Option<WifiCcaReader> {
        let r = IOReport::load()?;
        let g = cfstr("Channel");
        let sg = cfstr("CCA Last Reported");
        // SAFETY: CFString arguments; result is +1 (Copy rule).
        let ch0 = Cf::new(unsafe { (r.copy_channels_in_group)(g.ptr(), sg.ptr(), 0, 0, 0) })?;
        let k_channels = cfstr("IOReportChannels");
        let arr0 = dict_get(ch0.ptr(), &k_channels);
        if arr0.is_null() {
            return None;
        }
        // SAFETY: ch0 is a CFDictionary; result is +1.
        let ch = Cf::new(unsafe { CFDictionaryCreateMutableCopy(std::ptr::null(), 0, ch0.ptr()) })?;
        let mut subbed: CFTypeRef = std::ptr::null();
        // SAFETY: ch is a channel dictionary; subbed is a valid out-pointer (+1 on success).
        let sub = unsafe { (r.create_subscription)(std::ptr::null(), ch.ptr(), &mut subbed, 0, std::ptr::null()) };
        let _subbed = Cf::new(subbed);
        if sub.is_null() {
            return None;
        }
        Some(WifiCcaReader { r, sub, chans: ch, _subbed, k_channels, items: Vec::new() })
    }

    /// Read the last reported CCA % (0..=100) for `channel_num`.
    pub fn read_cca(&mut self, channel_num: i32) -> Option<i32> {
        if channel_num <= 0 {
            return None;
        }
        // SAFETY: sub and chans came from a successful IOReportCreateSubscription; result is +1.
        let sample = Cf::new(unsafe { (self.r.create_samples)(self.sub, self.chans.ptr(), std::ptr::null()) })?;
        array_items_into(dict_get(sample.ptr(), &self.k_channels), &mut self.items);
        let mut buf = [0u8; 256];
        for &it in &self.items {
            // SAFETY: `it` is a channel dictionary from `sample`.
            let name = to_str(unsafe { (self.r.channel_get_channel_name)(it) }, &mut buf);
            if parse_cca_channel_num(name) == Some(channel_num) {
                // kIOReportFormatSimple = 1
                // SAFETY: `it` is a channel dictionary from `sample`.
                if unsafe { (self.r.channel_get_format)(it) } == 1 {
                    // SAFETY: format 1 is simple integer.
                    let v = unsafe { (self.r.simple_get_integer_value)(it, 0) };
                    return (0..=100).contains(&v).then_some(v as i32);
                }
            }
        }
        None
    }
}

/// Map macOS PowerManagement preference values (`LowPowerMode`, `HighPowerMode`,
/// `PowerMode`) to a human-readable Power Mode label matching Windows sensors.
pub fn parse_power_mode(low_power: Option<i64>, high_power: Option<i64>, power_mode: Option<i64>) -> Option<&'static str> {
    if high_power.is_some_and(|v| v != 0) || power_mode == Some(2) {
        Some("High Power")
    } else if low_power.is_some_and(|v| v != 0) || power_mode == Some(1) {
        Some("Low Power")
    } else if low_power.is_some() || high_power.is_some() || power_mode.is_some() {
        Some("Automatic")
    } else {
        None
    }
}

/// Read the active macOS Power Mode (`"Low Power"`, `"Automatic"`, or
/// `"High Power"`) from IOKit `IOPMCopyActivePMPreferences` without sudo or
/// subprocesses. `on_ac` selects `"AC Power"` vs `"Battery Power"` (desktop
/// Macs with `on_ac = true` use `"AC Power"`).
pub fn read_power_mode(on_ac: bool) -> Option<&'static str> {
    use std::sync::OnceLock;
    static FN: OnceLock<Option<unsafe extern "C" fn() -> CFTypeRef>> = OnceLock::new();
    let copy_prefs = (*FN.get_or_init(|| {
        let h = dl_open(c"/System/Library/Frameworks/IOKit.framework/IOKit")?;
        // SAFETY: `IOPMCopyActivePMPreferences` takes no args and returns a +1 CFDictionaryRef.
        unsafe { dl_sym(h, c"IOPMCopyActivePMPreferences") }
    }))?;
    // SAFETY: returns a +1 CFDictionaryRef or NULL.
    let prefs = Cf::new(unsafe { copy_prefs() })?;
    let k_src = cfstr(if on_ac { "AC Power" } else { "Battery Power" });
    let src = dict_get(prefs.ptr(), &k_src);
    if src.is_null() {
        return None;
    }
    let k_low = cfstr("LowPowerMode");
    let k_high = cfstr("HighPowerMode");
    let k_mode = cfstr("PowerMode");
    parse_power_mode(dict_i64(src, &k_low), dict_i64(src, &k_high), dict_i64(src, &k_mode))
}

/// Public CoreWLAN.framework Wi-Fi PHY statistics loaded dynamically via the
/// Objective-C runtime (no sudo, no Location Services, no subprocesses).
#[derive(Clone, Copy)]
pub struct CoreWlan {
    cls: *mut c_void,
    sel_shared: *mut c_void,
    sel_interface: *mut c_void,
    sel_power_on: *mut c_void,
    sel_wlan_channel: *mut c_void,
    sel_ch_num: *mut c_void,
    sel_ch_band: *mut c_void,
    sel_ch_width: *mut c_void,
    sel_phy_mode: *mut c_void,
    sel_rssi: *mut c_void,
    sel_noise: *mut c_void,
    sel_tx_rate: *mut c_void,
    msg_id: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void,
    msg_bool: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u8,
    msg_isize: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize,
    msg_f64: unsafe extern "C" fn(*mut c_void, *mut c_void) -> f64,
    pool_push: unsafe extern "C" fn() -> *mut c_void,
    pool_pop: unsafe extern "C" fn(*mut c_void),
}

impl CoreWlan {
    pub fn load() -> Option<CoreWlan> {
        let _cw = dl_open(c"/System/Library/Frameworks/CoreWLAN.framework/CoreWLAN")?;
        let objc = dl_open(c"/usr/lib/libobjc.A.dylib")?;
        // SAFETY: standard libobjc runtime entry points on 64-bit macOS
        // (arm64 and x86_64 both dispatch id/BOOL/NSInteger/double through
        // objc_msgSend).
        unsafe {
            let get_class: unsafe extern "C" fn(*const c_char) -> *mut c_void = dl_sym(objc, c"objc_getClass")?;
            let reg_sel: unsafe extern "C" fn(*const c_char) -> *mut c_void = dl_sym(objc, c"sel_registerName")?;
            let cls = get_class(c"CWWiFiClient".as_ptr());
            if cls.is_null() {
                return None;
            }
            Some(CoreWlan {
                cls,
                sel_shared: reg_sel(c"sharedWiFiClient".as_ptr()),
                sel_interface: reg_sel(c"interface".as_ptr()),
                sel_power_on: reg_sel(c"powerOn".as_ptr()),
                sel_wlan_channel: reg_sel(c"wlanChannel".as_ptr()),
                sel_ch_num: reg_sel(c"channelNumber".as_ptr()),
                sel_ch_band: reg_sel(c"channelBand".as_ptr()),
                sel_ch_width: reg_sel(c"channelWidth".as_ptr()),
                sel_phy_mode: reg_sel(c"activePHYMode".as_ptr()),
                sel_rssi: reg_sel(c"rssiValue".as_ptr()),
                sel_noise: reg_sel(c"noiseMeasurement".as_ptr()),
                sel_tx_rate: reg_sel(c"transmitRate".as_ptr()),
                msg_id: dl_sym(objc, c"objc_msgSend")?,
                msg_bool: dl_sym(objc, c"objc_msgSend")?,
                msg_isize: dl_sym(objc, c"objc_msgSend")?,
                msg_f64: dl_sym(objc, c"objc_msgSend")?,
                pool_push: dl_sym(objc, c"objc_autoreleasePoolPush")?,
                pool_pop: dl_sym(objc, c"objc_autoreleasePoolPop")?,
            })
        }
    }

    /// Read PHY stats and channel metadata from the default `CWInterface`
    /// (`None` when no Wi-Fi interface exists).
    pub fn read_phy(&self) -> Option<CoreWlanPhy> {
        struct PoolGuard {
            pool: *mut c_void,
            pop: unsafe extern "C" fn(*mut c_void),
        }
        impl Drop for PoolGuard {
            fn drop(&mut self) {
                // SAFETY: pool came from objc_autoreleasePoolPush on this thread.
                unsafe { (self.pop)(self.pool) };
            }
        }
        // SAFETY: autorelease pool covers all autoreleased ObjC objects; all
        // selectors match documented CWWiFiClient / CWInterface / CWChannel methods.
        unsafe {
            let _guard = PoolGuard { pool: (self.pool_push)(), pop: self.pool_pop };
            let client = (self.msg_id)(self.cls, self.sel_shared);
            if client.is_null() {
                return None;
            }
            let iface = (self.msg_id)(client, self.sel_interface);
            if iface.is_null() {
                return None;
            }
            let power_on = (self.msg_bool)(iface, self.sel_power_on) != 0;
            if !power_on {
                return Some(CoreWlanPhy::default());
            }
            let ch = (self.msg_id)(iface, self.sel_wlan_channel);
            if ch.is_null() {
                return Some(CoreWlanPhy { power_on: true, ..Default::default() });
            }
            let rssi = (self.msg_isize)(iface, self.sel_rssi);
            let noise = (self.msg_isize)(iface, self.sel_noise);
            let tx_rate = (self.msg_f64)(iface, self.sel_tx_rate);
            let channel_num = (self.msg_isize)(ch, self.sel_ch_num);
            let channel_band = (self.msg_isize)(ch, self.sel_ch_band);
            let channel_width = (self.msg_isize)(ch, self.sel_ch_width);
            let phy_mode = (self.msg_isize)(iface, self.sel_phy_mode);
            Some(CoreWlanPhy { power_on: true, associated: true, rssi, noise, tx_rate, channel_num, channel_band, channel_width, phy_mode })
        }
    }
}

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
