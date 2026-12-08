use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use oaio_core::{
    Control, ControlKind, Device, DeviceCategory, DeviceInfo, Driver, EqConfig, EqFilter, ScanCtx,
    Value,
};
use winreg::RegKey;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ};

use crate::audio_endpoint::{WasapiHandle, enumerate_wasapi_handles, enumerate_wasapi_signatures};

const EQAPO_REG_PATH: &str = r"SOFTWARE\EqualizerAPO";
const EQAPO_DEFAULT_DIR: &str = r"C:\Program Files\EqualizerAPO\config";
const EQAPO_URL: &str = "https://sourceforge.net/projects/equalizerapo/";
const AUTOEQ_URL: &str = "https://autoeq.app/";
const INCLUDE_MASTER: &str = "open-aio.txt";
const INCLUDE_HD58X: &str = "open-aio-hd58x.txt";
pub const INCLUDE_YETI_MIC: &str = "open-aio-yeti-mic.txt";
const INCLUDE_LINE: &str = "Include: open-aio.txt";

pub fn detect_eqapo_config_dir() -> Option<PathBuf> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    if let Ok(key) = hklm.open_subkey_with_flags(EQAPO_REG_PATH, KEY_READ)
        && let Ok(cfg_path) = key.get_value::<String, _>("ConfigPath")
    {
        let pb = PathBuf::from(cfg_path.trim());
        if pb.is_dir() {
            return Some(pb);
        }
    }
    let fallback = PathBuf::from(EQAPO_DEFAULT_DIR);
    if fallback.is_dir() {
        Some(fallback)
    } else {
        None
    }
}

/// Launches Equalizer APO's endpoint attachment utility (`DeviceSelector.exe` in 1.4+,
/// falling back to `Configurator.exe` in legacy builds).
pub fn launch_eqapo_device_selector() -> Result<()> {
    let mut dirs = Vec::new();
    if let Some(cfg_dir) = detect_eqapo_config_dir()
        && let Some(parent) = cfg_dir.parent()
    {
        dirs.push(parent.to_path_buf());
    }
    let default_root = PathBuf::from(r"C:\Program Files\EqualizerAPO");
    if !dirs.contains(&default_root) {
        dirs.push(default_root);
    }
    for dir in dirs {
        for exe_name in ["DeviceSelector.exe", "Configurator.exe"] {
            let exe = dir.join(exe_name);
            if exe.is_file() {
                Command::new(&exe)
                    .spawn()
                    .with_context(|| format!("launch Equalizer APO {exe_name}"))?;
                return Ok(());
            }
        }
    }
    bail!("Equalizer APO DeviceSelector.exe / Configurator.exe not found")
}

/// Official Oratory1990 Harman Over-Ear 2018 10-band Parametric EQ preset for
/// Sennheiser HD 58X Jubilee (sourced from `jaakkopasanen/AutoEq`).
pub fn preset_hd58x_oratory1990() -> EqConfig {
    EqConfig {
        preamp_db: -6.5,
        filters: vec![
            EqFilter { enabled: true, kind: "LSC".to_owned(), freq_hz: 105.0, gain_db: 7.7, q: 0.70 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 9076.0, gain_db: 5.1, q: 1.64 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 87.0, gain_db: -4.1, q: 0.38 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 1248.0, gain_db: -1.6, q: 1.99 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 2196.0, gain_db: 1.9, q: 2.69 },
            EqFilter { enabled: true, kind: "HSC".to_owned(), freq_hz: 10000.0, gain_db: -1.3, q: 0.70 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 5351.0, gain_db: -3.6, q: 5.79 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 4274.0, gain_db: 3.0, q: 6.00 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 6663.0, gain_db: 3.2, q: 5.91 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 5761.0, gain_db: -1.3, q: 4.40 },
        ],
    }
}

pub fn preset_hd58x_sub_bass() -> EqConfig {
    EqConfig {
        preamp_db: -4.8,
        filters: vec![
            EqFilter { enabled: true, kind: "LSC".to_owned(), freq_hz: 95.0, gain_db: 4.5, q: 0.71 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 160.0, gain_db: -1.5, q: 1.40 },
            EqFilter { enabled: true, kind: "HSC".to_owned(), freq_hz: 8500.0, gain_db: 1.2, q: 0.71 },
        ],
    }
}

pub fn preset_hd58x_gaming() -> EqConfig {
    EqConfig {
        preamp_db: -3.5,
        filters: vec![
            EqFilter { enabled: true, kind: "LSC".to_owned(), freq_hz: 90.0, gain_db: -2.0, q: 0.71 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 2150.0, gain_db: 2.8, q: 1.80 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 4200.0, gain_db: 2.5, q: 2.20 },
            EqFilter { enabled: true, kind: "HSC".to_owned(), freq_hz: 9000.0, gain_db: 1.5, q: 0.71 },
        ],
    }
}

