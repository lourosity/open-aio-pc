use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oaio_core::AutoClickerSettings;
use windows::Win32::Foundation::POINT;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetCursorPos,
};

const IDLE_POLL_ACTIVE_ECO: Duration = Duration::from_millis(32);
const IDLE_POLL_FAST: Duration = Duration::from_millis(16);
const SLICE_MAX: Duration = Duration::from_millis(14);
const SPIN_THRESHOLD: Duration = Duration::from_micros(1600);
const UI_REPAINT_INTERVAL: Duration = Duration::from_millis(100);
const CORNER_MARGIN_PX: i32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    Hotkey,
    TargetKey,
}

#[derive(Debug, Clone)]
pub enum AutoClickerCommand {
    UpdateConfig(AutoClickerSettings),
    SetLowFootprint(bool),
    SetRunning(bool),
    StartCapture(CaptureKind),
    CancelCapture,
    CaptureCursorAfterDelay,
    ResetStats,
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct AutoClickerStatus {
    pub running: bool,
    pub capturing: Option<CaptureKind>,
    pub captured_event: Option<(CaptureKind, u16)>,
    pub capturing_cursor: bool,
    pub captured_cursor: Option<(i32, i32)>,
    pub countdown_remaining_secs: f64,
    pub actual_cps: f64,
    pub session_clicks: u64,
    pub total_clicks: u64,
    pub run_elapsed_secs: f64,
    pub last_note: String,
}

impl Default for AutoClickerStatus {
    fn default() -> Self {
        Self {
            running: false,
            capturing: None,
            captured_event: None,
            capturing_cursor: false,
            captured_cursor: None,
            countdown_remaining_secs: 0.0,
            actual_cps: 0.0,
            session_clicks: 0,
            total_clicks: 0,
            run_elapsed_secs: 0.0,
            last_note: "Ready — Press F6 to start".to_owned(),
        }
    }
}

pub struct AutoClickerEngine {
    tx: Sender<AutoClickerCommand>,
    status: Arc<Mutex<AutoClickerStatus>>,
    worker: Option<JoinHandle<()>>,
}

impl AutoClickerEngine {
    pub fn spawn<R>(initial: AutoClickerSettings, repaint: R) -> Self
    where
        R: Fn() + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let initial_note = format!("Ready — Hotkey: {}", vk_display_name(initial.hotkey_vk));
        let status = Arc::new(Mutex::new(AutoClickerStatus {
            last_note: initial_note,
            ..Default::default()
        }));
        let status_clone = Arc::clone(&status);

        let worker = thread::Builder::new()
            .name("oaio-autoclicker".to_owned())
            .spawn(move || {
                run_autoclicker_worker(initial, rx, status_clone, repaint);
            })
            .expect("spawn oaio-autoclicker thread");

        Self {
            tx,
            status,
            worker: Some(worker),
        }
    }

