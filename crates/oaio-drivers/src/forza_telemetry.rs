use std::ffi::CString;
use std::net::UdpSocket;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;

use crate::hid_win::WinHidDevice;

const READ_TIMEOUT: Duration = Duration::from_millis(45);
const STREAM_STALE_TIMEOUT: Duration = Duration::from_millis(1500);
const SWEEP_DURATION: Duration = Duration::from_millis(1700);

/// Decoded telemetry fields extracted from a Forza Horizon 5 / Motorsport UDP "Data Out" packet.
#[derive(Debug, Clone, PartialEq)]
pub struct ForzaFrame {
    pub is_race_on: bool,
    pub timestamp_ms: u32,
    pub max_rpm: f32,
    pub idle_rpm: f32,
    pub current_rpm: f32,
    pub accel_x: f32,
    pub slip_angle_front: f32,
    pub surface_rumble: f32,
    pub speed_mps: f32,
    pub power_hp: f32,
    pub accel: u8,
    pub brake: u8,
    pub clutch: u8,
    pub gear: u8,
}

/// Live snapshot shared with the GUI Sim Dash and G29 status controls.
#[derive(Debug, Clone)]
pub struct ForzaLiveSnapshot {
    pub enabled: bool,
    pub port: u16,
    pub bound_ok: bool,
    pub bind_error: Option<String>,
    pub packets_received: u64,
    pub active_stream: bool,
    pub simulating: bool,
    pub is_race_on: bool,
    pub current_rpm: f32,
    pub max_rpm: f32,
    pub effective_redline: f32,
    pub speed_kmh: f32,
    pub speed_mph: f32,
    pub power_hp: f32,
    pub gear_text: String,
    pub led_mask: u8,
    pub last_write_error: Option<String>,
}

impl Default for ForzaLiveSnapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 5300,
            bound_ok: false,
            bind_error: None,
            packets_received: 0,
            active_stream: false,
            simulating: false,
            is_race_on: false,
            current_rpm: 0.0,
            max_rpm: 8000.0,
            effective_redline: 8000.0,
            speed_kmh: 0.0,
            speed_mph: 0.0,
            power_hp: 0.0,
            gear_text: "N".to_owned(),
            led_mask: 0,
            last_write_error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ForzaConfig {
    pub enabled: bool,
    pub port: u16,
    pub start_pct: f64,
    pub redline_pct: f64,
    pub pattern: String,
    pub shift_blink: bool,
    pub blink_hz: u8,
    pub auto_redline: bool,
    pub telemetry_ffb: bool,
    pub ffb_gain_pct: f64,
    pub g29_path: Option<CString>,
}

impl Default for ForzaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 5300,
            start_pct: 65.0,
            redline_pct: 94.0,
            pattern: "bar".to_owned(),
            shift_blink: true,
            blink_hz: 10,
            auto_redline: true,
            telemetry_ffb: false,
            ffb_gain_pct: 65.0,
            g29_path: None,
        }
    }
}

