//! Fail closed on nonstandard installs. The administrator and Windows Code
//! Integrity are trusted for the identity of the already-loaded kernel image.
use super::*;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};

const DRIVER: &str = "fca6e7d58b0cf38dbb913a2b9e532f48629145d395f454b16a9f58e97b8d3940";
const AMD: &str = "dae74615761b78bdf064dfb3e136252ddcc6fc727d88f14738d0e5800d427a91";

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
    // SAFETY: descriptor owns both pointers through this call.
    let ok = unsafe { allowed(owner, acl, device) };
    unsafe { LocalFree(sd) };
    ok
}

/// SAFETY: owner and ACL must be null or borrowed from a valid security descriptor.
unsafe fn allowed(owner: *mut c_void, acl: *mut c_void, device: bool) -> bool {
    !owner.is_null() && win::procs::sid_string(owner).is_some_and(|s| trusted(&s, device)) && !acl.is_null() && unsafe { IsValidAcl(acl) } != 0 && {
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
    }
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
/// When `read_content` is false, the leaf is opened for metadata only so a
/// concurrent exclusive handle on an unread file (such as `bedside.exe`)
/// cannot keep the check busy.
fn protected_file(root: &Path, path: &Path, missing: State, read_content: bool) -> Result<File, State> {
    use std::os::windows::fs::MetadataExt;
    const READ_CONTROL_AND_ATTRIBUTES: u32 = 0x0002_0080;
    const BACKUP_SEMANTICS_AND_OPEN_REPARSE_POINT: u32 = 0x0220_0000;
    let relative = path.strip_prefix(root).map_err(|_| State::Trust)?;
    let mut current = root.to_owned();
    let mut parts = relative.components();
    loop {
        let next = parts.next();
        // Metadata-only opens do not request directory/file data access. Don't
        // deny sharing on directories or unread files; pinned content leaves
        // must not be writable while hashed.
        let (access, share) = if next.is_some() || !read_content {
            (READ_CONTROL_AND_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        } else {
            (GENERIC_READ, FILE_SHARE_READ)
        };
        let file = OpenOptions::new()
            .access_mode(access)
            .share_mode(share)
            .custom_flags(BACKUP_SEMANTICS_AND_OPEN_REPARSE_POINT)
            .open(&current)
            .map_err(|e| open_error(e, missing))?;
        let meta = file.metadata().map_err(|e| open_error(e, State::Trust))?;
        if meta.file_attributes() & 0x400 != 0 || !protected(file.as_raw_handle(), false) {
            return Err(State::Trust);
        }
        let Some(next) = next else {
            return meta.is_file().then_some(file).ok_or(State::Trust);
        };
        if !meta.is_dir() || !matches!(next, std::path::Component::Normal(_)) {
            return Err(State::Trust);
        }
        current.push(next);
    }
}

pub(super) fn open_error(e: io::Error, missing: State) -> State {
    match e.raw_os_error() {
        Some(32 | 33) => State::Busy, // ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION
        Some(2 | 3) => missing,
        Some(21 | 31 | 55 | 1167) if missing == State::Driver => State::Driver, // device not yet ready
        _ => State::Trust,
    }
}

fn install_root() -> Result<PathBuf, State> {
    let root = folder(0x26).ok_or(State::Trust)?;
    let exe = std::env::current_exe().map_err(|_| State::Trust)?;
    protected_file(&root, &exe, State::Trust, false)?;
    Ok(root)
}

pub(crate) fn check_install() -> io::Result<()> {
    match install_root() {
        Ok(_) => Ok(()),
        Err(State::Busy) => Err(io::Error::other("--pawnio installation busy (sharing violation); retry after closing conflicting handles")),
        Err(_) => Err(io::Error::new(io::ErrorKind::PermissionDenied, "--pawnio requires an administrator-owned, protected installation under Program Files")),
    }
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

fn driver_path() -> Option<(PathBuf, PathBuf)> {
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
    let path = system.join(relative);
    Some((system, path))
}

fn pinned<T>(file: impl Read, size: usize, pin: &str, load: impl FnOnce(&mut [u8]) -> Result<T, State>) -> Result<T, State> {
    let mut bytes = Vec::with_capacity(size + 1);
    file.take(size as u64 + 1).read_to_end(&mut bytes).map_err(|e| open_error(e, State::Trust))?;
    if bytes.len() != size || !matches_hash(&mut bytes, pin) {
        return Err(State::Trust);
    }
    load(&mut bytes)
}

pub(super) fn verified_module<T>(load: impl FnOnce(&mut [u8]) -> Result<T, State>) -> Result<T, State> {
    let root = install_root()?;
    if !driver_running() {
        return Err(State::Driver);
    }
    let (system, path) = driver_path().ok_or(State::Trust)?;
    pinned(protected_file(&system, &path, State::Driver, true)?, 136504, DRIVER, |_| Ok(()))?;
    let path = root.join(r"bedside\PawnIO\AMDFamily17.bin");
    pinned(protected_file(&root, &path, State::Module, true)?, 10652, AMD, load)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win_helper::imp::Sd;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetSecurityDescriptorOwner(sd: *mut c_void, owner: *mut *mut c_void, defaulted: *mut BOOL) -> BOOL;
        fn GetSecurityDescriptorDacl(sd: *mut c_void, present: *mut BOOL, acl: *mut *mut c_void, defaulted: *mut BOOL) -> BOOL;
    }

    fn accepts(sddl: &str, device: bool) -> bool {
        let sd = Sd::from_sddl(sddl).unwrap_or_else(|e| panic!("{sddl}: {e}"));
        let (mut owner, mut acl) = (null_mut(), null_mut());
        let (mut defaulted, mut present) = (0, 0);
        // SAFETY: both borrowed pointers are used within sd's lifetime.
        unsafe {
            assert_ne!(GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted), 0);
            assert_ne!(GetSecurityDescriptorDacl(sd.0, &mut present, &mut acl, &mut defaulted), 0);
            present != 0 && allowed(owner, acl, device)
        }
    }

    #[test]
    fn owner_and_dacl_from_sddl() {
        let strict = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";
        assert!(accepts(strict, true));
        let public_read = format!("{strict}(A;;FRFX;;;BU)");
        assert!(accepts(&public_read, false));
        assert!(!accepts(&public_read, true));
        // Inherit-only CREATOR OWNER and explicit deny ACEs are accepted.
        assert!(accepts(&format!("{strict}(A;OICIIO;GA;;;CO)"), false));
        assert!(accepts(&format!("{strict}(D;;FW;;;BU)"), false));
        // TrustedInstaller owner is accepted on Program Files/DriverStore files, rejected on the device.
        let ti = "O:S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464D:P(A;;FA;;;SY)(A;;FA;;;BA)";
        assert!(accepts(ti, false));
        assert!(!accepts(ti, true));
        assert!(!accepts("O:BUD:P(A;;FA;;;SY)", false));
        assert!(!accepts("O:SYD:NO_ACCESS_CONTROL", true));
        for ace in [
            "(A;;FW;;;BU)",
            "(A;;0x4;;;BU)",
            "(A;;0x40;;;BU)",
            "(A;;WD;;;AU)",
            "(A;;WO;;;WD)",
            "(A;;SD;;;BU)",
            "(OA;;FR;00000000-0000-0000-0000-000000000001;;BU)",
            "(XA;;FR;;;BU;(Member_of {SID(S-1-5-32-545)}))",
        ] {
            assert!(!accepts(&format!("{strict}{ace}"), false), "{ace}");
        }
    }

    #[test]
    fn hash_and_length_precede_load() {
        let pin = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        for input in [b"abd".as_slice(), b"ab", b"abcd"] {
            let result = pinned(input, 3, pin, |_| -> Result<(), State> { panic!("LOAD before verification") });
            assert_eq!(result, Err(State::Trust));
        }
        assert_eq!(pinned(b"abc".as_slice(), 3, pin, |bytes| Ok(bytes.to_vec())).unwrap(), b"abc");
    }

    #[test]
    fn sharing_and_denial_are_distinct() {
        for code in [32, 33] {
            assert_eq!(open_error(io::Error::from_raw_os_error(code), State::Module), State::Busy);
        }
        assert_eq!(open_error(io::Error::from_raw_os_error(5), State::Module), State::Trust);
        for code in [2, 3, 21, 31, 55, 1167] {
            assert_eq!(open_error(io::Error::from_raw_os_error(code), State::Driver), State::Driver);
        }
    }
}
