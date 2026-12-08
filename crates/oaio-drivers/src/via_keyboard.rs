use std::collections::HashSet;
use std::ffi::CString;
use std::fs;

use anyhow::{Context, Result, anyhow, bail};
use oaio_core::{Control, ControlKind, Device, DeviceCategory, DeviceInfo, Driver, ScanCtx, Value};
use serde_json::Value as JsonValue;

pub const VIA_USAGE_PAGE: u16 = 0xFF60;
pub const VIA_USAGE: u16 = 0x0061;
pub const VIA_REPORT_LEN: usize = 32;

const CMD_GET_PROTOCOL_VERSION: u8 = 0x01;
const CMD_GET_KEYBOARD_VALUE: u8 = 0x02;
const CMD_DYNAMIC_KEYMAP_GET_KEYCODE: u8 = 0x04;
const CMD_DYNAMIC_KEYMAP_SET_KEYCODE: u8 = 0x05;
const CMD_CUSTOM_SET_VALUE: u8 = 0x07;
const CMD_CUSTOM_GET_VALUE: u8 = 0x08;
const CMD_CUSTOM_SAVE: u8 = 0x09;
const CMD_DYNAMIC_KEYMAP_GET_LAYER_COUNT: u8 = 0x11;
const CMD_UNHANDLED: u8 = 0xFF;

const KB_VAL_UPTIME: u8 = 0x01;
const KB_VAL_FIRMWARE_VERSION: u8 = 0x04;

const CHANNEL_RGB_MATRIX: u8 = 0x03;
const CHANNEL_RGBLIGHT: u8 = 0x02;

const LIGHT_BRIGHTNESS: u8 = 0x01;
const LIGHT_EFFECT: u8 = 0x02;
const LIGHT_EFFECT_SPEED: u8 = 0x03;
const LIGHT_COLOR: u8 = 0x04;

/// Build a 33-byte VIA raw HID output report (leading 0x00 report ID + 32 payload bytes).
pub fn build_via_packet(cmd: u8, args: &[u8]) -> [u8; VIA_REPORT_LEN + 1] {
    let mut buf = [0u8; VIA_REPORT_LEN + 1];
    buf[0] = 0x00;
    buf[1] = cmd;
    let copy_len = args.len().min(VIA_REPORT_LEN - 1);
    buf[2..2 + copy_len].copy_from_slice(&args[..copy_len]);
    buf
}

