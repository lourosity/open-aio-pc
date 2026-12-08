use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use oaio_core::{
    Control, ControlKind, Device, DeviceCategory, DeviceInfo, Driver, ScanCtx, Settings, Value,
};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

use crate::forza_telemetry::{
    ForzaConfig, global_forza_bridge, global_forza_snapshot, led_mask_from_count,
};
use crate::hid_win::WinHidDevice;

const G29_DI_FFB_CLSID: &str = "{1ED6DDBB-0401-4498-A093-7D249203200C}";

fn locate_g29_ffb_dll_source() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("oaio_g29_ffb.dll"));
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join("oaio_g29_ffb.dll"));
        }
    }
    candidates.push(PathBuf::from(r"target\release\oaio_g29_ffb.dll"));
    candidates.push(PathBuf::from(r"target\debug\oaio_g29_ffb.dll"));
    candidates.into_iter().find(|p| p.is_file())
}

fn installed_g29_ffb_dll_path() -> PathBuf {
    Settings::config_dir()
        .join("drivers")
        .join("oaio_g29_ffb.dll")
}

/// Checks whether the companion `oaio_g29_ffb.dll` has a newer local build or missing HKCU COM link.
pub fn g29_ffb_dll_needs_update() -> (bool, String) {
    let dst = installed_g29_ffb_dll_path();
    let src = locate_g29_ffb_dll_source();
    if let Some(src_path) = &src {
        let content_differs = match (fs::read(src_path), fs::read(&dst)) {
            (Ok(a), Ok(b)) => a != b,
            (Ok(_), Err(_)) => true,
            _ => false,
        };
        if content_differs {
            return (
                true,
                format!(
                    "Newer oaio_g29_ffb.dll build ready ({})",
                    src_path.display()
                ),
            );
        }
    }
    if !dst.is_file() {
        return (
            true,
            "Companion FFB DLL not yet installed to AppData".to_owned(),
        );
    }

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let inproc_sub = format!(r"Software\Classes\CLSID\{G29_DI_FFB_CLSID}\InprocServer32");
    let registered_ok = hkcu
        .open_subkey_with_flags(&inproc_sub, KEY_READ)
        .and_then(|k| k.get_value::<String, _>(""))
        .is_ok_and(|val| PathBuf::from(val.trim()) == dst);
    if !registered_ok {
        return (
            true,
            "DirectInput FFB COM registration needs repair".to_owned(),
        );
    }

    (false, format!("Active & current ({})", dst.display()))
}

/// Returns a concise size/location hint for the active `oaio_g29_ffb.dll`.
pub fn installed_g29_ffb_dll_version_hint() -> Option<String> {
    let dst = installed_g29_ffb_dll_path();
    let active = if dst.is_file() {
        dst
    } else {
        locate_g29_ffb_dll_source()?
    };
    let bytes = fs::metadata(&active).ok()?.len();
    Some(format!(
        "{} KB • {}",
        (bytes / 1024).max(1),
        active.file_name().and_then(|n| n.to_str()).unwrap_or("oaio_g29_ffb.dll")
    ))
}

/// Copies `oaio_g29_ffb.dll` into `%APPDATA%\OpenAIO\drivers\` and registers it under `HKCU`
/// so DirectInput games (Forza Horizon 5, Assetto Corsa, iRacing, etc.) initialize G29 FFB without G HUB.
pub fn ensure_g29_dinput_ffb_registered() -> Result<String> {
    let dst = installed_g29_ffb_dll_path();
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).context("create OpenAIO drivers directory")?;
    }

    if let Some(src) = locate_g29_ffb_dll_source() {
        let needs_copy = match (fs::read(&src), fs::read(&dst)) {
            (Ok(a), Ok(b)) => a != b,
            (Ok(_), Err(_)) => true,
            _ => false,
        };
        if needs_copy && fs::copy(&src, &dst).is_err() {
            // If an open game is holding `oaio_g29_ffb.dll` loaded in memory, rename it aside first.
            let old = dst.with_extension("dll.old");
            let _ = fs::remove_file(&old);
            if fs::rename(&dst, &old).is_ok() {
                let _ = fs::copy(&src, &dst);
            }
            if !dst.is_file() {
                bail!(
                    "Failed installing G29 DirectInput FFB DLL to {}",
                    dst.display()
                );
            }
        }
    }

    let active_dll = if dst.is_file() {
        dst
    } else if let Some(src) = locate_g29_ffb_dll_source() {
        src
    } else {
        bail!(
            "oaio_g29_ffb.dll not found next to open-aio.exe or in {}",
            dst.display()
        );
    };

    let dll_str = active_dll.to_string_lossy().into_owned();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let clsid_sub = format!(r"Software\Classes\CLSID\{G29_DI_FFB_CLSID}");
    let (clsid_key, _) = hkcu
        .create_subkey(&clsid_sub)
        .context("register G29 FFB COM CLSID under HKCU")?;
    clsid_key.set_value("", &"OpenAIO Logitech G29 DirectInput Force Feedback Driver")?;

    let (inproc_key, _) = clsid_key
        .create_subkey("InprocServer32")
        .context("register G29 FFB InprocServer32 under HKCU")?;
    inproc_key.set_value("", &dll_str)?;
    inproc_key.set_value("ThreadingModel", &"Both")?;

    let oem_ffb_sub = r"System\CurrentControlSet\Control\MediaProperties\PrivateProperties\Joystick\OEM\VID_046D&PID_C24F\OEMForceFeedback";
    let (oem_key, _) = hkcu
        .create_subkey(oem_ffb_sub)
        .context("ensure G29 OEMForceFeedback CLSID key")?;
    oem_key.set_value("CLSID", &G29_DI_FFB_CLSID)?;

    Ok(format!(
        "Registered ({dll_str}) — Restart open games once to activate FFB"
    ))
}

const OEM_FFB_REG_PATH: &str = r"System\CurrentControlSet\Control\MediaProperties\PrivateProperties\Joystick\OEM\VID_046D&PID_C24F\OEMForceFeedback";

#[derive(Debug, Clone, Copy)]
struct FfbTuningValues {
    overall_gain: u32,
    min_force: u32,
    spring_scale: u32,
    damper_scale: u32,
    invert: bool,
}

impl Default for FfbTuningValues {
    fn default() -> Self {
        Self {
            overall_gain: 100,
            min_force: 0,
            spring_scale: 100,
            damper_scale: 100,
            invert: false,
        }
    }
}

fn read_ffb_tuning_from_registry() -> FfbTuningValues {
    let mut t = FfbTuningValues::default();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey_with_flags(OEM_FFB_REG_PATH, KEY_READ) else {
        return t;
    };
    if let Ok(v) = key.get_value::<u32, _>("OverallGainPct") {
        t.overall_gain = v.clamp(10, 150);
    }
    if let Ok(v) = key.get_value::<u32, _>("MinForcePct") {
        t.min_force = v.min(20);
    }
    if let Ok(v) = key.get_value::<u32, _>("SpringScalePct") {
        t.spring_scale = v.min(150);
    }
    if let Ok(v) = key.get_value::<u32, _>("DamperScalePct") {
        t.damper_scale = v.min(150);
    }
    if let Ok(v) = key.get_value::<u32, _>("InvertForces") {
        t.invert = v != 0;
    }
    t
}

fn write_ffb_tuning_to_registry(t: FfbTuningValues) -> Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey_with_flags(OEM_FFB_REG_PATH, KEY_WRITE)
        .context("open G29 OEMForceFeedback registry key")?;
    key.set_value("OverallGainPct", &t.overall_gain.clamp(10, 150))?;
    key.set_value("MinForcePct", &t.min_force.min(20))?;
    key.set_value("SpringScalePct", &t.spring_scale.min(150))?;
    key.set_value("DamperScalePct", &t.damper_scale.min(150))?;
    key.set_value("InvertForces", &u32::from(t.invert))?;
    Ok(())
}

pub fn inspect_g29_ffb_status() -> String {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let inproc_path = format!(r"Software\Classes\CLSID\{G29_DI_FFB_CLSID}\InprocServer32");
    let registered_dll = hkcu
        .open_subkey_with_flags(&inproc_path, KEY_READ)
        .ok()
        .and_then(|k| k.get_value::<String, _>("").ok())
        .unwrap_or_default();
    if !registered_dll.is_empty() && Path::new(&registered_dll).is_file() {
        format!("Active ({registered_dll}) — Restart game once if freshly installed")
    } else {
        "Not Registered — Click 'Repair / Re-register DirectInput FFB Driver'".to_owned()
    }
}

