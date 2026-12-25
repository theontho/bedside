use super::*;

// ---------------------------------------------------------------- dlsym tables

pub(super) fn dl_open(path: &CStr) -> Option<*mut c_void> {
    // SAFETY: valid path string; RTLD_LAZY.
    let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY) };
    (!h.is_null()).then_some(h)
}

use crate::sys::dlsym as dl_sym;

pub(super) type D = CFTypeRef;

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
    pub(super) r: IOReport,
    pub(super) sub: *const c_void,
    pub(super) chans: Cf,
    pub(super) _subbed: Option<Cf>,
    pub(super) k_channels: Cf,
    pub(super) items: Vec<CFTypeRef>,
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
    pub(super) cls: *mut c_void,
    pub(super) sel_shared: *mut c_void,
    pub(super) sel_interface: *mut c_void,
    pub(super) sel_power_on: *mut c_void,
    pub(super) sel_wlan_channel: *mut c_void,
    pub(super) sel_ch_num: *mut c_void,
    pub(super) sel_ch_band: *mut c_void,
    pub(super) sel_ch_width: *mut c_void,
    pub(super) sel_phy_mode: *mut c_void,
    pub(super) sel_rssi: *mut c_void,
    pub(super) sel_noise: *mut c_void,
    pub(super) sel_tx_rate: *mut c_void,
    pub(super) msg_id: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void,
    pub(super) msg_bool: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u8,
    pub(super) msg_isize: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize,
    pub(super) msg_f64: unsafe extern "C" fn(*mut c_void, *mut c_void) -> f64,
    pub(super) pool_push: unsafe extern "C" fn() -> *mut c_void,
    pub(super) pool_pop: unsafe extern "C" fn(*mut c_void),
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
