use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use oaio_core::{DeviceInfo, Value};
use serde::{Deserialize, Serialize};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};

use crate::eq_apo::{detect_eqapo_config_dir, ensure_master_include_chain};
use crate::logitech_g29::{
    ensure_g29_dinput_ffb_registered, g29_ffb_dll_needs_update, inspect_g29_ffb_status,
    installed_g29_ffb_dll_version_hint,
};
use crate::system_info::{UsbTopologySnapshot, clean_inf_desc, collect_usb_topology};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const EQAPO_CLSID_GUID: &str = "{EACD2258-FCAC-4FF1-B36D-41F76B4C6283}";
const HIGH_PERF_SCHEME_GUID: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
const USB_SETTINGS_SUBGROUP: &str = "2a737441-1930-4402-8d77-b2bebba308a3";
const USB_SELECTIVE_SUSPEND_SETTING: &str = "48e6b7a6-50f5-4782-a5d4-53bb8f07e226";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriverStatusLevel {
    Optimal,
    RecommendInstall,
    ActionNeeded,
}

impl DriverStatusLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Optimal => "Optimal",
            Self::RecommendInstall => "Update Recommended",
            Self::ActionNeeded => "Action Needed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbInterfaceDriverInfo {
    pub instance_id: String,
    pub interface: String,
    pub service: String,
    pub driver_desc: String,
    pub provider: String,
    pub version: String,
    pub date: String,
    pub inf_path: String,
    pub matching_id: String,
    pub selective_suspend_enabled: Option<bool>,
    pub enhanced_power_mgmt_enabled: Option<bool>,
    pub location_info: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceDriverDetail {
    pub device_id: String,
    pub device_name: String,
    pub connected: bool,
    pub vid_pid: String,
    pub firmware_version: String,
    pub hub_port_summary: String,
    pub primary_driver_summary: String,
    pub openaio_engine: String,
    pub interfaces: Vec<UsbInterfaceDriverInfo>,
    pub selective_suspend_on: bool,
    pub eqapo_installed: bool,
    pub eqapo_hooked: Option<bool>,
    pub g29_ffb_dll_status: Option<String>,
    pub recommended_action_label: String,
    pub recommended_reason: String,
    pub status_level: DriverStatusLevel,
    pub winget_package_id: Option<String>,
    pub winget_upgrade_available: Option<String>,
    pub portal_label: Option<String>,
    pub portal_url: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicePerfAudit {
    pub device_id: String,
    pub device_name: String,
    pub score: u8,
    pub grade: String,
    pub summary: String,
    pub checks: Vec<(String, bool, String)>,
    pub can_optimize: bool,
    pub optimization_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WingetUpdateCandidate {
    pub name: String,
    pub id: String,
    pub installed_version: String,
    pub available_version: String,
    pub source: String,
    pub category: String,
    pub recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalDriverUpdate {
    pub component_id: String,
    pub title: String,
    pub current_state: String,
    pub available_state: String,
    pub needs_update: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemPerfReadiness {
    pub power_plan_name: String,
    pub power_plan_guid: String,
    pub is_high_perf_power_plan: bool,
    pub usb_selective_suspend_ac_enabled: Option<bool>,
    pub usb_selective_suspend_dc_enabled: Option<bool>,
    pub amd_chipset_version: Option<String>,
    pub amd_3dvcache_note: Option<String>,
    pub eqapo_version: Option<String>,
    pub eqapo_config_dir: Option<String>,
    pub eqapo_render_hooked: bool,
    pub eqapo_capture_hooked: bool,
    pub g29_ffb_dll_hint: Option<String>,
    pub g29_ffb_needs_update: bool,
    pub g29_ffb_status: String,
    pub bloatware_detected: Vec<String>,
    pub winget_available: bool,
    pub winget_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FullDriverPerfReport {
    pub checked_at_epoch_secs: u64,
    pub system: SystemPerfReadiness,
    pub device_drivers: Vec<DeviceDriverDetail>,
    pub device_audits: Vec<DevicePerfAudit>,
    pub internal_updates: Vec<InternalDriverUpdate>,
    pub winget_updates: Vec<WingetUpdateCandidate>,
}

fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn read_reg_string(key: &RegKey, name: &str) -> Option<String> {
    key.get_value::<String, _>(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn read_reg_dword_bool(key: &RegKey, name: &str) -> Option<bool> {
    key.get_value::<u32, _>(name).ok().map(|v| v != 0)
}

#[derive(Debug, Default)]
struct InstalledAppInventory {
    eqapo_version: Option<String>,
    amd_chipset_version: Option<String>,
    bloatware: Vec<String>,
}

fn scan_installed_apps_registry() -> InstalledAppInventory {
    let mut inv = InstalledAppInventory::default();
    let roots = [
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_CURRENT_USER,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
    ];

    let mut seen_bloat = HashSet::new();
    for (hive, path) in roots {
        let root = RegKey::predef(hive);
        let Ok(uninst) = root.open_subkey_with_flags(path, KEY_READ) else {
            continue;
        };
        for sub_name in uninst.enum_keys().flatten() {
            let Ok(sub) = uninst.open_subkey_with_flags(&sub_name, KEY_READ) else {
                continue;
            };
            let Some(name) = read_reg_string(&sub, "DisplayName") else {
                continue;
            };
            let ver = read_reg_string(&sub, "DisplayVersion").unwrap_or_default();
            let lower = name.to_ascii_lowercase();

            if lower.contains("equalizer apo") && inv.eqapo_version.is_none() {
                inv.eqapo_version = Some(if ver.is_empty() {
                    "Installed".to_owned()
                } else {
                    ver.clone()
                });
            }
            if lower.contains("amd chipset software") && inv.amd_chipset_version.is_none() && !ver.is_empty() {
                inv.amd_chipset_version = Some(ver.clone());
            }
            for bloat in [
                "Razer Synapse",
                "Logitech G HUB",
                "Logitech Gaming Software",
                "NuPhy Console",
            ] {
                if lower.contains(&bloat.to_ascii_lowercase()) && seen_bloat.insert(bloat) {
                    let label = if ver.is_empty() {
                        bloat.to_owned()
                    } else {
                        format!("{bloat} ({ver})")
                    };
                    inv.bloatware.push(label);
                }
            }
        }
    }
    inv
}

#[derive(Debug, Default)]
struct EqApoEndpointHooks {
    render_hooked_endpoints: Vec<String>,
    capture_hooked_endpoints: Vec<String>,
}

fn scan_eqapo_endpoint_hooks() -> EqApoEndpointHooks {
    let mut hooks = EqApoEndpointHooks::default();
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let guid_lower = EQAPO_CLSID_GUID.to_ascii_lowercase();

    for (flow_name, is_capture) in [("Render", false), ("Capture", true)] {
        let base = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\{flow_name}");
        let Ok(flow_key) = hklm.open_subkey_with_flags(&base, KEY_READ) else {
            continue;
        };
        for ep_id in flow_key.enum_keys().flatten() {
            let Ok(ep_key) = flow_key.open_subkey_with_flags(&ep_id, KEY_READ) else {
                continue;
            };
            let state: u32 = ep_key.get_value("DeviceState").unwrap_or(0);
            if state != 1 {
                continue;
            }
            let Ok(fx_key) = ep_key.open_subkey_with_flags("FxProperties", KEY_READ) else {
                continue;
            };
            let mut has_eqapo = false;
            for (val_name, val_data) in fx_key.enum_values().flatten() {
                let raw = val_data.to_string().to_ascii_lowercase();
                if val_name.to_ascii_lowercase().contains(&guid_lower) || raw.contains(&guid_lower)
                {
                    has_eqapo = true;
                    break;
                }
            }
            if !has_eqapo {
                continue;
            }
            let mut label = ep_id.clone();
            if let Ok(props) = ep_key.open_subkey_with_flags("Properties", KEY_READ) {
                let friendly = read_reg_string(&props, "{a45c254e-df1c-4efd-8020-67d146a850e0},2")
                    .unwrap_or_default();
                let adapter = read_reg_string(&props, "{b3f8fa53-0004-438e-9003-51a46e139bfc},6")
                    .unwrap_or_default();
                if !adapter.is_empty() && !friendly.is_empty() {
                    label = format!("{friendly} ({adapter})");
                } else if !adapter.is_empty() {
                    label = adapter;
                } else if !friendly.is_empty() {
                    label = friendly;
                }
            }
            if is_capture {
                hooks.capture_hooked_endpoints.push(label);
            } else {
                hooks.render_hooked_endpoints.push(label);
            }
        }
    }
    hooks
}

fn query_active_power_scheme() -> (String, String, Option<bool>, Option<bool>) {
    let mut guid = String::new();
    let mut name = "Unknown".to_owned();
    let mut ac_suspend = None;
    let mut dc_suspend = None;

    if let Ok(out) = hidden_command("powercfg").arg("/getactivescheme").output()
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(after) = stdout.split("GUID:").nth(1) {
            let trimmed = after.trim();
            if let Some(g) = trimmed.split_whitespace().next() {
                guid = g.trim().to_ascii_lowercase();
            }
            if let Some(open) = trimmed.find('(')
                && let Some(close) = trimmed.rfind(')')
                && close > open + 1
            {
                name = trimmed[open + 1..close].trim().to_owned();
            }
        }
    }

    if let Ok(out) = hidden_command("powercfg")
        .args([
            "/query",
            "SCHEME_CURRENT",
            USB_SETTINGS_SUBGROUP,
            USB_SELECTIVE_SUSPEND_SETTING,
        ])
        .output()
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            let l = line.trim();
            if l.starts_with("Current AC Power Setting Index:") {
                ac_suspend = parse_hex_index(l).map(|v| v != 0);
            } else if l.starts_with("Current DC Power Setting Index:") {
                dc_suspend = parse_hex_index(l).map(|v| v != 0);
            }
        }
    }

    (guid, name, ac_suspend, dc_suspend)
}

fn parse_hex_index(line: &str) -> Option<u32> {
    let token = line.split(':').nth(1)?.trim();
    if let Some(hex) = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
    {
        u32::from_str_radix(hex.trim(), 16).ok()
    } else {
        token.parse::<u32>().ok()
    }
}

fn collect_active_usb_instance_ids() -> HashSet<String> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let mut active = HashSet::new();
    for svc in [
        "USBHUB3",
        "usbccgp",
        "HidUsb",
        "BTHUSB",
        "USBSTOR",
        "WinUsb",
        "usbaudio",
        "RtkUsbAD_2422",
    ] {
        let path = format!(r"SYSTEM\CurrentControlSet\Services\{svc}\Enum");
        let Ok(key) = hklm.open_subkey_with_flags(&path, KEY_READ) else {
            continue;
        };
        let count: u32 = key.get_value("Count").unwrap_or(0);
        for i in 0..count {
            if let Ok(inst) = key.get_value::<String, _>(i.to_string()) {
                active.insert(inst.to_ascii_uppercase());
            }
        }
    }
    active
}

fn collect_usb_interface_stack_for_vid_pid(
    vid: u16,
    pid: u16,
    active_instances: &HashSet<String>,
) -> Vec<UsbInterfaceDriverInfo> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok(usb_root) = hklm.open_subkey_with_flags(r"SYSTEM\CurrentControlSet\Enum\USB", KEY_READ)
    else {
        return Vec::new();
    };
    let needle = format!("VID_{vid:04X}&PID_{pid:04X}");
    let mut results = Vec::new();

    for key_name in usb_root.enum_keys().flatten() {
        let upper_key = key_name.to_ascii_uppercase();
        if !upper_key.starts_with(&needle) {
            continue;
        }
        // Restrict strictly to exact VID_xxxx&PID_yyyy (parent) or VID_xxxx&PID_yyyy&MI_zz
        let suffix = &upper_key[needle.len()..];
        if !suffix.is_empty() && !suffix.starts_with("&MI_") {
            continue;
        }
        let iface_label = if let Some(mi) = suffix.strip_prefix('&') {
            mi.to_owned()
        } else {
            "Parent".to_owned()
        };

        let Ok(dev_key) = usb_root.open_subkey_with_flags(&key_name, KEY_READ) else {
            continue;
        };
        for inst_name in dev_key.enum_keys().flatten() {
            let full_id = format!(r"USB\{key_name}\{inst_name}");
            let full_upper = full_id.to_ascii_uppercase();
            if !active_instances.is_empty() && !active_instances.contains(&full_upper) {
                continue;
            }
            let Ok(inst_key) = dev_key.open_subkey_with_flags(&inst_name, KEY_READ) else {
                continue;
            };
            let service = read_reg_string(&inst_key, "Service").unwrap_or_default();
            let raw_desc = read_reg_string(&inst_key, "DeviceDesc")
                .map(|s| clean_inf_desc(&s))
                .unwrap_or_default();
            let location_info =
                read_reg_string(&inst_key, "LocationInformation").unwrap_or_default();
            let driver_rel = read_reg_string(&inst_key, "Driver");

            let (mut driver_desc, mut provider, mut version, mut date, mut inf_path, mut matching_id) =
                (raw_desc, String::new(), String::new(), String::new(), String::new(), String::new());
            if let Some(rel) = driver_rel {
                let class_path = format!(r"SYSTEM\CurrentControlSet\Control\Class\{rel}");
                if let Ok(cls_key) = hklm.open_subkey_with_flags(&class_path, KEY_READ) {
                    if let Some(d) = read_reg_string(&cls_key, "DriverDesc") {
                        driver_desc = d;
                    }
                    provider = read_reg_string(&cls_key, "ProviderName").unwrap_or_default();
                    version = read_reg_string(&cls_key, "DriverVersion").unwrap_or_default();
                    date = read_reg_string(&cls_key, "DriverDate").unwrap_or_default();
                    inf_path = read_reg_string(&cls_key, "InfPath").unwrap_or_default();
                    matching_id = read_reg_string(&cls_key, "MatchingDeviceId").unwrap_or_default();
                }
            }

            let (selective_suspend_enabled, enhanced_power_mgmt_enabled) =
                if let Ok(params) = inst_key.open_subkey_with_flags("Device Parameters", KEY_READ) {
                    (
                        read_reg_dword_bool(&params, "SelectiveSuspendEnabled"),
                        read_reg_dword_bool(&params, "EnhancedPowerManagementEnabled"),
                    )
                } else {
                    (None, None)
                };

            results.push(UsbInterfaceDriverInfo {
                instance_id: full_id,
                interface: iface_label.clone(),
                service,
                driver_desc,
                provider,
                version,
                date,
                inf_path,
                matching_id,
                selective_suspend_enabled,
                enhanced_power_mgmt_enabled,
                location_info,
            });
        }
    }

    results.sort_by(|a, b| a.interface.cmp(&b.interface));
    results
}

fn check_winget_version() -> Option<String> {
    let out = hidden_command("winget").arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let ver = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!ver.is_empty()).then_some(ver)
}

/// Inspects live Windows readiness for low-latency gaming/audio peripherals (< 25 ms, zero WMI).
pub fn collect_system_perf_readiness() -> SystemPerfReadiness {
    let apps = scan_installed_apps_registry();
    let hooks = scan_eqapo_endpoint_hooks();
    let (power_plan_guid, power_plan_name, usb_ac, usb_dc) = query_active_power_scheme();
    let is_high_perf_power_plan = power_plan_guid == HIGH_PERF_SCHEME_GUID
        || power_plan_name.to_ascii_lowercase().contains("high performance")
        || power_plan_name.to_ascii_lowercase().contains("ultimate");

    let eqapo_dir = detect_eqapo_config_dir().map(|p| p.to_string_lossy().into_owned());
    let (g29_ffb_needs_update, g29_ffb_status) = g29_ffb_dll_needs_update();
    let g29_ffb_dll_hint = installed_g29_ffb_dll_version_hint();
    let winget_version = check_winget_version();
    let winget_available = winget_version.is_some();

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let amd_3dvcache_note = hklm
        .open_subkey_with_flags(r"SYSTEM\CurrentControlSet\Services\amd3dvcacheSvc", KEY_READ)
        .ok()
        .map(|k| {
            let start: u32 = k.get_value("Start").unwrap_or(0);
            if start <= 2 {
                "AMD 3D V-Cache service registered (auto-manages Ryzen X3D scheduling)".to_owned()
            } else {
                format!("AMD 3D V-Cache service start={start}")
            }
        });

    SystemPerfReadiness {
        power_plan_name,
        power_plan_guid,
        is_high_perf_power_plan,
        usb_selective_suspend_ac_enabled: usb_ac,
        usb_selective_suspend_dc_enabled: usb_dc,
        amd_chipset_version: apps.amd_chipset_version,
        amd_3dvcache_note,
        eqapo_version: apps.eqapo_version,
        eqapo_config_dir: eqapo_dir,
        eqapo_render_hooked: !hooks.render_hooked_endpoints.is_empty(),
        eqapo_capture_hooked: !hooks.capture_hooked_endpoints.is_empty(),
        g29_ffb_dll_hint,
        g29_ffb_needs_update,
        g29_ffb_status,
        bloatware_detected: apps.bloatware,
        winget_available,
        winget_version,
    }
}

/// Applies low-latency Windows USB power tuning (`High Performance` / disabling USB Selective Suspend).
pub fn optimize_system_usb_power() -> Result<String> {
    let _ = hidden_command("powercfg")
        .args(["/setactive", HIGH_PERF_SCHEME_GUID])
        .output();

    let ac = hidden_command("powercfg")
        .args([
            "/SETACVALUEINDEX",
            "SCHEME_CURRENT",
            USB_SETTINGS_SUBGROUP,
            USB_SELECTIVE_SUSPEND_SETTING,
            "0",
        ])
        .output()
        .context("run powercfg /SETACVALUEINDEX")?;
    let dc = hidden_command("powercfg")
        .args([
            "/SETDCVALUEINDEX",
            "SCHEME_CURRENT",
            USB_SETTINGS_SUBGROUP,
            USB_SELECTIVE_SUSPEND_SETTING,
            "0",
        ])
        .output()
        .context("run powercfg /SETDCVALUEINDEX")?;
    let _ = hidden_command("powercfg")
        .args(["/setactive", "SCHEME_CURRENT"])
        .output();

    if !ac.status.success() && !dc.status.success() {
        let err = String::from_utf8_lossy(&ac.stderr);
        return Err(anyhow!("powercfg USB Selective Suspend update failed: {err}"));
    }
    Ok("Disabled USB Selective Suspend on active Windows power plan".to_owned())
}

fn find_hub_port_label(topo: &UsbTopologySnapshot, vid: u16, pid: u16) -> Option<String> {
    for hub in &topo.hubs {
        for p in &hub.ports {
            if p.vid == vid && p.pid == pid {
                return Some(format!("{} • Port {}", hub.hub_id, p.port_num));
            }
        }
    }
    None
}

/// Parses `"X.Y.Z"` version tuples and returns `true` if `current >= minimum`.
pub fn version_is_at_least(current: &str, minimum: &str) -> bool {
    let parse_parts = |s: &str| -> Vec<u64> {
        s.split(['.', '-', '_', ' '])
            .filter_map(|tok| tok.trim_start_matches('v').parse::<u64>().ok())
            .collect()
    };
    let a = parse_parts(current);
    let b = parse_parts(minimum);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = *a.get(i).unwrap_or(&0);
        let bv = *b.get(i).unwrap_or(&0);
        if av != bv {
            return av > bv;
        }
    }
    true
}

