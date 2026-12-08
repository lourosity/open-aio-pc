use std::ffi::CString;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use oaio_core::{
    Control, ControlKind, Device, DeviceCategory, DeviceInfo, Driver, HeKeyTravel, HeTravelConfig,
    ScanCtx, Settings, Value,
};
use serde::{Deserialize, Serialize};

use crate::via_keyboard::keycode_name;

pub const NUPHY_VID: u16 = 0x19F5;
pub const FIELD75_HE_PID: u16 = 0xFE70;
pub const AIR60_HE_PID: u16 = 0xFEE0;
pub const AIR75_HE_PID: u16 = 0xFEE1;
pub const HALO65_HE_PID: u16 = 0xFE65;

const REPORT_LEN: usize = 64;
const CHUNK: usize = 56;
const FLAG_HOST: u8 = 0x55;
const FLAG_REPLY: u8 = 0xAA;

const CMD_GET_INFO: u8 = 3;
const CMD_GET_BASE: u8 = 4;
const CMD_GET_DEFAULT_MATRIX: u8 = 7;
const CMD_GET_MATRIX: u8 = 8;
const CMD_SET_MATRIX: u8 = 9;
const CMD_GET_TRAVEL: u8 = 160;
const CMD_SET_TRAVEL: u8 = 161;

const MODES: u8 = 3;
const LAYERS_PER_MODE: u8 = 4;
const MATRIX_SLOTS: usize = 128;
const ACTION_LEN: usize = 3;
const LAYER_BYTES: usize = 512;
const MATRIX_TOTAL_BYTES: usize = (MODES as usize) * (LAYERS_PER_MODE as usize) * LAYER_BYTES;

const TRAVEL_RECORD_LEN: usize = 8;
const TRAVEL_MODE_BYTES: usize = MATRIX_SLOTS * TRAVEL_RECORD_LEN;
const TRAVEL_TOTAL_BYTES: usize = (MODES as usize) * TRAVEL_MODE_BYTES;

const NINE_BITS: u16 = 0x01FF;
const TRAVEL_STEP_UM: u32 = 10;
const DEAD_ZONE_MAX: u16 = 0x7F;

const NUPHYIO_URL: &str = "https://drive.nuphy.io/";

/// Strictly whitelisted commands — factory reset (6), calibration, mode-settings
/// bootloader trigger, and DFU loader (242) are permanently refused.
pub fn is_allowed_he_cmd(cmd: u8) -> bool {
    matches!(
        cmd,
        CMD_GET_INFO
            | CMD_GET_BASE
            | CMD_GET_DEFAULT_MATRIX
            | CMD_GET_MATRIX
            | CMD_SET_MATRIX
            | CMD_GET_TRAVEL
            | CMD_SET_TRAVEL
    )
}

