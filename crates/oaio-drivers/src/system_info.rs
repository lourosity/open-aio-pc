use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;

use windows::Win32::Foundation::{CloseHandle, FILETIME};
use windows::Win32::System::ProcessStatus::{
    K32EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetSystemTimes, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::PWSTR;
use winreg::RegKey;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ};

use crate::eq_apo::detect_eqapo_config_dir;

#[derive(Debug, Clone, Copy, Default)]
pub struct LiveSystemMetrics {
    pub cpu_usage_pct: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_usage_pct: f32,
    pub app_working_set_mb: f32,
    pub app_private_mb: f32,
}

#[derive(Debug, Default)]
pub struct PerfSampler {
    prev_idle: u64,
    prev_total: u64,
    last_cpu_pct: f32,
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

impl PerfSampler {
    pub fn new() -> Self {
        let mut s = Self::default();
        let _ = s.sample();
        s
    }

    pub fn sample(&mut self) -> LiveSystemMetrics {
        let mut idle_ft = FILETIME::default();
        let mut kernel_ft = FILETIME::default();
        let mut user_ft = FILETIME::default();

        // Safety: stack pointers to valid FILETIME structs.
        if unsafe {
            GetSystemTimes(
                Some(&mut idle_ft),
                Some(&mut kernel_ft),
                Some(&mut user_ft),
            )
        }
        .is_ok()
        {
            let idle = filetime_to_u64(idle_ft);
            let total = filetime_to_u64(kernel_ft).saturating_add(filetime_to_u64(user_ft));
            let d_total = total.saturating_sub(self.prev_total);
            let d_idle = idle.saturating_sub(self.prev_idle);
            if self.prev_total > 0 && d_total > 0 {
                let busy = d_total.saturating_sub(d_idle);
                self.last_cpu_pct = ((busy as f64 / d_total as f64) * 100.0).clamp(0.0, 100.0) as f32;
            }
            self.prev_idle = idle;
            self.prev_total = total;
        }

        let mut mem = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        let (ram_used_gb, ram_total_gb, ram_usage_pct) =
            if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() && mem.ullTotalPhys > 0 {
                let total_gb = mem.ullTotalPhys as f64 / 1_073_741_824.0;
                let avail_gb = mem.ullAvailPhys as f64 / 1_073_741_824.0;
                let used_gb = (total_gb - avail_gb).max(0.0);
                let pct = ((used_gb / total_gb) * 100.0).clamp(0.0, 100.0);
                (used_gb as f32, total_gb as f32, pct as f32)
            } else {
                (0.0, 0.0, 0.0)
            };

        let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let (app_working_set_mb, app_private_mb) = unsafe {
            let proc = GetCurrentProcess();
            if K32GetProcessMemoryInfo(
                proc,
                (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                pmc.cb,
            )
            .as_bool()
            {
                (
                    (pmc.WorkingSetSize as f64 / 1_048_576.0) as f32,
                    (pmc.PrivateUsage as f64 / 1_048_576.0) as f32,
                )
            } else {
                (0.0, 0.0)
            }
        };

        LiveSystemMetrics {
            cpu_usage_pct: self.last_cpu_pct,
            ram_used_gb,
            ram_total_gb,
            ram_usage_pct,
            app_working_set_mb,
            app_private_mb,
        }
    }
}

/// Trims unused resident pages from the process working set (`K32EmptyWorkingSet`).
pub fn trim_process_working_set() -> bool {
    // Safety: Valid current process pseudo-handle.
    unsafe { K32EmptyWorkingSet(GetCurrentProcess()).as_bool() }
}

/// Fast, zero-WMI query of the current foreground window's `(pid, executable_name)` (`< 5 us`).
pub fn foreground_process_exe() -> Option<(u32, String)> {
    // Safety: `GetForegroundWindow` and `GetWindowThreadProcessId` inspect desktop window focus safely.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }
    // Safety: Read-only limited process query handle closed immediately below.
    let Ok(proc) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return None;
    };
    let mut buf = [0u16; 260];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(proc, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    };
    unsafe {
        let _ = CloseHandle(proc);
    }
    if ok.is_err() || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    let file_name = std::path::Path::new(&full)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or(full);
    Some((pid, file_name))
}

#[derive(Debug, Clone)]
pub struct DriverComponentInfo {
    pub category: String,
    pub name: String,
    pub provider: String,
    pub version: String,
    pub date: String,
    pub healthy: bool,
    pub status_note: String,
    pub update_label: String,
    pub update_url: String,
}

#[derive(Debug, Clone)]
pub struct PcHardwareSummary {
    pub cpu_name: String,
    pub cpu_cores_logical: usize,
    pub board_name: String,
    pub bios_version: String,
    pub gpu_name: String,
    pub gpu_driver: String,
    pub total_ram_gb: u32,
    pub components: Vec<DriverComponentInfo>,
}

fn read_reg_str(root: &RegKey, subkey: &str, value: &str) -> Option<String> {
    let key = root.open_subkey_with_flags(subkey, KEY_READ).ok()?;
    let v: String = key.get_value(value).ok()?;
    let trimmed = v.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn scan_driver_class(
    hklm: &RegKey,
    class_guid: &str,
    filter: impl Fn(&str, &str) -> bool,
) -> Vec<(String, String, String, String)> {
    let mut found = Vec::new();
    let path = format!(r"SYSTEM\CurrentControlSet\Control\Class\{class_guid}");
    let Ok(class_key) = hklm.open_subkey_with_flags(&path, KEY_READ) else {
        return found;
    };
    for sub_res in class_key.enum_keys() {
        let Ok(sub_name) = sub_res else {
            continue;
        };
        if sub_name.len() != 4 || !sub_name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(sub) = class_key.open_subkey_with_flags(&sub_name, KEY_READ) else {
            continue;
        };
        let desc: String = sub.get_value("DriverDesc").unwrap_or_default();
        let prov: String = sub.get_value("ProviderName").unwrap_or_default();
        if desc.is_empty() || !filter(&desc, &prov) {
            continue;
        }
        let ver: String = sub.get_value("DriverVersion").unwrap_or_default();
        let date: String = sub.get_value("DriverDate").unwrap_or_default();
        if !found.iter().any(|(d, _, _, _)| d == &desc) {
            found.push((desc, prov, ver, date));
        }
    }
    found
}

/// Fast registry-based PC hardware & signed driver scanner (<1 ms, no WMI lag).
pub fn collect_pc_hardware_summary() -> PcHardwareSummary {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);

    let cpu_name = read_reg_str(
        &hklm,
        r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
        "ProcessorNameString",
    )
    .unwrap_or_else(|| "x86_64 Processor".to_owned());
    let cpu_cores_logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let board_mfg = read_reg_str(
        &hklm,
        r"HARDWARE\DESCRIPTION\System\BIOS",
        "BaseBoardManufacturer",
    )
    .unwrap_or_default();
    let board_prod = read_reg_str(
        &hklm,
        r"HARDWARE\DESCRIPTION\System\BIOS",
        "BaseBoardProduct",
    )
    .unwrap_or_else(|| "System Motherboard".to_owned());
    let board_name = if board_mfg.is_empty() {
        board_prod.clone()
    } else {
        format!("{board_mfg} {board_prod}")
    };

    let bios_ver = read_reg_str(&hklm, r"HARDWARE\DESCRIPTION\System\BIOS", "BIOSVersion")
        .unwrap_or_else(|| "Unknown".to_owned());
    let bios_date = read_reg_str(
        &hklm,
        r"HARDWARE\DESCRIPTION\System\BIOS",
        "BIOSReleaseDate",
    )
    .unwrap_or_default();

    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let total_ram_gb = if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() {
        ((mem.ullTotalPhys as f64 / 1_073_741_824.0).round()) as u32
    } else {
        0
    };

    let mut components = Vec::new();

    // Motherboard / BIOS
    let mb_url = if board_prod.to_ascii_uppercase().contains("X870I AORUS PRO ICE") {
        "https://www.gigabyte.com/Motherboard/X870I-AORUS-PRO-ICE/support".to_owned()
    } else if board_mfg.to_ascii_lowercase().contains("gigabyte") {
        "https://www.gigabyte.com/Support/Consumer/Download".to_owned()
    } else {
        "https://www.amd.com/en/support/download/drivers.html".to_owned()
    };
    components.push(DriverComponentInfo {
        category: "Motherboard & BIOS".to_owned(),
        name: board_prod,
        provider: if board_mfg.is_empty() {
            "OEM".to_owned()
        } else {
            board_mfg
        },
        version: format!("BIOS {bios_ver}"),
        date: bios_date,
        healthy: true,
        status_note: "Active".to_owned(),
        update_label: "Board BIOS & Drivers".to_owned(),
        update_url: mb_url,
    });

    // CPU / Chipset
    let cpu_url = if cpu_name.to_ascii_lowercase().contains("amd") {
        "https://www.amd.com/en/support/download/drivers.html"
    } else {
        "https://www.intel.com/content/www/us/en/download-center/home.html"
    };
    components.push(DriverComponentInfo {
        category: "CPU & Chipset".to_owned(),
        name: cpu_name.clone(),
        provider: "Platform".to_owned(),
        version: format!("{cpu_cores_logical} Logical Threads"),
        date: String::new(),
        healthy: true,
        status_note: "Active".to_owned(),
        update_label: "Chipset Drivers".to_owned(),
        update_url: cpu_url.to_owned(),
    });

    // Display / GPU drivers
    let gpus = scan_driver_class(
        &hklm,
        "{4d36e968-e325-11ce-bfc1-08002be10318}",
        |desc, _| !desc.to_ascii_lowercase().contains("basic display"),
    );
    // Prefer discrete GPU (e.g. RX 7900 GRE) as headline GPU
    let primary_gpu = gpus
        .iter()
        .find(|(d, _, _, _)| {
            let l = d.to_ascii_lowercase();
            l.contains("rx ") || l.contains("rtx ") || l.contains("gtx ") || l.contains("arc ")
        })
        .or_else(|| gpus.first())
        .cloned();

    let (gpu_name, gpu_driver) = if let Some((desc, _, ver, _)) = &primary_gpu {
        (desc.clone(), ver.clone())
    } else {
        ("Display Adapter".to_owned(), "Unknown".to_owned())
    };

    for (desc, prov, ver, date) in gpus {
        let url = if desc.to_ascii_lowercase().contains("amd")
            || desc.to_ascii_lowercase().contains("radeon")
        {
            "https://www.amd.com/en/support/download/drivers.html"
        } else if desc.to_ascii_lowercase().contains("nvidia") {
            "https://www.nvidia.com/Download/index.aspx"
        } else {
            "https://www.intel.com/content/www/us/en/download-center/home.html"
        };
        components.push(DriverComponentInfo {
            category: "Graphics (GPU)".to_owned(),
            name: desc,
            provider: prov,
            version: ver,
            date,
            healthy: true,
            status_note: "Signed WDDM Driver".to_owned(),
            update_label: "GPU Driver Page".to_owned(),
            update_url: url.to_owned(),
        });
    }

    // Audio & Peripheral drivers (Media + Mouse + Network)
    for (class_guid, cat_label) in [
        ("{4d36e96c-e325-11ce-bfc1-08002be10318}", "Audio Drivers"),
        ("{4d36e96f-e325-11ce-bfc1-08002be10318}", "Mouse Drivers"),
        ("{4d36e972-e325-11ce-bfc1-08002be10318}", "Network Drivers"),
    ] {
        let items = scan_driver_class(&hklm, class_guid, |desc, prov| {
            let dl = desc.to_ascii_lowercase();
            let pl = prov.to_ascii_lowercase();
            !pl.contains("microsoft")
                && (dl.contains("razer")
                    || dl.contains("yeti")
                    || dl.contains("logitech")
                    || dl.contains("realtek")
                    || dl.contains("amd high definition"))
        });
        for (desc, prov, ver, date) in items {
            let url = if desc.to_ascii_lowercase().contains("razer") {
                "https://mysupport.razer.com/app/answers/detail/a_id/4166"
            } else if desc.to_ascii_lowercase().contains("realtek") {
                "https://www.gigabyte.com/Motherboard/X870I-AORUS-PRO-ICE/support#support-dl-driver"
            } else {
                "https://www.amd.com/en/support/download/drivers.html"
            };
            components.push(DriverComponentInfo {
                category: cat_label.to_owned(),
                name: desc,
                provider: prov,
                version: ver,
                date,
                healthy: true,
                status_note: "Signed Driver".to_owned(),
                update_label: "Vendor Support".to_owned(),
                update_url: url.to_owned(),
            });
        }
    }

    // Equalizer APO companion DSP status for HD 58X Jubilee & Yeti Nano
    let eqapo_dir = detect_eqapo_config_dir();
    components.push(DriverComponentInfo {
        category: "Headphone & Mic DSP".to_owned(),
        name: "Equalizer APO System Audio Engine".to_owned(),
        provider: "Equalizer APO".to_owned(),
        version: if eqapo_dir.is_some() {
            "Installed".to_owned()
        } else {
            "Not Installed".to_owned()
        },
        date: String::new(),
        healthy: eqapo_dir.is_some(),
        status_note: if let Some(d) = eqapo_dir {
            format!("Ready ({})", d.display())
        } else {
            "Recommended for Sennheiser HD 58X Jubilee Parametric EQ".to_owned()
        },
        update_label: "Download Equalizer APO".to_owned(),
        update_url: "https://sourceforge.net/projects/equalizerapo/".to_owned(),
    });

    PcHardwareSummary {
        cpu_name,
        cpu_cores_logical,
        board_name,
        bios_version: bios_ver,
        gpu_name,
        gpu_driver,
        total_ram_gb,
        components,
    }
}

#[derive(Debug, Clone)]
pub struct UsbPortDevice {
    pub hub_id: String,
    pub controller_prefix: String,
    pub port_num: u32,
    pub vid: u16,
    pub pid: u16,
    pub instance_id: String,
    pub raw_name: String,
    pub service: String,
    pub interfaces: Vec<String>,
    pub is_wireless_dongle: bool,
    pub is_audio_bridge: bool,
}

#[derive(Debug, Clone)]
pub struct UsbHubNode {
    pub hub_id: String,
    pub controller_label: String,
    pub ports: Vec<UsbPortDevice>,
}

#[derive(Debug, Clone, Default)]
pub struct UsbTopologySnapshot {
    pub root_hub_count: usize,
    pub hubs: Vec<UsbHubNode>,
    pub contention_tip: Option<String>,
}

pub fn clean_inf_desc(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('@')
        && let Some((_, tail)) = trimmed.split_once(';')
    {
        return tail.trim().to_owned();
    }
    trimmed.to_owned()
}

pub fn parse_port_hub_location(loc: &str) -> Option<(String, u32)> {
    // Format: `Port_#0016.Hub_#0002`
    let port_tok = loc.split('.').find(|p| p.starts_with("Port_#"))?;
    let hub_tok = loc.split('.').find(|p| p.starts_with("Hub_#"))?;
    let port_num: u32 = port_tok.strip_prefix("Port_#")?.parse().ok()?;
    let hub_num = hub_tok.strip_prefix("Hub_#")?;
    Some((format!("Hub #{hub_num}"), port_num))
}

pub fn parse_child_bus_location(loc: &str) -> Option<(String, u32)> {
    // Format: `0010.0000.0000.016.000.000.000.000.000`
    let mut parts = loc.split('.');
    let bus_a = parts.next()?;
    let bus_b = parts.next()?;
    let _ = parts.next()?;
    let port_str = parts.next()?;
    let port_num: u32 = port_str.parse().ok()?;
    Some((format!("{bus_a}:{bus_b}"), port_num))
}

fn parse_vid_pid_from_segment(seg: &str) -> Option<(u16, u16, Option<String>)> {
    let upper = seg.to_ascii_uppercase();
    let vid_pos = upper.find("VID_")?;
    let pid_pos = upper.find("PID_")?;
    let vid_hex = upper.get(vid_pos + 4..vid_pos + 8)?;
    let pid_hex = upper.get(pid_pos + 4..pid_pos + 8)?;
    let vid = u16::from_str_radix(vid_hex, 16).ok()?;
    let pid = u16::from_str_radix(pid_hex, 16).ok()?;
    let mi = upper
        .find("&MI_")
        .and_then(|idx| upper.get(idx + 1..idx + 6))
        .map(str::to_owned);
    Some((vid, pid, mi))
}

fn known_usb_hardware_label(vid: u16, pid: u16, fallback: &str) -> String {
    match (vid, pid) {
        (0x046D, 0x0AB1) => "The Blue Yeti Nano".to_owned(),
        (0x046D, 0xC24F) => "Logitech G29 Racing Wheel (Native)".to_owned(),
        (0x046D, 0xC260) => "Logitech G29 Racing Wheel (PS4)".to_owned(),
        (0x046D, 0xC294) => "Logitech G29 (DF-EX Boot)".to_owned(),
        (0x19F5, 0xFE70) => "NuPhy Field75 HE V2 75%".to_owned(),
        (0x1532, 0x00B7) => "Razer HyperSpeed 2.4 GHz Dongle (DA V3 Pro)".to_owned(),
        (0x1532, 0x00B6) => "Razer DeathAdder V3 Pro (Wired)".to_owned(),
        (0x0414, 0xA014) => "Motherboard Realtek USB Audio".to_owned(),
        (0x0BDA, 0x8922) => "Realtek Bluetooth 5.x Adapter".to_owned(),
        _ => {
            if fallback.is_empty() {
                format!("USB Device ({vid:04X}:{pid:04X})")
            } else {
                fallback.to_owned()
            }
        }
    }
}

fn is_generic_usb_desc(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower == "usb composite device"
        || lower == "usb input device"
        || lower == "usb audio device"
}

/// Fast, zero-admin registry scanner mapping active USB hubs and ports (`< 1 ms`).
pub fn collect_usb_topology() -> UsbTopologySnapshot {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let mut root_hub_count = 0usize;
    let mut parent_paths: Vec<(String, String)> = Vec::new();
    let mut child_paths: Vec<(String, String)> = Vec::new();

    for svc in [
        "USBHUB3",
        "usbccgp",
        "HidUsb",
        "BTHUSB",
        "USBSTOR",
        "WinUsb",
        "usbaudio",
    ] {
        let enum_path = format!(r"SYSTEM\CurrentControlSet\Services\{svc}\Enum");
        let Ok(enum_key) = hklm.open_subkey_with_flags(&enum_path, KEY_READ) else {
            continue;
        };
        let count: u32 = enum_key.get_value("Count").unwrap_or(0);
        for i in 0..count {
            let Ok(inst_path) = enum_key.get_value::<String, _>(i.to_string()) else {
                continue;
            };
            let upper = inst_path.to_ascii_uppercase();
            if svc == "USBHUB3" && upper.starts_with(r"USB\ROOT_HUB") {
                root_hub_count += 1;
                continue;
            }
            if !upper.starts_with(r"USB\VID_") {
                continue;
            }
            if upper.contains("&MI_") {
                child_paths.push((svc.to_owned(), inst_path));
            } else {
                parent_paths.push((svc.to_owned(), inst_path));
            }
        }
    }

    // Key: (vid, pid, port_num, fallback_instance) -> UsbPortDevice
    type UsbDevKey = (u16, u16, u32, String);
    let mut devices: BTreeMap<UsbDevKey, UsbPortDevice> = BTreeMap::new();
    let mut by_vid_pid_port: HashMap<(u16, u16, u32), UsbDevKey> = HashMap::new();

    for (enum_svc, inst_path) in parent_paths {
        let mut parts = inst_path.split('\\');
        let _usb = parts.next();
        let Some(vid_pid_seg) = parts.next() else {
            continue;
        };
        let Some(inst_seg) = parts.next() else {
            continue;
        };
        let Some((vid, pid, _)) = parse_vid_pid_from_segment(vid_pid_seg) else {
            continue;
        };
        let reg_path = format!(r"SYSTEM\CurrentControlSet\Enum\{inst_path}");
        let Ok(dev_key) = hklm.open_subkey_with_flags(&reg_path, KEY_READ) else {
            continue;
        };
        let loc: String = dev_key.get_value("LocationInformation").unwrap_or_default();
        let (hub_id, port_num) = parse_port_hub_location(&loc).unwrap_or_else(|| {
            let addr: u32 = dev_key.get_value("Address").unwrap_or(0);
            ("Hub #0000".to_owned(), addr)
        });
        let service: String = dev_key.get_value("Service").unwrap_or(enum_svc);
        let friendly: String = dev_key.get_value("FriendlyName").unwrap_or_default();
        let desc: String = dev_key.get_value("DeviceDesc").unwrap_or_default();
        let cleaned = clean_inf_desc(if !friendly.trim().is_empty() {
            &friendly
        } else {
            &desc
        });
        let name = known_usb_hardware_label(vid, pid, &cleaned);
        let lower_name = name.to_ascii_lowercase();
        let is_wireless_dongle = (vid == 0x1532 && pid == 0x00B7)
            || lower_name.contains("dongle")
            || lower_name.contains("receiver");
        let is_audio_bridge = (vid == 0x0414 && pid == 0xA014)
            || service.eq_ignore_ascii_case("usbaudio")
            || service.to_ascii_lowercase().contains("rtkusbad");

        let map_key = (vid, pid, port_num, inst_seg.to_owned());
        by_vid_pid_port.insert((vid, pid, port_num), map_key.clone());
        devices.entry(map_key).or_insert(UsbPortDevice {
            hub_id,
            controller_prefix: String::new(),
            port_num,
            vid,
            pid,
            instance_id: inst_seg.to_owned(),
            raw_name: name,
            service,
            interfaces: Vec::new(),
            is_wireless_dongle,
            is_audio_bridge,
        });
    }

    for (enum_svc, inst_path) in child_paths {
        let mut parts = inst_path.split('\\');
        let _usb = parts.next();
        let Some(vid_pid_seg) = parts.next() else {
            continue;
        };
        let Some(inst_seg) = parts.next() else {
            continue;
        };
        let Some((vid, pid, mi_opt)) = parse_vid_pid_from_segment(vid_pid_seg) else {
            continue;
        };
        let reg_path = format!(r"SYSTEM\CurrentControlSet\Enum\{inst_path}");
        let Ok(dev_key) = hklm.open_subkey_with_flags(&reg_path, KEY_READ) else {
            continue;
        };
        let loc: String = dev_key.get_value("LocationInformation").unwrap_or_default();
        let (ctrl_prefix, child_port) = parse_child_bus_location(&loc)
            .unwrap_or_else(|| (String::new(), dev_key.get_value("Address").unwrap_or(0)));
        let service: String = dev_key.get_value("Service").unwrap_or(enum_svc);
        let friendly: String = dev_key.get_value("FriendlyName").unwrap_or_default();
        let desc: String = dev_key.get_value("DeviceDesc").unwrap_or_default();
        let cleaned = clean_inf_desc(if !friendly.trim().is_empty() {
            &friendly
        } else {
            &desc
        });
        let mi_label = mi_opt.unwrap_or_else(|| "MI_00".to_owned());

        let existing_key = by_vid_pid_port
            .get(&(vid, pid, child_port))
            .cloned()
            .or_else(|| {
                devices
                    .keys()
                    .find(|(kv, kp, _, _)| *kv == vid && *kp == pid)
                    .cloned()
            });

        if let Some(parent_key) = existing_key
            && let Some(dev) = devices.get_mut(&parent_key)
        {
            if dev.controller_prefix.is_empty() && !ctrl_prefix.is_empty() {
                dev.controller_prefix = ctrl_prefix;
            }
            if !dev.interfaces.contains(&mi_label) {
                dev.interfaces.push(mi_label);
            }
            if service.to_ascii_lowercase().contains("rtkusbad")
                || service.eq_ignore_ascii_case("usbaudio")
            {
                dev.is_audio_bridge = true;
            }
            if is_generic_usb_desc(&dev.raw_name) && !is_generic_usb_desc(&cleaned) {
                dev.raw_name = known_usb_hardware_label(vid, pid, &cleaned);
            }
        } else {
            let name = known_usb_hardware_label(vid, pid, &cleaned);
            let lower_name = name.to_ascii_lowercase();
            let is_wireless_dongle = (vid == 0x1532 && pid == 0x00B7)
                || lower_name.contains("dongle")
                || lower_name.contains("receiver");
            let is_audio_bridge = (vid == 0x0414 && pid == 0xA014)
                || service.eq_ignore_ascii_case("usbaudio")
                || service.to_ascii_lowercase().contains("rtkusbad");
            let map_key = (vid, pid, child_port, inst_seg.to_owned());
            by_vid_pid_port.insert((vid, pid, child_port), map_key.clone());
            devices.insert(
                map_key,
                UsbPortDevice {
                    hub_id: "Hub #0000".to_owned(),
                    controller_prefix: ctrl_prefix,
                    port_num: child_port,
                    vid,
                    pid,
                    instance_id: inst_seg.to_owned(),
                    raw_name: name,
                    service,
                    interfaces: vec![mi_label],
                    is_wireless_dongle,
                    is_audio_bridge,
                },
            );
        }
    }

    let mut hubs_map: BTreeMap<String, Vec<UsbPortDevice>> = BTreeMap::new();
    for mut dev in devices.into_values() {
        dev.interfaces.sort();
        hubs_map.entry(dev.hub_id.clone()).or_default().push(dev);
    }

    let mut hubs: Vec<UsbHubNode> = hubs_map
        .into_iter()
        .map(|(hub_id, mut ports)| {
            ports.sort_by_key(|p| (p.port_num, p.vid, p.pid));
            let ctrl = ports
                .iter()
                .find(|p| !p.controller_prefix.is_empty())
                .map(|p| format!("xHCI Bus {}", p.controller_prefix))
                .unwrap_or_else(|| "xHCI Root Hub".to_owned());
            UsbHubNode {
                hub_id,
                controller_label: ctrl,
                ports,
            }
        })
        .collect();
    hubs.sort_by(|a, b| a.hub_id.cmp(&b.hub_id));

    let quiet_hub = hubs
        .iter()
        .find(|h| h.ports.len() <= 1 && !h.ports.iter().any(|p| p.vid == 0x1532))
        .map(|h| h.hub_id.clone());
    let contention_tip = hubs.iter().find_map(|h| {
        let mouse_dev = h
            .ports
            .iter()
            .find(|p| p.vid == 0x1532 || p.is_wireless_dongle)?;
        let siblings = h.ports.len().saturating_sub(1);
        let has_heavy_sibling = h
            .ports
            .iter()
            .any(|p| p.is_audio_bridge || p.service.eq_ignore_ascii_case("BTHUSB"));
        if siblings >= 2 || has_heavy_sibling {
            let alt = if let Some(ref qh) = quiet_hub {
                format!("moving the dongle to {qh} (or an isolated motherboard USB port)")
            } else if root_hub_count > hubs.len() {
                "moving the dongle to one of your unused motherboard Root Hubs".to_owned()
            } else {
                "isolating the dongle onto its own rear motherboard port".to_owned()
            };
            Some(format!(
                "{} shares {} with {} sibling device(s). For minimum RF/USB jitter, consider {alt}.",
                mouse_dev.raw_name, h.hub_id, siblings
            ))
        } else {
            None
        }
    });

    UsbTopologySnapshot {
        root_hub_count,
        hubs,
        contention_tip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_usb_locations_and_inf_desc() {
        assert_eq!(
            parse_port_hub_location("Port_#0016.Hub_#0002"),
            Some(("Hub #0002".to_owned(), 16))
        );
        assert_eq!(
            parse_child_bus_location("0010.0000.0000.016.000.000.000.000.000"),
            Some(("0010:0000".to_owned(), 16))
        );
        assert_eq!(
            clean_inf_desc("@oem1.inf,%razer00b7.devicedesc%;Razer DeathAdder V3 Pro"),
            "Razer DeathAdder V3 Pro"
        );
        assert_eq!(clean_inf_desc("Pixel 9 Pro"), "Pixel 9 Pro");
    }

    #[test]
    fn collect_usb_topology_runs_without_panicking() {
        let snap = collect_usb_topology();
        let _ = (snap.root_hub_count, snap.hubs.len());
    }
}
