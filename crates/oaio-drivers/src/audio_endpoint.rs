use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use oaio_core::{Control, ControlKind, Device, DeviceCategory, DeviceInfo, Driver, ScanCtx, Value};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, EDataFlow, IMMDevice, IMMDeviceEnumerator, IMMEndpoint,
    MMDeviceEnumerator, PKEY_AudioEngine_DeviceFormat, eAll, eCapture, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
};
use windows::Win32::System::Variant::{VT_BLOB, VT_LPWSTR};
use windows::core::Interface;

static COM_INIT_LOG: OnceLock<()> = OnceLock::new();

pub fn ensure_com_initialized() {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_err() && hr.0 != 0x8001_0106_u32 as i32 {
        COM_INIT_LOG.get_or_init(|| {
            log::warn!("CoInitializeEx(COINIT_MULTITHREADED) returned {hr:?}");
        });
    }
}

fn read_device_id(dev: &IMMDevice) -> Result<String> {
    let pwstr = unsafe { dev.GetId() }.context("IMMDevice::GetId")?;
    let id = unsafe { pwstr.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
    if id.is_empty() {
        bail!("empty audio endpoint id");
    }
    Ok(id)
}

fn read_friendly_name_and_format(dev: &IMMDevice) -> (String, String) {
    let Ok(store) = (unsafe { dev.OpenPropertyStore(STGM_READ) }) else {
        return ("Audio Endpoint".to_owned(), "Unknown Format".to_owned());
    };

    let friendly = match unsafe { store.GetValue(&PKEY_Device_FriendlyName) } {
        Ok(mut prop) => {
            let s = unsafe {
                if prop.Anonymous.Anonymous.vt == VT_LPWSTR {
                    prop.Anonymous
                        .Anonymous
                        .Anonymous
                        .pwszVal
                        .to_string()
                        .unwrap_or_else(|_| "Audio Endpoint".to_owned())
                } else {
                    "Audio Endpoint".to_owned()
                }
            };
            unsafe {
                let _ = PropVariantClear(&mut prop);
            }
            s
        }
        Err(_) => "Audio Endpoint".to_owned(),
    };

    let format_str = match unsafe { store.GetValue(&PKEY_AudioEngine_DeviceFormat) } {
        Ok(mut prop) => {
            let fmt = unsafe {
                if prop.Anonymous.Anonymous.vt == VT_BLOB {
                    let blob = prop.Anonymous.Anonymous.Anonymous.blob;
                    if blob.cbSize >= 16 && !blob.pBlobData.is_null() {
                        let slice =
                            std::slice::from_raw_parts(blob.pBlobData, blob.cbSize as usize);
                        let channels = u16::from_le_bytes([slice[2], slice[3]]);
                        let sample_rate =
                            u32::from_le_bytes([slice[4], slice[5], slice[6], slice[7]]);
                        let bits = u16::from_le_bytes([slice[14], slice[15]]);
                        let valid_bits = if slice.len() >= 20 {
                            let vb = u16::from_le_bytes([slice[18], slice[19]]);
                            if vb > 0 { vb } else { bits }
                        } else {
                            bits
                        };
                        format!("{channels}ch • {valid_bits}-bit • {sample_rate} Hz")
                    } else {
                        "PCM Audio".to_owned()
                    }
                } else {
                    "PCM Audio".to_owned()
                }
            };
            unsafe {
                let _ = PropVariantClear(&mut prop);
            }
            fmt
        }
        Err(_) => "PCM Audio".to_owned(),
    };

    (friendly, format_str)
}

pub struct WasapiHandle {
    pub raw_id: String,
    pub friendly_name: String,
    pub format_summary: String,
    pub is_capture: bool,
    pub volume: IAudioEndpointVolume,
    pub meter: Option<IAudioMeterInformation>,
}

// Safety: Accessed strictly on the COM-initialized DeviceManager worker thread (or CLI main thread).
unsafe impl Send for WasapiHandle {}

impl WasapiHandle {
    pub fn get_volume_pct(&self) -> Result<f64> {
        let scalar = unsafe { self.volume.GetMasterVolumeLevelScalar() }
            .context("GetMasterVolumeLevelScalar")?;
        let pct = (f64::from(scalar) * 100.0).clamp(0.0, 100.0);
        Ok((pct * 10.0).round() / 10.0)
    }

    pub fn set_volume_pct(&self, pct: f64) -> Result<()> {
        let scalar = (pct / 100.0).clamp(0.0, 1.0) as f32;
        unsafe { self.volume.SetMasterVolumeLevelScalar(scalar, std::ptr::null()) }
            .context("SetMasterVolumeLevelScalar")?;
        Ok(())
    }

    pub fn get_mute(&self) -> Result<bool> {
        let muted = unsafe { self.volume.GetMute() }.context("GetMute")?;
        Ok(muted.as_bool())
    }

    pub fn set_mute(&self, mute: bool) -> Result<()> {
        unsafe { self.volume.SetMute(mute, std::ptr::null()) }.context("SetMute")?;
        Ok(())
    }

    /// Returns stereo channel balance in `-100.0..=100.0` (`0.0` = centered).
    pub fn get_balance(&self) -> Result<f64> {
        let count = unsafe { self.volume.GetChannelCount() }.unwrap_or(0);
        if count < 2 {
            return Ok(0.0);
        }
        let l = unsafe { self.volume.GetChannelVolumeLevelScalar(0) }.unwrap_or(1.0);
        let r = unsafe { self.volume.GetChannelVolumeLevelScalar(1) }.unwrap_or(1.0);
        let max_lr = l.max(r);
        if max_lr <= 0.001 {
            return Ok(0.0);
        }
        let bal = if l >= r {
            -((1.0 - (r / l)) * 100.0)
        } else {
            (1.0 - (l / r)) * 100.0
        };
        Ok(f64::from((bal * 10.0).round() / 10.0).clamp(-100.0, 100.0))
    }

    pub fn set_balance(&self, balance: f64) -> Result<()> {
        let count = unsafe { self.volume.GetChannelCount() }.unwrap_or(0);
        if count < 2 {
            return Ok(());
        }
        let master = unsafe { self.volume.GetMasterVolumeLevelScalar() }.unwrap_or(1.0);
        let b = (balance.clamp(-100.0, 100.0) / 100.0) as f32;
        let (l, r) = if b < 0.0 {
            (master, master * (1.0 + b))
        } else {
            (master * (1.0 - b), master)
        };
        unsafe {
            self.volume
                .SetChannelVolumeLevelScalar(0, l.clamp(0.0, 1.0), std::ptr::null())
                .context("SetChannelVolumeLevelScalar(L)")?;
            self.volume
                .SetChannelVolumeLevelScalar(1, r.clamp(0.0, 1.0), std::ptr::null())
                .context("SetChannelVolumeLevelScalar(R)")?;
        }
        Ok(())
    }

    pub fn get_db_summary(&self) -> Result<String> {
        let cur_db = unsafe { self.volume.GetMasterVolumeLevel() }.unwrap_or(0.0);
        let mut min_db = 0.0f32;
        let mut max_db = 0.0f32;
        let mut inc_db = 0.0f32;
        unsafe {
            self.volume
                .GetVolumeRange(&mut min_db, &mut max_db, &mut inc_db)
        }
        .context("GetVolumeRange")?;
        Ok(format!(
            "{cur_db:+.1} dB (range {min_db:.1} to {max_db:+.1} dB, step {inc_db:.2} dB)"
        ))
    }

    pub fn get_peak(&self) -> Result<f64> {
        let meter = self
            .meter
            .as_ref()
            .ok_or_else(|| anyhow!("peak meter unavailable"))?;
        let peak = unsafe { meter.GetPeakValue() }.context("GetPeakValue")?;
        Ok(f64::from(peak).clamp(0.0, 1.0))
    }
}

#[derive(Debug, Clone)]
pub struct WasapiEndpointSig {
    pub raw_id: String,
    pub friendly_name: String,
    pub is_capture: bool,
}

fn read_friendly_name_only(dev: &IMMDevice) -> String {
    let Ok(store) = (unsafe { dev.OpenPropertyStore(STGM_READ) }) else {
        return "Audio Endpoint".to_owned();
    };
    match unsafe { store.GetValue(&PKEY_Device_FriendlyName) } {
        Ok(mut prop) => {
            let s = unsafe {
                if prop.Anonymous.Anonymous.vt == VT_LPWSTR {
                    prop.Anonymous
                        .Anonymous
                        .Anonymous
                        .pwszVal
                        .to_string()
                        .unwrap_or_else(|_| "Audio Endpoint".to_owned())
                } else {
                    "Audio Endpoint".to_owned()
                }
            };
            unsafe {
                let _ = PropVariantClear(&mut prop);
            }
            s
        }
        Err(_) => "Audio Endpoint".to_owned(),
    }
}

thread_local! {
    static WASAPI_SIG_CACHE: RefCell<Option<(Instant, Vec<WasapiEndpointSig>)>> =
        const { RefCell::new(None) };
}

/// Lightweight WASAPI enumeration for `state_signature` polling (no `IAudioEndpointVolume` /
/// `IAudioMeterInformation` COM activations), cached 300 ms per worker pass across audio drivers.
pub fn enumerate_wasapi_signatures() -> Vec<WasapiEndpointSig> {
    if let Some(cached) = WASAPI_SIG_CACHE.with(|cell| {
        let guard = cell.borrow();
        guard
            .as_ref()
            .filter(|(ts, _)| ts.elapsed() < Duration::from_millis(300))
            .map(|(_, list)| list.clone())
    }) {
        return cached;
    }

    ensure_com_initialized();
    let mut out = Vec::new();
    let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
        (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return out;
    };
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE) })
    else {
        return out;
    };
    let Ok(count) = (unsafe { collection.GetCount() }) else {
        return out;
    };

    let mut seen = HashSet::new();
    for i in 0..count {
        let Ok(dev) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Ok(raw_id) = read_device_id(&dev) else {
            continue;
        };
        if !seen.insert(raw_id.clone()) {
            continue;
        }
        let flow: EDataFlow = dev
            .cast::<IMMEndpoint>()
            .and_then(|ep| unsafe { ep.GetDataFlow() })
            .unwrap_or(eRender);
        let is_capture = flow == eCapture;
        let friendly_name = read_friendly_name_only(&dev);
        out.push(WasapiEndpointSig {
            raw_id,
            friendly_name,
            is_capture,
        });
    }

    WASAPI_SIG_CACHE.with(|cell| {
        *cell.borrow_mut() = Some((Instant::now(), out.clone()));
    });
    out
}

