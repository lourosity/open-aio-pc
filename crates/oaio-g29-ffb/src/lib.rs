//! Native 64-bit Windows COM `IDirectInputEffectDriver` implementation for the
//! Logitech G29 (`046D:C24F MI_00`), translating DirectInput FFB effects into
//! 7-byte `hid-lg4ff` hardware commands inside 17-byte HID Output Reports.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::ffi::{CString, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Devices::HumanInterfaceDevice::HidD_SetOutputReport;
use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    WriteFile,
};
use windows::core::PCWSTR;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const E_POINTER: i32 = 0x8000_4003_u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
const E_FAIL: i32 = 0x8000_4005_u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: i32 = 0x8004_0111_u32 as i32;

const LOGITECH_VID: u16 = 0x046D;
const G29_NATIVE_PID: u16 = 0xC24F;
const G29_OUT_LEN: usize = 17;

// DirectInput DIEP_* flags
const DIEP_DURATION: u32 = 0x0000_0001;
const DIEP_GAIN: u32 = 0x0000_0004;
const DIEP_AXES: u32 = 0x0000_0020;
const DIEP_DIRECTION: u32 = 0x0000_0040;
const DIEP_ENVELOPE: u32 = 0x0000_0080;
const DIEP_TYPESPECIFICPARAMS: u32 = 0x0000_0100;
const DIEP_START: u32 = 0x2000_0000;
const DIEP_NODOWNLOAD: u32 = 0x8000_0000;

// DirectInput DIEFF_* flags
const DIEFF_CARTESIAN: u32 = 0x0000_0010;
const DIEFF_POLAR: u32 = 0x0000_0020;
const DIEFF_SPHERICAL: u32 = 0x0000_0040;

// DirectInput DIES_* and DIEGES_* flags
const DIES_SOLO: u32 = 0x0000_0001;
const DIEGES_PLAYING: u32 = 0x0000_0001;

// DirectInput DISFFC_* commands
const DISFFC_RESET: u32 = 0x0000_0001;
const DISFFC_STOPALL: u32 = 0x0000_0002;
const DISFFC_PAUSE: u32 = 0x0000_0004;
const DISFFC_CONTINUE: u32 = 0x0000_0008;
const DISFFC_SETACTUATORSON: u32 = 0x0000_0010;
const DISFFC_SETACTUATORSOFF: u32 = 0x0000_0020;

// DirectInput DIGFFS_* states
const DIGFFS_EMPTY: u32 = 0x0000_0001;
const DIGFFS_STOPPED: u32 = 0x0000_0002;
const DIGFFS_PAUSED: u32 = 0x0000_0004;
const DIGFFS_ACTUATORSON: u32 = 0x0000_0010;
const DIGFFS_ACTUATORSOFF: u32 = 0x0000_0020;
const DIGFFS_POWERON: u32 = 0x0000_0040;
const DIGFFS_SAFETYSWITCHON: u32 = 0x0000_0100;
const DIGFFS_USERFFSWITCHON: u32 = 0x0000_0400;

const INFINITE_DURATION: u32 = 0xFFFF_FFFF;

static GLOBAL_DLL_REFS: AtomicI32 = AtomicI32::new(0);

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// `{1ED6DDBB-0401-4498-A093-7D249203200C}` — Logitech G29 OEMForceFeedback CLSID.
pub const CLSID_G29_DI_FFB: Guid = Guid {
    data1: 0x1ED6_DDBB,
    data2: 0x0401,
    data3: 0x4498,
    data4: [0xA0, 0x93, 0x7D, 0x24, 0x92, 0x03, 0x20, 0x0C],
};