pub fn he_checksum(pkt: &[u8; REPORT_LEN]) -> u8 {
    pkt[4..].iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

pub fn build_he_packet(cmd: u8, addr: u16, len: u8, data: &[u8]) -> Result<[u8; REPORT_LEN]> {
    if !is_allowed_he_cmd(cmd) {
        bail!("NuPhy HE command {cmd} is blocked by safety whitelist");
    }
    if usize::from(len) > CHUNK || data.len() > CHUNK {
        bail!("NuPhy HE payload exceeds {CHUNK}-byte chunk limit");
    }
    let mut pkt = [0u8; REPORT_LEN];
    pkt[0] = FLAG_HOST;
    pkt[1] = cmd;
    pkt[4] = len;
    pkt[5] = addr as u8;
    pkt[6] = (addr >> 8) as u8;
    pkt[8..8 + data.len()].copy_from_slice(data);
    pkt[3] = he_checksum(&pkt);
    Ok(pkt)
}

pub fn decode_he_reply(reply: &[u8; REPORT_LEN], expected_cmd: u8, n: usize) -> Result<Vec<u8>> {
    if reply[0] != FLAG_REPLY || reply[1] != expected_cmd {
        bail!(
            "unexpected NuPhy HE reply header {:02X} {:02X} (expected AA {expected_cmd:02X})",
            reply[0],
            reply[1]
        );
    }
    let expected_sum = he_checksum(reply);
    if reply[3] != expected_sum {
        bail!(
            "NuPhy HE reply checksum mismatch: got {:02X}, expected {:02X}",
            reply[3],
            expected_sum
        );
    }
    let key = reply[2];
    Ok(reply[8..8 + n.min(CHUNK)]
        .iter()
        .map(|b| b ^ key)
        .collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TravelRecord(pub [u8; TRAVEL_RECORD_LEN]);

impl TravelRecord {
    fn word(&self, at: usize) -> u16 {
        u16::from_le_bytes([self.0[at], self.0[at + 1]])
    }

    fn set_word(&mut self, at: usize, v: u16) {
        let bytes = v.to_le_bytes();
        self.0[at] = bytes[0];
        self.0[at + 1] = bytes[1];
    }

    pub fn switch_type(&self) -> u8 {
        self.0[0] & 0x1F
    }

    pub fn trigger_str(&self) -> String {
        match self.0[1] & 0x0F {
            0 => "normal".to_owned(),
            1 => "rapid".to_owned(),
            2 => "continuous".to_owned(),
            n => format!("raw:{n}"),
        }
    }

    pub fn set_trigger_str(&mut self, s: &str) -> Result<()> {
        let bits = match s.trim().to_ascii_lowercase().as_str() {
            "normal" => 0u8,
            "rapid" => 1u8,
            "continuous" => 2u8,
            other if other.starts_with("raw:") => {
                let raw = other[4..].parse::<u8>().unwrap_or(0) & 0x0F;
                if (self.0[1] & 0x0F) == raw {
                    return Ok(());
                }
                bail!("refusing to write unnamed raw trigger mode '{other}'");
            }
            other => bail!("unknown trigger mode '{other}' (expected normal, rapid, or continuous)"),
        };
        // Preserve high nibble (Snap Tap / priority flags).
        self.0[1] = (self.0[1] & 0xF0) | bits;
        Ok(())
    }

    fn step_um_from_bits(bits: u8) -> u32 {
        match bits & 0x03 {
            1 => 5,
            2 => 1,
            _ => 10,
        }
    }

    pub fn press_step_um(&self) -> u32 {
        Self::step_um_from_bits(self.0[3] >> 1)
    }

    pub fn release_step_um(&self) -> u32 {
        Self::step_um_from_bits(self.0[3] >> 3)
    }

    pub fn actuation_um(&self) -> u32 {
        (u32::from(self.word(2) & NINE_BITS) + 1) * TRAVEL_STEP_UM
    }

    pub fn press_um(&self) -> u32 {
        (u32::from(self.word(4) & NINE_BITS) + 1) * self.press_step_um()
    }

    pub fn release_um(&self) -> u32 {
        (u32::from(self.word(6) & NINE_BITS) + 1) * self.release_step_um()
    }

    pub fn upper_deadzone_um(&self) -> u32 {
        let v = self.word(4) >> 9;
        if v == 0 {
            0
        } else {
            (u32::from(v) + 1) * TRAVEL_STEP_UM
        }
    }

    pub fn lower_deadzone_um(&self) -> u32 {
        let v = self.word(6) >> 9;
        if v == 0 {
            0
        } else {
            (u32::from(v) + 1) * TRAVEL_STEP_UM
        }
    }

    fn encode_units(um: u32, step: u32) -> Result<u16> {
        let snapped = ((um + step / 2) / step).max(1) * step;
        let v = snapped / step;
        if !(1..=u32::from(NINE_BITS) + 1).contains(&v) {
            bail!("{um} um does not fit 9-bit travel field");
        }
        Ok((v - 1) as u16)
    }

    fn encode_deadzone(um: u32) -> Result<u16> {
        if um < 20 {
            return Ok(0);
        }
        let snapped = ((um + 5) / TRAVEL_STEP_UM) * TRAVEL_STEP_UM;
        let v = (snapped / TRAVEL_STEP_UM).saturating_sub(1);
        let clamped = v.clamp(1, u32::from(DEAD_ZONE_MAX)) as u16;
        Ok(clamped)
    }

    pub fn set_actuation_mm(&mut self, mm: f64) -> Result<()> {
        let um = (mm.clamp(0.10, 3.30) * 1000.0).round() as u32;
        let encoded = Self::encode_units(um, TRAVEL_STEP_UM)?;
        let w = self.word(2);
        self.set_word(2, (w & !NINE_BITS) | encoded);
        Ok(())
    }

    pub fn set_press_mm(&mut self, mm: f64) -> Result<()> {
        let step = self.press_step_um();
        let max_um = (u32::from(NINE_BITS) + 1) * step;
        let um = ((mm.clamp(0.01, 3.30) * 1000.0).round() as u32).clamp(step, max_um.min(3300));
        let encoded = Self::encode_units(um, step)?;
        let w = self.word(4);
        self.set_word(4, (w & !NINE_BITS) | encoded);
        Ok(())
    }

    pub fn set_release_mm(&mut self, mm: f64) -> Result<()> {
        let step = self.release_step_um();
        let max_um = (u32::from(NINE_BITS) + 1) * step;
        let um = ((mm.clamp(0.01, 3.30) * 1000.0).round() as u32).clamp(step, max_um.min(3300));
        let encoded = Self::encode_units(um, step)?;
        let w = self.word(6);
        self.set_word(6, (w & !NINE_BITS) | encoded);
        Ok(())
    }

    pub fn set_upper_deadzone_mm(&mut self, mm: f64) -> Result<()> {
        let um = (mm.clamp(0.0, 1.28) * 1000.0).round() as u32;
        let encoded = Self::encode_deadzone(um)?;
        let w = self.word(4);
        self.set_word(4, (w & NINE_BITS) | (encoded << 9));
        Ok(())
    }

    pub fn set_lower_deadzone_mm(&mut self, mm: f64) -> Result<()> {
        let um = (mm.clamp(0.0, 1.28) * 1000.0).round() as u32;
        let encoded = Self::encode_deadzone(um)?;
        let w = self.word(6);
        self.set_word(6, (w & NINE_BITS) | (encoded << 9));
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HeBackupFile {
    vid: u16,
    pid: u16,
    firmware_bcd: u16,
    travel: Vec<u8>,
    matrix: Vec<u8>,
}

fn decode_slot_label(slot: usize, action: [u8; 3]) -> Option<String> {
    match action {
        [0, 0, 0] => None,
        [0x10, mods, usage] => {
            if usage != 0 {
                Some(keycode_name(u16::from(usage)))
            } else if mods != 0 {
                let mod_code = 0x00E0 + (mods.trailing_zeros().min(7) as u16);
                Some(keycode_name(mod_code))
            } else {
                None
            }
        }
        [0x30, 0xE2, 0x00] => Some("Mute".to_owned()),
        [0x30, 0xE9, 0x00] => Some("Vol+".to_owned()),
        [0x30, 0xEA, 0x00] => Some("Vol-".to_owned()),
        [0x30, lo, hi] => Some(format!("Media({:04X})", u16::from_le_bytes([lo, hi]))),
        [0xF0, 0xFF, layer] => Some(format!("Fn(L{layer})")),
        [0xF0, code, _] => Some(format!("Sys({code:02X})")),
        [0x70, m, _] => Some(format!("M{}", m.saturating_add(1))),
        _ => Some(format!("Key#{slot}")),
    }
}

fn model_name(pid: u16) -> &'static str {
    match pid {
        FIELD75_HE_PID => "NuPhy Field75 HE V2 75%",
        AIR60_HE_PID => "NuPhy Air60 HE",
        AIR75_HE_PID => "NuPhy Air75 HE",
        HALO65_HE_PID => "NuPhy Halo65 HE",
        _ => "NuPhy Hall-Effect Keyboard",
    }
}

fn switch_type_label(code: u8) -> &'static str {
    match code {
        1 => "Magnetic White / Jade (Type 1)",
        2 => "Magnetic Jade Pro (Type 2)",
        3 => "Magnetic Low-Profile (Type 3)",
        0 => "Default Magnetic",
        _ => "Magnetic Hall-Effect",
    }
}

fn drain_input(dev: &hidapi::HidDevice) {
    let mut buf = [0u8; REPORT_LEN + 1];
    while let Ok(n) = dev.read_timeout(&mut buf, 0) {
        if n == 0 {
            break;
        }
    }
}

fn send_he_packet(dev: &hidapi::HidDevice, pkt: &[u8; REPORT_LEN]) -> Result<()> {
    let mut with_rid = [0u8; REPORT_LEN + 1];
    with_rid[0] = 0x00;
    with_rid[1..].copy_from_slice(pkt);
    if dev.send_output_report(&with_rid).is_ok() {
        return Ok(());
    }
    if let Ok(n) = dev.write(&with_rid)
        && n == with_rid.len()
    {
        return Ok(());
    }
    let n = dev.write(pkt).context("write NuPhy HE 64-byte packet")?;
    if n != pkt.len() {
        bail!("short NuPhy HE write ({n} bytes)");
    }
    Ok(())
}

fn transact_he(
    dev: &hidapi::HidDevice,
    cmd: u8,
    addr: u16,
    len: u8,
    data: &[u8],
) -> Result<Vec<u8>> {
    let pkt = build_he_packet(cmd, addr, len, data)?;
    let mut last_err = anyhow!("NuPhy HE transaction failed");

    for _ in 0..3 {
        if let Err(e) = send_he_packet(dev, &pkt) {
            last_err = e;
            continue;
        }
        let deadline = Instant::now() + Duration::from_millis(750);
        while Instant::now() < deadline {
            let mut raw = [0u8; REPORT_LEN + 1];
            let n = match dev.read_timeout(&mut raw, 80) {
                Ok(n) => n,
                Err(e) => {
                    last_err = anyhow!("HID read error: {e}");
                    break;
                }
            };
            if n == 0 {
                continue;
            }
            let mut rep = [0u8; REPORT_LEN];
            if n == REPORT_LEN {
                rep.copy_from_slice(&raw[..REPORT_LEN]);
            } else if n == REPORT_LEN + 1 {
                rep.copy_from_slice(&raw[1..=REPORT_LEN]);
            } else {
                continue;
            }
            let rep_addr = u16::from_le_bytes([rep[5], rep[6]]);
            if rep[0] == FLAG_REPLY && rep[1] == cmd && rep_addr == addr {
                return decode_he_reply(&rep, cmd, usize::from(len));
            }
        }
    }
    Err(last_err)
}

fn read_region_bytes(dev: &hidapi::HidDevice, cmd: u8, addr: u16, total: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(total);
    while out.len() < total {
        let chunk = (total - out.len()).min(CHUNK);
        let cur_addr = addr
            .checked_add(u16::try_from(out.len()).context("address overflow")?)
            .ok_or_else(|| anyhow!("address overflow"))?;
        let part = transact_he(dev, cmd, cur_addr, chunk as u8, &[])?;
        out.extend_from_slice(&part[..chunk.min(part.len())]);
    }
    Ok(out)
}

fn bcd_digits(bcd: u16) -> Option<u32> {
    (0..4).rev().try_fold(0u32, |acc, i| {
        let d = u32::from((bcd >> (4 * i)) & 0x0F);
        (d < 10).then_some(acc * 10 + d)
    })
}

pub struct NuPhyHeDevice {
    info: DeviceInfo,
    path: Option<CString>,
    firmware_bcd: u16,
    firmware_built: String,
    active_mode: u8,
    switch_code: u8,
    /// Active physical key slots `(slot_idx, key_label)` discovered from factory matrix.
    active_slots: Vec<(u8, String)>,
    last_preset: String,
    api_cache: Option<hidapi::HidApi>,
    cached_dev: Option<hidapi::HidDevice>,
    cached_first_record: Option<(TravelRecord, Instant)>,
}

impl NuPhyHeDevice {
    fn open_fresh_dev(&mut self) -> Result<hidapi::HidDevice> {
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| anyhow!("NuPhy Field75 HE V2 is currently unplugged"))?
            .clone();
        if self.api_cache.is_none() {
            self.api_cache = Some(hidapi::HidApi::new().context("initialize hidapi")?);
        }
        let dev = match self.api_cache.as_ref().and_then(|api| api.open_path(&path).ok()) {
            Some(d) => d,
            None => {
                let fresh = hidapi::HidApi::new().context("initialize hidapi")?;
                let d = fresh
                    .open_path(&path)
                    .context("open NuPhy HE HID control interface (close drive.nuphy.io if open in browser)")?;
                self.api_cache = Some(fresh);
                d
            }
        };
        drain_input(&dev);
        Ok(dev)
    }

    fn with_dev<T>(&mut self, mut f: impl FnMut(&mut Self, &hidapi::HidDevice) -> Result<T>) -> Result<T> {
        let had_cached = self.cached_dev.is_some();
        let dev = match self.cached_dev.take() {
            Some(d) => {
                drain_input(&d);
                d
            }
            None => self.open_fresh_dev()?,
        };
        match f(self, &dev) {
            Ok(val) => {
                self.cached_dev = Some(dev);
                Ok(val)
            }
            Err(first_err) => {
                drop(dev);
                if !had_cached {
                    return Err(first_err);
                }
                let fresh = self.open_fresh_dev()?;
                let val = f(self, &fresh)?;
                self.cached_dev = Some(fresh);
                Ok(val)
            }
        }
    }

    fn check_firmware_writable(&self) -> Result<()> {
        let Some(num) = bcd_digits(self.firmware_bcd) else {
            bail!(
                "refusing onboard write: non-BCD firmware version 0x{:04X}",
                self.firmware_bcd
            );
        };
        if !(110..=299).contains(&num) {
            bail!(
                "refusing onboard write: firmware v{}.{:02} is outside verified range 1.10..=2.99",
                num / 100,
                num % 100
            );
        }
        Ok(())
    }

    fn backups_dir() -> PathBuf {
        let base = Settings::path()
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("backups")
    }

    fn save_auto_backup(&self, dev: &hidapi::HidDevice, travel: &[u8]) -> Result<PathBuf> {
        let matrix = read_region_bytes(dev, CMD_GET_MATRIX, 0, MATRIX_TOTAL_BYTES)?;
        let backup = HeBackupFile {
            vid: self.info.vid.unwrap_or(NUPHY_VID),
            pid: self.info.pid.unwrap_or(FIELD75_HE_PID),
            firmware_bcd: self.firmware_bcd,
            travel: travel.to_vec(),
            matrix,
        };
        let dir = Self::backups_dir();
        fs::create_dir_all(&dir).context("create NuPhy backups folder")?;
        let json = serde_json::to_string_pretty(&backup).context("serialize NuPhy backup")?;

        let latest = dir.join(format!(
            "nuphy-{:04x}-latest.json",
            self.info.pid.unwrap_or(FIELD75_HE_PID)
        ));
        fs::write(&latest, &json).context("write latest NuPhy backup")?;

        let initial = dir.join(format!(
            "nuphy-{:04x}-initial.json",
            self.info.pid.unwrap_or(FIELD75_HE_PID)
        ));
        if !initial.exists() {
            let _ = fs::write(&initial, &json);
        }
        Ok(latest)
    }

    fn write_travel_diff_and_verify(
        &self,
        dev: &hidapi::HidDevice,
        current: &[u8],
        desired: &[u8],
    ) -> Result<()> {
        self.check_firmware_writable()?;
        if current.len() != TRAVEL_TOTAL_BYTES || desired.len() != TRAVEL_TOTAL_BYTES {
            bail!("invalid travel buffer size");
        }
        if current == desired {
            return Ok(());
        }

        let _ = self.save_auto_backup(dev, current)?;

        let max_chunk = (CHUNK / TRAVEL_RECORD_LEN) * TRAVEL_RECORD_LEN; // 56 bytes = 7 records
        for mode in 0..usize::from(MODES) {
            let mode_base = mode * TRAVEL_MODE_BYTES;
            let mut slot = 0usize;
            while slot < MATRIX_SLOTS {
                let at = mode_base + slot * TRAVEL_RECORD_LEN;
                if current[at..at + TRAVEL_RECORD_LEN] == desired[at..at + TRAVEL_RECORD_LEN] {
                    slot += 1;
                    continue;
                }
                let start_at = at;
                let mut end_at = at + TRAVEL_RECORD_LEN;
                slot += 1;
                while slot < MATRIX_SLOTS && (end_at - start_at) + TRAVEL_RECORD_LEN <= max_chunk {
                    let next_at = mode_base + slot * TRAVEL_RECORD_LEN;
                    if current[next_at..next_at + TRAVEL_RECORD_LEN]
                        == desired[next_at..next_at + TRAVEL_RECORD_LEN]
                    {
                        break;
                    }
                    end_at += TRAVEL_RECORD_LEN;
                    slot += 1;
                }
                let payload = &desired[start_at..end_at];
                let _ = transact_he(
                    dev,
                    CMD_SET_TRAVEL,
                    start_at as u16,
                    payload.len() as u8,
                    payload,
                )?;
            }
        }

        let verify = read_region_bytes(dev, CMD_GET_TRAVEL, 0, TRAVEL_TOTAL_BYTES)?;
        if verify != desired {
            bail!("NuPhy HE travel verification mismatch after write");
        }
        Ok(())
    }

    fn read_mode_travel_config(&mut self) -> Result<HeTravelConfig> {
        let (active_mode, raw_mode) = self.with_dev(|this, dev| {
            let base = read_region_bytes(dev, CMD_GET_BASE, 0, 16)?;
            if base[0] < MODES {
                this.active_mode = base[0];
            }
            let mode_offset = u16::from(this.active_mode) * (TRAVEL_MODE_BYTES as u16);
            let raw_mode =
                read_region_bytes(dev, CMD_GET_TRAVEL, mode_offset, TRAVEL_MODE_BYTES)?;
            Ok((this.active_mode, raw_mode))
        })?;

        let mut keys = Vec::with_capacity(self.active_slots.len());
        for (slot, label) in &self.active_slots {
            let idx = usize::from(*slot) * TRAVEL_RECORD_LEN;
            let mut arr = [0u8; TRAVEL_RECORD_LEN];
            arr.copy_from_slice(&raw_mode[idx..idx + TRAVEL_RECORD_LEN]);
            let rec = TravelRecord(arr);
            keys.push(HeKeyTravel {
                slot: *slot,
                label: label.clone(),
                trigger: rec.trigger_str(),
                actuation_mm: f64::from(rec.actuation_um()) / 1000.0,
                press_mm: f64::from(rec.press_um()) / 1000.0,
                release_mm: f64::from(rec.release_um()) / 1000.0,
                upper_deadzone_mm: f64::from(rec.upper_deadzone_um()) / 1000.0,
                lower_deadzone_mm: f64::from(rec.lower_deadzone_um()) / 1000.0,
            });
        }

        Ok(HeTravelConfig { active_mode, keys })
    }

    fn mutate_active_mode_records<F>(&mut self, mut edit: F) -> Result<()>
    where
        F: FnMut(u8, &str, &mut TravelRecord) -> Result<()>,
    {
        self.with_dev(|this, dev| {
            let base = read_region_bytes(dev, CMD_GET_BASE, 0, 16)?;
            if base[0] < MODES {
                this.active_mode = base[0];
            }
            let current = read_region_bytes(dev, CMD_GET_TRAVEL, 0, TRAVEL_TOTAL_BYTES)?;
            let mut desired = current.clone();
            let mode_base = usize::from(this.active_mode) * TRAVEL_MODE_BYTES;

            for (slot, label) in &this.active_slots {
                let idx = mode_base + usize::from(*slot) * TRAVEL_RECORD_LEN;
                let mut arr = [0u8; TRAVEL_RECORD_LEN];
                arr.copy_from_slice(&desired[idx..idx + TRAVEL_RECORD_LEN]);
                let mut rec = TravelRecord(arr);
                edit(*slot, label, &mut rec)?;
                desired[idx..idx + TRAVEL_RECORD_LEN].copy_from_slice(&rec.0);
            }

            this.write_travel_diff_and_verify(dev, &current, &desired)
        })
    }

    fn first_active_record(&mut self) -> Result<TravelRecord> {
        if let Some((rec, ts)) = self.cached_first_record
            && ts.elapsed() < Duration::from_millis(250)
        {
            return Ok(rec);
        }
        let rec = self.with_dev(|this, dev| {
            let slot = this.active_slots.first().map_or(0, |(s, _)| *s);
            let addr =
                u16::from(this.active_mode) * (TRAVEL_MODE_BYTES as u16) + u16::from(slot) * 8;
            let bytes = read_region_bytes(dev, CMD_GET_TRAVEL, addr, TRAVEL_RECORD_LEN)?;
            let mut arr = [0u8; TRAVEL_RECORD_LEN];
            arr.copy_from_slice(&bytes[..TRAVEL_RECORD_LEN]);
            Ok(TravelRecord(arr))
        })?;
        self.cached_first_record = Some((rec, Instant::now()));
        Ok(rec)
    }

    fn read_active_mode_keymap(&mut self) -> Result<Vec<u16>> {
        let raw = self.with_dev(|this, dev| {
            let base = read_region_bytes(dev, CMD_GET_BASE, 0, 16)?;
            if base[0] < MODES {
                this.active_mode = base[0];
            }
            let mode_addr = u16::from(this.active_mode)
                * u16::from(LAYERS_PER_MODE)
                * (LAYER_BYTES as u16);
            read_region_bytes(
                dev,
                CMD_GET_MATRIX,
                mode_addr,
                usize::from(LAYERS_PER_MODE) * LAYER_BYTES,
            )
        })?;
        let mut out =
            Vec::with_capacity(usize::from(LAYERS_PER_MODE) * self.active_slots.len());
        for layer in 0..usize::from(LAYERS_PER_MODE) {
            let l_base = layer * LAYER_BYTES;
            for (slot, _) in &self.active_slots {
                let off = l_base + usize::from(*slot) * ACTION_LEN;
                let a = [raw[off], raw[off + 1], raw[off + 2]];
                let code = match a {
                    [0, 0, 0] => 0x0000,
                    [0x10, _mods, usage] if usage != 0 => u16::from(usage),
                    [0x10, mods, 0] if mods != 0 => {
                        0x00E0 + (mods.trailing_zeros().min(7) as u16)
                    }
                    [0xF0, 0xFF, l] => 0x5220 | u16::from(l),
                    _ => 0xFFFE, // Special/DKS/Media preserved marker
                };
                out.push(code);
            }
        }
        Ok(out)
    }

    fn write_active_mode_keymap(&mut self, grid: &[u16]) -> Result<()> {
        self.check_firmware_writable()?;
        let cols = self.active_slots.len();
        let expected = usize::from(LAYERS_PER_MODE) * cols;
        if grid.len() != expected {
            bail!("keymap grid length {} != expected {expected}", grid.len());
        }
        let (current, desired) = self.with_dev(|this, dev| {
            let travel_snap = read_region_bytes(dev, CMD_GET_TRAVEL, 0, TRAVEL_TOTAL_BYTES)?;
            let _ = this.save_auto_backup(dev, &travel_snap)?;
            let current = read_region_bytes(dev, CMD_GET_MATRIX, 0, MATRIX_TOTAL_BYTES)?;
            let mut desired = current.clone();
            let mode_layer_start = usize::from(this.active_mode) * usize::from(LAYERS_PER_MODE);

            for layer in 0..usize::from(LAYERS_PER_MODE) {
                let seg_base = (mode_layer_start + layer) * LAYER_BYTES;
                for (col_idx, (slot, _)) in this.active_slots.iter().enumerate() {
                    let code = grid[layer * cols + col_idx];
                    let off = seg_base + usize::from(*slot) * ACTION_LEN;
                    let cur_act = [current[off], current[off + 1], current[off + 2]];

                    // Never overwrite bootloader/factory-reset or DKS/Mod-Tap/Snap-Tap slots unless unchanged.
                    if (cur_act[0] == 0xF0 && (cur_act[1] == 0x07 || cur_act[1] == 0x08))
                        || (0x90..=0x95).contains(&cur_act[0])
                        || code == 0xFFFE
                    {
                        continue;
                    }

                    let new_act = if code == 0 {
                        [0, 0, 0]
                    } else if (0x0004..=0x00A4).contains(&code) {
                        [0x10, 0x00, code as u8]
                    } else if (0x00E0..=0x00E7).contains(&code) {
                        [0x10, 1u8 << (code - 0x00E0), 0x00]
                    } else if (0x5220..=0x522B).contains(&code) {
                        [0xF0, 0xFF, (code & 0x0F) as u8]
                    } else {
                        continue;
                    };
                    desired[off..off + ACTION_LEN].copy_from_slice(&new_act);
                }
            }

            if current != desired {
                // Write changed 3-byte action entries within writable 0..384 bytes of each layer.
                for seg in 0..(usize::from(MODES) * usize::from(LAYERS_PER_MODE)) {
                    let seg_base = seg * LAYER_BYTES;
                    for slot in 0..MATRIX_SLOTS {
                        let off = seg_base + slot * ACTION_LEN;
                        if current[off..off + ACTION_LEN] != desired[off..off + ACTION_LEN] {
                            let _ = transact_he(
                                dev,
                                CMD_SET_MATRIX,
                                off as u16,
                                ACTION_LEN as u8,
                                &desired[off..off + ACTION_LEN],
                            )?;
                        }
                    }
                }
            }
            Ok((current, desired))
        })?;
        let _ = (current, desired);
        Ok(())
    }
}

impl Device for NuPhyHeDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn controls(&self) -> Vec<Control> {
        let connected = self.info.connected;
        let slot_labels: Vec<String> = self.active_slots.iter().map(|(_, l)| l.clone()).collect();
        let mut ctrls = vec![
            Control {
                id: "firmware_detail".to_owned(),
                label: "Firmware & Build".to_owned(),
                group: "Device Status & Info".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "active_mode".to_owned(),
                label: "Active Hardware Mode".to_owned(),
                group: "Device Status & Info".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "switch_info".to_owned(),
                label: "Magnetic Switches".to_owned(),
                group: "Device Status & Info".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "he_preset".to_owned(),
                label: "Hall-Effect Tuning Preset".to_owned(),
                group: "Quick Profiles".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("custom".to_owned(), "Current / Custom Onboard".to_owned()),
                        (
                            "fps_rapid".to_owned(),
                            "Competitive FPS (0.40 mm • Rapid 0.10 mm)".to_owned(),
                        ),
                        (
                            "wasd_hybrid".to_owned(),
                            "WASD Rapid (0.35 mm) + Typing Normal (1.40 mm)".to_owned(),
                        ),
                        (
                            "balanced_rapid".to_owned(),
                            "Balanced Gaming (0.80 mm • Rapid 0.15 mm)".to_owned(),
                        ),
                        (
                            "office_normal".to_owned(),
                            "Precision Typing (1.50 mm • Normal Trigger)".to_owned(),
                        ),
                    ],
                },
                writable: connected,
            },
            Control {
                id: "global_trigger".to_owned(),
                label: "All-Keys Trigger Mode".to_owned(),
                group: "Global Hall-Effect Tuning".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("normal".to_owned(), "Normal Actuation".to_owned()),
                        ("rapid".to_owned(), "Rapid Trigger (RT)".to_owned()),
                        (
                            "continuous".to_owned(),
                            "Continuous Rapid Trigger".to_owned(),
                        ),
                    ],
                },
                writable: connected,
            },
            Control {
                id: "global_actuation".to_owned(),
                label: "All-Keys Actuation Point".to_owned(),
                group: "Global Hall-Effect Tuning".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.10,
                    max: 3.30,
                    step: 0.05,
                    unit: "mm".to_owned(),
                },
                writable: connected,
            },
            Control {
                id: "global_rt_press".to_owned(),
                label: "All-Keys RT Press Sensitivity".to_owned(),
                group: "Global Hall-Effect Tuning".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.05,
                    max: 2.00,
                    step: 0.05,
                    unit: "mm".to_owned(),
                },
                writable: connected,
            },
            Control {
                id: "global_rt_release".to_owned(),
                label: "All-Keys RT Release Sensitivity".to_owned(),
                group: "Global Hall-Effect Tuning".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.05,
                    max: 2.00,
                    step: 0.05,
                    unit: "mm".to_owned(),
                },
                writable: connected,
            },
            Control {
                id: "global_upper_dz".to_owned(),
                label: "All-Keys Top Dead Zone".to_owned(),
                group: "Global Hall-Effect Tuning".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.00,
                    max: 1.00,
                    step: 0.05,
                    unit: "mm".to_owned(),
                },
                writable: connected,
            },
            Control {
                id: "global_lower_dz".to_owned(),
                label: "All-Keys Bottom Dead Zone".to_owned(),
                group: "Global Hall-Effect Tuning".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.00,
                    max: 1.00,
                    step: 0.05,
                    unit: "mm".to_owned(),
                },
                writable: connected,
            },
        ];

        if connected && !self.active_slots.is_empty() {
            ctrls.push(Control {
                id: "he_travel".to_owned(),
                label: "Per-Key Hall-Effect Travel & Rapid Trigger".to_owned(),
                group: "Per-Key Hall-Effect Inspector".to_owned(),
                kind: ControlKind::HallEffect { modes: MODES },
                writable: true,
            });
            ctrls.push(Control {
                id: "keymap".to_owned(),
                label: "Keymap (4 Layers of Active Mode)".to_owned(),
                group: "Key Remapping".to_owned(),
                kind: ControlKind::KeyGrid {
                    layers: LAYERS_PER_MODE,
                    rows: 1,
                    cols: u8::try_from(slot_labels.len()).unwrap_or(83),
                    slot_labels,
                },
                writable: true,
            });
        }

        ctrls.extend([
            Control {
                id: "optimize_performance".to_owned(),
                label: "Optimize Hall-Effect Rapid Trigger (Gaming)".to_owned(),
                group: "Backup & Firmware Tools".to_owned(),
                kind: ControlKind::Action,
                writable: connected,
            },
            Control {
                id: "export_backup".to_owned(),
                label: "Export Onboard Backup JSON…".to_owned(),
                group: "Backup & Firmware Tools".to_owned(),
                kind: ControlKind::Action,
                writable: connected,
            },
            Control {
                id: "restore_backup".to_owned(),
                label: "Restore Onboard Backup JSON…".to_owned(),
                group: "Backup & Firmware Tools".to_owned(),
                kind: ControlKind::Action,
                writable: connected,
            },
            Control {
                id: "open_nuphyio".to_owned(),
                label: "Open NuPhyIO Console (DKS / Snap Tap / RGB / Firmware)…".to_owned(),
                group: "Backup & Firmware Tools".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
        ]);
        ctrls
    }

    fn get(&mut self, id: &str) -> Result<Value> {
        if !self.info.connected {
            return match id {
                "firmware_detail" => Ok(Value::Text("Standby (Keyboard Unplugged)".to_owned())),
                "active_mode" => Ok(Value::Text("Standby".to_owned())),
                "switch_info" => Ok(Value::Text("Magnetic Hall-Effect".to_owned())),
                "he_preset" => Ok(Value::Text(self.last_preset.clone())),
                _ => Ok(Value::Float(0.0)),
            };
        }

        match id {
            "firmware_detail" => {
                let fw = self.info.firmware.as_deref().unwrap_or("unknown");
                if self.firmware_built.is_empty() {
                    Ok(Value::Text(fw.to_owned()))
                } else {
                    Ok(Value::Text(format!("{fw} (Built {})", self.firmware_built)))
                }
            }
            "active_mode" => {
                if let Ok(mode) = self.with_dev(|this, dev| {
                    let base = read_region_bytes(dev, CMD_GET_BASE, 0, 16)?;
                    if base[0] < MODES {
                        this.active_mode = base[0];
                    }
                    Ok(this.active_mode)
                }) {
                    self.active_mode = mode;
                }
                let mode_desc = match self.active_mode {
                    0 => "M1 (Mode 1 — Primary / Win)",
                    1 => "M2 (Mode 2 — Secondary / Mac)",
                    2 => "M3 (Mode 3 — Gaming Profile)",
                    _ => "Unknown Mode",
                };
                Ok(Value::Text(mode_desc.to_owned()))
            }
            "switch_info" => Ok(Value::Text(format!(
                "{} • {} active keys",
                switch_type_label(self.switch_code),
                self.active_slots.len()
            ))),
            "he_preset" => Ok(Value::Text(self.last_preset.clone())),
            "global_trigger" => {
                let rec = self.first_active_record()?;
                Ok(Value::Text(rec.trigger_str()))
            }
            "global_actuation" => {
                let rec = self.first_active_record()?;
                Ok(Value::Float(f64::from(rec.actuation_um()) / 1000.0))
            }
            "global_rt_press" => {
                let rec = self.first_active_record()?;
                Ok(Value::Float(f64::from(rec.press_um()) / 1000.0))
            }
            "global_rt_release" => {
                let rec = self.first_active_record()?;
                Ok(Value::Float(f64::from(rec.release_um()) / 1000.0))
            }
            "global_upper_dz" => {
                let rec = self.first_active_record()?;
                Ok(Value::Float(f64::from(rec.upper_deadzone_um()) / 1000.0))
            }
            "global_lower_dz" => {
                let rec = self.first_active_record()?;
                Ok(Value::Float(f64::from(rec.lower_deadzone_um()) / 1000.0))
            }
            "he_travel" => Ok(Value::HeTravel(self.read_mode_travel_config()?)),
            "keymap" => Ok(Value::Grid(self.read_active_mode_keymap()?)),
            other => bail!("unknown NuPhy HE control '{other}'"),
        }
    }

    fn set(&mut self, id: &str, v: &Value) -> Result<()> {
        self.cached_first_record = None;
        if id == "open_nuphyio" {
            Command::new("cmd")
                .args(["/C", "start", "", NUPHYIO_URL])
                .spawn()
                .context("open NuPhyIO web console")?;
            return Ok(());
        }
        if !self.info.connected {
            bail!("NuPhy Field75 HE V2 is currently unplugged");
        }

        match id {
            "optimize_performance" => {
                self.mutate_active_mode_records(|_, label, rec| {
                    if matches!(label, "W" | "A" | "S" | "D") {
                        rec.set_trigger_str("rapid")?;
                        rec.set_actuation_mm(0.35)?;
                        rec.set_press_mm(0.10)?;
                        rec.set_release_mm(0.10)
                    } else {
                        rec.set_trigger_str("normal")?;
                        rec.set_actuation_mm(1.40)
                    }
                })?;
                self.last_preset = "wasd_hybrid".to_owned();
                Ok(())
            }
            "he_preset" => {
                let Value::Text(preset) = v else {
                    bail!("expected preset string");
                };
                match preset.as_str() {
                    "custom" => {}
                    "fps_rapid" => {
                        self.mutate_active_mode_records(|_, _, rec| {
                            rec.set_trigger_str("rapid")?;
                            rec.set_actuation_mm(0.40)?;
                            rec.set_press_mm(0.10)?;
                            rec.set_release_mm(0.10)
                        })?;
                    }
                    "wasd_hybrid" => {
                        self.mutate_active_mode_records(|_, label, rec| {
                            if matches!(label, "W" | "A" | "S" | "D") {
                                rec.set_trigger_str("rapid")?;
                                rec.set_actuation_mm(0.35)?;
                                rec.set_press_mm(0.10)?;
                                rec.set_release_mm(0.10)
                            } else {
                                rec.set_trigger_str("normal")?;
                                rec.set_actuation_mm(1.40)
                            }
                        })?;
                    }
                    "balanced_rapid" => {
                        self.mutate_active_mode_records(|_, _, rec| {
                            rec.set_trigger_str("rapid")?;
                            rec.set_actuation_mm(0.80)?;
                            rec.set_press_mm(0.15)?;
                            rec.set_release_mm(0.15)
                        })?;
                    }
                    "office_normal" => {
                        self.mutate_active_mode_records(|_, _, rec| {
                            rec.set_trigger_str("normal")?;
                            rec.set_actuation_mm(1.50)
                        })?;
                    }
                    other => bail!("unknown HE preset '{other}'"),
                }
                self.last_preset = preset.clone();
                Ok(())
            }
            "global_trigger" => {
                let Value::Text(mode_str) = v else {
                    bail!("expected trigger mode string");
                };
                self.mutate_active_mode_records(|_, _, rec| rec.set_trigger_str(mode_str))?;
                self.last_preset = "custom".to_owned();
                Ok(())
            }
            "global_actuation" => {
                let mm = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected numeric actuation mm"),
                };
                self.mutate_active_mode_records(|_, _, rec| rec.set_actuation_mm(mm))?;
                self.last_preset = "custom".to_owned();
                Ok(())
            }
            "global_rt_press" => {
                let mm = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected numeric press sensitivity mm"),
                };
                self.mutate_active_mode_records(|_, _, rec| rec.set_press_mm(mm))?;
                self.last_preset = "custom".to_owned();
                Ok(())
            }
            "global_rt_release" => {
                let mm = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected numeric release sensitivity mm"),
                };
                self.mutate_active_mode_records(|_, _, rec| rec.set_release_mm(mm))?;
                self.last_preset = "custom".to_owned();
                Ok(())
            }
            "global_upper_dz" => {
                let mm = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected numeric deadzone mm"),
                };
                self.mutate_active_mode_records(|_, _, rec| rec.set_upper_deadzone_mm(mm))?;
                Ok(())
            }
            "global_lower_dz" => {
                let mm = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected numeric deadzone mm"),
                };
                self.mutate_active_mode_records(|_, _, rec| rec.set_lower_deadzone_mm(mm))?;
                Ok(())
            }
            "he_travel" => {
                let Value::HeTravel(cfg) = v else {
                    bail!("expected HeTravelConfig value");
                };
                self.with_dev(|this, dev| {
                    let current = read_region_bytes(dev, CMD_GET_TRAVEL, 0, TRAVEL_TOTAL_BYTES)?;
                    let mut desired = current.clone();
                    let target_mode = cfg.active_mode.min(MODES - 1);
                    let mode_base = usize::from(target_mode) * TRAVEL_MODE_BYTES;

                    for k in &cfg.keys {
                        if usize::from(k.slot) >= MATRIX_SLOTS {
                            continue;
                        }
                        let idx = mode_base + usize::from(k.slot) * TRAVEL_RECORD_LEN;
                        let mut arr = [0u8; TRAVEL_RECORD_LEN];
                        arr.copy_from_slice(&desired[idx..idx + TRAVEL_RECORD_LEN]);
                        let mut rec = TravelRecord(arr);
                        rec.set_trigger_str(&k.trigger)?;
                        rec.set_actuation_mm(k.actuation_mm)?;
                        rec.set_press_mm(k.press_mm)?;
                        rec.set_release_mm(k.release_mm)?;
                        rec.set_upper_deadzone_mm(k.upper_deadzone_mm)?;
                        rec.set_lower_deadzone_mm(k.lower_deadzone_mm)?;
                        desired[idx..idx + TRAVEL_RECORD_LEN].copy_from_slice(&rec.0);
                    }

                    this.write_travel_diff_and_verify(dev, &current, &desired)
                })?;
                self.last_preset = "custom".to_owned();
                Ok(())
            }
            "keymap" => {
                let Value::Grid(grid) = v else {
                    bail!("expected Grid value");
                };
                self.write_active_mode_keymap(grid)
            }
            "export_backup" => {
                let path = match v {
                    Value::Text(p) if !p.trim().is_empty() => PathBuf::from(p),
                    _ => {
                        let stamp = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let default_name = format!("nuphy-field75he-backup-{stamp}.json");
                        let picked = std::thread::spawn(move || {
                            rfd::FileDialog::new()
                                .set_file_name(&default_name)
                                .add_filter("OpenAIO NuPhy Backup", &["json"])
                                .save_file()
                        })
                        .join()
                        .map_err(|_| anyhow!("file dialog thread panicked"))?;
                        picked.ok_or_else(|| anyhow!("backup export cancelled"))?
                    }
                };
                let backup = self.with_dev(|this, dev| {
                    let travel = read_region_bytes(dev, CMD_GET_TRAVEL, 0, TRAVEL_TOTAL_BYTES)?;
                    let matrix = read_region_bytes(dev, CMD_GET_MATRIX, 0, MATRIX_TOTAL_BYTES)?;
                    Ok(HeBackupFile {
                        vid: this.info.vid.unwrap_or(NUPHY_VID),
                        pid: this.info.pid.unwrap_or(FIELD75_HE_PID),
                        firmware_bcd: this.firmware_bcd,
                        travel,
                        matrix,
                    })
                })?;
                let json = serde_json::to_string_pretty(&backup)?;
                fs::write(&path, json)
                    .with_context(|| format!("write backup to {}", path.display()))?;
                Ok(())
            }
            "restore_backup" => {
                let path = match v {
                    Value::Text(p) if !p.trim().is_empty() => PathBuf::from(p),
                    _ => {
                        let dir = Self::backups_dir();
                        let picked = std::thread::spawn(move || {
                            let mut dlg = rfd::FileDialog::new()
                                .add_filter("OpenAIO NuPhy Backup", &["json"]);
                            if dir.is_dir() {
                                dlg = dlg.set_directory(dir);
                            }
                            dlg.pick_file()
                        })
                        .join()
                        .map_err(|_| anyhow!("file dialog thread panicked"))?;
                        picked.ok_or_else(|| anyhow!("backup restore cancelled"))?
                    }
                };
                let raw = fs::read_to_string(&path)
                    .with_context(|| format!("read backup {}", path.display()))?;
                let backup: HeBackupFile =
                    serde_json::from_str(&raw).context("parse NuPhy backup JSON")?;
                if backup.pid != self.info.pid.unwrap_or(FIELD75_HE_PID) {
                    bail!(
                        "backup PID {:04X} does not match connected keyboard",
                        backup.pid
                    );
                }
                self.with_dev(|this, dev| {
                    let cur_travel = read_region_bytes(dev, CMD_GET_TRAVEL, 0, TRAVEL_TOTAL_BYTES)?;
                    this.write_travel_diff_and_verify(dev, &cur_travel, &backup.travel)?;

                    if backup.matrix.len() == MATRIX_TOTAL_BYTES {
                        let cur_matrix =
                            read_region_bytes(dev, CMD_GET_MATRIX, 0, MATRIX_TOTAL_BYTES)?;
                        let mut desired_matrix = cur_matrix.clone();
                        for seg in 0..(usize::from(MODES) * usize::from(LAYERS_PER_MODE)) {
                            let seg_base = seg * LAYER_BYTES;
                            for slot in 0..MATRIX_SLOTS {
                                let off = seg_base + slot * ACTION_LEN;
                                let cur_act = [
                                    cur_matrix[off],
                                    cur_matrix[off + 1],
                                    cur_matrix[off + 2],
                                ];
                                // Never overwrite bootloader/factory-reset slots.
                                if cur_act[0] == 0xF0 && (cur_act[1] == 0x07 || cur_act[1] == 0x08)
                                {
                                    continue;
                                }
                                desired_matrix[off..off + ACTION_LEN]
                                    .copy_from_slice(&backup.matrix[off..off + ACTION_LEN]);
                            }
                        }
                        if cur_matrix != desired_matrix {
                            for seg in 0..(usize::from(MODES) * usize::from(LAYERS_PER_MODE)) {
                                let seg_base = seg * LAYER_BYTES;
                                for slot in 0..MATRIX_SLOTS {
                                    let off = seg_base + slot * ACTION_LEN;
                                    if cur_matrix[off..off + ACTION_LEN]
                                        != desired_matrix[off..off + ACTION_LEN]
                                    {
                                        let _ = transact_he(
                                            dev,
                                            CMD_SET_MATRIX,
                                            off as u16,
                                            ACTION_LEN as u8,
                                            &desired_matrix[off..off + ACTION_LEN],
                                        )?;
                                    }
                                }
                            }
                            let verify_matrix =
                                read_region_bytes(dev, CMD_GET_MATRIX, 0, MATRIX_TOTAL_BYTES)?;
                            if verify_matrix != desired_matrix {
                                bail!("NuPhy HE keymap verification mismatch after restore");
                            }
                        }
                    }
                    Ok(())
                })?;
                Ok(())
            }
            other => bail!("unknown or read-only NuPhy HE control '{other}'"),
        }
    }

    fn poll_ids(&self) -> Vec<String> {
        if self.info.connected {
            vec!["active_mode".to_owned()]
        } else {
            Vec::new()
        }
    }
}