pub const LOGITECH_VID: u16 = 0x046D;
/// Logitech G29 in Native 900-degree Force Feedback mode (physical switch on PS3, or mode-switched).
pub const G29_NATIVE_PID: u16 = 0xC24F;
/// Logitech G29 in PS4 DualShock-4 HID compatibility mode (physical switch on PS4 without mode-switch).
pub const G29_PS4_PID: u16 = 0xC260;
/// Logitech Driving Force EX / G29 initial boot compatibility PID before `EXT_CMD9` switch.
pub const G29_DFEX_PID: u16 = 0xC294;

const G29_DEVICE_ID: &str = "g29:logitech-g29";
const G29_SUPPORT_URL: &str =
    "https://support.logi.com/hc/en-us/articles/360024840473--Downloads-G29-Driving-Force-Racing-Wheel";

/// Native `046D:C24F` (`MI_00`, `0001:0004`) Output Report length on Windows:
/// 1 byte Report ID (`0x00`) + 16 payload bytes (`95 10` in HID descriptor) = 17 bytes.
pub const G29_NATIVE_OUT_REPORT_LEN: usize = 17;
/// Native `046D:C24F` (`MI_00`, `0001:0004`) Input Report length with Report ID `0x00` = 13 bytes.
pub const G29_NATIVE_IN_REPORT_LEN: usize = 13;

/// Build 7-byte G29 rotation range report (40..=900 degrees).
pub fn build_range_report(range: u16) -> [u8; 7] {
    let clamped = range.clamp(40, 900);
    [
        0xF8,
        0x81,
        (clamped & 0xFF) as u8,
        (clamped >> 8) as u8,
        0,
        0,
        0,
    ]
}

/// Build 7-byte G29 autocenter report sequence (`hid-lg4ff` algorithm).
pub fn build_autocenter_reports(magnitude: u16) -> Vec<[u8; 7]> {
    if magnitude == 0 {
        return vec![[0xF5, 0, 0, 0, 0, 0, 0]];
    }
    let m = u32::from(magnitude);
    let (mut a, b) = if m <= 0xAAAA {
        (0x0C * m, 0x80 * m)
    } else {
        (
            0x0C * 0xAAAA + 0x06 * (m - 0xAAAA),
            0x80 * 0xAAAA + 0xFF * (m - 0xAAAA),
        )
    };
    a >>= 1;
    let expand_a = (a / 0xAAAA) as u8;
    let strength = (b / 0xAAAA) as u8;
    vec![
        [0xFE, 0x0D, expand_a, expand_a, strength, 0, 0],
        [0x14, 0, 0, 0, 0, 0, 0],
    ]
}

pub fn build_autocenter_custom_reports(
    enabled: bool,
    strength_pct: f64,
    ramp_pct: f64,
) -> Vec<[u8; 7]> {
    if !enabled || strength_pct <= 0.5 {
        return vec![[0xF5, 0, 0, 0, 0, 0, 0]];
    }
    let strength = ((strength_pct.clamp(0.0, 100.0) / 100.0) * 255.0).round() as u8;
    let slope = ((ramp_pct.clamp(10.0, 100.0) / 100.0) * 7.0)
        .round()
        .clamp(1.0, 7.0) as u8;
    vec![
        [0xFE, 0x0D, slope, slope, strength, 0, 0],
        [0x14, 0, 0, 0, 0, 0, 0],
    ]
}

/// Build 7-byte G29 rev LED bitmask report (bits 0..=4).
pub fn build_rev_leds_report(mask: u8) -> [u8; 7] {
    [0xF8, 0x12, mask & 0x1F, 0, 0, 0, 1]
}

/// Build 7-byte G29 stop-all-forces report (`0xF3`).
pub fn build_stop_forces_report() -> [u8; 7] {
    [0xF3, 0, 0, 0, 0, 0, 0]
}

/// Build 7-byte `lg4ff_mode_switch_ext09_g29` sequence to switch G29 into native `046D:C24F` mode.
pub fn build_native_mode_switch_reports() -> [[u8; 7]; 2] {
    [
        [0xF8, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        [0xF8, 0x09, 0x05, 0x01, 0x01, 0x00, 0x00],
    ]
}

/// Build the full 17-byte Windows HID Output Report for `046D:C24F` (`MI_00`, `0001:0004`).
pub fn build_native_output_packet(cmd: &[u8; 7]) -> [u8; G29_NATIVE_OUT_REPORT_LEN] {
    let mut out = [0u8; G29_NATIVE_OUT_REPORT_LEN];
    out[0] = 0x00;
    out[1..8].copy_from_slice(cmd);
    out
}

fn prepend_report_id(report_id: u8, cmd: &[u8; 7]) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0] = report_id;
    out[1..].copy_from_slice(cmd);
    out
}

/// Parse a native `046D:C24F` (`MI_00`) input report (`13` bytes with `0x00` Report ID, or `12` bytes stripped).
/// Returns `(steering_0_to_1, throttle_0_to_1, brake_0_to_1, clutch_0_to_1)`.
pub fn parse_native_g29_input(buf: &[u8]) -> Option<(f64, f64, f64, f64)> {
    parse_native_g29_full(buf).map(|p| (p.0, p.1, p.2, p.3))
}

/// Full native `046D:C24F` (`MI_00`) decode returning `(steering, throttle, brake, clutch, buttons_mask, hat)`.
pub fn parse_native_g29_full(buf: &[u8]) -> Option<(f64, f64, f64, f64, u32, u8)> {
    let payload = if buf.len() == G29_NATIVE_IN_REPORT_LEN && buf[0] == 0x00 {
        &buf[1..G29_NATIVE_IN_REPORT_LEN]
    } else if buf.len() == 12 {
        &buf[..12]
    } else if buf.len() > G29_NATIVE_IN_REPORT_LEN && buf[0] == 0x00 {
        &buf[1..13]
    } else {
        return None;
    };

    let raw_btns = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let hat = (raw_btns & 0x0F) as u8;
    let buttons_mask = (raw_btns >> 4) & 0x01FF_FFFF;

    let steer_u16 = u16::from_le_bytes([payload[4], payload[5]]);
    let steering = (f64::from(steer_u16) / 65535.0).clamp(0.0, 1.0);
    let throttle = (f64::from(255u8.saturating_sub(payload[6])) / 255.0).clamp(0.0, 1.0);
    let brake = (f64::from(255u8.saturating_sub(payload[7])) / 255.0).clamp(0.0, 1.0);
    let clutch = (f64::from(255u8.saturating_sub(payload[8])) / 255.0).clamp(0.0, 1.0);
    Some((steering, throttle, brake, clutch, buttons_mask, hat))
}

fn format_g29_buttons(buttons_mask: u32, hat: u8) -> String {
    const NAMES: [&str; 25] = [
        "1 (Cross)",
        "2 (Square)",
        "3 (Circle)",
        "4 (Triangle)",
        "5 (R-Paddle)",
        "6 (L-Paddle)",
        "7 (R2)",
        "8 (L2)",
        "9 (Share)",
        "10 (Options)",
        "11 (R3)",
        "12 (L3)",
        "13 (Gear 1)",
        "14 (Gear 2)",
        "15 (Gear 3)",
        "16 (Gear 4)",
        "17 (Gear 5)",
        "18 (Gear 6)",
        "19 (Gear R)",
        "20 (+)",
        "21 (-)",
        "22 (Dial CW)",
        "23 (Dial CCW)",
        "24 (Enter)",
        "25 (PS)",
    ];
    let mut active = Vec::new();
    match hat {
        0 => active.push("D-Pad N"),
        1 => active.push("D-Pad NE"),
        2 => active.push("D-Pad E"),
        3 => active.push("D-Pad SE"),
        4 => active.push("D-Pad S"),
        5 => active.push("D-Pad SW"),
        6 => active.push("D-Pad W"),
        7 => active.push("D-Pad NW"),
        _ => {}
    }
    for (i, label) in NAMES.iter().enumerate() {
        if (buttons_mask & (1u32 << i)) != 0 {
            active.push(label);
        }
    }
    if active.is_empty() {
        "None".to_owned()
    } else {
        active.join(", ")
    }
}

fn format_bcd_release(bcd: u16) -> Option<String> {
    if bcd == 0 {
        return None;
    }
    let maj_hi = (bcd >> 12) & 0xF;
    let maj_lo = (bcd >> 8) & 0xF;
    let min_hi = (bcd >> 4) & 0xF;
    let min_lo = bcd & 0xF;
    if maj_hi <= 9 && maj_lo <= 9 && min_hi <= 9 && min_lo <= 9 {
        Some(format!("v{}{}.{}{}", maj_hi, maj_lo, min_hi, min_lo))
    } else {
        Some(format!("0x{bcd:04X}"))
    }
}

