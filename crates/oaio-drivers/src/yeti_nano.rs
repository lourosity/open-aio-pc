use std::fs;
use std::process::Command;

use anyhow::{Context, Result, bail};
use oaio_core::{
    Control, ControlKind, Device, DeviceCategory, DeviceInfo, Driver, EqConfig, EqFilter, ScanCtx,
    Value,
};

use crate::audio_endpoint::{WasapiHandle, enumerate_wasapi_handles, enumerate_wasapi_signatures};
use crate::eq_apo::{
    INCLUDE_YETI_MIC, detect_eqapo_config_dir, ensure_master_include_chain, format_eqapo_config,
    launch_eqapo_device_selector, map_permission_err, parse_eqapo_config,
};

pub const LOGITECH_VID: u16 = 0x046D;
pub const YETI_NANO_PID: u16 = 0x0AB1;
pub const BLUE_LEGACY_VID: u16 = 0xB58E;
pub const YETI_NANO_LEGACY_PID: u16 = 0x0005;

const YETI_SUPPORT_URL: &str =
    "https://support.logi.com/hc/en-us/articles/360024848713--Downloads-Yeti-Nano";

fn hidpp_call(
    dev: &hidapi::HidDevice,
    feat_idx: u8,
    func: u8,
    p0: u8,
    p1: u8,
) -> Option<[u8; 20]> {
    let mut req = [0u8; 20];
    req[0] = 0x11;
    req[1] = 0xFF;
    req[2] = feat_idx;
    req[3] = (func << 4) | 0x0A;
    req[4] = p0;
    req[5] = p1;
    dev.write(&req).ok()?;
    for _ in 0..5 {
        let mut resp = [0u8; 64];
        let n = dev.read_timeout(&mut resp, 120).ok()?;
        if n >= 7 && (resp[0] == 0x11 || resp[0] == 0x10) && resp[1] == 0xFF {
            if resp[2] == 0x8F || resp[2] == 0xFF {
                return None;
            }
            if resp[2] == feat_idx && (resp[3] & 0x0F) == 0x0A {
                let mut out = [0u8; 20];
                out.copy_from_slice(&resp[..20.min(n)]);
                return Some(out);
            }
        }
    }
    None
}

fn query_yeti_hidpp_firmware(hid: &hidapi::HidApi) -> Option<String> {
    for d in hid.device_list() {
        if d.vendor_id() == LOGITECH_VID
            && d.product_id() == YETI_NANO_PID
            && d.usage_page() == 0xFF43
            && d.usage() == 0x0702
        {
            let Ok(dev) = hid.open_path(d.path()) else {
                continue;
            };
            let mut drain = [0u8; 64];
            while let Ok(n) = dev.read_timeout(&mut drain, 0) {
                if n == 0 {
                    break;
                }
            }
            // Look up feature 0x0003 (DeviceFwVersion) via IRoot (0x0000)
            let proto = hidpp_call(&dev, 0x00, 0x01, 0x00, 0x00)
                .map(|r| format!("HID++ {}.{}", r[4], r[5]));
            if let Some(root_res) = hidpp_call(&dev, 0x00, 0x00, 0x00, 0x03) {
                let fw_idx = root_res[4];
                if fw_idx != 0
                    && let Some(fw_res) = hidpp_call(&dev, fw_idx, 0x01, 0x00, 0x00)
                {
                    let maj = fw_res[8];
                    let min = fw_res[9];
                    return Some(match proto {
                        Some(p) => format!("v{maj}.{min:02} ({p})"),
                        None => format!("v{maj}.{min:02}"),
                    });
                }
            }
            return proto;
        }
    }
    None
}