pub fn preset_hd58x_vocal() -> EqConfig {
    EqConfig {
        preamp_db: -3.0,
        filters: vec![
            EqFilter { enabled: true, kind: "LSC".to_owned(), freq_hz: 80.0, gain_db: 2.0, q: 0.71 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 250.0, gain_db: -1.2, q: 1.20 },
            EqFilter { enabled: true, kind: "PK".to_owned(), freq_hz: 2800.0, gain_db: 1.8, q: 1.50 },
            EqFilter { enabled: true, kind: "HSC".to_owned(), freq_hz: 10500.0, gain_db: 1.8, q: 0.71 },
        ],
    }
}

/// Parse an AutoEQ / Equalizer APO parametric EQ configuration file.
pub fn parse_eqapo_config(text: &str) -> Result<EqConfig> {
    let mut cfg = EqConfig::default();

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.to_ascii_lowercase().starts_with("device:") {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("copy:") {
            continue;
        }
        if lower.starts_with("preamp:") {
            let rest = line[7..].trim();
            let num_token = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| anyhow!("line {}: missing Preamp value", line_idx + 1))?;
            cfg.preamp_db = num_token
                .parse::<f64>()
                .with_context(|| format!("line {}: invalid Preamp dB '{num_token}'", line_idx + 1))?;
            continue;
        }

        if lower.starts_with("filter") {
            let Some((_, rhs)) = line.split_once(':') else {
                continue;
            };
            let tokens: Vec<&str> = rhs.split_whitespace().collect();
            if tokens.len() < 4 {
                bail!("line {}: incomplete Filter line '{line}'", line_idx + 1);
            }
            let enabled = match tokens[0].to_ascii_uppercase().as_str() {
                "ON" => true,
                "OFF" => false,
                other => bail!("line {}: expected ON/OFF, got '{other}'", line_idx + 1),
            };
            let kind = match tokens[1].to_ascii_uppercase().as_str() {
                "PK" => "PK".to_owned(),
                "LSC" | "LS" => "LSC".to_owned(),
                "HSC" | "HS" => "HSC".to_owned(),
                "HPQ" | "HP" => "HPQ".to_owned(),
                "LPQ" | "LP" => "LPQ".to_owned(),
                "NO" | "NOTCH" => "NO".to_owned(),
                other => other.to_owned(),
            };

            let mut freq_hz = None;
            let mut gain_db = None;
            let mut q = None;

            let mut i = 2;
            while i < tokens.len() {
                let key = tokens[i].to_ascii_lowercase();
                if key == "fc" && i + 1 < tokens.len() {
                    freq_hz = Some(
                        tokens[i + 1]
                            .parse::<f64>()
                            .with_context(|| format!("line {}: invalid Fc", line_idx + 1))?,
                    );
                    i += 2;
                    if i < tokens.len() && tokens[i].eq_ignore_ascii_case("hz") {
                        i += 1;
                    }
                } else if key == "gain" && i + 1 < tokens.len() {
                    gain_db = Some(
                        tokens[i + 1]
                            .parse::<f64>()
                            .with_context(|| format!("line {}: invalid Gain", line_idx + 1))?,
                    );
                    i += 2;
                    if i < tokens.len() && tokens[i].eq_ignore_ascii_case("db") {
                        i += 1;
                    }
                } else if key == "q" && i + 1 < tokens.len() {
                    q = Some(
                        tokens[i + 1]
                            .parse::<f64>()
                            .with_context(|| format!("line {}: invalid Q", line_idx + 1))?,
                    );
                    i += 2;
                } else {
                    i += 1;
                }
            }

            cfg.filters.push(EqFilter {
                enabled,
                kind,
                freq_hz: freq_hz.ok_or_else(|| anyhow!("line {}: missing Fc", line_idx + 1))?,
                gain_db: gain_db.unwrap_or(0.0),
                q: q.unwrap_or(0.707),
            });
        }
    }

    Ok(cfg)
}

/// Serialize [`EqConfig`] in Equalizer APO text format.
pub fn format_eqapo_config(cfg: &EqConfig) -> String {
    let mut out = String::new();
    out.push_str(&format!("Preamp: {:.2} dB\n", cfg.preamp_db));
    for (idx, f) in cfg.filters.iter().enumerate() {
        let state = if f.enabled { "ON" } else { "OFF" };
        let kind = match f.kind.as_str() {
            "LSC" | "HSC" | "PK" | "HPQ" | "LPQ" | "NO" => f.kind.as_str(),
            _ => "PK",
        };
        if matches!(kind, "HPQ" | "LPQ" | "NO") {
            out.push_str(&format!(
                "Filter {}: {} {} Fc {:.1} Hz Q {:.3}\n",
                idx + 1,
                state,
                kind,
                f.freq_hz,
                f.q
            ));
        } else {
            out.push_str(&format!(
                "Filter {}: {} {} Fc {:.1} Hz Gain {:.2} dB Q {:.3}\n",
                idx + 1,
                state,
                kind,
                f.freq_hz,
                f.gain_db,
                f.q
            ));
        }
    }
    out
}