enum G29Connection {
    NativeC24F {
        path: CString,
        write_dev: Option<WinHidDevice>,
        hid_dev: Option<hidapi::HidDevice>,
        win_dev: Option<WinHidDevice>,
    },
    Ps4C260 {
        joy_path: CString,
        vendor_path: Option<CString>,
        hid_dev: Option<hidapi::HidDevice>,
        win_dev: Option<WinHidDevice>,
    },
    DfexC294 {
        path: CString,
    },
    Standby,
}

#[derive(Clone, Copy)]
struct G29Telemetry {
    steering: f64,
    throttle: f64,
    brake: f64,
    clutch: f64,
    buttons_mask: u32,
    hat: u8,
}

impl Default for G29Telemetry {
    fn default() -> Self {
        Self {
            steering: 0.5,
            throttle: 0.0,
            brake: 0.0,
            clutch: 0.0,
            buttons_mask: 0,
            hat: 0x08,
        }
    }
}

pub struct LogitechG29Device {
    info: DeviceInfo,
    conn: G29Connection,
    preset: String,
    range: u16,
    autocenter_enabled: bool,
    autocenter_pct: f64,
    autocenter_ramp_pct: f64,
    ffb_tuning: FfbTuningValues,
    rev_leds: u8,
    led_pattern: String,
    fh5_sync_enabled: bool,
    fh5_udp_port: u16,
    fh5_start_pct: f64,
    fh5_redline_pct: f64,
    fh5_shift_blink: bool,
    fh5_blink_hz: u8,
    fh5_auto_redline: bool,
    fh5_speed_unit: String,
    fh5_telemetry_ffb: bool,
    fh5_ffb_gain: f64,
    last_open_retry: Option<Instant>,
    last_sample_at: Option<Instant>,
    telemetry: G29Telemetry,
}

impl LogitechG29Device {
    fn is_native_ffb(&self) -> bool {
        matches!(self.conn, G29Connection::NativeC24F { .. })
    }

    fn native_path(&self) -> Option<CString> {
        match &self.conn {
            G29Connection::NativeC24F { path, .. } => Some(path.clone()),
            _ => None,
        }
    }

    fn sync_forza_bridge(&self) {
        global_forza_bridge().update_config(ForzaConfig {
            enabled: self.fh5_sync_enabled,
            port: self.fh5_udp_port,
            start_pct: self.fh5_start_pct,
            redline_pct: self.fh5_redline_pct,
            pattern: self.led_pattern.clone(),
            shift_blink: self.fh5_shift_blink,
            blink_hz: self.fh5_blink_hz,
            auto_redline: self.fh5_auto_redline,
            telemetry_ffb: self.fh5_telemetry_ffb,
            ffb_gain_pct: self.fh5_ffb_gain,
            g29_path: self.native_path(),
        });
    }

    fn write_reports(&mut self, reports: &[[u8; 7]]) -> Result<()> {
        let G29Connection::NativeC24F {
            path,
            write_dev,
            hid_dev,
            win_dev,
        } = &mut self.conn
        else {
            // In Standby or PS4/DFEX compatibility mode, keep profile settings cached in memory
            // and persisted in settings.toml so they auto-apply as soon as 046D:C24F is active.
            return Ok(());
        };

        if write_dev.is_none() {
            *write_dev = WinHidDevice::open_write_shared(path).ok();
        }
        if hid_dev.is_none()
            && let Ok(api) = hidapi::HidApi::new()
            && let Ok(d) = api.open_path(path)
        {
            let _ = d.set_blocking_mode(false);
            *hid_dev = Some(d);
        }
        if win_dev.is_none() {
            *win_dev = WinHidDevice::open_zero_access(path).ok();
        }

        for cmd in reports {
            let pkt17 = build_native_output_packet(cmd);
            let mut wrote = false;
            let mut last_err: Option<anyhow::Error> = None;

            // Prefer GENERIC_WRITE shared handle first so writes succeed even when a game holds DISCL_EXCLUSIVE.
            if let Some(wd) = write_dev.as_ref() {
                match wd.write_output_report(&pkt17) {
                    Ok(()) => wrote = true,
                    Err(e) => last_err = Some(e),
                }
            }

            if !wrote
                && let Some(dev) = hid_dev.as_ref()
            {
                match dev.write(&pkt17) {
                    Ok(_) => wrote = true,
                    Err(e) => last_err = Some(anyhow!("hidapi write failed on MI_00: {e}")),
                }
            }

            if !wrote
                && let Some(wh) = win_dev.as_ref()
            {
                match wh.set_output_report(&pkt17) {
                    Ok(()) => wrote = true,
                    Err(e) => last_err = Some(e),
                }
            }

            // Re-open once if handle went stale after USB calibration/re-enumeration.
            if !wrote {
                if let Ok(wd) = WinHidDevice::open_write_shared(path) {
                    if wd.write_output_report(&pkt17).is_ok() {
                        wrote = true;
                    }
                    *write_dev = Some(wd);
                }
                if !wrote
                    && let Ok(api) = hidapi::HidApi::new()
                    && let Ok(d) = api.open_path(path)
                {
                    let _ = d.set_blocking_mode(false);
                    if d.write(&pkt17).is_ok() {
                        wrote = true;
                    }
                    *hid_dev = Some(d);
                }
                if !wrote
                    && let Ok(wh) = WinHidDevice::open_zero_access(path)
                {
                    if wh.set_output_report(&pkt17).is_ok() {
                        wrote = true;
                    }
                    *win_dev = Some(wh);
                }
            }

            if !wrote {
                return Err(last_err.unwrap_or_else(|| {
                    anyhow!(
                        "unable to write 17-byte G29 HID output report to 046D:C24F MI_00 (close Logitech G HUB if open)"
                    )
                }));
            }
        }
        Ok(())
    }

    fn try_switch_to_native(&self) -> Result<()> {
        let api = hidapi::HidApi::new().context("create hidapi handle")?;
        let cmds = build_native_mode_switch_reports();

        match &self.conn {
            G29Connection::NativeC24F { .. } => Ok(()),
            G29Connection::DfexC294 { path } => {
                let dev = api
                    .open_path(path)
                    .context("open G29 compatibility HID interface")?;
                for cmd in &cmds {
                    let pkt = prepend_report_id(0x00, cmd);
                    dev.write(&pkt)
                        .context("send G29 EXT_CMD9 mode switch report")?;
                }
                Ok(())
            }
            G29Connection::Ps4C260 {
                joy_path,
                vendor_path,
                ..
            } => {
                let mut switched = false;
                for candidate in [vendor_path.as_ref(), Some(joy_path)].into_iter().flatten() {
                    if let Ok(dev) = api.open_path(candidate) {
                        let pkt0 = prepend_report_id(0x30, &cmds[0]);
                        let pkt1 = prepend_report_id(0x30, &cmds[1]);
                        if dev.write(&pkt0).is_ok() && dev.write(&pkt1).is_ok() {
                            switched = true;
                            break;
                        }
                    }
                }
                if switched {
                    Ok(())
                } else {
                    bail!(
                        "Windows HID blocks raw Report ID 0x30 in PS4 mode — flip the physical toggle switch on top of the G29 wheel hub from 'PS4' to 'PS3' to switch directly into Native 900 deg FFB mode (046D:C24F)"
                    )
                }
            }
            G29Connection::Standby => bail!("Logitech G29 is unplugged"),
        }
    }

    fn apply_autocenter(&mut self) -> Result<()> {
        let reports = build_autocenter_custom_reports(
            self.autocenter_enabled,
            self.autocenter_pct,
            self.autocenter_ramp_pct,
        );
        self.write_reports(&reports)
    }

    fn sample_telemetry(&mut self) {
        if self
            .last_sample_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(2))
        {
            return;
        }
        self.last_sample_at = Some(Instant::now());