const IID_IUNKNOWN: Guid = Guid {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const IID_ICLASS_FACTORY: Guid = Guid {
    data1: 0x0000_0001,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const IID_IDIRECTINPUT_EFFECT_DRIVER: Guid = Guid {
    data1: 0x0253_8130,
    data2: 0x898F,
    data3: 0x11D0,
    data4: [0x9A, 0xD0, 0x00, 0xA0, 0xC9, 0xA0, 0x6E, 0x35],
};

#[repr(C)]
pub struct DiDriverVersions {
    pub dw_size: u32,
    pub dw_firmware_revision: u32,
    pub dw_hardware_revision: u32,
    pub dw_ff_driver_version: u32,
}

#[repr(C)]
pub struct DiDeviceState {
    pub dw_size: u32,
    pub dw_state: u32,
    pub dw_load: u32,
}

#[repr(C)]
pub struct DiHidFfInitInfo {
    pub dw_size: u32,
    pub pwsz_device_interface: *const u16,
    pub guid_instance: Guid,
}

#[repr(C)]
pub struct DiEnvelope {
    pub dw_size: u32,
    pub dw_attack_level: u32,
    pub dw_attack_time: u32,
    pub dw_fade_level: u32,
    pub dw_fade_time: u32,
}

#[repr(C)]
pub struct DiEffect {
    pub dw_size: u32,
    pub dw_flags: u32,
    pub dw_duration: u32,
    pub dw_sample_period: u32,
    pub dw_gain: u32,
    pub dw_trigger_button: u32,
    pub dw_trigger_repeat_interval: u32,
    pub c_axes: u32,
    pub rgdw_axes: *const u32,
    pub rgl_direction: *const i32,
    pub lp_envelope: *const DiEnvelope,
    pub cb_type_specific_params: u32,
    pub lpv_type_specific_params: *const c_void,
}

#[repr(C)]
pub struct DiConstantForce {
    pub l_magnitude: i32,
}

#[repr(C)]
pub struct DiRampForce {
    pub l_start: i32,
    pub l_end: i32,
}

#[repr(C)]
pub struct DiPeriodic {
    pub dw_magnitude: u32,
    pub l_offset: i32,
    pub dw_phase: u32,
    pub dw_period: u32,
}

#[repr(C)]
pub struct DiCondition {
    pub l_offset: i32,
    pub l_positive_coefficient: i32,
    pub l_negative_coefficient: i32,
    pub dw_positive_saturation: u32,
    pub dw_negative_saturation: u32,
    pub l_dead_band: i32,
}

/// Stops an onboard `hid-lg4ff` FFB slot (`0..=3`).
pub fn stop_slot(slot_id: u8) -> [u8; 7] {
    [(0x10u8 << (slot_id & 3)) | 0x03, 0, 0, 0, 0, 0, 0]
}

/// Encodes Constant Force on slot 0 (`new-lg4ff` `FF_CONSTANT`).
/// `level_s16` spans `-32768..=32767` (`0x80` = neutral zero torque).
pub fn encode_constant_slot0(first: bool, level_s16: i32) -> [u8; 7] {
    let op = if first { 0x01 } else { 0x0C };
    let clamped = level_s16.clamp(-0x8000, 0x7FFF);
    let byte = ((clamped + 0x8000) >> 8).clamp(0, 255) as u8;
    [0x10 | op, 0x00, byte, 0, 0, 0, 0]
}

fn scale_u16_bits(x: u32, bits: u32) -> u8 {
    let clamped = x.min(0xFFFF);
    (clamped >> (16 - bits)) as u8
}

fn scale_coeff_4(x: i32) -> u8 {
    let mag = x.unsigned_abs().saturating_mul(2).min(0xFFFF);
    (mag >> 12) as u8
}

fn scale_coeff_8(x: i32) -> u8 {
    let mag = x.unsigned_abs().saturating_mul(2).min(0xFFFF);
    (mag >> 8) as u8
}

/// Encodes Spring conditional effect on slot 1 (`0x0B` command).
pub fn encode_spring_slot1(
    first: bool,
    d1_s16: i32,
    d2_s16: i32,
    k1_s16: i32,
    k2_s16: i32,
    clip_u16: u16,
) -> [u8; 7] {
    if clip_u16 == 0 {
        return stop_slot(1);
    }
    let op = if first { 0x01 } else { 0x0C };
    let mut d1 = u32::from(((d1_s16.clamp(-0x8000, 0x7FFF) + 0x8000) & 0xFFFF) as u16) >> 5;
    let mut d2 = u32::from(((d2_s16.clamp(-0x8000, 0x7FFF) + 0x8000) & 0xFFFF) as u16) >> 5;
    let s1 = u8::from(k1_s16 < 0);
    let s2 = u8::from(k2_s16 < 0);
    let mut ak1 = k1_s16.saturating_abs();
    let mut ak2 = k2_s16.saturating_abs();
    if ak1 < 2048 {
        d1 = 0;
    } else {
        ak1 -= 2048;
    }
    if ak2 < 2048 {
        d2 = 2047;
    } else {
        ak2 -= 2048;
    }
    let c1 = scale_coeff_4(ak1);
    let c2 = scale_coeff_4(ak2);
    [
        0x20 | op,
        0x0B,
        (d1 >> 3) as u8,
        (d2 >> 3) as u8,
        (c2 << 4) | c1,
        (((d2 & 7) << 5) | ((d1 & 7) << 1) | u32::from(s2 << 4) | u32::from(s1)) as u8,
        scale_u16_bits(u32::from(clip_u16), 8),
    ]
}

/// Encodes Damper / Inertia conditional effect on slot 2 (`0x0C` command).
pub fn encode_damper_slot2(first: bool, k1_s16: i32, k2_s16: i32, clip_u16: u16) -> [u8; 7] {
    if clip_u16 == 0 {
        return stop_slot(2);
    }
    let op = if first { 0x01 } else { 0x0C };
    let s1 = u8::from(k1_s16 < 0);
    let s2 = u8::from(k2_s16 < 0);
    [
        0x40 | op,
        0x0C,
        scale_coeff_4(k1_s16),
        s1,
        scale_coeff_4(k2_s16),
        s2,
        scale_u16_bits(u32::from(clip_u16), 8),
    ]
}

/// Encodes Friction conditional effect on slot 3 (`0x0E` command).
pub fn encode_friction_slot3(first: bool, k1_s16: i32, k2_s16: i32, clip_u16: u16) -> [u8; 7] {
    if clip_u16 == 0 {
        return stop_slot(3);
    }
    let op = if first { 0x01 } else { 0x0C };
    let s1 = u8::from(k1_s16 < 0);
    let s2 = u8::from(k2_s16 < 0);
    [
        0x80 | op,
        0x0E,
        scale_coeff_8(k1_s16),
        scale_coeff_8(k2_s16),
        scale_u16_bits(u32::from(clip_u16), 8),
        (s2 << 4) | s1,
        0x00,
    ]
}

fn wrap_g29_report(cmd: [u8; 7]) -> [u8; G29_OUT_LEN] {
    let mut pkt = [0u8; G29_OUT_LEN];
    pkt[0] = 0x00;
    pkt[1..8].copy_from_slice(&cmd);
    pkt
}

struct WriteHid {
    handle: HANDLE,
}

unsafe impl Send for WriteHid {}

impl WriteHid {
    fn open_path_str(path: &str) -> Option<Self> {
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .ok()?;
        if handle.is_invalid() {
            return None;
        }
        Some(Self { handle })
    }

    fn write_cmd(&self, cmd: [u8; 7]) -> bool {
        let pkt = wrap_g29_report(cmd);
        let mut written: u32 = 0;
        if unsafe { WriteFile(self.handle, Some(&pkt), Some(&mut written), None) }.is_ok()
            && written as usize == pkt.len()
        {
            return true;
        }
        unsafe { HidD_SetOutputReport(self.handle, pkt.as_ptr().cast(), pkt.len() as u32) != 0 }
    }
}

impl Drop for WriteHid {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EffectKind {
    Constant,
    Ramp,
    Square,
    Sine,
    Triangle,
    SawtoothUp,
    SawtoothDown,
    Spring,
    Damper,
    Friction,
}

impl EffectKind {
    fn from_oem_id(dw_effect_id: u32) -> Self {
        match dw_effect_id & 0xFFFF {
            0x0000 => Self::Constant,
            0x0001 => Self::Ramp,
            0x0002 => Self::Square,
            0x0003 => Self::Sine,
            0x0004 => Self::Triangle,
            0x0005 => Self::SawtoothUp,
            0x0006 => Self::SawtoothDown,
            0x0007 => Self::Spring,
            0x0008 | 0x0009 => Self::Damper,
            0x000A => Self::Friction,
            _ => Self::Constant,
        }
    }
}

#[derive(Clone)]
struct StoredEnvelope {
    attack_level: u32,
    attack_time_us: u32,
    fade_level: u32,
    fade_time_us: u32,
}

#[derive(Clone)]
struct StoredCondition {
    offset: i32,
    pos_coeff: i32,
    neg_coeff: i32,
    pos_sat: u32,
    neg_sat: u32,
    dead_band: i32,
}

impl Default for StoredCondition {
    fn default() -> Self {
        Self {
            offset: 0,
            pos_coeff: 0,
            neg_coeff: 0,
            pos_sat: 10_000,
            neg_sat: 10_000,
            dead_band: 0,
        }
    }
}

#[derive(Clone)]
struct StoredEffect {
    kind: EffectKind,
    duration_us: u32,
    gain: u32,
    direction_sign: f64,
    envelope: Option<StoredEnvelope>,
    constant_mag: i32,
    ramp_start: i32,
    ramp_end: i32,
    periodic_mag: u32,
    periodic_offset: i32,
    periodic_phase: u32,
    periodic_period_us: u32,
    condition: StoredCondition,
    playing: bool,
    started_at: Option<Instant>,
}

impl StoredEffect {
    fn new(kind: EffectKind) -> Self {
        Self {
            kind,
            duration_us: INFINITE_DURATION,
            gain: 10_000,
            direction_sign: 1.0,
            envelope: None,
            constant_mag: 0,
            ramp_start: 0,
            ramp_end: 0,
            periodic_mag: 0,
            periodic_offset: 0,
            periodic_phase: 0,
            periodic_period_us: 100_000,
            condition: StoredCondition::default(),
            playing: false,
            started_at: None,
        }
    }

    fn envelope_scale(&self, elapsed_us: u64) -> f64 {
        let Some(ref env) = self.envelope else {
            return 1.0;
        };
        let sustain = 1.0_f64;
        if env.attack_time_us > 0 && elapsed_us < u64::from(env.attack_time_us) {
            let start = f64::from(env.attack_level.min(10_000)) / 10_000.0;
            let frac = (elapsed_us as f64) / f64::from(env.attack_time_us);
            return start + (sustain - start) * frac;
        }
        if self.duration_us != INFINITE_DURATION && env.fade_time_us > 0 {
            let dur = u64::from(self.duration_us);
            let fade = u64::from(env.fade_time_us).min(dur);
            let fade_start = dur.saturating_sub(fade);
            if elapsed_us >= fade_start && fade > 0 {
                let end = f64::from(env.fade_level.min(10_000)) / 10_000.0;
                let frac = ((elapsed_us - fade_start) as f64) / (fade as f64);
                return sustain + (end - sustain) * frac.clamp(0.0, 1.0);
            }
        }
        sustain
    }

    fn sample_constant_contribution(&self, elapsed_us: u64) -> f64 {
        let gain_norm = f64::from(self.gain.min(10_000)) / 10_000.0;
        let env_norm = self.envelope_scale(elapsed_us);
        let raw = match self.kind {
            EffectKind::Constant => f64::from(self.constant_mag.clamp(-10_000, 10_000)),
            EffectKind::Ramp => {
                let dur = if self.duration_us == 0 || self.duration_us == INFINITE_DURATION {
                    1_000_000.0
                } else {
                    f64::from(self.duration_us)
                };
                let t = ((elapsed_us as f64) / dur).clamp(0.0, 1.0);
                f64::from(self.ramp_start) + (f64::from(self.ramp_end - self.ramp_start)) * t
            }
            EffectKind::Square
            | EffectKind::Sine
            | EffectKind::Triangle
            | EffectKind::SawtoothUp
            | EffectKind::SawtoothDown => {
                let period = u64::from(self.periodic_period_us.max(1000));
                let phase0 = (f64::from(self.periodic_phase % 36_000)) / 36_000.0;
                let t = (((elapsed_us % period) as f64) / (period as f64) + phase0).fract();
                let wave = match self.kind {
                    EffectKind::Square => {
                        if t < 0.5 {
                            1.0
                        } else {
                            -1.0
                        }
                    }
                    EffectKind::Sine => (2.0 * PI * t).sin(),
                    EffectKind::Triangle => {
                        if t < 0.25 {
                            t * 4.0
                        } else if t < 0.75 {
                            2.0 - t * 4.0
                        } else {
                            t * 4.0 - 4.0
                        }
                    }
                    EffectKind::SawtoothUp => 2.0 * t - 1.0,
                    EffectKind::SawtoothDown => 1.0 - 2.0 * t,
                    _ => 0.0,
                };
                f64::from(self.periodic_offset)
                    + f64::from(self.periodic_mag.min(10_000)) * wave
            }
            _ => return 0.0,
        };
        raw * self.direction_sign * gain_norm * env_norm
    }
}

struct EngineState {
    hint_path: Option<String>,
    cached_hid_path: Option<String>,
    dev_gain: u32,
    actuators_on: bool,
    paused: bool,
    next_effect_handle: u32,
    effects: HashMap<u32, StoredEffect>,
    slot_started: [bool; 4],
    last_slot_cmds: [Option<[u8; 7]>; 4],
    pending_one_shot: Vec<[u8; 7]>,
    shutdown: bool,
}

impl Default for EngineState {
    fn default() -> Self {
        Self {
            hint_path: None,
            cached_hid_path: None,
            dev_gain: 10_000,
            actuators_on: true,
            paused: false,
            next_effect_handle: 1,
            effects: HashMap::new(),
            slot_started: [false; 4],
            last_slot_cmds: [None; 4],
            pending_one_shot: Vec::new(),
            shutdown: false,
        }
    }
}

struct FfbEngine {
    inner: Arc<(Mutex<EngineState>, Condvar)>,
    _worker: Option<JoinHandle<()>>,
}

impl FfbEngine {
    fn spawn() -> Self {
        let inner = Arc::new((Mutex::new(EngineState::default()), Condvar::new()));
        let bg = Arc::clone(&inner);
        let worker = thread::Builder::new()
            .name("oaio-g29-ffb-loop".to_owned())
            .spawn(move || run_ffb_worker(bg))
            .ok();
        Self {
            inner,
            _worker: worker,
        }
    }

    fn wake(&self) {
        self.inner.1.notify_all();
    }
}

static GLOBAL_ENGINE: OnceLock<FfbEngine> = OnceLock::new();

fn global_engine() -> &'static FfbEngine {
    GLOBAL_ENGINE.get_or_init(FfbEngine::spawn)
}

#[derive(Debug, Clone, Copy)]
pub struct FfbUserTuning {
    pub overall_gain_pct: u32,
    pub min_force_pct: u32,
    pub spring_scale_pct: u32,
    pub damper_scale_pct: u32,
    pub invert: bool,
}

impl Default for FfbUserTuning {
    fn default() -> Self {
        Self {
            overall_gain_pct: 100,
            min_force_pct: 0,
            spring_scale_pct: 100,
            damper_scale_pct: 100,
            invert: false,
        }
    }
}

/// Reads user DirectInput FFB tuning written by OpenAIO under `HKCU`.
pub fn load_ffb_user_tuning() -> FfbUserTuning {
    let mut cfg = FfbUserTuning::default();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let sub = r"System\CurrentControlSet\Control\MediaProperties\PrivateProperties\Joystick\OEM\VID_046D&PID_C24F\OEMForceFeedback";
    let Ok(key) = hkcu.open_subkey_with_flags(sub, KEY_READ) else {
        return cfg;
    };
    if let Ok(v) = key.get_value::<u32, _>("OverallGainPct") {
        cfg.overall_gain_pct = v.clamp(10, 150);
    }
    if let Ok(v) = key.get_value::<u32, _>("MinForcePct") {
        cfg.min_force_pct = v.min(25);
    }
    if let Ok(v) = key.get_value::<u32, _>("SpringScalePct") {
        cfg.spring_scale_pct = v.min(150);
    }
    if let Ok(v) = key.get_value::<u32, _>("DamperScalePct") {
        cfg.damper_scale_pct = v.min(150);
    }
    if let Ok(v) = key.get_value::<u32, _>("InvertForces") {
        cfg.invert = v != 0;
    }
    cfg
}

/// Applies overall gain, polarity inversion, and low-torque deadzone compensation (`Min Force`)
/// to a normalized `[-1.0, 1.0]` DirectInput force value.
pub fn apply_ffb_user_tuning(
    norm_force: f64,
    overall_gain_pct: u32,
    min_force_pct: u32,
    invert: bool,
) -> f64 {
    let gain = f64::from(overall_gain_pct.clamp(10, 150)) / 100.0;
    let mut val = (norm_force * gain).clamp(-1.0, 1.0);
    if invert {
        val = -val;
    }
    let mag = val.abs();
    if min_force_pct > 0 && mag > 0.002 {
        let min_f = f64::from(min_force_pct.min(25)) / 100.0;
        let boosted = min_f + mag * (1.0 - min_f);
        val = val.signum() * boosted.clamp(0.0, 1.0);
    }
    val.clamp(-1.0, 1.0)
}

fn find_native_c24f_path(hint: Option<&str>) -> Option<String> {
    if let Some(h) = hint {
        let lower = h.to_ascii_lowercase();
        if lower.contains("vid_046d")
            && lower.contains("pid_c24f")
            && lower.contains("mi_00")
            && WriteHid::open_path_str(h).is_some()
        {
            return Some(h.to_owned());
        }
    }
    let api = hidapi::HidApi::new().ok()?;
    let candidate = api
        .device_list()
        .find(|d| {
            d.vendor_id() == LOGITECH_VID
                && d.product_id() == G29_NATIVE_PID
                && d.usage_page() == 0x0001
                && d.usage() == 0x0004
        })
        .or_else(|| {
            api.device_list().find(|d| {
                d.vendor_id() == LOGITECH_VID
                    && d.product_id() == G29_NATIVE_PID
                    && d.interface_number() == 0
                    && d.usage_page() != 0xFF00
            })
        })?;
    let cstr: &CString = &candidate.path().to_owned();
    Some(cstr.to_string_lossy().into_owned())
}

fn run_ffb_worker(shared: Arc<(Mutex<EngineState>, Condvar)>) {
    let mut hid: Option<WriteHid> = None;
    let tick = Duration::from_millis(2);
    let mut user_tuning = load_ffb_user_tuning();
    let mut last_tuning_reload = Instant::now();

    loop {
        let mut cmds_to_send: Vec<[u8; 7]> = Vec::new();
        let mut hint_copy: Option<String> = None;
        let mut cached_path_copy: Option<String> = None;
        let active_playing;

        if last_tuning_reload.elapsed() >= Duration::from_millis(500) {
            user_tuning = load_ffb_user_tuning();
            last_tuning_reload = Instant::now();
        }

        {
            let mut st = shared.0.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if st.shutdown {
                    return;
                }
                let has_work = !st.pending_one_shot.is_empty()
                    || (!st.paused
                        && st.actuators_on
                        && st.effects.values().any(|e| e.playing));
                if has_work || st.last_slot_cmds.iter().any(Option::is_some) {
                    break;
                }
                st = shared.1.wait(st).unwrap_or_else(|p| p.into_inner());
            }

            cmds_to_send.append(&mut st.pending_one_shot);

            let now = Instant::now();
            let master_gain = f64::from(st.dev_gain.min(10_000)) / 10_000.0;
            let is_paused = st.paused;
            let actuators_on = st.actuators_on;

            let mut const_sum = 0.0_f64;
            let mut const_active = false;
            let mut spring_acc: Option<StoredCondition> = None;
            let mut spring_gain = 1.0_f64;
            let mut damper_acc: Option<StoredCondition> = None;
            let mut damper_gain = 1.0_f64;
            let mut friction_acc: Option<StoredCondition> = None;
            let mut friction_gain = 1.0_f64;
            let mut any_playing = false;

            for eff in st.effects.values_mut() {
                if !eff.playing {
                    continue;
                }
                let elapsed_us = eff
                    .started_at
                    .map(|t| now.saturating_duration_since(t).as_micros() as u64)
                    .unwrap_or(0);
                if eff.duration_us != INFINITE_DURATION && elapsed_us >= u64::from(eff.duration_us)
                {
                    eff.playing = false;
                    eff.started_at = None;
                    continue;
                }
                any_playing = true;
                if is_paused || !actuators_on {
                    continue;
                }

                let eff_gain = (f64::from(eff.gain.min(10_000)) / 10_000.0) * master_gain;
                match eff.kind {
                    EffectKind::Spring => {
                        let s = spring_acc.get_or_insert(StoredCondition {
                            offset: 0,
                            pos_coeff: 0,
                            neg_coeff: 0,
                            pos_sat: 0,
                            neg_sat: 0,
                            dead_band: 0,
                        });
                        s.offset += eff.condition.offset;
                        s.pos_coeff += eff.condition.pos_coeff;
                        s.neg_coeff += eff.condition.neg_coeff;
                        s.pos_sat = s.pos_sat.max(eff.condition.pos_sat);
                        s.neg_sat = s.neg_sat.max(eff.condition.neg_sat);
                        s.dead_band = s.dead_band.max(eff.condition.dead_band);
                        spring_gain = eff_gain;
                    }
                    EffectKind::Damper => {
                        let d = damper_acc.get_or_insert(StoredCondition {
                            offset: 0,
                            pos_coeff: 0,
                            neg_coeff: 0,
                            pos_sat: 0,
                            neg_sat: 0,
                            dead_band: 0,
                        });
                        d.pos_coeff += eff.condition.pos_coeff;
                        d.neg_coeff += eff.condition.neg_coeff;
                        d.pos_sat = d.pos_sat.max(eff.condition.pos_sat);
                        d.neg_sat = d.neg_sat.max(eff.condition.neg_sat);
                        damper_gain = eff_gain;
                    }
                    EffectKind::Friction => {
                        let f = friction_acc.get_or_insert(StoredCondition {
                            offset: 0,
                            pos_coeff: 0,
                            neg_coeff: 0,
                            pos_sat: 0,
                            neg_sat: 0,
                            dead_band: 0,
                        });
                        f.pos_coeff += eff.condition.pos_coeff;
                        f.neg_coeff += eff.condition.neg_coeff;
                        f.pos_sat = f.pos_sat.max(eff.condition.pos_sat);
                        f.neg_sat = f.neg_sat.max(eff.condition.neg_sat);
                        friction_gain = eff_gain;
                    }
                    _ => {
                        const_active = true;
                        const_sum += eff.sample_constant_contribution(elapsed_us) * master_gain;
                    }
                }
            }
            active_playing = any_playing && !st.paused && st.actuators_on;

            // Slot 0: Constant force
            let slot0_cmd = if const_active && active_playing {
                let norm = (const_sum / 10_000.0).clamp(-1.0, 1.0);
                let tuned = apply_ffb_user_tuning(
                    norm,
                    user_tuning.overall_gain_pct,
                    user_tuning.min_force_pct,
                    user_tuning.invert,
                );
                let scaled = (tuned * 32767.0).round() as i32;
                let cmd = encode_constant_slot0(!st.slot_started[0], scaled);
                st.slot_started[0] = true;
                Some(cmd)
            } else if st.last_slot_cmds[0].is_some() {
                st.slot_started[0] = false;
                None
            } else {
                None
            };
            if let Some(c) = slot0_cmd {
                if st.last_slot_cmds[0] != Some(c) {
                    st.last_slot_cmds[0] = Some(c);
                    cmds_to_send.push(c);
                }
            } else if st.last_slot_cmds[0].take().is_some() {
                cmds_to_send.push(stop_slot(0));
            }

            // Slot 1: Spring
            let spring_scale = f64::from(user_tuning.spring_scale_pct.min(150)) / 100.0;
            let slot1_cmd = if let Some(s) = spring_acc.filter(|_| active_playing && spring_scale > 0.0)
            {
                let eff_spring_gain = spring_gain * spring_scale;
                let d1 = ((s.offset - s.dead_band).clamp(-10_000, 10_000) * 32767) / 10_000;
                let d2 = ((s.offset + s.dead_band).clamp(-10_000, 10_000) * 32767) / 10_000;
                let k1 = (f64::from(s.neg_coeff.clamp(-10_000, 10_000)) * 32767.0 / 10_000.0
                    * eff_spring_gain)
                    .clamp(-32768.0, 32767.0)
                    .round() as i32;
                let k2 = (f64::from(s.pos_coeff.clamp(-10_000, 10_000)) * 32767.0 / 10_000.0
                    * eff_spring_gain)
                    .clamp(-32768.0, 32767.0)
                    .round() as i32;
                let sat = s.pos_sat.max(s.neg_sat).min(10_000);
                let clip = (f64::from(sat) * 65535.0 / 10_000.0 * eff_spring_gain)
                    .clamp(0.0, 65535.0)
                    .round() as u16;
                let cmd = encode_spring_slot1(!st.slot_started[1], d1, d2, k1, k2, clip);
                st.slot_started[1] = clip > 0;
                Some(cmd)
            } else {
                st.slot_started[1] = false;
                None
            };
            if let Some(c) = slot1_cmd {
                if st.last_slot_cmds[1] != Some(c) {
                    st.last_slot_cmds[1] = Some(c);
                    cmds_to_send.push(c);
                }
            } else if st.last_slot_cmds[1].take().is_some() {
                cmds_to_send.push(stop_slot(1));
            }

            // Slot 2: Damper / Inertia
            let damper_scale = f64::from(user_tuning.damper_scale_pct.min(150)) / 100.0;
            let slot2_cmd = if let Some(d) = damper_acc.filter(|_| active_playing && damper_scale > 0.0)
            {
                let eff_damper_gain = damper_gain * damper_scale;
                let k1 = (f64::from(d.neg_coeff.clamp(-10_000, 10_000)) * 32767.0 / 10_000.0
                    * eff_damper_gain)
                    .clamp(-32768.0, 32767.0)
                    .round() as i32;
                let k2 = (f64::from(d.pos_coeff.clamp(-10_000, 10_000)) * 32767.0 / 10_000.0
                    * eff_damper_gain)
                    .clamp(-32768.0, 32767.0)
                    .round() as i32;
                let sat = d.pos_sat.max(d.neg_sat).min(10_000);
                let clip = (f64::from(sat) * 65535.0 / 10_000.0 * eff_damper_gain)
                    .clamp(0.0, 65535.0)
                    .round() as u16;
                let cmd = encode_damper_slot2(!st.slot_started[2], k1, k2, clip);
                st.slot_started[2] = clip > 0;
                Some(cmd)
            } else {
                st.slot_started[2] = false;
                None
            };
            if let Some(c) = slot2_cmd {
                if st.last_slot_cmds[2] != Some(c) {
                    st.last_slot_cmds[2] = Some(c);
                    cmds_to_send.push(c);
                }
            } else if st.last_slot_cmds[2].take().is_some() {
                cmds_to_send.push(stop_slot(2));
            }

            // Slot 3: Friction
            let slot3_cmd = if let Some(f) = friction_acc.filter(|_| active_playing && damper_scale > 0.0)
            {
                let eff_friction_gain = friction_gain * damper_scale;
                let k1 = (f64::from(f.neg_coeff.clamp(-10_000, 10_000)) * 32767.0 / 10_000.0
                    * eff_friction_gain)
                    .clamp(-32768.0, 32767.0)
                    .round() as i32;
                let k2 = (f64::from(f.pos_coeff.clamp(-10_000, 10_000)) * 32767.0 / 10_000.0
                    * eff_friction_gain)
                    .clamp(-32768.0, 32767.0)
                    .round() as i32;
                let sat = f.pos_sat.max(f.neg_sat).min(10_000);
                let clip = (f64::from(sat) * 65535.0 / 10_000.0 * eff_friction_gain)
                    .clamp(0.0, 65535.0)
                    .round() as u16;
                let cmd = encode_friction_slot3(!st.slot_started[3], k1, k2, clip);
                st.slot_started[3] = clip > 0;
                Some(cmd)
            } else {
                st.slot_started[3] = false;
                None
            };
            if let Some(c) = slot3_cmd {
                if st.last_slot_cmds[3] != Some(c) {
                    st.last_slot_cmds[3] = Some(c);
                    cmds_to_send.push(c);
                }
            } else if st.last_slot_cmds[3].take().is_some() {
                cmds_to_send.push(stop_slot(3));
            }

            if !cmds_to_send.is_empty() {
                hint_copy = st.hint_path.clone();
                cached_path_copy = st.cached_hid_path.clone();
            }
        }

        if !cmds_to_send.is_empty() {
            if hid.is_none() {
                let path_opt = cached_path_copy
                    .filter(|p| WriteHid::open_path_str(p).is_some())
                    .or_else(|| find_native_c24f_path(hint_copy.as_deref()));
                if let Some(p) = path_opt {
                    hid = WriteHid::open_path_str(&p);
                    if hid.is_some() {
                        let mut st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                        st.cached_hid_path = Some(p);
                    }
                }
            }

            for cmd in cmds_to_send {
                let mut ok = false;
                if let Some(ref dev) = hid {
                    ok = dev.write_cmd(cmd);
                }
                if !ok {
                    hid = None;
                    if let Some(p) = find_native_c24f_path(hint_copy.as_deref()) {
                        hid = WriteHid::open_path_str(&p);
                        if let Some(ref dev) = hid {
                            let _ = dev.write_cmd(cmd);
                        }
                    }
                }
            }
        }

        if active_playing {
            thread::sleep(tick);
        }
    }
}

fn read_utf16_ptr(ptr: *const u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < 1024 {
        // Safety: NUL-terminated UTF-16 interface path supplied by DirectInput.
        let ch = unsafe { *ptr.add(len) };
        if ch == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 {
        None
    } else {
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        String::from_utf16(slice).ok()
    }
}

unsafe fn parse_direction_sign(eff: &DiEffect) -> f64 {
    if eff.c_axes == 0 || eff.rgl_direction.is_null() {
        return 1.0;
    }
    let dirs = unsafe { std::slice::from_raw_parts(eff.rgl_direction, eff.c_axes as usize) };
    if (eff.dw_flags & DIEFF_CARTESIAN) != 0 {
        if dirs[0] < 0 { -1.0 } else { 1.0 }
    } else if (eff.dw_flags & (DIEFF_POLAR | DIEFF_SPHERICAL)) != 0 {
        let deg = f64::from(dirs[0]) / 100.0;
        let rad = deg * PI / 180.0;
        let s = rad.sin();
        if s.abs() < 1e-6 {
            if eff.c_axes == 1 {
                1.0
            } else {
                0.0
            }
        } else {
            s
        }
    } else if dirs[0] < 0 {
        -1.0
    } else {
        1.0
    }
}

// ---------- COM Objects (`IClassFactory` & `IDirectInputEffectDriver`) ----------

#[repr(C)]
struct EffectDriverVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    device_id:
        unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, *const c_void) -> i32,
    get_versions: unsafe extern "system" fn(*mut c_void, *mut DiDriverVersions) -> i32,
    escape: unsafe extern "system" fn(*mut c_void, u32, u32, *mut c_void) -> i32,
    set_gain: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
    send_ff_command: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
    get_ff_state: unsafe extern "system" fn(*mut c_void, u32, *mut DiDeviceState) -> i32,
    download_effect: unsafe extern "system" fn(
        *mut c_void,
        u32,
        u32,
        *mut u32,
        *const DiEffect,
        u32,
    ) -> i32,
    destroy_effect: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
    start_effect: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32) -> i32,
    stop_effect: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
    get_effect_status: unsafe extern "system" fn(*mut c_void, u32, u32, *mut u32) -> i32,
}

