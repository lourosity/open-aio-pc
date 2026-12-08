use std::ffi::{CStr, CString, c_char};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use libloading::{Library, Symbol};
use oaio_core::{
    Control, Device, DeviceInfo, Driver, OAIO_PLUGIN_ABI_VERSION, OaioPluginVTable,
    PluginEnvelope, ScanCtx, Settings, Value,
};

#[derive(Debug, Clone)]
pub struct PluginSummary {
    pub path: PathBuf,
    pub name: String,
    pub abi_version: u32,
    pub device_count: usize,
}

struct LoadedPlugin {
    path: PathBuf,
    plugin_name: String,
    // Kept alive for as long as any PluginDevice or table pointer uses the DLL.
    _lib: Library,
    vtable: *const OaioPluginVTable,
}

// Safety: OaioPluginVTable function pointers are thread-safe (plugin implementations protect state
// with Mutex and catch panics before crossing FFI); Library is owned by Arc and kept alive.
unsafe impl Send for LoadedPlugin {}
unsafe impl Sync for LoadedPlugin {}

impl LoadedPlugin {
    fn vtable(&self) -> &OaioPluginVTable {
        // Safety: checked non-null on load and valid for lifetime of `_lib`.
        unsafe { &*self.vtable }
    }

    fn take_owned_string(&self, ptr: *mut c_char) -> Result<String> {
        if ptr.is_null() {
            bail!("plugin returned null string pointer");
        }
        // Safety: `ptr` is valid NUL-terminated UTF-8 owned by the plugin until `free_string`.
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .map(str::to_owned)
            .context("plugin returned non-UTF-8 string")?;
        (self.vtable().free_string)(ptr);
        Ok(text)
    }

    fn enumerate(&self) -> Result<Vec<DeviceInfo>> {
        let ptr = (self.vtable().enumerate)();
        let json = self.take_owned_string(ptr)?;
        serde_json::from_str(&json).context("parse plugin enumerate JSON")
    }

    fn controls(&self, dev_id: &str) -> Result<Vec<Control>> {
        let c_dev = CString::new(dev_id).context("device id contains NUL")?;
        let ptr = (self.vtable().controls)(c_dev.as_ptr());
        let json = self.take_owned_string(ptr)?;
        serde_json::from_str(&json).context("parse plugin controls JSON")
    }

    fn get(&self, dev_id: &str, ctrl_id: &str) -> Result<Value> {
        let c_dev = CString::new(dev_id).context("device id contains NUL")?;
        let c_ctrl = CString::new(ctrl_id).context("control id contains NUL")?;
        let ptr = (self.vtable().get)(c_dev.as_ptr(), c_ctrl.as_ptr());
        let json = self.take_owned_string(ptr)?;
        let env: PluginEnvelope<Value> =
            serde_json::from_str(&json).context("parse plugin get response")?;
        match env {
            PluginEnvelope::Ok(v) => Ok(v),
            PluginEnvelope::Err(msg) => Err(anyhow!(msg)),
        }
    }

    fn set(&self, dev_id: &str, ctrl_id: &str, value: &Value) -> Result<()> {
        let c_dev = CString::new(dev_id).context("device id contains NUL")?;
        let c_ctrl = CString::new(ctrl_id).context("control id contains NUL")?;
        let val_json = serde_json::to_string(value).context("serialize Value for plugin")?;
        let c_val = CString::new(val_json).context("value JSON contains NUL")?;
        let ptr = (self.vtable().set)(c_dev.as_ptr(), c_ctrl.as_ptr(), c_val.as_ptr());
        let json = self.take_owned_string(ptr)?;
        let env: PluginEnvelope<serde_json::Value> =
            serde_json::from_str(&json).context("parse plugin set response")?;
        match env {
            PluginEnvelope::Ok(_) => Ok(()),
            PluginEnvelope::Err(msg) => Err(anyhow!(msg)),
        }
    }
}

pub struct PluginDevice {
    plugin: Arc<LoadedPlugin>,
    info: DeviceInfo,
    controls: Vec<Control>,
}

