#![windows_subsystem = "windows"]

mod capture;
mod clipboard;
mod config;
mod hotkey;
mod startup;
mod tray;
mod util;
mod webp_enc;

use config::{APP_NAME, Config};
use hotkey::{HOTKEY_ID_CAPTURE, HOTKEY_ID_CLIPBOARD};
use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;
use tray::{
    IDM_AUTO_CONVERT, IDM_CAPTURE, IDM_CAPTURE_DELAYED, IDM_CONVERT_CLIP, IDM_EDIT_CONFIG,
    IDM_OPEN_TEMP, IDM_QUIT, IDM_RELOAD_CONFIG, IDM_STARTUP, NIN_KEYSELECT, NIN_SELECT, TrayHandle,
    TrayOwner, WM_APP_TRAY,
};
use util::{open_path, prune_staging_dir, staging_dir, to_wide, trim_working_set, unique_webp_path};
use webp_enc::{EncodedWebp, ImageData};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW,
    GetWindowLongPtrW, KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetTimer, SetWindowLongPtrW, TranslateMessage, WM_APP,
    WM_CLIPBOARDUPDATE, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_TIMER, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

const OWNER_CLASS: &str = "WebPShotOwnerWindow";
const MUTEX_NAME: &str = "Local\\WebPShotSingleton";
const WM_APP_ENCODE_DONE: u32 = WM_APP + 2;
const TIMER_AUTO_CLIP: usize = 1;
const TIMER_TRAY_RETRY: usize = 2;
const TIMER_DELAYED_CAPTURE: usize = 3;
const DELAYED_CAPTURE_MS: u32 = 5000;
const MAX_TRAY_RETRIES: u32 = 30;
const STAGING_KEEP_COUNT: usize = 20;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Copy)]
enum EncodeSource {
    ScreenCapture,
    ClipboardManual,
    ClipboardAuto,
}

struct EncodeJobResult {
    source: EncodeSource,
    outcome: Result<EncodedWebp, String>,
}

struct AppState {
    hinstance: HINSTANCE,
    hwnd: HWND,
    cfg: Config,
    cfg_mtime: Option<SystemTime>,
    tray_handle: TrayHandle,
    tray_retries: u32,
    capturing: bool,
    clip_listener_active: bool,
    last_self_clip_seq: u32,
    last_seen_clip_seq: u32,
}

impl AppState {
    fn save_config(&mut self) {
        if let Ok(mtime) = self.cfg.save() {
            self.cfg_mtime = mtime;
        }
    }
}

/// Sync the Windows clipboard listener outside of any `RefCell` borrow.
fn sync_clipboard_listener(cell: &RefCell<AppState>) {
    let (hwnd, want, active) = {
        let state = cell.borrow();
        (
            state.hwnd,
            state.cfg.auto_convert_clipboard,
            state.clip_listener_active,
        )
    };

    if want && !active {
        let seq = clipboard::sequence_number();
        let ok = unsafe { AddClipboardFormatListener(hwnd) != 0 };
        if ok {
            let mut state = cell.borrow_mut();
            state.last_seen_clip_seq = seq;
            state.clip_listener_active = true;
        }
    } else if !want && active {
        unsafe {
            let _ = KillTimer(hwnd, TIMER_AUTO_CLIP);
            let _ = RemoveClipboardFormatListener(hwnd);
        }
        cell.borrow_mut().clip_listener_active = false;
    }
}

/// Register both hotkeys outside of any `RefCell` borrow.
fn register_hotkeys(cell: &RefCell<AppState>, notify_on_error: bool) {
    let (hwnd, tray, hk_cap, hk_clip) = {
        let state = cell.borrow();
        (
            state.hwnd,
            state.tray_handle,
            state.cfg.hotkey.clone(),
            state.cfg.clipboard_hotkey.clone(),
        )
    };

    let mut errors = Vec::new();
    if let Err(e) = hotkey::register(hwnd, HOTKEY_ID_CAPTURE, &hk_cap) {
        errors.push(e);
    }
    if let Err(e) = hotkey::register(hwnd, HOTKEY_ID_CLIPBOARD, &hk_clip) {
        errors.push(e);
    }
    if notify_on_error && !errors.is_empty() {
        tray.notify(
            APP_NAME,
            &format!("{} — edit config.toml to change hotkeys.", errors.join("; ")),
            false,
        );
    }
}

