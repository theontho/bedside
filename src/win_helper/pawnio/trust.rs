//! Fail closed on nonstandard installs. The administrator and Windows Code
//! Integrity are trusted for the identity of the already-loaded kernel image.
use super::*;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};

const DRIVER: &str = "fca6e7d58b0cf38dbb913a2b9e532f48629145d395f454b16a9f58e97b8d3940";
const AMD: &str = "dae74615761b78bdf064dfb3e136252ddcc6fc727d88f14738d0e5800d427a91";
const INTEL: &str = "30a5a302283de1e080dfee99e686eca91d7e53e911095cb91a320fb961f1ce12";

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHGetFolderPathW(hwnd: HANDLE, folder: i32, token: HANDLE, flags: u32, path: *mut u16) -> i32;
}
#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetAce(acl: *mut c_void, index: u32, ace: *mut *mut c_void) -> BOOL;
    fn IsValidAcl(acl: *mut c_void) -> BOOL;
    fn OpenServiceW(scm: HANDLE, name: *const u16, access: u32) -> HANDLE;
    fn QueryServiceStatus(service: HANDLE, status: *mut SERVICE_STATUS) -> BOOL;
}
#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptOpenAlgorithmProvider(alg: *mut HANDLE, name: *const u16, provider: *const u16, flags: u32) -> i32;
    fn BCryptHash(alg: HANDLE, secret: *mut u8, secret_len: u32, data: *mut u8, len: u32, digest: *mut u8, size: u32) -> i32;
    fn BCryptCloseAlgorithmProvider(alg: HANDLE, flags: u32) -> i32;
}

fn matches_hash(bytes: &mut [u8], pin: &str) -> bool {
    let mut alg = null_mut();
    let mut hash = [0u8; 32];
    // SAFETY: NUL-terminated algorithm name, bounded input, SHA-256 output.
    unsafe {
        if BCryptOpenAlgorithmProvider(&mut alg, win::wide("SHA256").as_ptr(), null_mut(), 0) != 0 {
            return false;
        }
        let status = BCryptHash(alg, null_mut(), 0, bytes.as_mut_ptr(), bytes.len() as u32, hash.as_mut_ptr(), 32);
        BCryptCloseAlgorithmProvider(alg, 0);
        if status != 0 {
            return false;
        }
    }
    hash.iter().map(|b| format!("{b:02x}")).collect::<String>() == pin
}

fn trusted(sid: &str, device: bool) -> bool {
    matches!(sid, "S-1-5-18" | "S-1-5-32-544") || (!device && sid == "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464") // TrustedInstaller
}

fn protected(handle: HANDLE, device: bool) -> bool {
    let (mut owner, mut acl, mut sd) = (null_mut(), null_mut(), null_mut());
    // SAFETY: valid handle, owner and DACL borrowed from returned descriptor.
    let result = unsafe {
        super::super::imp::GetSecurityInfo(
            handle,
            if device { 6 } else { 1 },
            OWNER_SECURITY_INFORMATION | 4,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut sd,
        )
    };
    if result != 0 {
        return false;
    }
    let ok = !owner.is_null() && win::procs::sid_string(owner).is_some_and(|s| trusted(&s, device)) && !acl.is_null() && unsafe { IsValidAcl(acl) } != 0 && {
        // SAFETY: ACL.AceCount is the third WORD; GetAce returns aligned ACEs
        // within the validated DACL. Accept only simple allow/deny entries.
        let count = unsafe { *acl.cast::<u16>().add(2) };
        (0..count).all(|i| {
            let mut ace = null_mut();
            if unsafe { GetAce(acl, i.into(), &mut ace) } == 0 {
                return false;
            }
            let head = unsafe { *ace.cast::<u32>() };
            if head & 255 == 1 || head & 0x0800 != 0 {
                return true;
            } // deny or inherit-only
            if head & 255 != 0 || head >> 16 < 16 {
                return false;
            }
            let mask = unsafe { *ace.cast::<u32>().add(1) };
            // Non-admin file access may be read/execute only. No rights to
            // other principals on the device (even IOCTLs use FILE_ANY_ACCESS).
            if !device && mask & !0xa01200a9 == 0 {
                return true;
            }
            let sid = unsafe { ace.cast::<u32>().add(2).cast() };
            win::procs::sid_string(sid).is_some_and(|s| trusted(&s, device))
        })
    };
    // SAFETY: allocated by GetSecurityInfo.
    unsafe { LocalFree(sd) };
    ok
}

pub(super) fn device_acl(handle: &Handle) -> bool {
    protected(handle.0, true)
}