fn fnv1a_hex(s: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Human-readable name for basic QMK/HID keycodes; unknown codes format as `0xXXXX`.
pub fn keycode_name(code: u16) -> String {
    match code {
        0x0000 => "KC_NO".to_owned(),
        0x0001 => "KC_TRNS".to_owned(),
        0x0004..=0x001D => {
            let ch = (b'A' + (code as u8 - 0x04)) as char;
            ch.to_string()
        }
        0x001E..=0x0026 => format!("{}", code - 0x001D),
        0x0027 => "0".to_owned(),
        0x0028 => "Enter".to_owned(),
        0x0029 => "Esc".to_owned(),
        0x002A => "Bksp".to_owned(),
        0x002B => "Tab".to_owned(),
        0x002C => "Space".to_owned(),
        0x002D => "-".to_owned(),
        0x002E => "=".to_owned(),
        0x002F => "[".to_owned(),
        0x0030 => "]".to_owned(),
        0x0031 => "\\".to_owned(),
        0x0033 => ";".to_owned(),
        0x0034 => "'".to_owned(),
        0x0035 => "`".to_owned(),
        0x0036 => ",".to_owned(),
        0x0037 => ".".to_owned(),
        0x0038 => "/".to_owned(),
        0x0039 => "Caps".to_owned(),
        0x003A..=0x0045 => format!("F{}", code - 0x0039),
        0x0046 => "PrtSc".to_owned(),
        0x0047 => "ScrLk".to_owned(),
        0x0048 => "Pause".to_owned(),
        0x0049 => "Ins".to_owned(),
        0x004A => "Home".to_owned(),
        0x004B => "PgUp".to_owned(),
        0x004C => "Del".to_owned(),
        0x004D => "End".to_owned(),
        0x004E => "PgDn".to_owned(),
        0x004F => "Right".to_owned(),
        0x0050 => "Left".to_owned(),
        0x0051 => "Down".to_owned(),
        0x0052 => "Up".to_owned(),
        0x0053 => "NumLk".to_owned(),
        0x0054 => "KP/".to_owned(),
        0x0055 => "KP*".to_owned(),
        0x0056 => "KP-".to_owned(),
        0x0057 => "KP+".to_owned(),
        0x0058 => "KPEnt".to_owned(),
        0x0059..=0x0061 => format!("KP{}", code - 0x0058),
        0x0062 => "KP0".to_owned(),
        0x0063 => "KP.".to_owned(),
        0x0065 => "Menu".to_owned(),
        0x0068..=0x0073 => format!("F{}", code - 0x005B),
        0x007F => "Mute".to_owned(),
        0x0080 => "VolUp".to_owned(),
        0x0081 => "VolDn".to_owned(),
        0x00AB => "Next".to_owned(),
        0x00AC => "Prev".to_owned(),
        0x00AD => "Stop".to_owned(),
        0x00AE => "Play".to_owned(),
        0x00E0 => "LCtrl".to_owned(),
        0x00E1 => "LShift".to_owned(),
        0x00E2 => "LAlt".to_owned(),
        0x00E3 => "LGui".to_owned(),
        0x00E4 => "RCtrl".to_owned(),
        0x00E5 => "RShift".to_owned(),
        0x00E6 => "RAlt".to_owned(),
        0x00E7 => "RGui".to_owned(),
        0x5220..=0x522F => format!("Fn(L{})", code & 0x0F),
        other => format!("0x{other:04X}"),
    }
}

/// Curated list of standard QMK keycodes for the GUI key picker.
pub fn common_keycodes() -> Vec<(u16, String)> {
    let mut list = Vec::new();
    list.push((0x0000, "KC_NO".to_owned()));
    list.push((0x0001, "KC_TRNS".to_owned()));
    for c in 0x0004u16..=0x001D {
        list.push((c, keycode_name(c)));
    }
    for c in 0x001Eu16..=0x0027 {
        list.push((c, keycode_name(c)));
    }
    for c in 0x0028u16..=0x0063 {
        if !matches!(c, 0x0032 | 0x0064) {
            list.push((c, keycode_name(c)));
        }
    }
    for c in 0x0068u16..=0x0073 {
        list.push((c, keycode_name(c)));
    }
    for c in [0x007Fu16, 0x0080, 0x0081, 0x00AB, 0x00AC, 0x00AD, 0x00AE] {
        list.push((c, keycode_name(c)));
    }
    for c in 0x00E0u16..=0x00E7 {
        list.push((c, keycode_name(c)));
    }
    for c in 0x5220u16..=0x5223 {
        list.push((c, keycode_name(c)));
    }
    list
}

fn via_xfer_dev(dev: &hidapi::HidDevice, cmd: u8, args: &[u8]) -> Result<[u8; VIA_REPORT_LEN]> {
    let req = build_via_packet(cmd, args);
    dev.write(&req).context("write VIA HID packet")?;

    let mut raw = [0u8; VIA_REPORT_LEN + 1];
    let n = dev
        .read_timeout(&mut raw, 500)
        .context("read VIA HID response")?;
    if n == 0 {
        bail!("VIA command 0x{cmd:02X} timed out");
    }
    let slice = if n == VIA_REPORT_LEN + 1 && raw[0] == 0 {
        &raw[1..=VIA_REPORT_LEN]
    } else {
        &raw[..n.min(VIA_REPORT_LEN)]
    };
    let mut out = [0u8; VIA_REPORT_LEN];
    out[..slice.len()].copy_from_slice(slice);
    if out[0] == CMD_UNHANDLED {
        bail!("VIA command 0x{cmd:02X} unhandled");
    }
    Ok(out)
}

fn via_xfer(path: &CString, cmd: u8, args: &[u8]) -> Result<[u8; VIA_REPORT_LEN]> {
    let api = hidapi::HidApi::new().context("create hidapi instance")?;
    let dev = api.open_path(path).context("open VIA raw HID path")?;
    via_xfer_dev(&dev, cmd, args)
}

fn parse_via_definition(path: &str) -> Result<(u8, u8)> {
    let content =
        fs::read_to_string(path).with_context(|| format!("read VIA definition {path}"))?;
    let parsed: JsonValue =
        serde_json::from_str(&content).with_context(|| format!("parse VIA JSON {path}"))?;
    let matrix = parsed
        .get("matrix")
        .ok_or_else(|| anyhow!("VIA definition missing 'matrix' object"))?;
    let rows = matrix
        .get("rows")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow!("VIA definition missing 'matrix.rows'"))?;
    let cols = matrix
        .get("cols")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow!("VIA definition missing 'matrix.cols'"))?;
    let rows_u8 = u8::try_from(rows).context("matrix.rows out of u8 range")?;
    let cols_u8 = u8::try_from(cols).context("matrix.cols out of u8 range")?;
    if rows_u8 == 0 || cols_u8 == 0 {
        bail!("matrix dimensions must be non-zero");
    }
    Ok((rows_u8, cols_u8))
}