/// Reload config if changed on disk (or forced), applying updates with no borrow held across Win32 calls.
fn reload_config(cell: &RefCell<AppState>, force: bool) {
    let updated = {
        let mut state = cell.borrow_mut();
        if let Some(new_cfg) = Config::reload_if_changed(&mut state.cfg_mtime) {
            state.cfg = new_cfg;
            true
        } else if force {
            let (new_cfg, mtime) = Config::load();
            state.cfg = new_cfg;
            state.cfg_mtime = mtime;
            true
        } else {
            false
        }
    };

    if updated {
        register_hotkeys(cell, true);
        sync_clipboard_listener(cell);
        let (tray, cfg) = {
            let state = cell.borrow();
            (state.tray_handle, state.cfg.clone())
        };
        tray.refresh(&cfg);
        if force {
            tray.notify(APP_NAME, "Settings reloaded.", false);
        }
    }
}

fn maybe_notify(cell: &RefCell<AppState>, body: &str) {
    let (tray, enabled, sound) = {
        let state = cell.borrow();
        (
            state.tray_handle,
            state.cfg.notifications,
            state.cfg.notification_sound,
        )
    };
    if enabled {
        tray.notify(APP_NAME, body, sound);
    }
}

fn spawn_encode(cell: &RefCell<AppState>, img: ImageData, source: EncodeSource) {
    let (hwnd_raw, lossy_q, effort) = {
        let state = cell.borrow();
        (
            state.hwnd as usize,
            state.cfg.lossy_quality,
            state.cfg.webp_effort,
        )
    };

    std::thread::spawn(move || {
        let outcome = webp_enc::encode_best_webp(&img, lossy_q, effort);
        let boxed = Box::new(EncodeJobResult { source, outcome });
        let ptr = Box::into_raw(boxed) as LPARAM;
        unsafe {
            if PostMessageW(hwnd_raw as HWND, WM_APP_ENCODE_DONE, 0, ptr) == 0 {
                let _ = Box::from_raw(ptr as *mut EncodeJobResult);
            }
        }
    });
}

fn run_capture(cell: &RefCell<AppState>) {
    let hwnd = {
        let state = cell.borrow();
        if state.capturing {
            return;
        }
        state.hwnd
    };
    unsafe {
        let _ = KillTimer(hwnd, TIMER_DELAYED_CAPTURE);
    }
    reload_config(cell, false);

    let (hinstance, tray) = {
        let mut state = cell.borrow_mut();
        if state.capturing {
            return;
        }
        state.capturing = true;
        (state.hinstance, state.tray_handle)
    };

    // No borrow held while modal capture overlay runs
    let grabbed = capture::select_region(hinstance);
    cell.borrow_mut().capturing = false;

    match grabbed {
        Ok(Some(img)) => spawn_encode(cell, img, EncodeSource::ScreenCapture),
        Ok(None) => trim_working_set(),
        Err(e) => {
            trim_working_set();
            tray.notify(APP_NAME, &format!("Capture failed: {e}"), false);
        }
    }
}

fn convert_clipboard(cell: &RefCell<AppState>, source: EncodeSource) {
    {
        if cell.borrow().capturing {
            return;
        }
    }
    if matches!(source, EncodeSource::ClipboardManual) {
        reload_config(cell, false);
    }

    let (hwnd, tray) = {
        let state = cell.borrow();
        (state.hwnd, state.tray_handle)
    };

    // No borrow held while OpenClipboard / GetClipboardData runs
    let allow_file_drop = matches!(source, EncodeSource::ClipboardManual);
    match clipboard::read_image(hwnd, allow_file_drop) {
        Ok(Some(img)) => spawn_encode(cell, img, source),
        Ok(None) => {
            if matches!(source, EncodeSource::ClipboardManual) {
                maybe_notify(cell, "No image on clipboard to convert.");
            }
        }
        Err(e) => {
            if matches!(source, EncodeSource::ClipboardManual) {
                tray.notify(APP_NAME, &format!("Clipboard read failed: {e}"), false);
            }
        }
    }
}

