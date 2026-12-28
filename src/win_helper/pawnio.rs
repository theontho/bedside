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
    fn GetSystemFirmwareTable(provider: u32, id: u32, buf: *mut u8, size: u32) -> u32;
}

fn smbios_is_vm() -> bool {
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    // SAFETY: zero-length query returns required buffer size.
    let needed = unsafe { GetSystemFirmwareTable(RSMB, 0, null_mut(), 0) };
    if needed == 0 || needed > 1 << 20 {
        return false;
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: buf holds `needed` writable bytes.
    let written = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr(), needed) };
    written > 0 && power::smbios_is_vm(&buf[..(written as usize).min(buf.len())])
}

#[allow(unused_unsafe)] // __cpuid is unsafe on the MSRV
fn cpu() -> Result<Cpu, State> {
    if win::procs::arch_of(std::process::id()) != Some("x64") || smbios_is_vm() {
        return Err(State::Unsupported);
    }
    // SAFETY: CPUID is available on x64. Hyper-V root partitions (including
    // VBS hosts) advertise CreatePartitions; guests aren't supported.
    let (id, sig) = unsafe { (__cpuid(0), __cpuid(1)) };
    let hypervisor = if sig.ecx & (1 << 31) != 0 {
        // SAFETY: inspect the feature leaf only if advertised.
        let hv = unsafe { __cpuid(0x40000000) };
        if hv.eax < 0x40000003 {
            return Err(State::Unsupported);
        }
        Some(([hv.ebx, hv.ecx, hv.edx], unsafe { __cpuid(0x40000003) }.ebx))
    } else {
        None
    };
    let mut vendor = [0; 12];
    for (part, word) in vendor.as_chunks_mut::<4>().0.iter_mut().zip([id.ebx, id.edx, id.ecx]) {
        part.copy_from_slice(&word.to_le_bytes());
    }
    Cpu::detect(&vendor, sig.eax, hypervisor)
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
    fn open(module: &mut [u8]) -> Result<Self, State> {
        // GLOBALROOT bypasses per-logon DOS device overrides; no third-party DLL.
        let path = win::wide(r"\\?\GLOBALROOT\Device\PawnIO");
        // SAFETY: fixed terminated path, synchronous, non-inheritable handle.
        let h = unsafe {
            CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null_mut(), OPEN_EXISTING, 0, null_mut())
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(trust::open_error(std::io::Error::last_os_error(), State::Driver));
        }
        let d = Self { handle: Handle(h) };
        if !trust::device_acl(&d.handle) {
            return Err(State::Trust);
        }
        let mut version = [0; 4];
        if !d.ioctl(0x861, &mut [], &mut version) {
            return Err(State::Driver);
        }
        if u32::from_le_bytes(version) != 0x20200 {
            return Err(State::Trust);
        }
        if !d.ioctl(0x821, module, &mut []) {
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
        self.ioctl(0x841, &mut cpu.request(counter)?, &mut out).then(|| u64::from_le_bytes(out) as u32)
    }

    fn energy(&self, cpu: Cpu, cores: &[usize]) -> Result<Energy, State> {
        // Single package. Neither this read nor the units need affinity.
        let mut energy = Energy {
            exponent: ((self.read(cpu, Counter::Units).unwrap_or_default() >> 8) & 31) as u8,
            ms: unsafe { GetTickCount64() },
            ns: win::mono_ns(),
            package: self.read(cpu, Counter::Package),
            cores: Vec::new(),
        };
        for mask in cores {
            let lp = mask.trailing_zeros();
            // SAFETY: nonzero active mask for this thread's only group. Restore
            // before propagating any read failure; stop worker on restore failure.
            let thread = unsafe { GetCurrentThread() };
            let old = unsafe { SetThreadAffinityMask(thread, 1 << lp) };
            if old == 0 {
                return Err(State::Fault);
            }
            let pinned = unsafe { GetCurrentProcessorNumber() } == lp;
            if pinned && let Some(v) = self.read(cpu, Counter::Cores) {
                energy.cores.push(v);
            }
            if unsafe { SetThreadAffinityMask(thread, old) } == 0 || !pinned {
                return Err(State::Fault);
            }
        }
        if energy.cores.len() != cores.len() {
            energy.cores.clear();
        }
        Ok(energy)
    }
}

pub(super) fn start(cache: Arc<Mutex<Cache>>, stop: Arc<Handle>) {
    let set = |state| *cache.lock().unwrap_or_else(|e| e.into_inner()) = Cache { state, ..Cache::default() };
    set(State::Warming);
    let shared = cache.clone();
    if std::thread::Builder::new()
        .name("bedside RAPL".into())
        .spawn(move || {
            if let Err(state) = worker(&shared, &stop) {
                *shared.lock().unwrap_or_else(|e| e.into_inner()) = Cache { state, ..Cache::default() };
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
    let cpu = cpu()?;
    let cores = topology().ok_or(State::Unsupported)?;
    let mut attempt = 0usize;
    let device = loop {
        match trust::verified_module(Device::open) {
            Ok(device) => break device,
            Err(state) => {
                let Some(delay) = power::startup_retry_secs(state, attempt) else { return Err(state) };
                attempt = attempt.saturating_add(1);
                cache.lock().unwrap_or_else(|e| e.into_inner()).state = state;
                // SAFETY: interrupt startup backoff on service stop.
                if unsafe { WaitForSingleObject(stop.0, delay * 1000) } != 258 {
                    return Ok(());
                }
            }
        }
    };
    let mut sampler = power::Sampler::default();
    loop {
        if topology().as_ref() != Some(&cores) {
            return Err(State::Unsupported);
        }
        let wanted = cache.lock().unwrap_or_else(|e| e.into_inner()).wants_cores(cpu, unsafe { GetTickCount64() });
        let asleep_before = win::asleep_ns();
        let energy = device.energy(cpu, if wanted { &cores } else { &[] })?;
        let asleep_after = win::asleep_ns();
        let (state, power) = sampler.sample(energy, asleep_before, asleep_after);
        {
            let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.state = state;
            cache.power = power;
        }
        // SAFETY: service stop event lives for the duration of this worker.
        if unsafe { WaitForSingleObject(stop.0, 1000) } != 258 {
            return Ok(());
        }
    }
}