pub struct ViaKeyboardDevice {
    info: DeviceInfo,
    path: CString,
    cached_dev: Option<hidapi::HidDevice>,
    protocol_version: u16,
    layers: u8,
    rgb_channel: Option<u8>,
    matrix: Option<(u8, u8)>,
    definition_path: Option<String>,
    cached_brightness: u8,
}

impl ViaKeyboardDevice {
    fn probe_channel(path: &CString, channel: u8) -> bool {
        via_xfer(path, CMD_CUSTOM_GET_VALUE, &[channel, LIGHT_BRIGHTNESS]).is_ok()
    }

    fn with_dev<T>(&mut self, mut f: impl FnMut(&hidapi::HidDevice) -> Result<T>) -> Result<T> {
        let had_cached = self.cached_dev.is_some();
        let dev = match self.cached_dev.take() {
            Some(d) => d,
            None => {
                let api = hidapi::HidApi::new().context("create hidapi instance")?;
                api.open_path(&self.path).context("open VIA raw HID path")?
            }
        };
        match f(&dev) {
            Ok(v) => {
                self.cached_dev = Some(dev);
                Ok(v)
            }
            Err(first_err) => {
                drop(dev);
                if !had_cached {
                    return Err(first_err);
                }
                let api = hidapi::HidApi::new().context("create hidapi instance")?;
                let fresh = api.open_path(&self.path).context("open VIA raw HID path")?;
                let v = f(&fresh)?;
                self.cached_dev = Some(fresh);
                Ok(v)
            }
        }
    }

    fn xfer(&mut self, cmd: u8, args: &[u8]) -> Result<[u8; VIA_REPORT_LEN]> {
        self.with_dev(|dev| via_xfer_dev(dev, cmd, args))
    }

    fn custom_get(&mut self, value_id: u8) -> Result<[u8; VIA_REPORT_LEN]> {
        let ch = self
            .rgb_channel
            .ok_or_else(|| anyhow!("keyboard has no VIA lighting channel"))?;
        self.xfer(CMD_CUSTOM_GET_VALUE, &[ch, value_id])
    }

    fn custom_set(&mut self, value_id: u8, payload: &[u8]) -> Result<()> {
        let ch = self
            .rgb_channel
            .ok_or_else(|| anyhow!("keyboard has no VIA lighting channel"))?;
        let mut args = Vec::with_capacity(2 + payload.len());
        args.push(ch);
        args.push(value_id);
        args.extend_from_slice(payload);
        let _ = self.xfer(CMD_CUSTOM_SET_VALUE, &args)?;
        Ok(())
    }

    fn read_keymap(&mut self, rows: u8, cols: u8) -> Result<Vec<u16>> {
        let layers = self.layers;
        self.with_dev(|dev| {
            let mut grid =
                Vec::with_capacity(usize::from(layers) * usize::from(rows) * usize::from(cols));
            for layer in 0..layers {
                for row in 0..rows {
                    for col in 0..cols {
                        let resp =
                            via_xfer_dev(dev, CMD_DYNAMIC_KEYMAP_GET_KEYCODE, &[layer, row, col])?;
                        let keycode = u16::from_be_bytes([resp[4], resp[5]]);
                        grid.push(keycode);
                    }
                }
            }
            Ok(grid)
        })
    }