fn finish_encode(cell: &RefCell<AppState>, job: EncodeJobResult) {
    let (hwnd, tray, cfg) = {
        let state = cell.borrow();
        (state.hwnd, state.tray_handle, state.cfg.clone())
    };

    // Stage to %TEMP%\WebPShot and put the .webp file on the clipboard (CF_HDROP)
    // so the target app (Explorer, Discord, note apps, etc.) handles importing/saving on paste.
    match job.outcome {
        Ok(encoded) => {
            let dir = staging_dir();
            if let Err(e) = fs::create_dir_all(&dir) {
                tray.notify(
                    APP_NAME,
                    &format!("Could not create temp staging folder: {e}"),
                    false,
                );
                trim_working_set();
                return;
            }

            let path = unique_webp_path(&dir);
            if let Err(e) = fs::write(&path, &encoded.bytes) {
                tray.notify(APP_NAME, &format!("Could not save temp WebP: {e}"), false);
                trim_working_set();
                return;
            }
            prune_staging_dir(&dir, STAGING_KEEP_COUNT);

            match clipboard::copy_file(hwnd, &path) {
                Ok(seq) => {
                    {
                        let mut state = cell.borrow_mut();
                        state.last_self_clip_seq = seq;
                        state.last_seen_clip_seq = seq;
                    }
                    let kb = (encoded.bytes.len() as f64) / 1024.0;
                    let codec = if encoded.used_lossless {
                        "lossless"
                    } else {
                        "lossy"
                    };
                    let prefix = match job.source {
                        EncodeSource::ClipboardAuto => "Auto-converted — ",
                        EncodeSource::ClipboardManual => "Converted — ",
                        EncodeSource::ScreenCapture => "",
                    };
                    if cfg.notifications {
                        tray.notify(
                            APP_NAME,
                            &format!("{prefix}WebP ready to paste ({kb:.0} KB, {codec})"),
                            cfg.notification_sound,
                        );
                    }
                }
                Err(e) => {
                    tray.notify(
                        APP_NAME,
                        &format!("Encoded WebP, but clipboard failed: {e}"),
                        false,
                    );
                }
            }
        }
        Err(e) => {
            tray.notify(APP_NAME, &format!("WebP encode failed: {e}"), false);
        }
    }
    trim_working_set();
}

fn handle_menu_command(cell: &RefCell<AppState>, cmd: u32) {
    match cmd {
        IDM_CAPTURE => run_capture(cell),
        IDM_CAPTURE_DELAYED => {
            let hwnd = {
                let state = cell.borrow();
                if state.capturing {
                    return;
                }
                state.hwnd
            };
            unsafe {
                SetTimer(hwnd, TIMER_DELAYED_CAPTURE, DELAYED_CAPTURE_MS, None);
            }
            maybe_notify(cell, "Capturing in 5 seconds...");
        }
        IDM_CONVERT_CLIP => convert_clipboard(cell, EncodeSource::ClipboardManual),
        IDM_AUTO_CONVERT => {
            let (tray, cfg) = {
                let mut state = cell.borrow_mut();
                state.cfg.auto_convert_clipboard = !state.cfg.auto_convert_clipboard;
                state.save_config();
                (state.tray_handle, state.cfg.clone())
            };
            sync_clipboard_listener(cell);
            tray.refresh(&cfg);
            let state_str = if cfg.auto_convert_clipboard {
                "enabled (copied images will convert to WebP automatically)"
            } else {
                "disabled"
            };
            if cfg.notifications {
                tray.notify(
                    APP_NAME,
                    &format!("Auto-convert clipboard images {state_str}."),
                    cfg.notification_sound,
                );
            }
        }
        IDM_STARTUP => {
            let tray = cell.borrow().tray_handle;
            let target = !startup::is_enabled();
            if let Err(e) = startup::set_enabled(target) {
                tray.notify(APP_NAME, &format!("Startup toggle failed: {e}"), false);
            }
        }
        IDM_OPEN_TEMP => {
            let dir = staging_dir();
            let _ = fs::create_dir_all(&dir);
            open_path(&dir);
        }
        IDM_EDIT_CONFIG => {
            let cfg_path = Config::config_path();
            if !cfg_path.exists() {
                cell.borrow_mut().save_config();
            }
            open_path(&cfg_path);
        }
        IDM_RELOAD_CONFIG => reload_config(cell, true),
        IDM_QUIT => {
            let hwnd = cell.borrow().hwnd;
            unsafe {
                DestroyWindow(hwnd);
            }
        }
        _ => {}
    }
}

fn install_panic_logger() {
    std::panic::set_hook(Box::new(|info| {
        let log_path = Config::config_dir().join("crash.log");
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
            let _ = writeln!(f, "PANIC: {info}");
        }
    }));
}