fn build_yeti_dsp_config(
    highpass_mode: &str,
    de_esser: bool,
    hf_air_filter: &str,
    mic_preamp_db: f64,
    preset: &str,
    custom_eq: &EqConfig,
) -> Option<EqConfig> {
    let mut filters = Vec::new();
    if let Ok(cutoff) = highpass_mode.parse::<f64>()
        && cutoff >= 40.0
    {
        filters.push(EqFilter {
            enabled: true,
            kind: "HPQ".to_owned(),
            freq_hz: cutoff,
            gain_db: 0.0,
            q: 0.707,
        });
    }
    let mut preamp_db = mic_preamp_db;
    match preset {
        "custom" => {
            preamp_db += custom_eq.preamp_db;
            for f in &custom_eq.filters {
                if f.enabled {
                    filters.push(f.clone());
                }
            }
        }
        "broadcast_warm" => {
            preamp_db -= 2.5;
            filters.push(EqFilter {
                enabled: true,
                kind: "LSC".to_owned(),
                freq_hz: 130.0,
                gain_db: 2.5,
                q: 0.71,
            });
            filters.push(EqFilter {
                enabled: true,
                kind: "PK".to_owned(),
                freq_hz: 350.0,
                gain_db: -2.0,
                q: 1.50,
            });
            filters.push(EqFilter {
                enabled: true,
                kind: "HSC".to_owned(),
                freq_hz: 4500.0,
                gain_db: 2.0,
                q: 0.71,
            });
        }
        "podcast_crisp" => {
            preamp_db -= 2.5;
            filters.push(EqFilter {
                enabled: true,
                kind: "PK".to_owned(),
                freq_hz: 280.0,
                gain_db: -2.5,
                q: 1.40,
            });
            filters.push(EqFilter {
                enabled: true,
                kind: "PK".to_owned(),
                freq_hz: 3200.0,
                gain_db: 2.5,
                q: 1.60,
            });
            filters.push(EqFilter {
                enabled: true,
                kind: "HSC".to_owned(),
                freq_hz: 7500.0,
                gain_db: 2.0,
                q: 0.71,
            });
        }
        "de_boom" => {
            filters.push(EqFilter {
                enabled: true,
                kind: "LSC".to_owned(),
                freq_hz: 140.0,
                gain_db: -3.5,
                q: 0.71,
            });
            filters.push(EqFilter {
                enabled: true,
                kind: "PK".to_owned(),
                freq_hz: 260.0,
                gain_db: -2.0,
                q: 1.50,
            });
        }
        _ => {}
    }
    if de_esser {
        filters.push(EqFilter {
            enabled: true,
            kind: "PK".to_owned(),
            freq_hz: 6500.0,
            gain_db: -4.0,
            q: 3.00,
        });
    }
    match hf_air_filter {
        "air_boost" => {
            preamp_db -= 2.0;
            filters.push(EqFilter {
                enabled: true,
                kind: "HSC".to_owned(),
                freq_hz: 10500.0,
                gain_db: 2.5,
                q: 0.71,
            });
        }
        "hiss_cut" => {
            filters.push(EqFilter {
                enabled: true,
                kind: "LPQ".to_owned(),
                freq_hz: 13500.0,
                gain_db: 0.0,
                q: 0.707,
            });
        }
        _ => {}
    }
    if filters.is_empty() && preamp_db.abs() < 0.05 {
        None
    } else {
        Some(EqConfig { preamp_db, filters })
    }
}

pub struct YetiNanoDevice {
    info: DeviceInfo,
    mic: Option<WasapiHandle>,
    speaker: Option<WasapiHandle>,
    highpass_mode: String,
    de_esser: bool,
    hf_air_filter: String,
    mic_preamp_db: f64,
    voice_preset: String,
    custom_eq: EqConfig,
}