impl Device for PluginDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn controls(&self) -> Vec<Control> {
        self.controls.clone()
    }

    fn get(&mut self, id: &str) -> Result<Value> {
        self.plugin.get(&self.info.id, id)
    }

    fn set(&mut self, id: &str, v: &Value) -> Result<()> {
        self.plugin.set(&self.info.id, id, v)
    }
}

pub fn plugin_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.join("plugins"));
    }
    dirs.push(Settings::user_plugins_dir());
    dirs
}

fn load_plugin_from_path(path: &Path) -> Result<Arc<LoadedPlugin>> {
    // Safety: Loading external plugin DLLs from trusted plugin directories.
    let lib = unsafe { Library::new(path) }
        .with_context(|| format!("load plugin DLL {}", path.display()))?;
    let entry: Symbol<'_, unsafe extern "C" fn() -> *const OaioPluginVTable> =
        unsafe { lib.get(b"oaio_plugin_entry\0") }
            .with_context(|| format!("missing oaio_plugin_entry in {}", path.display()))?;
    let vtable = unsafe { entry() };
    if vtable.is_null() {
        bail!("plugin {} returned null vtable", path.display());
    }
    let abi_version = unsafe { (*vtable).abi_version };
    if abi_version != OAIO_PLUGIN_ABI_VERSION {
        bail!(
            "plugin {} ABI mismatch: expected {OAIO_PLUGIN_ABI_VERSION}, got {abi_version}",
            path.display()
        );
    }
    let name_ptr = unsafe { ((*vtable).name)() };
    let plugin_name = if name_ptr.is_null() {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("plugin")
            .to_owned()
    } else {
        unsafe { CStr::from_ptr(name_ptr) }
            .to_string_lossy()
            .into_owned()
    };

    Ok(Arc::new(LoadedPlugin {
        path: path.to_path_buf(),
        plugin_name,
        _lib: lib,
        vtable,
    }))
}

pub struct PluginDriver {
    plugins: Vec<Arc<LoadedPlugin>>,
    pub warnings: Vec<String>,
}

impl PluginDriver {
    pub fn new() -> Self {
        let mut drv = Self {
            plugins: Vec::new(),
            warnings: Vec::new(),
        };
        drv.load_all();
        drv
    }

    pub fn load_all(&mut self) {
        self.plugins.clear();
        self.warnings.clear();

        for dir in plugin_search_dirs() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let is_dll = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("dll"));
                if !is_dll {
                    continue;
                }
                match load_plugin_from_path(&path) {
                    Ok(p) => {
                        log::info!("Loaded plugin '{}' from {}", p.plugin_name, path.display());
                        self.plugins.push(p);
                    }
                    Err(e) => {
                        let msg = format!("{e}");
                        log::warn!("{msg}");
                        self.warnings.push(msg);
                    }
                }
            }
        }
    }

    pub fn summaries(&self) -> Vec<PluginSummary> {
        self.plugins
            .iter()
            .map(|p| {
                let device_count = p.enumerate().map(|v| v.len()).unwrap_or(0);
                PluginSummary {
                    path: p.path.clone(),
                    name: p.plugin_name.clone(),
                    abi_version: p.vtable().abi_version,
                    device_count,
                }
            })
            .collect()
    }
}

impl Default for PluginDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for PluginDriver {
    fn name(&self) -> &str {
        "plugin_loader"
    }

    fn reload(&mut self) -> Result<()> {
        self.load_all();
        Ok(())
    }

    fn scan(&mut self, _ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>> {
        let mut out = Vec::new();
        for plugin in &self.plugins {
            let Ok(devs) = plugin.enumerate() else {
                continue;
            };
            for info in devs {
                let controls = plugin.controls(&info.id).unwrap_or_default();
                out.push(Box::new(PluginDevice {
                    plugin: Arc::clone(plugin),
                    info,
                    controls,
                }) as Box<dyn Device>);
            }
        }
        out
    }
}