        let allow_reopen = self
            .last_open_retry
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(3));

        match &mut self.conn {
            G29Connection::NativeC24F {
                path,
                hid_dev,
                win_dev,
                ..
            } => {
                if hid_dev.is_none() && allow_reopen {
                    self.last_open_retry = Some(Instant::now());
                    if let Ok(api) = hidapi::HidApi::new()
                        && let Ok(d) = api.open_path(path)
                    {
                        let _ = d.set_blocking_mode(false);
                        *hid_dev = Some(d);
                    }
                }
                if win_dev.is_none() {
                    *win_dev = WinHidDevice::open_zero_access(path).ok();
                }

                // 1. Drain queued interrupt IN reports from persistent non-blocking handle so rapid
                // wheel/pedal movements have zero lag.
                let mut got_packet = false;
                if let Some(dev) = hid_dev.as_ref() {
                    let mut buf = [0u8; 64];
                    while let Ok(n) = dev.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        if let Some((s, t, b, c, btns, hat)) = parse_native_g29_full(&buf[..n]) {
                            self.telemetry = G29Telemetry {
                                steering: s,
                                throttle: t,
                                brake: b,
                                clutch: c,
                                buttons_mask: btns,
                                hat,
                            };
                            got_packet = true;
                        }
                    }
                }

                // 2. Fallback to synchronous `HidD_GetInputReport` (13 bytes) so exact wheel & pedal
                // positions also read immediately when stationary!
                if !got_packet
                    && let Some(wh) = win_dev.as_ref()
                {
                    let mut buf = [0u8; G29_NATIVE_IN_REPORT_LEN];
                    if wh.get_input_report(&mut buf).is_ok()
                        && let Some((s, t, b, c, btns, hat)) = parse_native_g29_full(&buf)
                    {
                        self.telemetry = G29Telemetry {
                            steering: s,
                            throttle: t,
                            brake: b,
                            clutch: c,
                            buttons_mask: btns,
                            hat,
                        };
                    }
                }
            }
            G29Connection::Ps4C260 {
                joy_path,
                hid_dev,
                win_dev,
                ..
            } => {
                if hid_dev.is_none() && allow_reopen {
                    self.last_open_retry = Some(Instant::now());
                    if let Ok(api) = hidapi::HidApi::new()
                        && let Ok(d) = api.open_path(joy_path)
                    {
                        let _ = d.set_blocking_mode(false);
                        *hid_dev = Some(d);
                    }
                }
                if win_dev.is_none() {
                    *win_dev = WinHidDevice::open_zero_access(joy_path).ok();
                }

                let mut got_packet = false;
                if let Some(dev) = hid_dev.as_ref() {
                    let mut buf = [0u8; 64];
                    while let Ok(n) = dev.read(&mut buf) {
                        if n < 10 {
                            break;
                        }
                        let off = usize::from(buf[0] == 0x01);
                        if n > off + 8 {
                            self.telemetry.steering =
                                (f64::from(buf[off]) / 255.0).clamp(0.0, 1.0);
                            self.telemetry.brake =
                                (f64::from(buf[off + 7]) / 255.0).clamp(0.0, 1.0);
                            self.telemetry.throttle =
                                (f64::from(buf[off + 8]) / 255.0).clamp(0.0, 1.0);
                            got_packet = true;
                        }
                    }
                }

                if !got_packet
                    && let Some(wh) = win_dev.as_ref()
                {
                    let mut buf = [0u8; 64];
                    buf[0] = 0x01;
                    if wh.get_input_report(&mut buf).is_ok() {
                        self.telemetry.steering = (f64::from(buf[1]) / 255.0).clamp(0.0, 1.0);
                        self.telemetry.brake = (f64::from(buf[8]) / 255.0).clamp(0.0, 1.0);
                        self.telemetry.throttle = (f64::from(buf[9]) / 255.0).clamp(0.0, 1.0);
                    }
                }
            }
            G29Connection::DfexC294 { .. } | G29Connection::Standby => {}
        }
    }
}

impl Device for LogitechG29Device {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn controls(&self) -> Vec<Control> {
        let mut ctrls = vec![Control {
            id: "connection_state".to_owned(),
            label: "Wheel Operating Mode".to_owned(),
            group: "Device Status".to_owned(),
            kind: ControlKind::ReadOnly,
            writable: false,
        }];

        if matches!(
            self.conn,
            G29Connection::Ps4C260 { .. } | G29Connection::DfexC294 { .. }
        ) {
            ctrls.push(Control {
                id: "switch_native_mode".to_owned(),
                label: "Switch Wheel to Native 900 deg FFB Mode (046D:C24F)".to_owned(),
                group: "Device Status".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            });
        }