impl YetiNanoDevice {
    fn preset_eq_basis(preset: &str) -> EqConfig {
        match preset {
            "broadcast_warm" => EqConfig {
                preamp_db: -2.5,
                filters: vec![
                    EqFilter { enabled: true, kind: "LSC".to_owned(), freq_hz: 130.0, gain_db: 2.5, q: 0.71 },
                    EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 350.0, gain_db: -2.0, q: 1.50 },
                    EqFilter { enabled: true, kind: "HSC".to_owned(), freq_hz: 4500.0, gain_db: 2.0, q: 0.71 },
                ],
            },
            "podcast_crisp" => EqConfig {
                preamp_db: -2.5,
                filters: vec![
                    EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 280.0, gain_db: -2.5, q: 1.40 },
                    EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 3200.0, gain_db: 2.5, q: 1.60 },
                    EqFilter { enabled: true, kind: "HSC".to_owned(), freq_hz: 7500.0, gain_db: 2.0, q: 0.71 },
                ],
            },
            "de_boom" => EqConfig {
                preamp_db: 0.0,
                filters: vec![
                    EqFilter { enabled: true, kind: "LSC".to_owned(), freq_hz: 140.0, gain_db: -3.5, q: 0.71 },
                    EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 260.0, gain_db: -2.0, q: 1.50 },
                ],
            },
            _ => EqConfig::default(),
        }
    }

    fn sync_mic_dsp(&self) -> Result<()> {
        let Some(dir) = detect_eqapo_config_dir() else {
            return Ok(());
        };
        let Some(mic) = &self.mic else {
            return Ok(());
        };
        ensure_master_include_chain(&dir)?;
        let target = dir.join(INCLUDE_YETI_MIC);
        let body = if let Some(cfg) = build_yeti_dsp_config(
            &self.highpass_mode,
            self.de_esser,
            &self.hf_air_filter,
            self.mic_preamp_db,
            &self.voice_preset,
            &self.custom_eq,
        ) {
            let mut s = format!("Device: {}\n", mic.friendly_name);
            s.push_str(&format_eqapo_config(&cfg));
            s
        } else {
            String::new()
        };
        fs::write(&target, body).map_err(|e| map_permission_err(e, &dir))?;
        Ok(())
    }
}

