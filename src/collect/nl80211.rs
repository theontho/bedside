//! Unprivileged Linux Wi-Fi signal and link-rate queries via `nl80211` over
//! Generic Netlink (`NETLINK_GENERIC`), using only `libc` and no external
//! crates.
//!
//! Modern Linux Wi-Fi drivers (`ath12k`, `ath11k`, `mt7925`, `iwlwifi` without
//! `CONFIG_CFG80211_WEXT`) no longer populate `/proc/net/wireless`. Querying
//! `NL80211_CMD_GET_STATION` with `NLM_F_DUMP` (the same unprivileged call as
//! `iw dev <if> link`) returns both RSSI (`wifi.rssi`, dBm) and negotiated
//! TX/RX bitrate (`wifi.rate`, Mb/s).
//!
//! The wire builders and attribute parsers are compiled on every platform so
//! their unit tests run everywhere; only the netlink socket client is
//! Linux-specific.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

// Linux netlink / genetlink / nl80211 ABI constants (verified against
// <linux/netlink.h>, <linux/genetlink.h>, and <linux/nl80211.h>).
const NLMSG_HDRLEN: usize = 16;
const GENL_HDRLEN: usize = 4;
const NLA_HDRLEN: usize = 4;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const GENL_ID_CTRL: u16 = 16;

const NLM_F_REQUEST: u16 = 0x0001;
const NLM_F_MULTI: u16 = 0x0002;
const NLM_F_ROOT: u16 = 0x0100;
const NLM_F_MATCH: u16 = 0x0200;
const NLM_F_DUMP: u16 = NLM_F_ROOT | NLM_F_MATCH;

const NLA_TYPE_MASK: u16 = 0x3fff;

const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;

const NL80211_CMD_GET_STATION: u8 = 17;
const NL80211_ATTR_IFINDEX: u16 = 3;
const NL80211_ATTR_STA_INFO: u16 = 21;

const NL80211_STA_INFO_SIGNAL: u16 = 7;
const NL80211_STA_INFO_TX_BITRATE: u16 = 8;
const NL80211_STA_INFO_SIGNAL_AVG: u16 = 13;
const NL80211_STA_INFO_RX_BITRATE: u16 = 14;

const NL80211_RATE_INFO_BITRATE: u16 = 1;
const NL80211_RATE_INFO_BITRATE32: u16 = 5;

/// Signal strength and link rate reported by `nl80211` for an associated station.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WifiPhy {
    /// Received signal strength in dBm (e.g. `-45`), validated in `-120..=-1`.
    pub rssi_dbm: Option<i8>,
    /// Negotiated link rate in Mb/s (TX preferred, RX fallback).
    pub rate_mbps: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MsgStatus {
    More,
    Done,
}

#[inline]
const fn nl_align(len: usize) -> usize {
    (len + 3) & !3
}

fn read_u16_ne(b: &[u8]) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(..2)?.try_into().ok()?))
}

fn read_u32_ne(b: &[u8]) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(..4)?.try_into().ok()?))
}

fn push_nla(buf: &mut Vec<u8>, nla_type: u16, payload: &[u8]) {
    let nla_len = NLA_HDRLEN + payload.len();
    buf.extend_from_slice(&(nla_len as u16).to_ne_bytes());
    buf.extend_from_slice(&nla_type.to_ne_bytes());
    buf.extend_from_slice(payload);
    let pad = nl_align(nla_len) - nla_len;
    buf.resize(buf.len() + pad, 0);
}

fn finish_genl_msg(msg_type: u16, flags: u16, seq: u32, cmd: u8, attrs: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut buf = Vec::with_capacity(64);
    buf.resize(NLMSG_HDRLEN, 0);
    // genlmsghdr: cmd (u8), version (u8 = 1), reserved (u16 = 0)
    buf.extend_from_slice(&[cmd, 1, 0, 0]);
    attrs(&mut buf);
    let total_len = buf.len() as u32;
    buf[0..4].copy_from_slice(&total_len.to_ne_bytes());
    buf[4..6].copy_from_slice(&msg_type.to_ne_bytes());
    buf[6..8].copy_from_slice(&flags.to_ne_bytes());
    buf[8..12].copy_from_slice(&seq.to_ne_bytes());
    buf[12..16].copy_from_slice(&0u32.to_ne_bytes());
    buf
}

