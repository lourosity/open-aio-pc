use std::fs;
use std::path::PathBuf;

use oaio_plugin_api::{
    Control, ControlKind, DeviceCategory, DeviceInfo, Plugin, Value, export_plugin,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DemoState {
    gain: f64,
    enabled: bool,
    ops_count: i64,
}

impl Default for DemoState {
    fn default() -> Self {
        Self {
            gain: 50.0,
            enabled: true,
            ops_count: 0,
        }
    }
}

fn state_file_path() -> PathBuf {
    std::env::temp_dir().join("oaio_example_plugin_state.json")
}

pub struct DemoPlugin {
    state: DemoState,
}

impl Default for DemoPlugin {
    fn default() -> Self {
        let state = fs::read_to_string(state_file_path())
            .ok()
            .and_then(|raw| serde_json::from_str::<DemoState>(&raw).ok())
            .unwrap_or_default();
        Self { state }
    }
}

impl DemoPlugin {
    fn persist(&self) {
        if let Ok(json) = serde_json::to_string(&self.state) {
            let _ = fs::write(state_file_path(), json);
        }
    }
}

impl Plugin for DemoPlugin {
    fn name(&self) -> &str {
        "Example Demo Plugin"
    }

    fn enumerate(&mut self) -> Vec<DeviceInfo> {
        vec![DeviceInfo {
            id: "plugin:example:demo-1".to_owned(),
            name: "Demo Device".to_owned(),
            vendor: "OpenAIO".to_owned(),
            category: DeviceCategory::Other,
            vid: None,
            pid: None,
            firmware: Some("v1.0".to_owned()),
            driver: "example-plugin".to_owned(),
            connected: true,
            status_text: "Plugin Active".to_owned(),
            transport: "In-Process C ABI v1".to_owned(),
            update_url: None,
            update_label: None,
        }]
    }

    fn controls(&mut self, dev_id: &str) -> Vec<Control> {
        if dev_id != "plugin:example:demo-1" {
            return Vec::new();
        }
        vec![
            Control {
                id: "gain".to_owned(),
                label: "Demo Level".to_owned(),
                group: "Demo Controls".to_owned(),
                kind: ControlKind::Slider {
                    min: 0.0,
                    max: 100.0,
                    step: 1.0,
                    unit: "%".to_owned(),
                },
                writable: true,
            },
            Control {
                id: "enabled".to_owned(),
                label: "Demo Toggle".to_owned(),
                group: "Demo Controls".to_owned(),
                kind: ControlKind::Toggle,
                writable: true,
            },
            Control {
                id: "ops_count".to_owned(),
                label: "Write Count".to_owned(),
                group: "Diagnostics".to_owned(),
                kind: ControlKind::ReadOnly,
                writable: false,
            },
        ]
    }

    fn get(&mut self, dev_id: &str, ctrl_id: &str) -> Result<Value, String> {
        if dev_id != "plugin:example:demo-1" {
            return Err(format!("unknown device '{dev_id}'"));
        }
        match ctrl_id {
            "gain" => Ok(Value::Float(self.state.gain)),
            "enabled" => Ok(Value::Bool(self.state.enabled)),
            "ops_count" => Ok(Value::Int(self.state.ops_count)),
            other => Err(format!("unknown control '{other}'")),
        }
    }

    fn set(&mut self, dev_id: &str, ctrl_id: &str, value: Value) -> Result<(), String> {
        if dev_id != "plugin:example:demo-1" {
            return Err(format!("unknown device '{dev_id}'"));
        }
        match ctrl_id {
            "gain" => {
                let val = match value {
                    Value::Float(f) => f,
                    Value::Int(n) => n as f64,
                    _ => return Err("expected numeric value for gain".to_owned()),
                };
                self.state.gain = val.clamp(0.0, 100.0);
                self.state.ops_count += 1;
                self.persist();
                Ok(())
            }
            "enabled" => {
                let Value::Bool(b) = value else {
                    return Err("expected boolean value for enabled".to_owned());
                };
                self.state.enabled = b;
                self.state.ops_count += 1;
                self.persist();
                Ok(())
            }
            other => Err(format!("unknown or read-only control '{other}'")),
        }
    }
}

export_plugin!(DemoPlugin);