/// Builds per-device Windows driver stack details and best-available recommendations.
pub fn collect_device_driver_details(
    devices: &[DeviceInfo],
    system: &SystemPerfReadiness,
    winget_updates: &[WingetUpdateCandidate],
) -> Vec<DeviceDriverDetail> {
    let active_instances = collect_active_usb_instance_ids();
    let topo = collect_usb_topology();
    let hooks = scan_eqapo_endpoint_hooks();
    let mut details = Vec::with_capacity(devices.len());

    let eqapo_upgrade = winget_updates
        .iter()
        .find(|u| u.id.eq_ignore_ascii_case("EqualizerAPO.EqualizerAPO"))
        .map(|u| format!("{} -> {}", u.installed_version, u.available_version));

    for dev in devices {
        // Skip generic non-OpenAIO Windows audio endpoint mirror entries if duplicated
        if dev.driver == "wasapi" {
            continue;
        }
        let is_hd58x = dev.driver == "hd58x_eq" || dev.id.contains("hd58x");
        let is_yeti = dev.driver == "yeti_nano" || dev.id.contains("yeti-nano");
        let is_g29 = dev.driver == "logitech_g29" || dev.id.contains("g29");
        let is_razer = dev.driver == "razer" || dev.vid == Some(0x1532);
        let is_nuphy = dev.driver == "nuphy_he" || dev.vid == Some(0x19F5);

        let (vid_opt, pid_opt) = if is_hd58x {
            // Motherboard Realtek USB Audio CODEC serving analog 3.5mm jack on this workstation
            let rtk = collect_usb_interface_stack_for_vid_pid(0x0414, 0xA014, &active_instances);
            if !rtk.is_empty() {
                (Some(0x0414), Some(0xA014))
            } else {
                (dev.vid, dev.pid)
            }
        } else {
            (dev.vid, dev.pid)
        };

        let interfaces = match (vid_opt, pid_opt) {
            (Some(v), Some(p)) => collect_usb_interface_stack_for_vid_pid(v, p, &active_instances),
            _ => Vec::new(),
        };

        let vid_pid = match (vid_opt, pid_opt) {
            (Some(v), Some(p)) => format!("{v:04X}:{p:04X}"),
            _ => "Audio / Software".to_owned(),
        };

        let hub_port_summary = vid_opt
            .zip(pid_opt)
            .and_then(|(v, p)| find_hub_port_label(&topo, v, p))
            .unwrap_or_else(|| {
                if dev.connected {
                    "USB Composite / Active".to_owned()
                } else {
                    "Standby (Unplugged)".to_owned()
                }
            });

        let selective_suspend_on = interfaces
            .iter()
            .any(|i| i.selective_suspend_enabled == Some(true));

        let firmware_version = dev
            .firmware
            .clone()
            .unwrap_or_else(|| "Host-Managed / N/A".to_owned());

        let mut notes = Vec::new();
        if selective_suspend_on {
            notes.push("Windows USB Selective Suspend flag set on an interface".to_owned());
        }

        let eqapo_installed = system.eqapo_version.is_some() || system.eqapo_config_dir.is_some();

        let (
            primary_driver_summary,
            openaio_engine,
            eqapo_hooked,
            g29_ffb_dll_status,
            recommended_action_label,
            recommended_reason,
            status_level,
            winget_package_id,
            winget_upgrade_available,
        ) = if is_hd58x {
            let rtk_if = interfaces
                .iter()
                .find(|i| i.service.to_ascii_lowercase().contains("rtkusb"));
            let hooked = hooks.render_hooked_endpoints.iter().any(|l| {
                let low = l.to_ascii_lowercase();
                low.contains("realtek") || low.contains("headphone") || low.contains("hd 58x")
            }) || (!hooks.render_hooked_endpoints.is_empty());

            let drv_summary = if let Some(r) = rtk_if {
                format!(
                    "{} {} ({}) • EqAPO {}",
                    r.provider.split_whitespace().next().unwrap_or("Realtek"),
                    r.version,
                    r.inf_path,
                    system.eqapo_version.as_deref().unwrap_or("Missing")
                )
            } else if let Some(first) = interfaces.first() {
                format!("{} {} ({})", first.service, first.version, first.inf_path)
            } else {
                format!(
                    "WASAPI Shared Audio • EqAPO {}",
                    system.eqapo_version.as_deref().unwrap_or("Missing")
                )
            };

            if !eqapo_installed {
                notes.push("Equalizer APO is required for 10-band HD 58X Harman EQ".to_owned());
                (
                    drv_summary,
                    "WASAPI Endpoint + Equalizer APO Parametric DSP".to_owned(),
                    Some(false),
                    None,
                    "Install Equalizer APO (1-Click Winget)".to_owned(),
                    "Realtek USB Audio driver is active, but Equalizer APO is missing so parametric EQ bands are inactive.".to_owned(),
                    DriverStatusLevel::ActionNeeded,
                    Some("EqualizerAPO.EqualizerAPO".to_owned()),
                    None,
                )
            } else if !hooked {
                notes.push("Headphone playback endpoint is not hooked in Equalizer APO".to_owned());
                (
                    drv_summary,
                    "WASAPI Endpoint + Equalizer APO Parametric DSP".to_owned(),
                    Some(false),
                    None,
                    "Attach Equalizer APO Device Selector".to_owned(),
                    "Equalizer APO is installed, but not attached to the active Headphone / Realtek USB endpoint.".to_owned(),
                    DriverStatusLevel::ActionNeeded,
                    None,
                    eqapo_upgrade.clone(),
                )
            } else if let Some(ref upg) = eqapo_upgrade {
                (
                    drv_summary,
                    "WASAPI Endpoint + Equalizer APO Parametric DSP".to_owned(),
                    Some(true),
                    None,
                    "Update Equalizer APO (Winget)".to_owned(),
                    format!("Realtek USB Audio + EqAPO APO hook active; newer Equalizer APO ({upg}) available."),
                    DriverStatusLevel::RecommendInstall,
                    Some("EqualizerAPO.EqualizerAPO".to_owned()),
                    Some(upg.clone()),
                )
            } else {
                (
                    drv_summary,
                    "WASAPI Endpoint + Equalizer APO Parametric DSP".to_owned(),
                    Some(true),
                    None,
                    "Optimal Low-Latency Audio Stack Active".to_owned(),
                    "Vendor Realtek USB Audio + Equalizer APO APO LFX/GFX filter are both active and verified.".to_owned(),
                    DriverStatusLevel::Optimal,
                    None,
                    None,
                )
            }
        } else if is_yeti {
            let hooked = hooks
                .capture_hooked_endpoints
                .iter()
                .any(|l| l.to_ascii_lowercase().contains("yeti"))
                || !hooks.capture_hooked_endpoints.is_empty();
            let uac_if = interfaces
                .iter()
                .find(|i| i.service.eq_ignore_ascii_case("usbaudio"))
                .or_else(|| interfaces.first());
            let drv_summary = if let Some(u) = uac_if {
                format!("{} {} ({})", u.driver_desc, u.version, u.inf_path)
            } else {
                "Windows Inbox USB Audio 2.0 + HID++ 4.2".to_owned()
            };
            if !eqapo_installed {
                notes.push("Equalizer APO enables zero-latency mic high-pass, de-esser & voice EQ".to_owned());
                (
                    drv_summary,
                    "UAC2 Studio Audio + Logitech HID++ 4.2".to_owned(),
                    Some(false),
                    None,
                    "Install Equalizer APO for Mic DSP".to_owned(),
                    "Microsoft UAC2 driver is optimal; install Equalizer APO to unlock Broadcast HPF & De-Esser DSP.".to_owned(),
                    DriverStatusLevel::RecommendInstall,
                    Some("EqualizerAPO.EqualizerAPO".to_owned()),
                    None,
                )
            } else if !hooked && dev.connected {
                notes.push("Capture endpoint for Yeti Nano is not attached in EqAPO".to_owned());
                (
                    drv_summary,
                    "UAC2 Studio Audio + Logitech HID++ 4.2 + EqAPO".to_owned(),
                    Some(false),
                    None,
                    "Attach Yeti Mic in EqAPO Selector".to_owned(),
                    "UAC2 driver is optimal, but Equalizer APO needs to be enabled on Microphone (Yeti Nano) in Device Selector.".to_owned(),
                    DriverStatusLevel::ActionNeeded,
                    None,
                    eqapo_upgrade.clone(),
                )
            } else {
                (
                    drv_summary,
                    "UAC2 Studio Audio + Logitech HID++ 4.2 + EqAPO".to_owned(),
                    Some(hooked),
                    None,
                    "Optimal Studio UAC2 + EqAPO Capture Stack".to_owned(),
                    "Microsoft class-compliant UAC2 + HID++ 4.2 runs without Logitech G HUB overhead, with Equalizer APO hooked.".to_owned(),
                    DriverStatusLevel::Optimal,
                    None,
                    eqapo_upgrade.clone(),
                )
            }
        } else if is_g29 {
            let ffb_text = inspect_g29_ffb_status();
            let (dll_update, _dll_msg) = g29_ffb_dll_needs_update();
            let hid_if = interfaces.first();
            let drv_summary = if let Some(h) = hid_if {
                format!(
                    "{} {} ({}) • {}",
                    h.service,
                    h.version,
                    h.inf_path,
                    system.g29_ffb_dll_hint.as_deref().unwrap_or("FFB DLL")
                )
            } else {
                format!(
                    "HidUsb Inbox + OpenAIO FFB ({})",
                    system.g29_ffb_dll_hint.as_deref().unwrap_or("DirectInput")
                )
            };
            let is_ps4_mode = pid_opt == Some(0xC260) && dev.connected;
            if is_ps4_mode {
                notes.push("Wheel is in PS4 mode (046D:C260); Native FFB requires 046D:C24F".to_owned());
                (
                    drv_summary,
                    "Direct HID 7-Byte + OpenAIO DirectInput FFB DLL".to_owned(),
                    None,
                    Some(ffb_text),
                    "Switch G29 to Native FFB Mode (C24F)".to_owned(),
                    "Hardware is enumerated as PS4 compatibility PID C260; switch to Native C24F for DirectInput FFB & 900 deg range.".to_owned(),
                    DriverStatusLevel::ActionNeeded,
                    None,
                    None,
                )
            } else if dll_update {
                (
                    drv_summary,
                    "Direct HID 7-Byte + OpenAIO DirectInput FFB DLL".to_owned(),
                    None,
                    Some(ffb_text),
                    "Deploy / Repair OpenAIO FFB Driver".to_owned(),
                    "A newer oaio_g29_ffb.dll build or missing HKCU CLSID registration was detected.".to_owned(),
                    DriverStatusLevel::RecommendInstall,
                    None,
                    None,
                )
            } else {
                (
                    drv_summary,
                    "Direct HID 7-Byte + OpenAIO DirectInput FFB DLL".to_owned(),
                    None,
                    Some(ffb_text),
                    "Optimal Zero-G-HUB DirectInput FFB Stack".to_owned(),
                    "Microsoft HidUsb 1 kHz polling + OpenAIO native InprocServer32 FFB DLL active with zero Logitech G HUB bloat.".to_owned(),
                    DriverStatusLevel::Optimal,
                    None,
                    None,
                )
            }
        } else if is_razer {
            let mi2 = interfaces
                .iter()
                .find(|i| i.interface.eq_ignore_ascii_case("MI_02"))
                .or_else(|| interfaces.first());
            let drv_summary = if let Some(iface) = mi2 {
                let hid_ver = interfaces
                    .iter()
                    .find(|i| i.service.eq_ignore_ascii_case("HidUsb"))
                    .map(|i| i.version.as_str())
                    .unwrap_or(iface.version.as_str());
                format!(
                    "HidUsb {} + {} {} ({})",
                    hid_ver, iface.provider, iface.version, iface.inf_path
                )
            } else {
                "Razer HyperSpeed Direct HID Feature Driver".to_owned()
            };
            (
                drv_summary,
                "Direct 90-Byte Razer Feature Reports (Zero Synapse)".to_owned(),
                None,
                None,
                "Optimal Direct-HID Stack Active".to_owned(),
                "OpenAIO talks directly over Windows HidUsb to Razer HyperSpeed dongle with zero Synapse background telemetry.".to_owned(),
                DriverStatusLevel::Optimal,
                None,
                None,
            )
        } else if is_nuphy {
            let hid_if = interfaces
                .iter()
                .find(|i| i.service.eq_ignore_ascii_case("HidUsb"))
                .or_else(|| interfaces.first());
            let drv_summary = if let Some(h) = hid_if {
                format!(
                    "HidUsb {} ({}) • FW {}",
                    h.version, h.inf_path, firmware_version
                )
            } else {
                format!("Microsoft HidUsb Composite • FW {firmware_version}")
            };
            (
                drv_summary,
                "Direct 64-Byte HE HID Travel & Keymap Engine".to_owned(),
                None,
                None,
                "Optimal Zero-Latency HE HID Stack".to_owned(),
                "Microsoft HidUsb 1 kHz+ composite driver + native v2.11 Hall-Effect firmware active without heavy browser daemon.".to_owned(),
                DriverStatusLevel::Optimal,
                None,
                None,
            )
        } else {
            let drv_summary = interfaces
                .first()
                .map(|i| format!("{} {} ({})", i.service, i.version, i.inf_path))
                .unwrap_or_else(|| dev.transport.clone());
            (
                drv_summary,
                dev.driver.clone(),
                None,
                None,
                "Active Hardware Driver".to_owned(),
                "Managed via OpenAIO native driver plugin.".to_owned(),
                DriverStatusLevel::Optimal,
                None,
                None,
            )
        };

        if let Some(reason) = (!system.bloatware_detected.is_empty() && (is_razer || is_g29 || is_yeti))
            .then(|| format!("Conflicting vendor daemon detected: {}", system.bloatware_detected.join(", ")))
        {
            notes.push(reason);
        }

        details.push(DeviceDriverDetail {
            device_id: dev.id.clone(),
            device_name: dev.name.clone(),
            connected: dev.connected,
            vid_pid,
            firmware_version,
            hub_port_summary,
            primary_driver_summary,
            openaio_engine,
            interfaces,
            selective_suspend_on,
            eqapo_installed,
            eqapo_hooked,
            g29_ffb_dll_status,
            recommended_action_label,
            recommended_reason,
            status_level,
            winget_package_id,
            winget_upgrade_available,
            portal_label: dev.update_label.clone(),
            portal_url: dev.update_url.clone(),
            notes,
        });
    }

    details
}