    pub fn send(&self, cmd: AutoClickerCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn snapshot(&self) -> AutoClickerStatus {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn take_captured_event(&self) -> Option<(CaptureKind, u16)> {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .captured_event
            .take()
    }

    pub fn take_captured_cursor(&self) -> Option<(i32, i32)> {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .captured_cursor
            .take()
    }
}

impl Drop for AutoClickerEngine {
    fn drop(&mut self) {
        let _ = self.tx.send(AutoClickerCommand::Shutdown);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// RAII guard that enables 1 ms Windows multimedia timer precision only while actively clicking.
struct HighResTimerGuard {
    active: bool,
}

impl HighResTimerGuard {
    fn acquire() -> Self {
        // Safety: Win32 multimedia timer resolution request paired with `timeEndPeriod(1)` on drop.
        let active = unsafe { timeBeginPeriod(1) } == 0;
        Self { active }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.active {
            // Safety: Paired with successful `timeBeginPeriod(1)`.
            let _ = unsafe { timeEndPeriod(1) };
        }
    }
}

/// Fast, dependency-free xorshift64 PRNG for optional natural interval jitter.
struct XorShift64(u64);

impl XorShift64 {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self(nanos | 1)
    }

    fn next_f64_unit(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        ((x >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Compute nanosecond delay for one click cycle, applying optional +/-`jitter_pct`% variation.
pub fn compute_step_nanos_pct(
    cps: f64,
    jitter: bool,
    jitter_pct: f64,
    unit_rand_0_to_1: f64,
) -> u64 {
    let clamped_cps = cps.clamp(1.0, 500.0);
    let base_ns = 1_000_000_000.0 / clamped_cps;
    let factor = if jitter {
        let frac = (jitter_pct.clamp(1.0, 45.0)) / 100.0;
        (1.0 - frac) + (2.0 * frac) * unit_rand_0_to_1.clamp(0.0, 1.0)
    } else {
        1.0
    };
    (base_ns * factor).round().max(500_000.0) as u64
}

/// Compute nanosecond delay for one click cycle, applying optional +/-15% natural jitter.
pub fn compute_step_nanos(cps: f64, jitter: bool, unit_rand_0_to_1: f64) -> u64 {
    compute_step_nanos_pct(cps, jitter, 15.0, unit_rand_0_to_1)
}

/// Returns `true` if `(x, y)` lies within `margin` pixels of any corner of `[rx, ry, rx+rw, ry+rh]`.
pub fn is_point_in_rect_corner(
    x: i32,
    y: i32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    margin: i32,
) -> bool {
    if rw <= margin * 2 || rh <= margin * 2 {
        return false;
    }
    let near_left = x >= rx && x <= rx + margin;
    let near_right = x <= rx + rw && x >= rx + rw - margin;
    let near_top = y >= ry && y <= ry + margin;
    let near_bottom = y <= ry + rh && y >= ry + rh - margin;
    (near_left || near_right) && (near_top || near_bottom)
}

fn is_cursor_in_screen_corner() -> bool {
    let mut pt = POINT::default();
    // Safety: Valid stack pointer to `POINT`.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return false;
    }
    let pw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let ph = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if is_point_in_rect_corner(pt.x, pt.y, 0, 0, pw, ph, CORNER_MARGIN_PX) {
        return true;
    }
    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    is_point_in_rect_corner(pt.x, pt.y, vx, vy, vw, vh, CORNER_MARGIN_PX)
}

fn is_vk_down(vk: u16) -> bool {
    if vk == 0 {
        return false;
    }
    // Safety: Read-only Win32 key state query.
    (unsafe { GetAsyncKeyState(i32::from(vk)) } as u16 & 0x8000) != 0
}

fn send_mouse_flags(flags: MOUSE_EVENT_FLAGS) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    // Safety: Valid 1-element `INPUT` slice.
    let _ = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
}

fn send_mouse_pair_atomic(down: MOUSE_EVENT_FLAGS, up: MOUSE_EVENT_FLAGS) {
    let inputs = [
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: down,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: up,
                    ..Default::default()
                },
            },
        },
    ];
    // Safety: Valid 2-element `INPUT` slice.
    let _ = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
}

fn send_key_tap(vk: u16, hold_ms: Option<Duration>) {
    let down = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: KEYBD_EVENT_FLAGS(0),
                ..Default::default()
            },
        },
    };
    let up = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: KEYEVENTF_KEYUP,
                ..Default::default()
            },
        },
    };
    if let Some(hold) = hold_ms {
        // Safety: Valid `INPUT` slice.
        let _ = unsafe { SendInput(&[down], size_of::<INPUT>() as i32) };
        thread::sleep(hold);
        let _ = unsafe { SendInput(&[up], size_of::<INPUT>() as i32) };
    } else {
        // Safety: Valid 2-element `INPUT` slice.
        let _ = unsafe { SendInput(&[down, up], size_of::<INPUT>() as i32) };
    }
}