/// Build a `CTRL_CMD_GETFAMILY` request for `"nl80211"`.
pub fn build_get_family_msg(seq: u32) -> Vec<u8> {
    finish_genl_msg(GENL_ID_CTRL, NLM_F_REQUEST, seq, CTRL_CMD_GETFAMILY, |buf| {
        push_nla(buf, CTRL_ATTR_FAMILY_NAME, b"nl80211\0");
    })
}

/// Build an `NL80211_CMD_GET_STATION` dump request for interface `ifindex`.
pub fn build_get_station_msg(family_id: u16, seq: u32, ifindex: u32) -> Vec<u8> {
    finish_genl_msg(family_id, NLM_F_REQUEST | NLM_F_DUMP, seq, NL80211_CMD_GET_STATION, |buf| {
        push_nla(buf, NL80211_ATTR_IFINDEX, &ifindex.to_ne_bytes());
    })
}

/// Iterate over `(nla_type & NLA_TYPE_MASK, payload)` pairs in an attribute block.
fn iter_nlas(mut bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if bytes.len() < NLA_HDRLEN {
            return None;
        }
        let nla_len = usize::from(read_u16_ne(bytes)?);
        let nla_type = read_u16_ne(&bytes[2..])? & NLA_TYPE_MASK;
        if nla_len < NLA_HDRLEN || nla_len > bytes.len() {
            return None;
        }
        let payload = &bytes[NLA_HDRLEN..nla_len];
        let step = nl_align(nla_len).min(bytes.len());
        bytes = &bytes[step..];
        Some((nla_type, payload))
    })
}

/// Parse a netlink message stream, invoking `on_genl(msg_type, genl_attrs)` for
/// each message matching `expect_seq` (or any seq when `expect_seq == 0`).
/// Returns `MsgStatus::Done` when `NLMSG_DONE`, `NLMSG_ERROR`, or a non-multi
/// reply is seen.
fn parse_nl_messages(mut bytes: &[u8], expect_seq: u32, mut on_genl: impl FnMut(u16, &[u8])) -> MsgStatus {
    let mut status = MsgStatus::More;
    while bytes.len() >= NLMSG_HDRLEN {
        let Some(nlmsg_len) = read_u32_ne(bytes).map(|v| v as usize) else { break };
        let Some(nlmsg_type) = read_u16_ne(&bytes[4..]) else { break };
        let Some(nlmsg_flags) = read_u16_ne(&bytes[6..]) else { break };
        let Some(nlmsg_seq) = read_u32_ne(&bytes[8..]) else { break };
        if nlmsg_len < NLMSG_HDRLEN || nlmsg_len > bytes.len() {
            status = MsgStatus::Done;
            break;
        }
        let body = &bytes[NLMSG_HDRLEN..nlmsg_len];
        let step = nl_align(nlmsg_len).min(bytes.len());
        bytes = &bytes[step..];

        if expect_seq != 0 && nlmsg_seq != expect_seq {
            continue;
        }
        if nlmsg_type == NLMSG_DONE || nlmsg_type == NLMSG_ERROR {
            status = MsgStatus::Done;
            break;
        }
        if body.len() >= GENL_HDRLEN {
            on_genl(nlmsg_type, &body[GENL_HDRLEN..]);
        }
        if (nlmsg_flags & NLM_F_MULTI) == 0 {
            status = MsgStatus::Done;
        }
    }
    status
}

/// Extract the `nl80211` Generic Netlink family ID from a `CTRL_CMD_GETFAMILY`
/// reply.
pub fn parse_ctrl_family_id(reply: &[u8], expect_seq: u32) -> Option<u16> {
    let mut id = None;
    let _ = parse_nl_messages(reply, expect_seq, |msg_type, attrs| {
        if msg_type != GENL_ID_CTRL {
            return;
        }
        for (ty, payload) in iter_nlas(attrs) {
            if ty == CTRL_ATTR_FAMILY_ID && payload.len() >= 2 {
                id = read_u16_ne(payload);
            }
        }
    });
    id.filter(|&v| v >= GENL_ID_CTRL)
}

