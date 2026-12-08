use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows, GW_OWNER, GetCursorPos, GetMessageW,
    GetWindow, GetWindowLongW, GetWindowTextW, GetWindowThreadProcessId, GWL_EXSTYLE, HICON,
    IDI_APPLICATION, IsWindow, IsWindowVisible, LoadIconW, MF_CHECKED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, PostMessageW, PostQuitMessage, PostThreadMessageW,
    RegisterClassW, RegisterWindowMessageW, SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow,
    ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_TRAY_SYNC: u32 = WM_APP + 2;

const CMD_OPEN: u32 = 1001;
const CMD_AUTOCLICKER: u32 = 1002;
const CMD_ECO_MODE: u32 = 1003;
const CMD_TRIM_MEM: u32 = 1004;
const CMD_QUIT: u32 = 1099;
const CMD_PROFILE_BASE: u32 = 2000;

#[derive(Debug, Clone, Default)]
pub struct TrayMenuState {
    pub enabled: bool,
    pub active_profile: String,
    pub profiles: Vec<String>,
    pub autoclicker_running: bool,
    pub eco_mode: bool,
}

#[derive(Debug, Clone)]
pub enum TrayEvent {
    ShowWindow,
    SelectProfile(String),
    ToggleAutoClicker,
    ToggleEcoMode,
    TrimMemory,
    Quit,
}

struct TrayShared {
    menu_state: Mutex<TrayMenuState>,
    tx: Mutex<Option<Sender<TrayEvent>>>,
    repaint: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    tray_hwnd: AtomicIsize,
    main_hwnd: AtomicIsize,
    taskbar_created_msg: AtomicU32,
    active: AtomicBool,
    nid_added: AtomicBool,
    hicon: AtomicIsize,
}

static TRAY_SHARED: OnceLock<Arc<TrayShared>> = OnceLock::new();

fn shared() -> &'static Arc<TrayShared> {
    TRAY_SHARED.get_or_init(|| {
        Arc::new(TrayShared {
            menu_state: Mutex::new(TrayMenuState::default()),
            tx: Mutex::new(None),
            repaint: Mutex::new(None),
            tray_hwnd: AtomicIsize::new(0),
            main_hwnd: AtomicIsize::new(0),
            taskbar_created_msg: AtomicU32::new(0),
            active: AtomicBool::new(false),
            nid_added: AtomicBool::new(false),
            hicon: AtomicIsize::new(0),
        })
    })
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn emit_tray_event(ev: TrayEvent) {
    let sh = shared();
    if let Some(tx) = sh.tx.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        let _ = tx.send(ev);
    }
    if let Some(cb) = sh.repaint.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        cb();
    }
}

/// Builds a crisp 32x32 ARGB procedural tray badge (fallback: system application icon).
fn create_tray_icon(hinst: HINSTANCE) -> (HICON, bool) {
    let w = 32usize;
    let h = 32usize;
    let mut xor_bgra = vec![0u8; w * h * 4];
    let and_mask = vec![0u8; (w / 8) * h];

    let cx = 15.5_f32;
    let cy = 15.5_f32;
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let r = (dx * dx + dy * dy).sqrt();
            let idx = (y * w + x) * 4;
            if r <= 14.5 {
                // Dark slate circle with electric cyan ring and white/cyan center dot
                let (b, g, red, a) = if r >= 11.0 {
                    (245u8, 178u8, 56u8, 255u8)
                } else if r <= 4.5 {
                    (255u8, 225u8, 145u8, 255u8)
                } else {
                    (42u8, 26u8, 18u8, 255u8)
                };
                xor_bgra[idx] = b;
                xor_bgra[idx + 1] = g;
                xor_bgra[idx + 2] = red;
                xor_bgra[idx + 3] = a;
            }
        }
    }

    // Safety: Valid 32x32 32-bpp BGRA icon bitmap buffers.
    if let Ok(icon) = unsafe {
        CreateIcon(
            Some(hinst),
            w as i32,
            h as i32,
            1,
            32,
            and_mask.as_ptr(),
            xor_bgra.as_ptr(),
        )
    } {
        return (icon, true);
    }

    let fallback = unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default();
    (fallback, false)
}

fn fill_nid(hwnd: HWND, hicon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: hicon,
        ..Default::default()
    };
    let utf16: Vec<u16> = tip.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip[..utf16.len()].copy_from_slice(&utf16);
    nid
}

fn sync_notify_icon(hwnd: HWND) {
    let sh = shared();
    let st = sh.menu_state.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let icon_raw = sh.hicon.load(Ordering::Acquire);
    let hicon = HICON(icon_raw as *mut c_void);
    let tip = format!(
        "OpenAIO — Profile: {}{}",
        if st.active_profile.is_empty() {
            "Default"
        } else {
            &st.active_profile
        },
        if st.eco_mode { " (Eco)" } else { "" }
    );
    let nid = fill_nid(hwnd, hicon, &tip);
    let was_added = sh.nid_added.load(Ordering::Acquire);

    if st.enabled {
        let ok = if was_added {
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) }.as_bool()
        } else {
            let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
            if added {
                sh.nid_added.store(true, Ordering::Release);
            }
            added
        };
        sh.active.store(ok || was_added, Ordering::Release);
    } else if was_added {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        sh.nid_added.store(false, Ordering::Release);
        sh.active.store(false, Ordering::Release);
    } else {
        sh.active.store(false, Ordering::Release);
    }
}