pub fn map_permission_err(err: std::io::Error, dir: &Path) -> anyhow::Error {
    if err.kind() == ErrorKind::PermissionDenied {
        anyhow!(
            "Access denied writing Equalizer APO config in '{}'. Run OpenAIO once as administrator or grant write access to that folder.",
            dir.display()
        )
    } else {
        anyhow!("Equalizer APO I/O error in '{}': {err}", dir.display())
    }
}

pub fn ensure_master_include_chain(config_dir: &Path) -> Result<()> {
    let config_txt = config_dir.join("config.txt");
    let existing = match fs::read_to_string(&config_txt) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(map_permission_err(e, config_dir)),
    };

    let has_include = existing
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case(INCLUDE_LINE));
    if !has_include {
        let backup_txt = config_dir.join("config.txt.open-aio.bak");
        if config_txt.exists() && !backup_txt.exists() {
            fs::copy(&config_txt, &backup_txt).map_err(|e| map_permission_err(e, config_dir))?;
        }
        let mut updated = existing;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(INCLUDE_LINE);
        updated.push('\n');
        fs::write(&config_txt, updated).map_err(|e| map_permission_err(e, config_dir))?;
    }

    let hd58x_file = config_dir.join(INCLUDE_HD58X);
    if !hd58x_file.exists() {
        fs::write(&hd58x_file, "").map_err(|e| map_permission_err(e, config_dir))?;
    }
    let yeti_file = config_dir.join(INCLUDE_YETI_MIC);
    if !yeti_file.exists() {
        fs::write(&yeti_file, "").map_err(|e| map_permission_err(e, config_dir))?;
    }

    let master_body = format!(
        "# Managed by OpenAIO\nInclude: {INCLUDE_HD58X}\nInclude: {INCLUDE_YETI_MIC}\n"
    );
    fs::write(config_dir.join(INCLUDE_MASTER), master_body)
        .map_err(|e| map_permission_err(e, config_dir))?;
    Ok(())
}

/// Dedicated driver for **Sennheiser HD 58X Jubilee** (150 Ω Open-Back Headphones),
/// combining Windows playback jack routing/volume/metering with Equalizer APO Parametric EQ.
pub struct Hd58xDevice {
    info: DeviceInfo,
    config_dir: Option<PathBuf>,
    outputs: Vec<WasapiHandle>,
    selected_output_name: String,
    eq_enabled: bool,
    auto_preamp: bool,
    crossfeed: String,
    channel_mode: String,
    bass_boost_db: f64,
    treble_trim_db: f64,
    volume_cap_pct: f64,
    preset: String,
    config: EqConfig,
}

fn crossfeed_eqapo_line(mode: &str, channel_mode: &str) -> Option<String> {
    match (mode, channel_mode) {
        ("mono", _) => Some("Copy: L=0.50*L+0.50*R R=0.50*L+0.50*R\n".to_owned()),
        ("subtle", "swap_lr") => Some("Copy: L=0.88*R+0.12*L R=0.88*L+0.12*R\n".to_owned()),
        ("studio", "swap_lr") => Some("Copy: L=0.78*R+0.22*L R=0.78*L+0.22*R\n".to_owned()),
        ("subtle", _) => Some("Copy: L=0.88*L+0.12*R R=0.88*R+0.12*L\n".to_owned()),
        ("studio", _) => Some("Copy: L=0.78*L+0.22*R R=0.78*R+0.22*L\n".to_owned()),
        (_, "swap_lr") => Some("Copy: L=R R=L\n".to_owned()),
        _ => None,
    }
}

fn detect_crossfeed_from_file(text: &str) -> (String, String) {
    let cf = if text.contains("0.88*") {
        "subtle".to_owned()
    } else if text.contains("0.78*") {
        "studio".to_owned()
    } else if text.contains("0.50*L+0.50*R") {
        "mono".to_owned()
    } else {
        "off".to_owned()
    };
    let ch = if text.contains("L=R R=L") || text.contains("0.88*R") || text.contains("0.78*R") {
        "swap_lr".to_owned()
    } else {
        "normal".to_owned()
    };
    (cf, ch)
}

impl Hd58xDevice {
    fn active_output(&self) -> Option<&WasapiHandle> {
        self.outputs
            .iter()
            .find(|o| o.friendly_name == self.selected_output_name)
            .or_else(|| self.outputs.first())
    }