    fn write_keymap_diff(&mut self, rows: u8, cols: u8, new_grid: &[u16]) -> Result<()> {
        let expected = usize::from(self.layers) * usize::from(rows) * usize::from(cols);
        if new_grid.len() != expected {
            bail!(
                "keymap length {} does not match {}x{}x{} ({expected})",
                new_grid.len(),
                self.layers,
                rows,
                cols
            );
        }
        let current = self.read_keymap(rows, cols)?;
        let layers = self.layers;
        self.with_dev(|dev| {
            for layer in 0..layers {
                for row in 0..rows {
                    for col in 0..cols {
                        let idx = (usize::from(layer) * usize::from(rows) + usize::from(row))
                            * usize::from(cols)
                            + usize::from(col);
                        if new_grid[idx] != current[idx] {
                            let bytes = new_grid[idx].to_be_bytes();
                            let _ = via_xfer_dev(
                                dev,
                                CMD_DYNAMIC_KEYMAP_SET_KEYCODE,
                                &[layer, row, col, bytes[0], bytes[1]],
                            )?;
                        }
                    }
                }
            }
            Ok(())
        })
    }
}

impl Device for ViaKeyboardDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn controls(&self) -> Vec<Control> {
        let mut ctrls = vec![
            Control {
                id: "protocol_version".to_owned(),
                label: "VIA Protocol".to_owned(),
                group: "Device Info".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "firmware_version".to_owned(),
                label: "Firmware Version".to_owned(),
                group: "Device Info".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
            Control {
                id: "uptime".to_owned(),
                label: "Uptime".to_owned(),
                group: "Device Info".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
        ];

        if self.rgb_channel.is_some() {
            ctrls.extend([
                Control {
                    id: "brightness".to_owned(),
                    label: "Brightness".to_owned(),
                    group: "Lighting".to_owned(),
                    kind: ControlKind::Slider {
                        min: 0.0,
                        max: 255.0,
                        step: 1.0,
                        unit: String::new(),
                    },
                    writable: true,
                },
                Control {
                    id: "effect".to_owned(),
                    label: "Effect".to_owned(),
                    group: "Lighting".to_owned(),
                    kind: ControlKind::Slider {
                        min: 0.0,
                        max: 45.0,
                        step: 1.0,
                        unit: String::new(),
                    },
                    writable: true,
                },
                Control {
                    id: "speed".to_owned(),
                    label: "Effect Speed".to_owned(),
                    group: "Lighting".to_owned(),
                    kind: ControlKind::Slider {
                        min: 0.0,
                        max: 255.0,
                        step: 1.0,
                        unit: String::new(),
                    },
                    writable: true,
                },
                Control {
                    id: "color".to_owned(),
                    label: "Color".to_owned(),
                    group: "Lighting".to_owned(),
                    kind: ControlKind::Color,
                    writable: true,
                },
                Control {
                    id: "save_lighting".to_owned(),
                    label: "Save lighting".to_owned(),
                    group: "Lighting".to_owned(),
                    kind: ControlKind::Action,
                    writable: true,
                },
            ]);
        }

        ctrls.push(Control {
            id: "load_via_definition".to_owned(),
            label: "Load VIA definition JSON…".to_owned(),
            group: "Keymap".to_owned(),
            kind: ControlKind::Action,
            writable: true,
        });
        if let Some((rows, cols)) = self.matrix {
            ctrls.push(Control {
                id: "keymap".to_owned(),
                label: "Keymap".to_owned(),
                group: "Keymap".to_owned(),
                kind: ControlKind::KeyGrid {
                    layers: self.layers,
                    rows,
                    cols,
                    slot_labels: Vec::new(),
                },
                writable: true,
            });
        }
        ctrls
    }

    fn get(&mut self, id: &str) -> Result<Value> {
        match id {
            "protocol_version" => Ok(Value::Text(format!(
                "v{}.{:02}",
                (self.protocol_version >> 8) as u8,
                self.protocol_version as u8
            ))),
            "firmware_version" => {
                let resp = self.xfer(CMD_GET_KEYBOARD_VALUE, &[KB_VAL_FIRMWARE_VERSION])?;
                let fw = u32::from_be_bytes([resp[2], resp[3], resp[4], resp[5]]);
                Ok(Value::Text(format!("0x{fw:08X}")))
            }
            "uptime" => {
                let resp = self.xfer(CMD_GET_KEYBOARD_VALUE, &[KB_VAL_UPTIME])?;
                let secs = u32::from_be_bytes([resp[2], resp[3], resp[4], resp[5]]) / 1000;
                Ok(Value::Text(format!("{secs} s")))
            }
            "brightness" => {
                let resp = self.custom_get(LIGHT_BRIGHTNESS)?;
                self.cached_brightness = resp[3];
                Ok(Value::Int(i64::from(resp[3])))
            }
            "effect" => {
                let resp = self.custom_get(LIGHT_EFFECT)?;
                Ok(Value::Int(i64::from(resp[3])))
            }
            "speed" => {
                let resp = self.custom_get(LIGHT_EFFECT_SPEED)?;
                Ok(Value::Int(i64::from(resp[3])))
            }
            "color" => {
                let resp = self.custom_get(LIGHT_COLOR)?;
                Ok(Value::Color {
                    h: resp[3],
                    s: resp[4],
                    v: self.cached_brightness.max(128),
                })
            }
            "load_via_definition" => Ok(Value::Text(
                self.definition_path.clone().unwrap_or_default(),
            )),
            "keymap" => {
                let (rows, cols) = self
                    .matrix
                    .ok_or_else(|| anyhow!("load a VIA definition JSON first"))?;
                Ok(Value::Grid(self.read_keymap(rows, cols)?))
            }
            other => bail!("unknown VIA control '{other}'"),
        }
    }

    fn set(&mut self, id: &str, v: &Value) -> Result<()> {
        match id {
            "brightness" => {
                let val = match v {
                    Value::Int(n) => (*n).clamp(0, 255) as u8,
                    Value::Float(f) => f.round().clamp(0.0, 255.0) as u8,
                    _ => bail!("expected brightness 0..=255"),
                };
                self.custom_set(LIGHT_BRIGHTNESS, &[val])?;
                self.cached_brightness = val;
                Ok(())
            }
            "effect" => {
                let val = match v {
                    Value::Int(n) => (*n).clamp(0, 255) as u8,
                    Value::Float(f) => f.round().clamp(0.0, 255.0) as u8,
                    _ => bail!("expected effect index"),
                };
                self.custom_set(LIGHT_EFFECT, &[val])
            }
            "speed" => {
                let val = match v {
                    Value::Int(n) => (*n).clamp(0, 255) as u8,
                    Value::Float(f) => f.round().clamp(0.0, 255.0) as u8,
                    _ => bail!("expected speed 0..=255"),
                };
                self.custom_set(LIGHT_EFFECT_SPEED, &[val])
            }
            "color" => {
                let Value::Color { h, s, v: val } = v else {
                    bail!("expected Color value");
                };
                self.custom_set(LIGHT_COLOR, &[*h, *s])?;
                self.custom_set(LIGHT_BRIGHTNESS, &[*val])?;
                self.cached_brightness = *val;
                Ok(())
            }
            "save_lighting" => {
                let ch = self
                    .rgb_channel
                    .ok_or_else(|| anyhow!("keyboard has no VIA lighting channel"))?;
                let _ = self.xfer(CMD_CUSTOM_SAVE, &[ch])?;
                Ok(())
            }
            "load_via_definition" => {
                let path = match v {
                    Value::Text(p) if !p.trim().is_empty() => p.clone(),
                    Value::Bool(true) => {
                        let picked = std::thread::spawn(|| {
                            rfd::FileDialog::new()
                                .add_filter("VIA JSON", &["json"])
                                .pick_file()
                        })
                        .join()
                        .map_err(|_| anyhow!("file dialog thread panicked"))?;
                        let Some(pb) = picked else {
                            bail!("file selection cancelled");
                        };
                        pb.to_string_lossy().into_owned()
                    }
                    _ => bail!("expected VIA definition JSON file path"),
                };
                let (rows, cols) = parse_via_definition(&path)?;
                self.matrix = Some((rows, cols));
                self.definition_path = Some(path);
                Ok(())
            }
            "keymap" => {
                let (rows, cols) = self
                    .matrix
                    .ok_or_else(|| anyhow!("load a VIA definition JSON first"))?;
                let Value::Grid(grid) = v else {
                    bail!("expected Grid value");
                };
                self.write_keymap_diff(rows, cols, grid)
            }
            other => bail!("unknown or read-only VIA control '{other}'"),
        }
    }
}

pub struct ViaKeyboardDriver;

impl ViaKeyboardDriver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ViaKeyboardDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for ViaKeyboardDriver {
    fn name(&self) -> &str {
        "via_keyboard"
    }