fn show_context_menu(hwnd: HWND) {
    let st = shared()
        .menu_state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();

    let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };

    let open_lbl = wide_null("Open OpenAIO Window");
    let _ = unsafe { AppendMenuW(hmenu, MF_STRING, CMD_OPEN as usize, PCWSTR(open_lbl.as_ptr())) };
    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) };

    if let Ok(prof_sub) = unsafe { CreatePopupMenu() } {
        if st.profiles.is_empty() {
            let none_lbl = wide_null("(Default)");
            let _ = unsafe {
                AppendMenuW(
                    prof_sub,
                    MF_STRING | MF_GRAYED,
                    0,
                    PCWSTR(none_lbl.as_ptr()),
                )
            };
        } else {
            for (idx, prof) in st.profiles.iter().take(32).enumerate() {
                let flags = if *prof == st.active_profile {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING | MF_UNCHECKED
                };
                let lbl = wide_null(prof);
                let _ = unsafe {
                    AppendMenuW(
                        prof_sub,
                        flags,
                        (CMD_PROFILE_BASE + idx as u32) as usize,
                        PCWSTR(lbl.as_ptr()),
                    )
                };
            }
        }
        let sub_title = wide_null(&format!("Switch Profile ({})", st.active_profile));
        let _ = unsafe {
            AppendMenuW(
                hmenu,
                MF_POPUP,
                prof_sub.0 as usize,
                PCWSTR(sub_title.as_ptr()),
            )
        };
    }

    let ac_lbl = wide_null(if st.autoclicker_running {
        "Stop AutoClicker"
    } else {
        "Start AutoClicker"
    });
    let ac_flags = if st.autoclicker_running {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let _ = unsafe { AppendMenuW(hmenu, ac_flags, CMD_AUTOCLICKER as usize, PCWSTR(ac_lbl.as_ptr())) };

    let eco_lbl = wide_null("Low Footprint (Eco Mode)");
    let eco_flags = if st.eco_mode {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let _ = unsafe { AppendMenuW(hmenu, eco_flags, CMD_ECO_MODE as usize, PCWSTR(eco_lbl.as_ptr())) };

    let trim_lbl = wide_null("Trim Working Set RAM Now");
    let _ = unsafe {
        AppendMenuW(
            hmenu,
            MF_STRING,
            CMD_TRIM_MEM as usize,
            PCWSTR(trim_lbl.as_ptr()),
        )
    };

    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) };
    let quit_lbl = wide_null("Quit OpenAIO");
    let _ = unsafe { AppendMenuW(hmenu, MF_STRING, CMD_QUIT as usize, PCWSTR(quit_lbl.as_ptr())) };

    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    let _ = unsafe {
        TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        )
    };
    let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };
    let _ = unsafe { DestroyMenu(hmenu) };
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tb_msg = shared().taskbar_created_msg.load(Ordering::Acquire);
    if tb_msg != 0 && msg == tb_msg {
        shared().nid_added.store(false, Ordering::Release);
        sync_notify_icon(hwnd);
        return LRESULT(0);
    }

    match msg {
        WM_TRAY_SYNC => {
            sync_notify_icon(hwnd);
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let code = (lparam.0 as u32) & 0xFFFF;
            match code {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => emit_tray_event(TrayEvent::ShowWindow),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_context_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (wparam.0 as u32) & 0xFFFF;
            match cmd {
                CMD_OPEN => emit_tray_event(TrayEvent::ShowWindow),
                CMD_AUTOCLICKER => emit_tray_event(TrayEvent::ToggleAutoClicker),
                CMD_ECO_MODE => emit_tray_event(TrayEvent::ToggleEcoMode),
                CMD_TRIM_MEM => emit_tray_event(TrayEvent::TrimMemory),
                CMD_QUIT => emit_tray_event(TrayEvent::Quit),
                id if id >= CMD_PROFILE_BASE => {
                    let idx = (id - CMD_PROFILE_BASE) as usize;
                    let prof_opt = shared()
                        .menu_state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .profiles
                        .get(idx)
                        .cloned();
                    if let Some(name) = prof_opt {
                        emit_tray_event(TrayEvent::SelectProfile(name));
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let sh = shared();
            if sh.nid_added.swap(false, Ordering::AcqRel) {
                let nid = fill_nid(hwnd, HICON::default(), "");
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                }
            }
            sh.active.store(false, Ordering::Release);
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct EnumSearch {
    pid: u32,
    tray_hwnd: isize,
    found: isize,
}

unsafe extern "system" fn enum_find_main_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumSearch) };
    if hwnd.0 as isize == ctx.tray_hwnd {
        return BOOL(1);
    }
    let mut win_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
    }
    if win_pid != ctx.pid {
        return BOOL(1);
    }
    if unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok() {
        return BOOL(1);
    }
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return BOOL(1);
    }
    let mut title_buf = [0u16; 128];
    let len = unsafe { GetWindowTextW(hwnd, &mut title_buf) };
    if len <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&title_buf[..len as usize]);
    if title.contains("OpenAIO") {
        ctx.found = hwnd.0 as isize;
        return BOOL(0);
    }
    BOOL(1)
}