#[repr(C)]
struct EffectDriverObj {
    vtbl: *const EffectDriverVtbl,
    refs: AtomicU32,
}

static EFFECT_DRIVER_VTBL: EffectDriverVtbl = EffectDriverVtbl {
    query_interface: ed_query_interface,
    add_ref: ed_add_ref,
    release: ed_release,
    device_id: ed_device_id,
    get_versions: ed_get_versions,
    escape: ed_escape,
    set_gain: ed_set_gain,
    send_ff_command: ed_send_ff_command,
    get_ff_state: ed_get_ff_state,
    download_effect: ed_download_effect,
    destroy_effect: ed_destroy_effect,
    start_effect: ed_start_effect,
    stop_effect: ed_stop_effect,
    get_effect_status: ed_get_effect_status,
};

unsafe extern "system" fn ed_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    if this.is_null() || riid.is_null() {
        return E_INVALIDARG;
    }
    let iid = unsafe { *riid };
    if iid == IID_IUNKNOWN || iid == IID_IDIRECTINPUT_EFFECT_DRIVER {
        unsafe { *ppv = this };
        unsafe { ed_add_ref(this) };
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn ed_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = unsafe { &*(this as *const EffectDriverObj) };
    obj.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn ed_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let prev = unsafe { &*(this as *const EffectDriverObj) }
        .refs
        .fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        let _ = unsafe { Box::from_raw(this as *mut EffectDriverObj) };
        GLOBAL_DLL_REFS.fetch_sub(1, Ordering::AcqRel);
        0
    } else {
        prev.saturating_sub(1)
    }
}

