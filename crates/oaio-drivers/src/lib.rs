pub mod audio_endpoint;
pub mod autoclicker;
pub mod eq_apo;
pub mod forza_telemetry;
pub mod hid_win;
pub mod logitech_g29;
pub mod nuphy_he;
pub mod plugin_loader;
pub mod razer;
pub mod system_info;
pub mod tray_win;
pub mod updater;
pub mod via_keyboard;
pub mod yeti_nano;

use oaio_core::Driver;

pub fn create_default_drivers() -> anyhow::Result<Vec<Box<dyn Driver>>> {
    Ok(vec![
        Box::new(razer::RazerDriver::new()),
        Box::new(nuphy_he::NuPhyHeDriver::new()),
        Box::new(via_keyboard::ViaKeyboardDriver::new()),
        Box::new(logitech_g29::LogitechG29Driver::new()),
        Box::new(yeti_nano::YetiNanoDriver::new()),
        Box::new(eq_apo::EqApoDriver::new()),
        Box::new(audio_endpoint::AudioDriver::new()),
        Box::new(plugin_loader::PluginDriver::new()),
    ])
}