    fn scan(&mut self, ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>> {
        let mut devices = Vec::new();
        let mut seen_ids = HashSet::new();

        for dev_info in ctx.hid.device_list() {
            if dev_info.usage_page() != VIA_USAGE_PAGE || dev_info.usage() != VIA_USAGE {
                continue;
            }
            let path_c = dev_info.path().to_owned();
            let Ok(proto_resp) = via_xfer(&path_c, CMD_GET_PROTOCOL_VERSION, &[]) else {
                continue;
            };
            let protocol_version = u16::from_be_bytes([proto_resp[1], proto_resp[2]]);
            let layers = via_xfer(&path_c, CMD_DYNAMIC_KEYMAP_GET_LAYER_COUNT, &[])
                .map(|r| r[1].clamp(1, 16))
                .unwrap_or(4);

            let rgb_channel = if ViaKeyboardDevice::probe_channel(&path_c, CHANNEL_RGB_MATRIX) {
                Some(CHANNEL_RGB_MATRIX)
            } else if ViaKeyboardDevice::probe_channel(&path_c, CHANNEL_RGBLIGHT) {
                Some(CHANNEL_RGBLIGHT)
            } else {
                None
            };

            let vid = dev_info.vendor_id();
            let pid = dev_info.product_id();
            let path_str = path_c.to_string_lossy().into_owned();
            let serial = dev_info
                .serial_number()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| fnv1a_hex(&path_str));
            let id = format!("via:{vid:04X}:{pid:04X}:{serial}");
            if seen_ids.contains(&id) {
                continue;
            }
            seen_ids.insert(id.clone());

            let name = dev_info
                .product_string()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("VIA Keyboard ({vid:04X}:{pid:04X})"));
            let vendor = dev_info
                .manufacturer_string()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "QMK/VIA".to_owned());