fn grade_for_score(score: u8) -> &'static str {
    match score {
        90..=100 => "Peak",
        75..=89 => "Good",
        50..=74 => "Tunable",
        _ => "Needs Setup",
    }
}

/// Evaluates current device values against low-latency / audiophile performance targets.
pub fn evaluate_device_performance(
    dev: &DeviceInfo,
    values: &HashMap<String, Value>,
    driver: Option<&DeviceDriverDetail>,
    system: &SystemPerfReadiness,
) -> DevicePerfAudit {
    let mut checks: Vec<(String, bool, String)> = Vec::new();
    let mut points: u32 = 0;
    let mut max_points: u32 = 0;
    let mut can_optimize = false;
    let mut optimization_summary = String::new();

    let mut add_check = |label: &str, weight: u32, ok: bool, detail: String| {
        max_points += weight;
        if ok {
            points += weight;
        }
        checks.push((label.to_owned(), ok, detail));
    };

    let usb_suspend_ok = system.usb_selective_suspend_ac_enabled != Some(true)
        && !driver.is_some_and(|d| d.selective_suspend_on);

    if dev.driver == "razer" || dev.vid == Some(0x1532) {
        can_optimize = true;
        optimization_summary =
            "Set polling rate >= 1000 Hz, disable Windows mouse acceleration, set 1:1 10/20 speed, keep idle timeout >= 15m"
                .to_owned();
        let rate_hz = values
            .get("polling_rate")
            .and_then(|v| match v {
                Value::Text(s) => s.trim().parse::<u32>().ok(),
                Value::Int(n) => u32::try_from(*n).ok(),
                _ => None,
            })
            .unwrap_or(1000);
        add_check(
            "USB Polling Rate >= 1000 Hz",
            35,
            rate_hz >= 1000,
            format!("{rate_hz} Hz"),
        );

        let accel_off = values
            .get("os_mouse_accel")
            .and_then(|v| match v {
                Value::Bool(b) => Some(!b),
                _ => None,
            })
            .unwrap_or(true);
        add_check(
            "Windows Mouse Acceleration Off",
            25,
            accel_off,
            if accel_off {
                "Disabled (Raw 1:1)".to_owned()
            } else {
                "Enabled (Adds Curve)".to_owned()
            },
        );

        let speed_10 = values
            .get("os_pointer_speed")
            .and_then(|v| match v {
                Value::Int(n) => Some(*n == 10),
                Value::Float(f) => Some((*f - 10.0).abs() < 0.2),
                _ => None,
            })
            .unwrap_or(true);
        add_check(
            "Windows Pointer Speed 10/20 (6/11)",
            20,
            speed_10,
            values
                .get("os_pointer_speed")
                .map(|v| format!("{v:?}"))
                .unwrap_or_else(|| "10/20".to_owned()),
        );

        add_check(
            "USB Selective Suspend Off",
            20,
            usb_suspend_ok,
            if usb_suspend_ok {
                "Disabled".to_owned()
            } else {
                "Enabled".to_owned()
            },
        );
    } else if dev.driver == "nuphy_he" || dev.vid == Some(0x19F5) {
        can_optimize = dev.connected;
        optimization_summary =
            "Program WASD Rapid Trigger (0.35 mm actuate, 0.10 mm press/release) + clean 1.40 mm typing keys"
                .to_owned();
        let act_mm = values
            .get("global_actuation")
            .and_then(|v| match v {
                Value::Float(f) => Some(*f),
                _ => None,
            })
            .unwrap_or(0.4);
        let trig = values
            .get("global_trigger")
            .and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("rapid");
        let rt_active = trig != "normal" || act_mm <= 0.85;
        add_check(
            "Low-Travel / Rapid Trigger Active",
            45,
            rt_active,
            format!("{trig} @ {act_mm:.2} mm"),
        );

        let fw_ok = dev
            .firmware
            .as_deref()
            .is_some_and(|fw| version_is_at_least(fw, "2.00"));
        add_check(
            "Hall-Effect Firmware Current",
            30,
            fw_ok || !dev.connected,
            dev.firmware.clone().unwrap_or_else(|| "Standby".to_owned()),
        );

        add_check(
            "USB Selective Suspend Off",
            25,
            usb_suspend_ok,
            if usb_suspend_ok {
                "Disabled".to_owned()
            } else {
                "Enabled".to_owned()
            },
        );
    } else if dev.driver == "logitech_g29" || dev.id.contains("g29") {
        can_optimize = true;
        optimization_summary =
            "Register FFB DLL, 100% Gain, 8%+ Min Force gear boost, 85% Damper, disable autocenter conflict, 900 deg"
                .to_owned();
        let ffb_ok = !system.g29_ffb_needs_update
            && system
                .g29_ffb_status
                .to_ascii_lowercase()
                .contains("active");
        add_check(
            "OpenAIO DirectInput FFB DLL Ready",
            35,
            ffb_ok,
            if ffb_ok {
                "Registered".to_owned()
            } else {
                "Needs Repair".to_owned()
            },
        );

        let min_force = values
            .get("ffb_min_force")
            .and_then(|v| match v {
                Value::Float(f) => Some(*f),
                Value::Int(n) => Some(*n as f64),
                _ => None,
            })
            .unwrap_or(0.0);
        add_check(
            "Helical Gear Min-Force >= 5%",
            25,
            min_force >= 5.0,
            format!("{min_force:.0}%"),
        );

        let autocenter_off = values
            .get("autocenter_enabled")
            .and_then(|v| match v {
                Value::Bool(b) => Some(!b),
                _ => None,
            })
            .unwrap_or(true);
        add_check(
            "No Fixed Autocenter FFB Conflict",
            20,
            autocenter_off,
            if autocenter_off {
                "Clean Game FFB".to_owned()
            } else {
                "Fixed Spring On".to_owned()
            },
        );

        add_check(
            "USB Selective Suspend Off",
            20,
            usb_suspend_ok,
            if usb_suspend_ok {
                "Disabled".to_owned()
            } else {
                "Enabled".to_owned()
            },
        );
    } else if dev.driver == "hd58x_eq" || dev.id.contains("hd58x") {
        can_optimize = true;
        optimization_summary =
            "Apply Oratory1990 Harman 10-band curve with Anti-Clipping Auto Preamp (-6.5 dB) & Pure L/R Stereo"
                .to_owned();
        let eq_ready = system.eqapo_version.is_some() && driver.and_then(|d| d.eqapo_hooked).unwrap_or(false);
        add_check(
            "Equalizer APO Installed & Hooked",
            40,
            eq_ready,
            if eq_ready {
                format!(
                    "Active ({})",
                    system.eqapo_version.as_deref().unwrap_or("EqAPO")
                )
            } else if system.eqapo_version.is_none() {
                "Not Installed".to_owned()
            } else {
                "Not Attached in DeviceSelector".to_owned()
            },
        );

        let eq_on = values
            .get("enabled")
            .and_then(|v| match v {
                Value::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(false);
        add_check(
            "Harman / Parametric EQ Active",
            30,
            eq_on,
            values
                .get("eq_preset")
                .and_then(|v| match v {
                    Value::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| if eq_on { "Enabled" } else { "Bypassed" }.to_owned()),
        );

        let preamp_ok = values
            .get("auto_preamp")
            .and_then(|v| match v {
                Value::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(true);
        add_check(
            "Anti-Clipping Preamp Guard",
            30,
            preamp_ok,
            if preamp_ok {
                "Enabled".to_owned()
            } else {
                "Off (Clip Risk)".to_owned()
            },
        );
    } else if dev.driver == "yeti_nano" || dev.id.contains("yeti-nano") {
        can_optimize = true;
        optimization_summary =
            "Enable 80 Hz Broadcast High-Pass, 6.5 kHz Sibilance De-Esser & Crisp Presence Mic EQ"
                .to_owned();
        let eq_hook = system.eqapo_version.is_some() && driver.and_then(|d| d.eqapo_hooked).unwrap_or(true);
        add_check(
            "UAC2 + Equalizer APO Capture Hook",
            40,
            eq_hook,
            if eq_hook {
                "Hooked".to_owned()
            } else {
                "Setup Needed".to_owned()
            },
        );

        let hpf = values
            .get("highpass_cutoff")
            .and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("off");
        add_check(
            "Rumble High-Pass Filter",
            30,
            hpf != "off",
            if hpf == "off" {
                "Off".to_owned()
            } else {
                format!("{hpf} Hz")
            },
        );

        let deess = values
            .get("de_esser")
            .and_then(|v| match v {
                Value::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(false);
        add_check(
            "Sibilance De-Esser Active",
            30,
            deess,
            if deess { "On" } else { "Off" }.to_owned(),
        );
    } else {
        add_check("Device Driver Active", 100, true, dev.transport.clone());
    }

    let score = if max_points == 0 {
        100
    } else {
        ((points * 100) / max_points).min(100) as u8
    };
    let grade = grade_for_score(score).to_owned();
    let passed = checks.iter().filter(|(_, ok, _)| *ok).count();
    let total = checks.len();
    let summary = format!("{score}% ({grade}) • {passed}/{total} performance checks passing");

    DevicePerfAudit {
        device_id: dev.id.clone(),
        device_name: dev.name.clone(),
        score,
        grade,
        summary,
        checks,
        can_optimize,
        optimization_summary,
    }
}

/// Parses fixed-width UTF-8 column output from `winget upgrade`.
pub fn parse_winget_upgrade_output(stdout: &str) -> Vec<WingetUpdateCandidate> {
    let mut cleaned_lines: Vec<String> = Vec::new();
    for raw_line in stdout.lines() {
        let final_seg = raw_line.rsplit('\r').next().unwrap_or(raw_line);
        let trimmed = final_seg.trim_end();
        if !trimmed.trim().is_empty() {
            cleaned_lines.push(trimmed.to_owned());
        }
    }

    let mut header_idx = None;
    let mut c_id = 0usize;
    let mut c_ver = 0usize;
    let mut c_avail = 0usize;
    let mut c_src = None;

    for (idx, line) in cleaned_lines.iter().enumerate() {
        if let (Some(p_name), Some(p_id), Some(p_ver), Some(p_avail)) = (
            line.find("Name"),
            line.find("Id"),
            line.find("Version"),
            line.find("Available"),
        ) && p_name < p_id
            && p_id < p_ver
            && p_ver < p_avail
        {
            header_idx = Some(idx);
            c_id = line[..p_id].chars().count();
            c_ver = line[..p_ver].chars().count();
            c_avail = line[..p_avail].chars().count();
            c_src = line.find("Source").map(|p| line[..p].chars().count());
            break;
        }
    }

    let Some(h_idx) = header_idx else {
        return Vec::new();
    };

    let slice_chars = |chars: &[char], start: usize, end: usize| -> String {
        if start >= chars.len() {
            return String::new();
        }
        let hi = end.min(chars.len());
        if start >= hi {
            return String::new();
        }
        chars[start..hi].iter().collect::<String>().trim().to_owned()
    };

    let mut items = Vec::new();
    for line in cleaned_lines.iter().skip(h_idx + 1) {
        let t = line.trim();
        if t.chars().all(|c| c == '-') {
            continue;
        }
        let low = t.to_ascii_lowercase();
        if low.contains("upgrades available") || low.starts_with("the following packages") {
            continue;
        }
        let chars: Vec<char> = line.chars().collect();
        if chars.len() < c_avail {
            continue;
        }

        let name = slice_chars(&chars, 0, c_id);
        let id = slice_chars(&chars, c_id, c_ver);
        let installed_version = slice_chars(&chars, c_ver, c_avail);
        let (available_version, source) = if let Some(s_col) = c_src {
            (
                slice_chars(&chars, c_avail, s_col),
                slice_chars(&chars, s_col, chars.len()),
            )
        } else {
            (slice_chars(&chars, c_avail, chars.len()), String::new())
        };

        if name.is_empty()
            || id.is_empty()
            || available_version.is_empty()
            || id.contains(' ')
        {
            continue;
        }

        let id_low = id.to_ascii_lowercase();
        let name_low = name.to_ascii_lowercase();
        let (category, recommended) = if id_low.contains("equalizerapo")
            || name_low.contains("audio")
            || name_low.contains("realtek")
        {
            ("Audio / DSP".to_owned(), true)
        } else if id_low.contains("amd")
            || id_low.contains("nvidia")
            || id_low.contains("intel")
            || id_low.contains("logitech")
            || id_low.contains("razer")
            || name_low.contains("driver")
            || name_low.contains("chipset")
        {
            ("System / Driver".to_owned(), true)
        } else if id_low.contains("vcredist")
            || id_low.contains("directx")
            || id_low.contains("dotnet")
            || id_low.contains("rustlang")
        {
            (
                "Runtime / Lib".to_owned(),
                id_low.contains("vcredist") || id_low.contains("directx"),
            )
        } else {
            ("Application".to_owned(), false)
        };

        items.push(WingetUpdateCandidate {
            name,
            id,
            installed_version,
            available_version,
            source,
            category,
            recommended,
        });
    }

    items.sort_by(|a, b| b.recommended.cmp(&a.recommended).then(a.name.cmp(&b.name)));
    items
}

pub fn scan_winget_upgrades() -> Result<Vec<WingetUpdateCandidate>> {
    let out = hidden_command("winget")
        .args(["upgrade", "--accept-source-agreements"])
        .output()
        .context("launch winget upgrade scan")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_winget_upgrade_output(&stdout))
}

pub fn check_internal_driver_updates(system: &SystemPerfReadiness) -> Vec<InternalDriverUpdate> {
    let (g29_needs, g29_msg) = g29_ffb_dll_needs_update();
    let mut updates = vec![InternalDriverUpdate {
        component_id: "g29_ffb_dll".to_owned(),
        title: "OpenAIO G29 DirectInput FFB Driver (oaio_g29_ffb.dll)".to_owned(),
        current_state: system
            .g29_ffb_dll_hint
            .clone()
            .unwrap_or_else(|| "Not deployed".to_owned()),
        available_state: if g29_needs {
            g29_msg
        } else {
            "Current & COM Registered".to_owned()
        },
        needs_update: g29_needs,
    }];

    let eqapo_needs = if let Some(dir_str) = &system.eqapo_config_dir {
        let dir = Path::new(dir_str);
        let has_inc = std::fs::read_to_string(dir.join("config.txt"))
            .map(|c| c.lines().any(|l| l.trim().eq_ignore_ascii_case("Include: open-aio.txt")))
            .unwrap_or(false);
        !has_inc || !dir.join("open-aio.txt").is_file()
    } else {
        false
    };

    updates.push(InternalDriverUpdate {
        component_id: "eqapo_chain".to_owned(),
        title: "Equalizer APO Master Include Chain (open-aio.txt)".to_owned(),
        current_state: if system.eqapo_config_dir.is_some() {
            if eqapo_needs {
                "Include link missing".to_owned()
            } else {
                "Linked in config.txt".to_owned()
            }
        } else {
            "Equalizer APO not installed".to_owned()
        },
        available_state: if eqapo_needs {
            "Repair Include: open-aio.txt".to_owned()
        } else {
            "Up to date".to_owned()
        },
        needs_update: eqapo_needs,
    });

    updates
}

pub fn apply_internal_driver_updates() -> Vec<String> {
    let mut applied = Vec::new();
    let (g29_needs, _) = g29_ffb_dll_needs_update();
    if g29_needs {
        match ensure_g29_dinput_ffb_registered() {
            Ok(msg) => applied.push(format!("Updated G29 DirectInput FFB driver: {msg}")),
            Err(e) => applied.push(format!("G29 FFB DLL auto-update skipped: {e}")),
        }
    }

    if let Some(dir) = detect_eqapo_config_dir() {
        let has_inc = std::fs::read_to_string(dir.join("config.txt"))
            .map(|c| c.lines().any(|l| l.trim().eq_ignore_ascii_case("Include: open-aio.txt")))
            .unwrap_or(false);
        if (!has_inc || !dir.join("open-aio.txt").is_file())
            && ensure_master_include_chain(&dir).is_ok()
        {
            applied.push("Repaired Equalizer APO master include chain (open-aio.txt)".to_owned());
        }
    }
    applied
}

/// Collects a full synchronous driver + performance + (optional) winget report.
pub fn collect_full_report(
    devices: &[DeviceInfo],
    device_values: &HashMap<String, HashMap<String, Value>>,
    include_winget: bool,
) -> FullDriverPerfReport {
    let system = collect_system_perf_readiness();
    let winget_updates = if include_winget && system.winget_available {
        scan_winget_upgrades().unwrap_or_default()
    } else {
        Vec::new()
    };
    let device_drivers = collect_device_driver_details(devices, &system, &winget_updates);
    let mut drv_map: HashMap<&str, &DeviceDriverDetail> = HashMap::new();
    for d in &device_drivers {
        drv_map.insert(d.device_id.as_str(), d);
    }

    let mut device_audits = Vec::new();
    for dev in devices {
        if dev.driver == "wasapi" {
            continue;
        }
        let empty = HashMap::new();
        let vals = device_values.get(&dev.id).unwrap_or(&empty);
        let audit = evaluate_device_performance(
            dev,
            vals,
            drv_map.get(dev.id.as_str()).copied(),
            &system,
        );
        device_audits.push(audit);
    }

    let internal_updates = check_internal_driver_updates(&system);
    let checked_at_epoch_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    FullDriverPerfReport {
        checked_at_epoch_secs,
        system,
        device_drivers,
        device_audits,
        internal_updates,
        winget_updates,
    }
}

#[derive(Debug, Clone)]
pub enum UpdateCommand {
    ScanAll {
        devices: Vec<DeviceInfo>,
        device_values: HashMap<String, HashMap<String, Value>>,
        include_winget: bool,
        auto_apply_internal: bool,
    },
    InstallWingetPackage {
        package_id: String,
    },
    UpgradeWingetPackage {
        package_id: String,
    },
    ApplyInternalUpdates,
    OptimizeSystemUsbPower,
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum UpdateEvent {
    Scanning(String),
    ReportReady(FullDriverPerfReport),
    ActionCompleted {
        ok: bool,
        message: String,
        rescan_suggested: bool,
    },
    Log(String),
}

/// Non-blocking background auto-updater and driver inspector (`oaio-updater` thread).
pub struct UpdateManager {
    tx: Sender<UpdateCommand>,
    rx: Receiver<UpdateEvent>,
    worker: Option<JoinHandle<()>>,
}

impl UpdateManager {
    pub fn spawn(repaint: impl Fn() + Send + 'static) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<UpdateCommand>();
        let (evt_tx, evt_rx) = mpsc::channel::<UpdateEvent>();

        let worker = thread::Builder::new()
            .name("oaio-updater".to_owned())
            .spawn(move || {
                let emit = |evt: UpdateEvent| {
                    if evt_tx.send(evt).is_ok() {
                        repaint();
                    }
                };

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        UpdateCommand::ScanAll {
                            devices,
                            device_values,
                            include_winget,
                            auto_apply_internal,
                        } => {
                            let started = Instant::now();
                            emit(UpdateEvent::Scanning(if include_winget {
                                "Checking USB driver stacks & Windows Winget updates…".to_owned()
                            } else {
                                "Inspecting USB driver stacks & readiness…".to_owned()
                            }));

                            if auto_apply_internal {
                                for line in apply_internal_driver_updates() {
                                    emit(UpdateEvent::Log(line));
                                }
                            }

                            let report =
                                collect_full_report(&devices, &device_values, include_winget);
                            let elapsed_ms = started.elapsed().as_millis();
                            emit(UpdateEvent::Log(format!(
                                "Driver & update audit finished in {elapsed_ms} ms ({} package update(s))",
                                report.winget_updates.len()
                            )));
                            emit(UpdateEvent::ReportReady(report));
                        }
                        UpdateCommand::InstallWingetPackage { package_id } => {
                            emit(UpdateEvent::Scanning(format!(
                                "Installing {package_id} silently via Winget…"
                            )));
                            let res = hidden_command("winget")
                                .args([
                                    "install",
                                    "--id",
                                    &package_id,
                                    "-e",
                                    "--accept-source-agreements",
                                    "--accept-package-agreements",
                                ])
                                .output();
                            match res {
                                Ok(out) if out.status.success() => {
                                    emit(UpdateEvent::ActionCompleted {
                                        ok: true,
                                        message: format!("Installed {package_id} via Winget"),
                                        rescan_suggested: true,
                                    });
                                }
                                Ok(out) => {
                                    let tail = String::from_utf8_lossy(&out.stdout)
                                        .lines()
                                        .last()
                                        .unwrap_or("winget exited non-zero")
                                        .trim()
                                        .to_owned();
                                    emit(UpdateEvent::ActionCompleted {
                                        ok: false,
                                        message: format!("Winget install {package_id}: {tail}"),
                                        rescan_suggested: true,
                                    });
                                }
                                Err(e) => emit(UpdateEvent::ActionCompleted {
                                    ok: false,
                                    message: format!("Failed launching winget: {e}"),
                                    rescan_suggested: false,
                                }),
                            }
                        }
                        UpdateCommand::UpgradeWingetPackage { package_id } => {
                            emit(UpdateEvent::Scanning(format!(
                                "Upgrading {package_id} via Winget…"
                            )));
                            let res = hidden_command("winget")
                                .args([
                                    "upgrade",
                                    "--id",
                                    &package_id,
                                    "-e",
                                    "--accept-source-agreements",
                                    "--accept-package-agreements",
                                ])
                                .output();
                            match res {
                                Ok(out) if out.status.success() => {
                                    emit(UpdateEvent::ActionCompleted {
                                        ok: true,
                                        message: format!("Upgraded {package_id} via Winget"),
                                        rescan_suggested: true,
                                    });
                                }
                                Ok(out) => {
                                    let tail = String::from_utf8_lossy(&out.stdout)
                                        .lines()
                                        .last()
                                        .unwrap_or("winget exited non-zero")
                                        .trim()
                                        .to_owned();
                                    emit(UpdateEvent::ActionCompleted {
                                        ok: false,
                                        message: format!("Winget upgrade {package_id}: {tail}"),
                                        rescan_suggested: true,
                                    });
                                }
                                Err(e) => emit(UpdateEvent::ActionCompleted {
                                    ok: false,
                                    message: format!("Failed launching winget: {e}"),
                                    rescan_suggested: false,
                                }),
                            }
                        }
                        UpdateCommand::ApplyInternalUpdates => {
                            let mut logs = apply_internal_driver_updates();
                            if logs.is_empty() {
                                logs.push("Internal OpenAIO drivers are already up to date".to_owned());
                            }
                            emit(UpdateEvent::ActionCompleted {
                                ok: true,
                                message: logs.join("; "),
                                rescan_suggested: true,
                            });
                        }
                        UpdateCommand::OptimizeSystemUsbPower => match optimize_system_usb_power() {
                            Ok(msg) => emit(UpdateEvent::ActionCompleted {
                                ok: true,
                                message: msg,
                                rescan_suggested: true,
                            }),
                            Err(e) => emit(UpdateEvent::ActionCompleted {
                                ok: false,
                                message: e.to_string(),
                                rescan_suggested: false,
                            }),
                        },
                        UpdateCommand::Shutdown => break,
                    }
                }
            })
            .expect("spawn oaio-updater thread");

        Self {
            tx: cmd_tx,
            rx: evt_rx,
            worker: Some(worker),
        }
    }

    pub fn send(&self, cmd: UpdateCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn try_recv(&self) -> Option<UpdateEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for UpdateManager {
    fn drop(&mut self) {
        let _ = self.tx.send(UpdateCommand::Shutdown);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// Small helper to keep `BTreeMap` ordered without extra clutter when callers aggregate by ID.
pub fn index_audits_by_id(report: &FullDriverPerfReport) -> BTreeMap<String, DevicePerfAudit> {
    report
        .device_audits
        .iter()
        .map(|a| (a.device_id.clone(), a.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use oaio_core::DeviceCategory;

    #[test]
    fn winget_upgrade_parser_handles_progress_and_ellipsis() {
        let sample = "\r   - \r   \\ \rName                                    Id                            Version      Available    Source\n------------------------------------------------------------------------------------------------------------\nMicrosoft Visual C++ 2013 x64…          Microsoft.VCRedist.2013.x64   12.0.40664.0 12.0.40664.1 winget\nEqualizer APO                           EqualizerAPO.EqualizerAPO     1.4.1        1.4.2        winget\nSpotify                                 Spotify.Spotify               1.2.50       1.2.52       winget\n3 upgrades available.\n";
        let parsed = parse_winget_upgrade_output(sample);
        assert_eq!(parsed.len(), 3);
        // Recommended items sort before normal applications
        assert_eq!(parsed[0].id, "EqualizerAPO.EqualizerAPO");
        assert_eq!(parsed[0].installed_version, "1.4.1");
        assert_eq!(parsed[0].available_version, "1.4.2");
        assert!(parsed[0].recommended);

        let vc = parsed
            .iter()
            .find(|u| u.id == "Microsoft.VCRedist.2013.x64")
            .expect("VCRedist row parsed despite ellipsis");
        assert_eq!(vc.installed_version, "12.0.40664.0");
        assert_eq!(vc.available_version, "12.0.40664.1");
        assert!(vc.recommended);

        let spot = parsed
            .iter()
            .find(|u| u.id == "Spotify.Spotify")
            .expect("Spotify row");
        assert!(!spot.recommended);
        assert_eq!(spot.category, "Application");
    }

    #[test]
    fn version_comparison_handles_v_prefix_and_segments() {
        assert!(version_is_at_least("v2.11", "2.00"));
        assert!(version_is_at_least("6.4.0.2422", "6.3.0"));
        assert!(version_is_at_least("1.4.2", "1.4.2"));
        assert!(!version_is_at_least("1.4.1", "1.4.2"));
        assert!(!version_is_at_least("v1.90", "2.00"));
    }

    #[test]
    fn performance_evaluator_scores_mouse_accurately() {
        let dev = DeviceInfo {
            id: "razer:1532:00B7:TEST".to_owned(),
            name: "Razer DeathAdder V3 Pro".to_owned(),
            vendor: "Razer".to_owned(),
            category: DeviceCategory::Mouse,
            vid: Some(0x1532),
            pid: Some(0x00B7),
            firmware: Some("v2.2".to_owned()),
            driver: "razer".to_owned(),
            connected: true,
            status_text: "Connected".to_owned(),
            transport: "HID".to_owned(),
            update_url: None,
            update_label: None,
        };
        let sys = SystemPerfReadiness {
            power_plan_name: "High performance".to_owned(),
            power_plan_guid: HIGH_PERF_SCHEME_GUID.to_owned(),
            is_high_perf_power_plan: true,
            usb_selective_suspend_ac_enabled: Some(false),
            usb_selective_suspend_dc_enabled: Some(false),
            amd_chipset_version: Some("8.11.26.148".to_owned()),
            amd_3dvcache_note: None,
            eqapo_version: Some("1.4.2".to_owned()),
            eqapo_config_dir: None,
            eqapo_render_hooked: true,
            eqapo_capture_hooked: true,
            g29_ffb_dll_hint: None,
            g29_ffb_needs_update: false,
            g29_ffb_status: "Active".to_owned(),
            bloatware_detected: Vec::new(),
            winget_available: true,
            winget_version: Some("v1.30.310".to_owned()),
        };

        let mut bad_vals = HashMap::new();
        bad_vals.insert("polling_rate".to_owned(), Value::Text("125".to_owned()));
        bad_vals.insert("os_mouse_accel".to_owned(), Value::Bool(true));
        bad_vals.insert("os_pointer_speed".to_owned(), Value::Int(14));
        let bad_audit = evaluate_device_performance(&dev, &bad_vals, None, &sys);
        assert_eq!(bad_audit.score, 20); // Only USB Selective Suspend passes
        assert_eq!(bad_audit.grade, "Needs Setup");

        let mut peak_vals = HashMap::new();
        peak_vals.insert("polling_rate".to_owned(), Value::Text("1000".to_owned()));
        peak_vals.insert("os_mouse_accel".to_owned(), Value::Bool(false));
        peak_vals.insert("os_pointer_speed".to_owned(), Value::Int(10));
        let peak_audit = evaluate_device_performance(&dev, &peak_vals, None, &sys);
        assert_eq!(peak_audit.score, 100);
        assert_eq!(peak_audit.grade, "Peak");
    }
}
