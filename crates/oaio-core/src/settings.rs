use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use oaio_plugin_api::Value;
use serde::{Deserialize, Serialize};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

const RUN_REG_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "OpenAIO";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AutoProfileRule {
    pub enabled: bool,
    /// Case-insensitive executable file name, e.g. `"ForzaHorizon5.exe"`.
    pub exe_name: String,
    pub profile_name: String,
}

impl Default for AutoProfileRule {
    fn default() -> Self {
        Self {
            enabled: true,
            exe_name: String::new(),
            profile_name: "Default".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AutoClickerSettings {
    pub cps: f64,
    /// `"left"`, `"right"`, `"middle"`, `"double_left"`, or `"key"`.
    pub button: String,
    /// Virtual-Key code pressed when `button == "key"` (default `0x20` = Space).
    pub target_key_vk: u16,
    /// `"toggle"` or `"hold"`.
    pub mode: String,
    /// Global trigger Virtual-Key code (default `0x75` = F6).
    pub hotkey_vk: u16,
    /// Adds +/-`jitter_pct`% natural interval variation while preserving average CPS.
    pub humanize_jitter: bool,
    pub jitter_pct: f64,
    /// Explicit press hold duration in ms (`0` = automatic based on click interval).
    pub hold_duration_ms: u64,
    /// Countdown delay in seconds before clicking begins (`0.0` = immediate).
    pub start_delay_secs: f64,
    /// Automatically stops clicking if cursor enters any screen corner.
    pub corner_safe_stop: bool,
    /// Stop automatically after `max_clicks` clicks in a run.
    pub limit_enabled: bool,
    pub max_clicks: u64,
    /// Stop automatically after `max_duration_secs` active clicking time.
    pub time_limit_enabled: bool,
    pub max_duration_secs: f64,
    /// Move cursor to `(fixed_x, fixed_y)` before clicking instead of current cursor pos.
    pub fixed_position: bool,
    pub fixed_x: i32,
    pub fixed_y: i32,
}

impl Default for AutoClickerSettings {
    fn default() -> Self {
        Self {
            cps: 20.0,
            button: "left".to_owned(),
            target_key_vk: 0x20, // Space
            mode: "toggle".to_owned(),
            hotkey_vk: 0x75, // F6
            humanize_jitter: false,
            jitter_pct: 15.0,
            hold_duration_ms: 0,
            start_delay_secs: 0.0,
            corner_safe_stop: true,
            limit_enabled: false,
            max_clicks: 1000,
            time_limit_enabled: false,
            max_duration_secs: 60.0,
            fixed_position: false,
            fixed_x: 0,
            fixed_y: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub apply_on_connect: bool,
    pub auto_check_updates: bool,
    pub auto_update_internal_drivers: bool,
    pub start_with_windows: bool,
    pub start_minimized: bool,
    pub enable_tray_icon: bool,
    pub close_to_tray: bool,
    pub minimize_to_tray: bool,
    pub low_footprint_mode: bool,
    pub confirm_changes: bool,
    pub theme_preset: String,
    pub ui_scale_pct: u32,
    pub compact_ui: bool,
    pub show_standby_devices: bool,
    pub show_sidebar_badges: bool,
    pub show_inline_current_tags: bool,
    pub poll_interval_secs: u32,
    pub meter_fps: u32,
    pub background_latency_probes: bool,
    pub auto_trim_mins: u32,
    pub auto_profile_enabled: bool,
    pub fallback_profile: String,
    pub auto_profile_rules: Vec<AutoProfileRule>,
    pub active_profile: String,
    pub autoclicker: AutoClickerSettings,
    /// Per-device persisted control values, keyed by `device_id -> control_id -> Value`.
    pub devices: HashMap<String, HashMap<String, Value>>,
    /// Saved named multi-device profiles (`profile_name -> device_id -> control_id -> Value`).
    pub profiles: BTreeMap<String, HashMap<String, HashMap<String, Value>>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            apply_on_connect: true,
            auto_check_updates: true,
            auto_update_internal_drivers: true,
            start_with_windows: false,
            start_minimized: false,
            enable_tray_icon: true,
            close_to_tray: false,
            minimize_to_tray: false,
            low_footprint_mode: true,
            confirm_changes: true,
            theme_preset: "midnight_blue".to_owned(),
            ui_scale_pct: 100,
            compact_ui: false,
            show_standby_devices: true,
            show_sidebar_badges: true,
            show_inline_current_tags: true,
            poll_interval_secs: 30,
            meter_fps: 20,
            background_latency_probes: true,
            auto_trim_mins: 5,
            auto_profile_enabled: false,
            fallback_profile: "Default".to_owned(),
            auto_profile_rules: Vec::new(),
            active_profile: "Default".to_owned(),
            autoclicker: AutoClickerSettings::default(),
            devices: HashMap::new(),
            profiles: BTreeMap::new(),
        }
    }
}

impl Settings {
    /// Returns `%APPDATA%\OpenAIO`.
    pub fn config_dir() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("OpenAIO")
    }

    /// Returns `%APPDATA%\OpenAIO\settings.toml`.
    pub fn path() -> PathBuf {
        Self::config_dir().join("settings.toml")
    }

    /// Returns `%APPDATA%\OpenAIO\plugins`.
    pub fn user_plugins_dir() -> PathBuf {
        Self::config_dir().join("plugins")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => match toml::from_str::<Settings>(&raw) {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("Failed to parse settings at {}: {e}", path.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create settings directory {}", parent.display()))?;
        }
        let encoded = toml::to_string(self).context("serialize settings to TOML")?;
        fs::write(path, encoded)
            .with_context(|| format!("write settings to {}", path.display()))?;
        Ok(())
    }

    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string(self).context("serialize settings to TOML")
    }

    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let mut s: Self = toml::from_str(raw).context("parse settings TOML")?;
        if s.active_profile.trim().is_empty() {
            s.active_profile = "Default".to_owned();
        }
        Ok(s)
    }

    pub fn set_control_value(&mut self, device_id: &str, control_id: &str, value: Value) {
        self.devices
            .entry(device_id.to_owned())
            .or_default()
            .insert(control_id.to_owned(), value);
    }

    pub fn get_control_value(&self, device_id: &str, control_id: &str) -> Option<&Value> {
        self.devices
            .get(device_id)
            .and_then(|map| map.get(control_id))
    }

    pub fn profile_names(&self) -> Vec<String> {
        let mut names = vec!["Default".to_owned()];
        for k in self.profiles.keys() {
            if k != "Default" {
                names.push(k.clone());
            }
        }
        names
    }

    pub fn save_current_to_profile(&mut self, name: &str) {
        let clean = name.trim();
        if clean.is_empty() {
            return;
        }
        self.profiles
            .insert(clean.to_owned(), self.devices.clone());
        self.active_profile = clean.to_owned();
    }

    pub fn activate_profile(
        &mut self,
        name: &str,
    ) -> Option<HashMap<String, HashMap<String, Value>>> {
        let loaded = self.profiles.get(name)?.clone();
        self.devices = loaded.clone();
        self.active_profile = name.to_owned();
        Some(loaded)
    }

    pub fn delete_profile(&mut self, name: &str) -> bool {
        if name == "Default" {
            return false;
        }
        let removed = self.profiles.remove(name).is_some();
        if removed && self.active_profile == name {
            self.active_profile = "Default".to_owned();
        }
        removed
    }

    /// Resets UI, polling, tray, and auto-profile preferences while keeping saved device configs & profiles.
    pub fn reset_preferences_keep_profiles(&mut self) {
        let keep = Self::default();
        self.apply_on_connect = keep.apply_on_connect;
        self.auto_check_updates = keep.auto_check_updates;
        self.auto_update_internal_drivers = keep.auto_update_internal_drivers;
        self.start_minimized = keep.start_minimized;
        self.enable_tray_icon = keep.enable_tray_icon;
        self.close_to_tray = keep.close_to_tray;
        self.minimize_to_tray = keep.minimize_to_tray;
        self.low_footprint_mode = keep.low_footprint_mode;
        self.confirm_changes = keep.confirm_changes;
        self.theme_preset = keep.theme_preset;
        self.ui_scale_pct = keep.ui_scale_pct;
        self.compact_ui = keep.compact_ui;
        self.show_standby_devices = keep.show_standby_devices;
        self.show_sidebar_badges = keep.show_sidebar_badges;
        self.show_inline_current_tags = keep.show_inline_current_tags;
        self.poll_interval_secs = keep.poll_interval_secs;
        self.meter_fps = keep.meter_fps;
        self.background_latency_probes = keep.background_latency_probes;
        self.auto_trim_mins = keep.auto_trim_mins;
    }
}

/// Enable or disable running OpenAIO at Windows sign-in via HKCU Run registry key.
pub fn set_start_with_windows(enabled: bool, exe_path: &Path) -> Result<()> {
    set_start_with_windows_args(enabled, exe_path, false)
}

/// Enable or disable running OpenAIO at Windows sign-in, optionally passing `--minimized`.
pub fn set_start_with_windows_args(
    enabled: bool,
    exe_path: &Path,
    start_minimized: bool,
) -> Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(RUN_REG_PATH)
        .context("open HKCU Run registry key")?;
    if enabled {
        let cmd_val = if start_minimized {
            format!("\"{}\" --minimized", exe_path.display())
        } else {
            format!("\"{}\"", exe_path.display())
        };
        key.set_value(RUN_VALUE_NAME, &cmd_val)
            .context("write OpenAIO autostart registry value")?;
    } else {
        match key.delete_value(RUN_VALUE_NAME) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("delete OpenAIO autostart registry value"),
        }
    }
    Ok(())
}

pub fn is_start_with_windows_enabled() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey_with_flags(RUN_REG_PATH, KEY_READ) else {
        return false;
    };
    key.get_value::<String, _>(RUN_VALUE_NAME).is_ok()
}

pub fn is_start_minimized_enabled() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey_with_flags(RUN_REG_PATH, KEY_READ) else {
        return false;
    };
    key.get_value::<String, _>(RUN_VALUE_NAME)
        .is_ok_and(|s| s.to_ascii_lowercase().contains("--minimized"))
}

/// Ensures write access check isn't missed when checking registry key availability.
#[allow(dead_code)]
fn _check_write_flag() -> u32 {
    KEY_WRITE
}
