//! The only PawnIO caller. No paths, addresses or function names from clients.
//! Reviewed upstream versions and hardware exclusions: docs/WINDOWS-RING0.md.
use super::power::{self, Cache, Counter, Cpu, Energy, State};
use crate::win::{self, Handle, ffi::*};
use std::arch::x86_64::__cpuid;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};

mod trust;
pub(crate) use trust::check_install;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorInfo {
    mask: usize,
    relationship: u32,
    reserved: [u64; 2],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLogicalProcessorInformation(buf: *mut ProcessorInfo, len: *mut u32) -> BOOL;
    fn SetThreadAffinityMask(thread: HANDLE, mask: usize) -> usize;
    fn GetCurrentProcessorNumber() -> u32;
}

#[allow(unused_unsafe)] // __cpuid is unsafe on the MSRV
fn cpu() -> Option<Cpu> {
    if win::procs::arch_of(std::process::id()) != Some("x64") {
        return None;
    }
    // SAFETY: CPUID is available on x64. Hyper-V root partitions (including
    // VBS hosts) advertise CreatePartitions; guests aren't supported.
    let (id, sig) = unsafe { (__cpuid(0), __cpuid(1)) };
    if sig.ecx & (1 << 31) != 0 {
        // SAFETY: hypervisor present, check vendor and max leaf first.
        let hv = unsafe { __cpuid(0x40000000) };
        if hv.eax < 0x40000003 || [hv.ebx, hv.ecx, hv.edx] != [0x7263694d, 0x666f736f, 0x76482074] || unsafe { __cpuid(0x40000003) }.ebx & 1 == 0 {
            return None;
        }
    }
    let mut vendor = [0; 12];
    for (part, word) in vendor.chunks_exact_mut(4).zip([id.ebx, id.edx, id.ecx]) {
        part.copy_from_slice(&word.to_le_bytes());
    }
    Cpu::detect(&vendor, sig.eax)
}

/// One group, one package, disjoint physical cores covering the full package.
fn topology() -> Option<Vec<usize>> {
    // SAFETY: no arguments; SetThreadAffinityMask below is group-relative.
    if unsafe { GetActiveProcessorGroupCount() } != 1 {
        return None;
    }
    let mut entries = [ProcessorInfo::default(); 512];
    let mut len = size_of_val(&entries) as u32;
    // SAFETY: writable array of len bytes; only consume complete records.
    if unsafe { GetLogicalProcessorInformation(entries.as_mut_ptr(), &mut len) } == 0 || !(len as usize).is_multiple_of(size_of::<ProcessorInfo>()) {
        return None;
    }
    let entries = entries.get(..len as usize / size_of::<ProcessorInfo>())?;
    // SAFETY: group zero exists on a one-group system.
    power::core_masks(entries.iter().map(|e| (e.relationship, e.mask)), unsafe { GetActiveProcessorCount(0) })
}