unsafe extern "system" fn ed_device_id(
    _this: *mut c_void,
    _di_ver: u32,
    _ext_id: u32,
    _begin: u32,
    _internal_id: u32,
    lp_reserved: *const c_void,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let eng = global_engine();
        if !lp_reserved.is_null() {
            let init = unsafe { &*(lp_reserved as *const DiHidFfInitInfo) };
            if init.dw_size >= std::mem::size_of::<DiHidFfInitInfo>() as u32
                && let Some(path) = read_utf16_ptr(init.pwsz_device_interface)
            {
                let mut st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
                st.hint_path = Some(path);
            }
        }
        // Release standalone centering spring when DirectInput acquires FFB control.
        {
            let mut st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
            st.pending_one_shot.push([0xF5, 0, 0, 0, 0, 0, 0]);
        }
        eng.wake();
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

unsafe extern "system" fn ed_get_versions(
    _this: *mut c_void,
    lp_versions: *mut DiDriverVersions,
) -> i32 {
    if lp_versions.is_null() {
        return E_POINTER;
    }
    let v = unsafe { &mut *lp_versions };
    if v.dw_size < std::mem::size_of::<DiDriverVersions>() as u32 {
        return E_INVALIDARG;
    }
    v.dw_firmware_revision = 0x8900;
    v.dw_hardware_revision = 0x046D;
    v.dw_ff_driver_version = 0x0100;
    S_OK
}

unsafe extern "system" fn ed_escape(
    _this: *mut c_void,
    _dev_id: u32,
    _eff_id: u32,
    _escape: *mut c_void,
) -> i32 {
    S_OK
}

unsafe extern "system" fn ed_set_gain(_this: *mut c_void, _dev_id: u32, dw_gain: u32) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let eng = global_engine();
        {
            let mut st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
            st.dev_gain = dw_gain.min(10_000);
        }
        eng.wake();
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

unsafe extern "system" fn ed_send_ff_command(
    _this: *mut c_void,
    _dev_id: u32,
    dw_state: u32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let eng = global_engine();
        {
            let mut st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
            match dw_state {
                DISFFC_RESET => {
                    st.effects.clear();
                    st.paused = false;
                    st.slot_started = [false; 4];
                    st.last_slot_cmds = [None; 4];
                    st.pending_one_shot.push([0xF3, 0, 0, 0, 0, 0, 0]);
                    st.pending_one_shot.push([0xF5, 0, 0, 0, 0, 0, 0]);
                }
                DISFFC_STOPALL => {
                    for eff in st.effects.values_mut() {
                        eff.playing = false;
                        eff.started_at = None;
                    }
                    st.slot_started = [false; 4];
                    st.last_slot_cmds = [None; 4];
                    st.pending_one_shot.push([0xF3, 0, 0, 0, 0, 0, 0]);
                }
                DISFFC_PAUSE => {
                    st.paused = true;
                    st.slot_started = [false; 4];
                    st.last_slot_cmds = [None; 4];
                    st.pending_one_shot.push([0xF3, 0, 0, 0, 0, 0, 0]);
                }
                DISFFC_CONTINUE => {
                    st.paused = false;
                }
                DISFFC_SETACTUATORSON => {
                    st.actuators_on = true;
                    st.pending_one_shot.push([0xF5, 0, 0, 0, 0, 0, 0]);
                }
                DISFFC_SETACTUATORSOFF => {
                    st.actuators_on = false;
                    st.slot_started = [false; 4];
                    st.last_slot_cmds = [None; 4];
                    st.pending_one_shot.push([0xF3, 0, 0, 0, 0, 0, 0]);
                }
                _ => return E_INVALIDARG,
            }
        }
        eng.wake();
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

unsafe extern "system" fn ed_get_ff_state(
    _this: *mut c_void,
    _dev_id: u32,
    lp_state: *mut DiDeviceState,
) -> i32 {
    if lp_state.is_null() {
        return E_POINTER;
    }
    let out = unsafe { &mut *lp_state };
    if out.dw_size < std::mem::size_of::<DiDeviceState>() as u32 {
        return E_INVALIDARG;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let eng = global_engine();
        let st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut flags = DIGFFS_POWERON | DIGFFS_SAFETYSWITCHON | DIGFFS_USERFFSWITCHON;
        if st.actuators_on {
            flags |= DIGFFS_ACTUATORSON;
        } else {
            flags |= DIGFFS_ACTUATORSOFF;
        }
        if st.effects.is_empty() {
            flags |= DIGFFS_EMPTY | DIGFFS_STOPPED;
        } else if !st.effects.values().any(|e| e.playing) {
            flags |= DIGFFS_STOPPED;
        }
        if st.paused {
            flags |= DIGFFS_PAUSED;
        }
        out.dw_state = flags;
        out.dw_load = 0;
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

unsafe extern "system" fn ed_download_effect(
    _this: *mut c_void,
    _dev_id: u32,
    dw_effect_id: u32,
    lpdw_effect: *mut u32,
    lp_effect: *const DiEffect,
    dw_flags: u32,
) -> i32 {
    if lpdw_effect.is_null() || lp_effect.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let eff_in = unsafe { &*lp_effect };
        if eff_in.dw_size < 48 {
            return E_INVALIDARG;
        }
        let eng = global_engine();
        {
            let mut st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
            let mut handle = unsafe { *lpdw_effect };
            let kind = EffectKind::from_oem_id(dw_effect_id);
            if handle == 0 {
                handle = st.next_effect_handle;
                st.next_effect_handle = st.next_effect_handle.wrapping_add(1).max(1);
                unsafe { *lpdw_effect = handle };
                st.effects.insert(handle, StoredEffect::new(kind));
            } else {
                st.effects
                    .entry(handle)
                    .or_insert_with(|| StoredEffect::new(kind));
            }

            let entry = st.effects.get_mut(&handle).expect("effect inserted");
            entry.kind = kind;

            if (dw_flags & DIEP_DURATION) != 0 {
                entry.duration_us = eff_in.dw_duration;
            }
            if (dw_flags & DIEP_GAIN) != 0 {
                entry.gain = eff_in.dw_gain;
            }
            if (dw_flags & (DIEP_AXES | DIEP_DIRECTION)) != 0 {
                entry.direction_sign = unsafe { parse_direction_sign(eff_in) };
            }
            if (dw_flags & DIEP_ENVELOPE) != 0 {
                if eff_in.lp_envelope.is_null() {
                    entry.envelope = None;
                } else {
                    let env = unsafe { &*eff_in.lp_envelope };
                    entry.envelope = Some(StoredEnvelope {
                        attack_level: env.dw_attack_level,
                        attack_time_us: env.dw_attack_time,
                        fade_level: env.dw_fade_level,
                        fade_time_us: env.dw_fade_time,
                    });
                }
            }
            if (dw_flags & DIEP_TYPESPECIFICPARAMS) != 0 && !eff_in.lpv_type_specific_params.is_null()
            {
                let cb = eff_in.cb_type_specific_params as usize;
                match kind {
                    EffectKind::Constant if cb >= std::mem::size_of::<DiConstantForce>() => {
                        let cf = unsafe {
                            &*(eff_in.lpv_type_specific_params as *const DiConstantForce)
                        };
                        entry.constant_mag = cf.l_magnitude;
                    }
                    EffectKind::Ramp if cb >= std::mem::size_of::<DiRampForce>() => {
                        let rf =
                            unsafe { &*(eff_in.lpv_type_specific_params as *const DiRampForce) };
                        entry.ramp_start = rf.l_start;
                        entry.ramp_end = rf.l_end;
                    }
                    EffectKind::Square
                    | EffectKind::Sine
                    | EffectKind::Triangle
                    | EffectKind::SawtoothUp
                    | EffectKind::SawtoothDown
                        if cb >= std::mem::size_of::<DiPeriodic>() =>
                    {
                        let pf =
                            unsafe { &*(eff_in.lpv_type_specific_params as *const DiPeriodic) };
                        entry.periodic_mag = pf.dw_magnitude;
                        entry.periodic_offset = pf.l_offset;
                        entry.periodic_phase = pf.dw_phase;
                        entry.periodic_period_us = pf.dw_period.max(1000);
                    }
                    EffectKind::Spring | EffectKind::Damper | EffectKind::Friction
                        if cb >= std::mem::size_of::<DiCondition>() =>
                    {
                        let cond =
                            unsafe { &*(eff_in.lpv_type_specific_params as *const DiCondition) };
                        let (ps, ns) =
                            if cond.dw_positive_saturation == 0 && cond.dw_negative_saturation == 0
                            {
                                (10_000, 10_000)
                            } else {
                                (cond.dw_positive_saturation, cond.dw_negative_saturation)
                            };
                        entry.condition = StoredCondition {
                            offset: cond.l_offset,
                            pos_coeff: cond.l_positive_coefficient,
                            neg_coeff: cond.l_negative_coefficient,
                            pos_sat: ps,
                            neg_sat: ns,
                            dead_band: cond.l_dead_band.abs(),
                        };
                    }
                    _ => {}
                }
            }

            if (dw_flags & DIEP_START) != 0 && (dw_flags & DIEP_NODOWNLOAD) == 0 {
                entry.playing = true;
                entry.started_at = Some(Instant::now());
            }
        }
        eng.wake();
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

unsafe extern "system" fn ed_destroy_effect(
    _this: *mut c_void,
    _dev_id: u32,
    dw_effect_id: u32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let eng = global_engine();
        {
            let mut st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
            st.effects.remove(&dw_effect_id);
        }
        eng.wake();
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

unsafe extern "system" fn ed_start_effect(
    _this: *mut c_void,
    _dev_id: u32,
    dw_effect_id: u32,
    dw_mode: u32,
    _dw_count: u32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let eng = global_engine();
        {
            let mut st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
            if (dw_mode & DIES_SOLO) != 0 {
                for (id, eff) in st.effects.iter_mut() {
                    if *id != dw_effect_id {
                        eff.playing = false;
                        eff.started_at = None;
                    }
                }
            }
            if let Some(eff) = st.effects.get_mut(&dw_effect_id) {
                eff.playing = true;
                eff.started_at = Some(Instant::now());
            } else {
                return E_INVALIDARG;
            }
        }
        eng.wake();
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

unsafe extern "system" fn ed_stop_effect(
    _this: *mut c_void,
    _dev_id: u32,
    dw_effect_id: u32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let eng = global_engine();
        {
            let mut st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(eff) = st.effects.get_mut(&dw_effect_id) {
                eff.playing = false;
                eff.started_at = None;
            }
        }
        eng.wake();
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

unsafe extern "system" fn ed_get_effect_status(
    _this: *mut c_void,
    _dev_id: u32,
    dw_effect_id: u32,
    lpdw_status: *mut u32,
) -> i32 {
    if lpdw_status.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let eng = global_engine();
        let st = eng.inner.0.lock().unwrap_or_else(|p| p.into_inner());
        let playing = st
            .effects
            .get(&dw_effect_id)
            .is_some_and(|e| e.playing && !st.paused);
        unsafe { *lpdw_status = if playing { DIEGES_PLAYING } else { 0 } };
        S_OK
    }))
    .unwrap_or(E_FAIL)
}

#[repr(C)]
struct ClassFactoryVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    create_instance:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> i32,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> i32,
}

#[repr(C)]
struct ClassFactoryObj {
    vtbl: *const ClassFactoryVtbl,
}

unsafe impl Sync for ClassFactoryObj {}

static CLASS_FACTORY_VTBL: ClassFactoryVtbl = ClassFactoryVtbl {
    query_interface: cf_query_interface,
    add_ref: cf_add_ref,
    release: cf_release,
    create_instance: cf_create_instance,
    lock_server: cf_lock_server,
};

static CLASS_FACTORY_SINGLETON: ClassFactoryObj = ClassFactoryObj {
    vtbl: &CLASS_FACTORY_VTBL,
};

unsafe extern "system" fn cf_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    if riid.is_null() {
        return E_INVALIDARG;
    }
    let iid = unsafe { *riid };
    if iid == IID_IUNKNOWN || iid == IID_ICLASS_FACTORY {
        unsafe { *ppv = this };
        GLOBAL_DLL_REFS.fetch_add(1, Ordering::Relaxed);
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn cf_add_ref(_this: *mut c_void) -> u32 {
    GLOBAL_DLL_REFS.fetch_add(1, Ordering::Relaxed);
    2
}

unsafe extern "system" fn cf_release(_this: *mut c_void) -> u32 {
    GLOBAL_DLL_REFS.fetch_sub(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn cf_create_instance(
    _this: *mut c_void,
    punk_outer: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    if !punk_outer.is_null() {
        return 0x8004_0110_u32 as i32; // CLASS_E_NOAGGREGATION
    }
    if riid.is_null() {
        return E_INVALIDARG;
    }
    let raw = Box::into_raw(Box::new(EffectDriverObj {
        vtbl: &EFFECT_DRIVER_VTBL,
        refs: AtomicU32::new(1),
    })) as *mut c_void;
    GLOBAL_DLL_REFS.fetch_add(1, Ordering::Relaxed);

    let hr = unsafe { ed_query_interface(raw, riid, ppv) };
    unsafe { ed_release(raw) };
    hr
}

unsafe extern "system" fn cf_lock_server(_this: *mut c_void, flock: i32) -> i32 {
    if flock != 0 {
        GLOBAL_DLL_REFS.fetch_add(1, Ordering::Relaxed);
    } else {
        GLOBAL_DLL_REFS.fetch_sub(1, Ordering::AcqRel);
    }
    S_OK
}

/// Standard COM DLL entry point invoked by DirectInput (`DINPUT8.dll` / `CoCreateInstance`).
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const Guid,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    if rclsid.is_null() || riid.is_null() {
        return E_INVALIDARG;
    }
    if unsafe { *rclsid } != CLSID_G29_DI_FFB {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let ptr = (&raw const CLASS_FACTORY_SINGLETON) as *mut c_void;
    unsafe { cf_query_interface(ptr, riid, ppv) }
}

/// Standard COM unload query.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> i32 {
    if GLOBAL_DLL_REFS.load(Ordering::Acquire) <= 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_lg4ff_7byte_effect_encoders_match_kernel_driver() {
        assert_eq!(stop_slot(0), [0x13, 0, 0, 0, 0, 0, 0]);
        assert_eq!(stop_slot(1), [0x23, 0, 0, 0, 0, 0, 0]);
        assert_eq!(stop_slot(2), [0x43, 0, 0, 0, 0, 0, 0]);
        assert_eq!(stop_slot(3), [0x83, 0, 0, 0, 0, 0, 0]);

        assert_eq!(encode_constant_slot0(true, 0), [0x11, 0x00, 0x80, 0, 0, 0, 0]);
        assert_eq!(
            encode_constant_slot0(false, 32767),
            [0x1C, 0x00, 0xFF, 0, 0, 0, 0]
        );
        assert_eq!(
            encode_constant_slot0(false, -32768),
            [0x1C, 0x00, 0x00, 0, 0, 0, 0]
        );

        let sp = encode_spring_slot1(true, -1000, 1000, 16384, 16384, 0xFFFF);
        assert_eq!(sp[0], 0x21);
        assert_eq!(sp[1], 0x0B);
        assert_eq!(sp[6], 0xFF);
        assert_eq!(encode_spring_slot1(false, 0, 0, 0, 0, 0), stop_slot(1));

        let dm = encode_damper_slot2(true, 16384, 16384, 0xFFFF);
        assert_eq!(dm[0..2], [0x41, 0x0C]);
        assert_eq!(dm[6], 0xFF);

        let fr = encode_friction_slot3(true, 16384, -16384, 0xFFFF);
        assert_eq!(fr[0..2], [0x81, 0x0E]);
        assert_eq!(fr[4], 0xFF);
        assert_eq!(fr[5], 0x10);
    }

    #[test]
    fn com_factory_and_effect_driver_lifecycle() {
        let clsid = CLSID_G29_DI_FFB;
        let iid_cf = IID_ICLASS_FACTORY;
        let iid_ed = IID_IDIRECTINPUT_EFFECT_DRIVER;

        let mut cf_ptr: *mut c_void = std::ptr::null_mut();
        let hr =
            unsafe { DllGetClassObject(&raw const clsid, &raw const iid_cf, &mut cf_ptr) };
        assert_eq!(hr, S_OK);
        assert!(!cf_ptr.is_null());

        let cf_vtbl = unsafe { &*(*(cf_ptr as *const ClassFactoryObj)).vtbl };
        let mut drv_ptr: *mut c_void = std::ptr::null_mut();
        let hr2 = unsafe {
            (cf_vtbl.create_instance)(
                cf_ptr,
                std::ptr::null_mut(),
                &raw const iid_ed,
                &mut drv_ptr,
            )
        };
        assert_eq!(hr2, S_OK);
        assert!(!drv_ptr.is_null());
        unsafe { (cf_vtbl.release)(cf_ptr) };

        let drv_vtbl = unsafe { &*(*(drv_ptr as *const EffectDriverObj)).vtbl };
        let mut ver = DiDriverVersions {
            dw_size: std::mem::size_of::<DiDriverVersions>() as u32,
            dw_firmware_revision: 0,
            dw_hardware_revision: 0,
            dw_ff_driver_version: 0,
        };
        assert_eq!(unsafe { (drv_vtbl.get_versions)(drv_ptr, &mut ver) }, S_OK);
        assert_eq!(ver.dw_hardware_revision, 0x046D);

        assert_eq!(unsafe { (drv_vtbl.set_gain)(drv_ptr, 0, 8000) }, S_OK);
        let cf = DiConstantForce { l_magnitude: 4000 };
        let eff = DiEffect {
            dw_size: std::mem::size_of::<DiEffect>() as u32,
            dw_flags: DIEFF_CARTESIAN,
            dw_duration: INFINITE_DURATION,
            dw_sample_period: 0,
            dw_gain: 10_000,
            dw_trigger_button: 0xFFFF_FFFF,
            dw_trigger_repeat_interval: 0,
            c_axes: 0,
            rgdw_axes: std::ptr::null(),
            rgl_direction: std::ptr::null(),
            lp_envelope: std::ptr::null(),
            cb_type_specific_params: std::mem::size_of::<DiConstantForce>() as u32,
            lpv_type_specific_params: (&raw const cf).cast(),
        };
        let mut h_eff = 0u32;
        assert_eq!(
            unsafe {
                (drv_vtbl.download_effect)(
                    drv_ptr,
                    0,
                    0,
                    &mut h_eff,
                    &eff,
                    DIEP_DURATION | DIEP_GAIN | DIEP_TYPESPECIFICPARAMS,
                )
            },
            S_OK
        );
        assert!(h_eff > 0);
        assert_eq!(unsafe { (drv_vtbl.destroy_effect)(drv_ptr, 0, h_eff) }, S_OK);
        assert_eq!(unsafe { (drv_vtbl.release)(drv_ptr) }, 0);
    }

    #[test]
    fn ffb_user_tuning_gain_min_force_and_invert() {
        assert!((apply_ffb_user_tuning(0.0, 120, 10, false) - 0.0).abs() < 1e-6);
        assert!((apply_ffb_user_tuning(0.5, 100, 0, false) - 0.5).abs() < 1e-6);
        assert!((apply_ffb_user_tuning(0.5, 100, 0, true) - (-0.5)).abs() < 1e-6);
        // Min force 10% lifts tiny non-zero torque above gear deadzone:
        let lifted = apply_ffb_user_tuning(0.05, 100, 10, false);
        assert!(lifted > 0.14 && lifted < 0.15);
        // Gain clamping:
        assert!((apply_ffb_user_tuning(0.9, 150, 0, false) - 1.0).abs() < 1e-6);
    }
}
