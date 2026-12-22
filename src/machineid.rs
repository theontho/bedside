//! The machine id the info answer carries (`machine_id=`,
//! docs/PROTOCOL.md "Info keys"): a stable name for this machine that
//! survives renames and SSH aliases, computed exactly as Sheprd computes
//! its host id (sheprd-traces `Host::id_of`), so the two agree without
//! translation.
//!
//! The machine's own id is read first from `/etc/machine-id`, then
//! `/var/lib/dbus/machine-id` (Linux and the BSDs, in Sheprd's order), then
//! the platform's: macOS `IOPlatformUUID` (IOKit, in process), Windows
//! `MachineGuid` (`HKLM\SOFTWARE\Microsoft\Cryptography`). The info does not
//! carry it as read: it carries the name-based UUID (version 5, SHA-1) of
//! `sheprd-traces:<id>` in the OID namespace, lowercase and hyphenated, as
//! Sheprd does. A machine with none of them has no `machine_id`.

/// Files that hold a stable machine id, in the order Sheprd reads them.
#[cfg(unix)]
const MACHINE_ID_FILES: [&str; 2] = ["/etc/machine-id", "/var/lib/dbus/machine-id"];

/// What the machine's own id is prefixed with before hashing (Sheprd's).
const PREFIX: &str = "sheprd-traces:";

/// RFC 4122's OID namespace, 6ba7b812-9dad-11d1-80b4-00c04fd430c8.
const NAMESPACE_OID: [u8; 16] = [0x6b, 0xa7, 0xb8, 0x12, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8];

/// This machine's id as the info carries it; None when the machine has
/// no id of its own.
pub fn machine_id() -> Option<String> {
    raw().map(|id| of(&id))
}

/// The info's `machine_id` for a machine whose own id reads `raw`
/// (trimmed first, as Sheprd does).
pub fn of(raw: &str) -> String {
    uuid_v5(&NAMESPACE_OID, format!("{PREFIX}{}", raw.trim()).as_bytes())
}

/// The machine's own id, trimmed, before hashing.
fn raw() -> Option<String> {
    #[cfg(unix)]
    if let Some(id) = MACHINE_ID_FILES.iter().filter_map(|p| std::fs::read_to_string(p).ok()).map(|s| s.trim().to_owned()).find(|s| !s.is_empty()) {
        return Some(id);
    }
    platform().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// macOS's hardware UUID: `IOPlatformUUID` of the `IOPlatformExpertDevice`
/// (what `ioreg -rd1 -c IOPlatformExpertDevice` prints).
#[cfg(target_os = "macos")]
fn platform() -> Option<String> {
    use crate::collect::darwin as d;
    // SAFETY: literal class name; the matching dictionary is consumed by the call.
    let dev = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"IOPlatformExpertDevice".as_ptr())) };
    if dev == 0 {
        return None;
    }
    let v = d::io_property(dev, &d::cfstr("IOPlatformUUID")).map(|p| d::to_string(p.ptr()));
    d::IOObjectRelease(dev);
    v
}

/// Windows' `MachineGuid`, made at installation.
#[cfg(windows)]
fn platform() -> Option<String> {
    crate::win::reg_string(r"SOFTWARE\Microsoft\Cryptography", "MachineGuid")
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform() -> Option<String> {
    None
}

/// The name-based UUID (version 5) of `name` in `namespace`, lowercase and
/// hyphenated (RFC 4122 4.3).
fn uuid_v5(namespace: &[u8; 16], name: &[u8]) -> String {
    let mut msg = Vec::with_capacity(16 + name.len());
    msg.extend_from_slice(namespace);
    msg.extend_from_slice(name);
    let h = sha1(&msg);
    let mut u = [0u8; 16];
    u.copy_from_slice(&h[..16]);
    u[6] = (u[6] & 0x0f) | 0x50;
    u[8] = (u[8] & 0x3f) | 0x80;
    let mut s = String::with_capacity(36);
    for (i, b) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        s.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    s
}

/// SHA-1 (FIPS 180-4), for the UUID only: the id names a machine, it
/// protects nothing.
fn sha1(msg: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476, 0xc3d2_e1f0];
    let mut data = msg.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&((msg.len() as u64).wrapping_mul(8)).to_be_bytes());
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, &c) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(c);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (o, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *o = v.to_be_bytes();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex(&sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
        assert_eq!(hex(&sha1(&[b'a'; 1000])), "291e9a6c66994949b57ba5e650361e98fc36b1ba");
    }

    /// The same ids Sheprd's `Host::id_of` gives (uuid's `new_v5` in the
    /// OID namespace; checked against Python's `uuid.uuid5`).
    #[test]
    fn matches_sheprd() {
        assert_eq!(of("abc"), "e703c74a-317b-51a1-b5b2-c32f9879a681");
        assert_eq!(of("  abc\n"), of("abc"));
        assert_eq!(of(""), "4c3145f3-2157-5473-942b-dfc5b5c67621");
        // RFC 4122's DNS example in its own namespace, for the UUID layout
        let dns = [0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8];
        assert_eq!(uuid_v5(&dns, b"python.org"), "886313e1-3b8a-5372-9b90-0c9aee199e5d");
    }

    #[test]
    fn this_machine_has_a_stable_id() {
        let a = machine_id();
        assert_eq!(a, machine_id());
        if let Some(id) = a {
            assert_eq!(id.len(), 36);
            assert_eq!(&id[14..15], "5");
        }
        // every platform bedside's CI and owners run on has one
        #[cfg(any(target_os = "macos", windows))]
        assert!(machine_id().is_some());
    }

    /// IOKit read in process gives what Sheprd reads from `ioreg`.
    #[cfg(target_os = "macos")]
    #[test]
    fn platform_uuid_is_what_ioreg_prints() {
        let Ok(out) = std::process::Command::new("ioreg").args(["-rd1", "-c", "IOPlatformExpertDevice"]).output() else { return };
        let text = String::from_utf8_lossy(&out.stdout);
        let Some(line) = text.lines().find(|l| l.contains("IOPlatformUUID")) else { return };
        let want = line.rsplit('=').next().unwrap().trim().trim_matches('"');
        assert_eq!(platform().as_deref(), Some(want));
    }
}