pub fn enumerate_wasapi_handles() -> Vec<WasapiHandle> {
    ensure_com_initialized();
    let mut out = Vec::new();
    let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
        (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return out;
    };
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE) })
    else {
        return out;
    };
    let Ok(count) = (unsafe { collection.GetCount() }) else {
        return out;
    };

    let mut seen = HashSet::new();
    for i in 0..count {
        let Ok(dev) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Ok(raw_id) = read_device_id(&dev) else {
            continue;
        };
        if !seen.insert(raw_id.clone()) {
            continue;
        }
        let flow: EDataFlow = dev
            .cast::<IMMEndpoint>()
            .and_then(|ep| unsafe { ep.GetDataFlow() })
            .unwrap_or(eRender);
        let is_capture = flow == eCapture;
        let (friendly_name, format_summary) = read_friendly_name_and_format(&dev);

        let Ok(volume) = (unsafe { dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }) else {
            continue;
        };
        let meter = unsafe { dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None) }.ok();

        out.push(WasapiHandle {
            raw_id,
            friendly_name,
            format_summary,
            is_capture,
            volume,
            meter,
        });
    }
    out
}

pub struct AudioEndpointDevice {
    info: DeviceInfo,
    handle: WasapiHandle,
}

impl Device for AudioEndpointDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn controls(&self) -> Vec<Control> {
        let mut ctrls = vec![
            Control {
                id: "volume".to_owned(),
                label: if self.handle.is_capture {
                    "Input Gain".to_owned()
                } else {
                    "Output Volume".to_owned()
                },
                group: "Audio Level".to_owned(),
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
                label: "Mute".to_owned(),
                group: "Audio Level".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "balance".to_owned(),
                label: "Stereo Balance (L / R)".to_owned(),
                group: "Channel Routing".to_owned(),
                kind: ControlKind::Slider {
                    min: -100.0,
                    max: 100.0,
                    step: 5.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "format".to_owned(),
                label: "Stream Format".to_owned(),
                group: "Hardware Info".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "db_range".to_owned(),
                label: "Hardware Level (dB)".to_owned(),
                group: "Hardware Info".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
        ];
        if self.handle.meter.is_some() {
            ctrls.push(Control {
                id: "peak".to_owned(),
                label: "Live Peak Level".to_owned(),
                group: "Signal Meter".to_owned(),
                kind: ControlKind::Meter,
                writable: false,
            });
        }
        ctrls
    }

    fn get(&mut self, id: &str) -> Result<Value> {
        match id {
            "volume" => Ok(Value::Float(self.handle.get_volume_pct()?)),
            "mute" => Ok(Value::Bool(self.handle.get_mute()?)),
            "balance" => Ok(Value::Float(self.handle.get_balance()?)),
            "format" => Ok(Value::Text(self.handle.format_summary.clone())),
            "db_range" => Ok(Value::Text(self.handle.get_db_summary()?)),
            "peak" => Ok(Value::Float(self.handle.get_peak()?)),
            other => bail!("unknown audio control '{other}'"),
        }
    }

    fn set(&mut self, id: &str, v: &Value) -> Result<()> {
        match id {
            "volume" => {
                let pct = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected numeric volume percentage"),
                };
                self.handle.set_volume_pct(pct)
            }
            "mute" => {
                let Value::Bool(mute) = v else {
                    bail!("expected boolean mute state");
                };
                self.handle.set_mute(*mute)
            }
            "balance" => {
                let bal = match v {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => bail!("expected numeric balance"),
                };
                self.handle.set_balance(bal)
            }
            other => bail!("unknown or read-only audio control '{other}'"),
        }
    }

