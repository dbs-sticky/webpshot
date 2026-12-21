use crate::config::{APP_NAME, Config};
use crate::hotkey::format_hotkey_display;
use crate::util::{copy_to_wide_buf, to_wide};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_LARGE_ICON, NIIF_NOSOUND,
    NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos, GetSystemMetrics, HICON,
    IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
    PostMessageW, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SetForegroundWindow,
    SetMenuDefaultItem, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_APP, WM_NULL,
};

pub const WM_APP_TRAY: u32 = WM_APP + 1;
pub const NIN_SELECT: u32 = 0x0400;
pub const NIN_KEYSELECT: u32 = 0x0401;

pub const IDM_CAPTURE: u32 = 1001;
pub const IDM_CAPTURE_DELAYED: u32 = 1011;
pub const IDM_CONVERT_CLIP: u32 = 1002;
pub const IDM_AUTO_CONVERT: u32 = 1005;
pub const IDM_STARTUP: u32 = 1006;
pub const IDM_OPEN_TEMP: u32 = 1007;
pub const IDM_EDIT_CONFIG: u32 = 1008;
pub const IDM_RELOAD_CONFIG: u32 = 1009;
pub const IDM_QUIT: u32 = 1010;

const ICON_ID_NORMAL: usize = 1;
const ICON_ID_AUTO: usize = 2;
const TRAY_UID: u32 = 1;

/// Opt into Windows 10/11 dark-mode context menus when the system uses dark theme.
pub fn enable_dark_mode_menus() {
    let dll = to_wide("uxtheme.dll");
    unsafe {
        let hmod = LoadLibraryW(dll.as_ptr());
        if hmod.is_null() {
            return;
        }
        // Ordinal 135: SetPreferredAppMode(AllowDark = 1)
        if let Some(proc) = GetProcAddress(hmod, 135usize as *const u8) {
            let set_preferred: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(proc);
            let _ = set_preferred(1);
        }
        // Ordinal 136: FlushMenuThemes()
        if let Some(proc) = GetProcAddress(hmod, 136usize as *const u8) {
            let flush: unsafe extern "system" fn() = std::mem::transmute(proc);
            flush();
        }
    }
}

/// Cheap `Copy` handle for calling `Shell_NotifyIconW` without borrowing `AppState`.
/// This prevents any re-entrant `RefCell` borrow panics if `Shell_NotifyIconW` pumps messages to `hwnd`.
#[derive(Clone, Copy)]
pub struct TrayHandle {
    hwnd: HWND,
    icon_normal_sm: HICON,
    icon_auto_sm: HICON,
    icon_normal_lg: HICON,
}

