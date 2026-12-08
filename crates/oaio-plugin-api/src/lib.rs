use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

/// C ABI version expected between the OpenAIO host and external plugin DLLs.
pub const OAIO_PLUGIN_ABI_VERSION: u32 = 1;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DeviceCategory {
    Mouse,
    Keyboard,
    Wheel,
    Audio,
    Headset,
    Cooling,
    Other,
}

impl DeviceCategory {
    pub fn display_group(self) -> &'static str {
        match self {
            Self::Mouse => "Mice",
            Self::Keyboard => "Keyboards",
            Self::Wheel => "Racing Wheels",
            Self::Audio => "Microphones & Audio",
            Self::Headset => "Headphones & EQ",
            Self::Cooling => "Cooling & Fans",
            Self::Other => "Plugins & Other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub category: DeviceCategory,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub firmware: Option<String>,
    pub driver: String,
    #[serde(default = "default_true")]
    pub connected: bool,
    #[serde(default)]
    pub status_text: String,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub update_url: Option<String>,
    #[serde(default)]
    pub update_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlKind {
    Toggle,
    Slider {
        min: f64,
        max: f64,
        step: f64,
        unit: String,
    },
    Choice {
        options: Vec<(String, String)>,
    },
    ReadOnly,
    Meter,
    Action,
    Color,
    KeyGrid {
        layers: u8,
        rows: u8,
        cols: u8,
        #[serde(default)]
        slot_labels: Vec<String>,
    },
    Eq,
    HallEffect {
        modes: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Control {
    pub id: String,
    pub label: String,
    pub group: String,
    pub kind: ControlKind,
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqFilter {
    pub enabled: bool,
    /// `"PK"` (peaking), `"LSC"` (low shelf), `"HSC"` (high shelf), or `"HPQ"` (high-pass).
    pub kind: String,
    pub freq_hz: f64,
    pub gain_db: f64,
    pub q: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EqConfig {
    pub preamp_db: f64,
    pub filters: Vec<EqFilter>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeKeyTravel {
    pub slot: u8,
    pub label: String,
    /// `"normal"`, `"rapid"`, `"continuous"`, or raw `"raw:<n>"`
    pub trigger: String,
    pub actuation_mm: f64,
    pub press_mm: f64,
    pub release_mm: f64,
    pub upper_deadzone_mm: f64,
    pub lower_deadzone_mm: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HeTravelConfig {
    pub active_mode: u8,
    pub keys: Vec<HeKeyTravel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Color { h: u8, s: u8, v: u8 },
    Grid(Vec<u16>),
    Eq(EqConfig),
    HeTravel(HeTravelConfig),
}

/// JSON envelope returned by plugin `get` and `set` FFI entry points:
/// `{"ok": ...}` or `{"err": "..."}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginEnvelope<T> {
    Ok(T),
    Err(String),
}

/// C-compatible plugin vtable exported by `oaio_plugin_entry`.
#[repr(C)]
pub struct OaioPluginVTable {
    pub abi_version: u32,
    pub name: extern "C" fn() -> *const c_char,
    pub enumerate: extern "C" fn() -> *mut c_char,
    pub controls: extern "C" fn(dev: *const c_char) -> *mut c_char,
    pub get: extern "C" fn(dev: *const c_char, ctrl: *const c_char) -> *mut c_char,
    pub set: extern "C" fn(
        dev: *const c_char,
        ctrl: *const c_char,
        value_json: *const c_char,
    ) -> *mut c_char,
    pub free_string: extern "C" fn(*mut c_char),
}

// Safety: OaioPluginVTable contains only a version integer and stateless function pointers.
unsafe impl Send for OaioPluginVTable {}
unsafe impl Sync for OaioPluginVTable {}

/// Trait implemented by Rust plugins and exposed over FFI via [`export_plugin!`].
pub trait Plugin: Send + Default + 'static {
    fn name(&self) -> &str;
    fn enumerate(&mut self) -> Vec<DeviceInfo>;
    fn controls(&mut self, dev_id: &str) -> Vec<Control>;
    fn get(&mut self, dev_id: &str, ctrl_id: &str) -> Result<Value, String>;
    fn set(&mut self, dev_id: &str, ctrl_id: &str, value: Value) -> Result<(), String>;
}

#[doc(hidden)]
pub mod ffi_helpers {
    use super::*;

    pub fn to_c_string_ptr(s: &str) -> *mut c_char {
        let sanitized = s.replace('\0', "");
        CString::new(sanitized)
            .unwrap_or_else(|_| CString::new("").unwrap_or_default())
            .into_raw()
    }

    pub fn json_ptr<T: Serialize>(value: &T) -> *mut c_char {
        let json = serde_json::to_string(value)
            .unwrap_or_else(|e| format!(r#"{{"err":"serialization error: {e}"}}"#));
        to_c_string_ptr(&json)
    }

    pub fn err_envelope_ptr(msg: &str) -> *mut c_char {
        json_ptr(&PluginEnvelope::<serde_json::Value>::Err(msg.to_owned()))
    }

    /// # Safety
    /// `ptr` must be null or point to a valid NUL-terminated UTF-8 C string.
    pub unsafe fn read_c_str(ptr: *const c_char) -> Result<String, String> {
        if ptr.is_null() {
            return Err("null string pointer passed to plugin".to_owned());
        }
        // Safety: caller guarantees `ptr` is valid and NUL-terminated.
        let cstr = unsafe { CStr::from_ptr(ptr) };
        cstr.to_str()
            .map(str::to_owned)
            .map_err(|e| format!("invalid UTF-8 string argument: {e}"))
    }

    pub fn call_name<P: Plugin>(
        state: &OnceLock<Mutex<P>>,
        cached: &OnceLock<CString>,
    ) -> *const c_char {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let cs = cached.get_or_init(|| {
                let lock = state.get_or_init(|| Mutex::new(P::default()));
                let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                let sanitized = guard.name().replace('\0', "");
                CString::new(sanitized).unwrap_or_default()
            });
            cs.as_ptr()
        }));
        match result {
            Ok(ptr) => ptr,
            Err(_) => c"plugin-panic".as_ptr(),
        }
    }

    pub fn call_enumerate<P: Plugin>(state: &OnceLock<Mutex<P>>) -> *mut c_char {
        match catch_unwind(AssertUnwindSafe(|| {
            let lock = state.get_or_init(|| Mutex::new(P::default()));
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let devs = guard.enumerate();
            json_ptr(&devs)
        })) {
            Ok(ptr) => ptr,
            Err(_) => to_c_string_ptr("[]"),
        }
    }

    /// # Safety
    /// `dev` must be null or point to a valid NUL-terminated UTF-8 C string.
    pub unsafe fn call_controls<P: Plugin>(
        state: &OnceLock<Mutex<P>>,
        dev: *const c_char,
    ) -> *mut c_char {
        match catch_unwind(AssertUnwindSafe(|| {
            // Safety: host passes valid NUL-terminated C string or null.
            let Ok(dev_id) = (unsafe { read_c_str(dev) }) else {
                return to_c_string_ptr("[]");
            };
            let lock = state.get_or_init(|| Mutex::new(P::default()));
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let ctrls = guard.controls(&dev_id);
            json_ptr(&ctrls)
        })) {
            Ok(ptr) => ptr,
            Err(_) => to_c_string_ptr("[]"),
        }
    }

    /// # Safety
    /// `dev` and `ctrl` must be null or point to valid NUL-terminated UTF-8 C strings.
    pub unsafe fn call_get<P: Plugin>(
        state: &OnceLock<Mutex<P>>,
        dev: *const c_char,
        ctrl: *const c_char,
    ) -> *mut c_char {
        match catch_unwind(AssertUnwindSafe(|| {
            // Safety: host passes valid NUL-terminated C strings or null.
            let dev_id = match unsafe { read_c_str(dev) } {
                Ok(s) => s,
                Err(e) => return err_envelope_ptr(&e),
            };
            // Safety: host passes valid NUL-terminated C strings or null.
            let ctrl_id = match unsafe { read_c_str(ctrl) } {
                Ok(s) => s,
                Err(e) => return err_envelope_ptr(&e),
            };
            let lock = state.get_or_init(|| Mutex::new(P::default()));
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let env = match guard.get(&dev_id, &ctrl_id) {
                Ok(v) => PluginEnvelope::Ok(v),
                Err(e) => PluginEnvelope::Err(e),
            };
            json_ptr(&env)
        })) {
            Ok(ptr) => ptr,
            Err(_) => err_envelope_ptr("plugin panicked during get"),
        }
    }

    /// # Safety
    /// `dev`, `ctrl`, and `value_json` must be null or point to valid NUL-terminated UTF-8 C strings.
    pub unsafe fn call_set<P: Plugin>(
        state: &OnceLock<Mutex<P>>,
        dev: *const c_char,
        ctrl: *const c_char,
        value_json: *const c_char,
    ) -> *mut c_char {
        match catch_unwind(AssertUnwindSafe(|| {
            // Safety: host passes valid NUL-terminated C strings or null.
            let dev_id = match unsafe { read_c_str(dev) } {
                Ok(s) => s,
                Err(e) => return err_envelope_ptr(&e),
            };
            // Safety: host passes valid NUL-terminated C strings or null.
            let ctrl_id = match unsafe { read_c_str(ctrl) } {
                Ok(s) => s,
                Err(e) => return err_envelope_ptr(&e),
            };
            // Safety: host passes valid NUL-terminated C strings or null.
            let raw_val = match unsafe { read_c_str(value_json) } {
                Ok(s) => s,
                Err(e) => return err_envelope_ptr(&e),
            };
            let value: Value = match serde_json::from_str(&raw_val) {
                Ok(v) => v,
                Err(e) => return err_envelope_ptr(&format!("invalid Value JSON: {e}")),
            };
            let lock = state.get_or_init(|| Mutex::new(P::default()));
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let env = match guard.set(&dev_id, &ctrl_id, value) {
                Ok(()) => PluginEnvelope::Ok(serde_json::Value::Null),
                Err(e) => PluginEnvelope::Err(e),
            };
            json_ptr(&env)
        })) {
            Ok(ptr) => ptr,
            Err(_) => err_envelope_ptr("plugin panicked during set"),
        }
    }

    /// # Safety
    /// `ptr` must be null or have been allocated by `to_c_string_ptr` in this plugin DLL.
    pub unsafe fn call_free_string(ptr: *mut c_char) {
        if ptr.is_null() {
            return;
        }
        let _ = catch_unwind(AssertUnwindSafe(|| {
            // Safety: `ptr` was allocated by `CString::into_raw` inside this DLL.
            unsafe {
                drop(CString::from_raw(ptr));
            }
        }));
    }
}

/// Export a [`Plugin`] implementation as an OpenAIO plugin DLL entry point.
#[macro_export]
macro_rules! export_plugin {
    ($plugin_ty:ty) => {
        static OAIO_PLUGIN_STATE: ::std::sync::OnceLock<::std::sync::Mutex<$plugin_ty>> =
            ::std::sync::OnceLock::new();
        static OAIO_PLUGIN_NAME: ::std::sync::OnceLock<::std::ffi::CString> =
            ::std::sync::OnceLock::new();

        extern "C" fn __oaio_name() -> *const ::std::ffi::c_char {
            $crate::ffi_helpers::call_name::<$plugin_ty>(&OAIO_PLUGIN_STATE, &OAIO_PLUGIN_NAME)
        }

        extern "C" fn __oaio_enumerate() -> *mut ::std::ffi::c_char {
            $crate::ffi_helpers::call_enumerate::<$plugin_ty>(&OAIO_PLUGIN_STATE)
        }

        extern "C" fn __oaio_controls(
            dev: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            // Safety: FFI caller passes NUL-terminated C string or null.
            unsafe { $crate::ffi_helpers::call_controls::<$plugin_ty>(&OAIO_PLUGIN_STATE, dev) }
        }

        extern "C" fn __oaio_get(
            dev: *const ::std::ffi::c_char,
            ctrl: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            // Safety: FFI caller passes NUL-terminated C strings or null.
            unsafe { $crate::ffi_helpers::call_get::<$plugin_ty>(&OAIO_PLUGIN_STATE, dev, ctrl) }
        }

        extern "C" fn __oaio_set(
            dev: *const ::std::ffi::c_char,
            ctrl: *const ::std::ffi::c_char,
            value_json: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            // Safety: FFI caller passes NUL-terminated C strings or null.
            unsafe {
                $crate::ffi_helpers::call_set::<$plugin_ty>(
                    &OAIO_PLUGIN_STATE,
                    dev,
                    ctrl,
                    value_json,
                )
            }
        }

        extern "C" fn __oaio_free_string(ptr: *mut ::std::ffi::c_char) {
            // Safety: FFI caller passes pointer returned by this plugin or null.
            unsafe {
                $crate::ffi_helpers::call_free_string(ptr);
            }
        }

        static OAIO_PLUGIN_VTABLE: $crate::OaioPluginVTable = $crate::OaioPluginVTable {
            abi_version: $crate::OAIO_PLUGIN_ABI_VERSION,
            name: __oaio_name,
            enumerate: __oaio_enumerate,
            controls: __oaio_controls,
            get: __oaio_get,
            set: __oaio_set,
            free_string: __oaio_free_string,
        };

        #[unsafe(no_mangle)]
        #[allow(clippy::missing_safety_doc)]
        pub extern "C" fn oaio_plugin_entry() -> *const $crate::OaioPluginVTable {
            &OAIO_PLUGIN_VTABLE
        }
    };
}