        ctrls.extend([
            Control {
                id: "wheel_preset".to_owned(),
                label: "Sim Discipline Preset".to_owned(),
                group: "Quick Profiles".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        (
                            "gt_900".to_owned(),
                            "GT / Road Car (900° • 25% Center)".to_owned(),
                        ),
                        (
                            "rally_540".to_owned(),
                            "Rally / Drift (540° • 15% Center)".to_owned(),
                        ),
                        (
                            "f1_360".to_owned(),
                            "Formula / F1 (360° • 35% Center)".to_owned(),
                        ),
                        (
                            "kart_270".to_owned(),
                            "Kart / Arcade (270° • 40% Center)".to_owned(),
                        ),
                        ("custom".to_owned(), "Custom Configuration".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "range".to_owned(),
                label: "Steering Lock-to-Lock Range".to_owned(),
                group: "Steering Geometry".to_owned(),
                kind: ControlKind::Slider {
                    min: 40.0,
                    max: 900.0,
                    step: 10.0,
                    unit: "deg".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "ffb_driver_status".to_owned(),
                label: "Windows DirectInput FFB Driver".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "autocenter_enabled".to_owned(),
                label: "Desktop Autocenter Spring".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "autocenter".to_owned(),
                label: "Autocenter Strength".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.0,
                    max: 100.0,
                    step: 1.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "autocenter_ramp".to_owned(),
                label: "Centering Ramp Tightness".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Slider {
                    min: 10.0,
                    max: 100.0,
                    step: 5.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "test_ffb_jolt".to_owned(),
                label: "Test Force Feedback Motor Pulse".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Action,
                writable: self.is_native_ffb(),
            },
            Control {
                id: "release_autocenter".to_owned(),
                label: "Release Desktop Centering Spring (For Game FFB)".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "stop_forces".to_owned(),
                label: "Release / Stop Active FFB Forces".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Action,
                writable: self.is_native_ffb(),
            },
            Control {
                id: "reinstall_ffb_driver".to_owned(),
                label: "Repair / Re-register DirectInput FFB Driver".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "optimize_performance".to_owned(),
                label: "Optimize G29 FFB & FH5 Telemetry".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "ffb_overall_gain".to_owned(),
                label: "In-Game FFB Overall Gain (Live Driver)".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Slider {
                    min: 10.0,
                    max: 150.0,
                    step: 5.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "ffb_min_force".to_owned(),
                label: "Minimum Force Gear Deadzone Boost".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.0,
                    max: 20.0,
                    step: 1.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "ffb_spring_scale".to_owned(),
                label: "In-Game Spring Effect Scale".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.0,
                    max: 150.0,
                    step: 5.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "ffb_damper_scale".to_owned(),
                label: "In-Game Damper & Friction Scale".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.0,
                    max: 150.0,
                    step: 5.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "ffb_invert".to_owned(),
                label: "Invert DirectInput Force Polarity".to_owned(),
                group: "Force Feedback".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "led_pattern".to_owned(),
                label: "RPM LED Pattern".to_owned(),
                group: "RPM Tachometer LEDs".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("bar".to_owned(), "Progressive Bar (1-5)".to_owned()),
                        ("center".to_owned(), "Outer-to-Center".to_owned()),
                        ("all".to_owned(), "All 5 LEDs On".to_owned()),
                        ("off".to_owned(), "LEDs Disabled".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "rev_leds".to_owned(),
                label: "Active Rev LEDs".to_owned(),
                group: "RPM Tachometer LEDs".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.0,
                    max: 5.0,
                    step: 1.0,
                    unit: "LEDs".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "test_leds".to_owned(),
                label: "Run Tachometer LED Sweep".to_owned(),
                group: "RPM Tachometer LEDs".to_owned(),
                kind: ControlKind::Action,
                writable: self.is_native_ffb(),
            },
            Control {
                id: "fh5_sync_enabled".to_owned(),
                label: "Sync Shift LEDs to Forza Horizon 5 (Data Out UDP)".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "fh5_udp_port".to_owned(),
                label: "Forza Data Out UDP Port".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Slider {
                    min: 1024.0,
                    max: 65535.0,
                    step: 1.0,
                    unit: String::new(),
                },
                writable: true,
            },
            Control {
                id: "fh5_start_pct".to_owned(),
                label: "Shift LED Activation Threshold".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Slider {
                    min: 40.0,
                    max: 85.0,
                    step: 5.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "fh5_redline_pct".to_owned(),
                label: "Redline / Upshift Flash Threshold".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Slider {
                    min: 80.0,
                    max: 100.0,
                    step: 2.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "fh5_shift_blink".to_owned(),
                label: "Flash All 5 LEDs at Redline".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "fh5_blink_hz".to_owned(),
                label: "Redline Flash Rate".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("5".to_owned(), "5 Hz (Gentle)".to_owned()),
                        ("10".to_owned(), "10 Hz (Standard)".to_owned()),
                        ("15".to_owned(), "15 Hz (Rapid Shift Alert)".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "fh5_auto_redline".to_owned(),
                label: "Auto-Redline Calibration (Learns Per-Car Limiter)".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "fh5_speed_unit".to_owned(),
                label: "Dash Speed Readout Units".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("both".to_owned(), "MPH + km/h".to_owned()),
                        ("mph".to_owned(), "MPH Only".to_owned()),
                        ("kmh".to_owned(), "km/h Only".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "fh5_reset_redline".to_owned(),
                label: "Reset Learned Car Redline".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "fh5_telemetry_ffb".to_owned(),
                label: "Supplemental Telemetry Force Feedback (Optional Overlays)".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "fh5_ffb_gain".to_owned(),
                label: "Telemetry FFB Strength".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Slider {
                    min: 10.0,
                    max: 100.0,
                    step: 5.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "fh5_status".to_owned(),
                label: "Forza Telemetry Stream Status".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "fh5_simulate_sweep".to_owned(),
                label: "Test Simulated Forza Rev Sweep (1,000 -> 8,500 RPM)".to_owned(),
                group: "Forza Horizon 5 RPM Telemetry Sync".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
        ]);

        if matches!(
            self.conn,
            G29Connection::NativeC24F { .. } | G29Connection::Ps4C260 { .. }
        ) {
            ctrls.extend([
                Control {
                    id: "steer_angle".to_owned(),
                    label: "Current Wheel Angle".to_owned(),
                    group: "Live Wheel & Pedal Telemetry".to_owned(),
                    kind: ControlKind::ReadOnly,
                    writable: false,
                },
                Control {
                    id: "active_buttons".to_owned(),
                    label: "Pressed Buttons & Paddles".to_owned(),
                    group: "Live Wheel & Pedal Telemetry".to_owned(),
                    kind: ControlKind::ReadOnly,
                    writable: false,
                },
                Control {
                    id: "steer_meter".to_owned(),
                    label: "Steering Position (0%=Left, 50%=Center, 100%=Right)".to_owned(),
                    group: "Live Wheel & Pedal Telemetry".to_owned(),
                    kind: ControlKind::Meter,
                    writable: false,
                },
                Control {
                    id: "throttle_meter".to_owned(),
                    label: "Throttle Pedal".to_owned(),
                    group: "Live Wheel & Pedal Telemetry".to_owned(),
                    kind: ControlKind::Meter,
                    writable: false,
                },
                Control {
                    id: "brake_meter".to_owned(),
                    label: "Brake Pedal".to_owned(),
                    group: "Live Wheel & Pedal Telemetry".to_owned(),
                    kind: ControlKind::Meter,
                    writable: false,
                },
            ]);
            if self.is_native_ffb() {
                ctrls.push(Control {
                    id: "clutch_meter".to_owned(),
                    label: "Clutch Pedal".to_owned(),
                    group: "Live Wheel & Pedal Telemetry".to_owned(),
                    kind: ControlKind::Meter,
                    writable: false,
                });
            }
        }
        ctrls
    }

    fn get(&mut self, id: &str) -> Result<Value> {
        match id {
            "connection_state" => {
                // Perform a real hardware input read when online so I/O latency reflects live USB round-trip!
                if matches!(
                    self.conn,
                    G29Connection::NativeC24F { .. } | G29Connection::Ps4C260 { .. }
                ) {
                    self.sample_telemetry();
                }
                Ok(Value::Text(match &self.conn {
                    G29Connection::NativeC24F { .. } => {
                        "Connected • Native 900 deg FFB Mode (046D:C24F MI_00)".to_owned()
                    }
                    G29Connection::Ps4C260 { .. } => {
                        "Connected in PS4 HID Mode (046D:C260) — Flip top wheel switch to 'PS3' for direct 900 deg Range, FFB & RPM LEDs (046D:C24F); profile below auto-applies!"
                            .to_owned()
                    }
                    G29Connection::DfexC294 { .. } => {
                        "Connected in DF-EX Boot Mode (046D:C294) — Click 'Switch Wheel to Native 900 deg FFB Mode' above"
                            .to_owned()
                    }
                    G29Connection::Standby => {
                        "Standby (Unplugged — configure profile below; settings auto-apply on USB connect)"
                            .to_owned()
                    }
                }))
            }
            "wheel_preset" => Ok(Value::Text(self.preset.clone())),
            "range" => Ok(Value::Int(i64::from(self.range))),
            "ffb_driver_status" => Ok(Value::Text(inspect_g29_ffb_status())),
            "autocenter_enabled" => Ok(Value::Bool(self.autocenter_enabled)),
            "autocenter" => Ok(Value::Float(self.autocenter_pct)),
            "autocenter_ramp" => Ok(Value::Float(self.autocenter_ramp_pct)),
            "ffb_overall_gain" => Ok(Value::Int(i64::from(self.ffb_tuning.overall_gain))),
            "ffb_min_force" => Ok(Value::Int(i64::from(self.ffb_tuning.min_force))),
            "ffb_spring_scale" => Ok(Value::Int(i64::from(self.ffb_tuning.spring_scale))),
            "ffb_damper_scale" => Ok(Value::Int(i64::from(self.ffb_tuning.damper_scale))),
            "ffb_invert" => Ok(Value::Bool(self.ffb_tuning.invert)),
            "led_pattern" => Ok(Value::Text(self.led_pattern.clone())),
            "rev_leds" => Ok(Value::Int(i64::from(self.rev_leds))),
            "fh5_sync_enabled" => Ok(Value::Bool(self.fh5_sync_enabled)),
            "fh5_udp_port" => Ok(Value::Int(i64::from(self.fh5_udp_port))),
            "fh5_start_pct" => Ok(Value::Float(self.fh5_start_pct)),
            "fh5_redline_pct" => Ok(Value::Float(self.fh5_redline_pct)),
            "fh5_shift_blink" => Ok(Value::Bool(self.fh5_shift_blink)),
            "fh5_blink_hz" => Ok(Value::Text(self.fh5_blink_hz.to_string())),
            "fh5_auto_redline" => Ok(Value::Bool(self.fh5_auto_redline)),
            "fh5_speed_unit" => Ok(Value::Text(self.fh5_speed_unit.clone())),
            "fh5_telemetry_ffb" => Ok(Value::Bool(self.fh5_telemetry_ffb)),
            "fh5_ffb_gain" => Ok(Value::Float(self.fh5_ffb_gain)),
            "fh5_status" => {
                let s = global_forza_snapshot();
                let msg = if let Some(err) = s.bind_error {
                    err
                } else if !s.enabled && !s.simulating {
                    "Sync Disabled — Toggle ON above & set FH5 Data Out IP: 127.0.0.1, Port: 5300".to_owned()
                } else if s.simulating {
                    format!("Simulating Sweep — Gear {} • {:.0} RPM", s.gear_text, s.current_rpm)
                } else if s.active_stream {
                    format!(
                        "LIVE FH5 Telemetry — Gear {} • {:.0}/{:.0} RPM • {:.0} MPH ({} pkts)",
                        s.gear_text, s.current_rpm, s.max_rpm, s.speed_mph, s.packets_received
                    )
                } else if s.bound_ok {
                    format!("Listening on UDP 0.0.0.0:{} (waiting for Forza Horizon 5…)", s.port)
                } else {
                    "Initializing UDP listener…".to_owned()
                };
                Ok(Value::Text(msg))
            }
            "steer_angle" => {
                self.sample_telemetry();
                let deg = (self.telemetry.steering - 0.5) * f64::from(self.range);
                Ok(Value::Text(format!("{deg:+.1} deg (of {} deg lock)", self.range)))
            }
            "active_buttons" => {
                self.sample_telemetry();
                Ok(Value::Text(format_g29_buttons(
                    self.telemetry.buttons_mask,
                    self.telemetry.hat,
                )))
            }
            "steer_meter" => {
                self.sample_telemetry();
                Ok(Value::Float(self.telemetry.steering))
            }
            "throttle_meter" => Ok(Value::Float(self.telemetry.throttle)),
            "brake_meter" => Ok(Value::Float(self.telemetry.brake)),
            "clutch_meter" => Ok(Value::Float(self.telemetry.clutch)),
            other => bail!("unknown G29 control '{other}'"),
        }
    }

    fn set(&mut self, id: &str, v: &Value) -> Result<()> {
        match id {
            "switch_native_mode" => self.try_switch_to_native(),
            "wheel_preset" => {
                let Value::Text(p) = v else {
                    bail!("expected preset string");
                };
                let (deg, center) = match p.as_str() {
                    "gt_900" => (900u16, 25.0),
                    "rally_540" => (540u16, 15.0),
                    "f1_360" => (360u16, 35.0),
                    "kart_270" => (270u16, 40.0),
                    "custom" => (self.range, self.autocenter_pct),
                    other => bail!("unknown G29 preset '{other}'"),
                };
                self.preset = p.clone();
                if p != "custom" {
                    self.range = deg;
                    self.autocenter_enabled = true;
                    self.autocenter_pct = center;
                    self.write_reports(&[build_range_report(deg)])?;
                    self.apply_autocenter()?;
                }
                Ok(())
            }
            "range" => {
                let deg = match v {
                    Value::Int(n) => (*n).clamp(40, 900) as u16,
                    Value::Float(f) => f.round().clamp(40.0, 900.0) as u16,
                    _ => bail!("expected integer or float degree range"),
                };
                self.write_reports(&[build_range_report(deg)])?;
                self.range = deg;
                self.preset = "custom".to_owned();
                Ok(())
            }
            "autocenter_enabled" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.autocenter_enabled = *b;
                self.apply_autocenter()
            }
            "autocenter" => {
                let pct = match v {
                    Value::Float(f) => f.clamp(0.0, 100.0),
                    Value::Int(n) => (*n as f64).clamp(0.0, 100.0),
                    _ => bail!("expected autocenter percentage"),
                };
                self.autocenter_pct = pct;
                self.preset = "custom".to_owned();
                self.apply_autocenter()
            }
            "autocenter_ramp" => {
                let pct = match v {
                    Value::Float(f) => f.clamp(10.0, 100.0),
                    Value::Int(n) => (*n as f64).clamp(10.0, 100.0),
                    _ => bail!("expected ramp percentage"),
                };
                self.autocenter_ramp_pct = pct;
                self.apply_autocenter()
            }
            "test_ffb_jolt" => {
                if !self.is_native_ffb() {
                    bail!(
                        "Switch G29 to Native FFB mode (PS3 switch / 046D:C24F) to test motor forces"
                    );
                }
                self.write_reports(&[[0xF5, 0, 0, 0, 0, 0, 0]])?;
                self.write_reports(&[[0x11, 0x00, 0x55, 0, 0, 0, 0]])?;
                thread::sleep(Duration::from_millis(110));
                self.write_reports(&[[0x1C, 0x00, 0xAA, 0, 0, 0, 0]])?;
                thread::sleep(Duration::from_millis(110));
                self.write_reports(&[build_stop_forces_report()])
            }
            "release_autocenter" => {
                self.autocenter_enabled = false;
                self.write_reports(&[[0xF5, 0, 0, 0, 0, 0, 0]])
            }
            "stop_forces" => self.write_reports(&[build_stop_forces_report()]),
            "reinstall_ffb_driver" => {
                let _ = ensure_g29_dinput_ffb_registered()?;
                write_ffb_tuning_to_registry(self.ffb_tuning)?;
                Ok(())
            }
            "optimize_performance" => {
                let _ = ensure_g29_dinput_ffb_registered()?;
                self.ffb_tuning.overall_gain = 100;
                if self.ffb_tuning.min_force < 8 {
                    self.ffb_tuning.min_force = 8;
                }
                self.ffb_tuning.spring_scale = 100;
                self.ffb_tuning.damper_scale = 85;
                self.ffb_tuning.invert = false;
                write_ffb_tuning_to_registry(self.ffb_tuning)?;
                self.range = 900;
                self.preset = "gt_900".to_owned();
                self.autocenter_enabled = false;
                self.fh5_auto_redline = true;
                self.fh5_shift_blink = true;
                self.sync_forza_bridge();
                if self.is_native_ffb() {
                    self.write_reports(&[
                        [0xF5, 0, 0, 0, 0, 0, 0],
                        build_range_report(900),
                    ])?;
                }
                Ok(())
            }
            "ffb_overall_gain" => {
                let val = match v {
                    Value::Int(n) => (*n).clamp(10, 150) as u32,
                    Value::Float(f) => f.round().clamp(10.0, 150.0) as u32,
                    _ => bail!("expected FFB gain percentage"),
                };
                self.ffb_tuning.overall_gain = val;
                write_ffb_tuning_to_registry(self.ffb_tuning)
            }
            "ffb_min_force" => {
                let val = match v {
                    Value::Int(n) => (*n).clamp(0, 20) as u32,
                    Value::Float(f) => f.round().clamp(0.0, 20.0) as u32,
                    _ => bail!("expected min force percentage"),
                };
                self.ffb_tuning.min_force = val;
                write_ffb_tuning_to_registry(self.ffb_tuning)
            }
            "ffb_spring_scale" => {
                let val = match v {
                    Value::Int(n) => (*n).clamp(0, 150) as u32,
                    Value::Float(f) => f.round().clamp(0.0, 150.0) as u32,
                    _ => bail!("expected spring scale percentage"),
                };
                self.ffb_tuning.spring_scale = val;
                write_ffb_tuning_to_registry(self.ffb_tuning)
            }
            "ffb_damper_scale" => {
                let val = match v {
                    Value::Int(n) => (*n).clamp(0, 150) as u32,
                    Value::Float(f) => f.round().clamp(0.0, 150.0) as u32,
                    _ => bail!("expected damper scale percentage"),
                };
                self.ffb_tuning.damper_scale = val;
                write_ffb_tuning_to_registry(self.ffb_tuning)
            }
            "ffb_invert" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.ffb_tuning.invert = *b;
                write_ffb_tuning_to_registry(self.ffb_tuning)
            }
            "led_pattern" => {
                let Value::Text(pat) = v else {
                    bail!("expected pattern string");
                };
                self.led_pattern = pat.clone();
                self.sync_forza_bridge();
                if self.fh5_sync_enabled {
                    return Ok(());
                }
                let mask = led_mask_from_count(self.rev_leds, &self.led_pattern);
                self.write_reports(&[build_rev_leds_report(mask)])
            }
            "rev_leds" => {
                let count = match v {
                    Value::Int(n) => (*n).clamp(0, 5) as u8,
                    Value::Float(f) => f.round().clamp(0.0, 5.0) as u8,
                    _ => bail!("expected rev LED count 0..=5"),
                };
                self.rev_leds = count;
                if self.fh5_sync_enabled {
                    return Ok(());
                }
                let mask = led_mask_from_count(self.rev_leds, &self.led_pattern);
                self.write_reports(&[build_rev_leds_report(mask)])
            }
            "test_leds" => {
                if !self.is_native_ffb() {
                    bail!(
                        "Switch G29 to Native FFB mode (PS3 switch / 046D:C24F) to drive RPM LEDs"
                    );
                }
                for mask in [0x01u8, 0x03, 0x07, 0x0F, 0x1F, 0x00] {
                    self.write_reports(&[build_rev_leds_report(mask)])?;
                    thread::sleep(Duration::from_millis(65));
                }
                let restore = led_mask_from_count(self.rev_leds, &self.led_pattern);
                self.write_reports(&[build_rev_leds_report(restore)])
            }
            "fh5_sync_enabled" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                let was = self.fh5_sync_enabled;
                self.fh5_sync_enabled = *b;
                self.sync_forza_bridge();
                if was && !*b && self.is_native_ffb() {
                    let restore = led_mask_from_count(self.rev_leds, &self.led_pattern);
                    let _ = self.write_reports(&[build_rev_leds_report(restore)]);
                }
                Ok(())
            }
            "fh5_udp_port" => {
                let port: u16 = match v {
                    Value::Text(s) => s
                        .trim()
                        .parse::<u16>()
                        .context("invalid UDP port")?
                        .clamp(1024, 65535),
                    Value::Int(n) => (*n).clamp(1024, 65535) as u16,
                    Value::Float(f) => f.round().clamp(1024.0, 65535.0) as u16,
                    _ => bail!("expected UDP port"),
                };
                self.fh5_udp_port = port;
                self.sync_forza_bridge();
                Ok(())
            }
            "fh5_telemetry_ffb" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.fh5_telemetry_ffb = *b;
                self.sync_forza_bridge();
                Ok(())
            }
            "fh5_ffb_gain" => {
                let pct = match v {
                    Value::Float(f) => f.clamp(10.0, 100.0),
                    Value::Int(n) => (*n as f64).clamp(10.0, 100.0),
                    _ => bail!("expected percentage"),
                };
                self.fh5_ffb_gain = pct;
                self.sync_forza_bridge();
                Ok(())
            }
            "fh5_start_pct" => {
                let pct = match v {
                    Value::Float(f) => f.clamp(35.0, 90.0),
                    Value::Int(n) => (*n as f64).clamp(35.0, 90.0),
                    _ => bail!("expected percentage"),
                };
                self.fh5_start_pct = pct;
                self.sync_forza_bridge();
                Ok(())
            }
            "fh5_redline_pct" => {
                let pct = match v {
                    Value::Float(f) => f.clamp(75.0, 100.0),
                    Value::Int(n) => (*n as f64).clamp(75.0, 100.0),
                    _ => bail!("expected percentage"),
                };
                self.fh5_redline_pct = pct;
                self.sync_forza_bridge();
                Ok(())
            }
            "fh5_shift_blink" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.fh5_shift_blink = *b;
                self.sync_forza_bridge();
                Ok(())
            }
            "fh5_blink_hz" => {
                let hz = match v {
                    Value::Text(s) => s.trim().parse::<u8>().unwrap_or(10),
                    Value::Int(n) => (*n).clamp(2, 25) as u8,
                    _ => bail!("expected blink Hz"),
                }
                .clamp(2, 25);
                self.fh5_blink_hz = hz;
                self.sync_forza_bridge();
                Ok(())
            }
            "fh5_auto_redline" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.fh5_auto_redline = *b;
                self.sync_forza_bridge();
                Ok(())
            }
            "fh5_speed_unit" => {
                let Value::Text(u) = v else {
                    bail!("expected speed unit string");
                };
                if !matches!(u.as_str(), "both" | "mph" | "kmh") {
                    bail!("unknown speed unit '{u}'");
                }
                self.fh5_speed_unit = u.clone();
                Ok(())
            }
            "fh5_reset_redline" => {
                global_forza_bridge().reset_redline();
                Ok(())
            }
            "fh5_simulate_sweep" => {
                self.sync_forza_bridge();
                global_forza_bridge().trigger_simulated_sweep();
                Ok(())
            }
            other => bail!("unknown G29 control '{other}'"),
        }
    }

    fn poll_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        if self.info.connected {
            ids.extend([
                "connection_state".to_owned(),
                "steer_angle".to_owned(),
                "active_buttons".to_owned(),
            ]);
        }
        if self.fh5_sync_enabled {
            ids.push("fh5_status".to_owned());
        }
        ids
    }
}

pub struct LogitechG29Driver;

impl LogitechG29Driver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LogitechG29Driver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for LogitechG29Driver {
    fn name(&self) -> &str {
        "logitech_g29"
    }

    fn state_signature(&mut self, ctx: &mut ScanCtx<'_>) -> Vec<String> {
        let mut sigs = Vec::new();
        for d in ctx.hid.device_list() {
            if d.vendor_id() == LOGITECH_VID
                && matches!(
                    d.product_id(),
                    G29_NATIVE_PID | G29_PS4_PID | G29_DFEX_PID
                )
            {
                sigs.push(format!(
                    "{:04X}:{:04X}:{:04X}",
                    d.product_id(),
                    d.usage_page(),
                    d.usage()
                ));
            }
        }
        sigs.sort();
        sigs.dedup();
        sigs
    }

    fn scan(&mut self, ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>> {
        let _ = ensure_g29_dinput_ffb_registered();
        let ffb_tuning = read_ffb_tuning_from_registry();

        // 1. Prefer Native G29 FFB mode (046D:C24F) on Joystick interface MI_00 (`usage=0001:0004`).
        // IMPORTANT: 046D:C24F also exposes HID++ collections (`FF00:0001` & `FF00:0002` on MI_01),
        // which reject `hid-lg4ff` output reports (`0x00` report ID) and carry no wheel input!
        let native_candidate = ctx
            .hid
            .device_list()
            .find(|d| {
                d.vendor_id() == LOGITECH_VID
                    && d.product_id() == G29_NATIVE_PID
                    && d.usage_page() == 0x0001
                    && d.usage() == 0x0004
            })
            .or_else(|| {
                ctx.hid.device_list().find(|d| {
                    d.vendor_id() == LOGITECH_VID
                        && d.product_id() == G29_NATIVE_PID
                        && d.interface_number() == 0
                        && d.usage_page() != 0xFF00
                })
            });

        if let Some(dev_info) = native_candidate {
            let path = dev_info.path().to_owned();
            let write_dev = WinHidDevice::open_write_shared(&path).ok();
            let hid_dev = ctx.hid.open_path(&path).ok().inspect(|d| {
                let _ = d.set_blocking_mode(false);
            });
            let win_dev = WinHidDevice::open_zero_access(&path).ok();

            if write_dev.is_some() || hid_dev.is_some() || win_dev.is_some() {
                let name = dev_info
                    .product_string()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "Logitech G29 Driving Force Racing Wheel".to_owned());
                let fw = format_bcd_release(dev_info.release_number())
                    .or_else(|| Some("Native FFB".to_owned()));

                let mut dev = LogitechG29Device {
                    info: DeviceInfo {
                        id: G29_DEVICE_ID.to_owned(),
                        name,
                        vendor: "Logitech".to_owned(),
                        category: DeviceCategory::Wheel,
                        vid: Some(LOGITECH_VID),
                        pid: Some(G29_NATIVE_PID),
                        firmware: fw,
                        driver: "logitech_g29".to_owned(),
                        connected: true,
                        status_text:
                            "Connected • Native 900 deg FFB & RPM LEDs Active (046D:C24F MI_00)"
                                .to_owned(),
                        transport: "USB HID 1000 Hz (1.0 ms • hid-lg4ff MI_00)".to_owned(),
                        update_url: Some(G29_SUPPORT_URL.to_owned()),
                        update_label: Some("Logitech G29 Drivers & Downloads".to_owned()),
                    },
                    conn: G29Connection::NativeC24F {
                        path,
                        write_dev,
                        hid_dev,
                        win_dev,
                    },
                    preset: "gt_900".to_owned(),
                    range: 900,
                    autocenter_enabled: false,
                    autocenter_pct: 25.0,
                    autocenter_ramp_pct: 60.0,
                    ffb_tuning,
                    rev_leds: 0,
                    led_pattern: "bar".to_owned(),
                    fh5_sync_enabled: false,
                    fh5_udp_port: 5300,
                    fh5_start_pct: 65.0,
                    fh5_redline_pct: 94.0,
                    fh5_shift_blink: true,
                    fh5_blink_hz: 10,
                    fh5_auto_redline: true,
                    fh5_speed_unit: "both".to_owned(),
                    fh5_telemetry_ffb: false,
                    fh5_ffb_gain: 65.0,
                    last_open_retry: None,
                    last_sample_at: None,
                    telemetry: G29Telemetry::default(),
                };
                dev.sample_telemetry();
                global_forza_bridge().update_path(dev.native_path());
                return vec![Box::new(dev)];
            }
        }

        // 2. Check PS4 HID mode (046D:C260 — top switch set to PS4).
        let mut c260_joy: Option<(CString, String, Option<String>)> = None;
        let mut c260_vendor: Option<CString> = None;
        for dev_info in ctx.hid.device_list() {
            if dev_info.vendor_id() == LOGITECH_VID && dev_info.product_id() == G29_PS4_PID {
                if dev_info.usage_page() == 0xFFF0 {
                    c260_vendor = Some(dev_info.path().to_owned());
                } else if c260_joy.is_none()
                    && (ctx.hid.open_path(dev_info.path()).is_ok()
                        || WinHidDevice::open_zero_access(dev_info.path()).is_ok())
                {
                    let name = dev_info
                        .product_string()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| "Logitech G29 Driving Force Racing Wheel".to_owned());
                    let fw = format_bcd_release(dev_info.release_number());
                    c260_joy = Some((dev_info.path().to_owned(), name, fw));
                }
            }
        }
        if let Some((joy_path, name, fw)) = c260_joy {
            let hid_dev = ctx.hid.open_path(&joy_path).ok().inspect(|d| {
                let _ = d.set_blocking_mode(false);
            });
            let win_dev = WinHidDevice::open_zero_access(&joy_path).ok();
            let mut dev = LogitechG29Device {
                info: DeviceInfo {
                    id: G29_DEVICE_ID.to_owned(),
                    name,
                    vendor: "Logitech".to_owned(),
                    category: DeviceCategory::Wheel,
                    vid: Some(LOGITECH_VID),
                    pid: Some(G29_PS4_PID),
                    firmware: fw,
                    driver: "logitech_g29".to_owned(),
                    connected: true,
                    status_text: "Connected • PS4 HID Mode (046D:C260) — Toggle top switch to 'PS3' for direct 900 deg FFB (046D:C24F)".to_owned(),
                    transport: "USB HID (PS4 Mode 046D:C260 -> Native 046D:C24F)".to_owned(),
                    update_url: Some(G29_SUPPORT_URL.to_owned()),
                    update_label: Some("Logitech G29 Drivers & Downloads".to_owned()),
                },
                conn: G29Connection::Ps4C260 {
                    joy_path,
                    vendor_path: c260_vendor,
                    hid_dev,
                    win_dev,
                },
                preset: "gt_900".to_owned(),
                range: 900,
                autocenter_enabled: false,
                autocenter_pct: 25.0,
                autocenter_ramp_pct: 60.0,
                ffb_tuning,
                rev_leds: 0,
                led_pattern: "bar".to_owned(),
                fh5_sync_enabled: false,
                fh5_udp_port: 5300,
                fh5_start_pct: 65.0,
                fh5_redline_pct: 94.0,
                fh5_shift_blink: true,
                fh5_blink_hz: 10,
                fh5_auto_redline: true,
                fh5_speed_unit: "both".to_owned(),
                fh5_telemetry_ffb: false,
                fh5_ffb_gain: 65.0,
                last_open_retry: None,
                last_sample_at: None,
                telemetry: G29Telemetry::default(),
            };
            dev.sample_telemetry();
            return vec![Box::new(dev)];
        }

        // 3. Check DF-EX boot mode (046D:C294 with G29 bcdDevice 0x89xx or 0x135x).
        for dev_info in ctx.hid.device_list() {
            let rel = dev_info.release_number();
            let is_g29_rev = (rel & 0xFF00) == 0x8900 || (rel & 0xFFF8) == 0x1350;
            if dev_info.vendor_id() == LOGITECH_VID
                && dev_info.product_id() == G29_DFEX_PID
                && is_g29_rev
                && ctx.hid.open_path(dev_info.path()).is_ok()
            {
                return vec![Box::new(LogitechG29Device {
                    info: DeviceInfo {
                        id: G29_DEVICE_ID.to_owned(),
                        name: "Logitech G29 Driving Force Racing Wheel".to_owned(),
                        vendor: "Logitech".to_owned(),
                        category: DeviceCategory::Wheel,
                        vid: Some(LOGITECH_VID),
                        pid: Some(G29_DFEX_PID),
                        firmware: format_bcd_release(rel),
                        driver: "logitech_g29".to_owned(),
                        connected: true,
                        status_text: "Connected • Compatibility Mode (046D:C294) — Click Switch Mode for Native 900 deg FFB".to_owned(),
                        transport: "USB HID (DF-EX Boot Mode 046D:C294)".to_owned(),
                        update_url: Some(G29_SUPPORT_URL.to_owned()),
                        update_label: Some("Logitech G29 Drivers & Downloads".to_owned()),
                    },
                    conn: G29Connection::DfexC294 {
                        path: dev_info.path().to_owned(),
                    },
                    preset: "gt_900".to_owned(),
                    range: 900,
                    autocenter_enabled: false,
                    autocenter_pct: 25.0,
                    autocenter_ramp_pct: 60.0,
                    ffb_tuning,
                    rev_leds: 0,
                    led_pattern: "bar".to_owned(),
                    fh5_sync_enabled: false,
                    fh5_udp_port: 5300,
                    fh5_start_pct: 65.0,
                    fh5_redline_pct: 94.0,
                    fh5_shift_blink: true,
                    fh5_blink_hz: 10,
                    fh5_auto_redline: true,
                    fh5_speed_unit: "both".to_owned(),
                    fh5_telemetry_ffb: false,
                    fh5_ffb_gain: 65.0,
                    last_open_retry: None,
                    last_sample_at: None,
                    telemetry: G29Telemetry::default(),
                })];
            }
        }

        // 4. Standby fallback when unplugged.
        global_forza_bridge().update_path(None);
        vec![Box::new(LogitechG29Device {
            info: DeviceInfo {
                id: G29_DEVICE_ID.to_owned(),
                name: "Logitech G29 Steering Wheel".to_owned(),
                vendor: "Logitech".to_owned(),
                category: DeviceCategory::Wheel,
                vid: Some(LOGITECH_VID),
                pid: Some(G29_NATIVE_PID),
                firmware: None,
                driver: "logitech_g29".to_owned(),
                connected: false,
                status_text: "Standby (Unplugged — saved profile auto-applies on USB connect)"
                    .to_owned(),
                transport: "USB HID Output Reports (hid-lg4ff)".to_owned(),
                update_url: Some(G29_SUPPORT_URL.to_owned()),
                update_label: Some("Logitech G29 Drivers & Downloads".to_owned()),
            },
            conn: G29Connection::Standby,
            preset: "gt_900".to_owned(),
            range: 900,
            autocenter_enabled: false,
            autocenter_pct: 25.0,
            autocenter_ramp_pct: 60.0,
            ffb_tuning,
            rev_leds: 0,
            led_pattern: "bar".to_owned(),
            fh5_sync_enabled: false,
            fh5_udp_port: 5300,
            fh5_start_pct: 65.0,
            fh5_redline_pct: 94.0,
            fh5_shift_blink: true,
            fh5_blink_hz: 10,
            fh5_auto_redline: true,
            fh5_speed_unit: "both".to_owned(),
            fh5_telemetry_ffb: false,
            fh5_ffb_gain: 65.0,
            last_open_retry: None,
            last_sample_at: None,
            telemetry: G29Telemetry::default(),
        })]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g29_packet_builders_and_17b_output_report() {
        let range900 = build_range_report(900);
        assert_eq!(range900, [0xF8, 0x81, 0x84, 0x03, 0, 0, 0]);
        let pkt17 = build_native_output_packet(&range900);
        assert_eq!(pkt17.len(), 17);
        assert_eq!(pkt17[0], 0x00);
        assert_eq!(&pkt17[1..8], &[0xF8, 0x81, 0x84, 0x03, 0, 0, 0]);
        assert_eq!(&pkt17[8..17], &[0u8; 9]);

        assert_eq!(
            build_autocenter_reports(0xFFFF),
            vec![
                [0xFE, 0x0D, 0x07, 0x07, 0xFF, 0, 0],
                [0x14, 0, 0, 0, 0, 0, 0]
            ]
        );
        assert_eq!(
            build_rev_leds_report(0x1F),
            [0xF8, 0x12, 0x1F, 0, 0, 0, 1]
        );
        assert_eq!(build_stop_forces_report(), [0xF3, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            build_native_mode_switch_reports()[1],
            [0xF8, 0x09, 0x05, 0x01, 0x01, 0x00, 0x00]
        );
        assert_eq!(format_bcd_release(0x8900).as_deref(), Some("v89.00"));
    }

    #[test]
    fn parse_live_g29_input_packets() {
        // Verified 13-byte packet captured from live G29 `MI_00`:
        let raw13 = [
            0x00, 0x08, 0x00, 0x00, 0x00, 0xE3, 0x7F, 0xFF, 0xFF, 0xFF, 0x80, 0x79, 0x9C,
        ];
        let (s, t, b, c) = parse_native_g29_input(&raw13).expect("parse 13-byte report");
        assert!((s - 0.49956).abs() < 0.001);
        assert_eq!(t, 0.0);
        assert_eq!(b, 0.0);
        assert_eq!(c, 0.0);

        // Stripped 12-byte `hidapi::read` packet with full throttle & half brake:
        let raw12 = [
            0x08, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x80, 0xFF, 0x80, 0x79, 0x9C,
        ];
        let (s2, t2, b2, c2) = parse_native_g29_input(&raw12).expect("parse 12-byte report");
        assert!((s2 - 0.500).abs() < 0.001);
        assert!((t2 - 1.0).abs() < 0.001);
        assert!((b2 - (127.0 / 255.0)).abs() < 0.01);
        assert_eq!(c2, 0.0);
    }
}
