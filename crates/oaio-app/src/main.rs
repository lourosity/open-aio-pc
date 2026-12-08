#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod eq_plot;
mod theme;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::process::Command as ProcessCommand;
use std::time::{Duration, Instant};

use eframe::egui::ecolor::Hsva;
use eframe::egui::widgets::color_picker::{Alpha, color_edit_button_hsva};
use eframe::egui::{self, Color32, RichText};
use oaio_core::{
    AutoProfileRule, Command, Control, ControlKind, DeviceCategory, DeviceInfo, DeviceManager,
    EqConfig, EqFilter, Event, HeTravelConfig, Settings, Value, is_start_minimized_enabled,
    is_start_with_windows_enabled, set_start_with_windows_args,
};
use oaio_drivers::autoclicker::{
    AutoClickerCommand, AutoClickerEngine, CaptureKind, vk_display_name,
};
use oaio_drivers::create_default_drivers;
use oaio_drivers::forza_telemetry::global_forza_snapshot;
use oaio_drivers::plugin_loader::plugin_search_dirs;
use oaio_drivers::system_info::{
    LiveSystemMetrics, PcHardwareSummary, PerfSampler, UsbTopologySnapshot,
    collect_pc_hardware_summary, collect_usb_topology, foreground_process_exe,
    trim_process_working_set,
};
use oaio_drivers::tray_win::{SystemTray, TrayEvent, TrayMenuState};
use oaio_drivers::via_keyboard::{common_keycodes, keycode_name};
use theme::{THEME_PRESETS, apply_theme_and_scale, theme_label};

const SLIDER_DEBOUNCE: Duration = Duration::from_millis(150);
const SETTINGS_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);
const PERF_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const CONFIRM_BADGE_TTL: Duration = Duration::from_secs(6);
const AUTO_PROFILE_INTERVAL: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveView {
    Overview,
    UsbTopology,
    AutoClicker,
    Device(String),
    DriversUpdates,
    Settings,
}

#[derive(Clone)]
enum ConfirmAction {
    SetControl {
        dev_id: String,
        dev_name: String,
        ctrl_id: String,
        ctrl_label: String,
        old_display: String,
        new_display: String,
        new_val: Value,
        persist: bool,
    },
    ActivateProfile {
        name: String,
    },
    DeleteProfile {
        name: String,
    },
}

struct PendingValue {
    value: Value,
    changed_at: Instant,
}

#[derive(Default)]
struct KeyGridUiState {
    layer: u8,
    selected: Option<(u8, u8)>,
    search: String,
    custom_hex: String,
}

#[derive(Default)]
struct HallEffectUiState {
    selected_idx: usize,
    search: String,
    draft: Option<HeTravelConfig>,
    dirty: bool,
}

/// Rolling per-device latency statistics fed by `Event::Latency` (median of 3 hardware reads).
#[derive(Default)]
struct LatencyStats {
    last: f64,
    avg: f64,
    min: f64,
    max: f64,
    samples: u64,
    history: VecDeque<f32>,
}

impl LatencyStats {
    fn record(&mut self, ms: f64) {
        self.last = ms;
        if self.samples == 0 {
            self.avg = ms;
            self.min = ms;
            self.max = ms;
        } else {
            self.avg += (ms - self.avg) * 0.2;
            self.min = self.min.min(ms);
            self.max = self.max.max(ms);
        }
        self.samples += 1;
        self.history.push_back(ms as f32);
        while self.history.len() > 60 {
            self.history.pop_front();
        }
    }
}

fn latency_color(ms: f64) -> Color32 {
    if ms < 5.0 {
        Color32::from_rgb(100, 220, 140)
    } else if ms < 20.0 {
        Color32::from_rgb(235, 200, 95)
    } else {
        Color32::from_rgb(240, 120, 105)
    }
}

fn latency_grade(ms: f64) -> &'static str {
    if ms < 2.0 {
        "Excellent"
    } else if ms < 5.0 {
        "Great"
    } else if ms < 20.0 {
        "Good"
    } else {
        "Slow"
    }
}

fn draw_sparkline(ui: &mut egui::Ui, data: &VecDeque<f32>, w: f32, h: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, Color32::from_rgb(22, 25, 32));
    if data.len() < 2 {
        return;
    }
    let top = data.iter().copied().fold(1.0_f32, f32::max);
    let n = (data.len() - 1) as f32;
    let pts: Vec<egui::Pos2> = data
        .iter()
        .enumerate()
        .map(|(i, v)| {
            egui::pos2(
                rect.left() + rect.width() * (i as f32 / n),
                rect.bottom() - 2.0 - (rect.height() - 4.0) * (v / top).clamp(0.0, 1.0),
            )
        })
        .collect();
    painter.add(egui::Shape::line(pts, egui::Stroke::new(1.5, color)));
}

fn open_external(target: &str) -> Result<(), String> {
    ProcessCommand::new("cmd")
        .args(["/C", "start", "", target])
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn draw_colored_meter_bar(ui: &mut egui::Ui, level: f32, width: f32, overlay: &str) {
    let frac = level.clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 18.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, Color32::from_rgb(14, 17, 24));
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, Color32::from_rgb(42, 50, 66)),
        egui::StrokeKind::Inside,
    );
    if frac > 0.0 {
        let fill_w = (rect.width() * frac).max(3.0);
        let fill_rect = egui::Rect::from_min_size(rect.min, egui::vec2(fill_w, rect.height()));
        let fill_col = if frac >= 0.88 {
            Color32::from_rgb(235, 85, 85)
        } else if frac >= 0.65 {
            Color32::from_rgb(235, 185, 70)
        } else {
            Color32::from_rgb(75, 205, 130)
        };
        painter.rect_filled(fill_rect, 4.0, fill_col);
    }
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        overlay,
        egui::FontId::proportional(11.5),
        Color32::from_rgb(240, 244, 250),
    );
}

fn format_control_value(ctrl: &Control, val: Option<&Value>) -> String {
    let Some(v) = val else {
        return "—".to_owned();
    };
    match (&ctrl.kind, v) {
        (ControlKind::Toggle, Value::Bool(b)) => {
            if *b { "Enabled".to_owned() } else { "Disabled".to_owned() }
        }
        (ControlKind::Slider { step, unit, .. }, Value::Int(n)) => {
            if unit.is_empty() {
                n.to_string()
            } else {
                format!("{n} {unit}")
            }
            .tap_if(*step < 0.0)
        }
        (ControlKind::Slider { step, unit, .. }, Value::Float(f)) => {
            let dec = if *step >= 1.0 && step.fract().abs() < 1e-6 {
                0
            } else if *step > 0.0 && *step < 0.1 {
                2
            } else {
                1
            };
            if unit.is_empty() {
                format!("{f:.dec$}")
            } else {
                format!("{f:.dec$} {unit}")
            }
        }
        (ControlKind::Choice { options }, Value::Text(code)) => options
            .iter()
            .find(|(opt, _)| opt == code)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| code.clone()),
        (ControlKind::Choice { options }, Value::Int(n)) => {
            let code = n.to_string();
            options
                .iter()
                .find(|(opt, _)| opt == &code)
                .map(|(_, label)| label.clone())
                .unwrap_or(code)
        }
        (_, Value::Bool(b)) => if *b { "Yes" } else { "No" }.to_owned(),
        (_, Value::Int(n)) => {
            if ctrl.id == "battery" {
                format!("{n}%")
            } else {
                n.to_string()
            }
        }
        (_, Value::Float(f)) => format!("{f:.2}"),
        (_, Value::Text(s)) => {
            if s.chars().count() > 42 {
                let short: String = s.chars().take(39).collect();
                format!("{short}…")
            } else {
                s.clone()
            }
        }
        (_, Value::Color { h, s, v }) => format!("HSV({h}, {s}, {v})"),
        (_, Value::Eq(eq)) => format!("{:.1} dB preamp ({} bands)", eq.preamp_db, eq.filters.len()),
        (_, Value::HeTravel(he)) => {
            format!("M{} ({} keys)", he.active_mode + 1, he.keys.len())
        }
        (_, Value::Grid(g)) => format!("{} key slots", g.len()),
    }
}

trait TapString {
    fn tap_if(self, _cond: bool) -> Self;
}

impl TapString for String {
    fn tap_if(self, _cond: bool) -> Self {
        self
    }
}

fn is_confirmation_exempt(ctrl_id: &str) -> bool {
    matches!(
        ctrl_id,
        "fh5_simulate_sweep"
            | "fh5_reset_redline"
            | "test_leds"
            | "test_ffb_jolt"
            | "release_autocenter"
            | "reinstall_ffb_driver"
            | "dpi_cycle_next"
            | "open_nuphyio"
            | "open_eqapo"
            | "open_sound_cpl"
            | "export_eq"
            | "export_backup"
            | "global_hotkey"
    )
}

struct OpenAioApp {
    manager: DeviceManager,
    settings: Settings,
    settings_dirty_at: Option<Instant>,
    pending_persisted_sets: HashSet<(String, String)>,

    devices: Vec<(DeviceInfo, Vec<Control>)>,
    values: HashMap<(String, String), Value>,
    errors: HashMap<(String, String), String>,
    latency_stats: HashMap<String, LatencyStats>,
    fetched_heavy_controls: HashSet<(String, String)>,

    slider_drafts: HashMap<(String, String), f64>,
    color_drafts: HashMap<(String, String), (u8, u8, u8)>,
    pending_sends: HashMap<(String, String), PendingValue>,
    keygrid_ui: HashMap<String, KeyGridUiState>,
    he_ui: HashMap<String, HallEffectUiState>,
    new_profile_name: String,
    device_section_filter: HashMap<String, String>,
    device_ctrl_search: HashMap<String, String>,
    focus_ctrl_search: bool,
    edpi_game_sens: f64,
    edpi_game_preset: usize,

    perf_sampler: PerfSampler,
    live_metrics: LiveSystemMetrics,
    last_perf_sample: Instant,
    pc_summary: PcHardwareSummary,
    usb_topology: UsbTopologySnapshot,
    usb_show_all_ports: bool,

    autoclicker: AutoClickerEngine,
    test_pad_clicks: u64,
    test_pad_recent: VecDeque<Instant>,

    tray: SystemTray,
    quit_requested: bool,
    minimized_start_pending: bool,
    last_theme_sig: Option<(String, bool, u32)>,
    last_tray_sig: Option<(bool, String, Vec<String>, bool, bool)>,
    last_polling_sig: Option<(u32, u32, bool)>,
    last_auto_prof_check: Instant,
    auto_profile_base: Option<String>,
    last_external_exe: Option<String>,
    new_rule_exe: String,
    new_rule_profile: String,
    last_auto_trim: Instant,
    activity_log: VecDeque<String>,

    pending_confirm: Option<ConfirmAction>,
    user_initiated_sets: HashSet<(String, String)>,
    confirmed_badges: HashMap<(String, String), (String, f64, Instant)>,

    last_power_sig: Option<(bool, bool, bool, bool)>,
    startup_trimmed: bool,
    launched_at: Instant,

    active_view: ActiveView,
    watched_meter: Option<String>,
    status_line: String,
}

impl OpenAioApp {
    fn new(cc: &eframe::CreationContext<'_>, start_minimized_arg: bool) -> Self {
        let mut settings = Settings::load();
        settings.start_with_windows = is_start_with_windows_enabled();
        if settings.start_with_windows {
            settings.start_minimized = settings.start_minimized || is_start_minimized_enabled();
        }

        apply_theme_and_scale(
            &cc.egui_ctx,
            &settings.theme_preset,
            settings.compact_ui,
            settings.ui_scale_pct,
        );
        let initial_theme_sig = (
            settings.theme_preset.clone(),
            settings.compact_ui,
            settings.ui_scale_pct,
        );

        let repaint_ctx = cc.egui_ctx.clone();
        let manager = DeviceManager::spawn(
            settings.clone(),
            create_default_drivers,
            Box::new(move || {
                repaint_ctx.request_repaint();
            }),
        );

        let ac_repaint_ctx = cc.egui_ctx.clone();
        let autoclicker = AutoClickerEngine::spawn(settings.autoclicker.clone(), move || {
            ac_repaint_ctx.request_repaint();
        });
        autoclicker.send(AutoClickerCommand::SetLowFootprint(
            settings.low_footprint_mode,
        ));

        let tray_repaint_ctx = cc.egui_ctx.clone();
        let tray = SystemTray::spawn(
            TrayMenuState {
                enabled: settings.enable_tray_icon,
                active_profile: settings.active_profile.clone(),
                profiles: settings.profile_names(),
                autoclicker_running: false,
                eco_mode: settings.low_footprint_mode,
            },
            move || {
                tray_repaint_ctx.request_repaint();
            },
        );

        let mut perf_sampler = PerfSampler::new();
        let live_metrics = perf_sampler.sample();
        let pc_summary = collect_pc_hardware_summary();
        let usb_topology = collect_usb_topology();

        let fallback_default = settings.active_profile.clone();
        let now = Instant::now();
        let mut activity_log = VecDeque::with_capacity(120);
        activity_log.push_back("[+00:00:00] OpenAIO started".to_owned());

        Self {
            manager,
            settings,
            settings_dirty_at: None,
            pending_persisted_sets: HashSet::new(),
            devices: Vec::new(),
            values: HashMap::new(),
            errors: HashMap::new(),
            latency_stats: HashMap::new(),
            fetched_heavy_controls: HashSet::new(),
            slider_drafts: HashMap::new(),
            color_drafts: HashMap::new(),
            pending_sends: HashMap::new(),
            keygrid_ui: HashMap::new(),
            he_ui: HashMap::new(),
            new_profile_name: String::new(),
            device_section_filter: HashMap::new(),
            device_ctrl_search: HashMap::new(),
            focus_ctrl_search: false,
            edpi_game_sens: 1.0,
            edpi_game_preset: 0,
            perf_sampler,
            live_metrics,
            last_perf_sample: now,
            pc_summary,
            usb_topology,
            usb_show_all_ports: true,
            autoclicker,
            test_pad_clicks: 0,
            test_pad_recent: VecDeque::with_capacity(512),
            tray,
            quit_requested: false,
            minimized_start_pending: start_minimized_arg,
            last_theme_sig: Some(initial_theme_sig),
            last_tray_sig: None,
            last_polling_sig: None,
            last_auto_prof_check: now,
            auto_profile_base: None,
            last_external_exe: None,
            new_rule_exe: String::new(),
            new_rule_profile: fallback_default,
            last_auto_trim: now,
            activity_log,
            pending_confirm: None,
            user_initiated_sets: HashSet::new(),
            confirmed_badges: HashMap::new(),
            last_power_sig: None,
            startup_trimmed: false,
            launched_at: now,
            active_view: ActiveView::Overview,
            watched_meter: None,
            status_line: "Scanning connected peripherals…".to_owned(),
        }
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        let secs = self.launched_at.elapsed().as_secs();
        self.activity_log.push_back(format!(
            "[+{:02}:{:02}:{:02}] {s}",
            secs / 3600,
            (secs % 3600) / 60,
            secs % 60
        ));
        while self.activity_log.len() > 100 {
            self.activity_log.pop_front();
        }
        self.status_line = s;
    }

    fn select_view(&mut self, next: ActiveView) {
        let meter_target = match &next {
            ActiveView::Device(id) => Some(id.clone()),
            ActiveView::Overview
            | ActiveView::UsbTopology
            | ActiveView::AutoClicker
            | ActiveView::DriversUpdates
            | ActiveView::Settings => None,
        };
        if self.watched_meter != meter_target {
            self.watched_meter = meter_target.clone();
            self.manager.send(Command::SetMeterWatch(meter_target));
        }

        if let ActiveView::Device(dev_id) = &next
            && let Some((info, controls)) = self.devices.iter().find(|(d, _)| &d.id == dev_id)
            && info.connected
        {
            for ctrl in controls {
                if matches!(
                    ctrl.kind,
                    ControlKind::KeyGrid { .. } | ControlKind::HallEffect { .. }
                ) {
                    let key = (dev_id.clone(), ctrl.id.clone());
                    if self.fetched_heavy_controls.insert(key) {
                        self.manager.send(Command::Get {
                            dev: dev_id.clone(),
                            ctrl: ctrl.id.clone(),
                        });
                    }
                }
            }
        }

        self.active_view = next;
    }

    fn queue_set(&mut self, dev: &str, ctrl: &str, value: Value, persist: bool, immediate: bool) {
        let key = (dev.to_owned(), ctrl.to_owned());
        self.values.insert(key.clone(), value.clone());
        self.errors.remove(&key);
        if persist {
            self.pending_persisted_sets.insert(key.clone());
        }
        if immediate {
            self.pending_sends.remove(&key);
            self.manager.send(Command::Set {
                dev: dev.to_owned(),
                ctrl: ctrl.to_owned(),
                value,
            });
        } else {
            self.pending_sends.insert(
                key,
                PendingValue {
                    value,
                    changed_at: Instant::now(),
                },
            );
        }
    }

    fn request_control_set(
        &mut self,
        dev_id: &str,
        ctrl: &Control,
        new_val: Value,
        persist: bool,
        immediate: bool,
    ) {
        let key = (dev_id.to_owned(), ctrl.id.clone());
        let exempt = is_confirmation_exempt(&ctrl.id);
        let force_confirm = matches!(
            ctrl.id.as_str(),
            "os_apply_raw_1to1" | "switch_native_mode" | "restore_backup"
        );
        let need_confirm =
            self.settings.confirm_changes && (!exempt || force_confirm);

        if need_confirm {
            let cur_val = self.values.get(&key);
            let is_action = matches!(ctrl.kind, ControlKind::Action);
            let old_display = if is_action {
                "Run Action".to_owned()
            } else {
                format_control_value(ctrl, cur_val)
            };
            let new_display = if is_action {
                ctrl.label.clone()
            } else {
                format_control_value(ctrl, Some(&new_val))
            };
            if is_action || cur_val.is_none() || old_display != new_display {
                let dev_name = self
                    .devices
                    .iter()
                    .find(|(d, _)| d.id == dev_id)
                    .map(|(d, _)| d.name.clone())
                    .unwrap_or_else(|| dev_id.to_owned());
                self.pending_confirm = Some(ConfirmAction::SetControl {
                    dev_id: dev_id.to_owned(),
                    dev_name,
                    ctrl_id: ctrl.id.clone(),
                    ctrl_label: ctrl.label.clone(),
                    old_display,
                    new_display,
                    new_val,
                    persist,
                });
                return;
            }
        }

        self.user_initiated_sets.insert(key);
        self.queue_set(dev_id, &ctrl.id, new_val, persist, immediate);
    }