/// Parse a nested `NL80211_RATE_INFO_*` block into Mb/s.
/// Both `BITRATE32` (u32) and legacy `BITRATE` (u16) are in units of 100 kbps.
fn parse_rate_info(attrs: &[u8]) -> Option<f64> {
    let mut rate32: Option<u32> = None;
    let mut rate16: Option<u16> = None;
    for (ty, payload) in iter_nlas(attrs) {
        match ty {
            NL80211_RATE_INFO_BITRATE32 if payload.len() >= 4 => rate32 = read_u32_ne(payload),
            NL80211_RATE_INFO_BITRATE if payload.len() >= 2 => rate16 = read_u16_ne(payload),
            _ => {}
        }
    }
    let hundred_kbps = rate32.or_else(|| rate16.map(u32::from))?;
    if hundred_kbps == 0 || hundred_kbps > 1_000_000 {
        return None;
    }
    Some(f64::from(hundred_kbps) / 10.0)
}

fn valid_rssi(raw: i8) -> Option<i8> {
    (-120..=-1).contains(&raw).then_some(raw)
}

/// Parse one `NL80211_ATTR_STA_INFO` nested block into a `WifiPhy`.
fn parse_sta_info(attrs: &[u8]) -> WifiPhy {
    let mut sig: Option<i8> = None;
    let mut sig_avg: Option<i8> = None;
    let mut tx_rate: Option<f64> = None;
    let mut rx_rate: Option<f64> = None;
    for (ty, payload) in iter_nlas(attrs) {
        match ty {
            NL80211_STA_INFO_SIGNAL if !payload.is_empty() => sig = valid_rssi(payload[0] as i8),
            NL80211_STA_INFO_SIGNAL_AVG if !payload.is_empty() => sig_avg = valid_rssi(payload[0] as i8),
            NL80211_STA_INFO_TX_BITRATE => tx_rate = parse_rate_info(payload),
            NL80211_STA_INFO_RX_BITRATE => rx_rate = parse_rate_info(payload),
            _ => {}
        }
    }
    WifiPhy { rssi_dbm: sig.or(sig_avg), rate_mbps: tx_rate.or(rx_rate) }
}

/// Extract signal/rate from one datagram of an `NL80211_CMD_GET_STATION` dump
/// reply into `out`. Returns `true` when the dump is finished (`NLMSG_DONE`,
/// `NLMSG_ERROR`, or a non-multi message).
pub fn parse_station_reply(reply: &[u8], family_id: u16, expect_seq: u32, out: &mut WifiPhy) -> bool {
    let status = parse_nl_messages(reply, expect_seq, |msg_type, attrs| {
        if msg_type != family_id {
            return;
        }
        for (ty, payload) in iter_nlas(attrs) {
            if ty == NL80211_ATTR_STA_INFO {
                let phy = parse_sta_info(payload);
                if out.rssi_dbm.is_none() {
                    out.rssi_dbm = phy.rssi_dbm;
                }
                if out.rate_mbps.is_none() {
                    out.rate_mbps = phy.rate_mbps;
                }
            }
        }
    });
    status == MsgStatus::Done
}

/// Persistent unprivileged `NETLINK_GENERIC` socket for `nl80211` queries.
#[cfg(target_os = "linux")]
pub struct Nl80211 {
    fd: libc::c_int,
    family_id: u16,
    seq: u32,
}