            devices.push(Box::new(ViaKeyboardDevice {
                info: DeviceInfo {
                    id,
                    name,
                    vendor,
                    category: DeviceCategory::Keyboard,
                    vid: Some(vid),
                    pid: Some(pid),
                    firmware: Some(format!(
                        "VIA v{}.{:02}",
                        (protocol_version >> 8) as u8,
                        protocol_version as u8
                    )),
                    driver: "via_keyboard".to_owned(),
                    connected: true,
                    status_text: "Connected (QMK / VIA Raw HID)".to_owned(),
                    transport: "USB Raw HID (0xFF60:0x0061)".to_owned(),
                    update_url: Some("https://usevia.app/".to_owned()),
                    update_label: Some("Open VIA Web Configurator".to_owned()),
                },
                path: path_c,
                cached_dev: None,
                protocol_version,
                layers,
                rgb_channel,
                matrix: None,
                definition_path: None,
                cached_brightness: 255,
            }) as Box<dyn Device>);
        }

        devices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn via_protocol_version_packet_is_33_bytes() {
        let pkt = build_via_packet(CMD_GET_PROTOCOL_VERSION, &[]);
        assert_eq!(pkt.len(), 33);
        assert_eq!(pkt[0], 0x00);
        assert_eq!(pkt[1], 0x01);
        assert!(pkt[2..].iter().all(|&b| b == 0));
    }
}