pub struct NuPhyHeDriver;

impl NuPhyHeDriver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for NuPhyHeDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for NuPhyHeDriver {
    fn name(&self) -> &str {
        "nuphy_he"
    }

    fn scan(&mut self, ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>> {
        let mut devices = Vec::new();

        for d in ctx.hid.device_list() {
            if d.vendor_id() != NUPHY_VID || d.usage_page() != 0x0001 || d.usage() != 0x0000 {
                continue;
            }
            let pid = d.product_id();
            let Ok(dev) = ctx.hid.open_path(d.path()) else {
                continue;
            };
            drain_input(&dev);

            let Ok(info_bytes) = transact_he(&dev, CMD_GET_INFO, 0, CHUNK as u8, &[]) else {
                continue;
            };
            let firmware_bcd = u16::from_le_bytes([info_bytes[0], info_bytes[1]]);
            let end = info_bytes[2..]
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(info_bytes.len() - 2);
            let firmware_built = String::from_utf8_lossy(&info_bytes[2..2 + end])
                .trim()
                .to_owned();
            let fw_str = if let Some(num) = bcd_digits(firmware_bcd) {
                format!("v{}.{:02}", num / 100, num % 100)
            } else {
                format!("0x{firmware_bcd:04X}")
            };

            let active_mode = read_region_bytes(&dev, CMD_GET_BASE, 0, 16)
                .ok()
                .and_then(|b| (b[0] < MODES).then_some(b[0]))
                .unwrap_or(0);

            // Discover physical key slots from Layer 0 of factory key matrix (384 bytes).
            let mut active_slots = Vec::new();
            if let Ok(def_l0) =
                read_region_bytes(&dev, CMD_GET_DEFAULT_MATRIX, 0, MATRIX_SLOTS * ACTION_LEN)
            {
                for slot in 0..MATRIX_SLOTS {
                    let off = slot * ACTION_LEN;
                    let act = [def_l0[off], def_l0[off + 1], def_l0[off + 2]];
                    if let Some(lbl) = decode_slot_label(slot, act) {
                        active_slots.push((slot as u8, lbl));
                    }
                }
            }

            let switch_code = read_region_bytes(&dev, CMD_GET_TRAVEL, 0, TRAVEL_RECORD_LEN)
                .ok()
                .map_or(1, |b| b[0] & 0x1F);

            let id = format!("nuphy:{NUPHY_VID:04X}:{pid:04X}");
            devices.push(Box::new(NuPhyHeDevice {
                info: DeviceInfo {
                    id,
                    name: model_name(pid).to_owned(),
                    vendor: "NuPhy".to_owned(),
                    category: DeviceCategory::Keyboard,
                    vid: Some(NUPHY_VID),
                    pid: Some(pid),
                    firmware: Some(fw_str),
                    driver: "nuphy_he".to_owned(),
                    connected: true,
                    status_text: format!(
                        "Connected • Mode M{} • {} Hall-Effect Keys",
                        active_mode + 1,
                        active_slots.len()
                    ),
                    transport: "USB 64-Byte HE HID (0x0001:0x0000)".to_owned(),
                    update_url: Some(NUPHYIO_URL.to_owned()),
                    update_label: Some("Open NuPhyIO Console & Firmware Updater".to_owned()),
                },
                path: Some(d.path().to_owned()),
                firmware_bcd,
                firmware_built,
                active_mode,
                switch_code,
                active_slots,
                last_preset: "custom".to_owned(),
                api_cache: None,
                cached_dev: Some(dev),
                cached_first_record: None,
            }) as Box<dyn Device>);
            break;
        }

        if devices.is_empty() {
            devices.push(Box::new(NuPhyHeDevice {
                info: DeviceInfo {
                    id: format!("nuphy:{NUPHY_VID:04X}:{FIELD75_HE_PID:04X}"),
                    name: "NuPhy Field75 HE V2 75%".to_owned(),
                    vendor: "NuPhy".to_owned(),
                    category: DeviceCategory::Keyboard,
                    vid: Some(NUPHY_VID),
                    pid: Some(FIELD75_HE_PID),
                    firmware: None,
                    driver: "nuphy_he".to_owned(),
                    connected: false,
                    status_text: "Standby (Connect via USB cable to configure Hall-Effect switches)"
                        .to_owned(),
                    transport: "USB 64-Byte HE HID".to_owned(),
                    update_url: Some(NUPHYIO_URL.to_owned()),
                    update_label: Some("Open NuPhyIO Console & Firmware Updater".to_owned()),
                },
                path: None,
                firmware_bcd: 0,
                firmware_built: String::new(),
                active_mode: 0,
                switch_code: 1,
                active_slots: Vec::new(),
                last_preset: "custom".to_owned(),
                api_cache: None,
                cached_dev: None,
                cached_first_record: None,
            }) as Box<dyn Device>);
        }

        devices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field75_he_v2_live_travel_record_round_trips() {
        let mut rec = TravelRecord([0x01, 0x00, 0x4A, 0x00, 0x0E, 0x00, 0x0E, 0x00]);
        assert_eq!(rec.switch_type(), 1);
        assert_eq!(rec.trigger_str(), "normal");
        assert_eq!(rec.actuation_um(), 750);
        assert_eq!(rec.press_um(), 150);
        assert_eq!(rec.release_um(), 150);

        rec.set_trigger_str("rapid").expect("set rapid");
        rec.set_actuation_mm(0.40).expect("set 0.40mm");
        rec.set_press_mm(0.10).expect("set 0.10mm");
        assert_eq!(rec.0[0], 0x01, "switch byte preserved");
        assert_eq!(rec.trigger_str(), "rapid");
        assert_eq!(rec.actuation_um(), 400);
        assert_eq!(rec.press_um(), 100);
    }

    #[test]
    fn dangerous_nuphy_commands_are_blocked() {
        for bad_cmd in [0, 6, 168, 238, 242] {
            assert!(build_he_packet(bad_cmd, 0, 0, &[]).is_err());
        }
        let pkt = build_he_packet(CMD_GET_INFO, 0, 56, &[]).expect("valid info packet");
        assert_eq!(pkt[0], 0x55);
        assert_eq!(pkt[1], 3);
        assert_eq!(pkt[3], 56);
    }
}