struct Device {
    handle: Handle,
}
impl Device {
    fn open(cpu: Cpu) -> Result<Self, State> {
        let mut module = trust::verified_module(cpu)?;
        // GLOBALROOT bypasses per-logon DOS device overrides; no third-party DLL.
        let path = win::wide(r"\\?\GLOBALROOT\Device\PawnIO");
        // SAFETY: fixed terminated path, synchronous, non-inheritable handle.
        let h = unsafe {
            CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null_mut(), OPEN_EXISTING, 0, null_mut())
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(State::Driver);
        }
        let d = Self { handle: Handle(h) };
        if !trust::device_acl(&d.handle) {
            return Err(State::Trust);
        }
        let mut version = [0; 4];
        if !d.ioctl(0x861, &mut [], &mut version) || u32::from_le_bytes(version) != 0x20200 {
            return Err(State::Driver);
        }
        if !d.ioctl(0x821, &mut module, &mut []) {
            return Err(State::Module);
        }
        Ok(d)
    }

    fn ioctl(&self, function: u32, input: &mut [u8], output: &mut [u8]) -> bool {
        let mut n = 0;
        let code = (41394 << 16) | (function << 2);
        // SAFETY: bounded buffers remain live through synchronous METHOD_BUFFERED call.
        let ok = unsafe {
            DeviceIoControl(
                self.handle.0,
                code,
                input.as_mut_ptr().cast(),
                input.len() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut n,
                null_mut(),
            )
        };
        ok != 0 && n as usize == output.len()
    }

    fn read(&self, cpu: Cpu, counter: Counter) -> Option<u32> {
        let mut out = [0; 8];
        self.ioctl(0x841, &mut cpu.request(counter), &mut out).then(|| u64::from_le_bytes(out) as u32)
    }

    fn energy(&self, cpu: Cpu, cores: &[usize]) -> Result<Energy, State> {
        let mut energy = Energy::default();
        let n = if cpu == Cpu::Amd { cores.len() } else { 1 };
        for (i, mask) in cores.iter().take(n).enumerate() {
            let lp = mask.trailing_zeros();
            // SAFETY: nonzero active mask for this thread's only group. Restore
            // before propagating any read failure; stop worker on restore failure.
            let thread = unsafe { GetCurrentThread() };
            let old = unsafe { SetThreadAffinityMask(thread, 1 << lp) };
            if old == 0 {
                return Err(State::Fault);
            }
            let pinned = unsafe { GetCurrentProcessorNumber() } == lp;
            if pinned {
                if i == 0 {
                    energy.ms = unsafe { GetTickCount64() };
                    energy.exponent = ((self.read(cpu, Counter::Units).unwrap_or_default() >> 8) & 31) as u8;
                    energy.package = self.read(cpu, Counter::Package);
                }
                if let Some(v) = self.read(cpu, Counter::Cores) {
                    energy.cores.push(v);
                }
            }
            if unsafe { SetThreadAffinityMask(thread, old) } == 0 || !pinned {
                return Err(State::Fault);
            }
        }
        if energy.cores.len() != n {
            energy.cores.clear();
        }
        Ok(energy)
    }
}

pub(super) fn start(cache: Arc<Mutex<Cache>>, stop: Arc<Handle>) {
    let set = |state| *cache.lock().unwrap_or_else(|e| e.into_inner()) = Cache { state, power: None };
    set(State::Warming);
    let shared = cache.clone();
    if std::thread::Builder::new()
        .name("bedside RAPL".into())
        .spawn(move || {
            if let Err(state) = worker(&shared, &stop) {
                *shared.lock().unwrap_or_else(|e| e.into_inner()) = Cache { state, power: None };
            }
        })
        .is_err()
    {
        set(State::Fault);
    }
}

fn worker(cache: &Mutex<Cache>, stop: &Handle) -> Result<(), State> {
    if win::procs::my_sid().as_deref() != Some("S-1-5-18") {
        return Err(State::Trust);
    }
    let cpu = cpu().ok_or(State::Unsupported)?;
    let cores = topology().ok_or(State::Unsupported)?;
    let device = Device::open(cpu)?;
    let mut prev = None;
    let mut sleep = win::asleep_ns();
    loop {
        if topology().as_ref() != Some(&cores) {
            return Err(State::Unsupported);
        }
        let energy = device.energy(cpu, &cores)?;
        let suspended = win::asleep_ns();
        if sleep.abs_diff(suspended) > 50_000_000 {
            prev = None;
        }
        sleep = suspended;
        let power = prev.as_ref().and_then(|old| energy.delta(old));
        let state = if power.is_some() {
            State::Active
        } else if prev.is_none() {
            State::Warming
        } else {
            State::Fault
        };
        *cache.lock().unwrap_or_else(|e| e.into_inner()) = Cache { state, power };
        prev = Some(energy);
        // SAFETY: service stop event lives for the duration of this worker.
        if unsafe { WaitForSingleObject(stop.0, 1000) } != 258 {
            return Ok(());
        }
    }
}
