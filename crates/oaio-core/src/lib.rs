pub mod manager;
pub mod settings;
pub mod traits;

pub use manager::{Command, DeviceManager, Event};
pub use oaio_plugin_api::*;
pub use settings::{
    AutoClickerSettings, AutoProfileRule, Settings, is_start_minimized_enabled,
    is_start_with_windows_enabled, set_start_with_windows, set_start_with_windows_args,
};
pub use traits::{Device, Driver, ScanCtx};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_and_control_kind_serde_round_trip() {
        let kinds = vec![
            ControlKind::Toggle,
            ControlKind::Slider {
                min: 100.0,
                max: 30000.0,
                step: 50.0,
                unit: "DPI".to_owned(),
            },
            ControlKind::Choice {
                options: vec![
                    ("1000".to_owned(), "1000 Hz".to_owned()),
                    ("500".to_owned(), "500 Hz".to_owned()),
                ],
            },
            ControlKind::ReadOnly,
            ControlKind::Meter,
            ControlKind::Action,
            ControlKind::Color,
            ControlKind::KeyGrid {
                layers: 4,
                rows: 6,
                cols: 16,
                slot_labels: vec!["Esc".to_owned(), "F1".to_owned()],
            },
            ControlKind::Eq,
            ControlKind::HallEffect { modes: 3 },
        ];
        let kind_json = serde_json::to_string(&kinds).expect("serialize ControlKind");
        let parsed_kinds: Vec<ControlKind> =
            serde_json::from_str(&kind_json).expect("deserialize ControlKind");
        assert_eq!(parsed_kinds, kinds);

        let values = vec![
            Value::Bool(true),
            Value::Int(1600),
            Value::Float(0.75),
            Value::Text("v1.02".to_owned()),
            Value::Color {
                h: 128,
                s: 255,
                v: 200,
            },
            Value::Grid(vec![0x0004, 0x0005, 0x0028]),
            Value::Eq(EqConfig {
                preamp_db: -4.2,
                filters: vec![
                    EqFilter {
                        enabled: true,
                        kind: "PK".to_owned(),
                        freq_hz: 105.0,
                        gain_db: 3.5,
                        q: 0.71,
                    },
                    EqFilter {
                        enabled: false,
                        kind: "HSC".to_owned(),
                        freq_hz: 8000.0,
                        gain_db: -1.5,
                        q: 0.7,
                    },
                ],
            }),
            Value::HeTravel(HeTravelConfig {
                active_mode: 0,
                keys: vec![HeKeyTravel {
                    slot: 17,
                    label: "W".to_owned(),
                    trigger: "rapid".to_owned(),
                    actuation_mm: 0.40,
                    press_mm: 0.10,
                    release_mm: 0.10,
                    upper_deadzone_mm: 0.20,
                    lower_deadzone_mm: 0.20,
                }],
            }),
        ];
        let val_json = serde_json::to_string(&values).expect("serialize Value");
        let parsed_vals: Vec<Value> =
            serde_json::from_str(&val_json).expect("deserialize Value");
        assert_eq!(parsed_vals, values);
    }

    #[test]
    fn settings_toml_round_trip_with_all_value_variants() {
        let mut settings = Settings {
            apply_on_connect: false,
            start_with_windows: true,
            autoclicker: AutoClickerSettings {
                cps: 50.0,
                button: "left".to_owned(),
                target_key_vk: 0x45,
                mode: "hold".to_owned(),
                hotkey_vk: 0x05,
                humanize_jitter: true,
                corner_safe_stop: true,
                limit_enabled: true,
                max_clicks: 500,
                ..Default::default()
            },
            ..Default::default()
        };
        settings.set_control_value("razer:1532:00B7:test", "dpi", Value::Int(1600));
        settings.set_control_value("audio:mic", "mute", Value::Bool(false));
        settings.set_control_value("audio:mic", "gain", Value::Float(0.8));
        settings.set_control_value(
            "via:kbd",
            "via_definition_path",
            Value::Text(r"C:\kbd\field75.json".to_owned()),
        );
        settings.set_control_value(
            "via:kbd",
            "rgb_color",
            Value::Color {
                h: 10,
                s: 200,
                v: 255,
            },
        );
        settings.set_control_value(
            "headset:eqapo",
            "eq",
            Value::Eq(EqConfig {
                preamp_db: -5.5,
                filters: vec![EqFilter {
                    enabled: true,
                    kind: "LSC".to_owned(),
                    freq_hz: 105.0,
                    gain_db: 4.5,
                    q: 0.7,
                }],
            }),
        );

        let serialized = toml::to_string(&settings).expect("serialize settings to TOML");
        let parsed: Settings = toml::from_str(&serialized).expect("deserialize settings from TOML");
        assert_eq!(parsed, settings);
    }

    #[test]
    fn settings_multi_profile_save_activate_and_backward_compat() {
        // Ensure pre-profile settings TOML still parses cleanly with defaults.
        let legacy_toml = r#"
apply_on_connect = true
start_with_windows = false

[devices."razer:demo".dpi]
Int = 1600
"#;
        let legacy: Settings = toml::from_str(legacy_toml).expect("parse legacy settings");
        assert_eq!(legacy.active_profile, "Default");
        assert!(legacy.low_footprint_mode);
        assert!(legacy.confirm_changes);
        assert!(legacy.auto_check_updates);
        assert!(legacy.auto_update_internal_drivers);
        assert!(legacy.profiles.is_empty());

        let mut s = legacy;
        s.low_footprint_mode = false;
        s.confirm_changes = false;
        s.save_current_to_profile("Competitive FPS");
        s.set_control_value("razer:demo", "dpi", Value::Int(800));
        s.save_current_to_profile("Desktop");

        let roundtrip: Settings =
            toml::from_str(&s.to_toml_string().unwrap()).expect("roundtrip eco & confirm flags");
        assert!(!roundtrip.low_footprint_mode);
        assert!(!roundtrip.confirm_changes);

        assert!(s.profile_names().contains(&"Competitive FPS".to_owned()));
        assert!(s.profile_names().contains(&"Desktop".to_owned()));

        let loaded = s
            .activate_profile("Competitive FPS")
            .expect("activate Competitive FPS profile");
        assert_eq!(loaded["razer:demo"]["dpi"], Value::Int(1600));
        assert_eq!(s.active_profile, "Competitive FPS");
        assert_eq!(
            s.get_control_value("razer:demo", "dpi"),
            Some(&Value::Int(1600))
        );
    }

    #[test]
    fn settings_new_options_and_auto_profile_rules_round_trip() {
        let mut s = Settings {
            theme_preset: "nord_slate".to_owned(),
            ui_scale_pct: 115,
            compact_ui: true,
            enable_tray_icon: true,
            close_to_tray: true,
            poll_interval_secs: 15,
            meter_fps: 30,
            background_latency_probes: false,
            auto_trim_mins: 1,
            auto_check_updates: false,
            auto_update_internal_drivers: false,
            auto_profile_enabled: true,
            fallback_profile: "Desktop".to_owned(),
            auto_profile_rules: vec![AutoProfileRule {
                enabled: true,
                exe_name: "ForzaHorizon5.exe".to_owned(),
                profile_name: "Saved".to_owned(),
            }],
            ..Default::default()
        };
        s.autoclicker.jitter_pct = 20.0;
        s.autoclicker.start_delay_secs = 2.5;
        s.autoclicker.fixed_position = true;
        s.autoclicker.fixed_x = 640;
        s.autoclicker.fixed_y = 360;

        let encoded = s.to_toml_string().expect("serialize new settings");
        let parsed = Settings::from_toml_str(&encoded).expect("parse new settings");
        assert_eq!(parsed, s);

        let mut reset_test = parsed.clone();
        reset_test.reset_preferences_keep_profiles();
        assert_eq!(reset_test.theme_preset, "midnight_blue");
        assert_eq!(reset_test.ui_scale_pct, 100);
        assert!(reset_test.auto_check_updates);
        assert!(reset_test.auto_update_internal_drivers);
        assert_eq!(reset_test.auto_profile_rules, parsed.auto_profile_rules);
    }
}