    fn effective_config(&self) -> EqConfig {
        let mut cfg = self.config.clone();
        if self.bass_boost_db.abs() >= 0.05 {
            cfg.filters.push(EqFilter {
                enabled: true,
                kind: "LSC".to_owned(),
                freq_hz: 85.0,
                gain_db: self.bass_boost_db,
                q: 0.71,
            });
        }
        if self.treble_trim_db.abs() >= 0.05 {
            cfg.filters.push(EqFilter {
                enabled: true,
                kind: "HSC".to_owned(),
                freq_hz: 9500.0,
                gain_db: self.treble_trim_db,
                q: 0.71,
            });
        }
        if self.auto_preamp {
            let max_boost = cfg
                .filters
                .iter()
                .filter(|f| f.enabled && f.gain_db > 0.0)
                .map(|f| f.gain_db)
                .fold(0.0_f64, f64::max);
            if max_boost > 0.0 {
                cfg.preamp_db = cfg.preamp_db.min(-max_boost);
            }
        }
        cfg
    }

    fn write_eq_if_installed(&self) -> Result<()> {
        let Some(dir) = &self.config_dir else {
            // Keep EQ profile cached in memory & settings even before Equalizer APO is installed!
            return Ok(());
        };
        ensure_master_include_chain(dir)?;
        let target = dir.join(INCLUDE_HD58X);
        let body = if self.eq_enabled
            || self.crossfeed != "off"
            || self.channel_mode != "normal"
            || self.bass_boost_db.abs() >= 0.05
            || self.treble_trim_db.abs() >= 0.05
        {
            let mut s = format!("Device: {}\n", self.selected_output_name);
            if self.eq_enabled
                || self.bass_boost_db.abs() >= 0.05
                || self.treble_trim_db.abs() >= 0.05
            {
                let cfg = if self.eq_enabled {
                    self.effective_config()
                } else {
                    let mut tone_only = EqConfig::default();
                    if self.bass_boost_db.abs() >= 0.05 {
                        tone_only.filters.push(EqFilter {
                            enabled: true,
                            kind: "LSC".to_owned(),
                            freq_hz: 85.0,
                            gain_db: self.bass_boost_db,
                            q: 0.71,
                        });
                    }
                    if self.treble_trim_db.abs() >= 0.05 {
                        tone_only.filters.push(EqFilter {
                            enabled: true,
                            kind: "HSC".to_owned(),
                            freq_hz: 9500.0,
                            gain_db: self.treble_trim_db,
                            q: 0.71,
                        });
                    }
                    tone_only
                };
                s.push_str(&format_eqapo_config(&cfg));
            }
            if let Some(cf) = crossfeed_eqapo_line(&self.crossfeed, &self.channel_mode) {
                s.push_str(&cf);
            }
            s
        } else {
            String::new()
        };
        fs::write(&target, body).map_err(|e| map_permission_err(e, dir))?;
        Ok(())
    }
}

impl Device for Hd58xDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn controls(&self) -> Vec<Control> {
        let mut ctrls = Vec::new();

        if !self.outputs.is_empty() {
            let options: Vec<(String, String)> = self
                .outputs
                .iter()
                .map(|o| {
                    (
                        o.friendly_name.clone(),
                        format!("{} ({})", o.friendly_name, o.format_summary),
                    )
                })
                .collect();
            ctrls.extend([
                Control {
                    id: "output_endpoint".to_owned(),
                    label: "Connected Headphone Jack / DAC".to_owned(),
                    group: "Playback Routing & Level".to_owned(),
                    kind: ControlKind::Choice { options },
                    writable: true,
                },
                Control {
                    id: "volume".to_owned(),
                    label: "Headphone Volume".to_owned(),
                    group: "Playback Routing & Level".to_owned(),
                    kind: ControlKind::Slider {
                        min: 0.0,
                        max: 100.0,
                        step: 1.0,
                        unit: "%".to_owned(),
                    },
                    writable: true,
                },
                Control {
                    id: "volume_cap_pct".to_owned(),
                    label: "Safe Hearing Volume Cap".to_owned(),
                    group: "Playback Routing & Level".to_owned(),
                    kind: ControlKind::Slider {
                        min: 20.0,
                        max: 100.0,
                        step: 5.0,
                        unit: "%".to_owned(),
                    },
                    writable: true,
                },
                Control {
                    id: "mute".to_owned(),
                    label: "Mute Output".to_owned(),
                    group: "Playback Routing & Level".to_owned(),
                    kind: ControlKind::Toggle,
                    writable: true,
                },
                Control {
                    id: "balance".to_owned(),
                    label: "Left / Right Driver Balance".to_owned(),
                    group: "Playback Routing & Level".to_owned(),
                    kind: ControlKind::Slider {
                        min: -100.0,
                        max: 100.0,
                        step: 5.0,
                        unit: "%".to_owned(),
                    },
                    writable: true,
                },
                Control {
                    id: "audio_format".to_owned(),
                    label: "DAC Stream Format".to_owned(),
                    group: "Playback Routing & Level".to_owned(),
                    kind: ControlKind::ReadOnly,
                    writable: false,
                },
                Control {
                    id: "peak".to_owned(),
                    label: "Live Output Signal".to_owned(),
                    group: "Playback Routing & Level".to_owned(),
                    kind: ControlKind::Meter,
                    writable: false,
                },
            ]);
        }