    fn flush_debounced(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let mut ready_keys = Vec::new();
        let mut next_wake: Option<Duration> = None;

        for (k, pending) in &self.pending_sends {
            let elapsed = now.saturating_duration_since(pending.changed_at);
            if elapsed >= SLIDER_DEBOUNCE {
                ready_keys.push(k.clone());
            } else {
                let rem = SLIDER_DEBOUNCE - elapsed;
                next_wake = Some(next_wake.map_or(rem, |cur| cur.min(rem)));
            }
        }

        for key in ready_keys {
            if let Some(pending) = self.pending_sends.remove(&key) {
                self.manager.send(Command::Set {
                    dev: key.0,
                    ctrl: key.1,
                    value: pending.value,
                });
            }
        }

        if let Some(dirty_at) = self.settings_dirty_at {
            let elapsed = now.saturating_duration_since(dirty_at);
            if elapsed >= SETTINGS_SAVE_DEBOUNCE {
                self.settings_dirty_at = None;
                if let Err(e) = self.settings.save() {
                    self.status_line = format!("Failed saving settings: {e}");
                }
            } else {
                let rem = SETTINGS_SAVE_DEBOUNCE - elapsed;
                next_wake = Some(next_wake.map_or(rem, |cur| cur.min(rem)));
            }
        }

        self.confirmed_badges
            .retain(|_, (_, _, at)| now.saturating_duration_since(*at) < CONFIRM_BADGE_TTL);
        if let Some(oldest) = self.confirmed_badges.values().map(|(_, _, at)| *at).min() {
            let elapsed = now.saturating_duration_since(oldest);
            if elapsed < CONFIRM_BADGE_TTL {
                let rem = CONFIRM_BADGE_TTL - elapsed;
                next_wake = Some(next_wake.map_or(rem, |cur| cur.min(rem)));
            }
        }

        // Refresh lightweight Win32 performance counters at 1 Hz only when visible and active.
        let (ui_visible, ui_focused) = ctx.input(|i| {
            (
                !i.viewport().minimized.unwrap_or(false),
                i.focused,
            )
        });
        let allow_perf_wake = ui_visible
            && (ui_focused || !self.settings.low_footprint_mode)
            && self.active_view == ActiveView::Overview;
        let perf_elapsed = now.saturating_duration_since(self.last_perf_sample);
        if perf_elapsed >= PERF_SAMPLE_INTERVAL && (ui_visible || allow_perf_wake) {
            self.live_metrics = self.perf_sampler.sample();
            self.last_perf_sample = now;
            if allow_perf_wake {
                next_wake = Some(
                    next_wake.map_or(PERF_SAMPLE_INTERVAL, |cur| cur.min(PERF_SAMPLE_INTERVAL)),
                );
            }
        } else if allow_perf_wake {
            let rem = PERF_SAMPLE_INTERVAL - perf_elapsed;
            next_wake = Some(next_wake.map_or(rem, |cur| cur.min(rem)));
        }

        if ui_visible {
            let forza_snap = global_forza_snapshot();
            if forza_snap.active_stream || forza_snap.simulating {
                let pace = if matches!(&self.active_view, ActiveView::Device(id) if id == "g29:logitech-g29")
                {
                    Duration::from_millis(50)
                } else {
                    Duration::from_millis(250)
                };
                next_wake = Some(next_wake.map_or(pace, |cur| cur.min(pace)));
            }
        }

        if self.settings.auto_profile_enabled {
            let wake_ap = Duration::from_secs(2);
            next_wake = Some(next_wake.map_or(wake_ap, |cur| cur.min(wake_ap)));
        }

        if let Some(wait) = next_wake {
            ctx.request_repaint_after(wait);
        }
    }

    fn apply_device_map_to_runtime(
        &mut self,
        devices: &HashMap<String, HashMap<String, Value>>,
    ) {
        self.pending_sends.clear();
        self.slider_drafts.clear();
        self.pending_persisted_sets.clear();
        for (dev_id, ctrls) in devices {
            for (ctrl_id, val) in ctrls {
                let key = (dev_id.clone(), ctrl_id.clone());
                if let Value::Int(n) = val {
                    self.slider_drafts.insert(key.clone(), *n as f64);
                } else if let Value::Float(f) = val {
                    self.slider_drafts.insert(key.clone(), *f);
                }
                self.values.insert(key, val.clone());
            }
        }
        self.manager.send(Command::ApplyProfile {
            devices: devices.clone(),
        });
    }

    fn process_events(&mut self) {
        if let Some((kind, vk)) = self.autoclicker.take_captured_event() {
            match kind {
                CaptureKind::Hotkey => {
                    self.settings.autoclicker.hotkey_vk = vk;
                    self.status_line =
                        format!("AutoClicker hotkey bound to {}", vk_display_name(vk));
                }
                CaptureKind::TargetKey => {
                    self.settings.autoclicker.target_key_vk = vk;
                    self.status_line =
                        format!("AutoClicker target key set to {}", vk_display_name(vk));
                }
            }
            self.settings_dirty_at = Some(Instant::now());
            self.autoclicker
                .send(AutoClickerCommand::UpdateConfig(self.settings.autoclicker.clone()));
        }
        if let Some((x, y)) = self.autoclicker.take_captured_cursor() {
            self.settings.autoclicker.fixed_x = x;
            self.settings.autoclicker.fixed_y = y;
            self.settings.autoclicker.fixed_position = true;
            self.settings_dirty_at = Some(Instant::now());
            self.push_log(format!("Captured fixed cursor target ({x}, {y})"));
        }

        while let Some(evt) = self.manager.try_recv() {
            match evt {
                Event::Devices(list) => {
                    let online = list.iter().filter(|(d, _)| d.connected).count();
                    let total = list.len();
                    let still_exists = match &self.active_view {
                        ActiveView::Device(id) => list.iter().any(|(d, _)| &d.id == id),
                        ActiveView::Overview
                        | ActiveView::UsbTopology
                        | ActiveView::AutoClicker
                        | ActiveView::DriversUpdates
                        | ActiveView::Settings => true,
                    };
                    self.devices = list;
                    self.usb_topology = collect_usb_topology();
                    if !still_exists {
                        self.select_view(ActiveView::Overview);
                    }
                    self.push_log(format!(
                        "Ready — {online} online / {total} configured device(s)"
                    ));
                }
                Event::Latency { dev, ms, ok } => {
                    if ok {
                        self.latency_stats.entry(dev).or_default().record(ms);
                    }
                }
                Event::Value {
                    dev,
                    ctrl,
                    result,
                    latency_ms,
                } => {
                    let key = (dev.clone(), ctrl.clone());
                    let was_user_set = self.user_initiated_sets.remove(&key);
                    match result {
                        Ok(val) => {
                            self.errors.remove(&key);
                            if !self.pending_sends.contains_key(&key) {
                                if let Value::Int(n) = &val {
                                    self.slider_drafts.insert(key.clone(), *n as f64);
                                } else if let Value::Float(f) = &val {
                                    self.slider_drafts.insert(key.clone(), *f);
                                } else if let Value::Color { h, s, v } = &val {
                                    self.color_drafts.insert(key.clone(), (*h, *s, *v));
                                } else if let Value::HeTravel(cfg) = &val {
                                    let ui_state = self.he_ui.entry(dev.clone()).or_default();
                                    if !ui_state.dirty {
                                        ui_state.draft = Some(cfg.clone());
                                    }
                                }
                                self.values.insert(key.clone(), val.clone());
                            }
                            if was_user_set {
                                let ctrl_meta = self
                                    .devices
                                    .iter()
                                    .find(|(d, _)| d.id == dev)
                                    .and_then(|(_, cs)| cs.iter().find(|c| c.id == ctrl))
                                    .cloned();
                                let formatted = match ctrl_meta.as_ref() {
                                    Some(c) => format_control_value(c, Some(&val)),
                                    None => format!("{val:?}"),
                                };
                                let label = ctrl_meta
                                    .as_ref()
                                    .map(|c| c.label.as_str())
                                    .unwrap_or(ctrl.as_str());
                                self.confirmed_badges.insert(
                                    key.clone(),
                                    (formatted.clone(), latency_ms, Instant::now()),
                                );
                                self.status_line = format!(
                                    "Confirmed: {label} = {formatted} ({latency_ms:.2} ms)"
                                );
                                self.push_log(format!(
                                    "Confirmed {dev}.{ctrl} = {formatted} ({latency_ms:.2} ms)"
                                ));
                            }
                            if self.pending_persisted_sets.remove(&key) {
                                self.settings.set_control_value(&key.0, &key.1, val);
                                self.settings_dirty_at = Some(Instant::now());
                            }
                        }
                        Err(err_msg) => {
                            self.pending_persisted_sets.remove(&key);
                            self.errors.insert(key, err_msg.clone());
                            if was_user_set {
                                self.push_log(format!("Failed setting {ctrl}: {err_msg}"));
                            }
                        }
                    }
                }
                Event::Log(msg) => {
                    self.push_log(msg);
                }
            }
        }
    }

    fn battery_badge_for(&self, dev_id: &str) -> Option<String> {
        let Value::Int(pct) = self.values.get(&(dev_id.to_owned(), "battery".to_owned()))? else {
            return None;
        };
        let charging = matches!(
            self.values.get(&(dev_id.to_owned(), "charging".to_owned())),
            Some(Value::Bool(true))
        );
        if charging {
            Some(format!("CHG {pct}%"))
        } else {
            Some(format!("{pct}%"))
        }
    }

    fn avg_latency_ms(&self) -> f64 {
        let mut sum = 0.0;
        let mut n = 0usize;
        for (info, _) in &self.devices {
            if info.connected
                && let Some(stats) = self.latency_stats.get(&info.id)
            {
                sum += stats.avg;
                n += 1;
            }
        }
        if n == 0 { 0.0 } else { sum / (n as f64) }
    }