fn folder(id: i32) -> Option<PathBuf> {
    let mut buf = [0u16; 260];
    // SAFETY: SHGetFolderPathW takes a MAX_PATH buffer, no creation flags.
    if unsafe { SHGetFolderPathW(null_mut(), id, null_mut(), 0, buf.as_mut_ptr()) } != 0 {
        return None;
    }
    let p = PathBuf::from(win::from_wide(&buf));
    (p.is_absolute() && p.to_str()?.as_bytes().get(1) == Some(&b':')).then_some(p)
}

/// Walk down from a machine known folder, refusing reparse points and
/// writable ancestors before opening a descendant. Check the actual handle.
fn protected_file(root: &Path, path: &Path) -> Option<File> {
    use std::os::windows::fs::MetadataExt;
    let relative = path.strip_prefix(root).ok()?;
    let mut current = root.to_owned();
    let mut parts = relative.components();
    loop {
        let file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).custom_flags(0x02200000).open(&current).ok()?; // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
        let meta = file.metadata().ok()?;
        if meta.file_attributes() & 0x400 != 0 || !protected(file.as_raw_handle(), false) {
            return None;
        }
        let Some(next) = parts.next() else {
            return meta.is_file().then_some(file);
        };
        if !meta.is_dir() || !matches!(next, std::path::Component::Normal(_)) {
            return None;
        }
        current.push(next);
    }
}

fn install_root() -> Option<PathBuf> {
    folder(0x26)
}

pub(crate) fn check_install() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    if install_root().and_then(|root| protected_file(&root, &exe)).is_none() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "--pawnio requires an administrator-owned, protected installation under Program Files"));
    }
    Ok(())
}

fn driver_running() -> bool {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: local SCM, connect/query only. Both handles released here.
    unsafe {
        let scm = OpenSCManagerW(null_mut(), null_mut(), 1);
        if scm.is_null() {
            return false;
        }
        let service = OpenServiceW(scm, win::wide("PawnIO").as_ptr(), 4);
        CloseServiceHandle(scm);
        if service.is_null() {
            return false;
        }
        let ok = QueryServiceStatus(service, &mut status);
        CloseServiceHandle(service);
        ok != 0 && status.dwServiceType == 1 && status.dwCurrentState == SERVICE_RUNNING
    }
}

fn driver_image() -> Option<File> {
    let mut buf = [0u16; 512];
    let mut n = size_of_val(&buf) as u32;
    let key = win::wide(r"SYSTEM\CurrentControlSet\Services\PawnIO");
    // SAFETY: terminated key and value, fixed buffer in bytes. Do not expand environment variables.
    let status =
        unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), win::wide("ImagePath").as_ptr(), 0x10000006, null_mut(), buf.as_mut_ptr().cast(), &mut n) };
    if status != 0 {
        return None;
    }
    let image = win::from_wide(&buf).to_ascii_lowercase();
    let system = folder(0x25)?;
    let relative = image.strip_prefix(r"\systemroot\system32\").or_else(|| image.strip_prefix(r"system32\"))?;
    let repo = relative.strip_prefix(r"driverstore\filerepository\pawnio.inf_amd64_")?.strip_suffix(r"\pawnio.sys")?;
    if repo.len() != 16 || !repo.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    protected_file(&system, &system.join(relative))
}

fn pinned(file: File, size: usize, pin: &str) -> Result<Vec<u8>, State> {
    let mut bytes = Vec::with_capacity(size + 1);
    file.take(size as u64 + 1).read_to_end(&mut bytes).map_err(|_| State::Trust)?;
    if bytes.len() != size || !matches_hash(&mut bytes, pin) {
        return Err(State::Trust);
    }
    Ok(bytes)
}

pub(super) fn verified_module(cpu: Cpu) -> Result<Vec<u8>, State> {
    check_install().map_err(|_| State::Trust)?;
    if !driver_running() {
        return Err(State::Driver);
    }
    pinned(driver_image().ok_or(State::Trust)?, 136504, DRIVER)?;
    let root = install_root().ok_or(State::Trust)?;
    let (name, len, pin) = match cpu {
        Cpu::Amd => ("AMDFamily17.bin", 10652, AMD),
        Cpu::Intel => ("IntelMSR.bin", 5452, INTEL),
    };
    let path = root.join(r"bedside\PawnIO").join(name);
    let file = protected_file(&root, &path).ok_or(State::Module)?;
    pinned(file, len, pin)
}

#[test]
fn sha256_before_load() {
    let mut bytes = *b"abc";
    assert!(matches_hash(&mut bytes, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
    for pin in [AMD, INTEL, DRIVER] {
        assert!(!matches_hash(&mut bytes, pin));
    }
}