fn find_main_window_raw() -> Option<isize> {
    let sh = shared();
    let cached = sh.main_hwnd.load(Ordering::Acquire);
    if cached != 0 && unsafe { IsWindow(Some(HWND(cached as *mut c_void))) }.as_bool() {
        return Some(cached);
    }
    let mut search = EnumSearch {
        pid: unsafe { GetCurrentProcessId() },
        tray_hwnd: sh.tray_hwnd.load(Ordering::Acquire),
        found: 0,
    };
    let _ = unsafe {
        EnumWindows(
            Some(enum_find_main_cb),
            LPARAM((&mut search as *mut EnumSearch) as isize),
        )
    };
    if search.found != 0 {
        sh.main_hwnd.store(search.found, Ordering::Release);
        Some(search.found)
    } else {
        None
    }
}

pub struct SystemTray {
    rx: Receiver<TrayEvent>,
    worker: Option<JoinHandle<()>>,
    worker_tid: Arc<AtomicU32>,
}

impl SystemTray {
    pub fn spawn<R>(initial: TrayMenuState, repaint: R) -> Self
    where
        R: Fn() + Send + Sync + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let sh = shared();
        *sh.menu_state.lock().unwrap_or_else(|p| p.into_inner()) = initial;
        *sh.tx.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
        *sh.repaint.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(repaint));

        let worker_tid = Arc::new(AtomicU32::new(0));
        let tid_ref = Arc::clone(&worker_tid);

        let worker = thread::Builder::new()
            .name("oaio-tray".to_owned())
            .spawn(move || {
                let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                tid_ref.store(tid, Ordering::Release);

                let Ok(hmod) = (unsafe { GetModuleHandleW(None) }) else {
                    return;
                };
                let hinst: HINSTANCE = hmod.into();
                let (hicon, owns_icon) = create_tray_icon(hinst);
                shared().hicon.store(hicon.0 as isize, Ordering::Release);

                let tb_name = wide_null("TaskbarCreated");
                let tb_id = unsafe { RegisterWindowMessageW(PCWSTR(tb_name.as_ptr())) };
                shared().taskbar_created_msg.store(tb_id, Ordering::Release);

                let class_name = wide_null("OpenAIO_Tray_MsgWindow");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinst,
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                unsafe {
                    let _ = RegisterClassW(&wc);
                }

                let title = wide_null("OpenAIO Tray Host");
                if let Ok(hwnd) = unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0),
                        PCWSTR(class_name.as_ptr()),
                        PCWSTR(title.as_ptr()),
                        WINDOW_STYLE(WS_POPUP.0),
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(hinst),
                        None,
                    )
                } {
                    shared()
                        .tray_hwnd
                        .store(hwnd.0 as isize, Ordering::Release);
                    sync_notify_icon(hwnd);

                    let mut msg = MSG::default();
                    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                        if msg.message == WM_DESTROY && msg.hwnd.is_invalid() {
                            let _ = unsafe { DestroyWindow(hwnd) };
                            break;
                        }
                        unsafe {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }

                shared().tray_hwnd.store(0, Ordering::Release);
                shared().active.store(false, Ordering::Release);
                if owns_icon && !hicon.is_invalid() {
                    unsafe {
                        let _ = DestroyIcon(hicon);
                    }
                }
                shared().hicon.store(0, Ordering::Release);
            })
            .ok();

        Self {
            rx,
            worker,
            worker_tid,
        }
    }

    pub fn is_active(&self) -> bool {
        shared().active.load(Ordering::Acquire)
    }

    pub fn update_state(&self, state: TrayMenuState) {
        *shared()
            .menu_state
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = state;
        let raw = shared().tray_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_TRAY_SYNC, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn try_recv(&self) -> Option<TrayEvent> {
        self.rx.try_recv().ok()
    }

    pub fn is_main_window_hidden(&self) -> bool {
        find_main_window_raw().is_some_and(|raw| {
            let hwnd = HWND(raw as *mut c_void);
            !unsafe { IsWindowVisible(hwnd) }.as_bool()
        })
    }

    pub fn hide_main_window(&self) -> bool {
        if !self.is_active() {
            return false;
        }
        let Some(raw) = find_main_window_raw() else {
            return false;
        };
        let hwnd = HWND(raw as *mut c_void);
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        true
    }

    pub fn restore_main_window(&self) {
        if let Some(raw) = find_main_window_raw() {
            let hwnd = HWND(raw as *mut c_void);
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }
}

impl Drop for SystemTray {
    fn drop(&mut self) {
        let raw = shared().tray_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_DESTROY, WPARAM(0), LPARAM(0));
            }
        } else {
            let tid = self.worker_tid.load(Ordering::Acquire);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_DESTROY, WPARAM(0), LPARAM(0));
                }
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        *shared().tx.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *shared().repaint.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}