impl TrayHandle {
    /// Add (or re-add after Explorer restart) the tray icon. Returns `true` on success.
    pub fn add(self, cfg: &Config) -> bool {
        let mut nid = self.base_nid();
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = self.current_small_icon(cfg);
        copy_to_wide_buf(&tooltip_text(cfg), &mut nid.szTip);

        unsafe {
            if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
                nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
                true
            } else if Shell_NotifyIconW(NIM_MODIFY, &nid) != 0 {
                nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
                true
            } else {
                false
            }
        }
    }

    /// Update icon badge and tooltip (e.g. when auto-convert or hotkey changes).
    pub fn refresh(self, cfg: &Config) {
        let mut nid = self.base_nid();
        nid.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        nid.hIcon = self.current_small_icon(cfg);
        copy_to_wide_buf(&tooltip_text(cfg), &mut nid.szTip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    /// Show a native Windows 11 notification from the tray icon.
    pub fn notify(self, title: &str, body: &str, sound: bool) {
        let mut nid = self.base_nid();
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON | if sound { 0 } else { NIIF_NOSOUND };
        nid.hBalloonIcon = self.icon_normal_lg;
        copy_to_wide_buf(title, &mut nid.szInfoTitle);
        copy_to_wide_buf(body, &mut nid.szInfo);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn remove(self) {
        let nid = self.base_nid();
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn current_small_icon(self, cfg: &Config) -> HICON {
        if cfg.auto_convert_clipboard && !self.icon_auto_sm.is_null() {
            self.icon_auto_sm
        } else {
            self.icon_normal_sm
        }
    }

    fn base_nid(self) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = Default::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = TRAY_UID;
        nid
    }
}

/// Owns the loaded HICON resources and removes the tray icon cleanly on shutdown.
pub struct TrayOwner {
    handle: TrayHandle,
}

impl TrayOwner {
    pub fn new(hinstance: HINSTANCE, hwnd: HWND) -> Self {
        let (sm_w, sm_h, lg_w, lg_h) = unsafe {
            (
                GetSystemMetrics(SM_CXSMICON).max(16),
                GetSystemMetrics(SM_CYSMICON).max(16),
                GetSystemMetrics(SM_CXICON).max(32),
                GetSystemMetrics(SM_CYICON).max(32),
            )
        };

        let handle = TrayHandle {
            hwnd,
            icon_normal_sm: load_icon_res(hinstance, ICON_ID_NORMAL, sm_w, sm_h),
            icon_auto_sm: load_icon_res(hinstance, ICON_ID_AUTO, sm_w, sm_h),
            icon_normal_lg: load_icon_res(hinstance, ICON_ID_NORMAL, lg_w, lg_h),
        };
        Self { handle }
    }

    pub fn handle(&self) -> TrayHandle {
        self.handle
    }
}

impl Drop for TrayOwner {
    fn drop(&mut self) {
        self.handle.remove();
        unsafe {
            if !self.handle.icon_normal_sm.is_null() {
                DestroyIcon(self.handle.icon_normal_sm);
            }
            if !self.handle.icon_auto_sm.is_null() {
                DestroyIcon(self.handle.icon_auto_sm);
            }
            if !self.handle.icon_normal_lg.is_null() {
                DestroyIcon(self.handle.icon_normal_lg);
            }
        }
    }
}

/// Standalone modal context menu helper so callers never hold an `AppState` borrow across `TrackPopupMenuEx`.
pub fn show_context_menu(hwnd: HWND, cfg: &Config, startup_on: bool) -> u32 {
    unsafe {
        let hmenu = CreatePopupMenu();
        if hmenu.is_null() {
            return 0;
        }

        let cap_label = menu_with_hotkey("Capture region / window", &cfg.hotkey);
        let clip_label = menu_with_hotkey("Convert clipboard image", &cfg.clipboard_hotkey);

        append_str(hmenu, MF_STRING, IDM_CAPTURE, &cap_label);
        append_str(hmenu, MF_STRING, IDM_CAPTURE_DELAYED, "Capture in 5s");
        append_str(hmenu, MF_STRING, IDM_CONVERT_CLIP, &clip_label);
        let _ = SetMenuDefaultItem(hmenu, IDM_CAPTURE, 0);

        AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());

        let auto_flag = if cfg.auto_convert_clipboard {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
        append_str(
            hmenu,
            MF_STRING | auto_flag,
            IDM_AUTO_CONVERT,
            "Auto-convert clipboard images",
        );

        let startup_flag = if startup_on { MF_CHECKED } else { MF_UNCHECKED };
        append_str(
            hmenu,
            MF_STRING | startup_flag,
            IDM_STARTUP,
            "Start with Windows",
        );

        AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());

        append_str(hmenu, MF_STRING, IDM_OPEN_TEMP, "Open temp captures");
        append_str(hmenu, MF_STRING, IDM_EDIT_CONFIG, "Edit settings...");
        append_str(hmenu, MF_STRING, IDM_RELOAD_CONFIG, "Reload settings");

        AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());

        append_str(hmenu, MF_STRING, IDM_QUIT, "Quit");

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);

        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            hmenu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            hwnd,
            std::ptr::null(),
        ) as u32;
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(hmenu);
        cmd
    }
}

fn load_icon_res(hinstance: HINSTANCE, id: usize, w: i32, h: i32) -> HICON {
    unsafe {
        LoadImageW(
            hinstance,
            id as *const u16,
            IMAGE_ICON,
            w,
            h,
            LR_DEFAULTCOLOR,
        ) as HICON
    }
}

unsafe fn append_str(
    hmenu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    flags: u32,
    id: u32,
    text: &str,
) {
    let wide = to_wide(text);
    unsafe {
        AppendMenuW(hmenu, flags, id as usize, wide.as_ptr());
    }
}

fn menu_with_hotkey(label: &str, hotkey: &str) -> String {
    let disp = format_hotkey_display(hotkey);
    if disp.is_empty() {
        label.to_string()
    } else {
        format!("{label}\t{disp}")
    }
}

fn tooltip_text(cfg: &Config) -> String {
    let hk = format_hotkey_display(&cfg.hotkey);
    match (cfg.auto_convert_clipboard, hk.is_empty()) {
        (true, false) => format!("{APP_NAME} (auto-convert ON) — {hk}"),
        (true, true) => format!("{APP_NAME} (auto-convert ON)"),
        (false, false) => format!("{APP_NAME} — {hk} to capture"),
        (false, true) => APP_NAME.to_string(),
    }
}