fn perform_click_action(cfg: &AutoClickerSettings, step_ns: u64) -> u64 {
    if cfg.fixed_position {
        // Safety: Move cursor to user-configured screen target prior to clicking.
        let _ = unsafe { SetCursorPos(cfg.fixed_x, cfg.fixed_y) };
    }
    let hold_dur = if cfg.hold_duration_ms > 0 {
        let req_ns = cfg.hold_duration_ms.saturating_mul(1_000_000);
        let capped_ns = req_ns.min((step_ns * 3) / 4).max(200_000);
        Some(Duration::from_nanos(capped_ns))
    } else if step_ns >= 8_000_000 {
        Some(Duration::from_nanos((step_ns / 4).min(3_000_000)))
    } else {
        None
    };

    match cfg.button.as_str() {
        "right" => {
            if let Some(h) = hold_dur {
                send_mouse_flags(MOUSEEVENTF_RIGHTDOWN);
                thread::sleep(h);
                send_mouse_flags(MOUSEEVENTF_RIGHTUP);
            } else {
                send_mouse_pair_atomic(MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP);
            }
            1
        }
        "middle" => {
            if let Some(h) = hold_dur {
                send_mouse_flags(MOUSEEVENTF_MIDDLEDOWN);
                thread::sleep(h);
                send_mouse_flags(MOUSEEVENTF_MIDDLEUP);
            } else {
                send_mouse_pair_atomic(MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP);
            }
            1
        }
        "double_left" => {
            send_mouse_pair_atomic(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP);
            if step_ns >= 20_000_000 {
                thread::sleep(Duration::from_millis(4));
            }
            send_mouse_pair_atomic(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP);
            2
        }
        "key" => {
            if cfg.target_key_vk != 0 && cfg.target_key_vk != cfg.hotkey_vk {
                send_key_tap(cfg.target_key_vk, hold_dur);
                1
            } else {
                0
            }
        }
        _ => {
            if let Some(h) = hold_dur {
                send_mouse_flags(MOUSEEVENTF_LEFTDOWN);
                thread::sleep(h);
                send_mouse_flags(MOUSEEVENTF_LEFTUP);
            } else {
                send_mouse_pair_atomic(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP);
            }
            1
        }
    }
}

/// Candidate Virtual-Key codes scanned when binding a global hotkey or target key.
fn candidate_vks(kind: CaptureKind) -> &'static [u16] {
    match kind {
        CaptureKind::Hotkey => &[
            // Mouse side & middle buttons (Left/Right intentionally excluded so UI clicks don't bind)
            0x04, 0x05, 0x06, // Function keys F1..F12
            0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B,
            // Navigation & utility keys
            0x09, 0x13, 0x14, 0x20, 0x21, 0x22, 0x23, 0x24, 0x2D, 0x2E, 0x91,
            // Digits 0..9
            0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
            // Letters A..Z
            0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E,
            0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A,
            // Numpad 0..9 + operators
            0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6D, 0x6E,
            0x6F, // OEM punctuation (`-=[]\;',./)
            0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xC0, 0xDB, 0xDC, 0xDD, 0xDE,
        ],
        CaptureKind::TargetKey => &[
            // Common game & typing keys (Space, Enter, Tab, Arrows, Modifiers, F1..F12, 0..9, A..Z)
            0x20, 0x0D, 0x09, 0x08, 0x10, 0x11, 0x12, 0x25, 0x26, 0x27, 0x28, 0x2D, 0x2E, 0x70,
            0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B, 0x30, 0x31, 0x32,
            0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47,
            0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55,
            0x56, 0x57, 0x58, 0x59, 0x5A, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
            0x69,
        ],
    }
}