fn main() {
    install_panic_logger();

    // Enforce single instance
    let mutex_name = to_wide(MUTEX_NAME);
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
    if mutex.is_null() {
        return;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(mutex) };
        return;
    }

    tray::enable_dark_mode_menus();

    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) as HINSTANCE };
    let class_name = to_wide(OWNER_CLASS);
    let title = to_wide(APP_NAME);

    let taskbar_msg_name = to_wide("TaskbarCreated");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };
    TASKBAR_CREATED_MSG.store(taskbar_created_msg, Ordering::Relaxed);

    unsafe {
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(owner_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        unsafe { CloseHandle(mutex) };
        return;
    }

    let (cfg, cfg_mtime) = Config::load();
    let tray_owner = TrayOwner::new(hinstance, hwnd);
    let tray_handle = tray_owner.handle();

    let state = AppState {
        hinstance,
        hwnd,
        cfg: cfg.clone(),
        cfg_mtime,
        tray_handle,
        tray_retries: 0,
        capturing: false,
        clip_listener_active: false,
        last_self_clip_seq: 0,
        last_seen_clip_seq: clipboard::sequence_number(),
    };

    let state_ptr = Box::into_raw(Box::new(RefCell::new(state)));
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    let cell = unsafe { &*state_ptr };

    // Add tray icon; if Explorer isn't ready yet right after boot, retry every 1s via timer
    if !tray_handle.add(&cfg) {
        unsafe {
            SetTimer(hwnd, TIMER_TRAY_RETRY, 1000, None);
        }
    }

    register_hotkeys(cell, true);
    sync_clipboard_listener(cell);

    // Hint trim right after startup initialization
    trim_working_set();

    // Pure event-driven Win32 loop: 0% CPU and 0 wakeups while idle
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Clean shutdown
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let owned_cell = Box::from_raw(state_ptr);
        let owned = owned_cell.into_inner();
        hotkey::unregister_all(hwnd);
        if owned.clip_listener_active {
            let _ = RemoveClipboardFormatListener(hwnd);
        }
        drop(owned);
        drop(tray_owner);
        CloseHandle(mutex);
    }
}

unsafe extern "system" fn owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<AppState>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let cell = &*ptr;

        let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
        if taskbar_msg != 0 && msg == taskbar_msg {
            let (tray, cfg) = {
                let state = cell.borrow();
                (state.tray_handle, state.cfg.clone())
            };
            if tray.add(&cfg) {
                let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
            }
            return 0;
        }

        match msg {
            WM_HOTKEY => {
                match wparam as i32 {
                    HOTKEY_ID_CAPTURE => run_capture(cell),
                    HOTKEY_ID_CLIPBOARD => convert_clipboard(cell, EncodeSource::ClipboardManual),
                    _ => {}
                }
                0
            }
            WM_APP_TRAY => {
                let event = (lparam & 0xFFFF) as u32;
                match event {
                    NIN_SELECT | NIN_KEYSELECT => run_capture(cell),
                    WM_CONTEXTMENU => {
                        reload_config(cell, false);
                        let (cfg_snap, startup_on) = {
                            let state = cell.borrow();
                            (state.cfg.clone(), startup::is_enabled())
                        };
                        let cmd = tray::show_context_menu(hwnd, &cfg_snap, startup_on);
                        if cmd != 0 {
                            handle_menu_command(cell, cmd);
                        }
                    }
                    _ => {}
                }
                0
            }
            WM_CLIPBOARDUPDATE => {
                let should_schedule = {
                    let mut state = cell.borrow_mut();
                    if state.cfg.auto_convert_clipboard && !state.capturing {
                        let seq = clipboard::sequence_number();
                        if seq != state.last_self_clip_seq
                            && seq != state.last_seen_clip_seq
                            && clipboard::has_convertible_image(true)
                        {
                            state.last_seen_clip_seq = seq;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if should_schedule {
                    SetTimer(hwnd, TIMER_AUTO_CLIP, 100, None);
                }
                0
            }
            WM_TIMER => {
                if wparam == TIMER_AUTO_CLIP {
                    KillTimer(hwnd, TIMER_AUTO_CLIP);
                    let should_convert = {
                        let state = cell.borrow();
                        state.cfg.auto_convert_clipboard
                            && !state.capturing
                            && clipboard::has_convertible_image(true)
                            && clipboard::sequence_number() != state.last_self_clip_seq
                    };
                    if should_convert {
                        convert_clipboard(cell, EncodeSource::ClipboardAuto);
                    }
                } else if wparam == TIMER_DELAYED_CAPTURE {
                    KillTimer(hwnd, TIMER_DELAYED_CAPTURE);
                    run_capture(cell);
                } else if wparam == TIMER_TRAY_RETRY {
                    let (tray, cfg, give_up) = {
                        let mut state = cell.borrow_mut();
                        state.tray_retries += 1;
                        (
                            state.tray_handle,
                            state.cfg.clone(),
                            state.tray_retries >= MAX_TRAY_RETRIES,
                        )
                    };
                    if tray.add(&cfg) || give_up {
                        KillTimer(hwnd, TIMER_TRAY_RETRY);
                    }
                }
                0
            }
            WM_APP_ENCODE_DONE => {
                if lparam != 0 {
                    let job = Box::from_raw(lparam as *mut EncodeJobResult);
                    finish_encode(cell, *job);
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