        ctrls.extend([
            Control {
                id: "eqapo_status".to_owned(),
                label: "Equalizer APO Engine".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "enabled".to_owned(),
                label: "Enable Parametric EQ".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "auto_preamp".to_owned(),
                label: "Auto Anti-Clipping Preamp Headroom".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "crossfeed".to_owned(),
                label: "Open-Back Soundstage / Crossfeed".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("off".to_owned(), "Direct Stereo (Bypass)".to_owned()),
                        ("subtle".to_owned(), "Subtle Speaker Crossfeed (12% Blend)".to_owned()),
                        ("studio".to_owned(), "Studio Reference Crossfeed (22% Blend)".to_owned()),
                        ("mono".to_owned(), "Mono Sum Check (50/50)".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "channel_mode".to_owned(),
                label: "Stereo Channel Routing".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        ("normal".to_owned(), "Standard L / R Stereo".to_owned()),
                        ("swap_lr".to_owned(), "Reverse Stereo (Swap L <-> R)".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "bass_boost_db".to_owned(),
                label: "Quick Tone: Sub-Bass Shelf (85 Hz)".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::Slider {
                    min: -6.0,
                    max: 12.0,
                    step: 0.5,
                    unit: "dB".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "treble_trim_db".to_owned(),
                label: "Quick Tone: Treble Air / Sparkle (9.5 kHz)".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::Slider {
                    min: -6.0,
                    max: 6.0,
                    step: 0.5,
                    unit: "dB".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "eq_preset".to_owned(),
                label: "HD 58X Jubilee Target Curve".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::Choice {
                    options: vec![
                        (
                            "oratory1990".to_owned(),
                            "Oratory1990 Harman Over-Ear (10-Band Official)".to_owned(),
                        ),
                        (
                            "sub_bass".to_owned(),
                            "Open-Back Sub-Bass Warmth (+4.5 dB @ 95 Hz)".to_owned(),
                        ),
                        (
                            "gaming".to_owned(),
                            "Competitive Gaming / Footstep Imaging".to_owned(),
                        ),
                        (
                            "vocal".to_owned(),
                            "Vocal / Studio Reference".to_owned(),
                        ),
                        ("flat".to_owned(), "Flat / Bypass (0.0 dB)".to_owned()),
                        ("custom".to_owned(), "Custom Parametric Curve".to_owned()),
                    ],
                },
                writable: true,
            },
            Control {
                id: "eq".to_owned(),
                label: "Parametric Filter Bands".to_owned(),
                group: "HD 58X Jubilee Parametric EQ".to_owned(),
                kind: ControlKind::Eq,
                writable: true,
            },
            Control {
                id: "optimize_performance".to_owned(),
                label: "Optimize HD 58X Reference EQ & Audio".to_owned(),
                group: "EQ Tools & Equalizer APO Setup".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "import_eq".to_owned(),
                label: "Import AutoEQ / EqAPO .txt…".to_owned(),
                group: "EQ Tools & Equalizer APO Setup".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "export_eq".to_owned(),
                label: "Export Current EQ to .txt…".to_owned(),
                group: "EQ Tools & Equalizer APO Setup".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
            Control {
                id: "open_autoeq".to_owned(),
                label: "Browse AutoEQ Profiles (autoeq.app)…".to_owned(),
                group: "EQ Tools & Equalizer APO Setup".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            },
        ]);

        if self.config_dir.is_some() {
            ctrls.push(Control {
                id: "open_configurator".to_owned(),
                label: "Open Equalizer APO Device Selector…".to_owned(),
                group: "EQ Tools & Equalizer APO Setup".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            });
        } else {
            ctrls.push(Control {
                id: "download".to_owned(),
                label: "Download Equalizer APO (Required for System-Wide DSP)…".to_owned(),
                group: "EQ Tools & Equalizer APO Setup".to_owned(),
                kind: ControlKind::Action,
                writable: true,
            });
        }

        ctrls
    }

    fn get(&mut self, id: &str) -> Result<Value> {
        match id {
            "output_endpoint" => Ok(Value::Text(self.selected_output_name.clone())),
            "volume" => Ok(Value::Float(
                self.active_output()
                    .and_then(|o| o.get_volume_pct().ok())
                    .unwrap_or(100.0),
            )),
            "volume_cap_pct" => Ok(Value::Float(self.volume_cap_pct)),
            "mute" => Ok(Value::Bool(
                self.active_output()
                    .and_then(|o| o.get_mute().ok())
                    .unwrap_or(false),
            )),
            "balance" => Ok(Value::Float(
                self.active_output()
                    .and_then(|o| o.get_balance().ok())
                    .unwrap_or(0.0),
            )),
            "audio_format" => Ok(Value::Text(
                self.active_output()
                    .map(|o| format!("{} • 150 Ohm Open-Back", o.format_summary))
                    .unwrap_or_else(|| "No active output endpoint".to_owned()),
            )),
            "peak" => Ok(Value::Float(
                self.active_output()
                    .and_then(|o| o.get_peak().ok())
                    .unwrap_or(0.0),
            )),
            "eqapo_status" => Ok(Value::Text(if let Some(dir) = &self.config_dir {
                format!("Active ({})", dir.display())
            } else {
                "Equalizer APO not installed yet — EQ curve can be previewed & saved now; install Equalizer APO to activate system-wide DSP.".to_owned()
            })),
            "enabled" => Ok(Value::Bool(self.eq_enabled)),
            "auto_preamp" => Ok(Value::Bool(self.auto_preamp)),
            "crossfeed" => Ok(Value::Text(self.crossfeed.clone())),
            "channel_mode" => Ok(Value::Text(self.channel_mode.clone())),
            "bass_boost_db" => Ok(Value::Float(self.bass_boost_db)),
            "treble_trim_db" => Ok(Value::Float(self.treble_trim_db)),
            "eq_preset" => Ok(Value::Text(self.preset.clone())),
            "eq" => Ok(Value::Eq(self.config.clone())),
            other => bail!("unknown HD 58X control '{other}'"),
        }
    }

    fn set(&mut self, id: &str, v: &Value) -> Result<()> {
        match id {
            "output_endpoint" => {
                let Value::Text(name) = v else {
                    bail!("expected output endpoint name");
                };
                if self.outputs.iter().any(|o| &o.friendly_name == name) {
                    self.selected_output_name = name.clone();
                    self.info.status_text = format!(
                        "Routed via {} • {}",
                        self.selected_output_name,
                        if self.config_dir.is_some() {
                            "EqAPO Ready"
                        } else {
                            "Direct WASAPI (Install EqAPO for DSP)"
                        }
                    );
                    self.write_eq_if_installed()?;
                }
                Ok(())
            }
            "volume" => {
                let pct = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected percentage"),
                };
                let capped = pct.clamp(0.0, self.volume_cap_pct);
                if let Some(out) = self.active_output() {
                    out.set_volume_pct(capped)?;
                }
                Ok(())
            }
            "volume_cap_pct" => {
                let cap = match v {
                    Value::Float(f) => f.clamp(20.0, 100.0),
                    Value::Int(n) => (*n as f64).clamp(20.0, 100.0),
                    _ => bail!("expected percentage"),
                };
                self.volume_cap_pct = cap;
                if let Some(out) = self.active_output()
                    && let Ok(cur) = out.get_volume_pct()
                    && cur > cap
                {
                    out.set_volume_pct(cap)?;
                }
                Ok(())
            }
            "mute" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                if let Some(out) = self.active_output() {
                    out.set_mute(*b)?;
                }
                Ok(())
            }
            "balance" => {
                let bal = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected balance percentage"),
                };
                if let Some(out) = self.active_output() {
                    out.set_balance(bal)?;
                }
                Ok(())
            }
            "enabled" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.eq_enabled = *b;
                self.write_eq_if_installed()
            }
            "auto_preamp" => {
                let Value::Bool(b) = v else {
                    bail!("expected boolean");
                };
                self.auto_preamp = *b;
                self.write_eq_if_installed()
            }
            "crossfeed" => {
                let Value::Text(cf) = v else {
                    bail!("expected crossfeed mode");
                };
                if !matches!(cf.as_str(), "off" | "subtle" | "studio" | "mono") {
                    bail!("unknown crossfeed mode '{cf}'");
                }
                self.crossfeed = cf.clone();
                self.write_eq_if_installed()
            }
            "channel_mode" => {
                let Value::Text(cm) = v else {
                    bail!("expected channel mode");
                };
                if !matches!(cm.as_str(), "normal" | "swap_lr") {
                    bail!("unknown channel mode '{cm}'");
                }
                self.channel_mode = cm.clone();
                self.write_eq_if_installed()
            }
            "bass_boost_db" => {
                let db = match v {
                    Value::Float(f) => f.clamp(-6.0, 12.0),
                    Value::Int(n) => (*n as f64).clamp(-6.0, 12.0),
                    _ => bail!("expected dB value"),
                };
                self.bass_boost_db = db;
                self.write_eq_if_installed()
            }
            "treble_trim_db" => {
                let db = match v {
                    Value::Float(f) => f.clamp(-6.0, 6.0),
                    Value::Int(n) => (*n as f64).clamp(-6.0, 6.0),
                    _ => bail!("expected dB value"),
                };
                self.treble_trim_db = db;
                self.write_eq_if_installed()
            }
            "eq_preset" => {
                let Value::Text(p) = v else {
                    bail!("expected preset string");
                };
                match p.as_str() {
                    "oratory1990" => self.config = preset_hd58x_oratory1990(),
                    "sub_bass" => self.config = preset_hd58x_sub_bass(),
                    "gaming" => self.config = preset_hd58x_gaming(),
                    "vocal" => self.config = preset_hd58x_vocal(),
                    "flat" => self.config = EqConfig::default(),
                    "custom" => {}
                    other => bail!("unknown HD 58X preset '{other}'"),
                }
                self.preset = p.clone();
                self.eq_enabled = p != "flat";
                self.write_eq_if_installed()
            }
            "eq" => {
                let Value::Eq(cfg) = v else {
                    bail!("expected EqConfig value");
                };
                self.config = cfg.clone();
                self.preset = "custom".to_owned();
                self.write_eq_if_installed()
            }
            "import_eq" => {
                let path = match v {
                    Value::Text(p) if !p.trim().is_empty() => p.clone(),
                    _ => {
                        let picked = std::thread::spawn(|| {
                            rfd::FileDialog::new()
                                .add_filter("AutoEQ / Equalizer APO", &["txt"])
                                .pick_file()
                        })
                        .join()
                        .map_err(|_| anyhow!("file dialog thread panicked"))?;
                        let Some(pb) = picked else {
                            bail!("import cancelled");
                        };
                        pb.to_string_lossy().into_owned()
                    }
                };
                let text =
                    fs::read_to_string(&path).with_context(|| format!("read EQ file '{path}'"))?;
                self.config = parse_eqapo_config(&text)?;
                self.preset = "custom".to_owned();
                self.eq_enabled = true;
                self.write_eq_if_installed()
            }
            "export_eq" => {
                let picked = std::thread::spawn(|| {
                    rfd::FileDialog::new()
                        .set_file_name("Sennheiser_HD_58X_Jubilee_ParametricEQ.txt")
                        .add_filter("Equalizer APO Text", &["txt"])
                        .save_file()
                })
                .join()
                .map_err(|_| anyhow!("file dialog thread panicked"))?;
                let Some(pb) = picked else {
                    bail!("export cancelled");
                };
                fs::write(&pb, format_eqapo_config(&self.config))
                    .with_context(|| format!("write {}", pb.display()))?;
                Ok(())
            }
            "open_autoeq" => {
                Command::new("cmd")
                    .args(["/C", "start", "", AUTOEQ_URL])
                    .spawn()
                    .context("open autoeq.app")?;
                Ok(())
            }
            "open_configurator" => launch_eqapo_device_selector(),
            "optimize_performance" => {
                if self.config_dir.is_none() {
                    self.config_dir = detect_eqapo_config_dir();
                }
                self.eq_enabled = true;
                self.auto_preamp = true;
                self.crossfeed = "off".to_owned();
                self.channel_mode = "normal".to_owned();
                self.bass_boost_db = 0.0;
                self.treble_trim_db = 0.0;
                self.config = preset_hd58x_oratory1990();
                self.preset = "oratory1990".to_owned();
                self.write_eq_if_installed()
            }
            "download" => {
                Command::new("cmd")
                    .args(["/C", "start", "", EQAPO_URL])
                    .spawn()
                    .context("open Equalizer APO download page")?;
                Ok(())
            }
            other => bail!("unknown HD 58X control '{other}'"),
        }
    }