    fn draw_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.heading(RichText::new("OpenAIO").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Rescan").clicked() {
                    self.status_line = "Rescanning devices…".to_owned();
                    self.manager.send(Command::Rescan);
                }
            });
        });
        ui.separator();

        let mut clicked_view: Option<ActiveView> = None;

        if ui
            .selectable_label(
                self.active_view == ActiveView::Overview,
                RichText::new("Overview & Metrics").strong(),
            )
            .clicked()
        {
            clicked_view = Some(ActiveView::Overview);
        }
        if ui
            .selectable_label(
                self.active_view == ActiveView::UsbTopology,
                "USB Device Diagram",
            )
            .clicked()
        {
            clicked_view = Some(ActiveView::UsbTopology);
        }
        let ac_running = self.autoclicker.snapshot().running;
        let ac_label = if ac_running {
            RichText::new("AutoClicker  [ACTIVE]")
                .strong()
                .color(Color32::from_rgb(100, 230, 145))
        } else {
            RichText::new(format!(
                "AutoClicker  [{}]",
                vk_display_name(self.settings.autoclicker.hotkey_vk)
            ))
        };
        if ui
            .selectable_label(self.active_view == ActiveView::AutoClicker, ac_label)
            .clicked()
        {
            clicked_view = Some(ActiveView::AutoClicker);
        }
        if ui
            .selectable_label(
                self.active_view == ActiveView::DriversUpdates,
                "Drivers & Updates",
            )
            .clicked()
        {
            clicked_view = Some(ActiveView::DriversUpdates);
        }
        ui.separator();

        // Named multi-profile switcher
        let active_profile = self.settings.active_profile.clone();
        let profile_names = self.settings.profile_names();
        let mut switch_to: Option<String> = None;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Profile:").small().weak());
                let mut picked = active_profile.clone();
                egui::ComboBox::from_id_salt("sidebar_profile_combo")
                    .width(120.0)
                    .selected_text(&picked)
                    .show_ui(ui, |ui| {
                        for name in &profile_names {
                            ui.selectable_value(&mut picked, name.clone(), name);
                        }
                    });
                if picked != active_profile {
                    switch_to = Some(picked);
                }
                if ui.small_button("Save").clicked() {
                    self.settings.save_current_to_profile(&active_profile);
                    self.settings_dirty_at = Some(Instant::now());
                    self.status_line = format!("Saved active settings to profile '{active_profile}'");
                }
                if active_profile != "Default" && ui.small_button("Del").clicked() {
                    if self.settings.confirm_changes {
                        self.pending_confirm = Some(ConfirmAction::DeleteProfile {
                            name: active_profile.clone(),
                        });
                    } else if self.settings.delete_profile(&active_profile) {
                        self.settings_dirty_at = Some(Instant::now());
                        self.status_line = format!("Deleted profile '{active_profile}'");
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_profile_name)
                        .desired_width(138.0)
                        .hint_text("New profile name…"),
                );
                let can_save_as = !self.new_profile_name.trim().is_empty();
                if ui
                    .add_enabled(can_save_as, egui::Button::new(RichText::new("+ Save As").small()))
                    .clicked()
                {
                    let name = self.new_profile_name.trim().to_owned();
                    self.settings.save_current_to_profile(&name);
                    self.new_profile_name.clear();
                    self.settings_dirty_at = Some(Instant::now());
                    self.status_line = format!("Created profile '{name}'");
                }
            });
        });
        if let Some(target_prof) = switch_to {
            if self.settings.confirm_changes {
                self.pending_confirm = Some(ConfirmAction::ActivateProfile { name: target_prof });
            } else if let Some(loaded) = self.settings.activate_profile(&target_prof) {
                self.apply_device_map_to_runtime(&loaded);
                self.settings_dirty_at = Some(Instant::now());
                self.status_line = format!("Activated profile '{target_prof}'");
            }
        }

        let forza_snap = global_forza_snapshot();

        let mut grouped: BTreeMap<DeviceCategory, Vec<(String, String, bool)>> = BTreeMap::new();
        let active_dev_id = match &self.active_view {
            ActiveView::Device(id) => Some(id.as_str()),
            _ => None,
        };
        for (info, _) in &self.devices {
            if !info.connected
                && !self.settings.show_standby_devices
                && active_dev_id != Some(info.id.as_str())
            {
                continue;
            }
            grouped.entry(info.category).or_default().push((
                info.id.clone(),
                info.name.clone(),
                info.connected,
            ));
        }

        let footer_height = 42.0;
        let scroll_h = (ui.available_height() - footer_height).max(80.0);
        egui::ScrollArea::vertical()
            .max_height(scroll_h)
            .show(ui, |ui| {
                for (category, entries) in grouped {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(category.display_group())
                            .small()
                            .strong()
                            .color(Color32::from_rgb(150, 165, 190)),
                    );
                    for (id, name, connected) in entries {
                        let is_selected = self.active_view == ActiveView::Device(id.clone());
                        let mut tags = Vec::new();
                        if self.settings.show_sidebar_badges {
                            if id == "g29:logitech-g29"
                                && (forza_snap.active_stream || forza_snap.simulating)
                            {
                                tags.push("FH5 LIVE".to_owned());
                            }
                            if let Some(b) = self.battery_badge_for(&id) {
                                tags.push(b);
                            }
                            if connected
                                && let Some(s) = self.latency_stats.get(&id)
                                && s.avg > 0.0
                            {
                                tags.push(format!("{:.1}ms", s.avg));
                            }
                        }
                        if !connected {
                            tags.push("Standby".to_owned());
                        }
                        let text = if tags.is_empty() {
                            name
                        } else {
                            format!("{name}  [{}]", tags.join(" • "))
                        };
                        let rich = if connected {
                            RichText::new(text)
                        } else {
                            RichText::new(text).color(Color32::from_rgb(185, 175, 145))
                        };
                        if ui.selectable_label(is_selected, rich).clicked() {
                            clicked_view = Some(ActiveView::Device(id));
                        }
                    }
                }
            });

        ui.separator();
        if ui
            .selectable_label(
                self.active_view == ActiveView::Settings,
                "Settings & Plugins",
            )
            .clicked()
        {
            clicked_view = Some(ActiveView::Settings);
        }

        if let Some(v) = clicked_view {
            self.select_view(v);
        }
    }

    fn input_poll_label(&self, info: &DeviceInfo) -> String {
        match info.category {
            DeviceCategory::Mouse => {
                let code = match self.values.get(&(info.id.clone(), "polling_rate".to_owned())) {
                    Some(Value::Text(s)) => s.clone(),
                    Some(Value::Int(n)) => n.to_string(),
                    _ => String::new(),
                };
                match code.as_str() {
                    "8000" => "0.125 ms (8000 Hz)".to_owned(),
                    "4000" => "0.25 ms (4000 Hz)".to_owned(),
                    "2000" => "0.50 ms (2000 Hz)".to_owned(),
                    "1000" => "1.00 ms (1000 Hz)".to_owned(),
                    "500" => "2.00 ms (500 Hz)".to_owned(),
                    "250" => "4.00 ms (250 Hz)".to_owned(),
                    "125" => "8.00 ms (125 Hz)".to_owned(),
                    _ if !hz_empty(&code) => format!("{code} Hz"),
                    _ => "1.00 ms (USB HID)".to_owned(),
                }
            }
            DeviceCategory::Keyboard => "USB Raw HID".to_owned(),
            DeviceCategory::Audio | DeviceCategory::Headset => "WASAPI Audio".to_owned(),
            DeviceCategory::Wheel => "USB HID Poll".to_owned(),
            DeviceCategory::Cooling | DeviceCategory::Other => "Plugin I/O".to_owned(),
        }
    }

    fn draw_overview_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("System & Peripheral Command Center");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Drivers & Updates").clicked() {
                    self.select_view(ActiveView::DriversUpdates);
                }
                if ui.button("USB Device Diagram").clicked() {
                    self.usb_topology = collect_usb_topology();
                    self.select_view(ActiveView::UsbTopology);
                }
                if ui.button("Rescan Hardware").clicked() {
                    self.status_line = "Rescanning devices…".to_owned();
                    self.pc_summary = collect_pc_hardware_summary();
                    self.usb_topology = collect_usb_topology();
                    self.manager.send(Command::Rescan);
                }
            });
        });
        ui.separator();

        let mut jump_view: Option<ActiveView> = None;
        let online_count = self.devices.iter().filter(|(d, _)| d.connected).count();
        let total_count = self.devices.len();
        let avg_lat = self.avg_latency_ms();
        let m = self.live_metrics;

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. Simple Live Performance Metrics Row
            ui.columns(4, |cols| {
                egui::Frame::group(cols[0].style()).show(&mut cols[0], |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("CPU Load").small().weak());
                    ui.heading(format!("{:.1}%", m.cpu_usage_pct));
                    ui.add(egui::ProgressBar::new(
                        (m.cpu_usage_pct / 100.0).clamp(0.0, 1.0),
                    ));
                    ui.label(
                        RichText::new(format!(
                            "{} threads",
                            self.pc_summary.cpu_cores_logical
                        ))
                        .small()
                        .weak(),
                    );
                });

                egui::Frame::group(cols[1].style()).show(&mut cols[1], |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("System Memory").small().weak());
                    ui.heading(format!("{:.1} / {:.0} GB", m.ram_used_gb, m.ram_total_gb));
                    ui.add(egui::ProgressBar::new(
                        (m.ram_usage_pct / 100.0).clamp(0.0, 1.0),
                    ));
                    ui.label(
                        RichText::new(format!("{:.0}% physical RAM in use", m.ram_usage_pct))
                            .small()
                            .weak(),
                    );
                });

                egui::Frame::group(cols[2].style()).show(&mut cols[2], |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("OpenAIO App Footprint").small().weak());
                    ui.heading(format!("{:.1} MB", m.app_private_mb));
                    let bar = (m.app_private_mb / 250.0).clamp(0.0, 1.0);
                    ui.add(egui::ProgressBar::new(bar));
                    let eco_tag = if self.settings.low_footprint_mode {
                        "Eco On"
                    } else {
                        "Eco Off"
                    };
                    ui.label(
                        RichText::new(format!(
                            "WS {:.0} MB • {eco_tag} • Zero WebView",
                            m.app_working_set_mb
                        ))
                        .small()
                        .color(Color32::from_rgb(110, 215, 145)),
                    );
                });

                egui::Frame::group(cols[3].style()).show(&mut cols[3], |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("Device I/O Latency").small().weak());
                    ui.heading(format!("{avg_lat:.2} ms"));
                    let bar = ((avg_lat as f32) / 25.0).clamp(0.0, 1.0);
                    ui.add(egui::ProgressBar::new(bar));
                    ui.label(
                        RichText::new(format!("{online_count} Online • {total_count} Configured"))
                            .small()
                            .weak(),
                    );
                });
            });

            ui.add_space(8.0);

            // 1b. Per-device latency table (2-way Config/Command RTT vs 1-way Input Poll)
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Latency by Device (2-Way Command RTT vs Input Poll)").strong(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Benchmark Now (5x)").clicked() {
                            self.status_line =
                                "Running 5-sample latency benchmark across connected devices…"
                                    .to_owned();
                            self.manager.send(Command::BenchmarkLatencies);
                        }
                    });
                });
                ui.label(
                    RichText::new(
                        "Note: Mouse motion uses 1-way USB Interrupt IN (1.00 ms @ 1000 Hz). 'Cmd RTT' measures 2-way HID/RF config queries.",
                    )
                    .small()
                    .weak(),
                );
                ui.add_space(4.0);
                egui::Grid::new("device_latency_grid")
                    .striped(true)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        for h in [
                            "Device",
                            "Input Poll",
                            "Cmd Now",
                            "Cmd Avg",
                            "Min",
                            "Max",
                            "Trend",
                            "Grade",
                        ] {
                            ui.label(RichText::new(h).small().strong());
                        }
                        ui.end_row();
                        for (info, _) in &self.devices {
                            ui.label(RichText::new(&info.name).small());
                            ui.label(RichText::new(self.input_poll_label(info)).small().weak());
                            match self.latency_stats.get(&info.id) {
                                Some(s) if info.connected => {
                                    let col = latency_color(s.avg);
                                    ui.label(RichText::new(format!("{:.2} ms", s.last)).small());
                                    ui.label(
                                        RichText::new(format!("{:.2} ms", s.avg))
                                            .small()
                                            .strong()
                                            .color(col),
                                    );
                                    ui.label(RichText::new(format!("{:.2}", s.min)).small().weak());
                                    ui.label(RichText::new(format!("{:.2}", s.max)).small().weak());
                                    draw_sparkline(ui, &s.history, 120.0, 20.0, col);
                                    ui.label(
                                        RichText::new(latency_grade(s.avg)).small().color(col),
                                    );
                                }
                                _ => {
                                    let note = if info.connected { "measuring…" } else { "standby" };
                                    ui.label(RichText::new(note).small().weak());
                                    for _ in 0..5 {
                                        ui.label("");
                                    }
                                }
                            }
                            ui.end_row();
                        }
                    });
            });

            ui.add_space(8.0);

            // 2. PC Platform & Build Info Card
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("PC Build & Platform Info").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Check Driver Versions").clicked() {
                            jump_view = Some(ActiveView::DriversUpdates);
                        }
                    });
                });
                ui.add_space(4.0);
                egui::Grid::new("pc_build_summary_grid")
                    .num_columns(2)
                    .spacing([18.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Processor:").weak());
                        ui.label(RichText::new(&self.pc_summary.cpu_name).strong());
                        ui.end_row();

                        ui.label(RichText::new("Graphics:").weak());
                        ui.label(format!(
                            "{}  (Driver {})",
                            self.pc_summary.gpu_name, self.pc_summary.gpu_driver
                        ));
                        ui.end_row();

                        ui.label(RichText::new("Motherboard:").weak());
                        ui.label(format!(
                            "{}  (BIOS {})",
                            self.pc_summary.board_name, self.pc_summary.bios_version
                        ));
                        ui.end_row();

                        ui.label(RichText::new("Installed RAM:").weak());
                        ui.label(format!("{} GB System Memory", self.pc_summary.total_ram_gb));
                        ui.end_row();
                    });
            });

            ui.add_space(10.0);
            ui.label(RichText::new("Peripherals & Audio Gear").strong());
            ui.add_space(4.0);

            // 3. Per-Device Quick Status Cards
            let snapshot: Vec<DeviceInfo> =
                self.devices.iter().map(|(info, _)| info.clone()).collect();
            for info in snapshot {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let status_badge = if info.connected {
                            RichText::new("[Online]")
                                .strong()
                                .color(Color32::from_rgb(100, 220, 140))
                        } else {
                            RichText::new("[Standby]")
                                .strong()
                                .color(Color32::from_rgb(235, 190, 95))
                        };
                        ui.label(status_badge);
                        ui.label(RichText::new(&info.name).strong());
                        if let Some(bat) = self.battery_badge_for(&info.id) {
                            ui.label(
                                RichText::new(format!("[{bat}]"))
                                    .small()
                                    .color(Color32::from_rgb(130, 200, 255)),
                            );
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Configure").clicked() {
                                jump_view = Some(ActiveView::Device(info.id.clone()));
                            }
                            if let Some(url) = &info.update_url
                                && ui.small_button("Updates").clicked()
                                && let Err(e) = open_external(url)
                            {
                                self.status_line = format!("Failed opening browser: {e}");
                            }
                        });
                    });

                    let mut details = vec![
                        info.category.display_group().to_owned(),
                        format!("Vendor: {}", info.vendor),
                    ];
                    if let Some(fw) = &info.firmware {
                        details.push(format!("FW/Spec: {fw}"));
                    }
                    if let (Some(v), Some(p)) = (info.vid, info.pid) {
                        details.push(format!("USB {v:04X}:{p:04X}"));
                    }
                    if let Some(stats) = self.latency_stats.get(&info.id)
                        && info.connected
                    {
                        details.push(format!("Latency: {:.2} ms", stats.avg));
                    }
                    ui.label(RichText::new(details.join("  •  ")).small().weak());

                    if !info.status_text.is_empty() {
                        ui.label(RichText::new(&info.status_text).small());
                    }
                });
                ui.add_space(5.0);
            }
        });

        if let Some(v) = jump_view {
            self.select_view(v);
        }
    }

    fn draw_usb_diagram_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("USB Hardware Topology Diagram");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Refresh USB Tree").clicked() {
                    self.usb_topology = collect_usb_topology();
                    self.manager.send(Command::Rescan);
                    self.status_line = "Refreshed USB bus & port topology".to_owned();
                }
                ui.checkbox(&mut self.usb_show_all_ports, "Show System / Sibling USB Devices");
            });
        });
        ui.separator();

        if let Some(tip) = &self.usb_topology.contention_tip {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(format!("Port Optimization Tip: {tip}"))
                        .small()
                        .color(Color32::from_rgb(235, 195, 95)),
                );
            });
            ui.add_space(6.0);
        }

        let mut jump_dev: Option<String> = None;
        let hd58x_info = self
            .devices
            .iter()
            .find(|(d, _)| d.driver == "hd58x_eq" && d.connected)
            .map(|(d, _)| d.clone());
        let hd58x_endpoint = hd58x_info.as_ref().and_then(|d| {
            match self.values.get(&(d.id.clone(), "output_endpoint".to_owned())) {
                Some(Value::Text(s)) => Some(s.clone()),
                _ => None,
            }
        });
        let razer_wireless_info = self
            .devices
            .iter()
            .find(|(d, _)| d.vid == Some(0x1532) && d.pid == Some(0x00B7) && d.connected)
            .map(|(d, _)| d.clone());

        let topology = self.usb_topology.clone();
        let mut matched_dev_ids: HashSet<String> = HashSet::new();

        egui::ScrollArea::vertical().show(ui, |ui| {
            // Host root controller node
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("PC HOST xHCI ROOT")
                            .strong()
                            .color(Color32::from_rgb(120, 195, 255)),
                    );
                    ui.separator();
                    ui.label(
                        RichText::new(format!(
                            "{}  •  {}",
                            self.pc_summary.cpu_name, self.pc_summary.board_name
                        ))
                        .small(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} Root Hubs  •  {} Active Hub Groups",
                                topology.root_hub_count,
                                topology.hubs.len()
                            ))
                            .small()
                            .weak(),
                        );
                    });
                });
            });
            ui.add_space(6.0);

            let line_col = Color32::from_rgb(72, 118, 185);
            for hub in &topology.hubs {
                let visible_ports: Vec<_> = hub
                    .ports
                    .iter()
                    .filter(|p| {
                        self.usb_show_all_ports
                            || self
                                .devices
                                .iter()
                                .any(|(d, _)| d.connected && d.vid == Some(p.vid) && d.pid == Some(p.pid))
                            || (p.is_audio_bridge && hd58x_info.is_some())
                    })
                    .collect();

                if visible_ports.is_empty() {
                    continue;
                }

                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&hub.hub_id)
                                .strong()
                                .color(Color32::from_rgb(130, 210, 255)),
                        );
                        ui.label(
                            RichText::new(format!(
                                "•  {}  •  {} active port(s)",
                                hub.controller_label,
                                hub.ports.len()
                            ))
                            .small()
                            .weak(),
                        );
                    });
                    ui.add_space(4.0);

                    for (idx, port) in visible_ports.iter().enumerate() {
                        let is_last = idx + 1 == visible_ports.len();
                        let matched_dev = self
                            .devices
                            .iter()
                            .find(|(d, _)| {
                                d.connected && d.vid == Some(port.vid) && d.pid == Some(port.pid)
                            })
                            .map(|(d, _)| d.clone());

                        ui.horizontal(|ui| {
                            // Painted bus tree connector
                            let (conn_rect, _) = ui.allocate_exact_size(
                                egui::vec2(26.0, 56.0),
                                egui::Sense::hover(),
                            );
                            let painter = ui.painter_at(conn_rect);
                            let x = conn_rect.center().x;
                            let y_mid = conn_rect.center().y;
                            let y_bot = if is_last { y_mid } else { conn_rect.bottom() };
                            painter.line_segment(
                                [egui::pos2(x, conn_rect.top()), egui::pos2(x, y_bot)],
                                egui::Stroke::new(2.0, line_col),
                            );
                            painter.line_segment(
                                [egui::pos2(x, y_mid), egui::pos2(conn_rect.right(), y_mid)],
                                egui::Stroke::new(2.0, line_col),
                            );

                            egui::Frame::group(ui.style()).show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!("[Port #{:02}]", port.port_num))
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(160, 195, 240)),
                                    );
                                    if let Some(ref dev) = matched_dev {
                                        matched_dev_ids.insert(dev.id.clone());
                                        ui.label(
                                            RichText::new("[OpenAIO Managed]")
                                                .small()
                                                .strong()
                                                .color(Color32::from_rgb(100, 220, 140)),
                                        );
                                        ui.label(RichText::new(&dev.name).strong());
                                    } else if port.is_audio_bridge {
                                        ui.label(
                                            RichText::new("[USB Audio Bridge]")
                                                .small()
                                                .color(Color32::from_rgb(235, 190, 95)),
                                        );
                                        ui.label(RichText::new(&port.raw_name).strong());
                                    } else {
                                        ui.label(
                                            RichText::new("[System USB]").small().weak(),
                                        );
                                        ui.label(&port.raw_name);
                                    }

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if let Some(ref dev) = matched_dev
                                                && ui.small_button("Configure ->").clicked()
                                            {
                                                jump_dev = Some(dev.id.clone());
                                            }
                                            ui.label(
                                                RichText::new(format!(
                                                    "{:04X}:{:04X}",
                                                    port.vid, port.pid
                                                ))
                                                .small()
                                                .weak(),
                                            );
                                        },
                                    );
                                });

                                let mut sub = Vec::new();
                                if !port.interfaces.is_empty() {
                                    sub.push(format!("Interfaces: {}", port.interfaces.join(", ")));
                                }
                                sub.push(format!("Svc: {}", port.service));
                                if let Some(ref dev) = matched_dev {
                                    sub.push(format!("Input: {}", self.input_poll_label(dev)));
                                    if let Some(st) = self.latency_stats.get(&dev.id) {
                                        sub.push(format!("Cmd RTT: {:.2} ms", st.avg));
                                    }
                                    if let Some(bat) = self.battery_badge_for(&dev.id) {
                                        sub.push(format!("Battery: {bat}"));
                                    }
                                }
                                ui.label(RichText::new(sub.join("  •  ")).small().weak());

                                // Wireless 2.4 GHz RF child link
                                if port.is_wireless_dongle
                                    && let Some(ref mouse) = razer_wireless_info
                                {
                                    ui.horizontal(|ui| {
                                        ui.add_space(12.0);
                                        ui.label(
                                            RichText::new("~ ~ 2.4 GHz HyperSpeed RF ~ ~>")
                                                .small()
                                                .color(Color32::from_rgb(110, 210, 255)),
                                        );
                                        ui.label(RichText::new(&mouse.name).small().strong());
                                        if let Some(bat) = self.battery_badge_for(&mouse.id) {
                                            ui.label(
                                                RichText::new(format!("[{bat}]"))
                                                    .small()
                                                    .color(Color32::from_rgb(130, 200, 255)),
                                            );
                                        }
                                    });
                                }

                                // 3.5 mm analog headphones link (Realtek USB Audio or Yeti Nano)
                                let linked_hd58x = if let (Some(hd), Some(ep)) =
                                    (hd58x_info.as_ref(), hd58x_endpoint.as_ref())
                                {
                                    let ep_l = ep.to_ascii_lowercase();
                                    let matches_port = (port.vid == 0x0414
                                        && port.pid == 0xA014
                                        && ep_l.contains("realtek"))
                                        || (port.vid == 0x046D
                                            && port.pid == 0x0AB1
                                            && ep_l.contains("yeti"));
                                    if matches_port { Some(hd) } else { None }
                                } else {
                                    None
                                };
                                if let Some(hd) = linked_hd58x {
                                    matched_dev_ids.insert(hd.id.clone());
                                    ui.horizontal(|ui| {
                                        ui.add_space(12.0);
                                        ui.label(
                                            RichText::new("== 3.5mm Analog Audio ==>")
                                                .small()
                                                .color(Color32::from_rgb(235, 190, 95)),
                                        );
                                        ui.label(RichText::new(&hd.name).small().strong());
                                        if ui.small_button("Configure ->").clicked() {
                                            jump_dev = Some(hd.id.clone());
                                        }
                                    });
                                }
                            });
                        });
                    }
                });
                ui.add_space(6.0);
            }

            // Standby / unplugged / virtual devices not on active USB bus
            let unmapped: Vec<_> = self
                .devices
                .iter()
                .filter(|(d, _)| !matched_dev_ids.contains(&d.id))
                .map(|(d, _)| d.clone())
                .collect();
            if !unmapped.is_empty() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new("Standby / Non-USB / Unplugged Profiles").strong(),
                    );
                    ui.add_space(4.0);
                    for dev in unmapped {
                        ui.horizontal(|ui| {
                            let tag = if dev.connected { "[Virtual/Audio]" } else { "[Standby]" };
                            ui.label(
                                RichText::new(tag)
                                    .small()
                                    .color(Color32::from_rgb(235, 190, 95)),
                            );
                            ui.label(&dev.name);
                            ui.label(RichText::new(&dev.transport).small().weak());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Configure ->").clicked() {
                                        jump_dev = Some(dev.id.clone());
                                    }
                                },
                            );
                        });
                    }
                });
            }
        });

        if let Some(dev_id) = jump_dev {
            self.select_view(ActiveView::Device(dev_id));
        }
    }

    fn draw_drivers_updates_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Drivers, Firmware & Updates");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Open Device Manager").clicked()
                    && let Err(e) = open_external("devmgmt.msc")
                {
                    self.status_line = format!("Could not launch Device Manager: {e}");
                }
                if ui.button("Open Windows Update").clicked()
                    && let Err(e) = open_external("ms-settings:windowsupdate")
                {
                    self.status_line = format!("Could not open Windows Update: {e}");
                }
                if ui.button("Refresh Driver Scan").clicked() {
                    self.pc_summary = collect_pc_hardware_summary();
                    self.manager.send(Command::Rescan);
                    self.status_line = "Refreshed system driver & firmware inventory".to_owned();
                }
            });
        });
        ui.separator();

        let mut jump_dev: Option<String> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("Peripheral Firmware & Companion Updates").strong());
                ui.add_space(4.0);

                egui::Grid::new("peripheral_updates_grid")
                    .striped(true)
                    .spacing([14.0, 7.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Status").small().strong());
                        ui.label(RichText::new("Device").small().strong());
                        ui.label(RichText::new("Firmware / Spec").small().strong());
                        ui.label(RichText::new("Driver / Transport").small().strong());
                        ui.label(RichText::new("Actions").small().strong());
                        ui.end_row();

                        let devs: Vec<DeviceInfo> =
                            self.devices.iter().map(|(d, _)| d.clone()).collect();
                        for d in devs {
                            if d.connected {
                                ui.label(
                                    RichText::new("[Online]")
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(100, 220, 140)),
                                );
                            } else {
                                ui.label(
                                    RichText::new("[Standby]")
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(235, 190, 95)),
                                );
                            }
                            ui.label(RichText::new(&d.name).strong());
                            ui.label(d.firmware.as_deref().unwrap_or("Standard USB/Audio"));
                            let tr = if d.transport.is_empty() {
                                d.driver.clone()
                            } else {
                                format!("{} ({})", d.transport, d.driver)
                            };
                            ui.label(RichText::new(tr).small());

                            ui.horizontal(|ui| {
                                if ui.small_button("Configure").clicked() {
                                    jump_dev = Some(d.id.clone());
                                }
                                if let Some(url) = &d.update_url {
                                    let lbl = d
                                        .update_label
                                        .as_deref()
                                        .unwrap_or("Open Vendor Updater");
                                    if ui.small_button(lbl).clicked()
                                        && let Err(e) = open_external(url)
                                    {
                                        self.status_line = format!("Failed opening link: {e}");
                                    }
                                }
                            });
                            ui.end_row();
                        }
                    });
            });

            ui.add_space(10.0);

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("PC Build & Signed Windows Drivers").strong());
                ui.add_space(4.0);

                egui::Grid::new("system_drivers_grid")
                    .striped(true)
                    .spacing([14.0, 7.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Health").small().strong());
                        ui.label(RichText::new("Category").small().strong());
                        ui.label(RichText::new("Component").small().strong());
                        ui.label(RichText::new("Installed Version").small().strong());
                        ui.label(RichText::new("Notes").small().strong());
                        ui.label(RichText::new("Support / Update").small().strong());
                        ui.end_row();

                        let comps = self.pc_summary.components.clone();
                        for c in comps {
                            if c.healthy {
                                ui.label(
                                    RichText::new("[OK]")
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(100, 220, 140)),
                                );
                            } else {
                                ui.label(
                                    RichText::new("[Optional]")
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(235, 190, 95)),
                                );
                            }
                            ui.label(RichText::new(&c.category).small().weak());
                            ui.label(RichText::new(&c.name).strong());
                            let ver_str = if c.date.is_empty() {
                                c.version.clone()
                            } else {
                                format!("{} ({})", c.version, c.date)
                            };
                            ui.label(RichText::new(ver_str).small());
                            ui.label(RichText::new(&c.status_note).small().weak());
                            if ui.small_button(&c.update_label).clicked()
                                && let Err(e) = open_external(&c.update_url)
                            {
                                self.status_line = format!("Failed opening link: {e}");
                            }
                            ui.end_row();
                        }
                    });
            });
        });

        if let Some(dev_id) = jump_dev {
            self.select_view(ActiveView::Device(dev_id));
        }
    }

    fn draw_settings_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Settings, Profiles & Plugins");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Quit OpenAIO").clicked() {
                    self.quit_requested = true;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if self.settings.enable_tray_icon
                    && self.tray.is_active()
                    && ui.button("Hide to System Tray").clicked()
                {
                    let _ = self.tray.hide_main_window();
                    if self.settings.low_footprint_mode {
                        trim_process_working_set();
                    }
                }
            });
        });
        ui.add_space(6.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. Startup, Window & System Tray
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("1. Startup, Window & System Tray").strong());
                ui.add_space(4.0);

                let mut apply = self.settings.apply_on_connect;
                if ui
                    .checkbox(
                        &mut apply,
                        "Re-apply saved device settings automatically when connected (including Standby profiles)",
                    )
                    .changed()
                {
                    self.settings.apply_on_connect = apply;
                    self.settings_dirty_at = Some(Instant::now());
                    self.manager.send(Command::UpdateSettings {
                        apply_on_connect: self.settings.apply_on_connect,
                        devices: self.settings.devices.clone(),
                    });
                }

                ui.horizontal_wrapped(|ui| {
                    let mut autostart = self.settings.start_with_windows;
                    if ui
                        .checkbox(&mut autostart, "Start OpenAIO when Windows starts")
                        .changed()
                    {
                        match std::env::current_exe()
                            .map_err(|e| e.to_string())
                            .and_then(|exe| {
                                set_start_with_windows_args(
                                    autostart,
                                    &exe,
                                    self.settings.start_minimized,
                                )
                                .map_err(|e| e.to_string())
                            }) {
                            Ok(()) => {
                                self.settings.start_with_windows = autostart;
                                self.settings_dirty_at = Some(Instant::now());
                                self.push_log(if autostart {
                                    "Enabled Start with Windows"
                                } else {
                                    "Disabled Start with Windows"
                                });
                            }
                            Err(e) => {
                                self.push_log(format!("Autostart update failed: {e}"));
                            }
                        }
                    }

                    let mut start_min = self.settings.start_minimized;
                    if ui
                        .checkbox(&mut start_min, "Start minimized / in tray")
                        .changed()
                    {
                        self.settings.start_minimized = start_min;
                        self.settings_dirty_at = Some(Instant::now());
                        if self.settings.start_with_windows
                            && let Ok(exe) = std::env::current_exe()
                        {
                            let _ = set_start_with_windows_args(true, &exe, start_min);
                        }
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    let mut tray_en = self.settings.enable_tray_icon;
                    if ui
                        .checkbox(&mut tray_en, "Show Windows System Tray icon")
                        .changed()
                    {
                        self.settings.enable_tray_icon = tray_en;
                        self.last_tray_sig = None;
                        self.settings_dirty_at = Some(Instant::now());
                    }
                    let mut close_tray = self.settings.close_to_tray;
                    if ui
                        .add_enabled(
                            self.settings.enable_tray_icon && self.tray.is_active(),
                            egui::Checkbox::new(
                                &mut close_tray,
                                "Close [X] button hides to tray instead of quitting",
                            ),
                        )
                        .changed()
                    {
                        self.settings.close_to_tray = close_tray;
                        self.settings_dirty_at = Some(Instant::now());
                    }
                    let mut min_tray = self.settings.minimize_to_tray;
                    if ui
                        .add_enabled(
                            self.settings.enable_tray_icon && self.tray.is_active(),
                            egui::Checkbox::new(&mut min_tray, "Hide from taskbar when minimized"),
                        )
                        .changed()
                    {
                        self.settings.minimize_to_tray = min_tray;
                        self.settings_dirty_at = Some(Instant::now());
                    }
                });
            });

            ui.add_space(8.0);

            // 2. Appearance, Theme & Layout Options
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("2. Appearance, Theme & Layout").strong());
                ui.add_space(4.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label("Color Theme:");
                    let mut picked_theme = self.settings.theme_preset.clone();
                    egui::ComboBox::from_id_salt("settings_theme_combo")
                        .selected_text(theme_label(&picked_theme))
                        .show_ui(ui, |ui| {
                            for (code, label) in THEME_PRESETS {
                                ui.selectable_value(&mut picked_theme, code.to_owned(), label);
                            }
                        });
                    if picked_theme != self.settings.theme_preset {
                        self.settings.theme_preset = picked_theme;
                        self.last_theme_sig = None;
                        self.settings_dirty_at = Some(Instant::now());
                    }

                    ui.separator();
                    ui.label("UI Zoom:");
                    let mut scale_f = self.settings.ui_scale_pct as f32;
                    let r = ui.add(
                        egui::Slider::new(&mut scale_f, 85.0..=140.0)
                            .step_by(5.0)
                            .suffix("%")
                            .fixed_decimals(0),
                    );
                    if r.changed() {
                        self.settings.ui_scale_pct = scale_f.round().clamp(85.0, 140.0) as u32;
                        self.last_theme_sig = None;
                        self.settings_dirty_at = Some(Instant::now());
                    }
                    for pct in [90u32, 100, 110, 125] {
                        if ui
                            .selectable_label(self.settings.ui_scale_pct == pct, format!("{pct}%"))
                            .clicked()
                        {
                            self.settings.ui_scale_pct = pct;
                            self.last_theme_sig = None;
                            self.settings_dirty_at = Some(Instant::now());
                        }
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    if ui
                        .checkbox(&mut self.settings.compact_ui, "Compact UI spacing")
                        .changed()
                    {
                        self.last_theme_sig = None;
                        self.settings_dirty_at = Some(Instant::now());
                    }
                    if ui
                        .checkbox(
                            &mut self.settings.confirm_changes,
                            "Confirm before applying changes",
                        )
                        .changed()
                    {
                        self.settings_dirty_at = Some(Instant::now());
                    }
                    if ui
                        .checkbox(
                            &mut self.settings.show_standby_devices,
                            "Show Standby / unplugged devices in sidebar",
                        )
                        .changed()
                    {
                        self.settings_dirty_at = Some(Instant::now());
                    }
                    if ui
                        .checkbox(
                            &mut self.settings.show_sidebar_badges,
                            "Show battery & latency badges in sidebar",
                        )
                        .changed()
                    {
                        self.settings_dirty_at = Some(Instant::now());
                    }
                    if ui
                        .checkbox(
                            &mut self.settings.show_inline_current_tags,
                            "Show inline [Current: ...] tags beside controls",
                        )
                        .changed()
                    {
                        self.settings_dirty_at = Some(Instant::now());
                    }
                });
                ui.label(
                    RichText::new(
                        "Shortcuts: F5 / Ctrl+R Rescan  •  Ctrl+1..5 Switch Pages  •  Ctrl+F Filter Device Controls",
                    )
                    .small()
                    .weak(),
                );
            });

            ui.add_space(8.0);

            // 3. Performance, Polling & Eco Mode
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("3. Performance, Polling & Eco Footprint").strong());
                ui.add_space(4.0);

                let mut eco = self.settings.low_footprint_mode;
                if ui
                    .checkbox(
                        &mut eco,
                        "Low Background Footprint (Eco Mode — slows unfocused polling & trims RAM)",
                    )
                    .changed()
                {
                    self.settings.low_footprint_mode = eco;
                    self.settings_dirty_at = Some(Instant::now());
                    self.last_power_sig = None;
                    if eco {
                        trim_process_working_set();
                        self.live_metrics = self.perf_sampler.sample();
                    }
                    self.push_log(if eco {
                        "Enabled Low Background Footprint (Eco Mode)"
                    } else {
                        "Disabled Eco Mode (continuous fast polling)"
                    });
                }

                ui.horizontal_wrapped(|ui| {
                    ui.label("Hardware Poll Interval:");
                    let mut poll_s = self.settings.poll_interval_secs as f64;
                    if ui
                        .add(
                            egui::Slider::new(&mut poll_s, 2.0..=120.0)
                                .step_by(1.0)
                                .suffix(" s")
                                .fixed_decimals(0),
                        )
                        .changed()
                    {
                        self.settings.poll_interval_secs = poll_s.round().clamp(2.0, 120.0) as u32;
                        self.last_polling_sig = None;
                        self.settings_dirty_at = Some(Instant::now());
                    }

                    ui.separator();
                    ui.label("Audio/Wheel Meter Rate:");
                    for fps in [10u32, 20, 30, 60] {
                        if ui
                            .selectable_label(self.settings.meter_fps == fps, format!("{fps} Hz"))
                            .clicked()
                        {
                            self.settings.meter_fps = fps;
                            self.last_polling_sig = None;
                            self.settings_dirty_at = Some(Instant::now());
                        }
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    if ui
                        .checkbox(
                            &mut self.settings.background_latency_probes,
                            "Measure background Command RTT latency on Overview",
                        )
                        .changed()
                    {
                        self.last_polling_sig = None;
                        self.settings_dirty_at = Some(Instant::now());
                    }

                    ui.separator();
                    ui.label("Auto RAM Trim (Unfocused):");
                    for (mins, lbl) in [(0u32, "Off"), (1, "1m"), (5, "5m"), (15, "15m")] {
                        if ui
                            .selectable_label(self.settings.auto_trim_mins == mins, lbl)
                            .clicked()
                        {
                            self.settings.auto_trim_mins = mins;
                            self.settings_dirty_at = Some(Instant::now());
                        }
                    }

                    if ui.button("Trim Background Memory Now").clicked() {
                        let ok = trim_process_working_set();
                        self.live_metrics = self.perf_sampler.sample();
                        let note = if ok {
                            format!(
                                "Trimmed working set -> Private {:.1} MB / WS {:.1} MB",
                                self.live_metrics.app_private_mb,
                                self.live_metrics.app_working_set_mb
                            )
                        } else {
                            "Working set trim requested".to_owned()
                        };
                        self.push_log(note);
                    }
                });
            });

            ui.add_space(8.0);

            // 4. Automatic Game / Application Profile Switching
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("4. Automatic Game & App Profile Switching").strong());
                ui.add_space(4.0);

                let profile_names = self.settings.profile_names();
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .checkbox(
                            &mut self.settings.auto_profile_enabled,
                            "Auto-switch profile when matching game/app focuses",
                        )
                        .changed()
                    {
                        self.settings_dirty_at = Some(Instant::now());
                    }
                    ui.separator();
                    ui.label("Fallback / Desktop Profile:");
                    let mut fb = self.settings.fallback_profile.clone();
                    egui::ComboBox::from_id_salt("auto_prof_fallback")
                        .selected_text(&fb)
                        .show_ui(ui, |ui| {
                            for name in &profile_names {
                                ui.selectable_value(&mut fb, name.clone(), name);
                            }
                        });
                    if fb != self.settings.fallback_profile {
                        self.settings.fallback_profile = fb;
                        self.settings_dirty_at = Some(Instant::now());
                    }
                });

                let mut remove_idx: Option<usize> = None;
                let mut rules_changed = false;
                if !self.settings.auto_profile_rules.is_empty() {
                    egui::Grid::new("auto_profile_rules_grid")
                        .striped(true)
                        .spacing([10.0, 5.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("On").small().strong());
                            ui.label(RichText::new("Executable (.exe)").small().strong());
                            ui.label(RichText::new("Target Profile").small().strong());
                            ui.label("");
                            ui.end_row();
                            for (idx, rule) in
                                self.settings.auto_profile_rules.iter_mut().enumerate()
                            {
                                if ui.checkbox(&mut rule.enabled, "").changed() {
                                    rules_changed = true;
                                }
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut rule.exe_name)
                                            .desired_width(210.0),
                                    )
                                    .changed()
                                {
                                    rules_changed = true;
                                }
                                let prev_p = rule.profile_name.clone();
                                egui::ComboBox::from_id_salt(("auto_rule_prof", idx))
                                    .selected_text(&rule.profile_name)
                                    .show_ui(ui, |ui| {
                                        for name in &profile_names {
                                            ui.selectable_value(
                                                &mut rule.profile_name,
                                                name.clone(),
                                                name,
                                            );
                                        }
                                    });
                                if rule.profile_name != prev_p {
                                    rules_changed = true;
                                }
                                if ui.small_button("X").clicked() {
                                    remove_idx = Some(idx);
                                }
                                ui.end_row();
                            }
                        });
                }
                if let Some(idx) = remove_idx {
                    self.settings.auto_profile_rules.remove(idx);
                    rules_changed = true;
                }
                if rules_changed {
                    self.settings_dirty_at = Some(Instant::now());
                }

                ui.add_space(4.0);
                if !profile_names.contains(&self.new_rule_profile) {
                    self.new_rule_profile = self.settings.active_profile.clone();
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label("Add Rule:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_rule_exe)
                            .desired_width(190.0)
                            .hint_text("e.g. ForzaHorizon5.exe"),
                    );
                    egui::ComboBox::from_id_salt("new_auto_rule_prof")
                        .selected_text(&self.new_rule_profile)
                        .show_ui(ui, |ui| {
                            for name in &profile_names {
                                ui.selectable_value(&mut self.new_rule_profile, name.clone(), name);
                            }
                        });
                    if ui
                        .add_enabled(!self.new_rule_exe.trim().is_empty(), egui::Button::new("+ Add"))
                        .clicked()
                    {
                        let exe = self.new_rule_exe.trim().to_owned();
                        self.settings.auto_profile_rules.push(AutoProfileRule {
                            enabled: true,
                            exe_name: exe.clone(),
                            profile_name: self.new_rule_profile.clone(),
                        });
                        self.new_rule_exe.clear();
                        self.settings_dirty_at = Some(Instant::now());
                        self.push_log(format!("Added auto-profile rule for {exe}"));
                    }
                    if let Some(ref last_exe) = self.last_external_exe
                        && ui
                            .small_button(format!("Use Last App ({last_exe})"))
                            .clicked()
                    {
                        self.new_rule_exe = last_exe.clone();
                    }
                    for sample_exe in [
                        "ForzaHorizon5.exe",
                        "cs2.exe",
                        "VALORANT-Win64-Shipping.exe",
                    ] {
                        if ui.small_button(sample_exe).clicked() {
                            self.new_rule_exe = sample_exe.to_owned();
                        }
                    }
                });
            });

            ui.add_space(8.0);

            // 5. Plugins, Backups & Activity Diagnostics
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("5. Plugins, Backups & Activity Diagnostics").strong());
                ui.add_space(4.0);

                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open plugins folder").clicked() {
                        let user_dir = Settings::user_plugins_dir();
                        if let Err(e) = fs::create_dir_all(&user_dir) {
                            self.push_log(format!("Could not create plugins folder: {e}"));
                        } else if let Err(e) =
                            ProcessCommand::new("explorer.exe").arg(&user_dir).spawn()
                        {
                            self.push_log(format!("Could not open Explorer: {e}"));
                        }
                    }

                    if ui.button("Open config & backups folder").clicked() {
                        let cfg_dir = Settings::config_dir();
                        let _ = fs::create_dir_all(&cfg_dir);
                        if let Err(e) = ProcessCommand::new("explorer.exe").arg(&cfg_dir).spawn() {
                            self.push_log(format!("Could not open Explorer: {e}"));
                        }
                    }

                    if ui.button("Reload plugins").clicked() {
                        self.push_log("Reloading plugins…");
                        self.manager.send(Command::ReloadPlugins);
                    }

                    if ui.button("Rescan devices").clicked() {
                        self.push_log("Rescanning devices…");
                        self.manager.send(Command::Rescan);
                    }

                    if ui.button("Export Settings (.toml)").clicked() {
                        match self.settings.to_toml_string() {
                            Ok(raw) => {
                                if let Some(path) = rfd::FileDialog::new()
                                    .set_file_name("open-aio-settings.toml")
                                    .add_filter("OpenAIO Settings", &["toml"])
                                    .save_file()
                                {
                                    match fs::write(&path, raw) {
                                        Ok(()) => {
                                            self.push_log(format!(
                                                "Exported settings to {}",
                                                path.display()
                                            ));
                                        }
                                        Err(e) => {
                                            self.push_log(format!("Export failed: {e}"));
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                self.push_log(format!("Serialize failed: {e}"));
                            }
                        }
                    }

                    if ui.button("Import Settings (.toml)").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("OpenAIO Settings", &["toml"])
                            .pick_file()
                    {
                        match fs::read_to_string(&path)
                            .map_err(|e| e.to_string())
                            .and_then(|raw| Settings::from_toml_str(&raw).map_err(|e| e.to_string()))
                        {
                            Ok(imported) => {
                                let devices_copy = imported.devices.clone();
                                self.settings = imported;
                                self.last_theme_sig = None;
                                self.last_tray_sig = None;
                                self.last_polling_sig = None;
                                self.last_power_sig = None;
                                self.autoclicker.send(AutoClickerCommand::UpdateConfig(
                                    self.settings.autoclicker.clone(),
                                ));
                                self.apply_device_map_to_runtime(&devices_copy);
                                self.settings_dirty_at = Some(Instant::now());
                                self.push_log(format!("Imported settings from {}", path.display()));
                            }
                            Err(e) => {
                                self.push_log(format!("Import failed: {e}"));
                            }
                        }
                    }

                    if ui.button("Reset App Preferences").clicked() {
                        self.settings.reset_preferences_keep_profiles();
                        self.last_theme_sig = None;
                        self.last_tray_sig = None;
                        self.last_polling_sig = None;
                        self.last_power_sig = None;
                        self.settings_dirty_at = Some(Instant::now());
                        self.push_log("Reset app preferences to defaults (profiles kept)");
                    }

                    if ui.button("Copy Diagnostic Summary").clicked() {
                        let online = self.devices.iter().filter(|(d, _)| d.connected).count();
                        let mut report = format!(
                            "OpenAIO v{} Diagnostic Report\nCPU: {} ({} threads)\nBoard: {} (BIOS {})\nGPU: {} ({})\nMemory: {:.1}/{:.0} GB (Private {:.1} MB, WS {:.0} MB)\nActive Profile: {} (Devices: {online}/{} online)\n\nDevices:\n",
                            env!("CARGO_PKG_VERSION"),
                            self.pc_summary.cpu_name,
                            self.pc_summary.cpu_cores_logical,
                            self.pc_summary.board_name,
                            self.pc_summary.bios_version,
                            self.pc_summary.gpu_name,
                            self.pc_summary.gpu_driver,
                            self.live_metrics.ram_used_gb,
                            self.live_metrics.ram_total_gb,
                            self.live_metrics.app_private_mb,
                            self.live_metrics.app_working_set_mb,
                            self.settings.active_profile,
                            self.devices.len()
                        );
                        for (d, _) in &self.devices {
                            let lat = self
                                .latency_stats
                                .get(&d.id)
                                .map(|s| format!("{:.2} ms", s.avg))
                                .unwrap_or_else(|| "n/a".to_owned());
                            report.push_str(&format!(
                                "- [{}] {} ({}) fw={} rtt={lat}\n",
                                if d.connected { "ON" } else { "STANDBY" },
                                d.name,
                                d.driver,
                                d.firmware.as_deref().unwrap_or("n/a")
                            ));
                        }
                        ui.ctx().copy_text(report);
                        self.push_log("Copied full diagnostic summary to clipboard");
                    }
                });

                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("Settings file: {}", Settings::path().display()))
                        .small()
                        .weak(),
                );
                for dir in plugin_search_dirs() {
                    ui.label(
                        RichText::new(format!("Plugin search path: {}", dir.display()))
                            .small()
                            .weak(),
                    );
                }
                ui.label(
                    RichText::new(
                        "Security note: Plugin DLLs load in-process. Only install trusted plugins.",
                    )
                    .small()
                    .color(Color32::from_rgb(220, 180, 100)),
                );

                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Recent Activity Log").small().strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Clear Log").clicked() {
                            self.activity_log.clear();
                        }
                    });
                });
                egui::ScrollArea::vertical()
                    .id_salt("activity_log_scroll")
                    .max_height(130.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &self.activity_log {
                            ui.label(RichText::new(line).small().monospace());
                        }
                    });
            });
        });
    }

    fn draw_device_page(&mut self, ui: &mut egui::Ui, dev_id: &str) {
        let Some((info, controls)) = self
            .devices
            .iter()
            .find(|(d, _)| d.id == dev_id)
            .cloned()
        else {
            ui.label("Device disconnected.");
            return;
        };

        // Status, Info & Driver Updates Header Card
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let badge = if info.connected {
                    RichText::new("[Online]")
                        .strong()
                        .color(Color32::from_rgb(100, 220, 140))
                } else {
                    RichText::new("[Standby]")
                        .strong()
                        .color(Color32::from_rgb(235, 190, 95))
                };
                ui.label(badge);
                ui.heading(&info.name);
                if let Some(bat) = self.battery_badge_for(&info.id) {
                    ui.label(
                        RichText::new(format!("[{bat}]"))
                            .strong()
                            .color(Color32::from_rgb(130, 200, 255)),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Refresh Values").clicked() {
                        for ctrl in &controls {
                            if !matches!(ctrl.kind, ControlKind::Action) {
                                self.manager.send(Command::Get {
                                    dev: info.id.clone(),
                                    ctrl: ctrl.id.clone(),
                                });
                            }
                        }
                    }
                    if let Some(url) = &info.update_url {
                        let btn_lbl = info
                            .update_label
                            .as_deref()
                            .unwrap_or("Firmware & Driver Updates");
                        if ui.button(btn_lbl).clicked()
                            && let Err(e) = open_external(url)
                        {
                            self.status_line = format!("Failed opening update page: {e}");
                        }
                    }
                });
            });

            let mut meta = vec![format!("Vendor: {}", info.vendor)];
            if !info.transport.is_empty() {
                meta.push(format!("Transport: {}", info.transport));
            }
            if let (Some(vid), Some(pid)) = (info.vid, info.pid) {
                meta.push(format!("USB {vid:04X}:{pid:04X}"));
            }
            if let Some(fw) = &info.firmware {
                meta.push(format!("FW/Spec: {fw}"));
            }
            meta.push(format!("Driver: {}", info.driver));
            if let Some(stats) = self.latency_stats.get(&info.id)
                && info.connected
            {
                meta.push(format!(
                    "I/O Latency: {:.2} ms (avg {:.2} • min {:.2} • max {:.2})",
                    stats.last, stats.avg, stats.min, stats.max
                ));
            }
            ui.label(RichText::new(meta.join("  •  ")).small().weak());

            if info.connected
                && let Some(stats) = self.latency_stats.get(&info.id)
            {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Latency (last 60 s):").small().weak());
                    draw_sparkline(ui, &stats.history, 220.0, 24.0, latency_color(stats.avg));
                    ui.label(
                        RichText::new(latency_grade(stats.avg))
                            .small()
                            .strong()
                            .color(latency_color(stats.avg)),
                    );
                });
            }

            if !info.status_text.is_empty() {
                ui.label(RichText::new(&info.status_text).small());
            }
        });
        ui.add_space(6.0);

        self.draw_device_current_summary(ui, &info.id, &controls);
        ui.add_space(6.0);

        // Preserve control group order as declared by the driver.
        let mut group_order: Vec<String> = Vec::new();
        let mut by_group: HashMap<String, Vec<Control>> = HashMap::new();
        for ctrl in controls {
            if !by_group.contains_key(&ctrl.group) {
                group_order.push(ctrl.group.clone());
            }
            by_group.entry(ctrl.group.clone()).or_default().push(ctrl);
        }

        // Section Filter Pills + Search Bar
        let mut selected_section = self
            .device_section_filter
            .get(&info.id)
            .cloned()
            .unwrap_or_else(|| "All".to_owned());
        if selected_section != "All" && !group_order.contains(&selected_section) {
            selected_section = "All".to_owned();
        }
        let search_buf = self
            .device_ctrl_search
            .entry(info.id.clone())
            .or_default();

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(selected_section == "All", RichText::new("All").small().strong())
                    .clicked()
                {
                    selected_section = "All".to_owned();
                }
                for g in &group_order {
                    if ui
                        .selectable_label(selected_section == *g, RichText::new(g).small())
                        .clicked()
                    {
                        selected_section = g.clone();
                    }
                }
                ui.separator();
                ui.label(RichText::new("Search:").small().weak());
                let search_resp = ui.add(
                    egui::TextEdit::singleline(search_buf)
                        .desired_width(140.0)
                        .hint_text("Filter controls (Ctrl+F)…"),
                );
                if self.focus_ctrl_search {
                    search_resp.request_focus();
                    self.focus_ctrl_search = false;
                }
                if !search_buf.is_empty() && ui.small_button("X").clicked() {
                    search_buf.clear();
                }
            });
        });
        let search_q = search_buf.trim().to_ascii_lowercase();
        self.device_section_filter
            .insert(info.id.clone(), selected_section.clone());
        ui.add_space(6.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            if search_q.is_empty()
                && info.id == "g29:logitech-g29"
                && (selected_section == "All" || selected_section == "Forza Horizon 5 Sync")
            {
                self.draw_g29_sim_dash_card(ui, &info.id);
                ui.add_space(8.0);
            }
            if search_q.is_empty()
                && info.category == DeviceCategory::Mouse
                && matches!(
                    selected_section.as_str(),
                    "All" | "DPI & Sensitivity" | "Focus Pro Sensor"
                )
            {
                self.draw_mouse_edpi_card(ui, &info.id);
                ui.add_space(8.0);
            }

            for group_name in group_order {
                if selected_section != "All" && selected_section != group_name {
                    continue;
                }
                let Some(group_ctrls) = by_group.remove(&group_name) else {
                    continue;
                };
                let visible_ctrls: Vec<Control> = group_ctrls
                    .into_iter()
                    .filter(|c| {
                        search_q.is_empty()
                            || c.label.to_ascii_lowercase().contains(&search_q)
                            || c.id.to_ascii_lowercase().contains(&search_q)
                    })
                    .collect();
                if visible_ctrls.is_empty() {
                    continue;
                }
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new(&group_name).strong());
                    ui.add_space(4.0);

                    for ctrl in visible_ctrls {
                        self.draw_control(ui, &info.id, &ctrl);
                    }
                });
                ui.add_space(8.0);
            }
        });
    }

    fn draw_device_current_summary(
        &mut self,
        ui: &mut egui::Ui,
        dev_id: &str,
        controls: &[Control],
    ) {
        let mut items: Vec<(String, String)> = Vec::new();
        for ctrl in controls {
            if matches!(
                ctrl.kind,
                ControlKind::Action
                    | ControlKind::Meter
                    | ControlKind::KeyGrid { .. }
                    | ControlKind::HallEffect { .. }
                    | ControlKind::Eq
            ) {
                continue;
            }
            if !ctrl.writable && ctrl.id != "battery" && ctrl.id != "active_mode" {
                continue;
            }
            let key = (dev_id.to_owned(), ctrl.id.clone());
            let Some(val) = self.values.get(&key) else {
                continue;
            };
            items.push((ctrl.label.clone(), format_control_value(ctrl, Some(val))));
            if items.len() >= 8 {
                break;
            }
        }

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Current Active Settings").small().strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let mut confirm = self.settings.confirm_changes;
                    if ui
                        .checkbox(&mut confirm, "Confirm Before Apply")
                        .changed()
                    {
                        self.settings.confirm_changes = confirm;
                        self.settings_dirty_at = Some(Instant::now());
                    }
                });
            });
            if items.is_empty() {
                ui.label(RichText::new("Reading live hardware configuration…").small().weak());
            } else {
                ui.horizontal_wrapped(|ui| {
                    for (idx, (lbl, val_str)) in items.iter().enumerate() {
                        if idx > 0 {
                            ui.separator();
                        }
                        ui.label(RichText::new(format!("{lbl}:")).small().weak());
                        ui.label(
                            RichText::new(val_str)
                                .small()
                                .strong()
                                .color(Color32::from_rgb(175, 220, 255)),
                        );
                    }
                });
            }
        });
    }

    fn draw_g29_sim_dash_card(&mut self, ui: &mut egui::Ui, dev_id: &str) {
        let snap = global_forza_snapshot();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Forza Horizon 5 Sim-Rig Dash").strong());
                let (status_txt, status_col) = if !snap.enabled {
                    ("SYNC DISABLED", Color32::from_rgb(160, 170, 185))
                } else if snap.bind_error.is_some() {
                    ("UDP BIND ERROR", Color32::from_rgb(240, 100, 100))
                } else if snap.simulating {
                    ("SIMULATING SWEEP", Color32::from_rgb(110, 210, 255))
                } else if snap.active_stream {
                    ("STREAMING LIVE", Color32::from_rgb(100, 225, 140))
                } else {
                    ("LISTENING UDP", Color32::from_rgb(235, 195, 95))
                };
                ui.label(RichText::new(format!("[{status_txt}]")).small().strong().color(status_col));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Reset Redline").clicked() {
                        self.queue_set(dev_id, "fh5_reset_redline", Value::Bool(true), false, true);
                    }
                    if ui.small_button("Simulate RPM Sweep").clicked() {
                        self.queue_set(dev_id, "fh5_simulate_sweep", Value::Bool(true), false, true);
                    }
                    if ui.small_button("Test FFB Pulse").clicked() {
                        self.queue_set(dev_id, "test_ffb_jolt", Value::Bool(true), false, true);
                    }
                    if ui.small_button("Release Desktop Spring").clicked() {
                        self.user_initiated_sets
                            .insert((dev_id.to_owned(), "release_autocenter".to_owned()));
                        self.queue_set(dev_id, "release_autocenter", Value::Bool(true), false, true);
                    }
                    if ui.small_button("Copy Port").clicked() {
                        let p = snap.port.to_string();
                        ui.ctx().copy_text(p.clone());
                        self.status_line = format!("Copied FH5 Data Out port: {p}");
                    }
                    if ui.small_button("Copy IP 127.0.0.1").clicked() {
                        ui.ctx().copy_text("127.0.0.1".to_owned());
                        self.status_line = "Copied FH5 Data Out IP: 127.0.0.1".to_owned();
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Quick UDP Port:").small().weak());
                for p in [5300u16, 8000, 20777] {
                    if ui
                        .add(egui::Button::new(RichText::new(p.to_string()).small()).selected(snap.port == p))
                        .clicked()
                    {
                        self.user_initiated_sets
                            .insert((dev_id.to_owned(), "fh5_udp_port".to_owned()));
                        self.queue_set(
                            dev_id,
                            "fh5_udp_port",
                            Value::Int(i64::from(p)),
                            true,
                            true,
                        );
                    }
                }
            });
            ui.add_space(4.0);

            // 5 hardware RPM shift LEDs (2 Green, 2 Amber, 1 Red)
            ui.horizontal(|ui| {
                ui.label(RichText::new("G29 Shift LEDs:").small().weak());
                let (leds_rect, _) =
                    ui.allocate_exact_size(egui::vec2(180.0, 22.0), egui::Sense::hover());
                let painter = ui.painter_at(leds_rect);
                for idx in 0..5u8 {
                    let lit = (snap.led_mask & (1 << idx)) != 0;
                    let cx = leds_rect.left() + 18.0 + f32::from(idx) * 34.0;
                    let cy = leds_rect.center().y;
                    let center = egui::pos2(cx, cy);
                    let on_col = match idx {
                        0 | 1 => Color32::from_rgb(70, 230, 120),
                        2 | 3 => Color32::from_rgb(245, 190, 55),
                        _ => Color32::from_rgb(245, 75, 75),
                    };
                    if lit {
                        painter.circle_filled(center, 9.0, on_col.gamma_multiply(0.28));
                        painter.circle_filled(center, 6.0, on_col);
                    } else {
                        painter.circle_filled(center, 6.0, Color32::from_rgb(32, 37, 48));
                        painter.circle_stroke(
                            center,
                            6.0,
                            egui::Stroke::new(1.0, Color32::from_rgb(56, 64, 82)),
                        );
                    }
                }
                ui.label(
                    RichText::new(format!("Packets: {}  •  Port: {}", snap.packets_received, snap.port))
                        .small()
                        .weak(),
                );
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let eff_red = if snap.effective_redline > 100.0 {
                    snap.effective_redline
                } else {
                    snap.max_rpm
                };
                let rpm_frac = if eff_red > 1.0 {
                    (snap.current_rpm / eff_red).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                ui.label(RichText::new(format!("Gear {}", snap.gear_text)).strong());
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "{:.0} / {:.0} RPM (Dial {:.0})",
                        snap.current_rpm, eff_red, snap.max_rpm
                    ))
                    .small(),
                );
                draw_colored_meter_bar(
                    ui,
                    rpm_frac,
                    200.0,
                    &format!("{:.0}%", rpm_frac * 100.0),
                );
                ui.separator();
                let speed_unit = match self.values.get(&(dev_id.to_owned(), "fh5_speed_unit".to_owned())) {
                    Some(Value::Text(u)) => u.as_str(),
                    _ => "both",
                };
                let speed_txt = match speed_unit {
                    "mph" => format!("{:.0} MPH", snap.speed_mph),
                    "kmh" => format!("{:.0} km/h", snap.speed_kmh),
                    _ => format!("{:.0} MPH  •  {:.0} km/h", snap.speed_mph, snap.speed_kmh),
                };
                ui.label(
                    RichText::new(format!("{speed_txt}  •  {:.0} HP", snap.power_hp)).small(),
                );
            });

            if let Some(err) = snap.bind_error.as_ref().or(snap.last_write_error.as_ref()) {
                ui.label(
                    RichText::new(format!("Sync notice: {err}"))
                        .small()
                        .color(Color32::from_rgb(240, 110, 100)),
                );
            } else if snap.packets_received == 0 {
                ui.label(
                    RichText::new(format!(
                        "Waiting for UDP packets on 127.0.0.1:{} — In FH5: Settings -> HUD & Gameplay -> Data Out = ON, IP = 127.0.0.1, Port = {} (FH5 pauses packets in menus/Alt-Tab). Restart FH5 once after FFB driver install.",
                        snap.port, snap.port
                    ))
                    .small()
                    .color(Color32::from_rgb(235, 195, 95)),
                );
            } else {
                ui.label(
                    RichText::new(format!(
                        "FH5 Data Out active on UDP :{}  •  Auto-redline learns your car's actual fuel cutoff.",
                        snap.port
                    ))
                    .small()
                    .weak(),
                );
            }
        });
    }

    fn draw_mouse_edpi_card(&mut self, ui: &mut egui::Ui, dev_id: &str) {
        const GAMES: [(&str, f64); 8] = [
            ("CS2 / Source / Apex", 0.022),
            ("Valorant", 0.07),
            ("Overwatch 2 / Call of Duty", 0.0066),
            ("Rainbow Six Siege (Default)", 0.005_729_58),
            ("Fortnite (% Slider)", 0.005_555_56),
            ("Battlefield 2042", 0.022),
            ("Destiny 2", 0.0066),
            ("Roblox", 0.09),
        ];

        let dpi = self
            .slider_drafts
            .get(&(dev_id.to_owned(), "dpi".to_owned()))
            .copied()
            .or_else(|| match self.values.get(&(dev_id.to_owned(), "dpi".to_owned())) {
                Some(Value::Int(n)) => Some(*n as f64),
                Some(Value::Float(f)) => Some(*f),
                _ => None,
            })
            .unwrap_or(1600.0)
            .max(100.0);

        if self.edpi_game_preset >= GAMES.len() {
            self.edpi_game_preset = 0;
        }
        let (game_name, yaw) = GAMES[self.edpi_game_preset];
        let sens = self.edpi_game_sens.max(0.01);
        let edpi = dpi * sens;
        let deg_per_dot = yaw * sens;
        let in_per_360 = if deg_per_dot > 0.0 {
            360.0 / (dpi * deg_per_dot)
        } else {
            0.0
        };
        let cm_per_360 = in_per_360 * 2.54;

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new("Competitive eDPI & cm/360° Calculator").strong());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Game:").small().weak());
                egui::ComboBox::from_id_salt((dev_id, "edpi_game_combo"))
                    .selected_text(game_name)
                    .show_ui(ui, |ui| {
                        for (idx, (label, _)) in GAMES.iter().enumerate() {
                            ui.selectable_value(&mut self.edpi_game_preset, idx, *label);
                        }
                    });
                ui.label(RichText::new("In-Game Sens:").small().weak());
                ui.add(
                    egui::DragValue::new(&mut self.edpi_game_sens)
                        .range(0.01..=50.0)
                        .speed(0.02)
                        .fixed_decimals(3),
                );
                ui.separator();
                ui.label(RichText::new(format!("DPI: {dpi:.0}")).small());
                ui.separator();
                ui.label(
                    RichText::new(format!("eDPI: {edpi:.0}"))
                        .strong()
                        .color(Color32::from_rgb(120, 210, 255)),
                );
                ui.separator();
                ui.label(
                    RichText::new(format!("{cm_per_360:.1} cm / 360° ({in_per_360:.1} in)"))
                        .strong()
                        .color(Color32::from_rgb(110, 225, 145)),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Solve Sens for Target cm/360°:").small().weak());
                for target_cm in [25.0_f64, 30.0, 35.0, 43.0, 50.0] {
                    if ui.small_button(format!("{target_cm:.0} cm")).clicked() {
                        let target_in = target_cm / 2.54;
                        let solved_sens = 360.0 / (dpi * yaw * target_in);
                        self.edpi_game_sens = solved_sens.clamp(0.01, 50.0);
                    }
                }
            });
        });
    }

    fn draw_control(&mut self, ui: &mut egui::Ui, dev_id: &str, ctrl: &Control) {
        let key = (dev_id.to_owned(), ctrl.id.clone());
        let cur_val = self.values.get(&key).cloned();
        let current_summary = format_control_value(ctrl, cur_val.as_ref());
        let confirm_badge = self
            .confirmed_badges
            .get(&key)
            .filter(|(_, _, at)| at.elapsed() < CONFIRM_BADGE_TTL)
            .cloned();

        match &ctrl.kind {
            ControlKind::Toggle => {
                let mut checked = matches!(cur_val, Some(Value::Bool(true)));
                let persist = !ctrl.id.starts_with("global_") && !ctrl.id.starts_with("os_");
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(ctrl.writable, egui::Checkbox::new(&mut checked, &ctrl.label))
                        .changed()
                    {
                        self.request_control_set(
                            dev_id,
                            ctrl,
                            Value::Bool(checked),
                            persist,
                            true,
                        );
                    }
                    if self.settings.show_inline_current_tags {
                        ui.label(
                            RichText::new(format!("[Current: {current_summary}]"))
                                .small()
                                .weak(),
                        );
                    }
                    if let Some((ref c_val, ms, _)) = confirm_badge {
                        ui.label(
                            RichText::new(format!("[Confirmed: {c_val} ({ms:.1} ms)]"))
                                .small()
                                .strong()
                                .color(Color32::from_rgb(100, 225, 140)),
                        );
                    }
                });
            }
            ControlKind::Slider {
                min,
                max,
                step,
                unit,
            } => {
                let is_int_like = *step >= 1.0 && step.fract().abs() < 1e-6;
                let decimals = if is_int_like {
                    0
                } else if *step > 0.0 && *step < 0.1 {
                    2
                } else {
                    1
                };
                let fallback = match cur_val {
                    Some(Value::Int(n)) => n as f64,
                    Some(Value::Float(f)) => f,
                    _ => *min,
                };
                let draft = *self.slider_drafts.entry(key.clone()).or_insert(fallback);
                let mut val = draft;

                ui.horizontal_wrapped(|ui| {
                    ui.label(&ctrl.label);
                    let mut slider = egui::Slider::new(&mut val, *min..=*max);
                    if *step > 0.0 {
                        slider = slider.step_by(*step);
                    }
                    if !unit.is_empty() {
                        slider = slider.suffix(format!(" {unit}"));
                    }
                    slider = slider.fixed_decimals(decimals);

                    let resp = ui.add_enabled(ctrl.writable, slider);
                    if resp.changed() {
                        self.slider_drafts.insert(key.clone(), val);
                        let out_val = if is_int_like {
                            Value::Int(val.round() as i64)
                        } else {
                            Value::Float(val)
                        };
                        let immediate = resp.drag_stopped() || resp.lost_focus();
                        let persist = !ctrl.id.starts_with("global_") && !ctrl.id.starts_with("os_");
                        if self.settings.confirm_changes {
                            if immediate {
                                self.request_control_set(dev_id, ctrl, out_val, persist, true);
                            }
                        } else {
                            self.user_initiated_sets.insert(key.clone());
                            self.queue_set(dev_id, &ctrl.id, out_val, persist, immediate);
                        }
                    } else if resp.drag_stopped()
                        && (self.pending_sends.contains_key(&key) || self.settings.confirm_changes)
                    {
                        let out_val = if is_int_like {
                            Value::Int(val.round() as i64)
                        } else {
                            Value::Float(val)
                        };
                        let persist = !ctrl.id.starts_with("global_") && !ctrl.id.starts_with("os_");
                        self.request_control_set(dev_id, ctrl, out_val, persist, true);
                    }

                    if self.settings.show_inline_current_tags {
                        ui.label(
                            RichText::new(format!("[Current: {current_summary}]"))
                                .small()
                                .weak(),
                        );
                    }
                    if let Some((ref c_val, ms, _)) = confirm_badge {
                        ui.label(
                            RichText::new(format!("[Confirmed: {c_val} ({ms:.1} ms)]"))
                                .small()
                                .strong()
                                .color(Color32::from_rgb(100, 225, 140)),
                        );
                    }
                });

                // One-click DPI picks + -50/+50 steppers + exact typed value.
                if unit == "DPI" {
                    let current = self
                        .slider_drafts
                        .get(&key)
                        .copied()
                        .unwrap_or(fallback)
                        .round();
                    let mut picked: Option<f64> = None;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Quick DPI:").small().weak());
                        for preset in [
                            400.0, 800.0, 1200.0, 1600.0, 2400.0, 3200.0, 4000.0, 6400.0, 12800.0,
                            20000.0, 30000.0,
                        ] {
                            if preset < *min || preset > *max {
                                continue;
                            }
                            let selected = (current - preset).abs() < 0.5;
                            if ui
                                .add_enabled(
                                    ctrl.writable,
                                    egui::Button::new(RichText::new(format!("{preset:.0}")).small())
                                        .selected(selected),
                                )
                                .clicked()
                            {
                                picked = Some(preset);
                            }
                        }
                        ui.separator();
                        if ui
                            .add_enabled(
                                ctrl.writable,
                                egui::Button::new(RichText::new("-50").small()),
                            )
                            .clicked()
                        {
                            picked = Some(current - 50.0);
                        }
                        ui.label(RichText::new("Exact:").small().weak());
                        let mut typed = current;
                        let r = ui.add_enabled(
                            ctrl.writable,
                            egui::DragValue::new(&mut typed)
                                .range(*min..=*max)
                                .speed(10.0)
                                .fixed_decimals(0),
                        );
                        if (r.lost_focus() || r.drag_stopped()) && (typed - current).abs() >= 0.5 {
                            picked = Some(typed.round());
                        }
                        if ui
                            .add_enabled(
                                ctrl.writable,
                                egui::Button::new(RichText::new("+50").small()),
                            )
                            .clicked()
                        {
                            picked = Some(current + 50.0);
                        }
                    });
                    if let Some(dpi) = picked {
                        let snapped = dpi.clamp(*min, *max);
                        self.slider_drafts.insert(key.clone(), snapped);
                        self.request_control_set(
                            dev_id,
                            ctrl,
                            Value::Int(snapped as i64),
                            true,
                            true,
                        );
                    }
                } else if ctrl.id == "range" && unit == "°" {
                    let current = self
                        .slider_drafts
                        .get(&key)
                        .copied()
                        .unwrap_or(fallback)
                        .round();
                    let mut picked: Option<f64> = None;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Quick Lock:").small().weak());
                        for angle in [270.0, 360.0, 540.0, 720.0, 900.0] {
                            let selected = (current - angle).abs() < 1.0;
                            if ui
                                .add_enabled(
                                    ctrl.writable,
                                    egui::Button::new(RichText::new(format!("{angle:.0}°")).small())
                                        .selected(selected),
                                )
                                .clicked()
                            {
                                picked = Some(angle);
                            }
                        }
                    });
                    if let Some(angle) = picked {
                        let snapped = angle.clamp(*min, *max);
                        self.slider_drafts.insert(key.clone(), snapped);
                        self.request_control_set(
                            dev_id,
                            ctrl,
                            Value::Int(snapped as i64),
                            true,
                            true,
                        );
                    }
                }
            }
            ControlKind::Choice { options } => {
                let current_code = match cur_val {
                    Some(Value::Text(s)) => s,
                    Some(Value::Int(n)) => n.to_string(),
                    _ => options
                        .first()
                        .map(|(v, _)| v.clone())
                        .unwrap_or_default(),
                };
                let selected_label = options
                    .iter()
                    .find(|(v, _)| v == &current_code)
                    .map(|(_, l)| l.as_str())
                    .unwrap_or(current_code.as_str());

                ui.horizontal_wrapped(|ui| {
                    ui.label(&ctrl.label);
                    ui.add_enabled_ui(ctrl.writable, |ui| {
                        let mut chosen = current_code.clone();
                        egui::ComboBox::from_id_salt((dev_id, &ctrl.id))
                            .selected_text(selected_label)
                            .show_ui(ui, |ui| {
                                for (val_str, lbl) in options {
                                    ui.selectable_value(&mut chosen, val_str.clone(), lbl);
                                }
                            });
                        if chosen != current_code {
                            let persist =
                                !ctrl.id.starts_with("global_") && !ctrl.id.starts_with("os_");
                            self.request_control_set(
                                dev_id,
                                ctrl,
                                Value::Text(chosen),
                                persist,
                                true,
                            );
                        }
                    });
                    if self.settings.show_inline_current_tags {
                        ui.label(
                            RichText::new(format!("[Current: {current_summary}]"))
                                .small()
                                .weak(),
                        );
                    }
                    if let Some((ref c_val, ms, _)) = confirm_badge {
                        ui.label(
                            RichText::new(format!("[Confirmed: {c_val} ({ms:.1} ms)]"))
                                .small()
                                .strong()
                                .color(Color32::from_rgb(100, 225, 140)),
                        );
                    }
                });
            }
            ControlKind::ReadOnly => {
                let text = match cur_val {
                    Some(Value::Bool(b)) => if b { "Yes" } else { "No" }.to_owned(),
                    Some(Value::Int(n)) => {
                        if ctrl.id == "battery" {
                            format!("{n}%")
                        } else {
                            n.to_string()
                        }
                    }
                    Some(Value::Float(f)) => format!("{f:.2}"),
                    Some(Value::Text(s)) => s,
                    None => "—".to_owned(),
                    Some(other) => format!("{other:?}"),
                };
                ui.horizontal(|ui| {
                    ui.label(format!("{}:", ctrl.label));
                    ui.label(RichText::new(text).strong());
                });
            }
            ControlKind::Meter => {
                let level = match cur_val {
                    Some(Value::Float(f)) => f.clamp(0.0, 1.0) as f32,
                    Some(Value::Int(n)) => (n as f32 / 100.0).clamp(0.0, 1.0),
                    _ => 0.0,
                };
                ui.horizontal(|ui| {
                    ui.label(&ctrl.label);
                    draw_colored_meter_bar(ui, level, 240.0, &format!("{:.0}%", level * 100.0));
                });
            }
            ControlKind::Action => {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(ctrl.writable, egui::Button::new(&ctrl.label))
                        .clicked()
                    {
                        if ctrl.id == "load_via_definition" {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("VIA Definition JSON", &["json"])
                                .pick_file()
                            {
                                let s = path.to_string_lossy().into_owned();
                                self.request_control_set(dev_id, ctrl, Value::Text(s), true, true);
                            }
                        } else if ctrl.id == "import_eq" {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("AutoEQ / Equalizer APO", &["txt"])
                                .pick_file()
                            {
                                let s = path.to_string_lossy().into_owned();
                                self.request_control_set(dev_id, ctrl, Value::Text(s), false, true);
                            }
                        } else if ctrl.id == "export_backup" {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_file_name("nuphy-field75he-backup.json")
                                .add_filter("OpenAIO NuPhy Backup", &["json"])
                                .save_file()
                            {
                                let s = path.to_string_lossy().into_owned();
                                self.queue_set(dev_id, &ctrl.id, Value::Text(s), false, true);
                            }
                        } else if ctrl.id == "restore_backup" {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("OpenAIO NuPhy Backup", &["json"])
                                .pick_file()
                            {
                                let s = path.to_string_lossy().into_owned();
                                self.request_control_set(dev_id, ctrl, Value::Text(s), false, true);
                            }
                        } else {
                            self.request_control_set(dev_id, ctrl, Value::Bool(true), false, true);
                        }
                    }
                    if let Some((ref c_val, ms, _)) = confirm_badge {
                        ui.label(
                            RichText::new(format!("[Confirmed: {c_val} ({ms:.1} ms)]"))
                                .small()
                                .strong()
                                .color(Color32::from_rgb(100, 225, 140)),
                        );
                    }
                });
            }
            ControlKind::Color => {
                let (h, s, v) = match cur_val {
                    Some(Value::Color { h, s, v }) => (h, s, v),
                    _ => (0, 255, 255),
                };
                let (dh, ds, dv) = *self.color_drafts.entry(key.clone()).or_insert((h, s, v));
                let mut hsva = Hsva::new(
                    f32::from(dh) / 255.0,
                    f32::from(ds) / 255.0,
                    f32::from(dv) / 255.0,
                    1.0,
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(&ctrl.label);
                    let resp = color_edit_button_hsva(ui, &mut hsva, Alpha::Opaque);
                    let next_tup = (
                        (hsva.h.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (hsva.s.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (hsva.v.clamp(0.0, 1.0) * 255.0).round() as u8,
                    );
                    if resp.changed() {
                        self.color_drafts.insert(key.clone(), next_tup);
                        if !self.settings.confirm_changes {
                            let out = Value::Color {
                                h: next_tup.0,
                                s: next_tup.1,
                                v: next_tup.2,
                            };
                            self.user_initiated_sets.insert(key.clone());
                            self.queue_set(dev_id, &ctrl.id, out, true, false);
                        }
                    }
                    if self.settings.confirm_changes
                        && next_tup != (h, s, v)
                        && ui.small_button("Apply Color").clicked()
                    {
                        let out = Value::Color {
                            h: next_tup.0,
                            s: next_tup.1,
                            v: next_tup.2,
                        };
                        self.request_control_set(dev_id, ctrl, out, true, true);
                    }
                    if self.settings.show_inline_current_tags {
                        ui.label(
                            RichText::new(format!("[Current: {current_summary}]"))
                                .small()
                                .weak(),
                        );
                    }
                    if let Some((ref c_val, ms, _)) = confirm_badge {
                        ui.label(
                            RichText::new(format!("[Confirmed: {c_val} ({ms:.1} ms)]"))
                                .small()
                                .strong()
                                .color(Color32::from_rgb(100, 225, 140)),
                        );
                    }
                });
            }
            ControlKind::KeyGrid {
                layers,
                rows,
                cols,
                slot_labels,
            } => {
                self.draw_keygrid(
                    ui,
                    dev_id,
                    &ctrl.id,
                    *layers,
                    *rows,
                    *cols,
                    slot_labels,
                    cur_val,
                );
            }
            ControlKind::Eq => {
                let cfg = match cur_val {
                    Some(Value::Eq(c)) => c,
                    _ => EqConfig::default(),
                };
                self.draw_eq_editor(ui, dev_id, &ctrl.id, cfg);
            }
            ControlKind::HallEffect { modes } => {
                self.draw_hall_effect_editor(ui, dev_id, &ctrl.id, *modes, cur_val);
            }
        }

        if let Some(err) = self.errors.get(&key) {
            ui.label(
                RichText::new(format!("Error: {err}"))
                    .small()
                    .color(Color32::from_rgb(240, 95, 95)),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_keygrid(
        &mut self,
        ui: &mut egui::Ui,
        dev_id: &str,
        ctrl_id: &str,
        layers: u8,
        rows: u8,
        cols: u8,
        slot_labels: &[String],
        cur_val: Option<Value>,
    ) {
        let per_layer = usize::from(rows) * usize::from(cols);
        let total = usize::from(layers) * per_layer;
        let grid = match cur_val {
            Some(Value::Grid(g)) if g.len() == total => Some(g),
            _ => None,
        };

        let mut reload_clicked = false;
        let mut updated_grid: Option<Vec<u16>> = None;

        {
            let state = self.keygrid_ui.entry(dev_id.to_owned()).or_default();
            if state.layer >= layers {
                state.layer = 0;
            }

            ui.horizontal(|ui| {
                ui.label("Layer:");
                for l in 0..layers {
                    if ui
                        .selectable_label(state.layer == l, format!("L{l}"))
                        .clicked()
                    {
                        state.layer = l;
                    }
                }
                if ui.button("Read Keymap").clicked() {
                    reload_clicked = true;
                }
            });

            if let Some(ref g) = grid {
                ui.add_space(4.0);

                // If `rows == 1` with labeled slots (e.g. NuPhy Field75 HE V2 83-key map),
                // wrap cleanly across rows instead of a single wide horizontal strip.
                if rows == 1 && !slot_labels.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        for c in 0..cols {
                            let slot_i = usize::from(c);
                            let idx = usize::from(state.layer) * per_layer + slot_i;
                            let code = g[idx];
                            let assigned = keycode_name(code);
                            let phys = slot_labels
                                .get(slot_i)
                                .map(String::as_str)
                                .unwrap_or("Key");
                            let btn_text = if phys.eq_ignore_ascii_case(&assigned) {
                                phys.to_owned()
                            } else {
                                format!("{phys} -> {assigned}")
                            };
                            let is_sel = state.selected == Some((0, c));
                            let btn = egui::Button::new(RichText::new(btn_text).small())
                                .min_size(egui::vec2(56.0, 30.0))
                                .selected(is_sel);
                            if ui.add(btn).clicked() {
                                state.selected = Some((0, c));
                                state.custom_hex = format!("0x{code:04X}");
                            }
                        }
                    });
                } else {
                    egui::ScrollArea::horizontal().show(ui, |ui| {
                        for r in 0..rows {
                            ui.horizontal(|ui| {
                                for c in 0..cols {
                                    let idx = (usize::from(state.layer) * usize::from(rows)
                                        + usize::from(r))
                                        * usize::from(cols)
                                        + usize::from(c);
                                    let code = g[idx];
                                    let lbl = keycode_name(code);
                                    let is_sel = state.selected == Some((r, c));
                                    let btn = egui::Button::new(RichText::new(lbl).small())
                                        .min_size(egui::vec2(46.0, 32.0))
                                        .selected(is_sel);
                                    if ui.add(btn).clicked() {
                                        state.selected = Some((r, c));
                                        state.custom_hex = format!("0x{code:04X}");
                                    }
                                }
                            });
                        }
                    });
                }

                if let Some((sel_r, sel_c)) = state.selected
                    && sel_r < rows
                    && sel_c < cols
                {
                    let slot_in_layer =
                        usize::from(sel_r) * usize::from(cols) + usize::from(sel_c);
                    let sel_idx = usize::from(state.layer) * per_layer + slot_in_layer;
                    let current_code = g[sel_idx];
                    let slot_desc = slot_labels
                        .get(slot_in_layer)
                        .cloned()
                        .unwrap_or_else(|| format!("Row {sel_r} Col {sel_c}"));

                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "Editing Layer {} • {} (current: {} / 0x{:04X})",
                                state.layer,
                                slot_desc,
                                keycode_name(current_code),
                                current_code
                            ))
                            .strong(),
                        );
                    });

                    ui.horizontal(|ui| {
                        ui.label("Filter:");
                        ui.text_edit_singleline(&mut state.search);
                        ui.label("Hex:");
                        ui.add(
                            egui::TextEdit::singleline(&mut state.custom_hex).desired_width(80.0),
                        );
                        if ui.button("Apply Hex").clicked() {
                            let trimmed = state
                                .custom_hex
                                .trim()
                                .trim_start_matches("0x")
                                .trim_start_matches("0X");
                            if let Ok(parsed) = u16::from_str_radix(trimmed, 16) {
                                let mut next = g.clone();
                                next[sel_idx] = parsed;
                                updated_grid = Some(next);
                            }
                        }
                    });

                    let filter = state.search.to_ascii_lowercase();
                    ui.horizontal_wrapped(|ui| {
                        for (code, name) in common_keycodes() {
                            if !filter.is_empty() && !name.to_ascii_lowercase().contains(&filter) {
                                continue;
                            }
                            if ui.small_button(&name).clicked() {
                                let mut next = g.clone();
                                next[sel_idx] = code;
                                updated_grid = Some(next);
                            }
                        }
                    });
                }
            } else {
                ui.label(RichText::new("Keymap not loaded yet — click 'Read Keymap'.").weak());
            }
        }

        if reload_clicked {
            self.manager.send(Command::Get {
                dev: dev_id.to_owned(),
                ctrl: ctrl_id.to_owned(),
            });
        }
        if let Some(next_grid) = updated_grid {
            self.queue_set(dev_id, ctrl_id, Value::Grid(next_grid), false, true);
        }
    }

    fn draw_hall_effect_editor(
        &mut self,
        ui: &mut egui::Ui,
        dev_id: &str,
        ctrl_id: &str,
        _modes: u8,
        cur_val: Option<Value>,
    ) {
        let mut reload_clicked = false;
        let mut apply_cfg: Option<HeTravelConfig> = None;

        {
            let state = self.he_ui.entry(dev_id.to_owned()).or_default();
            if state.draft.is_none()
                && let Some(Value::HeTravel(cfg)) = cur_val
            {
                state.draft = Some(cfg);
            }

            ui.horizontal(|ui| {
                if ui.button("Reload Key Travel").clicked() {
                    state.dirty = false;
                    state.draft = None;
                    reload_clicked = true;
                }

                if let Some(ref cfg) = state.draft {
                    let rt_count = cfg.keys.iter().filter(|k| k.trigger != "normal").count();
                    let norm_count = cfg.keys.len().saturating_sub(rt_count);
                    ui.label(
                        RichText::new(format!(
                            "Active Mode: M{} • {} physical magnetic keys ({rt_count} RT, {norm_count} Normal)",
                            cfg.active_mode + 1,
                            cfg.keys.len()
                        ))
                        .weak(),
                    );
                    if state.dirty {
                        if ui
                            .button(
                                RichText::new("Apply Key Travel to Keyboard")
                                    .strong()
                                    .color(Color32::from_rgb(110, 225, 145)),
                            )
                            .clicked()
                        {
                            apply_cfg = Some(cfg.clone());
                            state.dirty = false;
                        }
                        if ui.button("Discard Unsaved Changes").clicked() {
                            state.dirty = false;
                            state.draft = None;
                            reload_clicked = true;
                        }
                    }
                }
            });

            if let Some(ref mut cfg) = state.draft {
                if !cfg.keys.is_empty() {
                    if state.selected_idx >= cfg.keys.len() {
                        state.selected_idx = 0;
                    }

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("Search key:");
                        ui.add(egui::TextEdit::singleline(&mut state.search).desired_width(140.0));
                        if !state.search.is_empty() && ui.small_button("Clear").clicked() {
                            state.search.clear();
                        }
                    });

                    let filter = state.search.trim().to_ascii_lowercase();
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for (idx, k) in cfg.keys.iter().enumerate() {
                            if !filter.is_empty()
                                && !k.label.to_ascii_lowercase().contains(&filter)
                            {
                                continue;
                            }
                            let is_rt = k.trigger != "normal";
                            let tag = if is_rt {
                                format!("{} [{:.2} RT]", k.label, k.actuation_mm)
                            } else {
                                format!("{} [{:.2}]", k.label, k.actuation_mm)
                            };
                            let text = if is_rt {
                                RichText::new(tag)
                                    .small()
                                    .color(Color32::from_rgb(130, 210, 255))
                            } else {
                                RichText::new(tag).small()
                            };
                            let btn = egui::Button::new(text)
                                .min_size(egui::vec2(68.0, 28.0))
                                .selected(state.selected_idx == idx);
                            if ui.add(btn).clicked() {
                                state.selected_idx = idx;
                            }
                        }
                    });

                    #[derive(Clone, Copy)]
                    enum HeCopyGroup {
                        Wasd,
                        FpsCluster,
                        Num16,
                        Modifiers,
                        Arrows,
                        All,
                    }

                    ui.separator();
                    let sel = state.selected_idx;
                    let mut copy_group: Option<HeCopyGroup> = None;
                    {
                        let k = &mut cfg.keys[sel];
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Selected Key: {} (Matrix Slot #{})",
                                    k.label, k.slot
                                ))
                                .strong(),
                            );
                            if ui.small_button("Copy -> WASD").clicked() {
                                copy_group = Some(HeCopyGroup::Wasd);
                            }
                            if ui.small_button("Copy -> FPS Cluster").clicked() {
                                copy_group = Some(HeCopyGroup::FpsCluster);
                            }
                            if ui.small_button("Copy -> 1-6").clicked() {
                                copy_group = Some(HeCopyGroup::Num16);
                            }
                            if ui.small_button("Copy -> Modifiers").clicked() {
                                copy_group = Some(HeCopyGroup::Modifiers);
                            }
                            if ui.small_button("Copy -> Arrows").clicked() {
                                copy_group = Some(HeCopyGroup::Arrows);
                            }
                            if ui.small_button("Copy -> All Keys").clicked() {
                                copy_group = Some(HeCopyGroup::All);
                            }
                        });

                        // Painted 4.0 mm Switch Stem Travel Visualizer
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("4.0 mm Stem Diagram:").small().weak());
                            let (bar_rect, _) = ui.allocate_exact_size(
                                egui::vec2(280.0, 22.0),
                                egui::Sense::hover(),
                            );
                            let painter = ui.painter_at(bar_rect);
                            painter.rect_filled(bar_rect, 4.0, Color32::from_rgb(16, 20, 28));
                            let mm_to_x = |mm: f64| -> f32 {
                                let frac = (mm / 4.0).clamp(0.0, 1.0) as f32;
                                bar_rect.left() + frac * bar_rect.width()
                            };
                            let top_dz_x = mm_to_x(k.upper_deadzone_mm);
                            if top_dz_x > bar_rect.left() {
                                painter.rect_filled(
                                    egui::Rect::from_min_max(
                                        bar_rect.min,
                                        egui::pos2(top_dz_x, bar_rect.bottom()),
                                    ),
                                    2.0,
                                    Color32::from_rgb(90, 65, 65),
                                );
                            }
                            let bot_dz_x = mm_to_x((4.0 - k.lower_deadzone_mm).max(0.0));
                            if bot_dz_x < bar_rect.right() {
                                painter.rect_filled(
                                    egui::Rect::from_min_max(
                                        egui::pos2(bot_dz_x, bar_rect.top()),
                                        bar_rect.max,
                                    ),
                                    2.0,
                                    Color32::from_rgb(90, 65, 65),
                                );
                            }
                            let act_x = mm_to_x(k.actuation_mm);
                            painter.line_segment(
                                [
                                    egui::pos2(act_x, bar_rect.top()),
                                    egui::pos2(act_x, bar_rect.bottom()),
                                ],
                                egui::Stroke::new(2.5, Color32::from_rgb(95, 225, 145)),
                            );
                            if k.trigger != "normal" {
                                let active_hi = bot_dz_x.max(act_x + 4.0);
                                painter.rect_filled(
                                    egui::Rect::from_min_max(
                                        egui::pos2(act_x, bar_rect.top() + 5.0),
                                        egui::pos2(active_hi, bar_rect.bottom() - 5.0),
                                    ),
                                    2.0,
                                    Color32::from_rgb(90, 180, 245).gamma_multiply(0.35),
                                );
                            }
                            painter.rect_stroke(
                                bar_rect,
                                4.0,
                                egui::Stroke::new(1.0, Color32::from_rgb(56, 66, 84)),
                                egui::StrokeKind::Inside,
                            );
                            painter.text(
                                bar_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                format!("Actuation {:.2} mm (0..4.0 mm)", k.actuation_mm),
                                egui::FontId::proportional(10.5),
                                Color32::from_rgb(235, 240, 248),
                            );
                        });

                        ui.horizontal(|ui| {
                            ui.label("Trigger Mode:");
                            let prev = k.trigger.clone();
                            egui::ComboBox::from_id_salt((dev_id, ctrl_id, "he_trig", k.slot))
                                .selected_text(match k.trigger.as_str() {
                                    "rapid" => "Rapid Trigger (RT)",
                                    "continuous" => "Continuous Rapid Trigger",
                                    _ => "Normal Actuation",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut k.trigger,
                                        "normal".to_owned(),
                                        "Normal Actuation",
                                    );
                                    ui.selectable_value(
                                        &mut k.trigger,
                                        "rapid".to_owned(),
                                        "Rapid Trigger (RT)",
                                    );
                                    ui.selectable_value(
                                        &mut k.trigger,
                                        "continuous".to_owned(),
                                        "Continuous Rapid Trigger",
                                    );
                                });
                            if k.trigger != prev {
                                state.dirty = true;
                            }
                        });

                        let mut edit_mm =
                            |ui: &mut egui::Ui, lbl: &str, v: &mut f64, lo: f64, hi: f64| {
                                ui.horizontal(|ui| {
                                    ui.label(lbl);
                                    let resp = ui.add(
                                        egui::Slider::new(v, lo..=hi)
                                            .step_by(0.05)
                                            .suffix(" mm")
                                            .fixed_decimals(2),
                                    );
                                    if resp.changed() {
                                        state.dirty = true;
                                    }
                                });
                            };

                        edit_mm(
                            ui,
                            "Actuation Point:",
                            &mut k.actuation_mm,
                            0.10,
                            3.30,
                        );
                        edit_mm(
                            ui,
                            "RT Press Sensitivity:",
                            &mut k.press_mm,
                            0.05,
                            2.00,
                        );
                        edit_mm(
                            ui,
                            "RT Release Sensitivity:",
                            &mut k.release_mm,
                            0.05,
                            2.00,
                        );
                        edit_mm(
                            ui,
                            "Top Dead Zone:",
                            &mut k.upper_deadzone_mm,
                            0.00,
                            1.00,
                        );
                        edit_mm(
                            ui,
                            "Bottom Dead Zone:",
                            &mut k.lower_deadzone_mm,
                            0.00,
                            1.00,
                        );
                    }

                    if let Some(group) = copy_group {
                        let template = cfg.keys[sel].clone();
                        for key_item in &mut cfg.keys {
                            let lbl = key_item.label.trim().to_ascii_uppercase();
                            let matched = match group {
                                HeCopyGroup::Wasd => matches!(lbl.as_str(), "W" | "A" | "S" | "D"),
                                HeCopyGroup::FpsCluster => matches!(
                                    lbl.as_str(),
                                    "W" | "A"
                                        | "S"
                                        | "D"
                                        | "Q"
                                        | "E"
                                        | "R"
                                        | "F"
                                        | "C"
                                        | "V"
                                        | "SPACE"
                                        | "SPC"
                                        | "LSHIFT"
                                        | "LSHF"
                                        | "SHIFT"
                                        | "LCTRL"
                                        | "LCTL"
                                        | "CTRL"
                                        | "TAB"
                                        | "1"
                                        | "2"
                                        | "3"
                                        | "4"
                                ),
                                HeCopyGroup::Num16 => {
                                    matches!(lbl.as_str(), "1" | "2" | "3" | "4" | "5" | "6")
                                }
                                HeCopyGroup::Modifiers => matches!(
                                    lbl.as_str(),
                                    "LSHIFT"
                                        | "RSHIFT"
                                        | "LSHF"
                                        | "SHIFT"
                                        | "LCTRL"
                                        | "RCTRL"
                                        | "LCTL"
                                        | "CTRL"
                                        | "LALT"
                                        | "RALT"
                                        | "ALT"
                                        | "LGUI"
                                        | "RGUI"
                                        | "WIN"
                                        | "TAB"
                                        | "CAPS"
                                ),
                                HeCopyGroup::Arrows => {
                                    matches!(lbl.as_str(), "UP" | "DOWN" | "LEFT" | "RIGHT")
                                }
                                HeCopyGroup::All => true,
                            };
                            if matched {
                                key_item.trigger = template.trigger.clone();
                                key_item.actuation_mm = template.actuation_mm;
                                key_item.press_mm = template.press_mm;
                                key_item.release_mm = template.release_mm;
                                key_item.upper_deadzone_mm = template.upper_deadzone_mm;
                                key_item.lower_deadzone_mm = template.lower_deadzone_mm;
                            }
                        }
                        state.dirty = true;
                    }
                }
            } else {
                ui.label(
                    RichText::new(
                        "Per-key Hall-Effect table not loaded yet — click 'Reload Key Travel'.",
                    )
                    .weak(),
                );
            }
        }

        if reload_clicked {
            self.manager.send(Command::Get {
                dev: dev_id.to_owned(),
                ctrl: ctrl_id.to_owned(),
            });
        }
        if let Some(cfg) = apply_cfg {
            self.queue_set(dev_id, ctrl_id, Value::HeTravel(cfg), false, true);
        }
    }

    fn draw_eq_editor(
        &mut self,
        ui: &mut egui::Ui,
        dev_id: &str,
        ctrl_id: &str,
        mut cfg: EqConfig,
    ) {
        eq_plot::draw_eq_response(ui, &cfg);
        ui.add_space(6.0);

        let mut changed = false;
        let mut immediate = false;

        ui.horizontal(|ui| {
            ui.label("Preamp:");
            let resp = ui.add(
                egui::DragValue::new(&mut cfg.preamp_db)
                    .range(-24.0..=12.0)
                    .speed(0.1)
                    .suffix(" dB")
                    .fixed_decimals(2),
            );
            if resp.changed() {
                changed = true;
                immediate = resp.drag_stopped() || resp.lost_focus();
            }

            ui.separator();
            if ui.button("+ Add Band").clicked() {
                cfg.filters.push(EqFilter {
                    enabled: true,
                    kind: "PK".to_owned(),
                    freq_hz: 1000.0,
                    gain_db: 0.0,
                    q: 1.41,
                });
                changed = true;
                immediate = true;
            }
            if ui.button("Reset Flat").clicked() {
                cfg = EqConfig::default();
                changed = true;
                immediate = true;
            }
        });

        ui.add_space(4.0);
        let mut remove_idx: Option<usize> = None;

        egui::Grid::new((dev_id, ctrl_id, "eq_table"))
            .striped(true)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                ui.label(RichText::new("On").small().strong());
                ui.label(RichText::new("Type").small().strong());
                ui.label(RichText::new("Frequency").small().strong());
                ui.label(RichText::new("Gain").small().strong());
                ui.label(RichText::new("Q").small().strong());
                ui.label("");
                ui.end_row();

                for (idx, band) in cfg.filters.iter_mut().enumerate() {
                    if ui.checkbox(&mut band.enabled, "").changed() {
                        changed = true;
                        immediate = true;
                    }

                    let prev_kind = band.kind.clone();
                    egui::ComboBox::from_id_salt((dev_id, ctrl_id, "kind", idx))
                        .width(72.0)
                        .selected_text(&band.kind)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut band.kind, "PK".to_owned(), "PK (Peak)");
                            ui.selectable_value(
                                &mut band.kind,
                                "LSC".to_owned(),
                                "LSC (Low Shelf)",
                            );
                            ui.selectable_value(
                                &mut band.kind,
                                "HSC".to_owned(),
                                "HSC (High Shelf)",
                            );
                            ui.selectable_value(
                                &mut band.kind,
                                "HPQ".to_owned(),
                                "HPQ (High-Pass)",
                            );
                            ui.selectable_value(
                                &mut band.kind,
                                "LPQ".to_owned(),
                                "LPQ (Low-Pass)",
                            );
                            ui.selectable_value(&mut band.kind, "NO".to_owned(), "NO (Notch)");
                        });
                    if band.kind != prev_kind {
                        changed = true;
                        immediate = true;
                    }

                    let r_freq = ui.add(
                        egui::DragValue::new(&mut band.freq_hz)
                            .range(20.0..=20_000.0)
                            .speed(5.0)
                            .suffix(" Hz")
                            .fixed_decimals(1),
                    );
                    let no_gain = matches!(band.kind.as_str(), "HPQ" | "LPQ" | "NO");
                    let r_gain = if no_gain {
                        ui.label(RichText::new("—").small().weak())
                    } else {
                        ui.add(
                            egui::DragValue::new(&mut band.gain_db)
                                .range(-24.0..=24.0)
                                .speed(0.1)
                                .suffix(" dB")
                                .fixed_decimals(2),
                        )
                    };
                    let r_q = ui.add(
                        egui::DragValue::new(&mut band.q)
                            .range(0.1..=20.0)
                            .speed(0.02)
                            .fixed_decimals(2),
                    );
                    if r_freq.changed() || r_gain.changed() || r_q.changed() {
                        changed = true;
                        if r_freq.drag_stopped()
                            || r_gain.drag_stopped()
                            || r_q.drag_stopped()
                            || r_freq.lost_focus()
                            || r_gain.lost_focus()
                            || r_q.lost_focus()
                        {
                            immediate = true;
                        }
                    }

                    if ui.small_button("X").clicked() {
                        remove_idx = Some(idx);
                    }
                    ui.end_row();
                }
            });

        if let Some(idx) = remove_idx {
            cfg.filters.remove(idx);
            changed = true;
            immediate = true;
        }

        if changed {
            self.queue_set(dev_id, ctrl_id, Value::Eq(cfg), true, immediate);
        }
    }

    fn update_autoclicker_settings(&mut self) {
        self.settings_dirty_at = Some(Instant::now());
        self.autoclicker.send(AutoClickerCommand::UpdateConfig(
            self.settings.autoclicker.clone(),
        ));
    }

    fn draw_autoclicker_page(&mut self, ui: &mut egui::Ui) {
        let snap = self.autoclicker.snapshot();
        let hk_name = vk_display_name(self.settings.autoclicker.hotkey_vk);

        // Header & Start/Stop Banner
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let pill = if snap.countdown_remaining_secs > 0.05 {
                    RichText::new(format!(
                        "[STARTING IN {:.1}s…]",
                        snap.countdown_remaining_secs
                    ))
                    .strong()
                    .color(Color32::from_rgb(235, 195, 95))
                } else if snap.running {
                    RichText::new("[ACTIVE — CLICKING]")
                        .strong()
                        .color(Color32::from_rgb(95, 235, 140))
                } else if snap.capturing.is_some() || snap.capturing_cursor {
                    RichText::new("[CAPTURING INPUT…]")
                        .strong()
                        .color(Color32::from_rgb(120, 205, 255))
                } else {
                    RichText::new("[READY / STANDBY]")
                        .strong()
                        .color(Color32::from_rgb(175, 190, 215))
                };
                ui.label(pill);
                ui.heading("AutoClicker");

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Separate Stop & Start buttons so left-clicking Start never lands on Stop!
                    if ui
                        .add_enabled(snap.running, egui::Button::new("Stop Clicking"))
                        .clicked()
                    {
                        self.autoclicker.send(AutoClickerCommand::SetRunning(false));
                    }
                    if ui
                        .add_enabled(
                            !snap.running && snap.capturing.is_none() && !snap.capturing_cursor,
                            egui::Button::new(format!("Start ({hk_name})")),
                        )
                        .clicked()
                    {
                        self.autoclicker.send(AutoClickerCommand::SetRunning(true));
                    }
                });
            });
            ui.label(RichText::new(&snap.last_note).small().weak());
        });

        ui.add_space(8.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. Live Metrics Row
            let target_cps = self.settings.autoclicker.cps;
            ui.columns(3, |cols| {
                egui::Frame::group(cols[0].style()).show(&mut cols[0], |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("Live Speed").small().weak());
                    ui.heading(format!("{:.1} CPS", snap.actual_cps));
                    let ratio = if target_cps > 0.0 {
                        (snap.actual_cps / target_cps).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    ui.add(egui::ProgressBar::new(ratio));
                    ui.label(
                        RichText::new(format!("Target: {:.0} CPS", target_cps))
                            .small()
                            .weak(),
                    );
                });

                egui::Frame::group(cols[1].style()).show(&mut cols[1], |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Clicks Sent").small().weak());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Reset").clicked() {
                                self.autoclicker.send(AutoClickerCommand::ResetStats);
                            }
                        });
                    });
                    ui.heading(format!("{}", snap.session_clicks));
                    ui.label(
                        RichText::new(format!("Lifetime in session: {}", snap.total_clicks))
                            .small()
                            .weak(),
                    );
                });

                egui::Frame::group(cols[2].style()).show(&mut cols[2], |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("Active Run Time").small().weak());
                    ui.heading(format!("{:.1} s", snap.run_elapsed_secs));
                    let mode_lbl = if self.settings.autoclicker.mode == "hold" {
                        "Hold Mode"
                    } else {
                        "Toggle Mode"
                    };
                    ui.label(
                        RichText::new(format!("Hotkey: {hk_name}  •  {mode_lbl}"))
                            .small()
                            .weak(),
                    );
                });
            });

            ui.add_space(8.0);
            let mut cfg_changed = false;

            // 2. Speed & Click Type (Simple Settings)
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("1. Speed & Action").strong());
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label("Clicks Per Second:");
                    let r = ui.add(
                        egui::Slider::new(&mut self.settings.autoclicker.cps, 1.0..=500.0)
                            .logarithmic(true)
                            .suffix(" CPS")
                            .fixed_decimals(0),
                    );
                    if r.changed() {
                        self.settings.autoclicker.cps = self.settings.autoclicker.cps.round();
                        cfg_changed = true;
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Quick Speed:").small().weak());
                    for preset_cps in [10.0, 20.0, 50.0, 100.0, 250.0, 500.0] {
                        let selected =
                            (self.settings.autoclicker.cps - preset_cps).abs() < 0.5;
                        if ui
                            .selectable_label(selected, format!("{preset_cps:.0} CPS"))
                            .clicked()
                        {
                            self.settings.autoclicker.cps = preset_cps;
                            cfg_changed = true;
                        }
                    }
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Action:");
                    for (code, label) in [
                        ("left", "Left Click"),
                        ("right", "Right Click"),
                        ("middle", "Middle Click"),
                        ("double_left", "Double Left"),
                        ("key", "Keyboard Key"),
                    ] {
                        let is_sel = self.settings.autoclicker.button == code;
                        if ui.selectable_label(is_sel, label).clicked() {
                            self.settings.autoclicker.button = code.to_owned();
                            cfg_changed = true;
                        }
                    }
                });

                if self.settings.autoclicker.button == "key" {
                    ui.horizontal(|ui| {
                        let key_lbl = vk_display_name(self.settings.autoclicker.target_key_vk);
                        ui.label("Key to Press:");
                        ui.label(RichText::new(&key_lbl).strong());
                        if snap.capturing == Some(CaptureKind::TargetKey) {
                            if ui.button("Press a key… (Click to Cancel)").clicked() {
                                self.autoclicker.send(AutoClickerCommand::CancelCapture);
                            }
                        } else if ui.button("Choose Key…").clicked() {
                            self.autoclicker
                                .send(AutoClickerCommand::StartCapture(CaptureKind::TargetKey));
                        }
                        if self.settings.autoclicker.target_key_vk
                            == self.settings.autoclicker.hotkey_vk
                        {
                            ui.label(
                                RichText::new("Choose a different key than your Trigger Hotkey!")
                                    .small()
                                    .color(Color32::from_rgb(240, 110, 100)),
                            );
                        }
                    });
                }

                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .checkbox(
                            &mut self.settings.autoclicker.humanize_jitter,
                            "Natural timing jitter:",
                        )
                        .changed()
                    {
                        cfg_changed = true;
                    }
                    let jr = ui.add_enabled(
                        self.settings.autoclicker.humanize_jitter,
                        egui::Slider::new(&mut self.settings.autoclicker.jitter_pct, 5.0..=40.0)
                            .step_by(1.0)
                            .suffix(" %")
                            .fixed_decimals(0),
                    );
                    if jr.changed() {
                        cfg_changed = true;
                    }

                    ui.separator();
                    ui.label("Hold Time (0=Auto):");
                    let mut hold_f = self.settings.autoclicker.hold_duration_ms as f64;
                    if ui
                        .add(
                            egui::Slider::new(&mut hold_f, 0.0..=200.0)
                                .step_by(2.0)
                                .suffix(" ms")
                                .fixed_decimals(0),
                        )
                        .changed()
                    {
                        self.settings.autoclicker.hold_duration_ms = hold_f.round() as u64;
                        cfg_changed = true;
                    }
                });
            });

            ui.add_space(8.0);

            // 3. Activation Mode & Global Hotkey
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("2. Hotkey & Activation").strong());
                ui.add_space(4.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label("Mode:");
                    if ui
                        .selectable_label(
                            self.settings.autoclicker.mode == "toggle",
                            "Toggle (Press to Start / Stop)",
                        )
                        .clicked()
                    {
                        self.settings.autoclicker.mode = "toggle".to_owned();
                        cfg_changed = true;
                    }
                    if ui
                        .selectable_label(
                            self.settings.autoclicker.mode == "hold",
                            "Hold (Click Only While Held)",
                        )
                        .clicked()
                    {
                        self.settings.autoclicker.mode = "hold".to_owned();
                        cfg_changed = true;
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    ui.label("Global Hotkey:");
                    ui.label(
                        RichText::new(&hk_name)
                            .strong()
                            .color(Color32::from_rgb(130, 205, 255)),
                    );
                    if snap.capturing == Some(CaptureKind::Hotkey) {
                        if ui
                            .button("Listening… Press Key or Mouse 4/5 (Click to Cancel)")
                            .clicked()
                        {
                            self.autoclicker.send(AutoClickerCommand::CancelCapture);
                        }
                    } else if ui.button("Bind Hotkey…").clicked() {
                        self.autoclicker
                            .send(AutoClickerCommand::StartCapture(CaptureKind::Hotkey));
                    }
                    if self.settings.autoclicker.hotkey_vk != 0x75
                        && ui.small_button("Reset to F6").clicked()
                    {
                        self.settings.autoclicker.hotkey_vk = 0x75;
                        cfg_changed = true;
                    }
                });
                ui.label(
                    RichText::new(
                        "Works globally in games & apps. Supports keyboard keys and Mouse 4 / Mouse 5 side buttons.",
                    )
                    .small()
                    .weak(),
                );
            });

            ui.add_space(8.0);

            // 4. Safety & Built-in Click Speed Test Pad
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("3. Safety & Test Pad").strong());
                ui.add_space(4.0);

                if ui
                    .checkbox(
                        &mut self.settings.autoclicker.corner_safe_stop,
                        "Screen Corner Safe-Stop (automatically stop if cursor moves into any screen corner)",
                    )
                    .changed()
                {
                    cfg_changed = true;
                }

                ui.horizontal(|ui| {
                    if ui
                        .checkbox(
                            &mut self.settings.autoclicker.limit_enabled,
                            "Stop automatically after:",
                        )
                        .changed()
                    {
                        cfg_changed = true;
                    }
                    let r = ui.add_enabled(
                        self.settings.autoclicker.limit_enabled,
                        egui::DragValue::new(&mut self.settings.autoclicker.max_clicks)
                            .range(1..=10_000_000)
                            .speed(10.0)
                            .suffix(" clicks"),
                    );
                    if r.changed() {
                        cfg_changed = true;
                    }

                    ui.separator();
                    if ui
                        .checkbox(&mut self.settings.autoclicker.time_limit_enabled, "Max duration:")
                        .changed()
                    {
                        cfg_changed = true;
                    }
                    if ui
                        .add_enabled(
                            self.settings.autoclicker.time_limit_enabled,
                            egui::DragValue::new(&mut self.settings.autoclicker.max_duration_secs)
                                .range(1.0..=86_400.0)
                                .speed(1.0)
                                .suffix(" s")
                                .fixed_decimals(0),
                        )
                        .changed()
                    {
                        cfg_changed = true;
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    ui.label("Start Delay:");
                    if ui
                        .add(
                            egui::DragValue::new(&mut self.settings.autoclicker.start_delay_secs)
                                .range(0.0..=30.0)
                                .speed(0.2)
                                .suffix(" s")
                                .fixed_decimals(1),
                        )
                        .changed()
                    {
                        cfg_changed = true;
                    }
                    ui.separator();
                    if ui
                        .checkbox(
                            &mut self.settings.autoclicker.fixed_position,
                            "Click Fixed Screen Coordinates:",
                        )
                        .changed()
                    {
                        cfg_changed = true;
                    }
                    if ui
                        .add_enabled(
                            self.settings.autoclicker.fixed_position,
                            egui::DragValue::new(&mut self.settings.autoclicker.fixed_x)
                                .prefix("X: "),
                        )
                        .changed()
                    {
                        cfg_changed = true;
                    }
                    if ui
                        .add_enabled(
                            self.settings.autoclicker.fixed_position,
                            egui::DragValue::new(&mut self.settings.autoclicker.fixed_y)
                                .prefix("Y: "),
                        )
                        .changed()
                    {
                        cfg_changed = true;
                    }
                    if snap.capturing_cursor {
                        if ui.button("Capturing in 3s… (Cancel)").clicked() {
                            self.autoclicker.send(AutoClickerCommand::CancelCapture);
                        }
                    } else if ui.button("Capture Cursor (3s)…").clicked() {
                        self.autoclicker
                            .send(AutoClickerCommand::CaptureCursorAfterDelay);
                    }
                });

                ui.separator();
                let now = Instant::now();
                while let Some(&front) = self.test_pad_recent.front() {
                    if now.saturating_duration_since(front) > Duration::from_secs(1) {
                        self.test_pad_recent.pop_front();
                    } else {
                        break;
                    }
                }
                let measured_pad_cps = self.test_pad_recent.len();

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Click Speed Test Pad").small().strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Reset Test Counter").clicked() {
                            self.test_pad_clicks = 0;
                            self.test_pad_recent.clear();
                        }
                    });
                });

                let pad_text = format!(
                    "Hover Here & Press {hk_name} to Test  •  Received: {} clicks ({measured_pad_cps} CPS)",
                    self.test_pad_clicks
                );
                let pad_btn = egui::Button::new(RichText::new(pad_text).strong())
                    .min_size(egui::vec2(ui.available_width(), 48.0));
                let resp = ui.add(pad_btn);
                if resp.clicked() || resp.secondary_clicked() || resp.middle_clicked() {
                    self.test_pad_clicks += 1;
                    self.test_pad_recent.push_back(now);
                }
            });

            if cfg_changed {
                self.update_autoclicker_settings();
            }
        });
    }

    fn draw_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(action) = self.pending_confirm.clone() else {
            return;
        };

        let mut do_confirm = ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let mut do_cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));

        egui::Window::new("Confirm Setting Change")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(360.0);
                match &action {
                    ConfirmAction::SetControl {
                        dev_name,
                        ctrl_label,
                        old_display,
                        new_display,
                        ..
                    } => {
                        ui.label(RichText::new(dev_name).small().weak());
                        ui.label(RichText::new(ctrl_label).strong());
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("Current:").weak());
                            ui.label(RichText::new(old_display).strong());
                            ui.label(RichText::new("->").strong());
                            ui.label(
                                RichText::new(format!("New: {new_display}"))
                                    .strong()
                                    .color(Color32::from_rgb(120, 210, 255)),
                            );
                        });
                    }
                    ConfirmAction::ActivateProfile { name } => {
                        ui.label(
                            RichText::new(format!(
                                "Switch active profile '{}' -> '{name}'?",
                                self.settings.active_profile
                            ))
                            .strong(),
                        );
                        ui.label(
                            RichText::new("All saved settings in the selected profile will be applied to connected devices.")
                                .small()
                                .weak(),
                        );
                    }
                    ConfirmAction::DeleteProfile { name } => {
                        ui.label(
                            RichText::new(format!("Delete saved profile '{name}'?"))
                                .strong()
                                .color(Color32::from_rgb(240, 120, 105)),
                        );
                    }
                }

                ui.add_space(6.0);
                let mut ask = self.settings.confirm_changes;
                if ui
                    .checkbox(&mut ask, "Always ask before applying settings")
                    .changed()
                {
                    self.settings.confirm_changes = ask;
                    self.settings_dirty_at = Some(Instant::now());
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(
                            RichText::new("Confirm & Apply [Enter]")
                                .strong()
                                .color(Color32::from_rgb(100, 225, 140)),
                        )
                        .clicked()
                    {
                        do_confirm = true;
                    }
                    if ui.button("Cancel [Esc]").clicked() {
                        do_cancel = true;
                    }
                });
            });

        if do_confirm {
            self.pending_confirm = None;
            match action {
                ConfirmAction::SetControl {
                    dev_id,
                    ctrl_id,
                    new_val,
                    persist,
                    ..
                } => {
                    self.user_initiated_sets
                        .insert((dev_id.clone(), ctrl_id.clone()));
                    self.queue_set(&dev_id, &ctrl_id, new_val, persist, true);
                }
                ConfirmAction::ActivateProfile { name } => {
                    if let Some(loaded) = self.settings.activate_profile(&name) {
                        self.apply_device_map_to_runtime(&loaded);
                        self.settings_dirty_at = Some(Instant::now());
                        self.status_line = format!("Confirmed: Activated profile '{name}'");
                    }
                }
                ConfirmAction::DeleteProfile { name } => {
                    if self.settings.delete_profile(&name) {
                        self.settings_dirty_at = Some(Instant::now());
                        self.status_line = format!("Confirmed: Deleted profile '{name}'");
                    }
                }
            }
        } else if do_cancel {
            self.pending_confirm = None;
            if let ConfirmAction::SetControl {
                dev_id, ctrl_id, ..
            } = action
            {
                let key = (dev_id, ctrl_id);
                match self.values.get(&key) {
                    Some(Value::Int(n)) => {
                        self.slider_drafts.insert(key, *n as f64);
                    }
                    Some(Value::Float(f)) => {
                        self.slider_drafts.insert(key, *f);
                    }
                    _ => {
                        self.slider_drafts.remove(&key);
                    }
                }
            }
            self.status_line = "Cancelled setting change".to_owned();
        }
    }
}