    fn poll_ids(&self) -> Vec<String> {
        vec!["volume".to_owned(), "mute".to_owned()]
    }
}

pub struct AudioDriver;

// Safety: COM calls happen strictly on the owning manager/CLI thread.
unsafe impl Send for AudioDriver {}

impl AudioDriver {
    pub fn new() -> Self {
        ensure_com_initialized();
        Self
    }
}

impl Default for AudioDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for AudioDriver {
    fn name(&self) -> &str {
        "audio_endpoint"
    }

    fn state_signature(&mut self, _ctx: &mut ScanCtx<'_>) -> Vec<String> {
        let mut ids: Vec<String> = enumerate_wasapi_signatures()
            .into_iter()
            .map(|h| h.raw_id)
            .collect();
        ids.sort();
        ids
    }

    fn scan(&mut self, _ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>> {
        let mut out = Vec::new();
        for handle in enumerate_wasapi_handles() {
            // Yeti Nano endpoints are unified into the dedicated Blue Yeti Nano studio driver.
            if handle.friendly_name.to_ascii_lowercase().contains("yeti nano") {
                continue;
            }
            let id = format!("audio:{}", handle.raw_id);
            let role_tag = if handle.is_capture { "Input" } else { "Output" };
            let display_name = format!("{} [{role_tag}]", handle.friendly_name);
            let vendor = if handle.friendly_name.to_ascii_lowercase().contains("realtek") {
                "Realtek USB Hi-Res Audio".to_owned()
            } else {
                "Windows Core Audio".to_owned()
            };
            let status_text = format!("Active • {}", handle.format_summary);

            out.push(Box::new(AudioEndpointDevice {
                info: DeviceInfo {
                    id,
                    name: display_name,
                    vendor,
                    category: DeviceCategory::Audio,
                    vid: None,
                    pid: None,
                    firmware: Some(handle.format_summary.clone()),
                    driver: "audio_endpoint".to_owned(),
                    connected: true,
                    status_text,
                    transport: "Windows Core Audio (WASAPI)".to_owned(),
                    update_url: None,
                    update_label: None,
                },
                handle,
            }) as Box<dyn Device>);
        }
        out
    }
}
