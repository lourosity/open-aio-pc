use std::collections::HashSet;
use std::ffi::{CString, c_void};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use oaio_core::{Control, ControlKind, Device, DeviceCategory, DeviceInfo, Driver, ScanCtx, Value};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetDoubleClickTime, SetDoubleClickTime};
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETMOUSE, SPI_GETMOUSESPEED, SPI_GETWHEELSCROLLLINES, SPI_SETMOUSE, SPI_SETMOUSESPEED,
    SPI_SETWHEELSCROLLLINES, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};

use crate::hid_win::WinHidDevice;

pub const RAZER_VID: u16 = 0x1532;
pub const REPORT_LEN: usize = 90;
pub const FEATURE_BUF_LEN: usize = 91;

const STATUS_NONE: u8 = 0x00;
const STATUS_BUSY: u8 = 0x01;
const STATUS_OK: u8 = 0x02;
const STATUS_FAIL: u8 = 0x03;
const STATUS_TIMEOUT: u8 = 0x04;
const STATUS_UNSUPPORTED: u8 = 0x05;

const RAZER_FW_UPDATER_URL: &str = "https://mysupport.razer.com/app/answers/detail/a_id/4166";

struct KnownRazerModel {
    pid: u16,
    name: &'static str,
    tx_id: u8,
    max_dpi: u32,
    wireless: bool,
}

const KNOWN_MODELS: &[KnownRazerModel] = &[
    KnownRazerModel {
        pid: 0x00B6,
        name: "Razer DeathAdder V3 Pro (Wired)",
        tx_id: 0x1F,
        max_dpi: 30000,
        wireless: false,
    },
    KnownRazerModel {
        pid: 0x00B7,
        name: "Razer DeathAdder V3 Pro (Wireless)",
        tx_id: 0x1F,
        max_dpi: 30000,
        wireless: true,
    },
    KnownRazerModel {
        pid: 0x00C2,
        name: "Razer DeathAdder V3 Pro (Wired Alt)",
        tx_id: 0x1F,
        max_dpi: 30000,
        wireless: false,
    },
    KnownRazerModel {
        pid: 0x00C3,
        name: "Razer DeathAdder V3 Pro (Wireless Alt)",
        tx_id: 0x1F,
        max_dpi: 30000,
        wireless: true,
    },
    KnownRazerModel {
        pid: 0x00C0,
        name: "Razer Viper V3 Pro (Wired)",
        tx_id: 0x1F,
        max_dpi: 35000,
        wireless: false,
    },
    KnownRazerModel {
        pid: 0x00C1,
        name: "Razer Viper V3 Pro (Wireless)",
        tx_id: 0x1F,
        max_dpi: 35000,
        wireless: true,
    },
    KnownRazerModel {
        pid: 0x00AA,
        name: "Razer Basilisk V3 Pro (Wired)",
        tx_id: 0x1F,
        max_dpi: 30000,
        wireless: false,
    },
    KnownRazerModel {
        pid: 0x00AB,
        name: "Razer Basilisk V3 Pro (Wireless)",
        tx_id: 0x1F,
        max_dpi: 30000,
        wireless: true,
    },
];

fn find_known_model(pid: u16) -> Option<&'static KnownRazerModel> {
    KNOWN_MODELS.iter().find(|m| m.pid == pid)
}

/// Build a 90-byte Razer protocol report (openrazer layout).
pub fn build_razer_report(
    tx_id: u8,
    data_size: u8,
    command_class: u8,
    command_id: u8,
    args: &[u8],
) -> [u8; REPORT_LEN] {
    let mut pkt = [0u8; REPORT_LEN];
    pkt[0] = STATUS_NONE;
    pkt[1] = tx_id;
    pkt[5] = data_size;
    pkt[6] = command_class;
    pkt[7] = command_id;
    let copy_len = args.len().min(80);
    pkt[8..8 + copy_len].copy_from_slice(&args[..copy_len]);
    pkt[88] = razer_crc(&pkt);
    pkt[89] = 0x00;
    pkt
}

pub fn razer_crc(report: &[u8; REPORT_LEN]) -> u8 {
    let mut crc = 0u8;
    for byte in &report[2..=87] {
        crc ^= *byte;
    }
    crc
}

pub fn wrap_feature_report(report: &[u8; REPORT_LEN]) -> [u8; FEATURE_BUF_LEN] {
    let mut buf = [0u8; FEATURE_BUF_LEN];
    buf[0] = 0x00;
    buf[1..].copy_from_slice(report);
    buf
}

pub fn build_firmware_report(tx_id: u8) -> [u8; REPORT_LEN] {
    build_razer_report(tx_id, 0x02, 0x00, 0x81, &[])
}

pub fn build_set_dpi_report(tx_id: u8, dpi_x: u16, dpi_y: u16) -> [u8; REPORT_LEN] {
    let x = dpi_x.to_be_bytes();
    let y = dpi_y.to_be_bytes();
    build_razer_report(
        tx_id,
        0x07,
        0x04,
        0x05,
        &[0x01, x[0], x[1], y[0], y[1], 0x00, 0x00],
    )
}

