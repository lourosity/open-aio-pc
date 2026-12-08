use oaio_plugin_api::{Control, DeviceInfo, Value};

/// Context passed to each [`Driver`] during scanning and hotplug checks.
pub struct ScanCtx<'a> {
    pub hid: &'a hidapi::HidApi,
}

/// A single controllable peripheral or virtual device (audio endpoint, EqAPO, plugin device).
pub trait Device: Send {
    fn info(&self) -> DeviceInfo;
    fn controls(&self) -> Vec<Control>;
    fn get(&mut self, id: &str) -> anyhow::Result<Value>;
    fn set(&mut self, id: &str, v: &Value) -> anyhow::Result<()>;

    /// Read-only control IDs to refresh periodically (e.g. battery %, charging state).
    fn poll_ids(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Driver backend responsible for discovering devices of a given family or subsystem.
pub trait Driver: Send {
    fn name(&self) -> &str;
    fn scan(&mut self, ctx: &mut ScanCtx<'_>) -> Vec<Box<dyn Device>>;

    /// Lightweight snapshot of non-HID resources (such as active audio endpoint IDs)
    /// used to decide whether a full rescan is needed.
    fn state_signature(&mut self, _ctx: &mut ScanCtx<'_>) -> Vec<String> {
        Vec::new()
    }

    /// Reload dynamic resources (used by the plugin loader).
    fn reload(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}