impl Device for YetiNanoDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn controls(&self) -> Vec<Control> {
        let has_mic = self.mic.is_some();
        let has_spk = self.speaker.is_some();
        let mut ctrls = vec![
            Control {
                id: "studio_status".to_owned(),
                label: "Studio Audio Stream".to_owned(),
                group: "Studio Overview".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "polar_info".to_owned(),
                label: "Pickup Pattern Control".to_owned(),
                group: "Studio Overview".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
        ];

        if has_mic {
            ctrls.extend([
                Control {
                    id: "volume".to_owned(),
                    label: "Microphone Capsule Gain".to_owned(),
                    group: "Microphone Capture".to_owned(),
                    kind: ControlKind::Slider {
                        min: 0.0,
                        max: 100.0,
                        step: 1.0,
                        unit: "%".to_owned(),
                    },
                    writable: true,
                },
                Control {
                    id: "mute".to_owned(),
                    label: "Microphone Mute".to_owned(),
                    group: "Microphone Capture".to_owned(),
                    kind: ControlKind::Toggle,
                    writable: true,
                },
                Control {
                    id: "mic_balance".to_owned(),
                    label: "Stereo Capsule Balance (L / R)".to_owned(),
                    group: "Microphone Capture".to_owned(),
                    kind: ControlKind::Slider {
                        min: -100.0,
                        max: 100.0,
                        step: 5.0,
                        unit: "%".to_owned(),
                    },
                    writable: true,
                },
                Control {
                    id: "db_range".to_owned(),
                    label: "Hardware Preamp Gain (dB)".to_owned(),
                    group: "Microphone Capture".to_owned(),
                    kind: ControlKind::ReadOnly,
                    writable: false,
                },
                Control {
                    id: "peak".to_owned(),
                    label: "Live Microphone Input Meter".to_owned(),
                    group: "Microphone Capture".to_owned(),
                    kind: ControlKind::Meter,
                    writable: false,
                },
            ]);
        }

        if has_spk {
            ctrls.extend([
                Control {
                    id: "hp_volume".to_owned(),
                    label: "3.5mm Headphone Jack Volume".to_owned(),
                    group: "Zero-Latency Monitoring Jack".to_owned(),
                    kind: ControlKind::Slider {
                        min: 0.0,
                        max: 100.0,
                        step: 1.0,
                        unit: "%".to_owned(),
                    },
                    writable: true,
                },
                Control {
                    id: "hp_mute".to_owned(),
                    label: "Mute Headphone Jack".to_owned(),
                    group: "Zero-Latency Monitoring Jack".to_owned(),
                    kind: ControlKind::Toggle,
                    writable: true,
                },
                Control {
                    id: "hp_balance".to_owned(),
                    label: "Headphone Jack Balance (L / R)".to_owned(),
                    group: "Zero-Latency Monitoring Jack".to_owned(),
                    kind: ControlKind::Slider {
                        min: -100.0,
                        max: 100.0,
                        step: 5.0,
                        unit: "%".to_owned(),
                    },
                    writable: true,
                },
                Control {
                    id: "hp_peak".to_owned(),
                    label: "Headphone Playback Meter".to_owned(),
                    group: "Zero-Latency Monitoring Jack".to_owned(),
                    kind: ControlKind::Meter,
                    writable: false,
                },
            ]);
        }

        ctrls.extend([
            Control {
                id: "eqapo_status".to_owned(),
                label: "Equalizer APO Mic DSP".to_owned(),
                group: "Broadcast Voice DSP".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "highpass_cutoff".to_owned(),
                label: "High-Pass Rumble Filter Cutoff (EqAPO)".to_owned(),
                group: "Broadcast Voice DSP".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("off".to_owned(), "Off (Full Bandwidth)".to_owned()),
                        ("60".to_owned(), "60 Hz (Gentle Sub-Rumble Cut)".to_owned()),
                        ("80".to_owned(), "80 Hz (Standard Vocal Roll-Off)".to_owned()),
                        ("100".to_owned(), "100 Hz (Desk Thump Suppression)".to_owned()),
                        ("120".to_owned(), "120 Hz (Aggressive Pop & HVAC Cut)".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "de_esser".to_owned(),
                label: "6.5 kHz Sibilance De-Esser (EqAPO)".to_owned(),
                group: "Broadcast Voice DSP".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "hf_air_filter".to_owned(),
                label: "High-Frequency Air / Hiss Shaping (EqAPO)".to_owned(),
                group: "Broadcast Voice DSP".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("off".to_owned(), "Bypass (Natural Capsule Top-End)".to_owned()),
                        ("air_boost".to_owned(), "Air Sheen (+2.5 dB @ 10.5 kHz)".to_owned()),
                        ("hiss_cut".to_owned(), "USB Hiss Roll-Off (13.5 kHz LPQ)".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "mic_preamp_db".to_owned(),
                label: "Digital Preamp Trim (EqAPO)".to_owned(),
                group: "Broadcast Voice DSP".to_owned(),
                kind: ControlKind::Slider {
                    min: -12.0,
                    max: 12.0,
                    step: 0.5,
                    unit: "dB".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "voice_preset".to_owned(),
                label: "Broadcast Voice Tone (EqAPO)".to_owned(),
                group: "Broadcast Voice DSP".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("natural".to_owned(), "Natural / Flat Capsule".to_owned()),
                        ("broadcast_warm".to_owned(), "Broadcast Radio Warmth".to_owned()),
                        ("podcast_crisp".to_owned(), "Crisp Voice / Presence".to_owned()),
                        ("de_boom".to_owned(), "Desk Boom / Mud Reduction".to_owned()),
                        ("custom".to_owned(), "Custom Parametric Mic EQ".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "mic_eq".to_owned(),
                label: "Custom Mic Parametric EQ Bands".to_owned(),
                group: "Broadcast Voice DSP".to_owned(),
                kind: ControlKind::Eq,
                writable: true,
            },
            Control {
                id: "import_eq".to_owned(),
                label: "Import Mic EQ (.txt)…".to_owned(),
                group: "Diagnostics & Tools".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "export_eq".to_owned(),
                label: "Export Mic EQ (.txt)…".to_owned(),
                group: "Diagnostics & Tools".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "optimize_performance".to_owned(),
                label: "Optimize Broadcast Voice & Clean Capture".to_owned(),
                group: "Diagnostics & Tools".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "open_eqapo_selector".to_owned(),
                label: "Open Equalizer APO Device Selector…".to_owned(),
                group: "Diagnostics & Tools".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "open_sound_cpl".to_owned(),
                label: "Open Windows Sound Studio Properties (mmsys.cpl)…".to_owned(),
                group: "Diagnostics & Tools".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
        ]);
        ctrls
    }

    fn get(&mut self, id: &str) -> Result<Value> {
        match id {
            "studio_status" => {
                let fmt = self
                    .mic
                    .as_ref()
                    .or(self.speaker.as_ref())
                    .map(|h| h.format_summary.clone())
                    .unwrap_or_else(|| "Standby (USB Unplugged)".to_owned());
                Ok(Value::Text(fmt))
            }
            "polar_info" => Ok(Value::Text(
                "Dual-Capsule Array: Press rear pattern button on mic body to toggle Cardioid vs Omnidirectional"
                    .to_owned(),
            )),
            "volume" => Ok(Value::Float(
                self.mic
                    .as_ref()
                    .and_then(|m| m.get_volume_pct().ok())
                    .unwrap_or(60.0),
            )),
            "mute" => Ok(Value::Bool(
                self.mic
                    .as_ref()
                    .and_then(|m| m.get_mute().ok())
                    .unwrap_or(false),
            )),
            "mic_balance" => Ok(Value::Float(
                self.mic
                    .as_ref()
                    .and_then(|m| m.get_balance().ok())
                    .unwrap_or(0.0),
            )),
            "db_range" => Ok(Value::Text(
                self.mic
                    .as_ref()
                    .and_then(|m| m.get_db_summary().ok())
                    .unwrap_or_else(|| "n/a".to_owned()),
            )),
            "peak" => Ok(Value::Float(
                self.mic
                    .as_ref()
                    .and_then(|m| m.get_peak().ok())
                    .unwrap_or(0.0),
            )),
            "hp_volume" => Ok(Value::Float(
                self.speaker
                    .as_ref()
                    .and_then(|s| s.get_volume_pct().ok())
                    .unwrap_or(80.0),
            )),
            "hp_mute" => Ok(Value::Bool(
                self.speaker
                    .as_ref()
                    .and_then(|s| s.get_mute().ok())
                    .unwrap_or(false),
            )),
            "hp_balance" => Ok(Value::Float(
                self.speaker
                    .as_ref()
                    .and_then(|s| s.get_balance().ok())
                    .unwrap_or(0.0),
            )),
            "hp_peak" => Ok(Value::Float(
                self.speaker
                    .as_ref()
                    .and_then(|s| s.get_peak().ok())
                    .unwrap_or(0.0),
            )),
            "eqapo_status" => Ok(Value::Text(if let Some(dir) = detect_eqapo_config_dir() {
                format!("Active ({})", dir.display())
            } else {
                "Not Installed — Voice EQ curves can be edited & saved; install Equalizer APO for live capture DSP.".to_owned()
            })),
            "highpass_cutoff" => Ok(Value::Text(self.highpass_mode.clone())),
            "highpass_80hz" => Ok(Value::Bool(self.highpass_mode != "off")),
            "de_esser" => Ok(Value::Bool(self.de_esser)),
            "hf_air_filter" => Ok(Value::Text(self.hf_air_filter.clone())),
            "mic_preamp_db" => Ok(Value::Float(self.mic_preamp_db)),
            "voice_preset" => Ok(Value::Text(self.voice_preset.clone())),
            "mic_eq" => Ok(Value::Eq(self.custom_eq.clone())),
            other => bail!("unknown Blue Yeti Nano control '{other}'"),
        }
    }

    fn set(&mut self, id: &str, v: &Value) -> Result<()> {
        let as_num = |val: &Value| -> Result<f64> {
            match val {
                Value::Float(f) => Ok(*f),
                Value::Int(n) => Ok(*n as f64),
                _ => bail!("expected numeric value"),
            }
        };

        match id {
            "volume" => {
                if let Some(m) = &self.mic {
                    m.set_volume_pct(as_num(v)?)?;
                }
                Ok(())
            }
            "mute" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                if let Some(m) = &self.mic {
                    m.set_mute(*b)?;
                }
                Ok(())
            }
            "mic_balance" => {
                if let Some(m) = &self.mic {
                    m.set_balance(as_num(v)?)?;
                }
                Ok(())
            }
            "hp_volume" => {
                if let Some(s) = &self.speaker {
                    s.set_volume_pct(as_num(v)?)?;
                }
                Ok(())
            }
            "hp_mute" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                if let Some(s) = &self.speaker {
                    s.set_mute(*b)?;
                }
                Ok(())
            }
            "hp_balance" => {
                if let Some(s) = &self.speaker {
                    s.set_balance(as_num(v)?)?;
                }
                Ok(())
            }
            "highpass_cutoff" => {
                let Value::Text(m) = v else {
                    bail!("expected high-pass cutoff string");
                };
                if !matches!(m.as_str(), "off" | "60" | "80" | "100" | "120") {
                    bail!("unknown high-pass cutoff '{m}'");
                }
                self.highpass_mode = m.clone();
                self.sync_mic_dsp()
            }
            "highpass_80hz" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.highpass_mode = if *b { "80" } else { "off" }.to_owned();
                self.sync_mic_dsp()
            }
            "de_esser" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.de_esser = *b;
                self.sync_mic_dsp()
            }
            "hf_air_filter" => {
                let Value::Text(m) = v else {
                    bail!("expected air filter mode string");
                };
                if !matches!(m.as_str(), "off" | "air_boost" | "hiss_cut") {
                    bail!("unknown high-frequency filter '{m}'");
                }
                self.hf_air_filter = m.clone();
                self.sync_mic_dsp()
            }
            "mic_preamp_db" => {
                self.mic_preamp_db = as_num(v)?.clamp(-12.0, 12.0);
                self.sync_mic_dsp()
            }
            "voice_preset" => {
                let Value::Text(p) = v else {
                    bail!("expected preset string");
                };
                self.voice_preset = p.clone();
                if p != "custom" {
                    self.custom_eq = Self::preset_eq_basis(p);
                }
                self.sync_mic_dsp()
            }
            "mic_eq" => {
                let Value::Eq(cfg) = v else {
                    bail!("expected EqConfig value");
                };
                self.custom_eq = cfg.clone();
                self.voice_preset = "custom".to_owned();
                self.sync_mic_dsp()
            }
            "import_eq" => {
                let path = match v {
                    Value::Text(p) if !p.trim().is_empty() => p.clone(),
                    _ => bail!("expected EQ file path"),
                };
                let text =
                    fs::read_to_string(&path).with_context(|| format!("read EQ file '{path}'"))?;
                self.custom_eq = parse_eqapo_config(&text)?;
                self.voice_preset = "custom".to_owned();
                self.sync_mic_dsp()
            }
            "export_eq" => {
                let cfg = build_yeti_dsp_config(
                    &self.highpass_mode,
                    self.de_esser,
                    &self.hf_air_filter,
                    self.mic_preamp_db,
                    &self.voice_preset,
                    &self.custom_eq,
                )
                .unwrap_or_else(|| self.custom_eq.clone());
                let picked = std::thread::spawn(|| {
                    rfd::FileDialog::new()
                        .set_file_name("Blue_Yeti_Nano_VoiceEQ.txt")
                        .add_filter("Equalizer APO Text", &["txt"])
                        .save_file()
                })
                .join()
                .map_err(|_| anyhow::anyhow!("file dialog thread panicked"))?;
                let Some(pb) = picked else {
                    bail!("export cancelled");
                };
                fs::write(&pb, format_eqapo_config(&cfg))
                    .with_context(|| format!("write {}", pb.display()))?;
                Ok(())
            }
            "optimize_performance" => {
                self.highpass_mode = "80".to_owned();
                self.de_esser = true;
                self.hf_air_filter = "off".to_owned();
                self.mic_preamp_db = 0.0;
                self.voice_preset = "podcast_crisp".to_owned();
                self.sync_mic_dsp()
            }
            "open_eqapo_selector" => launch_eqapo_device_selector(),
            "open_sound_cpl" => {
                Command::new("control.exe")
                    .arg("mmsys.cpl,,1")
                    .spawn()
                    .context("open mmsys.cpl")?;
                Ok(())
            }
            other => bail!("unknown Blue Yeti Nano control '{other}'"),
        }
    }

    fn poll_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        if self.mic.is_some() {
            ids.push("volume".to_owned());
            ids.push("mute".to_owned());
        }
        if self.speaker.is_some() {
            ids.push("hp_volume".to_owned());
            ids.push("hp_mute".to_owned());
        }
        ids
    }
}

