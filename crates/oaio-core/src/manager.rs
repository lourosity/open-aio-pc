use std::collections::{HashMap, HashSet};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use oaio_plugin_api::{Control, ControlKind, DeviceInfo, Value};

use crate::settings::Settings;
use crate::traits::{Device, Driver, ScanCtx};

const RESCAN_INTERVAL_FAST: Duration = Duration::from_secs(2);
const RESCAN_INTERVAL_ECO: Duration = Duration::from_secs(6);
const RESCAN_INTERVAL_UNFOCUSED: Duration = Duration::from_secs(10);
const RESCAN_INTERVAL_MINIMIZED: Duration = Duration::from_secs(20);
const POLL_INTERVAL_FAST: Duration = Duration::from_secs(5);
const POLL_INTERVAL_ECO: Duration = Duration::from_secs(30);
const POLL_INTERVAL_UNFOCUSED: Duration = Duration::from_secs(60);
const METER_INTERVAL_FAST: Duration = Duration::from_millis(50); // 20 Hz
const METER_INTERVAL_UNFOCUSED: Duration = Duration::from_millis(200); // 5 Hz
const IDLE_TICK_FOCUSED: Duration = Duration::from_millis(250);
const IDLE_TICK_UNFOCUSED: Duration = Duration::from_secs(1);
const IDLE_TICK_MINIMIZED: Duration = Duration::from_secs(5);
const LATENCY_INTERVAL_FAST: Duration = Duration::from_secs(3);
const LATENCY_INTERVAL_ECO: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub enum Command {
    Rescan,
    Get {
        dev: String,
        ctrl: String,
    },
    Set {
        dev: String,
        ctrl: String,
        value: Value,
    },
    SetMeterWatch(Option<String>),
    SetPowerState {
        ui_visible: bool,
        ui_focused: bool,
        low_footprint: bool,
        overview_active: bool,
    },
    SetPollingConfig {
        poll_interval_secs: u32,
        meter_fps: u32,
        background_latency_probes: bool,
    },
    BenchmarkLatencies,
    ApplyProfile {
        devices: HashMap<String, HashMap<String, Value>>,
    },
    ReloadPlugins,
    UpdateSettings {
        apply_on_connect: bool,
        devices: HashMap<String, HashMap<String, Value>>,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum Event {
    Devices(Vec<(DeviceInfo, Vec<Control>)>),
    Value {
        dev: String,
        ctrl: String,
        result: Result<Value, String>,
        latency_ms: f64,
    },
    /// Median round-trip time of a real hardware read for one device (`ms`).
    Latency {
        dev: String,
        ms: f64,
        ok: bool,
    },
    /// Emitted after multi-setting actions (e.g. `optimize_performance`) so the UI persists updated controls.
    PersistDeviceValues {
        dev: String,
        values: HashMap<String, Value>,
    },
    Log(String),
}

pub struct DeviceManager {
    tx: Sender<Command>,
    rx: Receiver<Event>,
    worker: Option<JoinHandle<()>>,
}

impl DeviceManager {
    /// Spawns the background device manager thread.
    pub fn spawn<F, R>(initial_settings: Settings, make_drivers: F, repaint: R) -> Self
    where
        F: FnOnce() -> anyhow::Result<Vec<Box<dyn Driver>>> + Send + 'static,
        R: Fn() + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = unbounded::<Command>();
        let (evt_tx, evt_rx) = unbounded::<Event>();

        let worker = thread::Builder::new()
            .name("oaio-device-manager".to_owned())
            .spawn(move || {
                run_worker(initial_settings, make_drivers, repaint, cmd_rx, evt_tx);
            })
            .expect("spawn oaio-device-manager thread");

        Self {
            tx: cmd_tx,
            rx: evt_rx,
            worker: Some(worker),
        }
    }

    pub fn sender(&self) -> &Sender<Command> {
        &self.tx
    }

    pub fn receiver(&self) -> &Receiver<Event> {
        &self.rx
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    pub fn try_recv(&self) -> Option<Event> {
        self.rx.try_recv().ok()
    }
}

impl Drop for DeviceManager {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct ManagedDevice {
    info: DeviceInfo,
    controls: Vec<Control>,
    device: Box<dyn Device>,
}

struct WorkerState {
    hid: hidapi::HidApi,
    drivers: Vec<Box<dyn Driver>>,
    devices: Vec<ManagedDevice>,
    known_connected_ids: HashSet<String>,
    last_footprint: Option<(Vec<String>, Vec<Vec<String>>)>,
    apply_on_connect: bool,
    saved_devices: HashMap<String, HashMap<String, Value>>,
    meter_watch: Option<String>,
    ui_visible: bool,
    ui_focused: bool,
    low_footprint: bool,
    overview_active: bool,
    poll_interval_secs: u32,
    meter_fps: u32,
    background_latency_probes: bool,
    probed_latency_devs: HashSet<String>,
}

fn collect_footprint(
    hid: &hidapi::HidApi,
    drivers: &mut [Box<dyn Driver>],
) -> (Vec<String>, Vec<Vec<String>>) {
    let mut hid_paths: Vec<String> = hid
        .device_list()
        .map(|d| d.path().to_string_lossy().into_owned())
        .collect();
    hid_paths.sort();

    let mut ctx = ScanCtx { hid };
    let sigs = drivers
        .iter_mut()
        .map(|drv| drv.state_signature(&mut ctx))
        .collect();
    (hid_paths, sigs)
}

fn emit(evt_tx: &Sender<Event>, repaint: &(dyn Fn() + Send), event: Event) {
    if evt_tx.send(event).is_ok() {
        repaint();
    }
}

fn timed_get(device: &mut dyn Device, ctrl_id: &str) -> (Result<Value, String>, f64) {
    let started = Instant::now();
    let res = device.get(ctrl_id).map_err(|e| e.to_string());
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    (res, ms)
}

fn is_restorable_control(ctrl: &Control, value: &Value) -> bool {
    ctrl.writable
        && !ctrl.id.starts_with("os_")
        && !ctrl.id.starts_with("global_")
        && (!matches!(
            ctrl.kind,
            ControlKind::Action | ControlKind::HallEffect { .. }
        ) || (ctrl.id == "load_via_definition" && matches!(value, Value::Text(_))))
}

fn apply_saved_map_to_device(
    entry: &mut ManagedDevice,
    saved_map: &HashMap<String, Value>,
    evt_tx: &Sender<Event>,
    repaint: &(dyn Fn() + Send),
) {
    // Apply structural/preset controls before fine overrides.
    let mut pairs: Vec<(&String, &Value)> = saved_map.iter().collect();
    pairs.sort_by_key(|(id, _)| {
        if *id == "output_endpoint" || id.ends_with("_preset") || *id == "dpi_stage_count" {
            0u8
        } else {
            1u8
        }
    });

    for (ctrl_id, value) in pairs {
        let restorable = entry
            .controls
            .iter()
            .find(|c| &c.id == ctrl_id)
            .is_some_and(|c| is_restorable_control(c, value));
        if restorable && let Err(e) = entry.device.set(ctrl_id, value) {
            emit(
                evt_tx,
                repaint,
                Event::Log(format!(
                    "Failed restoring {ctrl_id} on {}: {e}",
                    entry.info.name
                )),
            );
        }
    }
    entry.info = entry.device.info();
    entry.controls = entry.device.controls();
}

fn emit_non_heavy_values(
    entry: &mut ManagedDevice,
    evt_tx: &Sender<Event>,
    repaint: &(dyn Fn() + Send),
) {
    let dev_id = entry.info.id.clone();
    let poll_set: HashSet<String> = entry.device.poll_ids().into_iter().collect();
    for ctrl in &entry.controls {
        let should_fetch = poll_set.contains(&ctrl.id)
            || !matches!(
                ctrl.kind,
                ControlKind::Action
                    | ControlKind::Meter
                    | ControlKind::KeyGrid { .. }
                    | ControlKind::HallEffect { .. }
            );
        if should_fetch {
            let (res, latency_ms) = timed_get(entry.device.as_mut(), &ctrl.id);
            emit(
                evt_tx,
                repaint,
                Event::Value {
                    dev: dev_id.clone(),
                    ctrl: ctrl.id.clone(),
                    result: res,
                    latency_ms,
                },
            );
        }
    }
}

fn rebuild_devices(
    state: &mut WorkerState,
    evt_tx: &Sender<Event>,
    repaint: &(dyn Fn() + Send),
) {
    state.devices.clear();

    let mut ctx = ScanCtx { hid: &state.hid };
    let mut scanned = Vec::new();
    for driver in &mut state.drivers {
        for dev in driver.scan(&mut ctx) {
            let info = dev.info();
            let controls = dev.controls();
            scanned.push(ManagedDevice {
                info,
                controls,
                device: dev,
            });
        }
    }

    let mut new_connected = HashSet::new();
    for entry in &mut scanned {
        let dev_id = entry.info.id.clone();
        let conn_sig = format!("{}:{:?}", dev_id, entry.info.pid);
        let is_online = entry.info.connected;
        if is_online {
            new_connected.insert(conn_sig.clone());
        }

        // Load saved values into standby devices too (so offline profiles show user's saved state),
        // and apply saved values to newly connected hardware (or mode-switched PID) when `apply_on_connect` is enabled.
        let newly_online = is_online && !state.known_connected_ids.contains(&conn_sig);
        let should_restore = !is_online || (newly_online && state.apply_on_connect);

        if should_restore
            && let Some(saved_map) = state.saved_devices.get(&dev_id)
        {
            apply_saved_map_to_device(entry, saved_map, evt_tx, repaint);
        }
    }
    state.known_connected_ids = new_connected;
    state.probed_latency_devs.clear();
    state.devices = scanned;

    let summary: Vec<(DeviceInfo, Vec<Control>)> = state
        .devices
        .iter()
        .map(|d| (d.info.clone(), d.controls.clone()))
        .collect();
    emit(evt_tx, repaint, Event::Devices(summary));

    for entry in &mut state.devices {
        emit_non_heavy_values(entry, evt_tx, repaint);
    }
}

/// Picks a control whose `get` performs a genuine hardware/OS round trip (never a cached value).
fn probe_control_id(entry: &ManagedDevice) -> Option<String> {
    if let Some(id) = entry.device.poll_ids().into_iter().next() {
        return Some(id);
    }
    entry
        .controls
        .iter()
        .find(|c| {
            !matches!(
                c.kind,
                ControlKind::Action
                    | ControlKind::Meter
                    | ControlKind::KeyGrid { .. }
                    | ControlKind::HallEffect { .. }
                    | ControlKind::Eq
            )
        })
        .map(|c| c.id.clone())
}

fn probe_latencies(
    state: &mut WorkerState,
    evt_tx: &Sender<Event>,
    repaint: &(dyn Fn() + Send),
    sample_count: usize,
    skip_dev_id: Option<&str>,
    skip_battery_after_first: bool,
) {
    let count = sample_count.max(1);
    let mut completed_devs = Vec::new();
    for entry in &mut state.devices {
        if !entry.info.connected || skip_dev_id == Some(entry.info.id.as_str()) {
            continue;
        }
        let Some(ctrl_id) = probe_control_id(entry) else {
            continue;
        };
        if skip_battery_after_first
            && state.low_footprint
            && ctrl_id == "battery"
            && state.probed_latency_devs.contains(&entry.info.id)
        {
            continue;
        }
        let mut samples: Vec<f64> = Vec::with_capacity(count);
        let mut all_ok = true;
        for _ in 0..count {
            let (res, ms) = timed_get(entry.device.as_mut(), &ctrl_id);
            if res.is_err() {
                all_ok = false;
            }
            samples.push(ms);
        }
        samples.sort_by(|a, b| a.total_cmp(b));
        let median = samples[samples.len() / 2];
        if all_ok {
            completed_devs.push(entry.info.id.clone());
        }
        emit(
            evt_tx,
            repaint,
            Event::Latency {
                dev: entry.info.id.clone(),
                ms: median,
                ok: all_ok,
            },
        );
    }
    for dev_id in completed_devs {
        state.probed_latency_devs.insert(dev_id);
    }
}

fn refresh_polls(state: &mut WorkerState, evt_tx: &Sender<Event>, repaint: &(dyn Fn() + Send)) {
    for entry in &mut state.devices {
        if !entry.info.connected {
            continue;
        }
        let ids = entry.device.poll_ids();
        if ids.is_empty() {
            continue;
        }
        let dev_id = entry.info.id.clone();
        for (idx, ctrl_id) in ids.into_iter().enumerate() {
            let (res, latency_ms) = timed_get(entry.device.as_mut(), &ctrl_id);
            let ok = res.is_ok();
            emit(
                evt_tx,
                repaint,
                Event::Value {
                    dev: dev_id.clone(),
                    ctrl: ctrl_id,
                    result: res,
                    latency_ms,
                },
            );
            // Reuse poll reads (such as Razer wireless battery checks) as latency updates
            // so we avoid waking the 2.4 GHz radio a second time just to measure RTT.
            if idx == 0 && ok {
                emit(
                    evt_tx,
                    repaint,
                    Event::Latency {
                        dev: dev_id.clone(),
                        ms: latency_ms,
                        ok: true,
                    },
                );
            }
        }
    }
}

fn refresh_meters(
    state: &mut WorkerState,
    evt_tx: &Sender<Event>,
    repaint: &(dyn Fn() + Send),
    emit_latency: bool,
) {
    let Some(watched_id) = state.meter_watch.as_deref() else {
        return;
    };
    let Some(entry) = state.devices.iter_mut().find(|d| d.info.id == watched_id) else {
        return;
    };
    if !entry.info.connected {
        return;
    }
    let meter_ids: Vec<String> = entry
        .controls
        .iter()
        .filter(|c| matches!(c.kind, ControlKind::Meter))
        .map(|c| c.id.clone())
        .collect();
    if meter_ids.is_empty() {
        return;
    }
    let dev_id = entry.info.id.clone();
    for (idx, ctrl_id) in meter_ids.into_iter().enumerate() {
        let (res, latency_ms) = timed_get(entry.device.as_mut(), &ctrl_id);
        let ok = res.is_ok();
        emit(
            evt_tx,
            repaint,
            Event::Value {
                dev: dev_id.clone(),
                ctrl: ctrl_id,
                result: res,
                latency_ms,
            },
        );
        if emit_latency && idx == 0 {
            emit(
                evt_tx,
                repaint,
                Event::Latency {
                    dev: dev_id.clone(),
                    ms: latency_ms,
                    ok,
                },
            );
        }
    }
}

fn handle_command(
    cmd: Command,
    state: &mut WorkerState,
    evt_tx: &Sender<Event>,
    repaint: &(dyn Fn() + Send),
) -> bool {
    match cmd {
        Command::Shutdown => return false,
        Command::Rescan => {
            if let Err(e) = state.hid.refresh_devices() {
                emit(evt_tx, repaint, Event::Log(format!("HID refresh error: {e}")));
            }
            state.last_footprint = Some(collect_footprint(&state.hid, &mut state.drivers));
            rebuild_devices(state, evt_tx, repaint);
            emit(evt_tx, repaint, Event::Log("Device scan complete".to_owned()));
        }
        Command::ReloadPlugins => {
            state.devices.clear();
            for drv in &mut state.drivers {
                if let Err(e) = drv.reload() {
                    emit(
                        evt_tx,
                        repaint,
                        Event::Log(format!("Reload {} failed: {e}", drv.name())),
                    );
                }
            }
            if let Err(e) = state.hid.refresh_devices() {
                emit(evt_tx, repaint, Event::Log(format!("HID refresh error: {e}")));
            }
            state.last_footprint = Some(collect_footprint(&state.hid, &mut state.drivers));
            rebuild_devices(state, evt_tx, repaint);
            emit(evt_tx, repaint, Event::Log("Plugins reloaded".to_owned()));
        }
        Command::Get { dev, ctrl } => {
            if let Some(entry) = state.devices.iter_mut().find(|d| d.info.id == dev) {
                let (res, latency_ms) = timed_get(entry.device.as_mut(), &ctrl);
                emit(
                    evt_tx,
                    repaint,
                    Event::Value {
                        dev,
                        ctrl,
                        result: res,
                        latency_ms,
                    },
                );
            } else {
                emit(
                    evt_tx,
                    repaint,
                    Event::Value {
                        dev: dev.clone(),
                        ctrl,
                        result: Err(format!("device not found: {dev}")),
                        latency_ms: 0.0,
                    },
                );
            }
        }
        Command::Set { dev, ctrl, value } => {
            let Some(entry) = state.devices.iter_mut().find(|d| d.info.id == dev) else {
                emit(
                    evt_tx,
                    repaint,
                    Event::Log(format!("Set failed: device not found ({dev})")),
                );
                return true;
            };
            let ctrl_meta = entry.controls.iter().find(|c| c.id == ctrl).cloned();
            let is_action = ctrl_meta
                .as_ref()
                .is_some_and(|c| matches!(c.kind, ControlKind::Action));
            let is_preset_like = ctrl.ends_with("_preset")
                || ctrl == "output_endpoint"
                || ctrl == "dpi_stage_count"
                || ctrl == "dpi_active_stage"
                || ctrl.starts_with("global_");

            let started = Instant::now();
            let set_res = entry.device.set(&ctrl, &value);
            let set_ms = started.elapsed().as_secs_f64() * 1000.0;

            match set_res {
                Ok(()) => {
                    if !is_action
                        && !matches!(value, Value::HeTravel(_))
                        && !ctrl.starts_with("global_")
                        && !ctrl.starts_with("os_")
                        || (ctrl == "load_via_definition" && matches!(value, Value::Text(_)))
                    {
                        state
                            .saved_devices
                            .entry(dev.clone())
                            .or_default()
                            .insert(ctrl.clone(), value.clone());
                    }

                    if is_action || is_preset_like {
                        entry.info = entry.device.info();
                        entry.controls = entry.device.controls();
                        let summary: Vec<(DeviceInfo, Vec<Control>)> = state
                            .devices
                            .iter()
                            .map(|d| (d.info.clone(), d.controls.clone()))
                            .collect();
                        emit(evt_tx, repaint, Event::Devices(summary));

                        if let Some(entry) = state.devices.iter_mut().find(|d| d.info.id == dev) {
                            let should_persist = ctrl == "optimize_performance";
                            let mut persisted_map = HashMap::new();
                            for c in &entry.controls {
                                if !matches!(
                                    c.kind,
                                    ControlKind::Action
                                        | ControlKind::Meter
                                        | ControlKind::KeyGrid { .. }
                                ) {
                                    let (res, latency_ms) = timed_get(entry.device.as_mut(), &c.id);
                                    if should_persist
                                        && let Ok(ref val) = res
                                        && is_restorable_control(c, val)
                                    {
                                        persisted_map.insert(c.id.clone(), val.clone());
                                    }
                                    emit(
                                        evt_tx,
                                        repaint,
                                        Event::Value {
                                            dev: dev.clone(),
                                            ctrl: c.id.clone(),
                                            result: res,
                                            latency_ms,
                                        },
                                    );
                                }
                            }
                            if should_persist && !persisted_map.is_empty() {
                                state
                                    .saved_devices
                                    .entry(dev.clone())
                                    .or_default()
                                    .extend(persisted_map.clone());
                                emit(
                                    evt_tx,
                                    repaint,
                                    Event::PersistDeviceValues {
                                        dev: dev.clone(),
                                        values: persisted_map,
                                    },
                                );
                            }
                        }
                        emit(
                            evt_tx,
                            repaint,
                            Event::Log(format!("Applied '{ctrl}' ({set_ms:.1} ms)")),
                        );
                    } else {
                        let read_back = entry.device.get(&ctrl).unwrap_or(value);
                        emit(
                            evt_tx,
                            repaint,
                            Event::Value {
                                dev,
                                ctrl: ctrl.clone(),
                                result: Ok(read_back),
                                latency_ms: set_ms,
                            },
                        );
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    emit(
                        evt_tx,
                        repaint,
                        Event::Value {
                            dev,
                            ctrl: ctrl.clone(),
                            result: Err(msg.clone()),
                            latency_ms: set_ms,
                        },
                    );
                    emit(evt_tx, repaint, Event::Log(format!("{ctrl}: {msg}")));
                }
            }
        }
        Command::SetMeterWatch(dev_id) => {
            state.meter_watch = dev_id;
        }
        Command::SetPowerState {
            ui_visible,
            ui_focused,
            low_footprint,
            overview_active,
        } => {
            state.ui_visible = ui_visible;
            state.ui_focused = ui_focused;
            state.low_footprint = low_footprint;
            state.overview_active = overview_active;
        }
        Command::SetPollingConfig {
            poll_interval_secs,
            meter_fps,
            background_latency_probes,
        } => {
            state.poll_interval_secs = poll_interval_secs.clamp(2, 120);
            state.meter_fps = meter_fps.clamp(5, 60);
            state.background_latency_probes = background_latency_probes;
        }
        Command::BenchmarkLatencies => {
            probe_latencies(state, evt_tx, repaint, 5, None, false);
            emit(
                evt_tx,
                repaint,
                Event::Log("Completed 5-sample latency benchmark across connected devices".to_owned()),
            );
        }
        Command::ApplyProfile { devices } => {
            state.saved_devices = devices;
            for entry in &mut state.devices {
                let dev_id = entry.info.id.clone();
                if let Some(saved_map) = state.saved_devices.get(&dev_id) {
                    apply_saved_map_to_device(entry, saved_map, evt_tx, repaint);
                }
            }
            let summary: Vec<(DeviceInfo, Vec<Control>)> = state
                .devices
                .iter()
                .map(|d| (d.info.clone(), d.controls.clone()))
                .collect();
            emit(evt_tx, repaint, Event::Devices(summary));
            for entry in &mut state.devices {
                emit_non_heavy_values(entry, evt_tx, repaint);
            }
            emit(evt_tx, repaint, Event::Log("Profile applied".to_owned()));
        }
        Command::UpdateSettings {
            apply_on_connect,
            devices,
        } => {
            state.apply_on_connect = apply_on_connect;
            state.saved_devices = devices;
        }
    }
    true
}

fn has_watched_meter(state: &WorkerState) -> bool {
    let Some(watched_id) = state.meter_watch.as_deref() else {
        return false;
    };
    state
        .devices
        .iter()
        .find(|d| d.info.id == watched_id)
        .is_some_and(|d| {
            d.info.connected
                && d.controls
                    .iter()
                    .any(|c| matches!(c.kind, ControlKind::Meter))
        })
}

fn run_worker<F, R>(
    initial_settings: Settings,
    make_drivers: F,
    repaint: R,
    cmd_rx: Receiver<Command>,
    evt_tx: Sender<Event>,
) where
    F: FnOnce() -> anyhow::Result<Vec<Box<dyn Driver>>>,
    R: Fn() + Send,
{
    let hid = match hidapi::HidApi::new() {
        Ok(h) => h,
        Err(e) => {
            emit(
                &evt_tx,
                &repaint,
                Event::Log(format!("HID initialization failed: {e}")),
            );
            return;
        }
    };

    let drivers = match make_drivers() {
        Ok(d) => d,
        Err(e) => {
            emit(
                &evt_tx,
                &repaint,
                Event::Log(format!("Driver initialization failed: {e}")),
            );
            Vec::new()
        }
    };

    let mut state = WorkerState {
        hid,
        drivers,
        devices: Vec::new(),
        known_connected_ids: HashSet::new(),
        last_footprint: None,
        apply_on_connect: initial_settings.apply_on_connect,
        saved_devices: initial_settings.devices,
        meter_watch: None,
        ui_visible: true,
        ui_focused: true,
        low_footprint: initial_settings.low_footprint_mode,
        overview_active: true,
        poll_interval_secs: initial_settings.poll_interval_secs.clamp(2, 120),
        meter_fps: initial_settings.meter_fps.clamp(5, 60),
        background_latency_probes: initial_settings.background_latency_probes,
        probed_latency_devs: HashSet::new(),
    };

    state.last_footprint = Some(collect_footprint(&state.hid, &mut state.drivers));
    rebuild_devices(&mut state, &evt_tx, &repaint);

    let mut last_rescan = Instant::now();
    let mut last_poll = Instant::now();
    let mut last_meter = Instant::now();
    let mut meter_tick: u32 = 0;
    let mut last_latency = Instant::now() - LATENCY_INTERVAL_ECO;

    loop {
        let watched = has_watched_meter(&state);
        let configured_meter_iv =
            Duration::from_millis((1000 / u64::from(state.meter_fps.clamp(5, 60))).max(16));
        let timeout = if !state.ui_visible {
            IDLE_TICK_MINIMIZED
        } else if !state.ui_focused && state.low_footprint {
            if watched {
                METER_INTERVAL_UNFOCUSED.max(configured_meter_iv)
            } else {
                IDLE_TICK_UNFOCUSED
            }
        } else if watched {
            configured_meter_iv
        } else {
            IDLE_TICK_FOCUSED
        };

        let _ = (METER_INTERVAL_FAST, POLL_INTERVAL_FAST, POLL_INTERVAL_ECO, POLL_INTERVAL_UNFOCUSED);

        match cmd_rx.recv_timeout(timeout) {
            Ok(cmd) => {
                if !handle_command(cmd, &mut state, &evt_tx, &repaint) {
                    break;
                }
                while let Ok(next_cmd) = cmd_rx.try_recv() {
                    if !handle_command(next_cmd, &mut state, &evt_tx, &repaint) {
                        return;
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        if !state.ui_visible {
            if state.apply_on_connect
                && now.duration_since(last_rescan) >= RESCAN_INTERVAL_MINIMIZED
            {
                last_rescan = now;
                if state.hid.refresh_devices().is_ok() {
                    let fp = collect_footprint(&state.hid, &mut state.drivers);
                    if state.last_footprint.as_ref() != Some(&fp) {
                        state.last_footprint = Some(fp);
                        rebuild_devices(&mut state, &evt_tx, &repaint);
                    }
                }
            }
            continue;
        }

        let base_poll_secs = u64::from(state.poll_interval_secs.clamp(2, 120));
        let (rescan_iv, poll_iv, meter_iv) = if !state.ui_focused && state.low_footprint {
            (
                RESCAN_INTERVAL_UNFOCUSED,
                Duration::from_secs(base_poll_secs.saturating_mul(2).clamp(60, 180)),
                METER_INTERVAL_UNFOCUSED.max(configured_meter_iv),
            )
        } else if state.low_footprint {
            (
                RESCAN_INTERVAL_ECO,
                Duration::from_secs(base_poll_secs),
                configured_meter_iv,
            )
        } else {
            (
                RESCAN_INTERVAL_FAST,
                Duration::from_secs(base_poll_secs.min(15)),
                configured_meter_iv,
            )
        };

        if now.duration_since(last_rescan) >= rescan_iv {
            last_rescan = now;
            if state.hid.refresh_devices().is_ok() {
                let fp = collect_footprint(&state.hid, &mut state.drivers);
                if state.last_footprint.as_ref() != Some(&fp) {
                    state.last_footprint = Some(fp);
                    rebuild_devices(&mut state, &evt_tx, &repaint);
                }
            }
        }

        if now.duration_since(last_poll) >= poll_iv {
            last_poll = now;
            refresh_polls(&mut state, &evt_tx, &repaint);
        }

        let should_probe_latency = state.background_latency_probes
            && if !state.low_footprint {
                now.duration_since(last_latency) >= LATENCY_INTERVAL_FAST
            } else {
                state.ui_focused
                    && state.overview_active
                    && now.duration_since(last_latency) >= LATENCY_INTERVAL_ECO
            };
        if should_probe_latency {
            last_latency = now;
            let skip_watched = if watched {
                state.meter_watch.clone()
            } else {
                None
            };
            probe_latencies(
                &mut state,
                &evt_tx,
                &repaint,
                1,
                skip_watched.as_deref(),
                true,
            );
        }

        if watched && now.duration_since(last_meter) >= meter_iv {
            last_meter = now;
            meter_tick = meter_tick.wrapping_add(1);
            let lat_stride = (state.meter_fps.clamp(5, 60) * 3).max(1);
            let emit_lat = state.background_latency_probes && meter_tick.is_multiple_of(lat_stride);
            refresh_meters(&mut state, &evt_tx, &repaint, emit_lat);
        }
    }
}