    fn poll_ids(&self) -> Vec<String> {
        vec!["volume".to_owned(), "mute".to_owned()]
    }
}

pub struct EqApoDriver;

// Safety: COM endpoints in Hd58xDevice are created and used strictly on the manager/CLI thread.
unsafe impl Send for EqApoDriver {}

impl EqApoDriver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for EqApoDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for EqApoDriver {
    fn name(&self) -> &str {
        "hd58x_eq"
    }

    fn state_signature(&mut self, _ctx: &mut ScanCtx<'_>) -> Vec<String> {
        let mut sig = vec![
            detect_eqapo_config_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "missing".to_owned()),
        ];
        for h in enumerate_wasapi_signatures() {
            if !h.is_capture {
                sig.push(h.raw_id);
            }
        }
        sig
    }

    fn scan(&mut self, _ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>> {
        let config_dir = detect_eqapo_config_dir();
        let outputs: Vec<WasapiHandle> = enumerate_wasapi_handles()
            .into_iter()
            .filter(|h| !h.is_capture)
            .collect();

        // Prefer Headphones (Realtek USB Audio) or Speakers (Yeti Nano) as default HD 58X jack.
        let selected_output_name = outputs
            .iter()
            .find(|o| o.friendly_name.to_ascii_lowercase().contains("headphones"))
            .or_else(|| {
                outputs
                    .iter()
                    .find(|o| o.friendly_name.to_ascii_lowercase().contains("yeti"))
            })
            .or_else(|| outputs.first())
            .map(|o| o.friendly_name.clone())
            .unwrap_or_else(|| "Default Output".to_owned());

        let (eq_enabled, crossfeed, channel_mode, preset, config) = if let Some(dir) = &config_dir
        {
            let file = dir.join(INCLUDE_HD58X);
            match fs::read_to_string(&file) {
                Ok(raw) if !raw.trim().is_empty() => {
                    let (cf, ch) = detect_crossfeed_from_file(&raw);
                    match parse_eqapo_config(&raw) {
                        Ok(cfg) => (true, cf, ch, "custom".to_owned(), cfg),
                        Err(_) => (
                            true,
                            cf,
                            ch,
                            "oratory1990".to_owned(),
                            preset_hd58x_oratory1990(),
                        ),
                    }
                }
                _ => (
                    false,
                    "off".to_owned(),
                    "normal".to_owned(),
                    "oratory1990".to_owned(),
                    preset_hd58x_oratory1990(),
                ),
            }
        } else {
            (
                false,
                "off".to_owned(),
                "normal".to_owned(),
                "oratory1990".to_owned(),
                preset_hd58x_oratory1990(),
            )
        };

        let status_text = format!(
            "Routed via {} • {}",
            selected_output_name,
            if config_dir.is_some() {
                "Equalizer APO Active"
            } else {
                "Direct WASAPI (Install EqAPO to enable DSP)"
            }
        );

        vec![Box::new(Hd58xDevice {
            info: DeviceInfo {
                id: "headset:sennheiser-hd58x-jubilee".to_owned(),
                name: "Sennheiser HD 58X Jubilee".to_owned(),
                vendor: "Sennheiser / Drop".to_owned(),
                category: DeviceCategory::Headset,
                vid: None,
                pid: None,
                firmware: Some("150 Ohm Open-Back Dynamic".to_owned()),
                driver: "hd58x_eq".to_owned(),
                connected: !outputs.is_empty(),
                status_text,
                transport: "Analog 3.5mm + WASAPI / Equalizer APO".to_owned(),
                update_url: Some(EQAPO_URL.to_owned()),
                update_label: Some("Equalizer APO DSP Download".to_owned()),
            },
            config_dir,
            outputs,
            selected_output_name,
            eq_enabled,
            auto_preamp: false,
            crossfeed,
            channel_mode,
            bass_boost_db: 0.0,
            treble_trim_db: 0.0,
            volume_cap_pct: 100.0,
            preset,
            config,
        }) as Box<dyn Device>]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eqapo_parse_and_serialize_round_trip() {
        let sample = "\
Preamp: -6.20 dB
Filter 1: ON PK Fc 105.0 Hz Gain 4.50 dB Q 0.700
Filter 2: ON LSC Fc 95.0 Hz Gain 2.00 dB Q 0.710
Filter 3: OFF HSC Fc 8000.0 Hz Gain -1.50 dB Q 0.700
";
        let parsed = parse_eqapo_config(sample).expect("parse sample EqAPO config");
        assert!((parsed.preamp_db - (-6.2)).abs() < 1e-6);
        assert_eq!(parsed.filters.len(), 3);
        assert_eq!(parsed.filters[0].kind, "PK");
        assert!(parsed.filters[0].enabled);
        assert!(!parsed.filters[2].enabled);

        let serialized = format_eqapo_config(&parsed);
        let reparsed = parse_eqapo_config(&serialized).expect("reparse serialized EqAPO config");
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn eqapo_lpq_and_notch_filters_round_trip() {
        let sample = "\
Preamp: -1.50 dB
Filter 1: ON LPQ Fc 12000.0 Hz Q 0.707
Filter 2: ON NO Fc 60.0 Hz Q 10.000
";
        let parsed = parse_eqapo_config(sample).expect("parse LPQ/NO");
        assert_eq!(parsed.filters.len(), 2);
        assert_eq!(parsed.filters[0].kind, "LPQ");
        assert_eq!(parsed.filters[1].kind, "NO");
        let serialized = format_eqapo_config(&parsed);
        let reparsed = parse_eqapo_config(&serialized).expect("reparse LPQ/NO");
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn oratory1990_hd58x_preset_has_10_bands() {
        let p = preset_hd58x_oratory1990();
        assert_eq!(p.filters.len(), 10);
        assert!((p.preamp_db - (-6.5)).abs() < 1e-6);
    }
}