pub struct YetiNanoDriver;

// Safety: COM interfaces inside YetiNanoDevice live strictly on the worker/CLI thread.
unsafe impl Send for YetiNanoDriver {}

impl YetiNanoDriver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for YetiNanoDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for YetiNanoDriver {
    fn name(&self) -> &str {
        "yeti_nano"
    }

    fn state_signature(&mut self, _ctx: &mut ScanCtx<'_>) -> Vec<String> {
        enumerate_wasapi_signatures()
            .into_iter()
            .filter(|h| h.friendly_name.to_ascii_lowercase().contains("yeti nano"))
            .map(|h| h.raw_id)
            .collect()
    }

    fn scan(&mut self, ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>> {
        let mut mic: Option<WasapiHandle> = None;
        let mut speaker: Option<WasapiHandle> = None;

        for handle in enumerate_wasapi_handles() {
            if handle.friendly_name.to_ascii_lowercase().contains("yeti nano") {
                if handle.is_capture && mic.is_none() {
                    mic = Some(handle);
                } else if !handle.is_capture && speaker.is_none() {
                    speaker = Some(handle);
                }
            }
        }

        let hid_present = ctx.hid.device_list().any(|d| {
            (d.vendor_id() == LOGITECH_VID && d.product_id() == YETI_NANO_PID)
                || (d.vendor_id() == BLUE_LEGACY_VID && d.product_id() == YETI_NANO_LEGACY_PID)
        });
        let fw = query_yeti_hidpp_firmware(ctx.hid);
        let connected = mic.is_some() || speaker.is_some() || hid_present;

        let fmt = mic
            .as_ref()
            .or(speaker.as_ref())
            .map(|h| h.format_summary.clone())
            .unwrap_or_else(|| "24-bit • 48000 Hz".to_owned());

        let status_text = if connected {
            format!("Connected • {fmt}")
        } else {
            "Standby (USB Unplugged)".to_owned()
        };

        vec![Box::new(YetiNanoDevice {
            info: DeviceInfo {
                id: "audio:blue-yeti-nano".to_owned(),
                name: "The Blue Yeti Nano".to_owned(),
                vendor: "Blue / Logitech".to_owned(),
                category: DeviceCategory::Audio,
                vid: Some(LOGITECH_VID),
                pid: Some(YETI_NANO_PID),
                firmware: fw.or_else(|| connected.then(|| "USB Studio Class".to_owned())),
                driver: "yeti_nano".to_owned(),
                connected,
                status_text,
                transport: "USB Audio 2.0 + Logitech HID++ 4.2".to_owned(),
                update_url: Some(YETI_SUPPORT_URL.to_owned()),
                update_label: Some("Logitech / Blue Yeti Nano Support".to_owned()),
            },
            mic,
            speaker,
            highpass_mode: "off".to_owned(),
            de_esser: false,
            hf_air_filter: "off".to_owned(),
            mic_preamp_db: 0.0,
            voice_preset: "natural".to_owned(),
            custom_eq: EqConfig::default(),
        }) as Box<dyn Device>]
    }
}