/// Human-friendly display label for a Windows Virtual-Key code.
pub fn vk_display_name(vk: u16) -> String {
    match vk {
        0x04 => "Middle Mouse".to_owned(),
        0x05 => "Mouse 4 (Side Back)".to_owned(),
        0x06 => "Mouse 5 (Side Forward)".to_owned(),
        0x08 => "Backspace".to_owned(),
        0x09 => "Tab".to_owned(),
        0x0D => "Enter".to_owned(),
        0x10 => "Shift".to_owned(),
        0x11 => "Ctrl".to_owned(),
        0x12 => "Alt".to_owned(),
        0x13 => "Pause".to_owned(),
        0x14 => "Caps Lock".to_owned(),
        0x1B => "Esc".to_owned(),
        0x20 => "Space".to_owned(),
        0x21 => "Page Up".to_owned(),
        0x22 => "Page Down".to_owned(),
        0x23 => "End".to_owned(),
        0x24 => "Home".to_owned(),
        0x25 => "Left Arrow".to_owned(),
        0x26 => "Up Arrow".to_owned(),
        0x27 => "Right Arrow".to_owned(),
        0x28 => "Down Arrow".to_owned(),
        0x2D => "Insert".to_owned(),
        0x2E => "Delete".to_owned(),
        0x30..=0x39 => char::from(vk as u8).to_string(),
        0x41..=0x5A => char::from(vk as u8).to_string(),
        0x60..=0x69 => format!("Numpad {}", vk - 0x60),
        0x6A => "Numpad *".to_owned(),
        0x6B => "Numpad +".to_owned(),
        0x6D => "Numpad -".to_owned(),
        0x6E => "Numpad .".to_owned(),
        0x6F => "Numpad /".to_owned(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x91 => "Scroll Lock".to_owned(),
        0xBA => ";".to_owned(),
        0xBB => "=".to_owned(),
        0xBC => ",".to_owned(),
        0xBD => "-".to_owned(),
        0xBE => ".".to_owned(),
        0xBF => "/".to_owned(),
        0xC0 => "` (~)".to_owned(),
        0xDB => "[".to_owned(),
        0xDC => "\\".to_owned(),
        0xDD => "]".to_owned(),
        0xDE => "'".to_owned(),
        other => format!("VK 0x{other:02X}"),
    }
}

struct WorkerRuntime {
    cfg: AutoClickerSettings,
    low_footprint: bool,
    running: bool,
    manual_override: bool,
    capturing: Option<CaptureKind>,
    capture_armed: bool,
    cursor_capture_until: Option<Instant>,
    run_delay_until: Option<Instant>,
    hotkey_was_down: bool,
    run_started_at: Option<Instant>,
    session_clicks: u64,
    total_clicks: u64,
    recent_clicks: VecDeque<Instant>,
    rng: XorShift64,
}

fn sync_status(
    rt: &WorkerRuntime,
    status: &Arc<Mutex<AutoClickerStatus>>,
    note: Option<String>,
    captured: Option<(CaptureKind, u16)>,
) {
    let now = Instant::now();
    let window_count = rt
        .recent_clicks
        .iter()
        .filter(|&&t| now.saturating_duration_since(t) <= Duration::from_secs(1))
        .count();
    let delay_rem = rt
        .run_delay_until
        .and_then(|d| d.checked_duration_since(now))
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let elapsed = rt
        .run_started_at
        .map(|s| now.saturating_duration_since(s).as_secs_f64())
        .unwrap_or(0.0);
    let cps = if !rt.running || delay_rem > 0.0 {
        0.0
    } else if elapsed > 0.0 && elapsed < 1.0 {
        (window_count as f64) / elapsed.max(0.1)
    } else {
        window_count as f64
    };

    let mut guard = status.lock().unwrap_or_else(|p| p.into_inner());
    guard.running = rt.running;
    guard.capturing = rt.capturing;
    guard.capturing_cursor = rt.cursor_capture_until.is_some();
    guard.countdown_remaining_secs = delay_rem;
    if let Some(ev) = captured {
        guard.captured_event = Some(ev);
    }
    guard.actual_cps = cps;
    guard.session_clicks = rt.session_clicks;
    guard.total_clicks = rt.total_clicks;
    guard.run_elapsed_secs = elapsed;
    if let Some(n) = note {
        guard.last_note = n;
    }
}

fn start_run(
    rt: &mut WorkerRuntime,
    manual: bool,
    status: &Arc<Mutex<AutoClickerStatus>>,
    repaint: &(dyn Fn() + Send),
) {
    if rt.cfg.button == "key" && rt.cfg.target_key_vk == rt.cfg.hotkey_vk {
        sync_status(
            rt,
            status,
            Some("Cannot start: Target Key and Trigger Hotkey are the same key!".to_owned()),
            None,
        );
        repaint();
        return;
    }
    rt.running = true;
    rt.manual_override = manual;
    rt.session_clicks = 0;
    rt.recent_clicks.clear();
    let delay = rt.cfg.start_delay_secs.clamp(0.0, 30.0);
    if delay >= 0.05 {
        rt.run_delay_until = Some(Instant::now() + Duration::from_secs_f64(delay));
        rt.run_started_at = None;
        sync_status(
            rt,
            status,
            Some(format!(
                "Starting in {delay:.1} s… ({} to cancel)",
                vk_display_name(rt.cfg.hotkey_vk)
            )),
            None,
        );
    } else {
        rt.run_delay_until = None;
        rt.run_started_at = Some(Instant::now());
        sync_status(
            rt,
            status,
            Some(format!(
                "Clicking at {:.0} CPS ({} to stop)",
                rt.cfg.cps,
                vk_display_name(rt.cfg.hotkey_vk)
            )),
            None,
        );
    }
    repaint();
}

fn stop_run(
    rt: &mut WorkerRuntime,
    reason: String,
    status: &Arc<Mutex<AutoClickerStatus>>,
    repaint: &(dyn Fn() + Send),
) {
    rt.running = false;
    rt.manual_override = false;
    rt.run_delay_until = None;
    rt.recent_clicks.clear();
    sync_status(rt, status, Some(reason), None);
    repaint();
}

fn handle_cmd(
    cmd: AutoClickerCommand,
    rt: &mut WorkerRuntime,
    status: &Arc<Mutex<AutoClickerStatus>>,
    repaint: &(dyn Fn() + Send),
) -> bool {
    match cmd {
        AutoClickerCommand::Shutdown => return false,
        AutoClickerCommand::UpdateConfig(next) => {
            rt.cfg = next;
            if !rt.running && rt.capturing.is_none() {
                sync_status(
                    rt,
                    status,
                    Some(format!(
                        "Ready — Hotkey: {}",
                        vk_display_name(rt.cfg.hotkey_vk)
                    )),
                    None,
                );
            }
        }
        AutoClickerCommand::SetLowFootprint(eco) => {
            rt.low_footprint = eco;
        }
        AutoClickerCommand::SetRunning(want_run) => {
            if want_run && !rt.running {
                // Wait briefly for the UI mouse click on "Start" to release before injecting clicks.
                let wait_start = Instant::now();
                while is_vk_down(0x01) && wait_start.elapsed() < Duration::from_millis(350) {
                    thread::sleep(Duration::from_millis(12));
                }
                thread::sleep(Duration::from_millis(80));
                start_run(rt, true, status, repaint);
            } else if !want_run && rt.running {
                stop_run(
                    rt,
                    format!(
                        "Stopped — Ready ({} to start)",
                        vk_display_name(rt.cfg.hotkey_vk)
                    ),
                    status,
                    repaint,
                );
            }
        }
        AutoClickerCommand::StartCapture(kind) => {
            if rt.running {
                rt.running = false;
                rt.manual_override = false;
            }
            rt.capturing = Some(kind);
            rt.capture_armed = false;
            let prompt = match kind {
                CaptureKind::Hotkey => {
                    "Press any key or Mouse 4 / Mouse 5 to bind hotkey (Esc to cancel)…".to_owned()
                }
                CaptureKind::TargetKey => {
                    "Press any keyboard key to use as target key (Esc to cancel)…".to_owned()
                }
            };
            sync_status(rt, status, Some(prompt), None);
            repaint();
        }
        AutoClickerCommand::CancelCapture => {
            rt.capturing = None;
            rt.capture_armed = false;
            rt.cursor_capture_until = None;
            sync_status(
                rt,
                status,
                Some(format!(
                    "Ready — Hotkey: {}",
                    vk_display_name(rt.cfg.hotkey_vk)
                )),
                None,
            );
            repaint();
        }
        AutoClickerCommand::CaptureCursorAfterDelay => {
            if rt.running {
                rt.running = false;
                rt.manual_override = false;
            }
            rt.capturing = None;
            rt.capture_armed = false;
            rt.cursor_capture_until = Some(Instant::now() + Duration::from_secs(3));
            sync_status(
                rt,
                status,
                Some("Move mouse to target screen coordinates (capturing in 3 s)…".to_owned()),
                None,
            );
            repaint();
        }
        AutoClickerCommand::ResetStats => {
            rt.session_clicks = 0;
            rt.total_clicks = 0;
            rt.recent_clicks.clear();
            sync_status(rt, status, None, None);
            repaint();
        }
    }
    true
}

fn poll_hotkey_transition(
    rt: &mut WorkerRuntime,
    status: &Arc<Mutex<AutoClickerStatus>>,
    repaint: &(dyn Fn() + Send),
) {
    let down = is_vk_down(rt.cfg.hotkey_vk);
    if rt.cfg.mode == "hold" {
        if down && !rt.hotkey_was_down && !rt.running {
            start_run(rt, false, status, repaint);
        } else if !down && rt.running && !rt.manual_override {
            stop_run(
                rt,
                format!(
                    "Released {} — Standby",
                    vk_display_name(rt.cfg.hotkey_vk)
                ),
                status,
                repaint,
            );
        } else if down && !rt.hotkey_was_down && rt.running && rt.manual_override {
            stop_run(
                rt,
                format!("Stopped ({})", vk_display_name(rt.cfg.hotkey_vk)),
                status,
                repaint,
            );
        }
    } else if down && !rt.hotkey_was_down {
        if rt.running {
            stop_run(
                rt,
                format!(
                    "Stopped — Ready ({} to start)",
                    vk_display_name(rt.cfg.hotkey_vk)
                ),
                status,
                repaint,
            );
        } else {
            start_run(rt, false, status, repaint);
        }
    }
    rt.hotkey_was_down = down;
}

fn run_autoclicker_worker<R>(
    initial: AutoClickerSettings,
    rx: Receiver<AutoClickerCommand>,
    status: Arc<Mutex<AutoClickerStatus>>,
    repaint: R,
) where
    R: Fn() + Send,
{
    let mut rt = WorkerRuntime {
        cfg: initial,
        low_footprint: true,
        running: false,
        manual_override: false,
        capturing: None,
        capture_armed: false,
        cursor_capture_until: None,
        run_delay_until: None,
        hotkey_was_down: false,
        run_started_at: None,
        session_clicks: 0,
        total_clicks: 0,
        recent_clicks: VecDeque::with_capacity(512),
        rng: XorShift64::new(),
    };

    loop {
        // 1. Key-binding capture mode (pauses clicking & waits cleanly for a key press)
        if let Some(kind) = rt.capturing {
            match rx.recv_timeout(IDLE_POLL_FAST) {
                Ok(cmd) => {
                    if !handle_cmd(cmd, &mut rt, &status, &repaint) {
                        return;
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }

            if is_vk_down(0x1B) {
                rt.capturing = None;
                rt.capture_armed = false;
                rt.hotkey_was_down = true;
                sync_status(
                    &rt,
                    &status,
                    Some("Key capture cancelled".to_owned()),
                    None,
                );
                repaint();
                continue;
            }

            let candidates = candidate_vks(kind);
            let any_down = candidates.iter().copied().find(|&vk| is_vk_down(vk));
            if !rt.capture_armed {
                if any_down.is_none() && !is_vk_down(0x01) {
                    rt.capture_armed = true;
                }
            } else if let Some(vk) = any_down {
                match kind {
                    CaptureKind::Hotkey => rt.cfg.hotkey_vk = vk,
                    CaptureKind::TargetKey => rt.cfg.target_key_vk = vk,
                }
                rt.capturing = None;
                rt.capture_armed = false;
                rt.hotkey_was_down = true; // Prevent immediate activation on the binding press!
                let note = match kind {
                    CaptureKind::Hotkey => {
                        format!("Bound global hotkey to {}", vk_display_name(vk))
                    }
                    CaptureKind::TargetKey => {
                        format!("Bound target key to {}", vk_display_name(vk))
                    }
                };
                sync_status(&rt, &status, Some(note), Some((kind, vk)));
                repaint();
            }
            continue;
        }

        if let Some(deadline) = rt.cursor_capture_until {
            let now = Instant::now();
            if now >= deadline {
                let mut pt = POINT::default();
                let ok = unsafe { GetCursorPos(&mut pt) }.is_ok();
                rt.cursor_capture_until = None;
                if ok {
                    {
                        let mut g = status.lock().unwrap_or_else(|p| p.into_inner());
                        g.captured_cursor = Some((pt.x, pt.y));
                    }
                    rt.cfg.fixed_x = pt.x;
                    rt.cfg.fixed_y = pt.y;
                    rt.cfg.fixed_position = true;
                    sync_status(
                        &rt,
                        &status,
                        Some(format!("Captured fixed target cursor at ({}, {})", pt.x, pt.y)),
                        None,
                    );
                } else {
                    sync_status(&rt, &status, Some("Cursor capture failed".to_owned()), None);
                }
                repaint();
                continue;
            }
            let _ = rx.recv_timeout(Duration::from_millis(50)).map(|cmd| {
                handle_cmd(cmd, &mut rt, &status, &repaint);
            });
            continue;
        }

        // 2. Standby mode (near-zero CPU: blocks completely if unbound, else 32 ms eco / 16 ms normal)
        if !rt.running {
            if rt.cfg.hotkey_vk == 0 {
                match rx.recv() {
                    Ok(cmd) => {
                        if !handle_cmd(cmd, &mut rt, &status, &repaint) {
                            return;
                        }
                    }
                    Err(_) => return,
                }
                continue;
            }
            let standby_wait = if rt.low_footprint {
                IDLE_POLL_ACTIVE_ECO
            } else {
                IDLE_POLL_FAST
            };
            match rx.recv_timeout(standby_wait) {
                Ok(cmd) => {
                    if !handle_cmd(cmd, &mut rt, &status, &repaint) {
                        return;
                    }
                    while let Ok(next) = rx.try_recv() {
                        if !handle_cmd(next, &mut rt, &status, &repaint) {
                            return;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            poll_hotkey_transition(&mut rt, &status, &repaint);
            continue;
        }

        // 3. Optional Start Delay Countdown before active clicking begins
        if let Some(delay_until) = rt.run_delay_until {
            while rt.running && rt.capturing.is_none() {
                if Instant::now() >= delay_until {
                    rt.run_delay_until = None;
                    rt.run_started_at = Some(Instant::now());
                    sync_status(
                        &rt,
                        &status,
                        Some(format!(
                            "Clicking at {:.0} CPS ({} to stop)",
                            rt.cfg.cps,
                            vk_display_name(rt.cfg.hotkey_vk)
                        )),
                        None,
                    );
                    repaint();
                    break;
                }
                if let Ok(cmd) = rx.recv_timeout(Duration::from_millis(40))
                    && !handle_cmd(cmd, &mut rt, &status, &repaint)
                {
                    return;
                }
                poll_hotkey_transition(&mut rt, &status, &repaint);
                sync_status(&rt, &status, None, None);
                repaint();
            }
            if !rt.running || rt.capturing.is_some() {
                continue;
            }
        }

        // 4. Active Clicking Loop (1 ms multimedia timer active only during this scope!)
        let _timer_guard = HighResTimerGuard::acquire();
        let mut next_deadline = Instant::now();
        let mut last_ui_push = Instant::now();

        while rt.running && rt.capturing.is_none() {
            while let Ok(cmd) = rx.try_recv() {
                if !handle_cmd(cmd, &mut rt, &status, &repaint) {
                    return;
                }
            }
            if !rt.running || rt.capturing.is_some() {
                break;
            }

            poll_hotkey_transition(&mut rt, &status, &repaint);
            if !rt.running {
                break;
            }

            if rt.cfg.corner_safe_stop && is_cursor_in_screen_corner() {
                stop_run(
                    &mut rt,
                    "Paused by Screen Corner Safe-Stop (move cursor away and press hotkey to resume)"
                        .to_owned(),
                    &status,
                    &repaint,
                );
                break;
            }

            if rt.cfg.limit_enabled && rt.cfg.max_clicks > 0 && rt.session_clicks >= rt.cfg.max_clicks
            {
                let done = rt.session_clicks;
                stop_run(
                    &mut rt,
                    format!("Completed click limit ({done} clicks)"),
                    &status,
                    &repaint,
                );
                break;
            }

            if rt.cfg.time_limit_enabled
                && rt.cfg.max_duration_secs > 0.0
                && let Some(started) = rt.run_started_at
                && started.elapsed().as_secs_f64() >= rt.cfg.max_duration_secs
            {
                let limit_msg = format!("Completed timer limit ({:.0} s)", rt.cfg.max_duration_secs);
                stop_run(&mut rt, limit_msg, &status, &repaint);
                break;
            }

            let step_ns = compute_step_nanos_pct(
                rt.cfg.cps,
                rt.cfg.humanize_jitter,
                rt.cfg.jitter_pct,
                rt.rng.next_f64_unit(),
            );
            let fired = perform_click_action(&rt.cfg, step_ns);

            let click_time = Instant::now();
            if fired > 0 {
                rt.session_clicks += fired;
                rt.total_clicks += fired;
                for _ in 0..fired {
                    rt.recent_clicks.push_back(click_time);
                }
                while let Some(&front) = rt.recent_clicks.front() {
                    if click_time.saturating_duration_since(front) > Duration::from_secs(1) {
                        rt.recent_clicks.pop_front();
                    } else {
                        break;
                    }
                }
            }

            if click_time.saturating_duration_since(last_ui_push) >= UI_REPAINT_INTERVAL {
                last_ui_push = click_time;
                sync_status(&rt, &status, None, None);
                repaint();
            }

            next_deadline += Duration::from_nanos(step_ns);
            let now = Instant::now();
            if now > next_deadline + Duration::from_millis(50) {
                next_deadline = now;
            }

            // Responsive sliced wait until `next_deadline` so Stop/Hotkey/Corner responds in <14 ms
            // even when set to 1 CPS, while maintaining sub-millisecond accuracy up to 500 CPS!
            loop {
                let now = Instant::now();
                let Some(rem) = next_deadline.checked_duration_since(now) else {
                    break;
                };
                if rem > SLICE_MAX {
                    thread::sleep(SLICE_MAX - Duration::from_millis(1));
                    while let Ok(cmd) = rx.try_recv() {
                        if !handle_cmd(cmd, &mut rt, &status, &repaint) {
                            return;
                        }
                    }
                    poll_hotkey_transition(&mut rt, &status, &repaint);
                    if !rt.running || rt.capturing.is_some() {
                        break;
                    }
                    if rt.cfg.corner_safe_stop && is_cursor_in_screen_corner() {
                        stop_run(
                            &mut rt,
                            "Paused by Screen Corner Safe-Stop".to_owned(),
                            &status,
                            &repaint,
                        );
                        break;
                    }
                } else if rem > SPIN_THRESHOLD {
                    thread::sleep(rem - Duration::from_micros(1200));
                } else {
                    std::hint::spin_loop();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_nanos_accuracy_and_jitter_bounds() {
        assert_eq!(compute_step_nanos(50.0, false, 0.5), 20_000_000);
        assert_eq!(compute_step_nanos(500.0, false, 0.5), 2_000_000);
        let lo = compute_step_nanos(100.0, true, 0.0);
        let hi = compute_step_nanos(100.0, true, 1.0);
        assert_eq!(lo, 8_500_000);
        assert_eq!(hi, 11_500_000);
    }

    #[test]
    fn corner_detection_matches_all_four_corners() {
        assert!(is_point_in_rect_corner(0, 0, 0, 0, 1920, 1080, 12));
        assert!(is_point_in_rect_corner(1919, 2, 0, 0, 1920, 1080, 12));
        assert!(is_point_in_rect_corner(4, 1075, 0, 0, 1920, 1080, 12));
        assert!(is_point_in_rect_corner(1915, 1078, 0, 0, 1920, 1080, 12));
        assert!(!is_point_in_rect_corner(960, 540, 0, 0, 1920, 1080, 12));
        assert!(!is_point_in_rect_corner(2, 500, 0, 0, 1920, 1080, 12));
    }

    #[test]
    fn vk_names_are_human_readable() {
        assert_eq!(vk_display_name(0x75), "F6");
        assert_eq!(vk_display_name(0x05), "Mouse 4 (Side Back)");
        assert_eq!(vk_display_name(0x20), "Space");
        assert_eq!(vk_display_name(0x45), "E");
    }
}