fn hz_empty(s: &str) -> bool {
    s.trim().is_empty() || s == "0"
}

impl eframe::App for OpenAioApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Apply color theme / UI zoom only when configuration changes.
        let theme_sig = (
            self.settings.theme_preset.clone(),
            self.settings.compact_ui,
            self.settings.ui_scale_pct,
        );
        if self.last_theme_sig.as_ref() != Some(&theme_sig) {
            self.last_theme_sig = Some(theme_sig);
            apply_theme_and_scale(
                ctx,
                &self.settings.theme_preset,
                self.settings.compact_ui,
                self.settings.ui_scale_pct,
            );
        }

        // 2. Sync polling configuration to DeviceManager on change.
        let poll_sig = (
            self.settings.poll_interval_secs,
            self.settings.meter_fps,
            self.settings.background_latency_probes,
        );
        if self.last_polling_sig != Some(poll_sig) {
            self.last_polling_sig = Some(poll_sig);
            self.manager.send(Command::SetPollingConfig {
                poll_interval_secs: poll_sig.0,
                meter_fps: poll_sig.1,
                background_latency_probes: poll_sig.2,
            });
        }

        // 3. Process system tray menu events and synchronize tray state.
        let mut tray_events = Vec::new();
        while let Some(ev) = self.tray.try_recv() {
            tray_events.push(ev);
        }
        for ev in tray_events {
            match ev {
                TrayEvent::ShowWindow => {
                    self.tray.restore_main_window();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayEvent::SelectProfile(name) => {
                    if let Some(loaded) = self.settings.activate_profile(&name) {
                        self.apply_device_map_to_runtime(&loaded);
                        self.settings_dirty_at = Some(Instant::now());
                        self.push_log(format!("Tray: Activated profile '{name}'"));
                    }
                }
                TrayEvent::ToggleAutoClicker => {
                    let running = self.autoclicker.snapshot().running;
                    self.autoclicker
                        .send(AutoClickerCommand::SetRunning(!running));
                }
                TrayEvent::ToggleEcoMode => {
                    let next = !self.settings.low_footprint_mode;
                    self.settings.low_footprint_mode = next;
                    self.last_power_sig = None;
                    self.settings_dirty_at = Some(Instant::now());
                    if next {
                        trim_process_working_set();
                        self.live_metrics = self.perf_sampler.sample();
                    }
                    self.push_log(if next {
                        "Tray: Enabled Eco Mode"
                    } else {
                        "Tray: Disabled Eco Mode"
                    });
                }
                TrayEvent::TrimMemory => {
                    trim_process_working_set();
                    self.live_metrics = self.perf_sampler.sample();
                    self.push_log("Tray: Trimmed working set RAM");
                }
                TrayEvent::Quit => {
                    self.quit_requested = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        let ac_running = self.autoclicker.snapshot().running;
        let tray_sig = (
            self.settings.enable_tray_icon,
            self.settings.active_profile.clone(),
            self.settings.profile_names(),
            ac_running,
            self.settings.low_footprint_mode,
        );
        if self.last_tray_sig.as_ref() != Some(&tray_sig) {
            self.tray.update_state(TrayMenuState {
                enabled: tray_sig.0,
                active_profile: tray_sig.1.clone(),
                profiles: tray_sig.2.clone(),
                autoclicker_running: tray_sig.3,
                eco_mode: tray_sig.4,
            });
            self.last_tray_sig = Some(tray_sig);
        }

        // 4. Close-to-tray, Minimize-to-tray & startup --minimized support.
        if ctx.input(|i| i.viewport().close_requested())
            && !self.quit_requested
            && self.settings.enable_tray_icon
            && self.settings.close_to_tray
            && self.tray.is_active()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.tray.hide_main_window() && self.settings.low_footprint_mode {
                trim_process_working_set();
            }
        }

        if self.minimized_start_pending && self.launched_at.elapsed() >= Duration::from_millis(120) {
            self.minimized_start_pending = false;
            if self.settings.enable_tray_icon
                && self.settings.minimize_to_tray
                && self.tray.is_active()
            {
                let _ = self.tray.hide_main_window();
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }

        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let focused = ctx.input(|i| i.focused);
        let ui_hidden_tray = self.tray.is_main_window_hidden();
        let ui_visible = !minimized && !ui_hidden_tray;
        let overview_active = self.active_view == ActiveView::Overview;
        let sig = (
            ui_visible,
            focused,
            self.settings.low_footprint_mode,
            overview_active,
        );
        if self.last_power_sig != Some(sig) {
            let was_visible = self.last_power_sig.map(|s| s.0).unwrap_or(true);
            self.last_power_sig = Some(sig);
            self.manager.send(Command::SetPowerState {
                ui_visible,
                ui_focused: focused,
                low_footprint: self.settings.low_footprint_mode,
                overview_active,
            });
            self.autoclicker
                .send(AutoClickerCommand::SetLowFootprint(self.settings.low_footprint_mode));
            if minimized
                && was_visible
                && self.settings.enable_tray_icon
                && self.settings.minimize_to_tray
                && self.tray.is_active()
            {
                let _ = self.tray.hide_main_window();
            }
            if !ui_visible && was_visible && self.settings.low_footprint_mode {
                trim_process_working_set();
            }
        }

        // 5. Periodic Eco RAM trim while backgrounded.
        if !self.startup_trimmed && self.launched_at.elapsed() >= Duration::from_millis(2500) {
            self.startup_trimmed = true;
            if self.settings.low_footprint_mode {
                trim_process_working_set();
                self.live_metrics = self.perf_sampler.sample();
            }
        }
        if self.settings.auto_trim_mins > 0
            && self.settings.low_footprint_mode
            && (!ui_visible || !focused)
            && self.last_auto_trim.elapsed()
                >= Duration::from_secs(u64::from(self.settings.auto_trim_mins) * 60)
        {
            self.last_auto_trim = Instant::now();
            trim_process_working_set();
        }

        // 6. Automatic Game/App Profile Switching + Recent Foreground App detection.
        if (self.settings.auto_profile_enabled || self.active_view == ActiveView::Settings)
            && self.last_auto_prof_check.elapsed() >= AUTO_PROFILE_INTERVAL
        {
            self.last_auto_prof_check = Instant::now();
            if let Some((pid, exe)) = foreground_process_exe()
                && pid != std::process::id()
                && !exe.eq_ignore_ascii_case("open-aio.exe")
            {
                self.last_external_exe = Some(exe.clone());
                if self.settings.auto_profile_enabled {
                    let matched_prof = self
                        .settings
                        .auto_profile_rules
                        .iter()
                        .find(|r| r.enabled && r.exe_name.trim().eq_ignore_ascii_case(&exe))
                        .map(|r| r.profile_name.clone());

                    let prof_names = self.settings.profile_names();
                    if let Some(target) = matched_prof {
                        if self.settings.active_profile != target && prof_names.contains(&target) {
                            if self.auto_profile_base.is_none() {
                                self.auto_profile_base =
                                    Some(self.settings.fallback_profile.clone());
                            }
                            if let Some(loaded) = self.settings.activate_profile(&target) {
                                self.apply_device_map_to_runtime(&loaded);
                                self.settings_dirty_at = Some(Instant::now());
                                self.push_log(format!(
                                    "Auto-Profile: {exe} -> '{target}'"
                                ));
                            }
                        }
                    } else if let Some(fb) = self.auto_profile_base.take()
                        && self.settings.active_profile != fb
                        && prof_names.contains(&fb)
                        && let Some(loaded) = self.settings.activate_profile(&fb)
                    {
                        self.apply_device_map_to_runtime(&loaded);
                        self.settings_dirty_at = Some(Instant::now());
                        self.push_log(format!("Auto-Profile: Restored '{fb}'"));
                    }
                }
            }
        }

        // 7. Global app keyboard shortcuts when modal isn't open.
        if self.pending_confirm.is_none() && ui_visible {
            let (rescan, jump, find_ctrl) = ctx.input(|i| {
                let rescan = i.key_pressed(egui::Key::F5)
                    || (i.modifiers.command && i.key_pressed(egui::Key::R));
                let jump = if i.modifiers.command {
                    if i.key_pressed(egui::Key::Num1) {
                        Some(ActiveView::Overview)
                    } else if i.key_pressed(egui::Key::Num2) {
                        Some(ActiveView::UsbTopology)
                    } else if i.key_pressed(egui::Key::Num3) {
                        Some(ActiveView::AutoClicker)
                    } else if i.key_pressed(egui::Key::Num4) {
                        Some(ActiveView::DriversUpdates)
                    } else if i.key_pressed(egui::Key::Num5) {
                        Some(ActiveView::Settings)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let find_ctrl = i.modifiers.command && i.key_pressed(egui::Key::F);
                (rescan, jump, find_ctrl)
            });
            if rescan {
                self.push_log("Rescanning devices…");
                self.pc_summary = collect_pc_hardware_summary();
                self.usb_topology = collect_usb_topology();
                self.manager.send(Command::Rescan);
            }
            if let Some(v) = jump {
                self.select_view(v);
            }
            if find_ctrl && matches!(self.active_view, ActiveView::Device(_)) {
                self.focus_ctrl_search = true;
            }
        }

        self.process_events();
        self.flush_debounced(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_confirm_modal(ui.ctx());

        egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&self.status_line).small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let online = self.devices.iter().filter(|(d, _)| d.connected).count();
                    let m = self.live_metrics;
                    let eco = if self.settings.low_footprint_mode {
                        " • [Eco]"
                    } else {
                        ""
                    };
                    ui.label(
                        RichText::new(format!(
                            "CPU {:.1}%  •  RAM {:.1}/{:.0} GB  •  Private {:.1} MB (WS {:.0} MB){eco}  •  {online}/{} online",
                            m.cpu_usage_pct,
                            m.ram_used_gb,
                            m.ram_total_gb,
                            m.app_private_mb,
                            m.app_working_set_mb,
                            self.devices.len()
                        ))
                        .small()
                        .weak(),
                    );
                });
            });
        });

        egui::Panel::left("sidebar")
            .default_size(275.0)
            .min_size(220.0)
            .max_size(430.0)
            .show(ui, |ui| {
                self.draw_sidebar(ui);
            });

        egui::CentralPanel::default().show(ui, |ui| match self.active_view.clone() {
            ActiveView::Overview => self.draw_overview_page(ui),
            ActiveView::UsbTopology => self.draw_usb_diagram_page(ui),
            ActiveView::AutoClicker => self.draw_autoclicker_page(ui),
            ActiveView::Device(dev_id) => self.draw_device_page(ui, &dev_id),
            ActiveView::DriversUpdates => self.draw_drivers_updates_page(ui),
            ActiveView::Settings => self.draw_settings_page(ui),
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.settings_dirty_at.take().is_some() {
            let _ = self.settings.save();
        }
    }
}

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let start_minimized = std::env::args().any(|a| a == "--minimized" || a == "--background");

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("OpenAIO — Peripheral & Audio Control Center")
            .with_inner_size([1180.0, 740.0])
            .with_min_inner_size([860.0, 540.0]),
        ..Default::default()
    };

    eframe::run_native(
        "OpenAIO",
        options,
        Box::new(move |cc| Ok(Box::new(OpenAioApp::new(cc, start_minimized)))),
    )
}