fn read_i32_le(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_f32_le(buf: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

/// Parse Forza UDP Data Out packets:
/// - **324 bytes**: Forza Horizon 4 / 5 / 6 "Car Dash" format (default)
/// - **311 bytes**: Forza Motorsport 7 "Car Dash" format
/// - **232 bytes**: Forza Sled format (RPM only)
pub fn parse_forza_packet(buf: &[u8]) -> Option<ForzaFrame> {
    if buf.len() < 232 {
        return None;
    }
    let is_race_on = read_i32_le(buf, 0) != 0;
    let timestamp_ms = read_u32_le(buf, 4);
    let max_rpm = read_f32_le(buf, 8);
    let idle_rpm = read_f32_le(buf, 12);
    let current_rpm = read_f32_le(buf, 16);

    if !max_rpm.is_finite()
        || !idle_rpm.is_finite()
        || !current_rpm.is_finite()
        || max_rpm < 0.0
        || current_rpm < 0.0
    {
        return None;
    }

    let finite_or_zero = |v: f32| if v.is_finite() { v } else { 0.0 };
    let accel_x = finite_or_zero(read_f32_le(buf, 20));
    let (slip_angle_front, surface_rumble) = if buf.len() >= 172 {
        let slip = 0.5 * (finite_or_zero(read_f32_le(buf, 164)) + finite_or_zero(read_f32_le(buf, 168)));
        let rumble =
            0.5 * (finite_or_zero(read_f32_le(buf, 116)) + finite_or_zero(read_f32_le(buf, 120)));
        (slip, rumble)
    } else {
        (0.0, 0.0)
    };

    let (speed_mps, power_hp, accel, brake, clutch, gear) = if buf.len() >= 324 {
        let spd = read_f32_le(buf, 244);
        let pwr = read_f32_le(buf, 248);
        (
            if spd.is_finite() { spd.abs() } else { 0.0 },
            if pwr.is_finite() && pwr > 0.0 {
                pwr / 745.7
            } else {
                0.0
            },
            buf[315],
            buf[316],
            buf[317],
            buf[319],
        )
    } else if buf.len() >= 311 {
        let spd = read_f32_le(buf, 232);
        let pwr = read_f32_le(buf, 236);
        (
            if spd.is_finite() { spd.abs() } else { 0.0 },
            if pwr.is_finite() && pwr > 0.0 {
                pwr / 745.7
            } else {
                0.0
            },
            buf[303],
            buf[304],
            buf[305],
            buf[307],
        )
    } else {
        (0.0, 0.0, 0, 0, 0, 1)
    };

    Some(ForzaFrame {
        is_race_on,
        timestamp_ms,
        max_rpm,
        idle_rpm,
        current_rpm,
        accel_x,
        slip_angle_front,
        surface_rumble,
        speed_mps,
        power_hp,
        accel,
        brake,
        clutch,
        gear,
    })
}

pub fn format_forza_gear(gear: u8, is_race_on: bool) -> String {
    if !is_race_on {
        return "—".to_owned();
    }
    match gear {
        0 => "R".to_owned(),
        n => n.to_string(),
    }
}

/// Shared G29 5-LED bitmask computation from lit LED count (`0..=5`) and pattern name.
pub fn led_mask_from_count(count: u8, pattern: &str) -> u8 {
    match pattern {
        "off" => 0x00,
        "all" => 0x1F,
        "center" => match count.min(5) {
            0 => 0x00,
            1 | 2 => 0b10001,
            3 | 4 => 0b11011,
            _ => 0x1F,
        },
        _ => {
            let c = count.min(5);
            if c == 0 { 0 } else { (1u8 << c) - 1 }
        }
    }
}

/// Compute the 5-bit G29 shift-LED mask from live Forza telemetry and calibrated redline.
pub fn compute_forza_led_mask_with_redline(
    frame: &ForzaFrame,
    effective_max_rpm: f32,
    start_pct: f64,
    redline_pct: f64,
    pattern: &str,
    shift_blink: bool,
    blink_phase_on: bool,
) -> u8 {
    let denom = if effective_max_rpm > 100.0 {
        effective_max_rpm
    } else {
        frame.max_rpm
    };
    if !frame.is_race_on || denom <= 100.0 {
        return 0x00;
    }
    let pct = (f64::from(frame.current_rpm) / f64::from(denom)) * 100.0;
    let eff_redline = redline_pct.clamp(75.0, 100.0);
    let eff_start = start_pct.clamp(35.0, eff_redline - 10.0);
    let trigger_redline = if eff_redline >= 99.0 {
        98.0
    } else {
        eff_redline
    };

    if pct >= trigger_redline {
        return if shift_blink && !blink_phase_on {
            0x00
        } else {
            0x1F
        };
    }
    if pct < eff_start {
        return 0x00;
    }

    let t = (pct - eff_start) / (trigger_redline - eff_start).max(1.0);
    let count = ((t * 5.0).ceil() as u8).clamp(1, 5);
    led_mask_from_count(count, pattern)
}

/// Compute the 5-bit G29 shift-LED mask from live Forza telemetry and user thresholds.
pub fn compute_forza_led_mask(
    frame: &ForzaFrame,
    start_pct: f64,
    redline_pct: f64,
    pattern: &str,
    shift_blink: bool,
    blink_phase_on: bool,
) -> u8 {
    compute_forza_led_mask_with_redline(
        frame,
        frame.max_rpm,
        start_pct,
        redline_pct,
        pattern,
        shift_blink,
        blink_phase_on,
    )
}

enum BridgeCmd {
    UpdateConfig(ForzaConfig),
    UpdatePath(Option<CString>),
    SimulateSweep,
    ResetRedline,
    Shutdown,
}

pub struct ForzaRpmBridge {
    tx: Sender<BridgeCmd>,
    snapshot: Arc<RwLock<ForzaLiveSnapshot>>,
    worker: Option<JoinHandle<()>>,
}

impl ForzaRpmBridge {
    pub fn spawn(bind_ip: &str) -> Self {
        let (tx, rx) = mpsc::channel();
        let snapshot = Arc::new(RwLock::new(ForzaLiveSnapshot::default()));
        let snap_clone = Arc::clone(&snapshot);
        let ip = bind_ip.to_owned();

        let worker = thread::Builder::new()
            .name("oaio-forza-udp".to_owned())
            .spawn(move || run_bridge_worker(&ip, rx, snap_clone))
            .expect("spawn oaio-forza-udp thread");

        Self {
            tx,
            snapshot,
            worker: Some(worker),
        }
    }

    pub fn update_config(&self, cfg: ForzaConfig) {
        let _ = self.tx.send(BridgeCmd::UpdateConfig(cfg));
    }

    pub fn update_path(&self, path: Option<CString>) {
        let _ = self.tx.send(BridgeCmd::UpdatePath(path));
    }

    pub fn trigger_simulated_sweep(&self) {
        let _ = self.tx.send(BridgeCmd::SimulateSweep);
    }

    pub fn reset_redline(&self) {
        let _ = self.tx.send(BridgeCmd::ResetRedline);
    }

    pub fn snapshot(&self) -> ForzaLiveSnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl Drop for ForzaRpmBridge {
    fn drop(&mut self) {
        let _ = self.tx.send(BridgeCmd::Shutdown);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

static GLOBAL_FORZA_BRIDGE: OnceLock<ForzaRpmBridge> = OnceLock::new();

pub fn global_forza_bridge() -> &'static ForzaRpmBridge {
    GLOBAL_FORZA_BRIDGE.get_or_init(|| ForzaRpmBridge::spawn("0.0.0.0"))
}

pub fn global_forza_snapshot() -> ForzaLiveSnapshot {
    global_forza_bridge().snapshot()
}

struct G29LedWriter {
    path: Option<CString>,
    write_dev: Option<WinHidDevice>,
    hid_dev: Option<hidapi::HidDevice>,
    last_sent_mask: Option<u8>,
    last_sent_at: Option<Instant>,
    slot0_active: bool,
}

// `HANDLE` inside WinHidDevice is already `Send` in `hid_win.rs`.
impl G29LedWriter {
    fn new() -> Self {
        let _ = HANDLE::default();
        Self {
            path: None,
            write_dev: None,
            hid_dev: None,
            last_sent_mask: None,
            last_sent_at: None,
            slot0_active: false,
        }
    }

    fn set_path(&mut self, next: Option<CString>) {
        if self.path != next {
            self.path = next;
            self.write_dev = None;
            self.hid_dev = None;
            self.last_sent_mask = None;
            self.last_sent_at = None;
            self.slot0_active = false;
        }
    }

    fn send_17b_cmd(&mut self, cmd: [u8; 7]) -> Result<(), String> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        if self.write_dev.is_none() {
            self.write_dev = WinHidDevice::open_write_shared(path).ok();
        }
        let mut pkt = [0u8; 17];
        pkt[1..8].copy_from_slice(&cmd);

        if let Some(w) = self.write_dev.as_ref()
            && w.write_output_report(&pkt).is_ok()
        {
            return Ok(());
        }
        if self.hid_dev.is_none()
            && let Ok(api) = hidapi::HidApi::new()
            && let Ok(d) = api.open_path(path)
        {
            let _ = d.set_blocking_mode(false);
            self.hid_dev = Some(d);
        }
        if let Some(d) = self.hid_dev.as_ref()
            && d.write(&pkt).is_ok()
        {
            return Ok(());
        }

        // Re-open write-shared once on handle stall
        self.write_dev = WinHidDevice::open_write_shared(path).ok();
        self.hid_dev = None;
        if let Some(w) = self.write_dev.as_ref()
            && w.write_output_report(&pkt).is_ok()
        {
            return Ok(());
        }
        Err("Failed writing G29 HID output report (check PS3 switch / close G HUB)".to_owned())
    }

    fn write_mask(&mut self, mask: u8) -> Result<(), String> {
        let masked = mask & 0x1F;
        let stale = self
            .last_sent_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(400));
        if self.last_sent_mask == Some(masked) && !stale {
            return Ok(());
        }
        if self.path.is_none() {
            self.last_sent_mask = Some(masked);
            self.last_sent_at = Some(Instant::now());
            return Ok(());
        }

        // 17-byte G29 MI_00 Output Report: [0x00, 0xF8, 0x12, mask, 0, 0, 0, 1, 0..0]
        self.send_17b_cmd([0xF8, 0x12, masked, 0, 0, 0, 0x01])?;
        self.last_sent_mask = Some(masked);
        self.last_sent_at = Some(Instant::now());
        Ok(())
    }

    fn write_telemetry_ffb(&mut self, active: bool, force_byte: u8) {
        if active {
            let op = if self.slot0_active { 0x1C } else { 0x11 };
            if self.send_17b_cmd([op, 0x00, force_byte, 0, 0, 0, 0]).is_ok() {
                self.slot0_active = true;
            }
        } else if self.slot0_active {
            let _ = self.send_17b_cmd([0x13, 0, 0, 0, 0, 0, 0]);
            self.slot0_active = false;
        }
    }
}

fn synthetic_sweep_frame(elapsed: Duration) -> ForzaFrame {
    let t = (elapsed.as_secs_f32() / SWEEP_DURATION.as_secs_f32()).clamp(0.0, 1.0);
    // Simulate upshift at t=0.58 from Gear 3 redline to Gear 4, then climb back to redline
    let (rpm, gear, speed_mps) = if t < 0.58 {
        let local = t / 0.58;
        (1400.0 + local * 7100.0, 3u8, 22.0 + local * 26.0)
    } else if t < 0.68 {
        let local = (t - 0.58) / 0.10;
        (8500.0 - local * 2600.0, 4u8, 48.0 + local * 4.0)
    } else {
        let local = (t - 0.68) / 0.32;
        (5900.0 + local * 2600.0, 4u8, 52.0 + local * 12.0)
    };
    ForzaFrame {
        is_race_on: true,
        timestamp_ms: elapsed.as_millis() as u32,
        max_rpm: 8500.0,
        idle_rpm: 950.0,
        current_rpm: rpm,
        accel_x: 0.0,
        slip_angle_front: 0.0,
        surface_rumble: 0.0,
        speed_mps,
        power_hp: 495.0,
        accel: 255,
        brake: 0,
        clutch: 0,
        gear,
    }
}

fn run_bridge_worker(
    bind_ip: &str,
    rx: Receiver<BridgeCmd>,
    snapshot: Arc<RwLock<ForzaLiveSnapshot>>,
) {
    let start_epoch = Instant::now();
    let mut cfg = ForzaConfig::default();
    let mut socket: Option<UdpSocket> = None;
    let mut bound_port: u16 = cfg.port;
    let mut bind_error: Option<String> = None;
    let mut led_writer = G29LedWriter::new();
    let mut last_packet_at: Option<Instant> = None;
    let mut packets_received: u64 = 0;
    let mut sweep_started_at: Option<Instant> = None;
    let mut latest_frame: Option<ForzaFrame> = None;
    let mut car_sig: (u32, u32) = (0, 0);
    let mut peak_rpm: f32 = 8000.0;

    let rebind_socket = |target_port: u16| -> (Option<UdpSocket>, u16, Option<String>) {
        match UdpSocket::bind((bind_ip, target_port)) {
            Ok(sock) => {
                let _ = sock.set_read_timeout(Some(READ_TIMEOUT));
                let actual = sock.local_addr().map(|a| a.port()).unwrap_or(target_port);
                (Some(sock), actual, None)
            }
            Err(e) => (
                None,
                target_port,
                Some(format!("UDP port {target_port} bind failed: {e}")),
            ),
        }
    };

    loop {
        let sweep_active = sweep_started_at.is_some();

        // Park silently when disabled AND no simulated sweep is running -> zero CPU & zero open socket!
        if !cfg.enabled && !sweep_active {
            if socket.is_some() {
                socket = None;
                let _ = led_writer.write_mask(0);
            }
            match rx.recv() {
                Ok(cmd) => match cmd {
                    BridgeCmd::Shutdown => return,
                    BridgeCmd::SimulateSweep => {
                        sweep_started_at = Some(Instant::now());
                    }
                    BridgeCmd::ResetRedline => {
                        car_sig = (0, 0);
                        peak_rpm = 8000.0;
                    }
                    BridgeCmd::UpdatePath(path) => {
                        led_writer.set_path(path.clone());
                        cfg.g29_path = path;
                    }
                    BridgeCmd::UpdateConfig(next) => {
                        let need_bind = next.enabled;
                        led_writer.set_path(next.g29_path.clone());
                        cfg = next;
                        bound_port = cfg.port;
                        bind_error = None;
                        if need_bind {
                            let (s, p, err) = rebind_socket(cfg.port);
                            socket = s;
                            bound_port = p;
                            bind_error = err;
                        }
                    }
                },
                Err(_) => return,
            }
        }

        // Drain pending commands without blocking
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                BridgeCmd::Shutdown => {
                    let _ = led_writer.write_mask(0);
                    return;
                }
                BridgeCmd::SimulateSweep => {
                    sweep_started_at = Some(Instant::now());
                }
                BridgeCmd::ResetRedline => {
                    car_sig = (0, 0);
                    peak_rpm = 8000.0;
                }
                BridgeCmd::UpdatePath(path) => {
                    led_writer.set_path(path.clone());
                    cfg.g29_path = path;
                }
                BridgeCmd::UpdateConfig(next) => {
                    let port_changed = next.port != cfg.port && next.port != 0;
                    let enabled_changed = next.enabled != cfg.enabled;
                    led_writer.set_path(next.g29_path.clone());
                    cfg = next;
                    if !cfg.enabled {
                        socket = None;
                        bind_error = None;
                        bound_port = cfg.port;
                        if !sweep_active {
                            let _ = led_writer.write_mask(0);
                        }
                    } else if socket.is_none() || enabled_changed || port_changed {
                        let (s, p, err) = rebind_socket(cfg.port);
                        socket = s;
                        bound_port = p;
                        bind_error = err;
                    }
                }
            }
        }

        // Receive UDP packets if bound
        if let Some(sock) = socket.as_ref() {
            let mut buf = [0u8; 512];
            if sweep_started_at.is_some() {
                let _ = sock.set_nonblocking(true);
            } else {
                let _ = sock.set_nonblocking(false);
            }
            match sock.recv(&mut buf) {
                Ok(n) => {
                    if let Some(f) = parse_forza_packet(&buf[..n]) {
                        if f.max_rpm > 100.0 {
                            let sig = (f.max_rpm.round() as u32, f.idle_rpm.round() as u32);
                            if sig != car_sig {
                                car_sig = sig;
                                peak_rpm = (f.max_rpm * 0.80)
                                    .max(f.idle_rpm + 1200.0)
                                    .min(f.max_rpm);
                            }
                            if f.is_race_on && f.current_rpm > peak_rpm {
                                peak_rpm = f.current_rpm.min(f.max_rpm);
                            }
                        }
                        latest_frame = Some(f);
                        last_packet_at = Some(Instant::now());
                        packets_received += 1;
                    }
                    // Drain any extra queued datagrams non-blocking so UI/LEDs use newest packet!
                    let _ = sock.set_nonblocking(true);
                    while let Ok(m) = sock.recv(&mut buf) {
                        if let Some(f) = parse_forza_packet(&buf[..m]) {
                            if f.max_rpm > 100.0 {
                                let sig = (f.max_rpm.round() as u32, f.idle_rpm.round() as u32);
                                if sig != car_sig {
                                    car_sig = sig;
                                    peak_rpm = (f.max_rpm * 0.80)
                                        .max(f.idle_rpm + 1200.0)
                                        .min(f.max_rpm);
                                }
                                if f.is_race_on && f.current_rpm > peak_rpm {
                                    peak_rpm = f.current_rpm.min(f.max_rpm);
                                }
                            }
                            latest_frame = Some(f);
                            last_packet_at = Some(Instant::now());
                            packets_received += 1;
                        }
                    }
                    let _ = sock.set_nonblocking(false);
                }
                Err(_) => {
                    if sweep_started_at.is_some() {
                        thread::sleep(Duration::from_millis(16));
                    } else if bind_error.is_some() {
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        } else if sweep_started_at.is_some() {
            thread::sleep(Duration::from_millis(16));
        } else if cfg.enabled {
            // Failed to bind port (e.g. another app owns port 5300); retry occasionally without spinning
            thread::sleep(Duration::from_millis(250));
        }

        // Active frame source: simulated sweep overrides while running, else live UDP
        let mut active_sim = false;
        let active_frame = if let Some(sw_start) = sweep_started_at {
            let elapsed = sw_start.elapsed();
            if elapsed <= SWEEP_DURATION {
                active_sim = true;
                Some(synthetic_sweep_frame(elapsed))
            } else {
                sweep_started_at = None;
                let _ = led_writer.write_mask(0);
                None
            }
        } else {
            let stale = last_packet_at
                .map(|t| t.elapsed() > STREAM_STALE_TIMEOUT)
                .unwrap_or(true);
            if stale { None } else { latest_frame.clone() }
        };

        let eff_max = if active_sim {
            8500.0
        } else if !cfg.auto_redline {
            active_frame.as_ref().map(|f| f.max_rpm).unwrap_or(8000.0)
        } else {
            active_frame
                .as_ref()
                .map(|f| if peak_rpm > 100.0 { peak_rpm } else { f.max_rpm })
                .unwrap_or(peak_rpm)
        };
        let blink_half_period_ms = (500 / u128::from(cfg.blink_hz.clamp(2, 25))).max(20);
        let blink_phase_on =
            (start_epoch.elapsed().as_millis() / blink_half_period_ms).is_multiple_of(2);
        let desired_mask = if let Some(ref f) = active_frame {
            compute_forza_led_mask_with_redline(
                f,
                eff_max,
                cfg.start_pct,
                cfg.redline_pct,
                &cfg.pattern,
                cfg.shift_blink,
                blink_phase_on,
            )
        } else {
            0x00
        };

        let write_err = if cfg.enabled || active_sim {
            led_writer.write_mask(desired_mask).err()
        } else {
            None
        };

        if cfg.telemetry_ffb
            && !active_sim
            && let Some(ref f) = active_frame
            && f.is_race_on
        {
            let rumble_jitter = if blink_phase_on { 1.0 } else { -1.0 } * f.surface_rumble.clamp(0.0, 1.5) * 0.14;
            let lat_norm = (f.slip_angle_front * 0.42 + (f.accel_x / 18.0) * 0.35 + rumble_jitter)
                .clamp(-1.0, 1.0);
            let gain = (cfg.ffb_gain_pct.clamp(10.0, 100.0) / 100.0) as f32;
            let force_byte = (128.0 - lat_norm * gain * 96.0).round().clamp(16.0, 240.0) as u8;
            led_writer.write_telemetry_ffb(true, force_byte);
        } else {
            led_writer.write_telemetry_ffb(false, 0x80);
        }

        let mut s = snapshot.write().unwrap_or_else(|p| p.into_inner());
        s.enabled = cfg.enabled;
        s.port = bound_port;
        s.bound_ok = socket.is_some();
        s.bind_error = bind_error.clone();
        s.packets_received = packets_received;
        s.active_stream = active_frame.is_some();
        s.simulating = active_sim;
        s.led_mask = desired_mask;
        s.last_write_error = write_err;
        if let Some(f) = active_frame {
            s.is_race_on = f.is_race_on;
            s.current_rpm = f.current_rpm;
            s.max_rpm = f.max_rpm;
            s.effective_redline = eff_max;
            s.speed_kmh = f.speed_mps * 3.6;
            s.speed_mph = f.speed_mps * 2.236936;
            s.power_hp = f.power_hp;
            s.gear_text = format_forza_gear(f.gear, f.is_race_on);
        } else {
            s.is_race_on = false;
            s.current_rpm = 0.0;
            s.effective_redline = eff_max;
            s.speed_kmh = 0.0;
            s.speed_mph = 0.0;
            s.power_hp = 0.0;
            s.gear_text = "—".to_owned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fh5_packet(is_race_on: i32, current_rpm: f32, max_rpm: f32, speed_mps: f32, gear: u8) -> [u8; 324] {
        let mut buf = [0u8; 324];
        buf[0..4].copy_from_slice(&is_race_on.to_le_bytes());
        buf[8..12].copy_from_slice(&max_rpm.to_le_bytes());
        buf[12..16].copy_from_slice(&900.0f32.to_le_bytes());
        buf[16..20].copy_from_slice(&current_rpm.to_le_bytes());
        buf[244..248].copy_from_slice(&speed_mps.to_le_bytes());
        buf[248..252].copy_from_slice(&(300_000.0f32).to_le_bytes());
        buf[315] = 255;
        buf[316] = 0;
        buf[317] = 0;
        buf[319] = gear;
        buf
    }

    #[test]
    fn parse_fh5_324_byte_packet_extracts_rpm_speed_and_gear() {
        let pkt = make_fh5_packet(1, 6400.0, 8000.0, 44.704, 4);
        let parsed = parse_forza_packet(&pkt).expect("parse 324-byte FH5 packet");
        assert!(parsed.is_race_on);
        assert!((parsed.max_rpm - 8000.0).abs() < 0.01);
        assert!((parsed.current_rpm - 6400.0).abs() < 0.01);
        assert!((parsed.speed_mps - 44.704).abs() < 0.001);
        assert_eq!(parsed.gear, 4);
        assert_eq!(parsed.accel, 255);
        assert!(parse_forza_packet(&[0u8; 100]).is_none());
    }

    #[test]
    fn forza_led_mask_progression_and_redline_blink() {
        let f_menu = ForzaFrame {
            is_race_on: false,
            timestamp_ms: 1,
            max_rpm: 8000.0,
            idle_rpm: 900.0,
            current_rpm: 7900.0,
            accel_x: 0.0,
            slip_angle_front: 0.0,
            surface_rumble: 0.0,
            speed_mps: 0.0,
            power_hp: 0.0,
            accel: 0,
            brake: 0,
            clutch: 0,
            gear: 1,
        };
        assert_eq!(compute_forza_led_mask(&f_menu, 65.0, 94.0, "bar", true, true), 0x00);

        let mut f = f_menu;
        f.is_race_on = true;
        f.current_rpm = 4000.0; // 50% < 65%
        assert_eq!(compute_forza_led_mask(&f, 65.0, 94.0, "bar", true, true), 0x00);

        f.current_rpm = 6000.0; // 75% -> ~2 LEDs
        assert_eq!(compute_forza_led_mask(&f, 65.0, 95.0, "bar", true, true), 0b00011);

        f.current_rpm = 7700.0; // 96.25% >= 94% redline
        assert_eq!(compute_forza_led_mask(&f, 65.0, 94.0, "bar", true, true), 0x1F);
        assert_eq!(compute_forza_led_mask(&f, 65.0, 94.0, "bar", true, false), 0x00);
        assert_eq!(compute_forza_led_mask(&f, 65.0, 94.0, "bar", false, false), 0x1F);
    }

    #[test]
    fn auto_redline_and_85_to_100_range_lights_all_five_leds() {
        let mut f = ForzaFrame {
            is_race_on: true,
            timestamp_ms: 10,
            max_rpm: 10_000.0,
            idle_rpm: 950.0,
            current_rpm: 7900.0,
            accel_x: 0.0,
            slip_angle_front: 0.0,
            surface_rumble: 0.0,
            speed_mps: 40.0,
            power_hp: 400.0,
            accel: 255,
            brake: 0,
            clutch: 0,
            gear: 3,
        };
        let learned_redline = 7900.0;
        assert_eq!(
            compute_forza_led_mask_with_redline(&f, learned_redline, 85.0, 100.0, "bar", false, true),
            0x1F
        );
        f.current_rpm = 7200.0;
        let mid_mask =
            compute_forza_led_mask_with_redline(&f, learned_redline, 85.0, 100.0, "bar", false, true);
        assert!(mid_mask > 0 && mid_mask < 0x1F, "expected partial bar mask, got 0x{mid_mask:02X}");
    }

    #[test]
    fn udp_loopback_updates_forza_snapshot() {
        let bridge = ForzaRpmBridge::spawn("127.0.0.1");
        bridge.update_config(ForzaConfig {
            enabled: true,
            port: 0, // OS-assigned ephemeral test port
            start_pct: 65.0,
            redline_pct: 94.0,
            pattern: "bar".to_owned(),
            shift_blink: false,
            telemetry_ffb: false,
            ffb_gain_pct: 65.0,
            g29_path: None,
            ..Default::default()
        });

        let mut bound_port = 0u16;
        for _ in 0..40 {
            let snap = bridge.snapshot();
            if snap.bound_ok && snap.port != 0 {
                bound_port = snap.port;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(bound_port, 0, "ephemeral Forza UDP listener failed to bind");

        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind UDP test sender");
        let pkt = make_fh5_packet(1, 7600.0, 8000.0, 50.0, 5);
        sender
            .send_to(&pkt, ("127.0.0.1", bound_port))
            .expect("send loopback FH5 packet");

        let mut seen = false;
        for _ in 0..40 {
            let snap = bridge.snapshot();
            if snap.packets_received >= 1 && snap.current_rpm > 7000.0 {
                assert_eq!(snap.gear_text, "5");
                assert_eq!(snap.led_mask, 0x1F);
                seen = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(seen, "ForzaRpmBridge did not ingest loopback FH5 packet");
    }
}