/// Build `set_dpi_stages` (`0x04` / `0x06`, size `0x26`) with 1-based stage indices
/// as verified on Razer DeathAdder V3 Pro hardware.
pub fn build_set_dpi_stages_report(
    tx_id: u8,
    active_stage: u8,
    stages: &[(u16, u16)],
) -> [u8; REPORT_LEN] {
    let count = stages.len().clamp(1, 5);
    let active = active_stage.clamp(1, count as u8);
    let mut args = [0u8; 0x26];
    args[0] = 0x01; // VARSTORE
    args[1] = active;
    args[2] = count as u8;
    for (idx, &(dx, dy)) in stages.iter().take(count).enumerate() {
        let base = 3 + idx * 7;
        let xb = dx.to_be_bytes();
        let yb = dy.to_be_bytes();
        args[base] = (idx + 1) as u8;
        args[base + 1] = xb[0];
        args[base + 2] = xb[1];
        args[base + 3] = yb[0];
        args[base + 4] = yb[1];
    }
    build_razer_report(tx_id, 0x26, 0x04, 0x06, &args)
}

fn fnv1a_hex(s: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn usb_parent_key(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    if let Some(idx) = lower.find("&mi_") {
        lower[..idx].to_owned()
    } else {
        lower
    }
}

fn send_and_recv(
    dev: &WinHidDevice,
    report: &[u8; REPORT_LEN],
    probing: bool,
) -> Result<[u8; REPORT_LEN]> {
    let out_buf = wrap_feature_report(report);
    dev.set_feature(&out_buf)?;
    // Busy-yield 650 us instead of `sleep(2ms)` (Windows timer quantum makes `sleep(2ms)` wait ~8-15 ms).
    let wait_until = Instant::now() + Duration::from_micros(650);
    while Instant::now() < wait_until {
        std::hint::spin_loop();
    }

    let max_attempts = if probing { 8 } else { 16 };
    for attempt in 0..max_attempts {
        let mut in_buf = [0u8; FEATURE_BUF_LEN];
        in_buf[0] = 0x00;
        dev.get_feature(&mut in_buf)?;

        let mut resp = [0u8; REPORT_LEN];
        resp.copy_from_slice(&in_buf[1..]);

        match resp[0] {
            STATUS_OK => return Ok(resp),
            STATUS_BUSY | STATUS_NONE => {
                // Wireless 2.4 GHz RF replies typically settle within 1.5-3.3 ms.
                // `thread::sleep(3ms)` hits Windows' ~15.6 ms scheduler quantum, so
                // use sub-millisecond spin micro-waits for the first ~3.3 ms before sleeping.
                if attempt < 6 {
                    thread::yield_now();
                    let micro_wait = Instant::now() + Duration::from_micros(450);
                    while Instant::now() < micro_wait {
                        std::hint::spin_loop();
                    }
                } else {
                    thread::sleep(Duration::from_millis(3));
                }
            }
            STATUS_FAIL => bail!("Razer command failed (status 0x03)"),
            STATUS_TIMEOUT => bail!("Razer command timed out (status 0x04)"),
            STATUS_UNSUPPORTED => bail!("Razer command unsupported (status 0x05)"),
            other => bail!("Razer unexpected response status 0x{other:02X}"),
        }
    }
    bail!("Razer device stayed busy or returned no response")
}

fn get_win_mouse_accel() -> Result<bool> {
    let mut params = [0i32; 3];
    // Safety: `params` is a 3-element i32 buffer required by `SPI_GETMOUSE`.
    unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSE,
            0,
            Some(params.as_mut_ptr().cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .context("query Windows Enhance Pointer Precision (SPI_GETMOUSE)")?;
    Ok(params[2] != 0)
}

fn set_win_mouse_accel(enabled: bool) -> Result<()> {
    let mut params = if enabled { [6i32, 10, 1] } else { [0i32, 0, 0] };
    // Safety: `params` is a 3-element i32 buffer required by `SPI_SETMOUSE`.
    unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSE,
            0,
            Some(params.as_mut_ptr().cast::<c_void>()),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    }
    .context("update Windows Enhance Pointer Precision (SPI_SETMOUSE)")
}

fn get_win_pointer_speed() -> Result<i64> {
    let mut speed: u32 = 10;
    // Safety: `SPI_GETMOUSESPEED` writes a `u32` into `pvParam`.
    unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSESPEED,
            0,
            Some((&mut speed as *mut u32).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .context("query Windows pointer speed (SPI_GETMOUSESPEED)")?;
    Ok(i64::from(speed.clamp(1, 20)))
}

fn set_win_pointer_speed(speed: u32) -> Result<()> {
    let clamped = speed.clamp(1, 20) as usize;
    // Safety: Win32 `SPI_SETMOUSESPEED` passes the speed integer directly as `pvParam`.
    unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSESPEED,
            0,
            Some(clamped as *mut c_void),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    }
    .context("update Windows pointer speed (SPI_SETMOUSESPEED)")
}

fn get_win_scroll_lines() -> Result<i64> {
    let mut lines: u32 = 3;
    // Safety: `SPI_GETWHEELSCROLLLINES` writes a `u32` into `pvParam`.
    unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some((&mut lines as *mut u32).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .context("query Windows wheel scroll lines (SPI_GETWHEELSCROLLLINES)")?;
    Ok(i64::from(lines.clamp(1, 20)))
}

fn set_win_scroll_lines(lines: u32) -> Result<()> {
    let clamped = lines.clamp(1, 20);
    // Safety: Win32 `SPI_SETWHEELSCROLLLINES` takes count in `uiParam`.
    unsafe {
        SystemParametersInfoW(
            SPI_SETWHEELSCROLLLINES,
            clamped,
            None,
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    }
    .context("update Windows wheel scroll lines (SPI_SETWHEELSCROLLLINES)")
}

fn get_win_double_click_ms() -> i64 {
    // Safety: Thread-safe read-only query of system double-click threshold.
    i64::from(unsafe { GetDoubleClickTime() }.clamp(200, 900))
}

fn set_win_double_click_ms(ms: u32) -> Result<()> {
    // Safety: Updates system double-click interval in ms.
    unsafe { SetDoubleClickTime(ms.clamp(200, 900)) }.context("update double-click speed")
}

fn query_firmware(dev: &WinHidDevice, tx_id: u8, probing: bool) -> Result<String> {
    let req = build_firmware_report(tx_id);
    let resp = send_and_recv(dev, &req, probing)?;
    Ok(format!("v{}.{}", resp[8], resp[9]))
}

fn query_serial(dev: &WinHidDevice, tx_id: u8) -> Result<String> {
    let req = build_razer_report(tx_id, 0x16, 0x00, 0x82, &[]);
    let resp = send_and_recv(dev, &req, false)?;
    let raw = &resp[8..8 + 0x16];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let serial = String::from_utf8_lossy(&raw[..end]).trim().to_owned();
    if serial.is_empty() {
        bail!("empty Razer serial string");
    }
    Ok(serial)
}

pub struct RazerDevice {
    info: DeviceInfo,
    path: CString,
    cached_dev: Option<WinHidDevice>,
    serial: String,
    tx_id: u8,
    max_dpi: u32,
    has_battery: bool,
    has_dpi_stages: bool,
    has_power_mgmt: bool,
    has_polling_v2: bool,
    lock_xy: bool,
    cached_stages: Vec<u16>,
    cached_active_stage: u8,
}

impl RazerDevice {
    fn tx(&mut self, report: &[u8; REPORT_LEN]) -> Result<[u8; REPORT_LEN]> {
        if self.cached_dev.is_none() {
            self.cached_dev = Some(WinHidDevice::open_zero_access(&self.path)?);
        }
        if let Some(dev) = self.cached_dev.as_ref()
            && let Ok(resp) = send_and_recv(dev, report, false)
        {
            return Ok(resp);
        }
        // Handle may have gone stale after mouse sleep/re-plug; reopen once cleanly.
        self.cached_dev = None;
        let fresh = WinHidDevice::open_zero_access(&self.path)?;
        let resp = send_and_recv(&fresh, report, false)?;
        self.cached_dev = Some(fresh);
        Ok(resp)
    }

    fn max_dpi_u16(&self) -> u16 {
        u16::try_from(self.max_dpi).unwrap_or(30000)
    }

    fn get_dpi_pair(&mut self) -> Result<(u16, u16)> {
        let req = build_razer_report(self.tx_id, 0x07, 0x04, 0x85, &[0x01]);
        let resp = self.tx(&req)?;
        let x = u16::from_be_bytes([resp[9], resp[10]]);
        let y = u16::from_be_bytes([resp[11], resp[12]]);
        Ok((x, y))
    }

    fn set_dpi_pair(&mut self, dpi_x: u16, dpi_y: u16) -> Result<()> {
        let max = self.max_dpi_u16();
        let cx = dpi_x.clamp(100, max);
        let cy = dpi_y.clamp(100, max);
        let req = build_set_dpi_report(self.tx_id, cx, cy);
        let _ = self.tx(&req)?;
        Ok(())
    }

    fn refresh_stages_from_hw(&mut self) -> Result<()> {
        let req = build_razer_report(self.tx_id, 0x26, 0x04, 0x86, &[0x01]);
        let resp = self.tx(&req)?;
        let active = resp[9].clamp(1, 5);
        let count = usize::from(resp[10].clamp(1, 5));
        let mut stages = Vec::with_capacity(count);
        for i in 0..count {
            let base = 11 + i * 7;
            let dx = u16::from_be_bytes([resp[base + 1], resp[base + 2]]);
            stages.push(dx.clamp(100, self.max_dpi_u16()));
        }
        self.cached_active_stage = active.min(count as u8);
        self.cached_stages = stages;
        Ok(())
    }

    fn push_stages_to_hw(&mut self) -> Result<()> {
        let pairs: Vec<(u16, u16)> = self.cached_stages.iter().map(|&d| (d, d)).collect();
        let req = build_set_dpi_stages_report(self.tx_id, self.cached_active_stage, &pairs);
        let _ = self.tx(&req)?;
        if let Some(&active_dpi) = self
            .cached_stages
            .get(usize::from(self.cached_active_stage.saturating_sub(1)))
        {
            let _ = self.set_dpi_pair(active_dpi, active_dpi);
        }
        Ok(())
    }

    fn get_polling_rate(&mut self) -> Result<String> {
        if self.has_polling_v2
            && let Ok(resp) = self.tx(&build_razer_report(self.tx_id, 0x01, 0x00, 0xC0, &[0x00]))
        {
            let rate = match resp[9] {
                0x01 => Some("8000"),
                0x02 => Some("4000"),
                0x04 => Some("2000"),
                0x08 => Some("1000"),
                0x10 => Some("500"),
                0x20 => Some("250"),
                0x40 => Some("125"),
                _ => None,
            };
            if let Some(r) = rate {
                return Ok(r.to_owned());
            }
        }
        let req = build_razer_report(self.tx_id, 0x01, 0x00, 0x85, &[]);
        let resp = self.tx(&req)?;
        let rate = match resp[8] {
            0x01 => "1000",
            0x02 => "500",
            0x04 => "250",
            0x08 => "125",
            other => return Err(anyhow!("unknown Razer polling rate code 0x{other:02X}")),
        };
        Ok(rate.to_owned())
    }

    fn set_polling_rate(&mut self, rate: &str) -> Result<()> {
        if self.has_polling_v2 {
            let v2_code = match rate {
                "8000" => Some(0x01u8),
                "4000" => Some(0x02u8),
                "2000" => Some(0x04u8),
                "1000" => Some(0x08u8),
                "500" => Some(0x10u8),
                "250" => Some(0x20u8),
                "125" => Some(0x40u8),
                _ => None,
            };
            if let Some(code) = v2_code {
                let req0 = build_razer_report(self.tx_id, 0x02, 0x00, 0x40, &[0x00, code]);
                let req1 = build_razer_report(self.tx_id, 0x02, 0x00, 0x40, &[0x01, code]);
                if self.tx(&req0).is_ok() {
                    let _ = self.tx(&req1);
                    return Ok(());
                }
            }
        }

        let code = match rate {
            "1000" => 0x01,
            "500" => 0x02,
            "125" => 0x08,
            other => bail!("polling rate {other} Hz requires Razer HyperPolling Wireless Dongle"),
        };
        let req = build_razer_report(self.tx_id, 0x01, 0x00, 0x05, &[code]);
        let _ = self.tx(&req)?;
        Ok(())
    }

    fn get_battery(&mut self) -> Result<i64> {
        let req = build_razer_report(self.tx_id, 0x02, 0x07, 0x80, &[]);
        let resp = self.tx(&req)?;
        let pct = (u32::from(resp[9]) * 100 / 255).min(100);
        Ok(i64::from(pct))
    }

    fn get_charging(&mut self) -> Result<bool> {
        let req = build_razer_report(self.tx_id, 0x02, 0x07, 0x84, &[]);
        let resp = self.tx(&req)?;
        Ok(resp[9] == 1)
    }

    fn get_idle_minutes(&mut self) -> Result<i64> {
        let req = build_razer_report(self.tx_id, 0x02, 0x07, 0x83, &[]);
        let resp = self.tx(&req)?;
        let secs = u16::from_be_bytes([resp[8], resp[9]]).clamp(60, 900);
        Ok(i64::from((secs + 30) / 60))
    }

    fn set_idle_minutes(&mut self, mins: u16) -> Result<()> {
        let secs = (mins.clamp(1, 15) * 60).clamp(60, 900);
        let b = secs.to_be_bytes();
        let req = build_razer_report(self.tx_id, 0x02, 0x07, 0x03, &[b[0], b[1]]);
        let _ = self.tx(&req)?;
        Ok(())
    }

    fn get_low_battery_pct(&mut self) -> Result<i64> {
        let req = build_razer_report(self.tx_id, 0x01, 0x07, 0x81, &[]);
        let resp = self.tx(&req)?;
        let pct = ((u32::from(resp[8]) * 100 + 127) / 255).clamp(5, 30);
        Ok(i64::from(pct))
    }

    fn set_low_battery_pct(&mut self, pct: u8) -> Result<()> {
        let clamped = pct.clamp(5, 30);
        let raw = ((u16::from(clamped) * 255 + 50) / 100).clamp(0x0C, 0x4D) as u8;
        let req = build_razer_report(self.tx_id, 0x01, 0x07, 0x01, &[raw]);
        let _ = self.tx(&req)?;
        Ok(())
    }
}

impl Device for RazerDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn controls(&self) -> Vec<Control> {
        let mut polling_opts = vec![
            ("1000".to_owned(), "1000 Hz (1.0 ms)".to_owned()),
            ("500".to_owned(), "500 Hz (2.0 ms)".to_owned()),
        ];
        if self.has_polling_v2 {
            polling_opts.push(("250".to_owned(), "250 Hz (4.0 ms)".to_owned()));
        }
        polling_opts.push(("125".to_owned(), "125 Hz (8.0 ms)".to_owned()));

        let mut ctrls = vec![
            Control {
                id: "dpi".to_owned(),
                label: "Primary DPI".to_owned(),
                group: "Focus Pro Sensor".to_owned(),
                kind: ControlKind::Slider {
                    min: 100.0,
                    max: f64::from(self.max_dpi),
                    step: 50.0,
                    unit: "DPI".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "dpi_lock_xy".to_owned(),
                label: "Lock X & Y Sensitivity Together".to_owned(),
                group: "Focus Pro Sensor".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
        ];

        if !self.lock_xy {
            ctrls.push(Control {
                id: "dpi_x".to_owned(),
                label: "Horizontal DPI (X)".to_owned(),
                group: "Focus Pro Sensor".to_owned(),
                kind: ControlKind::Slider {
                    min: 100.0,
                    max: f64::from(self.max_dpi),
                    step: 50.0,
                    unit: "DPI".to_owned(),
                },
                writable: true,
            });
            ctrls.push(Control {
                id: "dpi_y".to_owned(),
                label: "Vertical DPI (Y)".to_owned(),
                group: "Focus Pro Sensor".to_owned(),
                kind: ControlKind::Slider {
                    min: 100.0,
                    max: f64::from(self.max_dpi),
                    step: 50.0,
                    unit: "DPI".to_owned(),
                },
                writable: true,
            });
        }

        ctrls.push(Control {
            id: "polling_rate".to_owned(),
            label: "USB / Wireless Polling Rate".to_owned(),
            group: "Focus Pro Sensor".to_owned(),
            kind: ControlKind::Choice {
                options: polling_opts,
            },
            writable: true,
        });
        ctrls.push(Control {
            id: "optimize_performance".to_owned(),
            label: "Optimize Mouse for Low-Latency Gaming".to_owned(),
            group: "Focus Pro Sensor".to_owned(),
            kind: ControlKind::Action,
            writable: true,
        });

        if self.has_dpi_stages {
            let stage_count = self.cached_stages.len().clamp(1, 5);
            ctrls.push(Control {
                id: "dpi_stage_count".to_owned(),
                label: "Number of Onboard Stages".to_owned(),
                group: "Onboard DPI Stages".to_owned(),
                kind: ControlKind::Choice {
                    options: (1..=5)
                        .map(|n| (n.to_string(), format!("{n} Stage(s)")))
                        .collect(),
                },
                writable: true,
            });
            ctrls.push(Control {
                id: "dpi_active_stage".to_owned(),
                label: "Active DPI Stage".to_owned(),
                group: "Onboard DPI Stages".to_owned(),
                kind: ControlKind::Choice {
                    options: (1..=stage_count)
                        .map(|n| (n.to_string(), format!("Stage {n}")))
                        .collect(),
                },
                writable: true,
            });
            for idx in 1..=stage_count {
                ctrls.push(Control {
                    id: format!("dpi_stage_{idx}"),
                    label: format!("Stage {idx} DPI"),
                    group: "Onboard DPI Stages".to_owned(),
                    kind: ControlKind::Slider {
                        min: 100.0,
                        max: f64::from(self.max_dpi),
                        step: 50.0,
                        unit: "DPI".to_owned(),
                    },
                    writable: true,
                });
            }
            ctrls.push(Control {
                id: "dpi_cycle_next".to_owned(),
                label: "Cycle to Next Onboard DPI Stage".to_owned(),
                group: "Onboard DPI Stages".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            });
        }

        if self.has_battery {
            ctrls.push(Control {
                id: "battery".to_owned(),
                label: "Battery Level".to_owned(),
                group: "Power & Wireless".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            });
            ctrls.push(Control {
                id: "charging".to_owned(),
                label: "USB Charging".to_owned(),
                group: "Power & Wireless".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            });
        }

        if self.has_power_mgmt {
            ctrls.push(Control {
                id: "idle_timeout_min".to_owned(),
                label: "Wireless Sleep Timeout".to_owned(),
                group: "Power & Wireless".to_owned(),
                kind: ControlKind::Slider {
                    min: 1.0,
                    max: 15.0,
                    step: 1.0,
                    unit: "min".to_owned(),
                },
                writable: true,
            });
            ctrls.push(Control {
                id: "low_battery_pct".to_owned(),
                label: "Low-Battery LED Alert".to_owned(),
                group: "Power & Wireless".to_owned(),
                kind: ControlKind::Slider {
                    min: 5.0,
                    max: 30.0,
                    step: 5.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            });
        }

        ctrls.push(Control {
            id: "os_mouse_accel".to_owned(),
            label: "Windows Enhance Pointer Precision (OFF Recommended for Gaming)".to_owned(),
            group: "Windows OS Competitive Input".to_owned(),
            kind: ControlKind::Toggle,
            writable: true,
        });
        ctrls.push(Control {
            id: "os_pointer_speed".to_owned(),
            label: "Windows Pointer Speed (10 = Exact 6/11 Raw 1:1)".to_owned(),
            group: "Windows OS Competitive Input".to_owned(),
            kind: ControlKind::Slider {
                min: 1.0,
                max: 20.0,
                step: 1.0,
                unit: "/20".to_owned(),
            },
            writable: true,
        });
        ctrls.push(Control {
            id: "os_apply_raw_1to1".to_owned(),
            label: "Apply Competitive Raw 1:1 Input (Disable Accel + 10/20 Speed)".to_owned(),
            group: "Windows OS Competitive Input".to_owned(),
            kind: ControlKind::Action,
            writable: true,
        });
        ctrls.push(Control {
            id: "os_scroll_lines".to_owned(),
            label: "Windows Mouse Wheel Scroll Lines".to_owned(),
            group: "Windows OS Competitive Input".to_owned(),
            kind: ControlKind::Slider {
                min: 1.0,
                max: 20.0,
                step: 1.0,
                unit: "lines".to_owned(),
            },
            writable: true,
        });
        ctrls.push(Control {
            id: "os_double_click_ms".to_owned(),
            label: "Windows Double-Click Speed".to_owned(),
            group: "Windows OS Competitive Input".to_owned(),
            kind: ControlKind::Slider {
                min: 200.0,
                max: 900.0,
                step: 25.0,
                unit: "ms".to_owned(),
            },
            writable: true,
        });

        ctrls.push(Control {
            id: "firmware".to_owned(),
            label: "Firmware".to_owned(),
            group: "Device Info".to_owned(),
            kind: ControlKind::ReadOnly,
            writable: false,
        });
        ctrls.push(Control {
            id: "serial".to_owned(),
            label: "Hardware Serial".to_owned(),
            group: "Device Info".to_owned(),
            kind: ControlKind::ReadOnly,
            writable: false,
        });
        ctrls
    }

    fn get(&mut self, id: &str) -> Result<Value> {
        match id {
            "dpi" | "dpi_x" => {
                let (x, _) = self.get_dpi_pair()?;
                Ok(Value::Int(i64::from(x)))
            }
            "dpi_y" => {
                let (_, y) = self.get_dpi_pair()?;
                Ok(Value::Int(i64::from(y)))
            }
            "dpi_lock_xy" => Ok(Value::Bool(self.lock_xy)),
            "polling_rate" => Ok(Value::Text(self.get_polling_rate()?)),
            "dpi_stage_count" => {
                let _ = self.refresh_stages_from_hw();
                Ok(Value::Text(self.cached_stages.len().clamp(1, 5).to_string()))
            }
            "dpi_active_stage" => Ok(Value::Text(self.cached_active_stage.to_string())),
            s if s.starts_with("dpi_stage_") => {
                let idx: usize = s["dpi_stage_".len()..].parse().unwrap_or(1);
                let val = self
                    .cached_stages
                    .get(idx.saturating_sub(1))
                    .copied()
                    .unwrap_or(1600);
                Ok(Value::Int(i64::from(val)))
            }
            "battery" => Ok(Value::Int(self.get_battery()?)),
            "charging" => Ok(Value::Bool(self.get_charging()?)),
            "idle_timeout_min" => Ok(Value::Int(self.get_idle_minutes()?)),
            "low_battery_pct" => Ok(Value::Int(self.get_low_battery_pct()?)),
            "os_mouse_accel" => Ok(Value::Bool(get_win_mouse_accel()?)),
            "os_pointer_speed" => Ok(Value::Int(get_win_pointer_speed()?)),
            "os_scroll_lines" => Ok(Value::Int(get_win_scroll_lines()?)),
            "os_double_click_ms" => Ok(Value::Int(get_win_double_click_ms())),
            "firmware" => Ok(Value::Text(
                self.info
                    .firmware
                    .clone()
                    .unwrap_or_else(|| "unknown".to_owned()),
            )),
            "serial" => Ok(Value::Text(self.serial.clone())),
            other => bail!("unknown Razer control '{other}'"),
        }
    }

    fn set(&mut self, id: &str, v: &Value) -> Result<()> {
        let parse_u16 = |val: &Value| -> Result<u16> {
            match val {
                Value::Int(n) => Ok((*n).clamp(1, 60000) as u16),
                Value::Float(f) => Ok(f.round().clamp(1.0, 60000.0) as u16),
                _ => bail!("expected numeric value"),
            }
        };

        match id {
            "dpi" => {
                let dpi = parse_u16(v)?;
                self.set_dpi_pair(dpi, dpi)
            }
            "dpi_lock_xy" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.lock_xy = *b;
                if self.lock_xy {
                    let (x, _) = self.get_dpi_pair()?;
                    self.set_dpi_pair(x, x)?;
                }
                Ok(())
            }
            "dpi_x" => {
                let dx = parse_u16(v)?;
                let (_, dy) = self.get_dpi_pair()?;
                self.set_dpi_pair(dx, if self.lock_xy { dx } else { dy })
            }
            "dpi_y" => {
                let dy = parse_u16(v)?;
                let (dx, _) = self.get_dpi_pair()?;
                self.set_dpi_pair(if self.lock_xy { dy } else { dx }, dy)
            }
            "polling_rate" => match v {
                Value::Text(s) => self.set_polling_rate(s),
                Value::Int(n) => self.set_polling_rate(&n.to_string()),
                _ => bail!("expected polling rate string"),
            },
            "dpi_stage_count" => {
                let count: usize = match v {
                    Value::Text(s) => s.parse().unwrap_or(1),
                    Value::Int(n) => *n as usize,
                    _ => bail!("expected stage count"),
                }
                .clamp(1, 5);
                const DEFAULTS: [u16; 5] = [400, 800, 1600, 3200, 6400];
                while self.cached_stages.len() < count {
                    let next_default = DEFAULTS[self.cached_stages.len().min(4)];
                    self.cached_stages.push(next_default);
                }
                self.cached_stages.truncate(count);
                self.cached_active_stage = self.cached_active_stage.clamp(1, count as u8);
                self.push_stages_to_hw()
            }
            "dpi_active_stage" => {
                let stage: u8 = match v {
                    Value::Text(s) => s.parse().unwrap_or(1),
                    Value::Int(n) => *n as u8,
                    _ => bail!("expected active stage number"),
                };
                self.cached_active_stage = stage.clamp(1, self.cached_stages.len().max(1) as u8);
                self.push_stages_to_hw()
            }
            "dpi_cycle_next" => {
                let count = self.cached_stages.len().max(1) as u8;
                self.cached_active_stage = if self.cached_active_stage >= count {
                    1
                } else {
                    self.cached_active_stage + 1
                };
                self.push_stages_to_hw()
            }
            s if s.starts_with("dpi_stage_") => {
                let idx: usize = s["dpi_stage_".len()..].parse().unwrap_or(1);
                let dpi = parse_u16(v)?.clamp(100, self.max_dpi_u16());
                if idx >= 1 && idx <= self.cached_stages.len() {
                    self.cached_stages[idx - 1] = dpi;
                    self.push_stages_to_hw()?;
                }
                Ok(())
            }
            "idle_timeout_min" => {
                let mins = parse_u16(v)?;
                self.set_idle_minutes(mins)
            }
            "low_battery_pct" => {
                let pct = parse_u16(v)? as u8;
                self.set_low_battery_pct(pct)
            }
            "os_mouse_accel" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                set_win_mouse_accel(*b)
            }
            "os_pointer_speed" => {
                let sp = parse_u16(v)?;
                set_win_pointer_speed(u32::from(sp))
            }
            "os_apply_raw_1to1" => {
                set_win_mouse_accel(false)?;
                set_win_pointer_speed(10)
            }
            "optimize_performance" => {
                if let Ok(rate_str) = self.get_polling_rate()
                    && rate_str.trim().parse::<u32>().unwrap_or(0) < 1000
                {
                    self.set_polling_rate("1000")?;
                }
                if self.has_power_mgmt
                    && let Ok(mins) = self.get_idle_minutes()
                    && mins < 10
                {
                    self.set_idle_minutes(15)?;
                }
                set_win_mouse_accel(false)?;
                set_win_pointer_speed(10)
            }
            "os_scroll_lines" => {
                let lines = parse_u16(v)?;
                set_win_scroll_lines(u32::from(lines))
            }
            "os_double_click_ms" => {
                let ms = parse_u16(v)?;
                set_win_double_click_ms(u32::from(ms))
            }
            other => bail!("Razer control '{other}' is read-only or unknown"),
        }
    }

    fn poll_ids(&self) -> Vec<String> {
        if self.has_battery {
            vec!["battery".to_owned(), "charging".to_owned()]
        } else {
            Vec::new()
        }
    }
}

pub struct RazerDriver;

impl RazerDriver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for RazerDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for RazerDriver {
    fn name(&self) -> &str {
        "razer"
    }

    fn scan(&mut self, ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>> {
        let mut devices = Vec::new();
        let mut seen_parents: HashSet<(u16, String)> = HashSet::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        for dev_info in ctx.hid.device_list() {
            if dev_info.vendor_id() != RAZER_VID {
                continue;
            }
            let pid = dev_info.product_id();
            let path_str = dev_info.path().to_string_lossy().into_owned();
            let parent_key = (pid, usb_parent_key(&path_str));
            if seen_parents.contains(&parent_key) {
                continue;
            }

            let Ok(win_dev) = WinHidDevice::open_zero_access(dev_info.path()) else {
                continue;
            };

            let known = find_known_model(pid);
            let tx_candidates: &[u8] = if let Some(m) = known {
                &[m.tx_id, 0xFF, 0x3F]
            } else {
                &[0x1F, 0xFF, 0x3F]
            };

            let mut matched: Option<(u8, String)> = None;
            for &tx_id in tx_candidates {
                if let Ok(fw) = query_firmware(&win_dev, tx_id, true) {
                    matched = Some((tx_id, fw));
                    break;
                }
            }
            let Some((tx_id, firmware)) = matched else {
                continue;
            };

            let serial = query_serial(&win_dev, tx_id)
                .ok()
                .or_else(|| {
                    dev_info
                        .serial_number()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| fnv1a_hex(&path_str));

            let id = format!("razer:{RAZER_VID:04X}:{pid:04X}:{serial}");
            if seen_ids.contains(&id) {
                seen_parents.insert(parent_key);
                continue;
            }

            let has_battery = send_and_recv(
                &win_dev,
                &build_razer_report(tx_id, 0x02, 0x07, 0x80, &[]),
                true,
            )
            .is_ok();

            let stages_probe = send_and_recv(
                &win_dev,
                &build_razer_report(tx_id, 0x26, 0x04, 0x86, &[0x01]),
                true,
            );
            let mut cached_stages = vec![1600u16];
            let mut cached_active_stage = 1u8;
            let has_dpi_stages = if let Ok(resp) = stages_probe {
                let count = usize::from(resp[10].clamp(1, 5));
                cached_active_stage = resp[9].clamp(1, count as u8);
                cached_stages.clear();
                for i in 0..count {
                    let base = 11 + i * 7;
                    let dx = u16::from_be_bytes([resp[base + 1], resp[base + 2]]);
                    cached_stages.push(dx.max(100));
                }
                true
            } else {
                false
            };

            let has_power_mgmt = send_and_recv(
                &win_dev,
                &build_razer_report(tx_id, 0x02, 0x07, 0x83, &[]),
                true,
            )
            .is_ok();

            let has_polling_v2 = send_and_recv(
                &win_dev,
                &build_razer_report(tx_id, 0x01, 0x00, 0xC0, &[0x00]),
                true,
            )
            .is_ok();

            let name = known
                .map(|m| m.name.to_owned())
                .or_else(|| {
                    dev_info
                        .product_string()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| format!("Razer Mouse ({pid:04X})"));

            let is_wireless = known.map_or(has_battery, |m| m.wireless);
            let max_dpi = known.map_or(26000, |m| m.max_dpi);
            seen_parents.insert(parent_key);
            seen_ids.insert(id.clone());

            let transport = if is_wireless {
                "Razer HyperSpeed 2.4 GHz HID".to_owned()
            } else {
                "USB Wired HID Feature Reports".to_owned()
            };

            devices.push(Box::new(RazerDevice {
                info: DeviceInfo {
                    id,
                    name,
                    vendor: "Razer".to_owned(),
                    category: DeviceCategory::Mouse,
                    vid: Some(RAZER_VID),
                    pid: Some(pid),
                    firmware: Some(firmware),
                    driver: "razer".to_owned(),
                    connected: true,
                    status_text: if is_wireless {
                        "Connected • HyperSpeed Wireless".to_owned()
                    } else {
                        "Connected • USB Wired".to_owned()
                    },
                    transport,
                    update_url: Some(RAZER_FW_UPDATER_URL.to_owned()),
                    update_label: Some("Check Razer Firmware Updater".to_owned()),
                },
                path: dev_info.path().to_owned(),
                cached_dev: Some(win_dev),
                serial,
                tx_id,
                max_dpi,
                has_battery,
                has_dpi_stages,
                has_power_mgmt,
                has_polling_v2,
                lock_xy: true,
                cached_stages,
                cached_active_stage,
            }) as Box<dyn Device>);
        }

        devices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_packet_crc_matches_openrazer() {
        let pkt = build_firmware_report(0x1F);
        assert_eq!(pkt.len(), 90);
        assert_eq!(pkt[1], 0x1F);
        assert_eq!(pkt[5], 0x02);
        assert_eq!(pkt[6], 0x00);
        assert_eq!(pkt[7], 0x81);
        assert_eq!(pkt[88], 0x83);
    }

    #[test]
    fn set_dpi_1600_packet_args_match() {
        let pkt = build_set_dpi_report(0x1F, 1600, 1600);
        assert_eq!(pkt[5], 0x07);
        assert_eq!(pkt[6], 0x04);
        assert_eq!(pkt[7], 0x05);
        assert_eq!(&pkt[8..15], &[0x01, 0x06, 0x40, 0x06, 0x40, 0x00, 0x00]);
    }

    #[test]
    fn set_dpi_stages_uses_1_based_indices() {
        let pkt = build_set_dpi_stages_report(0x1F, 2, &[(800, 800), (1600, 1600)]);
        assert_eq!(pkt[6], 0x04);
        assert_eq!(pkt[7], 0x06);
        assert_eq!(pkt[8], 0x01); // varstore
        assert_eq!(pkt[9], 0x02); // active stage 2
        assert_eq!(pkt[10], 0x02); // count 2
        assert_eq!(pkt[11], 0x01); // stage 1 index
        assert_eq!(&pkt[12..16], &[0x03, 0x20, 0x03, 0x20]);
        assert_eq!(pkt[18], 0x02); // stage 2 index
        assert_eq!(&pkt[19..23], &[0x06, 0x40, 0x06, 0x40]);
    }
}