#[cfg(target_os = "linux")]
impl Drop for Nl80211 {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is an open socket descriptor owned exclusively by `self`.
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(target_os = "linux")]
impl Nl80211 {
    /// Open a Generic Netlink socket and resolve the `nl80211` family ID.
    /// Returns `None` if `nl80211` is not loaded or netlink is unavailable.
    pub fn open() -> Option<Self> {
        // SAFETY: Standard Linux socket/bind/setsockopt syscalls with valid pointers and lengths.
        let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_GENERIC) };
        if fd < 0 {
            return None;
        }
        let mut client = Nl80211 { fd, family_id: 0, seq: 1 };
        let tv = libc::timeval { tv_sec: 0, tv_usec: 200_000 };
        let tv_ptr = (&tv as *const libc::timeval).cast::<libc::c_void>();
        let tv_len = std::mem::size_of::<libc::timeval>() as libc::socklen_t;
        unsafe {
            let _ = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVTIMEO, tv_ptr, tv_len);
            let _ = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDTIMEO, tv_ptr, tv_len);
            let mut addr: libc::sockaddr_nl = std::mem::zeroed();
            addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            if libc::bind(fd, (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(), std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t) < 0 {
                return None;
            }
        }
        let seq = client.next_seq();
        let req = build_get_family_msg(seq);
        if !client.send_kernel(&req) {
            return None;
        }
        let mut buf = [0u8; 4096];
        let n = client.recv_once(&mut buf)?;
        let family_id = parse_ctrl_family_id(&buf[..n], seq)?;
        client.family_id = family_id;
        Some(client)
    }

    fn next_seq(&mut self) -> u32 {
        self.seq = self.seq.wrapping_add(1).max(1);
        self.seq
    }

    fn send_kernel(&self, msg: &[u8]) -> bool {
        // SAFETY: `msg` is a valid byte slice and `addr` is a zeroed kernel netlink destination.
        unsafe {
            let mut addr: libc::sockaddr_nl = std::mem::zeroed();
            addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            let sent = libc::sendto(
                self.fd,
                msg.as_ptr().cast::<libc::c_void>(),
                msg.len(),
                0,
                (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            );
            sent == msg.len() as isize
        }
    }

    fn recv_once(&self, buf: &mut [u8]) -> Option<usize> {
        loop {
            // SAFETY: `buf` is valid writable memory of length `buf.len()`.
            let n = unsafe { libc::recv(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len(), 0) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            return usize::try_from(n).ok().filter(|&v| v > 0);
        }
    }

    /// Query the associated station on interface `ifindex`. Returns `None` if
    /// the interface is not associated or reports neither signal nor bitrate.
    pub fn query_station(&mut self, ifindex: u32) -> Option<WifiPhy> {
        let seq = self.next_seq();
        let req = build_get_station_msg(self.family_id, seq, ifindex);
        if !self.send_kernel(&req) {
            return None;
        }
        let mut buf = [0u8; 8192];
        let mut phy = WifiPhy::default();
        for _ in 0..16 {
            let Some(n) = self.recv_once(&mut buf) else { break };
            if parse_station_reply(&buf[..n], self.family_id, seq, &mut phy) {
                break;
            }
        }
        (phy.rssi_dbm.is_some() || phy.rate_mbps.is_some()).then_some(phy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_raw_nlmsg(out: &mut Vec<u8>, msg_type: u16, flags: u16, seq: u32, payload: &[u8]) {
        let start = out.len();
        let total = NLMSG_HDRLEN + payload.len();
        out.extend_from_slice(&(total as u32).to_ne_bytes());
        out.extend_from_slice(&msg_type.to_ne_bytes());
        out.extend_from_slice(&flags.to_ne_bytes());
        out.extend_from_slice(&seq.to_ne_bytes());
        out.extend_from_slice(&0u32.to_ne_bytes());
        out.extend_from_slice(payload);
        let aligned = nl_align(out.len() - start);
        out.resize(start + aligned, 0);
    }

    #[test]
    fn build_and_parse_ctrl_family_id() {
        let req = build_get_family_msg(7);
        assert_eq!(read_u32_ne(&req[0..4]), Some(req.len() as u32));
        assert_eq!(read_u16_ne(&req[4..6]), Some(GENL_ID_CTRL));
        assert_eq!(read_u32_ne(&req[8..12]), Some(7));
        assert_eq!(req[NLMSG_HDRLEN], CTRL_CMD_GETFAMILY);

        let reply = finish_genl_msg(GENL_ID_CTRL, 0, 7, 1, |buf| {
            push_nla(buf, CTRL_ATTR_FAMILY_NAME, b"nl80211\0");
            push_nla(buf, CTRL_ATTR_FAMILY_ID, &34u16.to_ne_bytes());
        });
        assert_eq!(parse_ctrl_family_id(&reply, 7), Some(34));
        assert_eq!(parse_ctrl_family_id(&reply, 99), None);
    }

    #[test]
    fn parse_station_signal_and_tx_rx_bitrates() {
        let family = 34u16;
        let req = build_get_station_msg(family, 12, 3);
        assert_eq!(read_u16_ne(&req[4..6]), Some(family));
        assert_eq!(read_u16_ne(&req[6..8]), Some(NLM_F_REQUEST | NLM_F_DUMP));
        assert_eq!(req[NLMSG_HDRLEN], NL80211_CMD_GET_STATION);

        // Nested TX bitrate (BITRATE32 = 1376 -> 137.6 Mb/s) and RX bitrate (BITRATE32 = 1548 -> 154.8 Mb/s)
        let mut tx_attrs = Vec::new();
        push_nla(&mut tx_attrs, NL80211_RATE_INFO_BITRATE32, &1376u32.to_ne_bytes());
        let mut rx_attrs = Vec::new();
        push_nla(&mut rx_attrs, NL80211_RATE_INFO_BITRATE32, &1548u32.to_ne_bytes());
        let mut sta_attrs = Vec::new();
        push_nla(&mut sta_attrs, NL80211_STA_INFO_SIGNAL, &[(-45i8) as u8]);
        push_nla(&mut sta_attrs, NL80211_STA_INFO_SIGNAL_AVG, &[(-48i8) as u8]);
        push_nla(&mut sta_attrs, NL80211_STA_INFO_TX_BITRATE | 0x8000, &tx_attrs);
        push_nla(&mut sta_attrs, NL80211_STA_INFO_RX_BITRATE | 0x8000, &rx_attrs);

        let mut body = vec![19, 1, 0, 0]; // NL80211_CMD_NEW_STATION
        push_nla(&mut body, NL80211_ATTR_STA_INFO | 0x8000, &sta_attrs);

        let mut stream = Vec::new();
        push_raw_nlmsg(&mut stream, family, NLM_F_MULTI, 12, &body);
        push_raw_nlmsg(&mut stream, NLMSG_DONE, NLM_F_MULTI, 12, &0i32.to_ne_bytes());

        let mut phy = WifiPhy::default();
        assert!(parse_station_reply(&stream, family, 12, &mut phy));
        assert_eq!(phy.rssi_dbm, Some(-45));
        assert_eq!(phy.rate_mbps, Some(137.6));
    }

    #[test]
    fn parse_station_falls_back_to_avg_signal_and_legacy_rx_bitrate() {
        let family = 34u16;
        let mut rx_attrs = Vec::new();
        // Legacy u16 BITRATE (8667 -> 866.7 Mb/s)
        push_nla(&mut rx_attrs, NL80211_RATE_INFO_BITRATE, &8667u16.to_ne_bytes());
        let mut sta_attrs = Vec::new();
        // SIGNAL out of range (0 dBm) -> falls back to SIGNAL_AVG (-62 dBm)
        push_nla(&mut sta_attrs, NL80211_STA_INFO_SIGNAL, &[0u8]);
        push_nla(&mut sta_attrs, NL80211_STA_INFO_SIGNAL_AVG, &[(-62i8) as u8]);
        push_nla(&mut sta_attrs, NL80211_STA_INFO_RX_BITRATE | 0x8000, &rx_attrs);

        let mut body = vec![19, 1, 0, 0];
        push_nla(&mut body, NL80211_ATTR_STA_INFO | 0x8000, &sta_attrs);

        let mut stream = Vec::new();
        push_raw_nlmsg(&mut stream, family, NLM_F_MULTI, 5, &body);
        let mut phy = WifiPhy::default();
        // Not done yet (NLM_F_MULTI without NLMSG_DONE)
        assert!(!parse_station_reply(&stream, family, 5, &mut phy));
        assert_eq!(phy.rssi_dbm, Some(-62));
        assert_eq!(phy.rate_mbps, Some(866.7));

        // Follow-up NLMSG_DONE terminates the dump
        let mut done = Vec::new();
        push_raw_nlmsg(&mut done, NLMSG_DONE, NLM_F_MULTI, 5, &0i32.to_ne_bytes());
        assert!(parse_station_reply(&done, family, 5, &mut phy));
    }

    #[test]
    fn malformed_or_truncated_netlink_does_not_panic() {
        let mut phy = WifiPhy::default();
        assert!(!parse_station_reply(&[], 34, 1, &mut phy));
        assert!(parse_station_reply(&[4, 0, 0, 0, 34, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0], 34, 1, &mut phy));
        assert_eq!(phy, WifiPhy::default());
        assert_eq!(parse_ctrl_family_id(&[0xff; 24], 1), None);
    }
}
